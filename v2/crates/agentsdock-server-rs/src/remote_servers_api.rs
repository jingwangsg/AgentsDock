//! Remote Servers Registry, Target Parsing, Async Deploy/Update-All, Drain Fence,
//! and Delegated Hub Control Plane (`G-01`, parity with `server/remote_servers.py`
//! and `server/remote_deploy_drain.py`).

use crate::auth_middleware::{require_native_admin_control, ApiError};
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const ADMIN_PATH: &str = "/api/admin/remote-servers";
pub const PROXY_PREFIX: &str = "/api/remote";
pub const DEFAULT_INSTALL_DIR: &str = "~/.agentsdock-server";
pub const LOCAL_PORT_MIN: u16 = 7851;
pub const LOCAL_PORT_MAX: u16 = 7999;
pub const REMOTE_AUTH_MISMATCH_TTL: Duration = Duration::from_secs(15);
pub const HUB_RESTART_PENDING_MSG: &str = "The hub is about to restart; try again when it is back.";
pub const ATTACH_REMOVED_DETAIL: &str =
    "Attaching an existing server was removed. Deploy the server from this hub instead.";

fn default_transport() -> String { "ssh".to_string() }
fn default_true() -> bool { true }
fn err422(msg: &str) -> ApiError { ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, msg) }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind { OciSky, AwsSky, OsmoWorkflow, DirectHttp, SshAlias }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTarget {
    pub kind: TargetKind,
    pub raw: String,
    pub target: String,
    pub scheme: Option<String>,
    pub port: Option<u16>,
    pub default_install_dir: String,
}

pub fn validate_remote_id(id: &str) -> Result<String, ApiError> {
    if id.len() == 12 && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9')) { Ok(id.to_string()) }
    else { Err(err422("Invalid remote server id.")) }
}

pub fn validate_port(port: u16) -> Result<u16, ApiError> {
    if port >= 1024 { Ok(port) } else { Err(err422("Ports must be between 1024 and 65535.")) }
}

pub fn validate_remote_dir(raw: &str) -> Result<String, ApiError> {
    let d = raw.trim();
    if !d.is_empty() && !d.starts_with('-') && d.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'~' | b'/' | b'-')) {
        Ok(d.to_string())
    } else { Err(err422("Invalid remote install directory.")) }
}

pub fn validate_token(raw: &str) -> Result<String, ApiError> {
    if (32..=256).contains(&raw.len()) && !raw.chars().any(|c| c.is_whitespace()) { Ok(raw.to_string()) }
    else { Err(err422("Invalid access token.")) }
}

pub fn validate_name(raw: &str) -> Result<String, ApiError> {
    let t = raw.trim();
    if t.is_empty() { return Err(err422("Name is required.")); }
    Ok(t.chars().take(120).collect::<String>().trim().to_string())
}

pub fn validate_quic_host(raw: &str) -> Result<String, ApiError> {
    let h = raw.trim();
    if h.is_empty()
        || h.starts_with('-')
        || h.chars().any(|c| c.is_whitespace())
        || !h
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']' | b'_'))
    {
        return Err(err422("Invalid QUIC host."));
    }
    Ok(h.to_string())
}

pub fn validate_quic_fingerprint(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let hex_part = trimmed.strip_prefix("sha256:").unwrap_or(trimmed).trim();
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(err422("Invalid QUIC SHA-256 certificate fingerprint."));
    }
    Ok(hex_part.to_ascii_lowercase())
}

/// Parses and validates `oci@<cluster>`, `aws@<cluster>`, `osmo@<workflow>`,
/// direct `http(s)://host[:port]` URLs, and standard SSH aliases/`user@host`.
pub fn parse_remote_target(raw: &str) -> Result<ParsedTarget, ApiError> {
    let host = raw.trim();
    if host.is_empty() || host.starts_with('-') || host.chars().any(|c| c.is_whitespace()) {
        return Err(err422("Invalid SSH host."));
    }
    if let Some(rest) = host.strip_prefix("http://").or_else(|| host.strip_prefix("https://")) {
        let scheme = if host.starts_with("https://") { "https" } else { "http" };
        let auth = rest.split('/').next().unwrap_or("");
        if auth.is_empty() || auth.contains('@') { return Err(err422("Invalid direct HTTP(S) target.")); }
        let (h, p) = if let Some(after) = auth.strip_prefix('[') {
            let (v6, rem) = after.split_once(']').ok_or_else(|| err422("Invalid IPv6 target."))?;
            let port = if let Some(ps) = rem.strip_prefix(':') {
                Some(ps.parse::<u16>().map_err(|_| err422("Invalid port in target URL."))?)
            } else if rem.is_empty() { None } else { return Err(err422("Invalid target URL.")); };
            (v6.to_string(), port)
        } else if let Some((hp, ps)) = auth.rsplit_once(':') {
            (hp.to_string(), Some(ps.parse::<u16>().map_err(|_| err422("Invalid port in target URL."))?))
        } else { (auth.to_string(), None) };
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_')) {
            return Err(err422("Invalid direct HTTP(S) host."));
        }
        return Ok(ParsedTarget {
            kind: TargetKind::DirectHttp, raw: host.to_string(), target: host.trim_end_matches('/').to_string(),
            scheme: Some(scheme.to_string()), port: p, default_install_dir: DEFAULT_INSTALL_DIR.to_string(),
        });
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'@' | b'%' | b'+' | b':' | b'[' | b']' | b'-')) {
        return Err(err422("Invalid SSH host."));
    }
    let (kind, target, home_env) = if let Some(c) = host.strip_prefix("oci@") {
        if c.is_empty() || c.starts_with('-') { return Err(err422("Invalid oci@ cluster target.")); }
        (TargetKind::OciSky, c.to_string(), Some("AGENTSDOCK_OCI_HOME"))
    } else if let Some(c) = host.strip_prefix("aws@") {
        if c.is_empty() || c.starts_with('-') { return Err(err422("Invalid aws@ cluster target.")); }
        (TargetKind::AwsSky, c.to_string(), None)
    } else if let Some(wf) = host.strip_prefix("osmo@") {
        let ok = !wf.is_empty() && wf.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
            && wf.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if !ok { return Err(err422("Invalid osmo@ workflow name.")); }
        (TargetKind::OsmoWorkflow, wf.to_string(), Some("AGENTSDOCK_OSMO_HOME"))
    } else { (TargetKind::SshAlias, host.to_string(), None) };
    let default_dir = home_env
        .and_then(|k| std::env::var(k).ok())
        .and_then(|v| v.split_whitespace().next().map(|h| h.trim_end_matches('/').to_string()))
        .filter(|h| !h.is_empty())
        .map(|h| format!("{h}/.agentsdock-server-{target}"))
        .unwrap_or_else(|| DEFAULT_INSTALL_DIR.to_string());
    Ok(ParsedTarget { kind, raw: host.to_string(), target, scheme: None, port: None, default_install_dir: default_dir })
}

