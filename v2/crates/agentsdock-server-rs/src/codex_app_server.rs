//! Persistent multiplexed `codex app-server` JSON-RPC 2.0 supervisor, thread LRU cache,
//! canonical event projector, 7-method interactive approval/question RPC registry,
//! binary & login hot process handoff (`RETIRED_MANAGERS`), and `codex_history_repair` /
//! `exec` rollover recovery helpers (`D-02`, `A-10`).

use crate::codex_provider::{CustomProvider, ENV_KEY, PROVIDER_ID};
use agentsdock_proto::{Backend, Event};
use anyhow::{anyhow, bail, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;

pub const CODEX_DEFAULT_APPROVAL_POLICY: &str = "never";
pub const CODEX_DEFAULT_SANDBOX_MODE: &str = "danger-full-access";
pub const CODEX_DEFAULT_APPROVALS_REVIEWER: &str = "user";
pub const CODEX_INTERACTIVE_CLIENT_CAPABILITY: &str = "codex_interactive_v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCodexPolicy {
    pub approval_policy: &'static str,
    pub sandbox_mode: &'static str,
    pub sandbox_policy_type: &'static str,
    pub approvals_reviewer: &'static str,
    pub permission_profile: Option<String>,
}

pub fn resolve_codex_policy(sess: &agentsdock_proto::Session, fallback_sandbox: &'static str) -> EffectiveCodexPolicy {
    let approval_policy = match sess.extra.get("codex_approval_policy").and_then(|v| v.as_str()).map(str::trim) {
        Some("never") => "never",
        Some("on-request") => "on-request",
        Some("untrusted") => "untrusted",
        _ => CODEX_DEFAULT_APPROVAL_POLICY,
    };
    let sandbox_mode = match sess.extra.get("codex_sandbox_mode").and_then(|v| v.as_str()).map(str::trim) {
        Some("read-only") => "read-only",
        Some("workspace-write") => "workspace-write",
        Some("danger-full-access") => "danger-full-access",
        _ => match fallback_sandbox {
            "read-only" => "read-only",
            "workspace-write" => "workspace-write",
            _ => CODEX_DEFAULT_SANDBOX_MODE,
        },
    };
    let sandbox_policy_type = match sandbox_mode {
        "read-only" => "readOnly",
        "workspace-write" => "workspaceWrite",
        _ => "dangerFullAccess",
    };
    let approvals_reviewer = match sess.extra.get("codex_approvals_reviewer").and_then(|v| v.as_str()).map(str::trim) {
        Some("user") => "user",
        Some("auto_review") => "auto_review",
        Some("guardian_subagent") => "guardian_subagent",
        _ => CODEX_DEFAULT_APPROVALS_REVIEWER,
    };
    let permission_profile = sess
        .extra
        .get("codex_permission_profile")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
        .map(ToString::to_string);
    EffectiveCodexPolicy { approval_policy, sandbox_mode, sandbox_policy_type, approvals_reviewer, permission_profile }
}

pub const CODEX_INTERACTION_METHODS: &[&str] = &[
    "item/commandExecution/requestApproval", "item/fileChange/requestApproval",
    "item/tool/requestUserInput", "item/permissions/requestApproval",
    "mcpServer/elicitation/request", "applyPatchApproval", "execCommandApproval",
];
const SCRUBBED_ENV_KEYS: &[&str] = &[
    ENV_KEY,
    "AGENTSDOCK_TOKEN", "AGENTSDOCK_AGENT_TOKEN", "AGENTSDOCK_PUBLISH_TOKEN",
    "AGENTSDOCK_GEMINI_INFERENCE_KEY", "AGENTSDOCK_PROVIDER_AUTHORITY_FILE",
    "ZENITHDOCK_TOKEN", "ZENITHDOCK_AGENT_TOKEN", "ZENITHBOT_TOKEN", "ZENITHBOT_AGENT_TOKEN",
    "CLAUDECODE", "CLAUDECODE_ENTRYPOINT", "TMUX", "TMUX_PANE",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexBinaryIdentity { pub resolved_path: String, pub dev: u64, pub ino: u64, pub size: u64, pub mtime_ns: i128, pub version: String }
impl CodexBinaryIdentity { pub fn as_tuple(&self) -> (&str, u64, u64, u64, i128, &str) { (&self.resolved_path, self.dev, self.ino, self.size, self.mtime_ns, &self.version) } }

#[derive(Clone, PartialEq, Eq)]
pub struct LoginRevision(Vec<u8>);
impl std::fmt::Debug for LoginRevision { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("LoginRevision(<redacted>)") } }

fn revision_hmac_key() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| { let mut h = Sha256::new(); h.update(Uuid::new_v4().as_bytes()); h.update(Uuid::new_v4().as_bytes()); h.finalize().into() })
}
fn resolve_on_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 { return p.is_file().then(|| p.to_path_buf()); }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(bin)).find(|c| c.is_file())
}
/// Probe the Codex launcher and version (`(resolved_path, dev, ino, size, mtime_ns, version)`).
pub fn codex_binary_identity(codex_bin: Option<&str>) -> Option<CodexBinaryIdentity> {
    let exe = resolve_on_path(codex_bin.filter(|s| !s.trim().is_empty()).unwrap_or("codex"))?;
    let resolved = std::fs::canonicalize(&exe).ok()?;
    let meta = std::fs::metadata(&resolved).ok()?;
    let out = std::process::Command::new(&exe).arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().ok()?;
    if !out.status.success() { return None; }
    let text = String::from_utf8_lossy(if !out.stdout.is_empty() { &out.stdout } else { &out.stderr });
    let version: String = text.lines().next().unwrap_or("").trim().chars().take(128).collect();
    if version.is_empty() { return None; }
    #[cfg(unix)]
    let (dev, ino, size, mtime_ns) = { use std::os::unix::fs::MetadataExt; (meta.dev(), meta.ino(), meta.size(), (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128)) };
    #[cfg(not(unix))]
    let (dev, ino, size, mtime_ns) = (0u64, 0u64, meta.len(), 0i128);
    Some(CodexBinaryIdentity { resolved_path: resolved.to_string_lossy().to_string(), dev, ino, size, mtime_ns, version })
}
fn read_bounded_private(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; opts.custom_flags(nix::libc::O_NONBLOCK); }
    let f = opts.open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() as usize > max_bytes { return None; }
    let mut buf = Vec::new();
    f.take((max_bytes + 1) as u64).read_to_end(&mut buf).ok()?;
    (buf.len() <= max_bytes).then_some(buf)
}
fn codex_home_dir(override_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(d) = override_dir { return Some(d.to_path_buf()); }
    if let Ok(loc) = std::env::var("CODEX_HOME") { if !loc.trim().is_empty() { return Some(PathBuf::from(loc.trim())); } }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Extract optional top-level `developer_instructions` from `$CODEX_HOME/config.toml` so
/// passing `developerInstructions` to Codex never silently drops the user's own config.
pub fn read_user_developer_instructions() -> Option<String> {
    read_user_developer_instructions_from(&codex_home_dir(None)?.join("config.toml"))
}

pub fn read_user_developer_instructions_from(config_path: &Path) -> Option<String> {
    let raw = read_bounded_private(config_path, 128 * 1024)?;
    let text = String::from_utf8(raw).ok()?;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            // Top-level keys only; stop at the first TOML table header.
            break;
        }
        let Some((key, rest)) = trimmed.split_once('=') else { continue; };
        if key.trim() != "developer_instructions" {
            continue;
        }
        let rhs = rest.trim();
        if let Some(after_open) = rhs.strip_prefix("\"\"\"") {
            if let Some(end) = after_open.find("\"\"\"") {
                return Some(after_open[..end].trim().to_string()).filter(|s| !s.is_empty());
            }
            let mut acc = String::from(after_open);
            for next_line in lines.by_ref() {
                if let Some(end) = next_line.find("\"\"\"") {
                    if !acc.is_empty() { acc.push('\n'); }
                    acc.push_str(&next_line[..end]);
                    return Some(acc.trim().to_string()).filter(|s| !s.is_empty());
                }
                if !acc.is_empty() { acc.push('\n'); }
                acc.push_str(next_line);
            }
            return None;
        }
        if let Some(after_open) = rhs.strip_prefix("'''") {
            if let Some(end) = after_open.find("'''") {
                return Some(after_open[..end].trim().to_string()).filter(|s| !s.is_empty());
            }
            let mut acc = String::from(after_open);
            for next_line in lines.by_ref() {
                if let Some(end) = next_line.find("'''") {
                    if !acc.is_empty() { acc.push('\n'); }
                    acc.push_str(&next_line[..end]);
                    return Some(acc.trim().to_string()).filter(|s| !s.is_empty());
                }
                if !acc.is_empty() { acc.push('\n'); }
                acc.push_str(next_line);
            }
            return None;
        }
        if rhs.starts_with('"') {
            if let Ok(decoded) = serde_json::from_str::<String>(rhs) {
                return Some(decoded.trim().to_string()).filter(|s| !s.is_empty());
            }
        }
        if let Some(inner) = rhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            return Some(inner.trim().to_string()).filter(|s| !s.is_empty());
        }
        return None;
    }
    None
}

pub fn codex_raw_developer_message(text: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "message",
        "role": "developer",
        "content": [{ "type": "input_text", "text": text }],
    })
}
fn decode_b64url(input: &str) -> Option<Vec<u8>> {
    let (mut out, mut buf, mut bits) = (Vec::with_capacity((input.len() * 3) / 4), 0u32, 0u32);
    for b in input.bytes() {
        let v = match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'-' | b'+' => 62, b'_' | b'/' => 63, b'=' => continue, _ => return None };
        buf = (buf << 6) | (v as u32); bits += 6;
        if bits >= 8 { bits -= 8; out.push(((buf >> bits) & 0xff) as u8); }
    }
    Some(out)
}

/// Conservative process-private login revision digest (never exposes secrets or account IDs).
pub fn native_login_revision(codex_home: Option<&Path>) -> Option<LoginRevision> {
    let root = codex_home_dir(codex_home)?;
    if let Some(cfg) = read_bounded_private(&root.join("config.toml"), 128 * 1024) {
        if String::from_utf8_lossy(&cfg).lines().any(|l| { let t = l.trim(); t.starts_with("cli_auth_credentials_store") && !t.contains("\"file\"") }) {
            return None;
        }
    }
    let data: serde_json::Value = serde_json::from_slice(&read_bounded_private(&root.join("auth.json"), 128 * 1024)?).ok()?;
    let id_str = if let Some(k) = data.get("OPENAI_API_KEY").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        format!("apiKey:{k}")
    } else {
        let tokens = data.get("tokens")?.as_object()?;
        let mut parts = tokens.get("id_token")?.as_str()?.split('.');
        let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
        let claims: serde_json::Value = serde_json::from_slice(&decode_b64url(payload)?).ok()?;
        let sub = claims.get("sub")?.as_str()?;
        let acct = tokens.get("account_id").and_then(|v| v.as_str())
            .or_else(|| claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id").and_then(|v| v.as_str()))?;
        let auth_time = claims.get("auth_time").and_then(|v| v.as_i64()).unwrap_or(0);
        format!("chatgpt:{acct}:{sub}:{auth_time}")
    };
    let canon = std::fs::canonicalize(&root).unwrap_or(root);
    let mut h = Sha256::new();
    h.update(revision_hmac_key());
    h.update(canon.to_string_lossy().as_bytes());
    h.update(b"\0");
    h.update(id_str.as_bytes());
    Some(LoginRevision(h.finalize().to_vec()))
}

pub fn default_decline_response(method: &str) -> Result<serde_json::Value> {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "item/tool/requestApproval" => Ok(serde_json::json!({ "decision": "decline" })),
        "applyPatchApproval" | "execCommandApproval" => Ok(serde_json::json!({ "decision": "denied" })),
        "item/tool/requestUserInput" => Ok(serde_json::json!({ "answers": {} })),
        "mcpServer/elicitation/request" => Ok(serde_json::json!({ "action": "decline" })),
        "item/permissions/requestApproval" => Ok(serde_json::json!({ "permissions": {}, "scope": "turn", "strictAutoReview": false })),
        _ => bail!("AgentsServer does not handle server request {method}"),
    }
}

