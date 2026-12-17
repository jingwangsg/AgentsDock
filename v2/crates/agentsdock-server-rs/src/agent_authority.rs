//! Capability-scoped `/api/agent/*` authority framework (`F-02`).
//!
//! Mints per-run, per-session capability tokens persisted to mode-`0600` authority files
//! (`AGENTSDOCK_PROVIDER_AUTHORITY_FILE`), validates loopback-only peer IP + constant-time
//! `X-AgentsDock-Provider-Capability` tokens + scope/session/purpose rules, builds helper
//! CLI environments for all 7 helper scripts, and serves artifact publication endpoints.

use crate::auth_middleware::{constant_time_eq_str, ApiError};
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use anyhow::{anyhow, Result};
use axum::extract::{ConnectInfo, Path as AxumPath, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use uuid::Uuid;

pub const PROVIDER_CAPABILITY_HEADER: &str = "x-agentsdock-provider-capability";
pub const DEFAULT_CAPABILITY_TTL_SECS: u64 = 6 * 3600;
pub const AGENT_NEW_CHATS_PER_RUN: usize = 10;

pub const ALL_HELPER_CLIS: [&str; 7] = [
    "agentsdock_chats.py",
    "agentsdock_jobs.py",
    "agentsdock_publish.py",
    "agentsdock_emergency.py",
    "agentsdock_mail.py",
    "agentsdock_team.py",
    "agentsdock_cli_common.py",
];

pub const EMERGENCY_AUTHORITY_DENIED_PURPOSES: [&str; 9] = [
    "chat_mailbox_wake",
    "cross_chat_handoff_delivery",
    "secure_peer_handoff_delivery",
    "handoff_digest",
    "handoff_digest_delivery",
    "group_chat_dispatch",
    "side_chat",
    "subagent",
    "internal",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentScope {
    Chats,
    Jobs,
    Publish,
    Emergency,
    Mail,
    Team,
    Artifacts,
}

impl AgentScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Chats => "chats",
            Self::Jobs => "jobs",
            Self::Publish => "publish",
            Self::Emergency => "emergency",
            Self::Mail => "mail",
            Self::Team => "team",
            Self::Artifacts => "artifacts",
        }
    }

    pub fn parse_action(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chats" | "agent_cross_chat_routes" | "chat_title" => Some(Self::Chats),
            "jobs" => Some(Self::Jobs),
            "publish" => Some(Self::Publish),
            "artifacts" => Some(Self::Artifacts),
            "emergency" => Some(Self::Emergency),
            "mail" | "team_mail" => Some(Self::Mail),
            "team" | "team_read" | "team_send" | "team_skill_publish" => Some(Self::Team),
            _ => None,
        }
    }
}

pub fn provider_turn_may_raise_emergency(purpose: Option<&str>) -> bool {
    let norm = purpose.unwrap_or("").trim().to_ascii_lowercase();
    !EMERGENCY_AUTHORITY_DENIED_PURPOSES.contains(&norm.as_str())
}

#[derive(Debug, Clone)]
pub struct MintCapabilityRequest {
    pub session_id: String,
    pub run_id: String,
    pub scopes: HashSet<AgentScope>,
    pub purpose: Option<String>,
    pub ttl_secs: Option<u64>,
    pub provider_jobs_access: Option<String>,
    pub server_origin: Option<String>,
    pub helper_socket: Option<PathBuf>,
    pub mentioned_targets: HashSet<String>,
    pub exchange_id: Option<String>,
    pub response_route_id: Option<String>,
}