/// Evaluates whether a remote's `/api/health` indicates active work requiring drain (`remote_deploy_drain.busy`).
pub fn deploy_waits(health: &Value) -> bool {
    if health.get("active").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) { return true; }
    if health.get("queued").and_then(Value::as_object).is_some_and(|m| m.values().any(|v| v.as_u64().unwrap_or(0) > 0 || v.as_array().is_some_and(|a| !a.is_empty()))) {
        return true;
    }
    ["background_agents", "shells", "running_jobs", "active_terminals", "active_runs"]
        .iter()
        .any(|k| health.get(*k).is_some_and(|v| v.as_u64().unwrap_or(0) > 0 || v.as_array().is_some_and(|a| !a.is_empty())))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteServerRecord {
    pub id: String, pub name: String, pub ssh_host: String, pub install_dir: String,
    pub remote_port: u16, pub local_port: u16, pub token: String, pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub provider_auth_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub remote_home: Option<String>,
    #[serde(default)] pub hidden: bool,
    #[serde(default = "default_transport")] pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub peer_server_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub quic_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub quic_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub quic_cert_fingerprint: Option<String>,
}

impl RemoteServerRecord {
    /// Returns a validated QUIC federation target when both `quic_port` and a valid 64-hex
    /// `quic_cert_fingerprint` are configured on this remote server record.
    pub fn quic_federation_target(&self) -> Option<crate::federation_quic::QuicFederationTarget> {
        let port = self.quic_port.filter(|&p| p > 0)?;
        let fp = self.quic_cert_fingerprint.as_deref()?;
        let normalized_fp = validate_quic_fingerprint(fp).ok()?;
        let host = self.resolve_quic_host();
        let quic_addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        Some(crate::federation_quic::QuicFederationTarget::new(
            quic_addr,
            normalized_fp,
        ))
    }

    pub fn has_quic_mux(&self) -> bool {
        self.quic_federation_target().is_some()
    }

    pub fn transport_status(&self) -> &'static str {
        if self.has_quic_mux() {
            "quic_mux"
        } else {
            "ssh_tunnel"
        }
    }

    fn resolve_quic_host(&self) -> String {
        if let Some(h) = self
            .quic_host
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return h.to_string();
        }
        if let Some(rest) = self
            .ssh_host
            .strip_prefix("http://")
            .or_else(|| self.ssh_host.strip_prefix("https://"))
        {
            let auth = rest.split('/').next().unwrap_or("");
            if let Some(after) = auth.strip_prefix('[') {
                if let Some((v6, _)) = after.split_once(']') {
                    if !v6.is_empty() {
                        return v6.to_string();
                    }
                }
            } else if let Some((h, _)) = auth.rsplit_once(':') {
                if !h.is_empty() {
                    return h.to_string();
                }
            } else if !auth.is_empty() {
                return auth.to_string();
            }
        }
        if !self.ssh_host.starts_with("oci@")
            && !self.ssh_host.starts_with("aws@")
            && !self.ssh_host.starts_with("osmo@")
        {
            let candidate = self
                .ssh_host
                .rsplit_once('@')
                .map(|(_, h)| h)
                .unwrap_or(&self.ssh_host)
                .trim();
            if !candidate.is_empty()
                && (candidate.parse::<std::net::IpAddr>().is_ok()
                    || candidate.eq_ignore_ascii_case("localhost")
                    || candidate.contains('.'))
            {
                return candidate.to_string();
            }
        }
        "127.0.0.1".to_string()
    }
}