pub fn validate_interaction_response(method: &str, response: &serde_json::Value) -> Result<serde_json::Value> {
    let Some(obj) = response.as_object() else { bail!("Interaction response must be a JSON object"); };
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "item/tool/requestApproval" => { if !obj.contains_key("decision") { bail!("Approval response requires decision"); } Ok(response.clone()) }
        "applyPatchApproval" | "execCommandApproval" => {
            let dec = obj.get("decision").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(dec, "approved" | "approved_for_session" | "denied" | "abort") { bail!("Invalid legacy approval decision"); }
            Ok(serde_json::json!({ "decision": dec }))
        }
        "item/tool/requestUserInput" => {
            if obj.get("decision").and_then(|v| v.as_str()) == Some("cancel") {
                return Ok(response.clone());
            }
            if !obj.get("answers").map(|v| v.is_object()).unwrap_or(false) { bail!("User input response requires answers object"); }
            Ok(response.clone())
        }
        "item/permissions/requestApproval" => { if !obj.get("permissions").map(|v| v.is_object()).unwrap_or(false) { bail!("Permissions approval response requires permissions object"); } Ok(response.clone()) }
        "mcpServer/elicitation/request" => {
            let a = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(a, "accept" | "decline" | "cancel") { bail!("invalid MCP elicitation action"); }
            let content = obj.get("content");
            if a == "accept" && content.map(|v| v.is_null()).unwrap_or(true) { bail!("accepted MCP elicitation requires content"); }
            Ok(serde_json::json!({ "action": a, "content": if a == "accept" { content.cloned().unwrap_or(serde_json::Value::Null) } else { serde_json::Value::Null } }))
        }
        _ => bail!("Unsupported interaction method {method}"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicCodexInteraction {
    #[serde(rename = "id")]
    pub interaction_id: String,
    pub session_id: String,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub method: String,
    pub params: serde_json::Value,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_resolution_ms: Option<u64>,
    pub resolved: bool,
}
struct PendingInteractionEntry { public: PublicCodexInteraction, responder: Option<oneshot::Sender<serde_json::Value>> }
#[derive(Default)]
pub struct PendingInteractionRegistry { entries: Mutex<HashMap<String, PendingInteractionEntry>> }

impl PendingInteractionRegistry {
    pub fn register(&self, session_id: String, thread_id: Option<String>, turn_id: Option<String>, method: String, params: serde_json::Value) -> (PublicCodexInteraction, oneshot::Receiver<serde_json::Value>) {
        self.register_full(session_id, thread_id, turn_id, None, None, method, params)
    }

    pub fn register_full(
        &self,
        session_id: String,
        thread_id: Option<String>,
        turn_id: Option<String>,
        item_id: Option<String>,
        auto_resolution_ms: Option<u64>,
        method: String,
        params: serde_json::Value,
    ) -> (PublicCodexInteraction, oneshot::Receiver<serde_json::Value>) {
        self.register_with_prefix("cxi", session_id, thread_id, turn_id, item_id, auto_resolution_ms, method, params)
    }

    pub fn register_with_prefix(
        &self,
        prefix: &str,
        session_id: String,
        thread_id: Option<String>,
        turn_id: Option<String>,
        item_id: Option<String>,
        auto_resolution_ms: Option<u64>,
        method: String,
        params: serde_json::Value,
    ) -> (PublicCodexInteraction, oneshot::Receiver<serde_json::Value>) {
        let id = format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let public = PublicCodexInteraction { interaction_id: id.clone(), session_id, thread_id, turn_id, item_id, method, params, created_at: Utc::now().to_rfc3339(), auto_resolution_ms, resolved: false };
        let (tx, rx) = oneshot::channel();
        self.entries.lock().insert(id, PendingInteractionEntry { public: public.clone(), responder: Some(tx) });
        (public, rx)
    }

    pub fn list_for_session(&self, session_id: &str) -> Vec<PublicCodexInteraction> {
        self.entries.lock().values().filter(|e| e.public.session_id == session_id && !e.public.resolved).map(|e| e.public.clone()).collect()
    }

    pub fn pending_count(&self) -> usize { self.entries.lock().values().filter(|e| !e.public.resolved).count() }

    pub fn pending_count_for_session(&self, session_id: &str) -> usize {
        self.entries.lock().values().filter(|e| e.public.session_id == session_id && !e.public.resolved).count()
    }

    pub fn resolve(&self, session_id: &str, interaction_id: &str, response: &serde_json::Value) -> Result<PublicCodexInteraction> {
        let mut g = self.entries.lock();
        let entry = g.get_mut(interaction_id).filter(|e| e.public.session_id == session_id).ok_or_else(|| anyhow!("interaction not found"))?;
        if entry.public.resolved { bail!("interaction already resolved"); }
        let validated = validate_interaction_response(&entry.public.method, response)?;
        entry.public.resolved = true;
        if let Some(tx) = entry.responder.take() { let _ = tx.send(validated); }
        Ok(entry.public.clone())
    }

    pub fn mark_expired(&self, session_id: &str, interaction_id: &str) -> bool {
        let mut g = self.entries.lock();
        let Some(entry) = g.get_mut(interaction_id).filter(|e| e.public.session_id == session_id) else { return false };
        if entry.public.resolved { return false; }
        entry.public.resolved = true;
        entry.responder.take();
        true
    }

    pub fn decline_for_session(&self, session_id: &str) -> Vec<String> {
        let mut g = self.entries.lock();
        let mut ids = Vec::new();
        for entry in g.values_mut() {
            if entry.public.session_id == session_id && !entry.public.resolved {
                entry.public.resolved = true;
                if let Some(tx) = entry.responder.take() {
                    if let Ok(decline) = default_decline_response(&entry.public.method) {
                        let _ = tx.send(decline);
                    }
                }
                ids.push(entry.public.interaction_id.clone());
            }
        }
        ids
    }

    pub fn decline_all(&self) -> Vec<(String, String)> {
        let mut g = self.entries.lock();
        let mut out = Vec::new();
        for entry in g.values_mut() {
            if !entry.public.resolved {
                entry.public.resolved = true;
                if let Some(tx) = entry.responder.take() {
                    if let Ok(decline) = default_decline_response(&entry.public.method) {
                        let _ = tx.send(decline);
                    }
                }
                out.push((entry.public.session_id.clone(), entry.public.interaction_id.clone()));
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct CodexNotification { pub seq: u64, pub method: String, pub params: serde_json::Value }

#[derive(Debug, Clone, Default)]
pub struct ThreadStartOptions { pub cwd: String, pub model: Option<String>, pub effort: Option<String>, pub service_tier: Option<String>, pub approval_policy: Option<String>, pub sandbox_mode: Option<String>, pub codex_permission_profile: Option<String>, pub codex_approvals_reviewer: Option<String>, pub developer_instructions: Option<String>, pub config: Option<serde_json::Value> }
#[derive(Debug, Clone)]
pub struct ActiveTurnHandle { pub thread_id: String, pub turn_id: String, pub generation: u64, pub provisional: bool }
#[derive(Debug, Clone)]
pub struct CodexRpcError { pub code: i64, pub message: String, pub safe_to_retry: bool }
impl std::fmt::Display for CodexRpcError { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Codex RPC error {}: {}", self.code, self.message) } }
impl std::error::Error for CodexRpcError {}

struct SupervisorInner { stdin_tx: Option<mpsc::UnboundedSender<String>>, child: Option<Child>, generation: u64, next_id: u64, pending: HashMap<u64, oneshot::Sender<std::result::Result<serde_json::Value, CodexRpcError>>>, loaded_threads: VecDeque<String>, thread_sessions: HashMap<String, String>, active_turns: HashMap<String, ActiveTurnHandle>, stderr_tail: VecDeque<String>, binary_identity: Option<CodexBinaryIdentity>, login_revision: Option<LoginRevision>, external_identity: Option<String>, external_account: Option<String> }

/// Persistent multiplexed `codex app-server` JSON-RPC 2.0 supervisor.
pub struct CodexAppServerSupervisor {
    codex_bin: String, extra_args: Vec<String>, cwd: PathBuf, max_loaded_threads: usize,
    hub_auth_install: Option<PathBuf>, custom: Option<(CustomProvider, PathBuf)>,
    interactive_mode: AtomicBool, request_timeout: Duration, notification_seq: AtomicU64,
    notif_tx: broadcast::Sender<CodexNotification>, pub interactions: Arc<PendingInteractionRegistry>,
    store: Mutex<Option<Arc<crate::store::ServerStore>>>, inner: Arc<Mutex<SupervisorInner>>, start_lock: tokio::sync::Mutex<()>,
}

impl CodexAppServerSupervisor {
    pub fn new(codex_bin: String, extra_args: Vec<String>, cwd: PathBuf, max_loaded_threads: usize) -> Arc<Self> {
        Self::new_with_hub_auth(codex_bin, extra_args, cwd, max_loaded_threads, crate::hub_provider_auth::hub_provider_install())
    }

    pub fn new_with_hub_auth(codex_bin: String, extra_args: Vec<String>, cwd: PathBuf, max_loaded_threads: usize, hub_auth_install: Option<PathBuf>) -> Arc<Self> {
        Self::configured(codex_bin, extra_args, cwd, max_loaded_threads, hub_auth_install, None)
    }

    pub(crate) fn new_custom(codex_bin: String, cwd: PathBuf, max_threads: usize, state: &Path, provider: CustomProvider) -> Arc<Self> {
        let catalog = state.join(crate::codex_provider::DIR).join("native-models.json");
        Self::configured(codex_bin, Vec::new(), cwd, max_threads, None, Some((provider, catalog)))
    }

    fn configured(codex_bin: String, extra_args: Vec<String>, cwd: PathBuf, max_loaded_threads: usize,
        hub_auth_install: Option<PathBuf>, custom: Option<(CustomProvider, PathBuf)>) -> Arc<Self> {
        let (notif_tx, _) = broadcast::channel(1024);
        Arc::new(Self {
            codex_bin, extra_args, cwd, max_loaded_threads: max_loaded_threads.max(1), hub_auth_install, custom,
            interactive_mode: AtomicBool::new(false), request_timeout: Duration::from_secs(30),
            notification_seq: AtomicU64::new(0), notif_tx,
            interactions: Arc::new(PendingInteractionRegistry::default()),
            store: Mutex::new(None),
            inner: Arc::new(Mutex::new(SupervisorInner {
                stdin_tx: None, child: None, generation: 0, next_id: 0, pending: HashMap::new(),
                loaded_threads: VecDeque::new(), thread_sessions: HashMap::new(),
                active_turns: HashMap::new(), stderr_tail: VecDeque::new(),
                binary_identity: None, login_revision: None,
                external_identity: None, external_account: None,
            })),
            start_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn set_interactive(&self, enabled: bool) { self.interactive_mode.store(enabled, Ordering::Release); }
    pub fn attach_store(&self, store: Arc<crate::store::ServerStore>) { *self.store.lock() = Some(store); }

    pub fn sync_pending_interaction_metadata(&self, session_id: &str) {
        let Some(store) = self.store.lock().clone() else { return };
        let count = self.interactions.pending_count_for_session(session_id);
        let _ = store.set_codex_pending_interactions(session_id, count);
    }

    fn emit_interaction_requested(&self, session_id: &str, public: &PublicCodexInteraction) {
        self.sync_pending_interaction_metadata(session_id);
        let Some(store) = self.store.lock().clone() else { return };
        let mut ev = Event { event_type: "codex_interaction_requested".into(), backend: Some(Backend::Codex), ..Default::default() };
        if let Ok(val) = serde_json::to_value(public) {
            ev.extra.insert("interaction".into(), val);
        }
        let _ = store.emit_runner_event(session_id, ev, 4096);
    }

    fn emit_interaction_resolved(&self, session_id: &str, interaction_id: &str, resolution: &str) {
        let Some(store) = self.store.lock().clone() else { return };
        let mut ev = Event { event_type: "codex_interaction_resolved".into(), backend: Some(Backend::Codex), ..Default::default() };
        ev.extra.insert("interaction_id".into(), serde_json::json!(interaction_id));
        ev.extra.insert("resolution".into(), serde_json::json!(resolution));
        let _ = store.emit_runner_event(session_id, ev, 4096);
    }

    pub fn decline_pending_for_session(&self, session_id: &str) {
        let ids = self.interactions.decline_for_session(session_id);
        if ids.is_empty() { return; }
        for iid in ids {
            self.emit_interaction_resolved(session_id, &iid, "dismissed");
        }
        self.sync_pending_interaction_metadata(session_id);
    }
    pub fn generation(&self) -> u64 { self.inner.lock().generation }
    pub fn ready(&self) -> bool { self.inner.lock().stdin_tx.is_some() }
    pub fn is_thread_loaded(&self, thread_id: &str) -> bool { self.inner.lock().loaded_threads.iter().any(|t| t == thread_id) }
    pub fn active_turn_count(&self) -> usize { self.inner.lock().active_turns.len() }
    pub(crate) fn active_goal_turn(&self, store: &crate::store::ServerStore, tid: &str) -> Option<(String, String, String)> {
        self.active_bound_turn(store, tid).filter(|(_, run, _)| run.starts_with("codexgoal_"))
    }
    pub(crate) fn active_bound_turn(&self, store: &crate::store::ServerStore, tid: &str) -> Option<(String, String, String)> {
        let (sid, turn_id) = {
            let g = self.inner.lock();
            let turn = g.active_turns.get(tid)?;
            if turn.provisional || turn.generation != g.generation || turn.turn_id.is_empty() { return None; }
            (g.thread_sessions.get(tid)?.clone(), turn.turn_id.clone())
        };
        let run = store.active_run_id(&sid)?;
        let session = store.get_session(&sid).ok()??;
        (session.provider_session_id.as_deref() == Some(tid) && store.is_run_active(&sid, &run)).then_some((sid, run, turn_id))
    }
    pub fn pending_rpc_count(&self) -> usize { self.inner.lock().pending.len() }
    pub fn loaded_threads(&self) -> Vec<String> { self.inner.lock().loaded_threads.iter().cloned().collect() }
    pub fn bind_thread_session(&self, thread_id: &str, session_id: &str) { self.inner.lock().thread_sessions.insert(thread_id.to_string(), session_id.to_string()); }
    pub fn subscribe_notifications(&self) -> broadcast::Receiver<CodexNotification> { self.notif_tx.subscribe() }
    pub fn current_notification_seq(&self) -> u64 { self.notification_seq.load(Ordering::Acquire) }
    pub fn stderr_tail(&self) -> Vec<String> { self.inner.lock().stderr_tail.iter().cloned().collect() }

    fn touch_thread_lru(&self, thread_id: &str) -> Option<String> {
        let mut g = self.inner.lock();
        g.loaded_threads.retain(|t| t != thread_id);
        g.loaded_threads.push_back(thread_id.to_string());
        if g.loaded_threads.len() > self.max_loaded_threads {
            let cand = g.loaded_threads.iter().find(|t| !g.active_turns.contains_key(*t)).cloned();
            if let Some(evict) = cand { g.loaded_threads.retain(|t| t != &evict); return Some(evict); }
        }
        None
    }

    pub async fn start(self: &Arc<Self>) -> Result<()> {
        let _guard = self.start_lock.lock().await;
        if self.ready() { return Ok(()); }
        let mut cmd = Command::new(&self.codex_bin);
        if self.extra_args.is_empty() { cmd.arg("app-server"); } else { cmd.args(&self.extra_args); }
        if self.hub_auth_install.is_some() {
            cmd.args(crate::hub_provider_auth::codex_config_args());
            cmd.args(["--listen", "stdio://"]);
        }
        cmd.current_dir(&self.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        for k in SCRUBBED_ENV_KEYS { cmd.env_remove(k); }
        for (k, _) in std::env::vars() {
            if k.starts_with("ZENITHDOCK_") || k.starts_with("ZENITHBOT_")
                || (self.custom.is_some() && matches!(k.to_ascii_uppercase().as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"))
                || ((self.hub_auth_install.is_some() || self.custom.is_some())
                    && crate::hub_provider_auth::CODEX_HUB_SCRUB_ENV_KEYS
                        .iter()
                        .any(|scrub| k.eq_ignore_ascii_case(scrub)))
            {
                cmd.env_remove(k);
            }
        }
        if let Some((provider, path)) = &self.custom {
            provider.configure(&mut cmd, &self.codex_bin, path).await?;
        }
        let mut child = cmd.spawn().map_err(|e| anyhow!("Failed to spawn codex app-server: {e}"))?;
        let mut child_in = child.stdin.take().ok_or_else(|| anyhow!("missing codex stdin"))?;
        let child_out = child.stdout.take().ok_or_else(|| anyhow!("missing codex stdout"))?;
        let child_err = child.stderr.take();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let generation = {
            let mut g = self.inner.lock();
            g.generation += 1; g.stdin_tx = Some(tx); g.child = Some(child);
            g.binary_identity = codex_binary_identity(Some(&self.codex_bin));
            if self.custom.is_none() { g.login_revision = native_login_revision(None); }
            g.generation
        };
        tokio::spawn(async move { while let Some(line) = rx.recv().await { if child_in.write_all(line.as_bytes()).await.is_err() || child_in.flush().await.is_err() { break; } } });
        let err_inner = self.inner.clone();
        tokio::spawn(async move {
            if let Some(se) = child_err {
                let mut rdr = BufReader::new(se).lines();
                while let Ok(Some(line)) = rdr.next_line().await {
                    let mut g = err_inner.lock();
                    if g.stderr_tail.len() >= 64 { g.stderr_tail.pop_front(); }
                    g.stderr_tail.push_back(line);
                }
            }
        });
        let sup = self.clone();
        tokio::spawn(async move {
            let mut rdr = BufReader::new(child_out).lines();
            while let Ok(Some(line)) = rdr.next_line().await {
                let Ok(val) = serde_json::from_str::<serde_json::Value>(line.trim()) else { continue };
                if val.get("method").is_none() {
                    if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                        if let Some(w) = sup.inner.lock().pending.remove(&id) {
                            let res = match val.get("error") {
                                Some(err) => Err(CodexRpcError { code: err.get("code").and_then(|v| v.as_i64()).unwrap_or(-32000), message: err.get("message").and_then(|v| v.as_str()).unwrap_or("codex error").into(), safe_to_retry: false }),
                                None => Ok(val.get("result").cloned().unwrap_or_else(|| serde_json::json!({}))),
                            };
                            let _ = w.send(res);
                        }
                    }
                } else if let Some(req_id) = val.get("id").cloned() {
                    let (method, params, sup_req) = (val.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string(), val.get("params").cloned().unwrap_or_else(|| serde_json::json!({})), sup.clone());
                    tokio::spawn(async move {
                        let reply = if method == "account/chatgptAuthTokens/refresh" {
                            if let Some(install) = sup_req.hub_auth_install.clone() {
                                let (ext_id, ext_acct) = {
                                    let g = sup_req.inner.lock();
                                    (g.external_identity.clone(), g.external_account.clone())
                                };
                                let prev_acct = params.get("previousAccountId").and_then(|v| v.as_str());
                                let acct_ok = prev_acct.is_none() || prev_acct == ext_acct.as_deref();
                                if let (Some(id), true) = (ext_id, acct_ok) {
                                    let id_req = id.clone();
                                    match tokio::task::spawn_blocking(move || {
                                        crate::hub_provider_auth::request_codex_grant(&install, &id_req, true)
                                    })
                                    .await
                                    {
                                        Ok(Ok(grant)) => match crate::hub_provider_auth::codex_identity(&grant.access_token) {
                                            Ok(new_id) if new_id == id => Ok(serde_json::json!({
                                                "accessToken": grant.access_token,
                                                "chatgptAccountId": grant.chatgpt_account_id,
                                            })),
                                            _ => Err(anyhow!("{}", crate::hub_provider_auth::FAILURE)),
                                        },
                                        _ => Err(anyhow!("{}", crate::hub_provider_auth::FAILURE)),
                                    }
                                } else {
                                    Err(anyhow!("{}", crate::hub_provider_auth::FAILURE))
                                }
                            } else {
                                default_decline_response(&method)
                            }
                        } else if sup_req.interactive_mode.load(Ordering::Acquire) && CODEX_INTERACTION_METHODS.contains(&method.as_str()) {
                            let tid = params.get("threadId").or_else(|| params.get("thread_id")).and_then(|v| v.as_str()).map(ToString::to_string);
                            let turn_id = params.get("turnId").or_else(|| params.get("turn_id")).and_then(|v| v.as_str()).map(ToString::to_string);
                            let item_id = params.get("itemId").or_else(|| params.get("item_id")).and_then(|v| v.as_str()).map(ToString::to_string);
                            let auto_resolution_ms = params.get("autoResolutionMs").and_then(|v| v.as_u64());
                            let sid_opt = tid.as_deref().and_then(|t| sup_req.inner.lock().thread_sessions.get(t).cloned());
                            if let Some(sid) = sid_opt {
                                let (public, rx) = sup_req.interactions.register_full(sid.clone(), tid, turn_id, item_id, auto_resolution_ms, method.clone(), params);
                                let iid = public.interaction_id.clone();
                                sup_req.emit_interaction_requested(&sid, &public);
                                let wait_dur = if method == "item/tool/requestUserInput" {
                                    auto_resolution_ms.map(|ms| Duration::from_millis(ms.max(1))).unwrap_or(Duration::from_secs(600))
                                } else {
                                    Duration::from_secs(600)
                                };
                                let outcome = match tokio::time::timeout(wait_dur, rx).await {
                                    Ok(Ok(res)) => Ok(res),
                                    _ => {
                                        if sup_req.interactions.mark_expired(&sid, &iid) {
                                            sup_req.emit_interaction_resolved(&sid, &iid, "dismissed");
                                        }
                                        default_decline_response(&method)
                                    }
                                };
                                sup_req.sync_pending_interaction_metadata(&sid);
                                outcome
                            } else {
                                default_decline_response(&method)
                            }
                        } else { default_decline_response(&method) };
                        let env = match reply {
                            Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "result": result }),
                            Err(e) => serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "error": { "code": -32601, "message": e.to_string() } }),
                        };
                        if let Some(tx) = sup_req.inner.lock().stdin_tx.clone() { let _ = tx.send(format!("{env}\n")); }
                    });
                } else {
                    let (method, params) = (val.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string(), val.get("params").cloned().unwrap_or_else(|| serde_json::json!({})));
                    let seq = sup.notification_seq.fetch_add(1, Ordering::AcqRel) + 1;
                    if method == "turn/started" {
                        if let (Some(tid), Some(turn_id)) = (params.get("threadId").and_then(|v| v.as_str()), params.pointer("/turn/id").or_else(|| params.get("turnId")).and_then(|v| v.as_str())) {
                            // A native goal starts turns without a turn/start RPC or provisional handle.
                            let mut g = sup.inner.lock();
                            if g.generation == generation && (g.active_turns.contains_key(tid) || g.thread_sessions.contains_key(tid)) {
                                g.active_turns.insert(tid.to_owned(), ActiveTurnHandle {
                                    thread_id: tid.to_owned(), turn_id: turn_id.to_owned(), generation, provisional: false,
                                });
                            }
                        }
                    } else if method == "turn/completed" || method == "turn/failed" {
                        if let Some(tid) = params.get("threadId").and_then(|v| v.as_str()) { sup.inner.lock().active_turns.remove(tid); }
                    }
                    let _ = sup.notif_tx.send(CodexNotification { seq, method, params });
                }
            }
            let mut g = sup.inner.lock();
            if g.generation == generation {
                g.stdin_tx = None;
                for (_, w) in g.pending.drain() { let _ = w.send(Err(CodexRpcError { code: -32000, message: "codex app-server disconnected".into(), safe_to_retry: false })); }
                g.active_turns.clear();
            }
            drop(g);
            let mut declined_sessions = std::collections::HashSet::new();
            for (sid, iid) in sup.interactions.decline_all() {
                sup.emit_interaction_resolved(&sid, &iid, "dismissed");
                declined_sessions.insert(sid);
            }
            for sid in declined_sessions {
                sup.sync_pending_interaction_metadata(&sid);
            }
        });
        if let Err(e) = async {
            let _ = self.request_raw("initialize", serde_json::json!({ "clientInfo": { "name": "AgentsServer", "version": "2.0.0" }, "capabilities": { "experimentalApi": true, "mcpServerOpenaiFormElicitation": true } }), Duration::from_secs(30)).await?;
            let _ = self.notify("initialized", serde_json::json!({})).await?;
            if let Some(install) = self.hub_auth_install.clone() {
                // Verify managed settings have not redirected the native endpoint or credential store before submitting a Hub token.
                let cfg_reply = self.request_raw("config/read", serde_json::json!({ "includeLayers": false }), Duration::from_secs(15)).await?;
                let effective = cfg_reply.get("config").and_then(|v| v.as_object())
                    .ok_or_else(|| anyhow!("{}", crate::hub_provider_auth::FAILURE))?;
                for (k, expected) in crate::hub_provider_auth::CODEX_CONFIG {
                    if effective.get(*k).and_then(|v| v.as_str()) != Some(*expected) {
                        bail!("{}", crate::hub_provider_auth::FAILURE);
                    }
                }
                let prev = self.inner.lock().external_identity.clone().unwrap_or_default();
                let grant = tokio::task::spawn_blocking(move || {
                    crate::hub_provider_auth::request_codex_grant(&install, &prev, false)
                })
                .await
                .map_err(|_| anyhow!("{}", crate::hub_provider_auth::FAILURE))?
                .map_err(|e| anyhow!("{e}"))?;
                let identity = crate::hub_provider_auth::codex_identity(&grant.access_token)
                    .map_err(|e| anyhow!("{e}"))?;
                {
                    let mut g = self.inner.lock();
                    g.external_account = Some(grant.chatgpt_account_id.clone());
                    g.external_identity = Some(identity.clone());
                    g.login_revision = Some(LoginRevision(identity.into_bytes()));
                }
                let _ = self.request_raw(
                    "account/login/start",
                    serde_json::json!({
                        "type": "chatgptAuthTokens",
                        "accessToken": grant.access_token,
                        "chatgptAccountId": grant.chatgpt_account_id,
                    }),
                    Duration::from_secs(15),
                ).await?;
            }
            Ok::<(), anyhow::Error>(())
        }.await {
            self.close().await;
            return Err(e);
        }
        Ok(())
    }

    pub async fn close(&self) {
        let child = {
            let mut g = self.inner.lock();
            g.stdin_tx = None;
            g.loaded_threads.clear();
            g.active_turns.clear();
            for (_, w) in g.pending.drain() { let _ = w.send(Err(CodexRpcError { code: -32000, message: "codex app-server closed".into(), safe_to_retry: false })); }
            g.child.take()
        };
        if let Some(mut c) = child { let _ = c.kill().await; let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await; }
    }

    pub async fn retire_generation(&self, expected: u64) -> bool {
        if self.generation() != expected { return false; }
        self.close().await;
        true
    }

    pub async fn notify(&self, method: &str, params: serde_json::Value) -> Result<()> {
        let tx = self.inner.lock().stdin_tx.clone().ok_or_else(|| anyhow!("codex app-server not started"))?;
        tx.send(format!("{}\n", serde_json::json!({ "jsonrpc": "2.0", "method": method, "params": params }))).map_err(|_| anyhow!("stdin closed"))
    }

    async fn request_raw(&self, method: &str, params: serde_json::Value, timeout: Duration) -> std::result::Result<serde_json::Value, CodexRpcError> {
        let (req_id, tx, rx) = {
            let mut g = self.inner.lock();
            let Some(stdin_tx) = g.stdin_tx.clone() else { return Err(CodexRpcError { code: -32000, message: "not started".into(), safe_to_retry: true }); };
            g.next_id += 1;
            let id = g.next_id;
            let (otx, orx) = oneshot::channel();
            g.pending.insert(id, otx);
            (id, stdin_tx, orx)
        };
        if tx.send(format!("{}\n", serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "method": method, "params": params }))).is_err() {
            self.inner.lock().pending.remove(&req_id);
            return Err(CodexRpcError { code: -32000, message: "stdin closed".into(), safe_to_retry: true });
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(CodexRpcError { code: -32000, message: "disconnected".into(), safe_to_retry: false }),
            Err(_) => { self.inner.lock().pending.remove(&req_id); Err(CodexRpcError { code: -32001, message: format!("timeout: {method}"), safe_to_retry: false }) }
        }
    }

    pub async fn request(self: &Arc<Self>, method: &str, mut params: serde_json::Value) -> std::result::Result<serde_json::Value, CodexRpcError> {
        if !self.ready() { self.start().await.map_err(|e| CodexRpcError { code: -32000, message: e.to_string(), safe_to_retry: true })?; }
        if let Some((provider, _)) = &self.custom {
            if matches!(method, "thread/start" | "thread/resume" | "thread/fork") {
                // Project layers can change the shell policy per cwd. Keep their exclusions, too.
                let config = self.request_raw("config/read", serde_json::json!({
                    "includeLayers":false, "cwd":params.get("cwd").cloned().unwrap_or_else(|| serde_json::json!(self.cwd))
                }), self.request_timeout).await?;
                provider.apply_thread(&config["config"], &mut params)
                    .map_err(|e| CodexRpcError { code: -32000, message:e.to_string(), safe_to_retry:false })?;
                let reply = self.request_raw(method, params, self.request_timeout).await?;
                if reply.get("modelProvider").or_else(|| reply.pointer("/thread/modelProvider")).and_then(|v| v.as_str()) != Some(PROVIDER_ID) {
                    return Err(CodexRpcError { code:-32000, message:"Codex did not confirm the custom provider.".into(), safe_to_retry:false });
                }
                return Ok(reply);
            }
        }
        self.request_raw(method, params, self.request_timeout).await
    }

    fn merge_thread_config(&self, caller_config: Option<serde_json::Value>) -> Option<serde_json::Value> {
        let caller_obj = caller_config.and_then(|v| v.as_object().cloned());
        let mcp_enabled_key = format!(
            "mcp_servers.{}.enabled",
            crate::provider_mcp::CODEX_PROVIDER_MCP_SERVER_NAME
        );
        // load-bearing: side chats explicitly disable the run-bound provider MCP server so they
        // remain read-only; all other store-backed thread/start, thread/resume, and thread/fork
        // calls must carry the MCP config or Codex drops the namespace on loaded/forked threads.
        let caller_disables_provider_mcp = caller_obj
            .as_ref()
            .and_then(|obj| obj.get(&mcp_enabled_key))
            .and_then(|v| v.as_bool())
            == Some(false);
        let mut merged = serde_json::Map::new();
        if !caller_disables_provider_mcp {
            if let Some(store) = self.store.lock().clone() {
                for (k, v) in crate::provider_mcp::codex_provider_mcp_config(&store.http_origin()) {
                    merged.insert(k, v);
                }
            }
        }
        if let Some(obj) = caller_obj {
            for (k, v) in obj {
                merged.insert(k, v);
            }
        }
        if self.hub_auth_install.is_some() {
            for (k, v) in crate::hub_provider_auth::codex_config_json() {
                merged.insert(k, v);
            }
        }
        (!merged.is_empty()).then_some(serde_json::Value::Object(merged))
    }

    pub async fn start_thread(self: &Arc<Self>, opts: ThreadStartOptions) -> Result<String> {
        let mut p = serde_json::Map::from_iter([("cwd".into(), serde_json::json!(opts.cwd))]);
        for (k, v) in [
            ("model", opts.model), ("effort", opts.effort), ("serviceTier", opts.service_tier),
            ("approvalPolicy", opts.approval_policy), ("sandbox", opts.sandbox_mode),
            ("permissionProfile", opts.codex_permission_profile), ("approvalsReviewer", opts.codex_approvals_reviewer),
            ("developerInstructions", opts.developer_instructions),
        ] { if let Some(val) = v { p.insert(k.into(), serde_json::json!(val)); } }
        if let Some(cfg) = self.merge_thread_config(opts.config) {
            p.insert("config".into(), cfg);
        }
        let res = self.request("thread/start", serde_json::Value::Object(p)).await?;
        let tid = res.pointer("/thread/id").or_else(|| res.get("threadId")).and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing thread id"))?.to_string();
        if let Some(evict) = self.touch_thread_lru(&tid) { let _ = self.unsubscribe_thread(&evict).await; }
        Ok(tid)
    }

    pub async fn resume_thread(self: &Arc<Self>, thread_id: &str, overrides: serde_json::Value) -> Result<String> {
        let mut p = overrides.as_object().cloned().unwrap_or_default();
        p.insert("threadId".into(), serde_json::json!(thread_id));
        if let Some(cfg) = self.merge_thread_config(p.remove("config")) {
            p.insert("config".into(), cfg);
        }
        let res = self.request("thread/resume", serde_json::Value::Object(p)).await?;
        let tid = res.pointer("/thread/id").or_else(|| res.get("threadId")).and_then(|v| v.as_str()).unwrap_or(thread_id).to_string();
        if let Some(evict) = self.touch_thread_lru(&tid) { let _ = self.unsubscribe_thread(&evict).await; }
        Ok(tid)
    }

    pub async fn fork_thread(self: &Arc<Self>, source_thread_id: &str, overrides: serde_json::Value) -> Result<String> {
        let mut p = overrides.as_object().cloned().unwrap_or_default();
        p.insert("threadId".into(), serde_json::json!(source_thread_id));
        if let Some(cfg) = self.merge_thread_config(p.remove("config")) {
            p.insert("config".into(), cfg);
        }
        let res = self.request("thread/fork", serde_json::Value::Object(p)).await?;
        let tid = res.pointer("/thread/id").or_else(|| res.get("threadId")).and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing fork thread id"))?.to_string();
        if let Some(evict) = self.touch_thread_lru(&tid) { let _ = self.unsubscribe_thread(&evict).await; }
        Ok(tid)
    }

    pub async fn inject_items(self: &Arc<Self>, thread_id: &str, items: Vec<serde_json::Value>) -> Result<()> {
        self.request("thread/inject_items", serde_json::json!({ "threadId": thread_id, "items": items })).await?;
        Ok(())
    }

    pub async fn list_skills(self: &Arc<Self>, cwd: &str, force_reload: bool) -> Result<serde_json::Value> {
        Ok(self.request("skills/list", serde_json::json!({ "cwds": [cwd], "forceReload": force_reload })).await?)
    }

    pub async fn rollback_thread(self: &Arc<Self>, thread_id: &str, num_turns: u32) -> Result<serde_json::Value> {
        Ok(self.request("thread/rollback", serde_json::json!({ "threadId": thread_id, "numTurns": num_turns })).await?)
    }

    /// Revert a Codex thread in place before `before_turn_id` (`codex-cli >= 0.174`).
    pub async fn revert_thread(self: &Arc<Self>, thread_id: &str, before_turn_id: &str) -> Result<serde_json::Value> {
        Ok(self.request("thread/revert", serde_json::json!({ "threadId": thread_id, "beforeTurnId": before_turn_id })).await?)
    }

    /// List turn IDs in chronological (ascending) order for `thread_id`.
    /// Uses `thread/turns/list` (paginated) and falls back to `thread/read` (`includeTurns: true`).
    pub async fn list_thread_turns(self: &Arc<Self>, thread_id: &str) -> Result<Vec<String>> {
        let mut turn_ids = Vec::new();
        let mut cursor: Option<String> = None;
        let mut list_ok = false;
        for _ in 0..50 {
            let mut params = serde_json::json!({
                "threadId": thread_id,
                "sortDirection": "asc",
                "itemsView": "summary",
            });
            if let Some(ref c) = cursor {
                params["cursor"] = serde_json::json!(c);
            }
            match self.request("thread/turns/list", params).await {
                Ok(res) => {
                    list_ok = true;
                    if let Some(arr) = res.get("data").and_then(|v| v.as_array()) {
                        for item in arr {
                            if let Some(id) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                                turn_ids.push(id.to_string());
                            }
                        }
                    }
                    cursor = res
                        .get("nextCursor")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    if cursor.is_none() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if list_ok {
            return Ok(turn_ids);
        }
        let read = self
            .request(
                "thread/read",
                serde_json::json!({ "threadId": thread_id, "includeTurns": true }),
            )
            .await?;
        if let Some(arr) = read.pointer("/thread/turns").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(id) = item.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    turn_ids.push(id.to_string());
                }
            }
        }
        Ok(turn_ids)
    }

    pub async fn compact_thread(self: &Arc<Self>, thread_id: &str) -> Result<()> {
        let _ = self.request("thread/compact/start", serde_json::json!({ "threadId": thread_id })).await?;
        Ok(())
    }

    pub async fn unsubscribe_thread(self: &Arc<Self>, thread_id: &str) -> Result<String> {
        let res = self.request("thread/unsubscribe", serde_json::json!({ "threadId": thread_id })).await?;
        self.inner.lock().loaded_threads.retain(|t| t != thread_id);
        Ok(res.get("status").and_then(|v| v.as_str()).unwrap_or("unsubscribed").to_string())
    }

    /// Ambiguous-start reconciled `turn/start`: retains provisional ownership on non-retryable failures.
    pub async fn start_turn(self: &Arc<Self>, thread_id: &str, input_items: Vec<serde_json::Value>, overrides: serde_json::Value) -> Result<ActiveTurnHandle> {
        if !self.ready() { self.start().await?; }
        let gen = self.generation();
        {
            let mut g = self.inner.lock();
            if g.active_turns.contains_key(thread_id) { bail!("thread {thread_id} already has an active turn"); }
            g.active_turns.insert(thread_id.to_string(), ActiveTurnHandle { thread_id: thread_id.to_string(), turn_id: String::new(), generation: gen, provisional: true });
        }
        let mut p = overrides.as_object().cloned().unwrap_or_default();
        p.insert("threadId".into(), serde_json::json!(thread_id));
        p.insert("input".into(), serde_json::json!(input_items));
        match self.request_raw("turn/start", serde_json::Value::Object(p), self.request_timeout).await {
            Ok(res) => {
                let tid = res.pointer("/turn/id").or_else(|| res.get("turnId")).and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing turn id"))?.to_string();
                let handle = ActiveTurnHandle { thread_id: thread_id.to_string(), turn_id: tid, generation: gen, provisional: false };
                self.inner.lock().active_turns.insert(thread_id.to_string(), handle.clone());
                Ok(handle)
            }
            Err(err) => {
                if err.safe_to_retry { self.inner.lock().active_turns.remove(thread_id); }
                Err(err.into())
            }
        }
    }

    /// Steer an active turn and capture exact receive-order notification watermark.
    pub async fn steer_turn_with_watermark(self: &Arc<Self>, thread_id: &str, expected_turn_id: &str, input_items: Vec<serde_json::Value>) -> Result<(String, u64)> {
        let res = self.request("turn/steer", serde_json::json!({ "threadId": thread_id, "expectedTurnId": expected_turn_id, "input": input_items })).await?;
        let watermark = self.current_notification_seq();
        let resolved = res.get("turnId").and_then(|v| v.as_str()).unwrap_or("");
        if resolved != expected_turn_id { bail!("turn/steer returned unexpected turn id {resolved}"); }
        Ok((resolved.to_string(), watermark))
    }

    pub async fn interrupt_turn(self: &Arc<Self>, thread_id: &str, turn_id: &str) -> Result<()> {
        let _ = self.request("turn/interrupt", serde_json::json!({ "threadId": thread_id, "turnId": turn_id })).await?;
        Ok(())
    }

    pub fn release_turn(&self, thread_id: &str) { self.inner.lock().active_turns.remove(thread_id); }
}

// ---------------------------------------------------------------------------
// Global Manager Pool & Hot Binary / Login Handoff (`RETIRED_MANAGERS`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ManagerPoolState {
    active: Option<Arc<CodexAppServerSupervisor>>,
    // Credential selection is process-wide in Codex. Sharing across revisions would redirect resumed threads.
    custom: HashMap<(PathBuf, String), Arc<CodexAppServerSupervisor>>,
    retired: Vec<Arc<CodexAppServerSupervisor>>, last_binary_identity: Option<CodexBinaryIdentity>,
    last_binary_checked_at: Option<Instant>, last_login_revision: Option<LoginRevision>,
}
fn manager_pool() -> &'static Mutex<ManagerPoolState> { static POOL: OnceLock<Mutex<ManagerPoolState>> = OnceLock::new(); POOL.get_or_init(|| Mutex::new(ManagerPoolState::default())) }
pub fn set_active_codex_manager(manager: Arc<CodexAppServerSupervisor>) { manager_pool().lock().active = Some(manager); }
pub fn active_codex_manager() -> Option<Arc<CodexAppServerSupervisor>> { manager_pool().lock().active.clone() }
pub fn retired_codex_manager_count() -> usize { manager_pool().lock().retired.len() }

pub(crate) fn active_codex_manager_for(store: &crate::store::ServerStore, session: &agentsdock_proto::Session) -> Option<Arc<CodexAppServerSupervisor>> {
    if session.codex_provider.as_deref() != Some("custom") { return active_codex_manager(); }
    let revision = session.extra.get("codex_provider_revision")?.as_str()?;
    manager_pool().lock().custom.get(&(store.state_dir().to_owned(), revision.to_owned())).cloned()
}

pub(crate) fn custom_manager(state: &Path, bin: String, cwd: PathBuf, provider: CustomProvider) -> Arc<CodexAppServerSupervisor> {
    manager_pool().lock().custom.entry((state.to_owned(), provider.credential_id.clone()))
        .or_insert_with(|| CodexAppServerSupervisor::new_custom(bin, cwd, 16, state, provider)).clone()
}

pub(crate) fn custom_goal_turn(store: &crate::store::ServerStore, tid: &str) -> Option<(String, String, String)> {
    let managers: Vec<_> = manager_pool().lock().custom.iter()
        .filter(|((path, _), _)| path == store.state_dir()).map(|(_, manager)| manager.clone()).collect();
    managers.iter().find_map(|m| m.active_goal_turn(store, tid))
}

pub async fn refresh_codex_app_server_binary(force: bool) -> bool {
    if !{ let g = manager_pool().lock(); force || g.last_binary_checked_at.map(|t| t.elapsed() >= Duration::from_secs(30)).unwrap_or(true) } { return false; }
    let bin = active_codex_manager().map(|m| m.codex_bin.clone());
    let Some(identity) = tokio::task::spawn_blocking(move || codex_binary_identity(bin.as_deref())).await.ok().flatten() else { return false; };
    let rotated = {
        let mut g = manager_pool().lock();
        g.last_binary_checked_at = Some(Instant::now());
        let prev = g.last_binary_identity.replace(identity.clone());
        let superseded = g.active.as_ref().map(|m| m.inner.lock().binary_identity.clone().or(prev).map(|l| l != identity).unwrap_or(false)).unwrap_or(false);
        if superseded { if let Some(old) = g.active.take() { g.retired.push(old); } true } else { false }
    };
    drain_retired_codex_managers().await;
    rotated
}

pub async fn refresh_codex_app_server_login(request_handoff: bool) -> bool {
    let rev = if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
        tokio::task::spawn_blocking(move || {
            let grant = crate::hub_provider_auth::request_codex_grant(&install, "", false).ok()?;
            let id = crate::hub_provider_auth::codex_identity(&grant.access_token).ok()?;
            Some(LoginRevision(id.into_bytes()))
        })
        .await
        .ok()
        .flatten()
    } else {
        tokio::task::spawn_blocking(|| native_login_revision(None)).await.ok().flatten()
    };
    let rotated = {
        let mut g = manager_pool().lock();
        let prev = g.last_login_revision.clone();
        g.last_login_revision = rev.clone();
        let retire = (request_handoff && g.active.is_some())
            || rev.as_ref().map(|cur| g.active.as_ref().map(|m| m.inner.lock().login_revision.clone().or(prev).as_ref() != Some(cur)).unwrap_or(false)).unwrap_or(false);
        if retire { if let Some(old) = g.active.take() { g.retired.push(old); } true } else { false }
    };
    drain_retired_codex_managers().await;
    rotated
}

pub async fn drain_retired_codex_managers() -> usize {
    let mut drained = 0usize;
    let retired = manager_pool().lock().retired.clone();
    for mgr in retired {
        if mgr.active_turn_count() > 0 || mgr.pending_rpc_count() > 0 || mgr.interactions.pending_count() > 0 { continue; }
        for tid in mgr.loaded_threads() { let _ = tokio::time::timeout(Duration::from_secs(5), mgr.unsubscribe_thread(&tid)).await; }
        if mgr.active_turn_count() > 0 || mgr.pending_rpc_count() > 0 || mgr.interactions.pending_count() > 0 { continue; }
        mgr.close().await;
        manager_pool().lock().retired.retain(|m| !Arc::ptr_eq(m, &mgr));
        drained += 1;
    }
    drained
}

pub struct CodexEventProjector {
    run_id: String,
    reasoning_summary_after_seq: HashMap<String, i64>,
    reasoning_summary_buf: HashMap<String, String>,
    reasoning_plaintext_after_seq: HashMap<String, i64>,
    reasoning_plaintext_buf: HashMap<String, String>,
    assistant_deltas: HashMap<String, String>,
    plan_buf: HashMap<String, String>,
    pending_unknown_message: Option<(String, String)>,
    open_tools: HashMap<String, serde_json::Value>,
}
impl CodexEventProjector {
    pub fn new(run_id: String) -> Self {
        Self {
            run_id,
            reasoning_summary_after_seq: HashMap::new(),
            reasoning_summary_buf: HashMap::new(),
            reasoning_plaintext_after_seq: HashMap::new(),
            reasoning_plaintext_buf: HashMap::new(),
            assistant_deltas: HashMap::new(),
            plan_buf: HashMap::new(),
            pending_unknown_message: None,
            open_tools: HashMap::new(),
        }
    }

    fn flush_pending_unknown(&mut self, final_answer: bool, out: &mut Vec<Event>) {
        let Some((item_id, text)) = self.pending_unknown_message.take() else {
            return;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let item_id_opt = (!item_id.is_empty()).then_some(item_id);
        if final_answer {
            out.push(Event {
                event_type: "assistant_text".into(),
                run_id: Some(self.run_id.clone()),
                backend: Some(Backend::Codex),
                phase: Some("final_answer".into()),
                text: Some(trimmed.to_string()),
                item_id: item_id_opt,
                ..Default::default()
            });
        } else {
            out.push(Event {
                event_type: "reasoning_summary".into(),
                run_id: Some(self.run_id.clone()),
                backend: Some(Backend::Codex),
                phase: Some("commentary".into()),
                text: Some(trimmed.to_string()),
                item_id: item_id_opt,
                ..Default::default()
            });
        }
    }

    pub fn flush_interrupted(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        self.flush_pending_unknown(false, &mut out);
        self.assistant_deltas.clear();
        self.plan_buf.clear();
        self.reasoning_summary_buf.clear();
        self.reasoning_plaintext_buf.clear();
        out
    }

    pub fn project(&mut self, notif: &CodexNotification, current_seq: i64) -> Vec<Event> {
        let mut out = Vec::new();
        match notif.method.as_str() {
            "turn/completed" | "turn/failed" => {
                let turn_error = notif.params.pointer("/turn/error").filter(|e| !e.is_null());
                let status = notif.params.pointer("/turn/status").and_then(|s| s.as_str()).unwrap_or("");
                let is_interrupted = status == "interrupted";
                let is_failed = notif.method == "turn/failed" || turn_error.is_some() || status == "failed";
                self.flush_pending_unknown(!is_failed && !is_interrupted, &mut out);
                self.assistant_deltas.clear();
                self.plan_buf.clear();
                self.reasoning_summary_buf.clear();
                self.reasoning_plaintext_buf.clear();
                if is_failed {
                    let message = turn_error.or_else(|| notif.params.get("error"))
                        .and_then(|e| e.get("message").and_then(|s| s.as_str()).or_else(|| e.as_str()))
                        .or_else(|| notif.params.get("message").and_then(|s| s.as_str()))
                        .unwrap_or("Codex turn failed");
                    out.push(Event { event_type: "error".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), message: Some(message.to_string()), ..Default::default() });
                }
            }
            "item/agentMessage/delta" => {
                // Buffer per itemId instead of emitting durable per-token assistant_text rows:
                // Codex phase (commentary vs final_answer) is authoritative on item/completed.
                let delta = notif.params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                let item_id = notif.params.get("itemId").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() && !item_id.is_empty() {
                    self.assistant_deltas.entry(item_id.to_string()).or_default().push_str(delta);
                }
            }
            "item/plan/delta" => {
                let delta = notif.params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                let item_id = notif.params.get("itemId").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() && !item_id.is_empty() {
                    self.plan_buf.entry(item_id.to_string()).or_default().push_str(delta);
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/summaryPartAdded" => {
                let delta = notif.params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() {
                    let item_id = notif.params.get("itemId").and_then(|v| v.as_str()).unwrap_or("codex-reason").to_string();
                    let after = *self.reasoning_summary_after_seq.entry(item_id.clone()).or_insert(current_seq);
                    self.reasoning_summary_buf.entry(item_id.clone()).or_default().push_str(delta);
                    out.push(Event { event_type: "reasoning_delta".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), phase: Some("summary".into()), text: Some(delta.to_string()), item_id: Some(item_id), reasoning_after_seq: Some(after), ..Default::default() });
                }
            }
            "item/reasoning/textDelta" => {
                let delta = notif.params.get("delta").and_then(|v| v.as_str()).unwrap_or("");
                if !delta.is_empty() {
                    let item_id = notif.params.get("itemId").and_then(|v| v.as_str()).unwrap_or("codex-reason").to_string();
                    let after = *self.reasoning_plaintext_after_seq.entry(item_id.clone()).or_insert(current_seq);
                    self.reasoning_plaintext_buf.entry(item_id.clone()).or_default().push_str(delta);
                    out.push(Event { event_type: "reasoning_delta".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), phase: Some("reasoning".into()), text: Some(delta.to_string()), item_id: Some(item_id), reasoning_after_seq: Some(after), ..Default::default() });
                }
            }
            "item/started" => {
                let item = notif.params.get("item").unwrap_or(&notif.params);
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(kind, "commandExecution" | "fileChange" | "mcpToolCall" | "webSearch") {
                    self.flush_pending_unknown(false, &mut out);
                    let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("tool").to_string();
                    let name = item.get("tool").or_else(|| item.get("name")).and_then(|v| v.as_str()).unwrap_or(kind).to_string();
                    let input = item.get("arguments").or_else(|| item.get("input")).cloned().unwrap_or_else(|| serde_json::json!({ "command": item.get("command").cloned().unwrap_or(serde_json::Value::Null) }));
                    let tool = serde_json::json!({ "id": id, "name": name, "title": name, "input": input });
                    self.open_tools.insert(id.clone(), tool.clone());
                    out.push(Event { event_type: "tool_started".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), tool_id: Some(id), tool_name: Some(name), tool_input: Some(input), tool: Some(tool), ..Default::default() });
                }
            }
            "item/completed" => {
                let item = notif.params.get("item").unwrap_or(&notif.params);
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if kind == "agentMessage" {
                    let buffered = self.assistant_deltas.remove(&id).unwrap_or_default();
                    let raw_text = item
                        .get("text")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or(buffered);
                    let text = raw_text.trim().to_string();
                    let phase = item.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                    if !text.is_empty() {
                        let item_id_opt = (!id.is_empty()).then_some(id.clone());
                        if phase == "commentary" {
                            self.flush_pending_unknown(false, &mut out);
                            out.push(Event {
                                event_type: "reasoning_summary".into(),
                                run_id: Some(self.run_id.clone()),
                                backend: Some(Backend::Codex),
                                phase: Some("commentary".into()),
                                text: Some(text),
                                item_id: item_id_opt,
                                ..Default::default()
                            });
                        } else if phase == "final_answer" {
                            self.flush_pending_unknown(false, &mut out);
                            out.push(Event {
                                event_type: "assistant_text".into(),
                                run_id: Some(self.run_id.clone()),
                                backend: Some(Backend::Codex),
                                phase: Some("final_answer".into()),
                                text: Some(text),
                                item_id: item_id_opt,
                                ..Default::default()
                            });
                        } else {
                            self.flush_pending_unknown(false, &mut out);
                            self.pending_unknown_message = Some((id, text));
                        }
                    }
                } else if kind == "reasoning" {
                    self.flush_pending_unknown(false, &mut out);
                    let summary_after = self.reasoning_summary_after_seq.remove(&id);
                    let plaintext_after = self.reasoning_plaintext_after_seq.remove(&id);
                    let buffered_summary = self.reasoning_summary_buf.remove(&id).unwrap_or_default();
                    let buffered_plaintext = self.reasoning_plaintext_buf.remove(&id).unwrap_or_default();

                    let authoritative_summary = item
                        .get("summary")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|entry| {
                                    entry
                                        .as_str()
                                        .or_else(|| {
                                            entry
                                                .get("text")
                                                .or_else(|| entry.get("summary_text"))
                                                .and_then(|s| s.as_str())
                                        })
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    let summary_text = if !authoritative_summary.is_empty() {
                        authoritative_summary
                    } else {
                        buffered_summary.trim().to_string()
                    };

                    // Never read encrypted_content; read only explicitly exposed plaintext fields.
                    let authoritative_plaintext = if let Some(s) = item.get("text").and_then(|v| v.as_str()) {
                        s.trim().to_string()
                    } else if let Some(arr) = item.get("text").and_then(|v| v.as_array()) {
                        arr.iter()
                            .filter_map(|s| s.as_str().map(str::trim).filter(|t| !t.is_empty()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else if let Some(arr) = item.get("content").and_then(|v| v.as_array()) {
                        arr.iter()
                            .filter_map(|entry| {
                                entry
                                    .as_str()
                                    .or_else(|| {
                                        (entry.get("type").and_then(|t| t.as_str()) == Some("reasoning_text"))
                                            .then(|| entry.get("text").and_then(|s| s.as_str()))
                                            .flatten()
                                    })
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty())
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    };
                    let plaintext_text = if !authoritative_plaintext.is_empty() {
                        authoritative_plaintext
                    } else {
                        buffered_plaintext.trim().to_string()
                    };

                    if !plaintext_text.is_empty() {
                        out.push(Event {
                            event_type: "reasoning_summary".into(),
                            run_id: Some(self.run_id.clone()),
                            backend: Some(Backend::Codex),
                            phase: Some("reasoning".into()),
                            text: Some(plaintext_text),
                            item_id: Some(id.clone()),
                            reasoning_after_seq: Some(plaintext_after.unwrap_or(current_seq)),
                            ..Default::default()
                        });
                    }
                    if !summary_text.is_empty() {
                        out.push(Event {
                            event_type: "reasoning_summary".into(),
                            run_id: Some(self.run_id.clone()),
                            backend: Some(Backend::Codex),
                            phase: Some("summary".into()),
                            text: Some(summary_text),
                            item_id: Some(id.clone()),
                            reasoning_after_seq: Some(summary_after.unwrap_or(current_seq)),
                            ..Default::default()
                        });
                    }
                    out.push(Event {
                        event_type: "reasoning_done".into(),
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Codex),
                        item_id: Some(id),
                        reasoning_after_seq: Some(summary_after.or(plaintext_after).unwrap_or(current_seq)),
                        ..Default::default()
                    });
                } else if kind == "plan" {
                    self.flush_pending_unknown(false, &mut out);
                    let buffered = self.plan_buf.remove(&id).unwrap_or_default();
                    let text = item
                        .get("text")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| buffered.trim().to_string());
                    if !text.is_empty() {
                        out.push(Event {
                            event_type: "reasoning_summary".into(),
                            run_id: Some(self.run_id.clone()),
                            backend: Some(Backend::Codex),
                            phase: Some("plan".into()),
                            text: Some(text),
                            item_id: (!id.is_empty()).then_some(id),
                            ..Default::default()
                        });
                    }
                } else if let Some(tool) = self.open_tools.remove(&id) {
                    let exit_code = item.get("exitCode").and_then(|v| v.as_i64()).map(|c| c as i32)
                        .or_else(|| Some(if item.get("status").and_then(|v| v.as_str()) == Some("failed") { 1 } else { 0 }));
                    let output = item.get("aggregatedOutput").or_else(|| item.get("output")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    out.push(Event { event_type: "tool_finished".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), tool_id: Some(id), tool_name: tool.get("name").and_then(|v| v.as_str()).map(ToString::to_string), tool: Some(tool), output: Some(output), exit_code, is_error: exit_code.map(|c| c != 0), ..Default::default() });
                }
            }
            "thread/tokenUsage/updated" => {
                let usage = notif.params.get("tokenUsage").unwrap_or(&notif.params);
                let mut ev = Event { event_type: "provider_runtime_changed".into(), run_id: Some(self.run_id.clone()), backend: Some(Backend::Codex), ..Default::default() };
                ev.extra.insert("ephemeral".into(), serde_json::json!(true));
                ev.extra.insert("runtime".into(), serde_json::json!("context_usage"));
                if let Some(u) = usage.pointer("/last/totalTokens").or_else(|| usage.pointer("/total/totalTokens")).and_then(|v| v.as_u64()) {
                    ev.extra.insert("context_used_tokens".into(), serde_json::json!(u));
                }
                if let Some(w) = usage.get("modelContextWindow").and_then(|v| v.as_u64()) {
                    ev.extra.insert("context_window_tokens".into(), serde_json::json!(w));
                }
                ev.extra.insert("token_usage".into(), usage.clone());
                out.push(ev);
            }
            _ => {}
        }
        out
    }
}

const COMPACTION_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:\n";

#[derive(Default)]
pub struct CodexCompactionSummaryTracker { pending_text: Option<String>, pending_response_id: Option<String> }
impl CodexCompactionSummaryTracker {
    pub fn observe(&mut self, record: &serde_json::Value) -> bool {
        let kind = record.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let Some(payload) = record.get("payload").and_then(|v| v.as_object()) else { self.reset(); return false; };
        match kind {
            "response_item" => {
                self.reset();
                let is_final = payload.get("phase").and_then(|v| v.as_str()) == Some("final_answer");
                let kinds_unknown = record.pointer("/payload/internal_chat_message_metadata_passthrough/content_item_kinds").and_then(|v| v.as_array()).map(|a| a.len() == 1 && a[0].as_str() == Some("unknown")).unwrap_or(false);
                let text = payload.get("content").and_then(|v| v.as_array()).filter(|a| a.len() == 1).and_then(|a| a[0].as_object()).filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("output_text")).and_then(|c| c.get("text").and_then(|v| v.as_str()));
                if is_final && kinds_unknown { if let Some(t) = text.filter(|s| !s.is_empty()) { self.pending_text = Some(t.to_string()); } }
                false
            }
            "event_msg" if payload.get("type").and_then(|v| v.as_str()) == Some("token_count") => false,
            "token_usage_record" if self.pending_text.is_some() => {
                if let Some(rid) = payload.get("response_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) { self.pending_response_id = Some(rid.to_string()); return false; }
                self.reset(); false
            }
            "compacted" => {
                let proven = self.pending_text.as_ref().zip(self.pending_response_id.as_ref()).map(|(text, resp_id)| {
                    payload.get("message").and_then(|v| v.as_str()) == Some(format!("{COMPACTION_PREFIX}{text}").as_str())
                        && payload.get("compaction_response_id").and_then(|v| v.as_str()) == Some(resp_id.as_str())
                        && payload.get("replacement_history").and_then(|v| v.as_array()).and_then(|a| a.last())
                            .and_then(|s| s.pointer("/internal_chat_message_metadata_passthrough/content_item_kinds"))
                            .and_then(|v| v.as_array()).map(|a| a.len() == 1 && a[0].as_str() == Some("compaction.summary")).unwrap_or(false)
                }).unwrap_or(false);
                self.reset(); proven
            }
            _ => { self.reset(); false }
        }
    }
    fn reset(&mut self) { self.pending_text = None; self.pending_response_id = None; }
}

pub fn detect_exec_rollover_recovery(stderr: &str, stdout: &str) -> Option<&'static str> {
    let c = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if c.contains("already has an active writer") { return Some("active_writer_lock"); }
    if c.contains("corrupt") && c.contains("rollout") { return Some("corrupt_rollout"); }
    if c.contains("context_length_exceeded") || c.contains("maximum context length") { return Some("context_length_exceeded"); }
    None
}

pub fn build_exec_rollover_prompt(reason: &str, fork_memory: &str, user_prompt: &str) -> String {
    format!("[AgentsDock Codex rollover recovery; reason={reason}]\n{fork_memory}\n[End rollover recovery]\n\n[Current user prompt]\n{user_prompt}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_turn_reports_the_provider_failure() {
        let mut projector = CodexEventProjector::new("run".into());
        for (method, params, expected) in [
            ("turn/completed", serde_json::json!({"turn":{"status":"failed","error":{"message":"model not supported"}}}), Some("model not supported")),
            ("turn/failed", serde_json::json!({"error":{"message":"network error"}}), Some("network error")),
            ("turn/completed", serde_json::json!({"turn":{"status":"completed","error":null}}), None),
        ] {
            let events = projector.project(&CodexNotification { seq: 1, method: method.into(), params }, 0);
            assert_eq!(events.len(), usize::from(expected.is_some()));
            if let Some(message) = expected {
                assert_eq!(events[0].event_type, "error");
                assert_eq!(events[0].message.as_deref(), Some(message));
            }
        }
    }

    #[tokio::test]
    async fn supervisor_multiplexes_rpcs_interactions_watermark_and_retired_drain() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mock = dir.path().join("mock_codex.py");
        std::fs::write(&mock, r#"#!/usr/bin/env python3
import json, os, sys
if "--version" in sys.argv:
    print("codex-cli 0.99.0"); sys.exit(0)
assert "AGENTSDOCK_TOKEN" not in os.environ
while True:
    raw = sys.stdin.readline()
    if not raw: break
    msg = json.loads(raw)
    if "method" not in msg: continue
    rid, m, p = msg.get("id"), msg.get("method"), msg.get("params") or {}
    if m == "initialize": print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"version":"0.99.0"}}}), flush=True)
    elif m == "initialized": continue
    elif m == "thread/start": print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":"thr_1"}}}), flush=True)
    elif m == "thread/fork": print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":"thr_fork_2"}}}), flush=True)
    elif m == "thread/unsubscribe": print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"status":"unsubscribed"}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"jsonrpc":"2.0","method":"item/reasoning/summaryTextDelta","params":{"itemId":"r1","delta":"plan"}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"turn":{"id":"turn_1"}}}), flush=True)
    elif m == "turn/steer": print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"turnId":p["expectedTurnId"]}}), flush=True)
    elif m == "trigger/approval":
        print(json.dumps({"jsonrpc":"2.0","id":"srv_req_1","method":"item/commandExecution/requestApproval","params":{"threadId":"thr_1","turnId":"turn_1","command":"ls"}}), flush=True)
        reply = {}
        while True:
            rline = sys.stdin.readline()
            if not rline: break
            cand = json.loads(rline)
            if cand.get("id") == "srv_req_1":
                reply = cand
                break
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"echo":reply.get("result")}}), flush=True)
    elif rid is not None: print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{}}), flush=True)