impl MintCapabilityRequest {
    pub fn new(session_id: impl Into<String>, run_id: impl Into<String>, scopes: impl IntoIterator<Item = AgentScope>) -> Self {
        Self {
            session_id: session_id.into(),
            run_id: run_id.into(),
            scopes: scopes.into_iter().collect(),
            purpose: None,
            ttl_secs: None,
            provider_jobs_access: None,
            server_origin: None,
            helper_socket: None,
            mentioned_targets: HashSet::new(),
            exchange_id: None,
            response_route_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityRecord {
    pub server_identity: String,
    pub session_id: String,
    pub run_id: String,
    pub purpose: Option<String>,
    pub scopes: HashSet<AgentScope>,
    pub provider_jobs_access: String,
    pub authority_path: PathBuf,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(skip)]
    owner: Option<Weak<ServerStore>>,
    #[serde(default)]
    pub emergency_requests: HashMap<String, String>,
    #[serde(default)]
    pub new_chats_created: usize,
    #[serde(default)]
    pub mentioned_targets: HashSet<String>,
    #[serde(default)]
    pub exchange_id: Option<String>,
    #[serde(default)]
    pub response_route_id: Option<String>,
}

impl CapabilityRecord {
    fn run_is_live(&self) -> bool {
        self.owner.as_ref().is_none_or(|owner| owner.upgrade()
            .is_some_and(|store| store.run_accepts_provider_actions(&self.session_id, &self.run_id)))
    }

    pub fn allows(&self, scope: AgentScope) -> bool {
        if self.scopes.contains(&scope) {
            return true;
        }
        matches!(
            (scope, self.scopes.contains(&AgentScope::Publish), self.scopes.contains(&AgentScope::Artifacts)),
            (AgentScope::Artifacts, true, _) | (AgentScope::Publish, _, true)
        )
    }
}

#[derive(Debug, Clone)]
pub struct MintedCapability {
    pub token: String,
    pub token_hash: String,
    pub authority_file: PathBuf,
    pub helper_socket: PathBuf,
    pub record: CapabilityRecord,
}

pub struct AuthorityLease {
    registry: Arc<AgentAuthorityRegistry>,
    token_hash: String,
    renewal: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for AuthorityLease {
    fn drop(&mut self) {
        if let Some(task) = self.renewal.take() { task.abort(); }
        self.registry.revoke_token(&self.token_hash);
    }
}

// A helper can read the file just before rotation. Both credentials share the same
// grant and per-run limits, but each credential retains its original deadline.
struct Credential {
    grant: String,
    token: String,
    expires_at: i64,
}

#[derive(Default)]
struct Capabilities {
    grants: HashMap<String, CapabilityRecord>,
    credentials: HashMap<String, Credential>,
}

impl Capabilities {
    fn remove(&mut self, key: &str) {
        if let Some(grant) = self.grants.remove(key) {
            self.credentials.retain(|_, c| c.grant != key);
            let _ = fs::remove_file(grant.authority_path);
        }
    }

    fn grant_mut(&mut self, hash: &str) -> Option<&mut CapabilityRecord> {
        let credential = self.credentials.get(hash)?;
        if Utc::now().timestamp() >= credential.expires_at { return None; }
        self.grants.get_mut(&credential.grant).filter(|grant| grant.run_is_live())
    }
}

pub struct AgentAuthorityRegistry {
    server_identity: String,
    state_dir: PathBuf,
    authority_dir: PathBuf,
    tokens: RwLock<Capabilities>,
    publications: Mutex<HashMap<(String, String), PublishedReceipt>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PublishedReceipt {
    publication_digest: String,
    run_id: String,
    receipts: Vec<Value>,
}

impl AgentAuthorityRegistry {
    pub fn new(server_identity: impl Into<String>, state_dir: &Path) -> Self {
        Self {
            server_identity: server_identity.into(),
            state_dir: state_dir.to_path_buf(),
            authority_dir: state_dir.join("provider_authority"),
            tokens: RwLock::new(Capabilities::default()),
            publications: Mutex::new(HashMap::new()),
        }
    }

    pub fn helper_socket_path(&self) -> PathBuf {
        self.state_dir.join("helper.sock")
    }

    pub fn mint(&self, req: MintCapabilityRequest) -> Result<MintedCapability> {
        self.issue(req, None).map(|(minted, _)| minted)
    }

    fn issue(&self, req: MintCapabilityRequest, owner: Option<Weak<ServerStore>>) -> Result<(MintedCapability, Value)> {
        if req.session_id.trim().is_empty() || req.run_id.trim().is_empty() {
            return Err(anyhow!("session_id and run_id must be non-empty"));
        }
        let now = Utc::now().timestamp();
        let ttl = req.ttl_secs.unwrap_or(DEFAULT_CAPABILITY_TTL_SECS).max(1) as i64;
        let expires_at = now.saturating_add(ttl);
        let token = generate_capability_token();
        let token_hash = sha256_hex(token.as_bytes());
        let nonce = &Uuid::new_v4().simple().to_string()[..16];
        let safe_run: String = req.run_id.chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' })
            .collect();
        let authority_file = self.authority_dir.join(format!("{safe_run}-{nonce}.json"));
        let jobs_access = req.provider_jobs_access.unwrap_or_else(|| {
            if req.scopes.contains(&AgentScope::Jobs) { "full".into() } else { "blocked".into() }
        });
        let origin = req.server_origin.unwrap_or_else(|| "http://127.0.0.1:8787".into());
        let helper_socket = req.helper_socket.unwrap_or_else(|| self.state_dir.join("helper.sock"));
        let mut scope_list: Vec<&str> = req.scopes.iter().map(AgentScope::as_str).collect();
        scope_list.sort_unstable();
        let file_payload = json!({
            "version": 1,
            "server_identity": self.server_identity,
            "provider_server_origin": origin,
            "source_session_id": req.session_id,
            "source_run_id": req.run_id,
            "provider_capability": token,
            "capability": token,
            "provider_jobs_access": jobs_access,
            "helper_socket": helper_socket.to_string_lossy(),
            "scopes": scope_list,
            "purpose": req.purpose,
            "exchange_id": req.exchange_id,
            "response_route_id": req.response_route_id,
            "expires_at": expires_at,
        });
        prepare_authority_file(&self.authority_dir, &file_payload)?.persist(&authority_file)?;
        let record = CapabilityRecord {
            server_identity: self.server_identity.clone(),
            session_id: req.session_id,
            run_id: req.run_id,
            purpose: req.purpose,
            scopes: req.scopes,
            provider_jobs_access: jobs_access,
            authority_path: authority_file.clone(),
            issued_at: now,
            expires_at,
            owner,
            emergency_requests: HashMap::new(),
            new_chats_created: 0,
            mentioned_targets: req.mentioned_targets,
            exchange_id: req.exchange_id,
            response_route_id: req.response_route_id,
        };
        let mut caps = self.tokens.write();
        caps.credentials.insert(token_hash.clone(), Credential { grant: token_hash.clone(), token: token.clone(), expires_at });
        caps.grants.insert(token_hash.clone(), record.clone());
        Ok((MintedCapability { token, token_hash, authority_file, helper_socket, record }, file_payload))
    }

    pub fn mint_leased(self: &Arc<Self>, req: MintCapabilityRequest) -> Result<(MintedCapability, AuthorityLease)> {
        let minted = self.mint(req)?;
        let lease = AuthorityLease { registry: Arc::clone(self), token_hash: minted.token_hash.clone(), renewal: None };
        Ok((minted, lease))
    }

    pub(crate) fn mint_for_run(self: &Arc<Self>, store: &Arc<ServerStore>, req: MintCapabilityRequest) -> Result<(MintedCapability, AuthorityLease)> {
        let (minted, payload) = self.issue(req, Some(Arc::downgrade(store)))?;
        let ttl = minted.record.expires_at - minted.record.issued_at;
        let registry = self.clone();
        let key = minted.token_hash.clone();
        let renewal = tokio::spawn(async move {
            let interval = Duration::from_secs_f64(ttl as f64 / 2.0);
            let mut delay = interval;
            loop {
                tokio::time::sleep(delay).await;
                let registry = registry.clone();
                let key = key.clone();
                let mut next = payload.clone();
                // Never trust edits to a provider-writable file when choosing the origin or scopes.
                let result = tokio::task::spawn_blocking(move || -> Result<bool> {
                    let token = generate_capability_token();
                    let now = Utc::now().timestamp();
                    let expires_at = now + ttl;
                    next["provider_capability"] = json!(token);
                    next["capability"] = json!(token);
                    next["expires_at"] = json!(expires_at);
                    let file = prepare_authority_file(&registry.authority_dir, &next)?;
                    // Commit under the same lock as revocation. An aborted task may already
                    // be writing the temporary file, but must never recreate a dropped lease.
                    let mut caps = registry.tokens.write();
                    let Some(grant) = caps.grants.get_mut(&key) else { return Ok(false) };
                    if !grant.run_is_live() { return Ok(false) }
                    file.persist(&grant.authority_path)?;
                    grant.expires_at = expires_at;
                    caps.credentials.retain(|_, c| c.grant != key || c.expires_at > now);
                    caps.credentials.insert(sha256_hex(token.as_bytes()), Credential { grant: key, token, expires_at });
                    Ok(true)
                }).await;
                match result {
                    Ok(Ok(false)) => break,
                    Ok(Ok(true)) => delay = interval,
                    _ => {
                        tracing::warn!("Could not rotate the live provider credential");
                        delay = interval.min(Duration::from_secs(60));
                    }
                }
            }
        });
        let lease = AuthorityLease { registry: self.clone(), token_hash: minted.token_hash.clone(), renewal: Some(renewal) };
        Ok((minted, lease))
    }

    pub fn revoke_token(&self, token_hash: &str) {
        let mut caps = self.tokens.write();
        let grant = caps.credentials.get(token_hash).map(|c| c.grant.clone());
        caps.remove(grant.as_deref().unwrap_or(token_hash));
    }

    pub fn revoke_run(&self, session_id: &str, run_id: &str) -> usize {
        let mut guard = self.tokens.write();
        let victims: Vec<String> = guard.grants
            .iter()
            .filter(|(_, r)| r.session_id == session_id && r.run_id == run_id)
            .map(|(k, _)| k.clone())
            .collect();
        let count = victims.len();
        for key in victims {
            guard.remove(&key);
        }
        count
    }

    pub fn authorize(&self, peer: Option<SocketAddr>, headers: &HeaderMap, required_scope: AgentScope, session_id: Option<&str>) -> Result<CapabilityRecord, ApiError> {
        ensure_loopback_request(peer, headers)?;
        let token = extract_capability_header(headers)?;
        let token_hash = sha256_hex(token.as_bytes());
        let now = Utc::now().timestamp();
        let guard = self.tokens.read();
        let invalid = || ApiError::detail(StatusCode::FORBIDDEN, "provider capability is invalid");
        let credential = guard.credentials.get(&token_hash).ok_or_else(invalid)?;
        if !constant_time_eq_str(&credential.token, token) { return Err(invalid()); }
        let rec = guard.grants.get(&credential.grant).ok_or_else(invalid)?;
        if !rec.run_is_live() { return Err(invalid()); }
        if rec.server_identity != self.server_identity { return Err(ApiError::detail(StatusCode::FORBIDDEN, "provider capability belongs to another server")); }
        if now >= credential.expires_at { return Err(ApiError::detail(StatusCode::FORBIDDEN, "provider capability has expired")); }
        if let Some(expected_sid) = session_id {
            if rec.session_id != expected_sid { return Err(ApiError::detail(StatusCode::FORBIDDEN, "provider capability is bound to another chat")); }
        }
        if !rec.allows(required_scope) {
            return Err(ApiError::detail(StatusCode::FORBIDDEN, format!("provider capability does not allow {}", required_scope.as_str())));
        }
        if required_scope == AgentScope::Emergency && !provider_turn_may_raise_emergency(rec.purpose.as_deref()) {
            return Err(ApiError::detail(StatusCode::FORBIDDEN, "this turn purpose is not allowed to raise emergency alerts"));
        }
        Ok(rec.clone())
    }

    pub fn reserve_emergency_request(&self, peer: Option<SocketAddr>, headers: &HeaderMap, session_id: &str, request_id: &str, request_digest: &str, per_run_limit: usize) -> Result<CapabilityRecord, ApiError> {
        let _ = self.authorize(peer, headers, AgentScope::Emergency, Some(session_id))?;
        let token_hash = sha256_hex(extract_capability_header(headers)?.as_bytes());
        let mut guard = self.tokens.write();
        let rec = guard.grant_mut(&token_hash).ok_or_else(|| ApiError::detail(StatusCode::FORBIDDEN, "provider capability is no longer attached to this turn"))?;
        if let Some(prev) = rec.emergency_requests.get(request_id) {
            if prev != request_digest { return Err(ApiError::detail(StatusCode::CONFLICT, "emergency request ID was already used with different content")); }
        } else {
            if rec.emergency_requests.len() >= per_run_limit { return Err(ApiError::detail(StatusCode::TOO_MANY_REQUESTS, "this turn already used its emergency contact limit")); }
            rec.emergency_requests.insert(request_id.to_string(), request_digest.to_string());
        }
        Ok(rec.clone())
    }

    pub fn increment_new_chats(&self, headers: &HeaderMap, limit: usize) -> Result<usize, ApiError> {
        let token_hash = sha256_hex(extract_capability_header(headers)?.as_bytes());
        let mut guard = self.tokens.write();
        let rec = guard.grant_mut(&token_hash).ok_or_else(|| ApiError::detail(StatusCode::FORBIDDEN, "provider capability is invalid"))?;
        if rec.new_chats_created >= limit { return Err(ApiError::detail(StatusCode::TOO_MANY_REQUESTS, "this turn already reached its new chat creation limit")); }
        rec.new_chats_created += 1;
        Ok(rec.new_chats_created)
    }

    pub fn active_count(&self) -> usize { self.tokens.read().grants.len() }
}

pub fn registry_for_store(store: &ServerStore) -> Arc<AgentAuthorityRegistry> {
    static REGISTRIES: OnceLock<Mutex<HashMap<String, Arc<AgentAuthorityRegistry>>>> = OnceLock::new();
    let map = REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock();
    guard
        .entry(store.server_identity().to_string())
        .or_insert_with(|| {
            let state_dir = default_state_dir(store);
            Arc::new(AgentAuthorityRegistry::new(store.server_identity(), &state_dir))
        })
        .clone()
}

pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

pub fn has_proxy_headers(headers: &HeaderMap) -> bool {
    ["x-forwarded-for", "forwarded", "x-real-ip", "x-forwarded-host", "x-forwarded-proto", "via"]
        .iter()
        .any(|name| headers.contains_key(*name))
}

pub fn host_header_is_loopback(headers: &HeaderMap) -> bool {
    let Some(raw) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let trimmed = raw.trim().to_ascii_lowercase();
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    if host == "localhost" {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(is_loopback_ip)
}

pub fn ensure_loopback_request(peer: Option<SocketAddr>, headers: &HeaderMap) -> Result<(), ApiError> {
    let err = || ApiError::detail(StatusCode::FORBIDDEN, "agent helper route is restricted to local provider clients");
    if has_proxy_headers(headers) { return Err(err()); }
    match peer {
        Some(addr) if is_loopback_ip(addr.ip()) => Ok(()),
        None if host_header_is_loopback(headers) => Ok(()),
        _ => Err(err()),
    }
}

pub fn peer_addr_from_request<B>(req: &Request<B>) -> Option<SocketAddr> {
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0)
}

pub fn extract_capability_header(headers: &HeaderMap) -> Result<&str, ApiError> {
    if headers.contains_key("x-agentsdock-cross-chat-token") {
        return Err(ApiError::detail(StatusCode::FORBIDDEN, "retired cross-chat header is not accepted"));
    }
    let vals: Vec<_> = headers.get_all(PROVIDER_CAPABILITY_HEADER).iter().collect();
    if vals.len() != 1 { return Err(ApiError::detail(StatusCode::FORBIDDEN, "provider capability is required")); }
    let tok = vals[0].to_str().map(str::trim).map_err(|_| ApiError::detail(StatusCode::FORBIDDEN, "provider capability is invalid"))?;
    if tok.is_empty() { return Err(ApiError::detail(StatusCode::FORBIDDEN, "provider capability is required")); }
    Ok(tok)
}

pub fn build_agent_cli_env(session_id: &str, server_origin: &str, authority_file: &Path, helper_root: &Path, scopes: &[AgentScope]) -> BTreeMap<String, String> {
    let mut actions: Vec<&str> = scopes.iter().map(AgentScope::as_str).collect();
    actions.sort_unstable();
    actions.dedup();
    let origin = server_origin.trim_end_matches('/').to_string();
    let p = |f: &str| helper_root.join(f).to_string_lossy().to_string();
    let helper_socket = resolve_helper_socket_for_env(authority_file, helper_root);
    let mut env = BTreeMap::from([
        ("AGENTSDOCK_CHAT_ID".into(), session_id.to_string()),
        ("AGENTSDOCK_SERVER_URL".into(), origin.clone()),
        ("AGENTSDOCK_PROVIDER_SERVER_ORIGIN".into(), origin),
        ("AGENTSDOCK_PROVIDER_AUTHORITY_FILE".into(), authority_file.to_string_lossy().to_string()),
        ("AGENTSDOCK_PROVIDER_AUTHORITY_ACTIONS".into(), actions.join(",")),
        ("AGENTSDOCK_PROVIDER_JOBS_ACCESS".into(), if scopes.contains(&AgentScope::Jobs) { "full" } else { "blocked" }.into()),
        ("AGENTSDOCK_HELPER_SOCKET".into(), helper_socket.to_string_lossy().to_string()),
        ("AGENTSDOCK_CHATS_CLI".into(), p("agentsdock_chats.py")),
        ("AGENTSDOCK_JOBS_CLI".into(), p("agentsdock_jobs.py")),
        ("AGENTSDOCK_PUBLISH_CLI".into(), p("agentsdock_publish.py")),
        ("AGENTSDOCK_EMERGENCY_CLI".into(), p("agentsdock_emergency.py")),
        ("AGENTSDOCK_MAIL_CLI".into(), p("agentsdock_mail.py")),
        ("AGENTSDOCK_TEAM_CLI".into(), p("agentsdock_team.py")),
        ("AGENTSDOCK_CLI_COMMON".into(), p("agentsdock_cli_common.py")),
        ("NO_PROXY".into(), "127.0.0.1,localhost,::1".into()),
        ("no_proxy".into(), "127.0.0.1,localhost,::1".into()),
    ]);
    if let Ok(exe) = std::env::current_exe() {
        env.insert("AGENTSDOCK_HELPER_BIN".into(), exe.to_string_lossy().to_string());
    }
    env
}

fn resolve_helper_socket_for_env(authority_file: &Path, helper_root: &Path) -> PathBuf {
    if let Ok(raw) = fs::read(authority_file) {
        if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
            if let Some(sock) = val.get("helper_socket").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                return PathBuf::from(sock);
            }
        }
    }
    if let Some(parent) = authority_file.parent() {
        if parent.file_name().and_then(|n| n.to_str()) == Some("provider_authority") {
            if let Some(state_dir) = parent.parent() {
                return state_dir.join("helper.sock");
            }
        }
        return parent.join("helper.sock");
    }
    helper_root.join("helper.sock")
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn generate_capability_token() -> String {
    let seed = format!("{}:{}:{}", Uuid::new_v4(), Uuid::new_v4(), Utc::now().timestamp_nanos_opt().unwrap_or(0));
    format!("cap_{}", sha256_hex(seed.as_bytes()))
}

fn prepare_authority_file(dir: &Path, value: &Value) -> Result<tempfile::NamedTempFile> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    Ok(file)
}

#[derive(Clone)]
struct AuthorityAppState {
    store: Arc<ServerStore>,
    registry: Arc<AgentAuthorityRegistry>,
}

#[derive(Debug, Deserialize)]
struct PublishArtifactsBody {
    publication_id: String,
    files: Vec<Value>,
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let registry = registry_for_store(&store);
    router_with_registry(store, registry)
}

pub fn router_with_registry(store: Arc<ServerStore>, registry: Arc<AgentAuthorityRegistry>) -> Router {
    let st = AuthorityAppState { store, registry };
    Router::new()
        .route("/api/agent/sessions/:id/artifacts", post(publish_artifacts_handler))
        .route("/api/agent/sessions/:id/publish", post(publish_artifacts_handler))
        .with_state(st)
}

async fn publish_artifacts_handler(State(st): State<AuthorityAppState>, AxumPath(session_id): AxumPath<String>, req: Request) -> Response {
    let peer = peer_addr_from_request(&req);
    let headers = req.headers().clone();
    let cap = match st.registry.authorize(peer, &headers, AgentScope::Publish, Some(&session_id)) { Ok(c) => c, Err(e) => return e.into_response() };
    let bytes = match axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await { Ok(b) => b, Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "invalid request body").into_response() };
    let body: PublishArtifactsBody = match serde_json::from_slice(&bytes) { Ok(v) => v, Err(e) => return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid payload: {e}")).into_response() };
    let pub_id = body.publication_id.trim().to_string();
    if pub_id.is_empty() || pub_id.len() > 128 || body.files.is_empty() || body.files.len() > 64 {
        return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "invalid publication_id or files").into_response();
    }
    match st.store.get_session(&session_id) {
        Ok(Some(_)) => {}
        Ok(None) => return ApiError::detail(StatusCode::NOT_FOUND, "session not found").into_response(),
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
    let digest = sha256_hex(&serde_json::to_vec(&body.files).unwrap_or_default());
    if let Some(existing) = st.registry.publications.lock().get(&(session_id.clone(), pub_id.clone())).cloned() {
        if existing.publication_digest != digest { return ApiError::detail(StatusCode::CONFLICT, "publication_id reused with different files").into_response(); }
        return (StatusCode::OK, Json(json!({ "ok": true, "chat_id": session_id, "publication_id": pub_id, "run_id": existing.run_id, "receipts": existing.receipts }))).into_response();
    }
    let mut normalized: Vec<(PathBuf, Option<String>, Option<String>, Option<String>, Option<String>)> =
        Vec::with_capacity(body.files.len());
    for entry in &body.files {
        let (raw_path, filename, content_type, title, text) = match entry {
            Value::String(s) => (s.trim(), None, None, None, None),
            Value::Object(o) => {
                let path = o.get("path").and_then(Value::as_str).map(str::trim).unwrap_or("");
                let filename = o.get("filename").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
                let content_type = o.get("content_type").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
                let title = o.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
                let text = o.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
                (path, filename, content_type, title, text)
            }
            _ => ("", None, None, None, None),
        };
        let path = Path::new(raw_path);
        if raw_path.is_empty() || !path.is_absolute() || !path.is_file() {
            return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("artifact must be an existing absolute file: {raw_path}")).into_response();
        }
        normalized.push((path.to_path_buf(), filename, content_type, title, text));
    }

    let store_bg = st.store.clone();
    let state_dir_bg = st.registry.state_dir.clone();
    let sid_bg = session_id.clone();
    let run_id_bg = cap.run_id.clone();
    let pub_id_bg = pub_id.clone();
    let digest_bg = digest.clone();
    let total_count = normalized.len();
    let receipts = match tokio::task::spawn_blocking(move || -> std::result::Result<Vec<Value>, (StatusCode, String)> {
        let files_store = crate::files_api::FilesStore::new(store_bg, state_dir_bg);
        let mut out = Vec::with_capacity(total_count);
        for (idx, (path, filename, content_type, title, text)) in normalized.into_iter().enumerate() {
            let extra_fields = BTreeMap::from([
                ("publication_id".into(), json!(pub_id_bg)),
                ("publication_digest".into(), json!(digest_bg)),
                ("publication_index".into(), json!(idx)),
                ("publication_count".into(), json!(total_count)),
            ]);
            let (meta, committed) = files_store.register_artifact_for_run(
                &sid_bg,
                Some(run_id_bg.clone()),
                &path,
                filename.as_deref(),
                content_type.as_deref(),
                title,
                text,
                extra_fields,
            )?;
            out.push(json!({
                "artifact_id": meta.id,
                "file_id": meta.id,
                "event_id": committed.id,
                "event_seq": committed.seq,
                "run_id": run_id_bg,
                "filename": meta.name,
                "content_type": meta.mime_type,
                "path": path.to_string_lossy(),
                "size": meta.size,
                "sha256": meta.sha256,
            }));
        }
        Ok(out)
    }).await {
        Ok(Ok(r)) => r,
        Ok(Err((code, detail))) => return ApiError::detail(code, detail).into_response(),
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, format!("artifact publication task failed: {e}")).into_response(),
    };
    st.registry.publications.lock().insert((session_id.clone(), pub_id.clone()), PublishedReceipt { publication_digest: digest, run_id: cap.run_id.clone(), receipts: receipts.clone() });
    (StatusCode::OK, Json(json!({ "ok": true, "chat_id": session_id, "publication_id": pub_id, "run_id": cap.run_id, "receipts": receipts }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;
    use axum::http::HeaderValue;
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    fn test_store(tmp: &TempDir) -> Arc<ServerStore> {
        let db = tmp.path().join("srv.sqlite3");
        Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "tok-secret".into()).unwrap())
    }

    #[test]
    fn mint_writes_mode_0600_file_and_lease_drop_cleans_up() {
        let tmp = TempDir::new().unwrap();
        let reg = Arc::new(AgentAuthorityRegistry::new("srv_abc", tmp.path()));
        let (minted, lease) = reg
            .mint_leased(MintCapabilityRequest::new(
                "sess_1",
                "run_001",
                [AgentScope::Chats, AgentScope::Emergency, AgentScope::Publish],
            ))
            .unwrap();
        assert!(minted.authority_file.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&minted.authority_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::metadata(minted.authority_file.parent().unwrap()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        let parsed: Value = serde_json::from_slice(&fs::read(&minted.authority_file).unwrap()).unwrap();
        assert_eq!(parsed["source_session_id"], "sess_1");
        assert_eq!(parsed["provider_capability"], minted.token);
        assert_eq!(parsed["helper_socket"], tmp.path().join("helper.sock").to_string_lossy().as_ref());
        assert_eq!(minted.helper_socket, tmp.path().join("helper.sock"));

        let mut hdrs = HeaderMap::new();
        hdrs.insert(PROVIDER_CAPABILITY_HEADER, HeaderValue::from_str(&minted.token).unwrap());
        let ok = reg.authorize(Some("127.0.0.1:40000".parse().unwrap()), &hdrs, AgentScope::Emergency, Some("sess_1"));
        assert!(ok.is_ok());

        // Non-loopback peer MUST be rejected with 403.
        let remote = reg.authorize(Some("10.0.0.5:40000".parse().unwrap()), &hdrs, AgentScope::Emergency, Some("sess_1"));
        assert_eq!(remote.unwrap_err().status, StatusCode::FORBIDDEN);

        // Wrong session binding MUST be rejected.
        let wrong_sess = reg.authorize(Some("127.0.0.1:40000".parse().unwrap()), &hdrs, AgentScope::Chats, Some("sess_2"));
        assert_eq!(wrong_sess.unwrap_err().status, StatusCode::FORBIDDEN);

        // Unscoped action MUST be rejected.
        let wrong_scope = reg.authorize(Some("127.0.0.1:40000".parse().unwrap()), &hdrs, AgentScope::Jobs, Some("sess_1"));
        assert_eq!(wrong_scope.unwrap_err().status, StatusCode::FORBIDDEN);

        drop(lease);
        assert!(!minted.authority_file.exists());
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn purpose_denial_and_cli_env_cover_all_7_helpers() {
        let tmp = TempDir::new().unwrap();
        let reg = AgentAuthorityRegistry::new("srv_xyz", tmp.path());
        let mut req = MintCapabilityRequest::new("sess_1", "run_side", [AgentScope::Emergency]);
        req.purpose = Some("side_chat".into());
        let minted = reg.mint(req).unwrap();
        let mut hdrs = HeaderMap::new();
        hdrs.insert(PROVIDER_CAPABILITY_HEADER, HeaderValue::from_str(&minted.token).unwrap());
        let err = reg.authorize(Some("[::1]:5555".parse().unwrap()), &hdrs, AgentScope::Emergency, Some("sess_1")).unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);

        let env = build_agent_cli_env(
            "sess_1",
            "http://127.0.0.1:8787",
            &minted.authority_file,
            Path::new("/opt/agentsdock/server"),
            &[AgentScope::Chats, AgentScope::Jobs, AgentScope::Publish, AgentScope::Emergency, AgentScope::Mail, AgentScope::Team],
        );
        for helper in ALL_HELPER_CLIS {
            assert!(env.values().any(|v| v.ends_with(helper)), "missing helper {helper}");
        }
        assert_eq!(env.get("AGENTSDOCK_PROVIDER_JOBS_ACCESS").map(String::as_str), Some("full"));
        assert_eq!(
            env.get("AGENTSDOCK_HELPER_SOCKET").map(String::as_str),
            Some(tmp.path().join("helper.sock").to_string_lossy().as_ref())
        );
        assert!(
            env.get("AGENTSDOCK_HELPER_BIN").is_some_and(|v| !v.is_empty()),
            "expected AGENTSDOCK_HELPER_BIN to be populated"
        );
    }

    #[tokio::test]
    async fn publish_route_enforces_loopback_capability_and_idempotency() {
        let tmp = TempDir::new().unwrap();
        let store = test_store(&tmp);
        let sess = store.create_session(Some("sess_pub".into()), "Pub".into(), Backend::Claude, None, None, None, None).unwrap();
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let minted = reg.mint(MintCapabilityRequest::new(&sess.id, "run_pub1", [AgentScope::Publish])).unwrap();
        let artifact = tmp.path().join("report.txt");
        fs::write(&artifact, b"hello artifact").unwrap();

        let app = router_with_registry(store.clone(), reg.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/api/agent/sessions/{}/publish", sess.id);

        // Missing token -> 403
        let r0 = client.post(&url).json(&json!({"publication_id": "pub_1", "files": [artifact.to_str().unwrap()]})).send().await.unwrap();
        assert_eq!(r0.status(), StatusCode::FORBIDDEN);

        // Proxy header -> 403
        let r_proxy = client.post(&url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .header("x-forwarded-for", "8.8.8.8")
            .json(&json!({"publication_id": "pub_1", "files": [artifact.to_str().unwrap()]}))
            .send().await.unwrap();
        assert_eq!(r_proxy.status(), StatusCode::FORBIDDEN);

        // Valid loopback capability -> 200 and emits downloadable `artifact_created` event
        let r1 = client.post(&url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"publication_id": "pub_1", "files": [{"path": artifact.to_str().unwrap(), "title": "Report Title"}]}))
            .send().await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let b1: Value = r1.json().await.unwrap();
        assert_eq!(b1["ok"], true);
        assert_eq!(b1["receipts"].as_array().unwrap().len(), 1);
        assert!(b1["receipts"][0]["artifact_id"].as_str().unwrap().starts_with("art_"));
        let created_evs = store.load_session_events_by_types(&sess.id, &["artifact_created"]).unwrap();
        assert_eq!(created_evs.len(), 1);
        assert_eq!(created_evs[0].extra["artifact"]["title"], "Report Title");

        // Idempotent retry returns identical receipt
        let r2 = client.post(&url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"publication_id": "pub_1", "files": [{"path": artifact.to_str().unwrap(), "title": "Report Title"}]}))
            .send().await.unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2: Value = r2.json().await.unwrap();
        assert_eq!(b2["receipts"][0]["event_seq"], b1["receipts"][0]["event_seq"]);

        server.abort();
    }
}