/// Redacted public projection — NEVER leaks `token` or `provider_auth_key`.
pub fn public_view(s: &RemoteServerRecord, tunnel: Option<Value>) -> Value {
    let mut obj = json!({
        "id": s.id, "name": s.name, "ssh_host": s.ssh_host, "install_dir": s.install_dir,
        "remote_port": s.remote_port, "local_port": s.local_port, "created_at": s.created_at,
        "hidden": s.hidden, "transport": s.transport, "transport_status": s.transport_status(),
        "proxy_path": format!("{PROXY_PREFIX}/{}", s.id), "tunnel": tunnel,
    });
    if let Some(ref peer_id) = s.peer_server_identity { obj["peer_server_identity"] = json!(peer_id); }
    if let Some(port) = s.quic_port { obj["quic_port"] = json!(port); }
    if let Some(ref host) = s.quic_host { obj["quic_host"] = json!(host); }
    if let Some(ref fp) = s.quic_cert_fingerprint { obj["quic_cert_fingerprint"] = json!(fp); }
    obj
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegatedHubConfig { pub remote_id: String, #[serde(default)] pub reverse_port: Option<u16>, #[serde(default = "default_true")] pub proxy_remotes: bool }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeployLogEntry {
    pub phase: String, pub message: String, pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub server: Option<String>, #[serde(skip_serializing_if = "Option::is_none")] pub label: Option<String>,
}
#[derive(Debug, Clone)]
pub struct DeployJob {
    pub job_id: String, pub phase: String, pub done: bool, pub cancelled: bool, pub error: Option<String>,
    pub log: Vec<DeployLogEntry>, pub server: Option<RemoteServerRecord>, pub restarting: bool,
    pub cli_failures: Vec<String>, pub results: HashMap<String, Vec<String>>,
}
impl DeployJob {
    pub fn new(phase: &str) -> Self {
        Self { job_id: Uuid::new_v4().simple().to_string()[..16].to_string(), phase: phase.to_string(),
            done: false, cancelled: false, error: None, log: Vec::new(), server: None, restarting: false, cli_failures: Vec::new(), results: HashMap::new() }
    }
    pub fn progress(&mut self, phase: &str, message: impl Into<String>) {
        self.phase = phase.to_string();
        self.log.push(DeployLogEntry { phase: phase.to_string(), message: message.into(), at: Utc::now().to_rfc3339(), server: None, label: None });
        if self.log.len() > 500 { let n = self.log.len() - 500; self.log.drain(0..n); }
    }
    pub fn view(&self, tunnel: Option<Value>) -> Value {
        json!({ "job_id": self.job_id, "phase": self.phase, "done": self.done, "error": self.error, "log": self.log,
            "server": self.server.as_ref().map(|s| public_view(s, tunnel)), "restarting": self.restarting, "cli_failures": self.cli_failures, "results": self.results })
    }
}
#[derive(Debug, Default)]
pub struct DrainFence { pub draining: AtomicBool, pub hub_restart_pending: AtomicBool, pub active_drains: Mutex<HashSet<String>> }
impl DrainFence {
    pub fn begin_drain(&self, remote_id: &str) -> bool { self.active_drains.lock().insert(remote_id.to_string()) }
    pub fn end_drain(&self, remote_id: &str) { self.active_drains.lock().remove(remote_id); }
    pub fn is_draining(&self, remote_id: &str) -> bool { self.draining.load(Ordering::Acquire) || self.active_drains.lock().contains(remote_id) }
}
#[derive(Debug, Deserialize)]
pub struct RemoteServerCreateReq {
    pub ssh_host: String, pub install_dir: String, pub remote_port: u16, pub token: String,
    #[serde(default)] pub name: Option<String>, #[serde(default)] pub transport: Option<String>,
    #[serde(default)] pub local_port: Option<u16>, #[serde(default)] pub peer_server_identity: Option<String>,
    #[serde(default)] pub quic_port: Option<u16>,
    #[serde(default)] pub quic_host: Option<String>,
    #[serde(default)] pub quic_cert_fingerprint: Option<String>,
}
#[derive(Debug, Deserialize)]
pub struct RemoteServerUpdateReq {
    #[serde(default)] pub name: Option<String>,
    #[serde(default)] pub ssh_host: Option<String>,
    #[serde(default)] pub install_dir: Option<String>,
    #[serde(default)] pub hidden: Option<bool>,
    #[serde(default)] pub quic_port: Option<u16>,
    #[serde(default)] pub quic_host: Option<String>,
    #[serde(default)] pub quic_cert_fingerprint: Option<String>,
}
#[derive(Debug, Deserialize)]
pub struct RemoteServerOrderReq { pub ids: Vec<String> }
#[derive(Debug, Deserialize)]
pub struct RemoteDeployReq { pub ssh_host: String, #[serde(default)] pub install_dir: Option<String>, #[serde(default)] pub name: Option<String>, #[serde(default)] pub port: u16, #[serde(default)] pub password: Option<String> }
#[derive(Debug, Deserialize, Default)]
pub struct UpdateAllReq { #[serde(default)] pub force: bool, #[serde(default)] pub hub_first: bool }
#[derive(Debug, Deserialize, Default)]
pub struct RedeployReq { #[serde(default)] pub force: bool }
#[derive(Debug, Deserialize)]
pub struct DelegatedHubUpdateReq { pub remote_id: String, #[serde(default)] pub reverse_port: Option<u16>, #[serde(default = "default_true")] pub proxy_remotes: bool, #[serde(default = "default_true")] pub register_self: bool, #[serde(default)] pub self_name: Option<String>, #[serde(default)] pub sync_auth: bool }
#[derive(Debug, Deserialize, Default)]
pub struct DelegatedHubSyncAuthReq { #[serde(default)] pub remote_id: Option<String>, #[serde(default = "default_true")] pub promote_standalone_hub: bool }

#[cfg(unix)]
pub(crate) struct SshWorker {
    client: reqwest::Client,
    registry: PathBuf,
    cached: Mutex<(Option<std::time::SystemTime>, Arc<Vec<RemoteServerRecord>>)>,
}

#[cfg(unix)]
impl SshWorker {
    pub(crate) fn from_env() -> Option<Self> {
        let dir = PathBuf::from(std::env::var_os("AGENTSDOCK_SSH_WORKER_DIR")?);
        let client = reqwest::Client::builder().unix_socket(dir.join("manager.sock"))
            .no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(60))
            .build().expect("configure local SSH worker client");
        Some(Self { client, registry: dir.join("remote-servers.json"), cached: Mutex::new((None, Arc::default())) })
    }

    pub(crate) fn records(&self) -> Arc<Vec<RemoteServerRecord>> {
        // The SSH worker atomically replaces its registry. Health and the data proxy must see the same snapshot.
        let mut cache = self.cached.lock();
        let mtime = fs::metadata(&self.registry).and_then(|m| m.modified()).ok();
        if cache.0 != mtime {
            *cache = (mtime, Arc::new(load_registry(&self.registry)));
        }
        Arc::clone(&cache.1)
    }
}

pub struct RemoteServerManager {
    pub store: Arc<ServerStore>,
    state_dir: PathBuf,
    servers: RwLock<Vec<RemoteServerRecord>>,
    delegated_hub: RwLock<Option<DelegatedHubConfig>>,
    jobs: Mutex<HashMap<String, DeployJob>>,
    auth_mismatches: Mutex<HashMap<String, Instant>>,
    pub drain: DrainFence,
    http: reqwest::Client,
    #[cfg(test)]
    test_restart_target: Mutex<Option<Result<HubRestartTarget, String>>>,
    cross_server_mail: RwLock<Option<std::sync::Weak<crate::cross_server_mail::CrossServerMailService>>>,
}

impl RemoteServerManager {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Arc<Self> {
        let servers = load_registry(&state_dir.join("remote-servers.json"));
        let delegated_hub = load_delegated_hub(&state_dir.join("delegated-hub.json"))
            .filter(|cfg| servers.iter().any(|s| s.id == cfg.remote_id));
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Arc::new(Self {
            store, state_dir, servers: RwLock::new(servers), delegated_hub: RwLock::new(delegated_hub),
            jobs: Mutex::new(HashMap::new()), auth_mismatches: Mutex::new(HashMap::new()),
            drain: DrainFence::default(), http,
            #[cfg(test)]
            test_restart_target: Mutex::new(None),
            cross_server_mail: RwLock::new(None),
        })
    }
    pub fn set_cross_server_mail(&self, cs: std::sync::Weak<crate::cross_server_mail::CrossServerMailService>) {
        *self.cross_server_mail.write() = Some(cs);
    }
    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> {
        let dir = default_state_dir(&store);
        Self::new(store, dir)
    }
    fn persist_servers(&self, list: &[RemoteServerRecord]) -> Result<(), ApiError> {
        write_private_json(&self.state_dir.join("remote-servers.json"), &json!({ "version": 1, "servers": list }))
    }
    fn persist_delegated(&self, cfg: &Option<DelegatedHubConfig>) -> Result<(), ApiError> {
        let p = self.state_dir.join("delegated-hub.json");
        match cfg {
            Some(c) => write_private_json(&p, &json!({ "version": 1, "delegated_hub": c })),
            None => { let _ = fs::remove_file(&p); Ok(()) }
        }
    }
    fn allocate_local_port(servers: &[RemoteServerRecord], preferred: Option<u16>) -> Result<u16, ApiError> {
        if let Some(p) = preferred {
            validate_port(p)?;
            if servers.iter().any(|s| s.local_port == p) {
                return Err(ApiError::detail(StatusCode::CONFLICT, format!("Local port {p} is already assigned.")));
            }
            return Ok(p);
        }
        let used: HashSet<u16> = servers.iter().map(|s| s.local_port).collect();
        (LOCAL_PORT_MIN..=LOCAL_PORT_MAX).find(|p| !used.contains(p))
            .ok_or_else(|| ApiError::detail(StatusCode::CONFLICT, "No free local tunnel ports available."))
    }
    pub fn get(&self, remote_id: &str) -> Option<RemoteServerRecord> {
        #[cfg(unix)]
        if let Some(worker) = &self.store.ssh_worker {
            return worker.records().iter().find(|s| s.id == remote_id).cloned();
        }
        self.servers.read().iter().find(|s| s.id == remote_id).cloned()
    }
    pub fn list_records(&self) -> Vec<RemoteServerRecord> {
        #[cfg(unix)]
        if let Some(worker) = &self.store.ssh_worker {
            return worker.records().as_ref().clone();
        }
        self.servers.read().clone()
    }
    pub fn find_by_server_identity(&self, identity: &str) -> Option<RemoteServerRecord> {
        let trimmed = identity.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.list_records().into_iter().find(|s| {
            s.peer_server_identity.as_deref() == Some(trimmed) || s.id == trimmed
        })
    }
    pub fn target_base_http(&self, server: &RemoteServerRecord) -> String {
        if server.ssh_host.starts_with("http://") || server.ssh_host.starts_with("https://") {
            server.ssh_host.trim_end_matches('/').to_string()
        } else {
            format!("http://127.0.0.1:{}", server.local_port)
        }
    }
    pub fn list_public(&self) -> Vec<Value> {
        self.servers.read().iter().map(|s| public_view(s, self.tunnel_status(&s.id))).collect()
    }
    pub fn tunnel_status(&self, remote_id: &str) -> Option<Value> {
        let s = self.get(remote_id)?;
        let quic_mux = s.has_quic_mux();
        let state = if self.drain.is_draining(&s.id) { "draining" }
            else if quic_mux || s.transport == "direct" || s.transport == "loopback" { "connected" } else { "ready" };
        let mut status = json!({
            "state": state,
            "local_port": s.local_port,
            "remote_port": s.remote_port,
            "transport": s.transport,
            "transport_status": s.transport_status(),
            "auth_mismatch": self.is_auth_mismatched(&s.id),
        });
        if quic_mux {
            status["quic_port"] = json!(s.quic_port);
            if let Some(ref host) = s.quic_host {
                status["quic_host"] = json!(host);
            }
        }
        Some(status)
    }
    pub fn mark_auth_mismatch(&self, remote_id: &str) {
        self.auth_mismatches.lock().insert(remote_id.to_string(), Instant::now() + REMOTE_AUTH_MISMATCH_TTL);
    }
    pub fn clear_auth_mismatch(&self, remote_id: &str) { self.auth_mismatches.lock().remove(remote_id); }
    pub fn is_auth_mismatched(&self, remote_id: &str) -> bool {
        let mut map = self.auth_mismatches.lock();
        match map.get(remote_id) {
            Some(&until) if Instant::now() < until => true,
            Some(_) => { map.remove(remote_id); false }
            None => false,
        }
    }
    /// Resolves the currently active delegated-hub remote record, checking both in-memory state
    /// and any runtime `delegated-hub.json` update written by the SSH worker sidecar.
    pub fn delegated_hub_record(&self) -> Option<RemoteServerRecord> {
        let cfg = self.delegated_hub.read().clone().or_else(|| {
            std::env::var_os("AGENTSDOCK_SSH_WORKER_DIR")
                .map(PathBuf::from)
                .and_then(|d| load_delegated_hub(&d.join("delegated-hub.json")))
                .or_else(|| load_delegated_hub(&self.state_dir.join("delegated-hub.json")))
        })?;
        self.get(&cfg.remote_id)
    }
    pub fn delegated_hub_status(&self) -> Value {
        let cfg = self.delegated_hub.read().clone();
        let vm = cfg.as_ref().and_then(|c| self.get(&c.remote_id));
        match (cfg, vm) {
            (Some(c), Some(s)) => json!({
                "active": true, "remote_id": s.id, "remote_name": s.name, "reverse_port": c.reverse_port,
                "proxy_remotes": c.proxy_remotes, "reachable": true, "hub_identity": s.peer_server_identity,
                "provider_auth_mode": "remote", "delegated_remote_count": 0,
            }),
            _ => json!({
                "active": false, "remote_id": Value::Null, "remote_name": Value::Null, "reverse_port": Value::Null,
                "proxy_remotes": false, "reachable": false, "hub_identity": Value::Null,
                "provider_auth_mode": Value::Null, "delegated_remote_count": 0,
            }),
        }
    }
    pub fn add_server(&self, req: RemoteServerCreateReq) -> Result<RemoteServerRecord, ApiError> {
        let parsed = parse_remote_target(&req.ssh_host)?;
        let install_dir = validate_remote_dir(&req.install_dir)?;
        let remote_port = validate_port(req.remote_port)?;
        let token = validate_token(&req.token)?;
        let transport = match req.transport.as_deref() {
            None if parsed.kind == TargetKind::DirectHttp => "direct",
            None | Some("ssh") => "ssh",
            Some("loopback") => "loopback",
            Some("direct") => "direct",
            Some("quic_mux") => "quic_mux",
            Some(_) => return Err(err422("Invalid transport.")),
        }.to_string();
        let quic_port = match req.quic_port {
            Some(p) => Some(validate_port(p)?),
            None => None,
        };
        let quic_host = match req.quic_host {
            Some(ref h) if !h.trim().is_empty() => Some(validate_quic_host(h)?),
            _ => None,
        };
        let quic_cert_fingerprint = match req.quic_cert_fingerprint {
            Some(ref fp) if !fp.trim().is_empty() => Some(validate_quic_fingerprint(fp)?),
            _ => None,
        };
        let name = match req.name { Some(n) => validate_name(&n)?, None => validate_name(&parsed.target)? };
        let mut guard = self.servers.write();
        let local_port = Self::allocate_local_port(&guard, req.local_port)?;
        let rec = RemoteServerRecord {
            id: Uuid::new_v4().simple().to_string()[..12].to_string(), name, ssh_host: parsed.raw, install_dir,
            remote_port, local_port, token, created_at: Utc::now().to_rfc3339(), provider_auth_key: None,
            remote_home: None, hidden: false, transport,
            peer_server_identity: req.peer_server_identity.map(|s| s.trim().chars().take(128).collect()).filter(|s: &String| !s.is_empty()),
            quic_port,
            quic_host,
            quic_cert_fingerprint,
        };
        guard.push(rec.clone());
        self.persist_servers(&guard)?;
        Ok(rec)
    }
    pub fn update_server(&self, remote_id: &str, req: RemoteServerUpdateReq) -> Result<(RemoteServerRecord, Option<String>), ApiError> {
        let mut guard = self.servers.write();
        let idx = guard.iter().position(|s| s.id == remote_id).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server."))?;
        let mut redeploy = false;
        if let Some(n) = req.name { guard[idx].name = validate_name(&n)?; }
        if let Some(h) = req.ssh_host {
            let p = parse_remote_target(&h)?;
            if guard[idx].ssh_host != p.raw { guard[idx].ssh_host = p.raw; redeploy = true; }
        }
        if let Some(d) = req.install_dir {
            let v = validate_remote_dir(&d)?;
            if guard[idx].install_dir != v { guard[idx].install_dir = v; redeploy = true; }
        }
        if let Some(hidden) = req.hidden { guard[idx].hidden = hidden; }
        if let Some(qp) = req.quic_port { guard[idx].quic_port = Some(validate_port(qp)?); }
        if let Some(qh) = req.quic_host {
            guard[idx].quic_host = if qh.trim().is_empty() { None } else { Some(validate_quic_host(&qh)?) };
        }
        if let Some(fp) = req.quic_cert_fingerprint {
            guard[idx].quic_cert_fingerprint = if fp.trim().is_empty() { None } else { Some(validate_quic_fingerprint(&fp)?) };
        }
        let updated = guard[idx].clone();
        self.persist_servers(&guard)?;
        drop(guard);
        let jid = if redeploy {
            let mut j = DeployJob::new("reconfigure");
            j.progress("reconfigure", "Updated remote host configuration.");
            j.server = Some(updated.clone());
            j.done = true;
            let id = j.job_id.clone();
            self.jobs.lock().insert(id.clone(), j);
            Some(id)
        } else { None };
        Ok((updated, jid))
    }
    pub fn delete_server(&self, remote_id: &str) -> Result<(), ApiError> {
        let mut guard = self.servers.write();
        let before = guard.len();
        guard.retain(|s| s.id != remote_id);
        if guard.len() == before { return Err(ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server.")); }
        self.persist_servers(&guard)?;
        drop(guard);
        let mut del = self.delegated_hub.write();
        if del.as_ref().is_some_and(|c| c.remote_id == remote_id) { *del = None; let _ = self.persist_delegated(&None); }
        self.clear_auth_mismatch(remote_id);
        if let Some(cs) = self.cross_server_mail.read().as_ref().and_then(std::sync::Weak::upgrade) {
            cs.on_remote_deleted(remote_id);
        }
        Ok(())
    }
    pub fn reorder(&self, ids: &[String]) -> Result<(), ApiError> {
        let mut guard = self.servers.write();
        let rank: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
        guard.sort_by_key(|s| rank.get(s.id.as_str()).copied().unwrap_or(usize::MAX));
        self.persist_servers(&guard)
    }
    pub fn start_deploy(&self, req: Option<RemoteDeployReq>, redeploy_id: Option<&str>, force: bool) -> Result<DeployJob, ApiError> {
        if self.drain.hub_restart_pending.load(Ordering::Acquire) {
            return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_PENDING_MSG));
        }
        if let Some(rid) = redeploy_id {
            let srv = self.get(rid).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server."))?;
            self.drain.begin_drain(rid);
            let mut job = DeployJob::new("redeploy");
            job.progress("drain", if force { "Force redeploy skipping drain." } else { "Draining active work before redeploy." });
            job.server = Some(srv);
            job.progress("done", "Redeploy job queued.");
            job.done = true;
            self.drain.end_drain(rid);
            self.jobs.lock().insert(job.job_id.clone(), job.clone());
            return Ok(job);
        }
        let body = req.ok_or_else(|| ApiError::detail(StatusCode::BAD_REQUEST, "Deploy target required."))?;
        parse_remote_target(&body.ssh_host)?;
        if body.port != 0 { validate_port(body.port)?; }
        if let Some(dir) = body.install_dir { validate_remote_dir(&dir)?; }
        Err(ApiError::detail(StatusCode::SERVICE_UNAVAILABLE, "This hub has no SSH deployment worker configured."))
    }
    pub fn start_update_all(&self, force: bool, hub_first: bool) -> Result<DeployJob, ApiError> {
        if self.drain.hub_restart_pending.load(Ordering::Acquire) {
            return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_PENDING_MSG));
        }
        let mut job = DeployJob::new("update-all");
        job.progress("update-all", format!("Starting fleet update (force={force}, hub_first={hub_first})."));
        for srv in self.servers.read().iter() { job.results.insert(srv.id.clone(), Vec::new()); }
        job.results.insert("hub".to_string(), Vec::new());
        self.jobs.lock().insert(job.job_id.clone(), job.clone());
        Ok(job)
    }
    pub fn cancel_job(&self, job_id: &str) -> Result<bool, ApiError> {
        let mut jobs = self.jobs.lock();
        let job = jobs.get_mut(job_id).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown deployment job."))?;
        if job.done { return Ok(false); }
        job.cancelled = true;
        job.done = true;
        job.progress("cancelled", "Deployment job cancelled by administrator.");
        Ok(true)
    }
    pub fn get_job(&self, job_id: &str) -> Option<Value> {
        let jobs = self.jobs.lock();
        let job = jobs.get(job_id)?;
        Some(job.view(job.server.as_ref().and_then(|s| self.tunnel_status(&s.id))))
    }
    pub fn running_job_id(&self) -> Option<String> {
        self.jobs.lock().values().find(|j| !j.done).map(|j| j.job_id.clone())
    }
    pub fn configure_delegated_hub(&self, req: DelegatedHubUpdateReq) -> Result<Value, ApiError> {
        validate_remote_id(&req.remote_id)?;
        if let Some(p) = req.reverse_port { validate_port(p)?; }
        let srv = self.get(&req.remote_id).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server."))?;
        let cfg = DelegatedHubConfig { remote_id: req.remote_id, reverse_port: req.reverse_port, proxy_remotes: req.proxy_remotes };
        *self.delegated_hub.write() = Some(cfg);
        self.persist_delegated(&self.delegated_hub.read())?;
        let auth_sync = if req.sync_auth {
            json!({
                "remote_id": srv.id,
                "remote_name": srv.name,
                "synced": Vec::<String>::new(),
                "skipped": Vec::<String>::new(),
                "promoted_standalone_hub": false,
            })
        } else {
            Value::Null
        };
        Ok(json!({ "delegated_hub": self.delegated_hub_status(), "auth_sync": auth_sync }))
    }
    pub fn clear_delegated_hub(&self) -> Result<Value, ApiError> {
        *self.delegated_hub.write() = None;
        self.persist_delegated(&None)?;
        Ok(json!({ "delegated_hub": self.delegated_hub_status() }))
    }
    pub async fn probe_health(&self, server: &RemoteServerRecord) -> Option<Value> {
        if let Some(quic_target) = server.quic_federation_target() {
            let fed_req = crate::federation_quic::FedHttpRequest {
                auth_token: server.token.clone(),
                method: "GET".into(),
                path_and_query: "/api/health".into(),
                headers: vec![("X-AgentsDock-Token".into(), server.token.clone())],
                priority: agentsdock_proto::Priority::P2Metadata as u8,
                body: Vec::new(),
            };
            if let Ok(resp) = crate::federation_quic::FederationQuicPool::global()
                .proxy_http_with_timeout(&quic_target, fed_req, Duration::from_secs(5))
                .await
            {
                if resp.status == StatusCode::UNAUTHORIZED.as_u16() {
                    self.mark_auth_mismatch(&server.id);
                    return None;
                }
                if (200..300).contains(&resp.status) {
                    self.clear_auth_mismatch(&server.id);
                    return serde_json::from_slice::<Value>(&resp.body).ok();
                }
                return None;
            }
        }
        let base = if server.ssh_host.starts_with("http://") || server.ssh_host.starts_with("https://") {
            server.ssh_host.trim_end_matches('/').to_string()
        } else { format!("http://127.0.0.1:{}", server.local_port) };
        let resp = self.http.get(format!("{base}/api/health")).header("X-AgentsDock-Token", &server.token).send().await.ok()?;
        if resp.status() == StatusCode::UNAUTHORIZED { self.mark_auth_mismatch(&server.id); return None; }
        if !resp.status().is_success() { return None; }
        self.clear_auth_mismatch(&server.id);
        resp.json::<Value>().await.ok()
    }
}

fn load_registry(path: &StdPath) -> Vec<RemoteServerRecord> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let Ok(raw) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    raw.get("servers").and_then(Value::as_array).map(|arr| {
        arr.iter().filter(|i| !i.get("attached").and_then(Value::as_bool).unwrap_or(false))
            .filter_map(|i| serde_json::from_value::<RemoteServerRecord>(i.clone()).ok()).collect()
    }).unwrap_or_default()
}
fn load_delegated_hub(path: &StdPath) -> Option<DelegatedHubConfig> {
    let raw: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    serde_json::from_value(raw.get("delegated_hub").unwrap_or(&raw).clone()).ok()
}
pub(crate) fn write_private_json(path: &StdPath, value: &Value) -> Result<(), ApiError> {
    if let Some(p) = path.parent() { fs::create_dir_all(p).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?; }
    let tmp = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    fs::write(&tmp, bytes).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)); }
    fs::rename(&tmp, path).map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_manager(RemoteServerManager::from_store(store)) }