"#).unwrap();
        std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(codex_binary_identity(Some(mock.to_str().unwrap())).unwrap().version, "codex-cli 0.99.0");

        let sup = CodexAppServerSupervisor::new(mock.to_string_lossy().to_string(), vec!["app-server".into()], dir.path().to_path_buf(), 4);
        sup.set_interactive(true);
        sup.start().await.unwrap();
        let tid = sup.start_thread(ThreadStartOptions { cwd: dir.path().to_string_lossy().to_string(), service_tier: Some("flex".into()), codex_permission_profile: Some("default".into()), codex_approvals_reviewer: Some("user".into()), developer_instructions: Some("concise".into()), ..Default::default() }).await.unwrap();
        assert_eq!(tid, "thr_1");
        sup.bind_thread_session(&tid, "sess_1");
        assert_eq!(sup.fork_thread(&tid, serde_json::json!({})).await.unwrap(), "thr_fork_2");

        let mut notif_rx = sup.subscribe_notifications();
        let turn = sup.start_turn(&tid, vec![serde_json::json!({"type":"text","text":"hi"})], serde_json::json!({})).await.unwrap();
        assert_eq!(turn.turn_id, "turn_1");
        let (steered_id, wm) = sup.steer_turn_with_watermark(&tid, "turn_1", vec![serde_json::json!({"type":"text","text":"B"})]).await.unwrap();
        assert!(steered_id == "turn_1" && wm >= 1);

        let sup_c = sup.clone();
        let trig = tokio::spawn(async move { sup_c.request("trigger/approval", serde_json::json!({})).await.unwrap() });
        let mut iid = None;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some(p) = sup.interactions.list_for_session("sess_1").into_iter().next() { iid = Some(p.interaction_id); break; }
        }
        sup.interactions.resolve("sess_1", &iid.unwrap(), &serde_json::json!({"decision": "accept"})).unwrap();
        assert_eq!(trig.await.unwrap()["echo"]["decision"], "accept");

        set_active_codex_manager(sup.clone());
        assert!(refresh_codex_app_server_login(true).await);
        assert_eq!(retired_codex_manager_count(), 1);
        sup.release_turn(&tid);
        assert_eq!(drain_retired_codex_managers().await, 1);
        assert_eq!(retired_codex_manager_count(), 0);

        let mut proj = CodexEventProjector::new("run_1".into());
        let notif = tokio::time::timeout(Duration::from_secs(5), notif_rx.recv()).await.unwrap().unwrap();
        let evs = proj.project(&notif, 10);
        assert!(evs.iter().any(|e| e.event_type == "reasoning_delta" && e.reasoning_after_seq == Some(10)));
        let usage = proj.project(&CodexNotification { seq: 99, method: "thread/tokenUsage/updated".into(), params: serde_json::json!({ "tokenUsage": { "last": { "totalTokens": 1200 }, "modelContextWindow": 200000 } }) }, 11);
        assert!(usage[0].event_type == "provider_runtime_changed" && usage[0].extra.get("ephemeral") == Some(&serde_json::json!(true)) && usage[0].extra.get("runtime") == Some(&serde_json::json!("context_usage")));
    }

    #[test]
    fn history_repair_tracker_and_exec_rollover() {
        let mut tr = CodexCompactionSummaryTracker::default();
        assert!(!tr.observe(&serde_json::json!({"type":"response_item","payload":{"phase":"final_answer","internal_chat_message_metadata_passthrough":{"turn_id":"t1","content_item_kinds":["unknown"]},"content":[{"type":"output_text","text":"summary"}]}})));
        assert!(!tr.observe(&serde_json::json!({"type":"token_usage_record","payload":{"response_id":"r1"}})));
        assert!(tr.observe(&serde_json::json!({"type":"compacted","payload":{"compaction_response_id":"r1","message":format!("{COMPACTION_PREFIX}summary"),"replacement_history":[{"internal_chat_message_metadata_passthrough":{"content_item_kinds":["compaction.summary"]}}]}})));
        assert_eq!(detect_exec_rollover_recovery("thread already has an active writer", ""), Some("active_writer_lock"));
    }

    #[test]
    fn agent_message_deltas_buffer_until_completed_and_respect_phase() {
        let mut proj = CodexEventProjector::new("run_1".into());
        // Commentary streamed token-by-token must not emit durable per-token assistant_text rows.
        for chunk in ["我", "查", "一下", " Ne", "ur", "IPS"] {
            let evs = proj.project(
                &CodexNotification {
                    seq: 1,
                    method: "item/agentMessage/delta".into(),
                    params: serde_json::json!({ "itemId": "msg_commentary", "delta": chunk }),
                },
                1,
            );
            assert!(evs.is_empty(), "delta should buffer instead of emitting per-token row");
        }
        let completed_commentary = proj.project(
            &CodexNotification {
                seq: 2,
                method: "item/completed".into(),
                params: serde_json::json!({
                    "item": { "id": "msg_commentary", "type": "agentMessage", "phase": "commentary" }
                }),
            },
            1,
        );
        assert_eq!(completed_commentary.len(), 1);
        assert_eq!(completed_commentary[0].event_type, "reasoning_summary");
        assert_eq!(completed_commentary[0].phase.as_deref(), Some("commentary"));
        assert_eq!(completed_commentary[0].text.as_deref(), Some("我查一下 NeurIPS"));
        assert_eq!(completed_commentary[0].delta, None);

        // Final answer streamed token-by-token emits one complete non-delta assistant_text row.
        for chunk in ["ICC", " Sydney"] {
            assert!(proj
                .project(
                    &CodexNotification {
                        seq: 3,
                        method: "item/agentMessage/delta".into(),
                        params: serde_json::json!({ "itemId": "msg_final", "delta": chunk }),
                    },
                    2,
                )
                .is_empty());
        }
        let completed_final = proj.project(
            &CodexNotification {
                seq: 4,
                method: "item/completed".into(),
                params: serde_json::json!({
                    "item": {
                        "id": "msg_final",
                        "type": "agentMessage",
                        "phase": "final_answer",
                        "text": "ICC Sydney at Darling Harbour."
                    }
                }),
            },
            2,
        );
        assert_eq!(completed_final.len(), 1);
        assert_eq!(completed_final[0].event_type, "assistant_text");
        assert_eq!(completed_final[0].phase.as_deref(), Some("final_answer"));
        assert_eq!(completed_final[0].text.as_deref(), Some("ICC Sydney at Darling Harbour."));
        assert_eq!(completed_final[0].delta, None);

        // Uncompleted deltas must never leak as assistant_text on turn/completed.
        assert!(proj
            .project(
                &CodexNotification {
                    seq: 5,
                    method: "item/agentMessage/delta".into(),
                    params: serde_json::json!({ "itemId": "msg_unfinished", "delta": "orphan" }),
                },
                3,
            )
            .is_empty());
        let done = proj.project(
            &CodexNotification {
                seq: 6,
                method: "turn/completed".into(),
                params: serde_json::json!({ "turn": { "status": "completed" } }),
            },
            3,
        );
        assert!(done.is_empty());
    }

    #[test]
    fn unknown_phase_agent_message_flushes_commentary_before_tool_and_final_on_completion() {
        let mut proj = CodexEventProjector::new("run_2".into());
        // First unknown-phase item is followed by a tool -> flushed as commentary.
        let first = proj.project(
            &CodexNotification {
                seq: 1,
                method: "item/completed".into(),
                params: serde_json::json!({
                    "item": { "id": "u1", "type": "agentMessage", "text": "Checking files..." }
                }),
            },
            1,
        );
        assert!(first.is_empty());

        let tool = proj.project(
            &CodexNotification {
                seq: 2,
                method: "item/started".into(),
                params: serde_json::json!({
                    "item": { "id": "t1", "type": "commandExecution", "command": "ls" }
                }),
            },
            1,
        );
        assert_eq!(tool.len(), 2);
        assert_eq!(tool[0].event_type, "reasoning_summary");
        assert_eq!(tool[0].phase.as_deref(), Some("commentary"));
        assert_eq!(tool[0].text.as_deref(), Some("Checking files..."));
        assert_eq!(tool[1].event_type, "tool_started");

        // Second unknown-phase item ends at turn/completed -> flushed as final assistant_text.
        assert!(proj
            .project(
                &CodexNotification {
                    seq: 3,
                    method: "item/completed".into(),
                    params: serde_json::json!({
                        "item": { "id": "u2", "type": "agentMessage", "text": "All done." }
                    }),
                },
                2,
            )
            .is_empty());
        let done = proj.project(
            &CodexNotification {
                seq: 4,
                method: "turn/completed".into(),
                params: serde_json::json!({ "turn": { "status": "completed" } }),
            },
            2,
        );
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].event_type, "assistant_text");
        assert_eq!(done[0].text.as_deref(), Some("All done."));
    }

    #[test]
    fn reasoning_channels_and_plan_remain_isolated() {
        let mut proj = CodexEventProjector::new("run_3".into());
        let _ = proj.project(
            &CodexNotification {
                seq: 1,
                method: "item/plan/delta".into(),
                params: serde_json::json!({ "itemId": "same", "delta": "Plan text" }),
            },
            1,
        );
        let _ = proj.project(
            &CodexNotification {
                seq: 2,
                method: "item/reasoning/textDelta".into(),
                params: serde_json::json!({ "itemId": "same", "delta": "Raw plaintext" }),
            },
            1,
        );
        let _ = proj.project(
            &CodexNotification {
                seq: 3,
                method: "item/reasoning/summaryTextDelta".into(),
                params: serde_json::json!({ "itemId": "same", "delta": "Old summary" }),
            },
            1,
        );
        let evs = proj.project(
            &CodexNotification {
                seq: 4,
                method: "item/completed".into(),
                params: serde_json::json!({
                    "item": {
                        "id": "same",
                        "type": "reasoning",
                        "summary": [{"text": "Authoritative summary"}],
                        "content": [{"type": "reasoning_text", "text": "Typed plaintext"}]
                    }
                }),
            },
            1,
        );
        let summaries: Vec<_> = evs
            .iter()
            .filter(|e| e.event_type == "reasoning_summary")
            .map(|e| (e.phase.as_deref(), e.text.as_deref()))
            .collect();
        assert_eq!(
            summaries,
            vec![
                (Some("reasoning"), Some("Typed plaintext")),
                (Some("summary"), Some("Authoritative summary")),
            ]
        );
        assert!(evs.iter().any(|e| e.event_type == "reasoning_done"));

        let plan_evs = proj.project(
            &CodexNotification {
                seq: 5,
                method: "item/completed".into(),
                params: serde_json::json!({ "item": { "id": "same", "type": "plan" } }),
            },
            2,
        );
        assert_eq!(plan_evs.len(), 1);
        assert_eq!(plan_evs[0].event_type, "reasoning_summary");
        assert_eq!(plan_evs[0].phase.as_deref(), Some("plan"));
        assert_eq!(plan_evs[0].text.as_deref(), Some("Plan text"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_hub_provider_auth_handshakes_and_refreshes_tokens() {
        use std::io::{BufRead, BufReader as StdBufReader, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        fn b64url(data: &[u8]) -> String {
            const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let (mut out, mut i) = (String::new(), 0);
            while i < data.len() {
                let b0 = data[i];
                let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
                let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
                out.push(T[(b0 >> 2) as usize] as char);
                out.push(T[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
                if i + 1 < data.len() { out.push(T[(((b1 & 15) << 2) | (b2 >> 6)) as usize] as char); }
                if i + 2 < data.len() { out.push(T[(b2 & 63) as usize] as char); }
                i += 3;
            }
            out
        }

        let install = tempfile::tempdir().unwrap();
        let tok1 = format!(
            "{}.{}.s1",
            b64url(b"{\"alg\":\"none\"}"),
            b64url(br#"{"sub":"u1","exp":4102444800,"https://api.openai.com/auth":{"chatgpt_account_id":"acct_hub"}}"#)
        );
        let tok2 = format!(
            "{}.{}.s2",
            b64url(b"{\"alg\":\"none\"}"),
            b64url(br#"{"sub":"u1","exp":4102448400,"https://api.openai.com/auth":{"chatgpt_account_id":"acct_hub"}}"#)
        );
        let expected_id = crate::hub_provider_auth::codex_identity(&tok1).unwrap();

        let sock = crate::hub_provider_auth::socket_path(install.path());
        let sock_dir = sock.parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&sock_dir);
        std::fs::create_dir_all(&sock_dir).unwrap();
        std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        let (t1, t2, exp_id) = (tok1.clone(), tok2.clone(), expected_id.clone());
        let relay = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let Ok(mut conn) = stream else { break };
                let mut rdr = StdBufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                if rdr.read_line(&mut line).is_err() { break; }
                let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let resp = if req[2] == true {
                    assert_eq!(req[1].as_str(), Some(exp_id.as_str()));
                    serde_json::json!({"accessToken": t2, "chatgptAccountId": "acct_hub"})
                } else {
                    serde_json::json!({"accessToken": t1, "chatgptAccountId": "acct_hub"})
                };
                let mut out = serde_json::to_vec(&resp).unwrap();
                out.push(b'\n');
                let _ = conn.write_all(&out);
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mock = dir.path().join("mock_codex_hub.py");
        std::fs::write(&mock, r#"#!/usr/bin/env python3
import json, os, sys
if "--version" in sys.argv:
    print("codex-cli 0.99.0"); sys.exit(0)
assert "OPENAI_API_KEY" not in os.environ
assert 'cli_auth_credentials_store="ephemeral"' in sys.argv
login_seen = None
while True:
    raw = sys.stdin.readline()
    if not raw: break
    msg = json.loads(raw)
    if "method" not in msg: continue
    rid, m, p = msg.get("id"), msg.get("method"), msg.get("params") or {}
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"version":"0.99.0"}}}), flush=True)
    elif m == "initialized":
        continue
    elif m == "config/read":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"config":{
            "cli_auth_credentials_store":"ephemeral",
            "model_provider":"openai",
            "chatgpt_base_url":"https://chatgpt.com/backend-api/",
            "openai_base_url":"https://chatgpt.com/backend-api/codex"
        }}}), flush=True)
    elif m == "account/login/start":
        login_seen = p
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"type":"chatgptAuthTokens"}}), flush=True)
    elif m == "thread/start":
        assert p["config"]["cli_auth_credentials_store"] == "ephemeral"
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":"thr_hub_1"}}}), flush=True)
    elif m == "trigger/refresh":
        print(json.dumps({"jsonrpc":"2.0","id":"ref_1","method":"account/chatgptAuthTokens/refresh","params":{"previousAccountId":"acct_hub"}}), flush=True)
        while True:
            rline = sys.stdin.readline()
            cand = json.loads(rline)
            if cand.get("id") == "ref_1":
                print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"login":login_seen,"refreshed":cand.get("result")}}), flush=True)
                break