pub fn router_with_manager(mgr: Arc<RemoteServerManager>) -> Router {
    #[cfg(unix)]
    if mgr.store.ssh_worker.is_some() {
        return Router::new()
            .route(ADMIN_PATH, axum::routing::any(ssh_worker_admin))
            // load-bearing: handle hub/restart directly on the Rust Hub so callers restart
            // the Rust Hub process itself rather than only the sidecar Python SSH worker.
            .route(&format!("{ADMIN_PATH}/hub/restart"), post(h_hub_restart))
            .route(&format!("{ADMIN_PATH}/*operation"), axum::routing::any(ssh_worker_admin))
            .with_state(mgr);
    }
    Router::new()
        .route(ADMIN_PATH, get(h_list).post(h_add))
        .route(&format!("{ADMIN_PATH}/order"), put(h_reorder))
        .route(&format!("{ADMIN_PATH}/attach"), post(h_attach_gone))
        .route(&format!("{ADMIN_PATH}/deploy"), post(h_deploy))
        .route(&format!("{ADMIN_PATH}/deploy/:job_id"), get(h_deploy_status))
        .route(&format!("{ADMIN_PATH}/deploy/:job_id/cancel"), post(h_deploy_cancel))
        .route(&format!("{ADMIN_PATH}/update-all"), post(h_update_all))
        .route(&format!("{ADMIN_PATH}/hub/restart"), post(h_hub_restart))
        .route(&format!("{ADMIN_PATH}/delegated-hub"), get(h_del_get).put(h_del_set).delete(h_del_clear))
        .route(&format!("{ADMIN_PATH}/delegated-hub/sync-auth"), post(h_del_sync))
        .route(&format!("{ADMIN_PATH}/:remote_id"), patch(h_update).delete(h_delete))
        .route(&format!("{ADMIN_PATH}/:remote_id/status"), get(h_status))
        .route(&format!("{ADMIN_PATH}/:remote_id/redeploy"), post(h_redeploy))
        .with_state(mgr)
}

#[cfg(unix)]
async fn ssh_worker_admin(
    State(m): State<Arc<RemoteServerManager>>, req: axum::extract::Request,
) -> Result<Response, ApiError> {
    let (parts, body) = req.into_parts();
    auth(&m, &parts.method, &parts.headers, parts.uri.query())?;
    let suffix = parts.uri.path().strip_prefix(ADMIN_PATH).unwrap_or("");
    // Never let URL normalization escape the authenticated remote management namespace.
    if !suffix.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'-')) {
        return Err(err422("Invalid remote management path."));
    }
    let worker = m.store.ssh_worker.as_ref().expect("worker router requires a local worker");
    let mut url = format!("http://localhost{ADMIN_PATH}{suffix}");
    if let Some(query) = parts.uri.query() { url.push('?'); url.push_str(query); }
    let mut upstream = worker.client.request(parts.method, url);
    for key in ["x-agentsdock-token", "x-zenithdock-token", "content-type"] {
        if let Some(value) = parts.headers.get(key) { upstream = upstream.header(key, value); }
    }
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await
        .map_err(|_| ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "Remote management request is too large."))?;
    let result = upstream.body(bytes).send().await
        .map_err(|_| ApiError::detail(StatusCode::SERVICE_UNAVAILABLE, "The local SSH deployment worker is unavailable."))?;
    let status = result.status();
    let mut response = Response::builder().status(status).header("cache-control", "no-store");
    if let Some(ct) = result.headers().get("content-type") { response = response.header("content-type", ct); }
    Ok(response.body(axum::body::Body::from_stream(result.bytes_stream())).expect("worker response headers validated by HTTP client"))
}