"#).unwrap();
        std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = CodexAppServerSupervisor::new_with_hub_auth(
            mock.to_string_lossy().to_string(),
            vec!["app-server".into()],
            dir.path().to_path_buf(),
            4,
            Some(install.path().to_path_buf()),
        );
        sup.start().await.unwrap();
        let tid = sup.start_thread(ThreadStartOptions { cwd: dir.path().to_string_lossy().to_string(), ..Default::default() }).await.unwrap();
        assert_eq!(tid, "thr_hub_1");
        let check = sup.request("trigger/refresh", serde_json::json!({})).await.unwrap();
        assert_eq!(check["login"]["accessToken"], tok1);
        assert_eq!(check["refreshed"]["accessToken"], tok2);
        assert_eq!(check["refreshed"]["chatgptAccountId"], "acct_hub");
        sup.close().await;
        let _ = relay.join();
        let _ = std::fs::remove_dir_all(&sock_dir);
    }

    #[test]
    fn read_user_developer_instructions_parses_top_level_toml_strings() {
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("single.toml");
        std::fs::write(&single, "model = \"gpt-5\"\ndeveloper_instructions = \"Keep answers short.\"\n[features]\nfoo = true\n").unwrap();
        assert_eq!(read_user_developer_instructions_from(&single).as_deref(), Some("Keep answers short."));

        let multi = dir.path().join("multi.toml");
        std::fs::write(&multi, "developer_instructions = \"\"\"\nLine 1\nLine 2\n\"\"\"\n[other]\ndeveloper_instructions = \"ignored\"\n").unwrap();
        assert_eq!(read_user_developer_instructions_from(&multi).as_deref(), Some("Line 1\nLine 2"));

        let nested_only = dir.path().join("nested.toml");
        std::fs::write(&nested_only, "[section]\ndeveloper_instructions = \"not top-level\"\n").unwrap();
        assert_eq!(read_user_developer_instructions_from(&nested_only), None);
    }

    #[test]
    fn resolve_codex_policy_defaults_to_never_and_full_access() {
        let mut sess = agentsdock_proto::Session {
            id: "s1".into(),
            backend: Backend::Codex,
            ..Default::default()
        };
        let def = resolve_codex_policy(&sess, "danger-full-access");
        assert_eq!(def.approval_policy, "never");
        assert_eq!(def.sandbox_mode, "danger-full-access");
        assert_eq!(def.sandbox_policy_type, "dangerFullAccess");
        assert_eq!(def.approvals_reviewer, "user");
        assert_eq!(def.permission_profile, None);

        sess.extra.insert("codex_approval_policy".into(), serde_json::json!("on-request"));
        sess.extra.insert("codex_sandbox_mode".into(), serde_json::json!("workspace-write"));
        sess.extra.insert("codex_approvals_reviewer".into(), serde_json::json!("guardian_subagent"));
        sess.extra.insert("codex_permission_profile".into(), serde_json::json!("strict"));
        let custom = resolve_codex_policy(&sess, "danger-full-access");
        assert_eq!(custom.approval_policy, "on-request");
        assert_eq!(custom.sandbox_mode, "workspace-write");
        assert_eq!(custom.sandbox_policy_type, "workspaceWrite");
        assert_eq!(custom.approvals_reviewer, "guardian_subagent");
        assert_eq!(custom.permission_profile.as_deref(), Some("strict"));
    }

    #[tokio::test]
    async fn mcp_elicitation_request_emits_store_events_serializes_id_and_resolves() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            crate::store::ServerStore::open(
                dir.path().join("mcp_elicit.sqlite3").to_str().unwrap(),
                "test-hub".into(),
                "test-tok".into(),
            )
            .unwrap(),
        );
        store
            .create_session(
                Some("sess_mcp".into()),
                "Codex MCP".into(),
                Backend::Codex,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                None,
                None,
            )
            .unwrap();
        store
            .record_provider_session_id("sess_mcp", Backend::Codex, "thr_mcp_1")
            .unwrap();

        let mock = dir.path().join("mock_codex_mcp.py");
        std::fs::write(&mock, r#"#!/usr/bin/env python3
import json, sys
if "--version" in sys.argv:
    print("codex-cli 0.174.0"); sys.exit(0)
init_caps = None
while True:
    raw = sys.stdin.readline()
    if not raw: break
    msg = json.loads(raw)
    if "method" not in msg: continue
    rid, m, p = msg.get("id"), msg.get("method"), msg.get("params") or {}
    if m == "initialize":
        init_caps = p.get("capabilities")
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"version":"0.174.0"}}}), flush=True)
    elif m == "initialized":
        continue
    elif m == "thread/start":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":"thr_mcp_1"}}}), flush=True)
    elif m == "trigger/mcp_elicitation":
        print(json.dumps({
            "jsonrpc":"2.0",
            "id":"elicit_1",
            "method":"mcpServer/elicitation/request",
            "params":{
                "threadId":"thr_mcp_1",
                "turnId":"turn_mcp_1",
                "serverName":"codex_apps",
                "mode":"form",
                "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"slack.slack_send_message"},
                "message":"Allow Slack to send a message?",
                "requestedSchema":{"type":"object","properties":{}}
            }
        }), flush=True)
        reply = {}
        while True:
            rline = sys.stdin.readline()
            if not rline: break
            cand = json.loads(rline)
            if cand.get("id") == "elicit_1":
                reply = cand
                break
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"initCaps":init_caps,"reply":reply.get("result")}}), flush=True)
    elif rid is not None:
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{}}), flush=True)
"#).unwrap();
        std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sup = CodexAppServerSupervisor::new(
            mock.to_string_lossy().to_string(),
            vec!["app-server".into()],
            dir.path().to_path_buf(),
            4,
        );
        sup.attach_store(store.clone());
        sup.set_interactive(true);
        sup.start().await.unwrap();
        let tid = sup
            .start_thread(ThreadStartOptions {
                cwd: dir.path().to_string_lossy().to_string(),
                approval_policy: Some("on-request".into()),
                sandbox_mode: Some("danger-full-access".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        sup.bind_thread_session(&tid, "sess_mcp");

        let sup_c = sup.clone();
        let trig = tokio::spawn(async move {
            sup_c.request("trigger/mcp_elicitation", serde_json::json!({})).await.unwrap()
        });

        let mut pending = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let p_opt = sup.interactions.list_for_session("sess_mcp").into_iter().next();
            let s_opt = store.get_session("sess_mcp").unwrap();
            if let (Some(p), Some(s)) = (p_opt, s_opt) {
                if s.codex_pending_interaction_count == 1 {
                    pending = Some(p);
                    break;
                }
            }
        }
        let pending = pending.expect("expected pending MCP elicitation");
        let serialized = serde_json::to_value(&pending).unwrap();
        assert_eq!(serialized["id"].as_str(), Some(pending.interaction_id.as_str()));
        assert!(serialized.get("interaction_id").is_none());

        // Store must have emitted codex_interaction_requested and updated pending metadata.
        let sess_mid = store.get_session("sess_mcp").unwrap().unwrap();
        assert_eq!(sess_mid.codex_pending_interaction_count, 1);
        assert!(sess_mid.codex_needs_user_action);
        assert!(sess_mid.needs_user_action);
        let events = store.load_events_page("sess_mcp", 0, None, 100).unwrap();
        assert!(events.iter().any(|e| {
            e.event_type == "codex_interaction_requested"
                && e.extra.get("interaction").and_then(|v| v.get("id")).and_then(|v| v.as_str()) == Some(pending.interaction_id.as_str())
        }));

        // Resolve via codex_routes HTTP endpoint (matching Desktop/Mobile client flow).
        let router = crate::codex_routes::router_with_config(store.clone(), dir.path().to_path_buf(), Some(sup.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, router).await; });
        let cli = reqwest::Client::new();

        let runtime: serde_json::Value = cli
            .get(format!("http://{addr}/api/sessions/sess_mcp/codex/runtime"))
            .header("X-AgentsDock-Token", "test-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(runtime["interactive_capability"], "codex_interactive_v1");
        assert_eq!(runtime["status"]["activeFlags"], serde_json::json!(["waitingOnApproval"]));
        assert_eq!(runtime["pending_interactions"][0]["id"], pending.interaction_id);

        let resolve_res = cli
            .post(format!("http://{addr}/api/sessions/sess_mcp/codex/interactions/{}/resolve", pending.interaction_id))
            .header("X-AgentsDock-Token", "test-tok")
            .json(&serde_json::json!({ "response": { "action": "accept", "content": {} } }))
            .send()
            .await
            .unwrap();
        assert_eq!(resolve_res.status(), reqwest::StatusCode::OK);

        let out = trig.await.unwrap();
        assert_eq!(out["initCaps"]["mcpServerOpenaiFormElicitation"], serde_json::json!(true));
        assert_eq!(out["reply"], serde_json::json!({ "action": "accept", "content": {} }));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let sess_after = store.get_session("sess_mcp").unwrap().unwrap();
        assert_eq!(sess_after.codex_pending_interaction_count, 0);
        assert!(!sess_after.codex_needs_user_action);
        assert!(!sess_after.needs_user_action);
        sup.close().await;
    }

    #[tokio::test]
    async fn store_backed_thread_start_resume_and_fork_inject_provider_mcp_unless_disabled() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("rpc.jsonl");
        let mock = dir.path().join("mock-codex-mcp-cfg");
        std::fs::write(&mock, format!(r#"#!/usr/bin/env python3
import sys, json
log = open({log:?}, "a", encoding="utf-8")
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    m, rid = msg.get("method"), msg.get("id")
    if m in ("thread/start", "thread/resume", "thread/fork"):
        log.write(json.dumps({{"method": m, "params": msg.get("params")}}) + "\n")
        log.flush()
    if m == "initialize":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"userAgent":"mock"}}}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":"thr_s1"}}}}}}), flush=True)
    elif m == "thread/resume":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":msg["params"]["threadId"]}}}}}}), flush=True)
    elif m == "thread/fork":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":"thr_f1"}}}}}}), flush=True)
    elif rid is not None:
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{}}}}), flush=True)
"#, log = log_path.to_string_lossy())).unwrap();
        std::fs::set_permissions(&mock, std::fs::Permissions::from_mode(0o755)).unwrap();

        let store = Arc::new(
            crate::store::ServerStore::open(
                dir.path().join("store.sqlite3").to_str().unwrap(),
                "test-mcp-cfg".into(),
                "test-tok".into(),
            )
            .unwrap(),
        );
        store.set_http_port(7899);
        let sup = CodexAppServerSupervisor::new(
            mock.to_string_lossy().to_string(),
            vec!["app-server".into()],
            dir.path().to_path_buf(),
            4,
        );
        sup.attach_store(store);
        sup.start().await.unwrap();

        let _ = sup.start_thread(ThreadStartOptions { cwd: "/tmp".into(), ..Default::default() }).await.unwrap();
        let _ = sup.resume_thread("thr_s1", serde_json::json!({ "cwd": "/tmp" })).await.unwrap();
        let _ = sup.fork_thread("thr_s1", serde_json::json!({ "lastTurnId": "turn_1", "excludeTurns": true })).await.unwrap();
        let _ = sup.fork_thread("thr_s1", serde_json::json!({
            "config": {
                "mcp_servers._agentsdock_internal_provider_9f3a2c71.enabled": false,
                "mcp_servers._agentsdock_internal_provider_9f3a2c71.url": "http://127.0.0.1:0",
            }
        })).await.unwrap();
        sup.close().await;

        let url_key = format!("mcp_servers.{}.url", crate::provider_mcp::CODEX_PROVIDER_MCP_SERVER_NAME);
        let enabled_key = format!("mcp_servers.{}.enabled", crate::provider_mcp::CODEX_PROVIDER_MCP_SERVER_NAME);
        let entries: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(entries.len(), 4);
        for idx in 0..3 {
            let url = entries[idx]["params"]["config"][&url_key].as_str().unwrap_or("");
            assert!(
                url.starts_with("http://127.0.0.1:7899/"),
                "call {idx} ({}) missing provider MCP url: {}",
                entries[idx]["method"],
                entries[idx]["params"]
            );
        }
        assert_eq!(entries[3]["params"]["config"][&enabled_key], serde_json::json!(false));
        assert_eq!(entries[3]["params"]["config"][&url_key], serde_json::json!("http://127.0.0.1:0"));
    }
}