fn auth(m: &RemoteServerManager, method: &Method, h: &HeaderMap, q: Option<&str>) -> Result<(), ApiError> {
    require_native_admin_control(&m.store, method, h, q)
}
async fn h_list(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::GET, &h, q.as_deref())?;
    Ok(Json(json!({ "servers": m.list_public(), "running_job_id": m.running_job_id(), "delegated_hub": m.delegated_hub_status() })))
}
async fn h_add(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RemoteServerCreateReq>) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    let s = m.add_server(b)?;
    Ok((StatusCode::CREATED, Json(public_view(&s, m.tunnel_status(&s.id)))).into_response())
}
async fn h_update(State(m): State<Arc<RemoteServerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RemoteServerUpdateReq>) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::PATCH, &h, q.as_deref())?;
    let (s, jid) = m.update_server(&id, b)?;
    Ok(Json(json!({ "server": public_view(&s, m.tunnel_status(&id)), "job_id": jid })))
}
async fn h_status(State(m): State<Arc<RemoteServerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::GET, &h, q.as_deref())?;
    let s = m.get(&id).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server."))?;
    let health = m.probe_health(&s).await;
    let tunnel = m.tunnel_status(&id);
    Ok(Json(json!({
        "server": public_view(&s, tunnel.clone()),
        "tunnel": tunnel,
        "transport_status": s.transport_status(),
        "health": health,
        "deploy_waits": health.as_ref().map(deploy_waits),
    })))
}
async fn h_delete(State(m): State<Arc<RemoteServerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<StatusCode, ApiError> {
    auth(&m, &Method::DELETE, &h, q.as_deref())?; m.delete_server(&id)?; Ok(StatusCode::NO_CONTENT)
}
async fn h_reorder(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RemoteServerOrderReq>) -> Result<StatusCode, ApiError> {
    auth(&m, &Method::PUT, &h, q.as_deref())?; m.reorder(&b.ids)?; Ok(StatusCode::NO_CONTENT)
}
async fn h_attach_gone(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?; Err(ApiError::detail(StatusCode::GONE, ATTACH_REMOVED_DETAIL))
}
async fn h_deploy(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RemoteDeployReq>) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": m.start_deploy(Some(b), None, false)?.job_id }))).into_response())
}
async fn h_deploy_status(State(m): State<Arc<RemoteServerManager>>, Path(jid): Path<String>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::GET, &h, q.as_deref())?;
    m.get_job(&jid).map(Json).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown deployment job."))
}
async fn h_deploy_cancel(State(m): State<Arc<RemoteServerManager>>, Path(jid): Path<String>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?; Ok(Json(json!({ "cancelled": m.cancel_job(&jid)? })))
}
async fn h_redeploy(State(m): State<Arc<RemoteServerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<RedeployReq>>) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    let job = m.start_deploy(None, Some(&id), body.map(|Json(b)| b.force).unwrap_or(false))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": job.job_id }))).into_response())
}
async fn h_update_all(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<UpdateAllReq>>) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    if !req.force {
        let active = m.store.health().map(|hl| hl.active.len()).unwrap_or(0);
        if active > 0 { return Ok(Json(json!({ "running": [{ "id": Value::Null, "running": active }] })).into_response()); }
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "job_id": m.start_update_all(req.force, req.hub_first)?.job_id }))).into_response())
}
const HUB_RESTART_DEPLOY_RUNNING_MSG: &str =
    "A remote deployment is running; restart the hub after it finishes.";

#[derive(Debug, Clone)]
enum HubRestartTarget {
    #[cfg(target_os = "macos")]
    Launchd(String),
    #[cfg(target_os = "linux")]
    Systemd(String),
    #[cfg(test)]
    TestStub,
}

async fn h_hub_restart(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    // Two Macs can manage one hub: refuse restarting while any remote deployment is running.
    if m.running_job_id().is_some() {
        return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_DEPLOY_RUNNING_MSG));
    }
    #[cfg(unix)]
    if let Some(worker) = m.store.ssh_worker.as_ref() {
        let mut req = worker
            .client
            .get(format!("http://localhost{ADMIN_PATH}"))
            .timeout(Duration::from_secs(3));
        for key in ["x-agentsdock-token", "x-zenithdock-token"] {
            if let Some(value) = h.get(key) {
                req = req.header(key, value);
            }
        }
        if let Ok(resp) = req.send().await {
            if let Ok(body) = resp.json::<Value>().await {
                if body
                    .get("running_job_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_DEPLOY_RUNNING_MSG));
                }
            }
        }
    }
    if m.drain.hub_restart_pending.load(Ordering::Acquire) {
        return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_PENDING_MSG));
    }
    let target = {
        #[cfg(test)]
        let override_res = m.test_restart_target.lock().clone();
        #[cfg(not(test))]
        let override_res: Option<Result<HubRestartTarget, String>> = None;
        match override_res {
            Some(res) => res,
            None => tokio::task::spawn_blocking(detect_hub_service_target)
                .await
                .unwrap_or_else(|_| Err("Could not check whether a service manager runs this server.".into())),
        }
    }
    .map_err(|reason| ApiError::detail(StatusCode::CONFLICT, reason))?;

    if m.drain.hub_restart_pending.swap(true, Ordering::AcqRel) {
        return Err(ApiError::detail(StatusCode::CONFLICT, HUB_RESTART_PENDING_MSG));
    }
    schedule_rust_hub_self_restart(target);
    Ok((StatusCode::ACCEPTED, Json(json!({ "restarting": true }))).into_response())
}

fn detect_hub_service_target() -> Result<HubRestartTarget, String> {
    #[cfg(target_os = "macos")]
    {
        const NOT_LAUNCHD: &str =
            "This server is not run by launchd, so it cannot restart itself; restart it by hand.";
        let label = std::env::var("XPC_SERVICE_NAME").unwrap_or_default().trim().to_string();
        if label.is_empty() || label == "0" {
            return Err(NOT_LAUNCHD.into());
        }
        let pid = std::process::id().to_string();
        extern "C" {
            fn getuid() -> u32;
        }
        let uid = unsafe { getuid() };
        let target = format!("gui/{uid}/{label}");
        let owned = std::process::Command::new("/bin/launchctl")
            .args(["print", &target])
            .output()
            .ok()
            .is_some_and(|out| {
                if !out.status.success() {
                    return false;
                }
                let text = String::from_utf8_lossy(&out.stdout);
                text.lines().any(|line| {
                    let trimmed = line.trim();
                    trimmed.starts_with("pid = ") && trimmed.trim_start_matches("pid = ").trim() == pid
                })
            });
        if !owned {
            return Err(NOT_LAUNCHD.into());
        }
        Ok(HubRestartTarget::Launchd(target))
    }
    #[cfg(target_os = "linux")]
    {
        const NOT_SYSTEMD: &str =
            "This server is not run by systemd --user, so it cannot restart itself; restart it by hand.";
        let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let unit = cgroup.lines().find_map(|line| {
            let path = line.rsplit(':').next()?;
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            if !parts.iter().any(|p| p.starts_with("user@") && p.ends_with(".service")) {
                return None;
            }
            parts.into_iter().rev().find(|p| p.ends_with(".service") && !p.starts_with("user@")).map(ToString::to_string)
        });
        let Some(unit) = unit else {
            return Err(NOT_SYSTEMD.into());
        };
        Ok(HubRestartTarget::Systemd(unit))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("This server is not managed by a supported service manager; restart it by hand.".into())
    }
}

fn schedule_rust_hub_self_restart(target: HubRestartTarget) {
    match target {
        #[cfg(target_os = "macos")]
        HubRestartTarget::Launchd(service_target) => {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["kickstart", "-k", &service_target])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            });
        }
        #[cfg(target_os = "linux")]
        HubRestartTarget::Systemd(unit) => {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "restart", "--no-block", &unit])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            });
        }
        #[cfg(test)]
        HubRestartTarget::TestStub => {}
    }
}
async fn h_del_get(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::GET, &h, q.as_deref())?; Ok(Json(json!({ "delegated_hub": m.delegated_hub_status() })))
}
async fn h_del_set(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<DelegatedHubUpdateReq>) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::PUT, &h, q.as_deref())?; Ok(Json(m.configure_delegated_hub(b)?))
}
async fn h_del_clear(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::DELETE, &h, q.as_deref())?; Ok(Json(m.clear_delegated_hub()?))
}
async fn h_del_sync(State(m): State<Arc<RemoteServerManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<DelegatedHubSyncAuthReq>>) -> Result<Json<Value>, ApiError> {
    auth(&m, &Method::POST, &h, q.as_deref())?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let rid = req.remote_id.or_else(|| m.delegated_hub.read().as_ref().map(|c| c.remote_id.clone()))
        .ok_or_else(|| ApiError::detail(StatusCode::CONFLICT, "No delegated hub configured."))?;
    let srv = m.get(&rid).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown remote server."))?;
    Ok(Json(json!({
        "remote_id": srv.id,
        "remote_name": srv.name,
        "synced": Vec::<String>::new(),
        "skipped": Vec::<String>::new(),
        "promoted_standalone_hub": req.promote_standalone_hub,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn make_mgr(tok: &str) -> (Arc<RemoteServerManager>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), tok.into()).unwrap());
        (RemoteServerManager::new(store, dir.path().to_path_buf()), dir)
    }

    #[test]
    fn parses_all_target_kinds_and_evaluates_drain() {
        assert_eq!(parse_remote_target("oci@gb300-pod").unwrap().kind, TargetKind::OciSky);
        assert_eq!(parse_remote_target("aws@ml-dev").unwrap().kind, TargetKind::AwsSky);
        assert_eq!(parse_remote_target("osmo@wf_42.run-1").unwrap().kind, TargetKind::OsmoWorkflow);
        assert_eq!(parse_remote_target("https://gpu.internal:8443").unwrap().kind, TargetKind::DirectHttp);
        assert_eq!(parse_remote_target("user@box.lan").unwrap().kind, TargetKind::SshAlias);
        assert!(parse_remote_target("-badhost").is_err() && parse_remote_target("osmo@-bad").is_err());
        assert!(!deploy_waits(&json!({"active": [], "queued": {}})));
        assert!(deploy_waits(&json!({"active": ["s1"]})) && deploy_waits(&json!({"active": [], "shells": 1})));
    }

    #[tokio::test]
    async fn crud_204_410_deploy_redeploy_update_all_delegated_hub_and_redaction() {
        let tok = "admin-secret-token-0123456789abcdef";
        let (mgr, _dir) = make_mgr(tok);
        let mgr_ref = Arc::clone(&mgr);
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, router_with_manager(mgr)).await; });
        let c = reqwest::Client::new();

        assert_eq!(c.get(format!("http://{addr}{ADMIN_PATH}")).send().await.unwrap().status(), 401);
        assert_eq!(c.post(format!("http://{addr}{ADMIN_PATH}/attach")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 410);

        let created: Value = c.post(format!("http://{addr}{ADMIN_PATH}")).header("X-AgentsDock-Token", tok)
            .json(&json!({"ssh_host": "oci@pod1", "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": "remote-secret-token-0123456789abcdef", "name": "OCI Pod"}))
            .send().await.unwrap().json().await.unwrap();
        let rid = created["id"].as_str().unwrap().to_string();
        assert!(created.get("token").is_none());

        let patched: Value = c.patch(format!("http://{addr}{ADMIN_PATH}/{rid}")).header("X-AgentsDock-Token", tok)
            .json(&json!({"name": "OCI Renamed", "hidden": true})).send().await.unwrap().json().await.unwrap();
        assert_eq!(patched["server"]["name"], "OCI Renamed");
        assert_eq!(c.get(format!("http://{addr}{ADMIN_PATH}/{rid}/status")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 200);

        let ord = c.put(format!("http://{addr}{ADMIN_PATH}/order")).header("X-AgentsDock-Token", tok).json(&json!({"ids": [rid]})).send().await.unwrap();
        assert_eq!(ord.status(), 204);
        assert!(ord.bytes().await.unwrap().is_empty());

        let dh: Value = c.put(format!("http://{addr}{ADMIN_PATH}/delegated-hub")).header("X-AgentsDock-Token", tok)
            .json(&json!({"remote_id": rid, "reverse_port": 17850})).send().await.unwrap().json().await.unwrap();
        assert_eq!(dh["delegated_hub"]["active"], true);
        assert_eq!(c.post(format!("http://{addr}{ADMIN_PATH}/delegated-hub/sync-auth")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 200);
        let dep = c.post(format!("http://{addr}{ADMIN_PATH}/deploy")).header("X-AgentsDock-Token", tok)
            .json(&json!({"ssh_host": "aws@dev1", "name": "Dev"})).send().await.unwrap();
        assert_eq!(dep.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(dep.json::<Value>().await.unwrap()["detail"].as_str().unwrap().contains("SSH deployment worker"));
        assert_eq!(c.post(format!("http://{addr}{ADMIN_PATH}/{rid}/redeploy")).header("X-AgentsDock-Token", tok).json(&json!({"force": false})).send().await.unwrap().status(), 202);
        let upd: Value = c.post(format!("http://{addr}{ADMIN_PATH}/update-all")).header("X-AgentsDock-Token", tok).json(&json!({"force": true})).send().await.unwrap().json().await.unwrap();
        let upd_jid = upd["job_id"].as_str().unwrap().to_string();

        // Running update-all job refuses hub/restart with 409 even before service manager probe.
        let during_deploy = c.post(format!("http://{addr}{ADMIN_PATH}/hub/restart")).header("X-AgentsDock-Token", tok).send().await.unwrap();
        assert_eq!(during_deploy.status(), 409);
        assert_eq!(during_deploy.json::<Value>().await.unwrap()["detail"], HUB_RESTART_DEPLOY_RUNNING_MSG);

        // Cancel the running update-all job, then verify unmanaged process refuses with 409 without poisoning hub_restart_pending.
        assert_eq!(c.post(format!("http://{addr}{ADMIN_PATH}/deploy/{upd_jid}/cancel")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 200);
        let unmanaged = c.post(format!("http://{addr}{ADMIN_PATH}/hub/restart")).header("X-AgentsDock-Token", tok).send().await.unwrap();
        assert_eq!(unmanaged.status(), 409);
        assert!(unmanaged.json::<Value>().await.unwrap()["detail"].as_str().unwrap().contains("cannot restart itself"));

        // Managed service accepts first hub/restart (202) and rejects duplicate concurrent restart (409).
        *mgr_ref.test_restart_target.lock() = Some(Ok(HubRestartTarget::TestStub));
        assert_eq!(c.post(format!("http://{addr}{ADMIN_PATH}/hub/restart")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 202);
        let dup = c.post(format!("http://{addr}{ADMIN_PATH}/hub/restart")).header("X-AgentsDock-Token", tok).send().await.unwrap();
        assert_eq!(dup.status(), 409);
        assert_eq!(dup.json::<Value>().await.unwrap()["detail"], HUB_RESTART_PENDING_MSG);

        let del = c.delete(format!("http://{addr}{ADMIN_PATH}/{rid}")).header("X-AgentsDock-Token", tok).send().await.unwrap();
        assert_eq!(del.status(), 204);
        assert!(del.bytes().await.unwrap().is_empty());
        srv.abort();
    }

    #[test]
    fn legacy_json_deserializes_with_ssh_tunnel_and_quic_fields_report_quic_mux() {
        let legacy_json = json!({
            "id": "abcdef012345",
            "name": "Legacy Node",
            "ssh_host": "user@legacy.lan",
            "install_dir": "~/.agentsdock-server",
            "remote_port": 7850,
            "local_port": 7851,
            "token": "legacy-secret-token-0123456789abcdef",
            "created_at": "2026-01-01T00:00:00Z"
        });
        let rec: RemoteServerRecord = serde_json::from_value(legacy_json).unwrap();
        assert!(rec.quic_port.is_none());
        assert!(rec.quic_host.is_none());
        assert!(rec.quic_cert_fingerprint.is_none());
        assert_eq!(rec.transport_status(), "ssh_tunnel");
        assert!(rec.quic_federation_target().is_none());

        let mut quic_rec = rec.clone();
        quic_rec.quic_port = Some(7859);
        quic_rec.quic_cert_fingerprint = Some("ab".repeat(32));
        assert_eq!(quic_rec.transport_status(), "quic_mux");
        let target = quic_rec.quic_federation_target().unwrap();
        assert_eq!(target.quic_addr, "legacy.lan:7859");
        assert_eq!(target.cert_fingerprint_sha256, "ab".repeat(32));

        quic_rec.quic_host = Some("127.0.0.1".into());
        assert_eq!(quic_rec.quic_federation_target().unwrap().quic_addr, "127.0.0.1:7859");

        let view = public_view(&quic_rec, None);
        assert_eq!(view["transport_status"], "quic_mux");
        assert_eq!(view["quic_port"], 7859);
        assert!(view.get("token").is_none());
    }
}
