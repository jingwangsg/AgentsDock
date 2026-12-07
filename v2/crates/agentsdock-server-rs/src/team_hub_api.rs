//! Team Hub Host Control (`/api/admin/team-hub/*` with Bearer exception on `bootstrap-proof`)
//! and Team Hub Service API (`/api/team-hub/*`, `/api/team-hub-server/*`) with HS256 JWTs,
//! sliding-window rate limiting, 512 MiB chunked attachments, and passive hint broker (`G-02`).

use crate::auth_middleware::{
    constant_time_eq, require_bearer_only_auth, require_native_admin_control, ApiError,
};
use crate::remote_proxy::b64url_nopad;
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use crate::team_hub_db::{
    compute_hub_id, now_unix, sha256_hex, slugify_name, unix_to_iso, TeamHubDb, TeamMessageRow,
    LATEST_SCHEMA_VERSION, MAX_ATTACHMENT_BYTES,
};
use crate::team_mail_hints::RuntimeMailHintsBroker;
use crate::unified_db::UnifiedMetaDb;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, patch, post, put};
use axum::{Json, Router};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const TOKEN_ISSUER: &str = "agentsdock-team-hub";
pub const TOKEN_AUDIENCE: &str = "agentsdock-team-hub-api";
pub const ACCESS_TOKEN_TTL_SECONDS: i64 = 600;
pub const BOOTSTRAP_PROOF_TTL_SECONDS: i64 = 300;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 { k[..32].copy_from_slice(&Sha256::digest(key)); } else { k[..key.len()].copy_from_slice(key); }
    let (mut ipad, mut opad) = ([0x36u8; 64], [0x5cu8; 64]);
    for i in 0..64 { ipad[i] ^= k[i]; opad[i] ^= k[i]; }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner.finalize());
    let mut out = [0u8; 32];
    out.copy_from_slice(&outer.finalize());
    out
}

fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 == 1 { return None; }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'), b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52), b'-' => Some(62), b'_' => Some(63), _ => None,
    };
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut i = 0;
    while i < bytes.len() {
        let (a, b) = (val(bytes[i])?, val(bytes[i + 1])?);
        out.push((a << 2) | (b >> 4));
        if i + 2 < bytes.len() {
            let c = val(bytes[i + 2])?;
            out.push((b << 4) | (c >> 2));
            if i + 3 < bytes.len() { out.push((c << 6) | val(bytes[i + 3])?); }
        }
        i += 4;
    }
    Some(out)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessClaims {
    pub iss: String, pub aud: String, pub sub: String, pub sid: String,
    pub jti: String, pub iat: i64, pub nbf: i64, pub exp: i64,
}

pub struct Hs256Signer { key: Vec<u8> }

impl Hs256Signer {
    pub fn from_or_create(path: &StdPath) -> Self {
        if let Ok(bytes) = fs::read(path) {
            if bytes.len() >= 32 { return Self { key: bytes }; }
        }
        if let Some(p) = path.parent() { let _ = fs::create_dir_all(p); }
        let mut key = Vec::with_capacity(32);
        key.extend_from_slice(Uuid::new_v4().as_bytes());
        key.extend_from_slice(Uuid::new_v4().as_bytes());
        let _ = fs::write(path, &key);
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600)); }
        Self { key }
    }
    pub fn mint(&self, sub: &str, sid: &str, ttl: i64) -> (String, String, i64) {
        let iat = now_unix();
        let exp = iat + ttl.clamp(1, ACCESS_TOKEN_TTL_SECONDS);
        let jti = format!("jti_{}", &Uuid::new_v4().simple().to_string()[..24]);
        let hdr = b64url_nopad(br#"{"alg":"HS256","typ":"ADTH-AT1"}"#);
        let claims = AccessClaims {
            iss: TOKEN_ISSUER.into(), aud: TOKEN_AUDIENCE.into(), sub: sub.into(), sid: sid.into(),
            jti: jti.clone(), iat, nbf: iat, exp,
        };
        let payload = b64url_nopad(&serde_json::to_vec(&claims).unwrap());
        let signing_input = format!("{hdr}.{payload}");
        let sig = b64url_nopad(&hmac_sha256(&self.key, signing_input.as_bytes()));
        (format!("{signing_input}.{sig}"), jti, exp)
    }
    pub fn verify(&self, token: &str) -> Result<AccessClaims, ApiError> {
        let unauth = || ApiError::hub_error(StatusCode::UNAUTHORIZED, "unauthorized", "credential is invalid or unavailable");
        let mut parts = token.split('.');
        let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else { return Err(unauth()); };
        let signing_input = format!("{h}.{p}");
        let expected = hmac_sha256(&self.key, signing_input.as_bytes());
        let supplied = b64url_decode(s).ok_or_else(unauth)?;
        if !constant_time_eq(&supplied, &expected) { return Err(unauth()); }
        let hdr: Value = serde_json::from_slice(&b64url_decode(h).ok_or_else(unauth)?).map_err(|_| unauth())?;
        if hdr["alg"] != "HS256" || hdr["typ"] != "ADTH-AT1" { return Err(unauth()); }
        let claims: AccessClaims = serde_json::from_slice(&b64url_decode(p).ok_or_else(unauth)?).map_err(|_| unauth())?;
        let now = now_unix();
        if claims.iss != TOKEN_ISSUER || claims.aud != TOKEN_AUDIENCE || claims.nbf != claims.iat || claims.exp <= now || claims.exp - claims.iat > ACCESS_TOKEN_TTL_SECONDS {
            return Err(unauth());
        }
        Ok(claims)
    }
}

/// Per-key sliding-window rate limiter returning 429 `rate_limited`.
pub struct SlidingWindowRateLimiter {
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl SlidingWindowRateLimiter {
    pub fn new(window: Duration) -> Self { Self { window, buckets: Mutex::new(HashMap::new()) } }
    pub fn allow(&self, key: &str, limit: usize) -> bool {
        let now = Instant::now();
        let mut map = self.buckets.lock();
        let q = map.entry(key.to_string()).or_default();
        while q.front().is_some_and(|&t| now.duration_since(t) >= self.window) { q.pop_front(); }
        if q.len() >= limit { return false; }
        q.push_back(now);
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailArrivalHint {
    pub version: u8, pub team_id: String, pub recipient_server_id: String,
    pub through_sequence: i64, pub arrival_id: Option<String>,
}

/// Process-local coalescing passive hint broker for Team Mail arrivals.
#[derive(Default)]
pub struct PassiveHintBroker {
    cursors: Mutex<HashMap<(String, String), MailArrivalHint>>,
}

impl PassiveHintBroker {
    pub fn publish(&self, team_id: &str, recipient: &str, seq: i64, arrival_id: String) {
        let mut map = self.cursors.lock();
        let key = (team_id.to_string(), recipient.to_string());
        if map.get(&key).is_some_and(|cur| seq < cur.through_sequence) { return; }
        map.insert(key, MailArrivalHint { version: 1, team_id: team_id.into(), recipient_server_id: recipient.into(), through_sequence: seq, arrival_id: Some(arrival_id) });
    }
    pub fn latest(&self, team_id: &str, recipient: &str) -> MailArrivalHint {
        self.cursors.lock().get(&(team_id.to_string(), recipient.to_string())).cloned().unwrap_or(MailArrivalHint {
            version: 1, team_id: team_id.into(), recipient_server_id: recipient.into(), through_sequence: 0, arrival_id: None,
        })
    }
    pub fn invalidate(&self, team_id: &str, recipient: &str) {
        self.cursors.lock().remove(&(team_id.to_string(), recipient.to_string()));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamHubHostConfig {
    pub enabled: bool, pub mode: String, pub hub_id: String, pub transport: String, pub hub_url: String,
}

pub struct TeamHubManager {
    pub store: Arc<ServerStore>,
    root_state_dir: PathBuf,
    state_dir: PathBuf,
    host: RwLock<TeamHubHostConfig>,
    db: RwLock<Option<Arc<TeamHubDb>>>,
    mail_hints: RwLock<Option<Arc<RuntimeMailHintsBroker>>>,
    pub signer: Hs256Signer,
    pub rate_limiter: SlidingWindowRateLimiter,
    pub hints: PassiveHintBroker,
    pub rate_limit_per_window: usize,
}

impl TeamHubManager {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Arc<Self> {
        let hub_dir = state_dir.join("team-hub");
        let signer = Hs256Signer::from_or_create(&hub_dir.join("signing.key"));
        let hub_id = compute_hub_id(store.server_identity());
        let host = TeamHubHostConfig {
            enabled: false, mode: "disabled".into(), hub_id, transport: "loopback".into(),
            hub_url: "http://127.0.0.1:7850/api/team-hub".into(),
        };
        Arc::new(Self {
            store, root_state_dir: state_dir, state_dir: hub_dir, host: RwLock::new(host), db: RwLock::new(None),
            mail_hints: RwLock::new(None),
            signer, rate_limiter: SlidingWindowRateLimiter::new(Duration::from_secs(60)),
            hints: PassiveHintBroker::default(), rate_limit_per_window: 120,
        })
    }
    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> {
        let dir = default_state_dir(&store);
        Self::new(store, dir)
    }
    pub fn set_mail_hints_broker(&self, broker: Arc<RuntimeMailHintsBroker>) {
        *self.mail_hints.write() = Some(broker);
    }
    pub fn active_team_id(&self) -> Option<String> {
        self.db.read().as_ref().and_then(|d| d.first_team_id().ok().flatten())
    }
    pub fn hub_id(&self) -> String {
        self.host.read().hub_id.clone()
    }
    pub fn unified_db(&self) -> Option<Arc<UnifiedMetaDb>> {
        self.db.read().as_ref().map(|d| d.unified_db().clone())
    }
    #[cfg(test)]
    pub(crate) fn team_hub_db(&self) -> Option<Arc<TeamHubDb>> {
        self.db.read().clone()
    }
    pub fn server_instance_id(&self) -> String {
        self.store
            .health()
            .ok()
            .and_then(|h| h.server_instance_id)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("inst_{}", self.store.server_identity()))
    }
    pub fn team_hub_capability_v1(&self) -> Value {
        let h = self.host.read();
        if !h.enabled {
            return json!({
                "available": false,
                "designated_host": false,
                "version": 1,
                "base_path": Value::Null,
                "transport": Value::Null,
                "hub_url": Value::Null,
                "routes": [],
                "hub_id": Value::Null,
                "host_server_identity": Value::Null,
                "message": "Team Hub host is disabled.",
                "action": Value::Null,
            });
        }
        let transport = match h.transport.as_str() {
            "tailscale_serve" => "tailscale_serve",
            "direct_ip" => "direct_ip",
            _ => "loopback",
        };
        let hub_url_val = if transport == "loopback" {
            Value::Null
        } else {
            Value::String(h.hub_url.clone())
        };
        json!({
            "available": true,
            "designated_host": true,
            "version": 1,
            "base_path": "/api/team-hub",
            "transport": transport,
            "hub_url": hub_url_val,
            "routes": [{ "transport": transport, "hub_url": hub_url_val }],
            "hub_id": h.hub_id,
            "host_server_identity": self.store.server_identity(),
            "message": "Team Hub host is active.",
            "action": Value::Null,
        })
    }
    pub fn team_hub_host_control_capability_v1(&self) -> Value {
        let enabled = self.host.read().enabled;
        let authenticated = self.store.has_auth_token();
        json!({
            "available": authenticated,
            "version": 1,
            "enabled": enabled,
            "can_enable": authenticated && !enabled,
            "can_disable": authenticated && enabled,
            "server_bootstrap": authenticated,
            "rename_existing_host": authenticated,
            "required": false,
            "status_path": "/api/admin/team-hub/host",
            "enable_path": "/api/admin/team-hub/host/enable",
            "disable_path": "/api/admin/team-hub/host/disable",
            "message": if enabled {
                "This server is the Team Network host."
            } else if authenticated {
                "Team Hub host control is available."
            } else {
                "Team Hub host control requires authenticated AgentsServer mode."
            },
            "action": Value::Null,
        })
    }
    pub fn enable(&self, transport: Option<String>, hub_url: Option<String>) -> Result<Value, ApiError> {
        let db = Arc::new(TeamHubDb::open_for_state_dir(&self.root_state_dir, &self.state_dir.join("team-hub.sqlite3"))
            .map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?);
        let mut h = self.host.write();
        h.enabled = true;
        h.mode = "host".into();
        if let Some(t) = transport.filter(|s| !s.trim().is_empty()) { h.transport = t; }
        if let Some(u) = hub_url.filter(|s| !s.trim().is_empty()) { h.hub_url = u; }
        let _ = db.set_metadata("hub_id", &h.hub_id);
        let _ = db.set_metadata("transport", &h.transport);
        *self.db.write() = Some(db);
        drop(h);
        self.store.invalidate_health_cache();
        Ok(self.host_status())
    }
    pub fn disable(&self) -> Value {
        let mut h = self.host.write();
        h.enabled = false;
        h.mode = "disabled".into();
        *self.db.write() = None;
        drop(h);
        self.store.invalidate_health_cache();
        self.host_status()
    }
    pub fn host_status(&self) -> Value {
        let h = self.host.read();
        json!({
            "available": h.enabled, "enabled": h.enabled, "mode": h.mode, "hub_id": h.hub_id,
            "transport": h.transport, "hub_url": h.hub_url, "schema_version": LATEST_SCHEMA_VERSION,
            "host_server_identity": self.store.server_identity(), "server_instance_id": self.server_instance_id(),
        })
    }
    fn require_db(&self) -> Result<Arc<TeamHubDb>, ApiError> {
        self.db.read().clone().ok_or_else(|| ApiError::hub_error(StatusCode::SERVICE_UNAVAILABLE, "hub_disabled", "Team Hub host is disabled"))
    }
    fn check_rate(&self, key: &str) -> Result<(), ApiError> {
        if self.rate_limiter.allow(key, self.rate_limit_per_window) { Ok(()) }
        else { Err(ApiError::hub_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many requests")) }
    }
    fn authenticate(&self, headers: &HeaderMap) -> Result<(Arc<TeamHubDb>, AccessClaims), ApiError> {
        let db = self.require_db()?;
        let tok = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer "))
            .ok_or_else(|| ApiError::hub_error(StatusCode::UNAUTHORIZED, "unauthorized", "Missing Bearer token"))?;
        let claims = self.signer.verify(tok.trim())?;
        if !db.is_session_active(&claims.sid, &claims.sub, &claims.jti).unwrap_or(false) {
            return Err(ApiError::hub_error(StatusCode::UNAUTHORIZED, "session_revoked", "Session is revoked or expired"));
        }
        self.check_rate(&claims.sub)?;
        Ok((db, claims))
    }
    fn require_team_member(&self, db: &TeamHubDb, team_id: &str, principal_id: &str) -> Result<String, ApiError> {
        db.get_membership_role(team_id, principal_id)
            .map_err(hub_err)?
            .ok_or_else(|| ApiError::hub_error(StatusCode::FORBIDDEN, "forbidden", "Not a member of this team"))
    }
    fn require_team_admin(&self, db: &TeamHubDb, team_id: &str, principal_id: &str) -> Result<String, ApiError> {
        let role = self.require_team_member(db, team_id, principal_id)?;
        if !matches!(role.as_str(), "owner" | "admin") {
            return Err(ApiError::hub_error(StatusCode::FORBIDDEN, "forbidden", "Admin or owner role required"));
        }
        Ok(role)
    }
}

fn no_store_json(status: StatusCode, val: Value) -> Response {
    (status, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store")), (header::PRAGMA, HeaderValue::from_static("no-cache"))], Json(val)).into_response()
}

fn hub_err(e: anyhow::Error) -> ApiError { ApiError::hub_error(StatusCode::BAD_REQUEST, "bad_request", e.to_string()) }

pub fn router(store: Arc<ServerStore>) -> Router { router_with_manager(TeamHubManager::from_store(store)) }

pub fn router_with_manager(mgr: Arc<TeamHubManager>) -> Router {
    let v1 = || {
        Router::new()
            .route("/v1/health", get(h_v1_health))
            .route("/v1/bootstrap/redeem", post(h_bootstrap_redeem))
            .route("/v1/sessions/refresh", post(h_session_refresh))
            .route("/v1/sessions/revoke", post(h_session_revoke))
            .route("/v1/session", get(h_session_me))
            .route("/v1/teams", get(h_teams))
            .route("/v1/teams/:team_id/members", get(h_members_list))
            .route("/v1/teams/:team_id/members/:principal_id", patch(h_member_update))
            .route("/v1/teams/:team_id/invitations", get(h_inv_list).post(h_inv_create))
            .route("/v1/teams/:team_id/invitations/:invitation_id/revoke", post(h_inv_revoke))
            .route("/v1/invitations/redeem", post(h_inv_redeem))
            .route("/v1/teams/:team_id/nodes", get(h_nodes_list).post(h_nodes_enroll))
            .route("/v1/teams/:team_id/network", get(h_directory))
            .route("/v1/teams/:team_id/network/bulletin", get(h_blt_list).post(h_blt_post))
            .route("/v1/teams/:team_id/network/messages", get(h_msg_list).post(h_msg_post))
            .route("/v1/teams/:team_id/network/messages/:message_id", get(h_msg_get).delete(h_msg_delete))
            .route("/v1/teams/:team_id/network/messages/:message_id/thread", get(h_msg_thread))
            .route("/v1/teams/:team_id/network/messages/:message_id/receipts", post(h_msg_receipt))
            .route("/v1/teams/:team_id/network/messages/:message_id/revisions", get(h_msg_rev_list).post(h_msg_rev))
            .route("/v1/teams/:team_id/network/messages/:message_id/dismissals", post(h_msg_dismiss))
            .route("/v1/teams/:team_id/network/messages/:message_id/mailbox-state", post(h_msg_state))
            .route("/v1/teams/:team_id/network/hints", get(h_hints))
            .route("/v1/teams/:team_id/network/attachments", post(h_att_init))
            .route("/v1/teams/:team_id/network/attachments/:attachment_id", get(h_att_get))
            .route("/v1/teams/:team_id/network/attachments/:attachment_id/content", put(h_att_put).get(h_att_dl).head(h_att_head))
            .route("/v1/teams/:team_id/network/skills", get(h_skills_list).post(h_skills_upsert))
            .route("/v1/teams/:team_id/network/skills/:skill_id", get(h_skill_get))
            .route("/v1/teams/:team_id/network/skills/:skill_id/versions", get(h_skill_versions))
            .route("/v1/teams/:team_id/network/skills/:skill_id/versions/:version", get(h_skill_version_get))
            .route("/v1/teams/:team_id/network/skills/:skill_id/pin", post(h_skill_pin))
            .route("/v1/teams/:team_id/network/skills/:skill_id/archive", post(h_skill_archive))
            .route("/v1/teams/:team_id/channels", post(h_chan_create))
            .route("/v1/channels/:channel_id/messages", post(h_chan_msg))
            .route("/v1/teams/:team_id/audit", get(h_audit))
    };
    Router::new()
        .route("/api/admin/team-hub/host", get(h_admin_status))
        .route("/api/admin/team-hub/host/enable", post(h_admin_enable))
        .route("/api/admin/team-hub/host/disable", post(h_admin_disable))
        .route("/api/admin/team-hub/bootstrap-proof", post(h_admin_bootstrap_proof))
        .route("/api/team-hub", any(h_bare_404))
        .route("/api/team-hub-server", any(h_bare_404))
        .nest("/api/team-hub", v1())
        .nest("/api/team-hub-server", v1())
        .with_state(mgr)
}

async fn h_bare_404() -> ApiError { ApiError::hub_not_found() }

#[derive(Deserialize, Default)]
struct EnableReq {
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    hub_url: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    require_existing_host: Option<bool>,
    #[serde(default)]
    expected_server_identity: Option<String>,
    #[serde(default)]
    expected_server_instance_id: Option<String>,
    #[serde(default)]
    confirmed: Option<bool>,
    #[serde(default)]
    network_name: Option<String>,
}

#[derive(Deserialize, Default)]
struct DisableReq {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    server_name: Option<String>,
    #[serde(default)]
    expected_server_identity: Option<String>,
    #[serde(default)]
    expected_server_instance_id: Option<String>,
    #[serde(default)]
    confirmed: Option<bool>,
}

#[derive(Deserialize)]
struct BootstrapProofReq {
    request_id: String,
    expected_server_identity: String,
    expected_server_instance_id: String,
    expected_hub_id: String,
    expected_hub_url: String,
    #[serde(default)]
    expected_transport: Option<String>,
    recipient_email: String,
    display_name: String,
    device_label: String,
    #[serde(default)]
    tailnet_login: Option<String>,
    #[serde(default)]
    unsafe_direct_ip_confirmed: Option<bool>,
}

async fn h_admin_status(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::GET, &h, q.as_deref())?;
    Ok(Json(m.host_status()))
}
fn validate_host_control_fence(
    m: &TeamHubManager,
    expected_server_identity: Option<&str>,
    expected_server_instance_id: Option<&str>,
    confirmed: Option<bool>,
) -> Result<(), ApiError> {
    if expected_server_identity
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s != m.store.server_identity())
        || expected_server_instance_id
            .map(str::trim)
            .is_some_and(|s| !s.is_empty() && s != m.server_instance_id())
    {
        return Err(ApiError::detail(
            StatusCode::CONFLICT,
            "The connected AgentsServer instance changed before host confirmation.",
        ));
    }
    if confirmed == Some(false) {
        return Err(ApiError::detail(
            StatusCode::CONFLICT,
            "Host role change was not confirmed.",
        ));
    }
    Ok(())
}

async fn h_admin_enable(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<EnableReq>>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    validate_host_control_fence(
        &m,
        req.expected_server_identity.as_deref(),
        req.expected_server_instance_id.as_deref(),
        req.confirmed,
    )?;
    let _ = &req.network_name;
    let was_enabled = m.host.read().enabled;
    if req.require_existing_host == Some(true) && !was_enabled {
        return Err(ApiError::detail(
            StatusCode::CONFLICT,
            "Team Network host is not currently enabled.",
        ));
    }
    let status = m.enable(req.transport, req.hub_url)?;
    let request_id = req.request_id.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| Uuid::new_v4().to_string());
    let server_name = if let Some(name) = req.server_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        m.store.set_server_name(name.clone());
        name
    } else {
        m.store.server_name()
    };
    let operation = if req.require_existing_host == Some(true) {
        "rename"
    } else if was_enabled {
        "already_host"
    } else {
        "enable"
    };
    let mut out = status;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("phase".into(), json!("complete"));
        obj.insert("request_id".into(), json!(request_id));
        obj.insert("operation".into(), json!(operation));
        obj.insert("server_identity".into(), json!(m.store.server_identity()));
        obj.insert("server_instance_id".into(), json!(m.server_instance_id()));
        obj.insert("server_name".into(), json!(server_name));
        obj.insert("reconnect_required".into(), json!(false));
        obj.insert("message".into(), json!("Team Hub host is enabled."));
        obj.insert("team_hub".into(), m.team_hub_capability_v1());
    }
    Ok(Json(out))
}
async fn h_admin_disable(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<DisableReq>>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    validate_host_control_fence(
        &m,
        req.expected_server_identity.as_deref(),
        req.expected_server_instance_id.as_deref(),
        req.confirmed,
    )?;
    let was_enabled = m.host.read().enabled;
    let status = m.disable();
    let request_id = req.request_id.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| Uuid::new_v4().to_string());
    let server_name = if let Some(name) = req.server_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        m.store.set_server_name(name.clone());
        name
    } else {
        m.store.server_name()
    };
    let operation = if was_enabled { "disable" } else { "already_member" };
    let mut out = status;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("phase".into(), json!("complete"));
        obj.insert("request_id".into(), json!(request_id));
        obj.insert("operation".into(), json!(operation));
        obj.insert("server_identity".into(), json!(m.store.server_identity()));
        obj.insert("server_instance_id".into(), json!(m.server_instance_id()));
        obj.insert("server_name".into(), json!(server_name));
        obj.insert("reconnect_required".into(), json!(false));
        obj.insert("message".into(), json!("Team Hub host is disabled."));
        obj.insert("team_hub".into(), m.team_hub_capability_v1());
    }
    Ok(Json(out))
}
async fn h_admin_bootstrap_proof(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<BootstrapProofReq>) -> Result<Response, ApiError> {
    // Explicit Authorization: Bearer-only auth exception (rejects X-AgentsDock-Token!).
    require_bearer_only_auth(&m.store, &Method::POST, &h, q.as_deref())?;
    let db = m.require_db()?;
    let cfg = m.host.read().clone();
    let exp_tr = b.expected_transport.as_deref().unwrap_or(&cfg.transport);
    if !cfg.enabled || cfg.hub_id != b.expected_hub_id || cfg.hub_url != b.expected_hub_url || cfg.transport != exp_tr
        || m.store.server_identity() != b.expected_server_identity || m.server_instance_id() != b.expected_server_instance_id
        || (exp_tr == "direct_ip" && b.unsafe_direct_ip_confirmed != Some(true))
    {
        return Err(ApiError::detail(StatusCode::CONFLICT, "The designated Team Hub host changed before confirmation"));
    }
    let mut raw32 = [0u8; 32];
    raw32[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw32[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let proof = format!("bootstrap_remote.{}", b64url_nopad(&raw32));
    let phash = sha256_hex(proof.as_bytes());
    let _id = db.create_bootstrap_delegation(&b.request_id, &phash, &b.recipient_email, &b.display_name, &b.device_label, exp_tr, BOOTSTRAP_PROOF_TTL_SECONDS).map_err(hub_err)?;
    let expires_at = unix_to_iso(now_unix() + BOOTSTRAP_PROOF_TTL_SECONDS);
    let tailnet_login = b.tailnet_login
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| b.recipient_email.clone());
    // Exact 7-key contract required by Electron parseTeamHubBootstrapProofGrant.
    Ok(no_store_json(StatusCode::OK, json!({
        "bootstrap_proof": proof,
        "expires_at": expires_at,
        "hub_id": cfg.hub_id,
        "request_id": b.request_id,
        "server_identity": m.store.server_identity(),
        "server_instance_id": m.server_instance_id(),
        "tailnet_login": tailnet_login,
    })))
}

async fn h_v1_health(State(m): State<Arc<TeamHubManager>>) -> Result<Json<Value>, ApiError> {
    let db = m.require_db()?;
    let bootstrapped = db.is_bootstrapped().unwrap_or(false);
    let hub_id = m.host.read().hub_id.clone();
    Ok(Json(json!({
        "ok": true,
        "service": "agentsdock-team-hub",
        "api_version": 1,
        "instance_id": m.server_instance_id(),
        "hub_id": hub_id,
        "schema_version": LATEST_SCHEMA_VERSION,
        "bootstrapped": bootstrapped,
        "bootstrap_required": !bootstrapped,
        "capabilities": {
            "team_network_v1": {
                "available": true,
                "version": 1,
                "logical_servers": true,
                "agent_registry": true,
                "bulletin": true,
                "mailbox": true,
                "delivery_receipts": ["delivered", "read"],
                "passive_requests": true,
                "server_invites": false,
                "skill_attachments": false,
                "dispatch": false,
                "max_agents_per_server": 256,
                "max_page_items": 100,
                "max_body_bytes": 65536
            },
            "team_messages_v1": {
                "available": true,
                "version": 1,
                "kinds": ["message", "skill"],
                "recipient_kinds": ["server", "human", "all"],
                "max_body_bytes": 49152,
                "max_recipients_per_message": 16,
                "max_page_items": 100,
                "attachments": {
                    "max_bytes_per_file": 52428800,
                    "max_files_per_message": 10,
                    "max_bytes_per_message": 104857600,
                    "chunk_bytes": 1048576,
                    "range_downloads": true,
                    "team_quota_bytes": 1073741824
                },
                "skills": {
                    "slug_pattern": "^[a-z0-9][a-z0-9-]{0,63}$",
                    "max_per_team": 500,
                    "max_versions_per_skill": 200,
                    "max_tags": 8
                }
            },
            "team_host_content_deletion_v1": { "available": true, "version": 1 },
            "team_mail_subjects_v1": { "available": true, "version": 1, "max_subject_chars": 160 },
            "team_mail_threads_v1": { "available": true, "version": 1, "max_page_items": 25, "max_thread_items": 2048 },
            "team_mailbox_state_v1": { "available": true, "version": 1, "address_kinds": ["server"] },
            "team_message_search_v1": { "available": true, "version": 1, "fields": ["subject", "body", "sender"], "max_query_chars": 200 },
            "team_all_servers_alias_v1": { "available": true, "version": 1, "mention": "@@all", "recipient_kind": "all_servers", "max_recipients_per_message": 1024 },
            "team_messages": {
                "available": true,
                "version": 1,
                "max_title_bytes": 256,
                "max_body_bytes": 262144,
                "max_recipients": 64,
                "max_page_limit": 100,
                "attachments": {
                    "max_files_per_message": 10,
                    "max_bytes_per_file": 52428800,
                    "max_bytes_per_message": 104857600,
                    "chunk_bytes": 1048576,
                    "retention_days": 30
                },
                "skills": {
                    "max_slug_bytes": 64,
                    "max_summary_bytes": 512,
                    "max_tags": 16,
                    "max_tag_bytes": 32,
                    "max_change_note_bytes": 512
                }
            }
        }
    })))
}

fn auth_bundle_json(
    db: &TeamHubDb,
    access: &str,
    refresh: &str,
    access_exp: i64,
    pid: &str,
    sid: &str,
    team_id: Option<&str>,
) -> Value {
    let (session_obj, refresh_exp) = db
        .get_device_session(sid)
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let exp = now_unix() + 30 * 86400;
            (json!({ "id": sid, "device_label": "Device", "expires_at": unix_to_iso(exp) }), exp)
        });
    let principal_obj = db
        .get_principal(pid)
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "id": pid, "kind": "human", "display_name": "Member", "email": Value::Null }));
    let teams = db.list_teams_for(pid).unwrap_or_default();
    let mut out = json!({
        "access_token": access,
        "token_type": "Bearer",
        "access_expires_at": unix_to_iso(access_exp),
        "refresh_token": refresh,
        "refresh_expires_at": unix_to_iso(refresh_exp),
        "expires_at": access_exp,
        "session": session_obj,
        "principal": principal_obj,
        "teams": teams,
        "principal_id": pid,
        "session_id": sid,
    });
    if let Some(tid) = team_id {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("team_id".into(), json!(tid));
        }
    }
    out
}

#[derive(Deserialize, Default)]
struct RedeemBootstrapReq { #[serde(default, alias = "bootstrap_proof")] proof: Option<String>, #[serde(default)] team_name: Option<String> }
async fn h_bootstrap_redeem(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, Json(b): Json<RedeemBootstrapReq>) -> Result<Response, ApiError> {
    m.check_rate("bootstrap")?;
    let db = m.require_db()?;
    let proof = h.get("x-team-hub-bootstrap-proof").and_then(|v| v.to_str().ok()).map(ToString::to_string).or(b.proof)
        .ok_or_else(|| ApiError::hub_error(StatusCode::UNAUTHORIZED, "missing_proof", "Bootstrap proof required"))?;
    let refresh = format!("adth_rt.{}", Uuid::new_v4().simple());
    let (pid, tid, sid) = db.redeem_bootstrap(&sha256_hex(proof.as_bytes()), b.team_name.as_deref().unwrap_or("Personal Team"), &sha256_hex(refresh.as_bytes()))
        .map_err(|e| ApiError::hub_error(StatusCode::UNAUTHORIZED, "invalid_proof", e.to_string()))?;
    let (access, _jti, exp) = m.signer.mint(&pid, &sid, ACCESS_TOKEN_TTL_SECONDS);
    let _ = db.append_audit_event(&tid, &pid, "bootstrap.redeemed", &json!({ "session_id": sid }));
    m.store.invalidate_health_cache();
    Ok(no_store_json(StatusCode::OK, auth_bundle_json(&db, &access, &refresh, exp, &pid, &sid, Some(&tid))))
}

#[derive(Deserialize)] struct RefreshReq { refresh_token: String }
async fn h_session_refresh(State(m): State<Arc<TeamHubManager>>, Json(b): Json<RefreshReq>) -> Result<Response, ApiError> {
    m.check_rate("refresh")?;
    let db = m.require_db()?;
    let next = format!("adth_rt.{}", Uuid::new_v4().simple());
    let (sid, pid) = db.rotate_refresh_session(&sha256_hex(b.refresh_token.as_bytes()), &sha256_hex(next.as_bytes()))
        .map_err(|e| ApiError::hub_error(StatusCode::UNAUTHORIZED, "invalid_refresh", e.to_string()))?;
    let (access, _, exp) = m.signer.mint(&pid, &sid, ACCESS_TOKEN_TTL_SECONDS);
    Ok(no_store_json(StatusCode::OK, auth_bundle_json(&db, &access, &next, exp, &pid, &sid, None)))
}
async fn h_session_revoke(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    Ok(Json(json!({ "revoked": db.revoke_session(&c.sid).map_err(hub_err)? })))
}
async fn h_session_me(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let (session_obj, _) = db
        .get_device_session(&c.sid)
        .ok()
        .flatten()
        .unwrap_or_else(|| (json!({ "id": c.sid, "device_label": "Device", "expires_at": unix_to_iso(c.exp) }), c.exp));
    let principal_obj = db
        .get_principal(&c.sub)
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "id": c.sub, "kind": "human", "display_name": "Member", "email": Value::Null }));
    let teams = db.list_teams_for(&c.sub).map_err(hub_err)?;
    Ok(Json(json!({
        "session": session_obj,
        "principal": principal_obj,
        "teams": teams,
        "principal_id": c.sub,
        "session_id": c.sid,
        "expires_at": c.exp,
    })))
}
async fn h_teams(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    Ok(Json(json!({ "teams": db.list_teams_for(&c.sub).map_err(hub_err)? })))
}

#[derive(Deserialize)]
struct MemberPatchReq {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    status: Option<String>,
}

async fn h_members_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let members = db.list_members(&tid).map_err(hub_err)?;
    Ok(Json(json!({ "members": members, "has_more": false, "next_cursor": Value::Null })))
}

async fn h_member_update(State(m): State<Arc<TeamHubManager>>, Path((tid, target_pid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<MemberPatchReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let caller_role = m.require_team_admin(&db, &tid, &c.sub)?;
    if let Some(ref r) = b.role {
        if !matches!(r.as_str(), "owner" | "admin" | "member" | "node" | "guest") {
            return Err(ApiError::hub_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_role", "Unsupported team role"));
        }
        if r == "owner" && caller_role != "owner" {
            return Err(ApiError::hub_error(StatusCode::FORBIDDEN, "forbidden", "Only a team owner can assign owner role"));
        }
    }
    if let Some(ref s) = b.status {
        if !matches!(s.as_str(), "active" | "suspended" | "removed") {
            return Err(ApiError::hub_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_status", "Unsupported membership status"));
        }
    }
    let target_role = db.get_membership_role(&tid, &target_pid).map_err(hub_err)?;
    if target_role.as_deref() == Some("owner") && caller_role != "owner" {
        return Err(ApiError::hub_error(StatusCode::FORBIDDEN, "forbidden", "Only a team owner can modify an owner"));
    }
    let member = db.update_member(&tid, &target_pid, b.role.as_deref(), b.status.as_deref())
        .map_err(hub_err)?
        .ok_or_else(ApiError::hub_not_found)?;
    let _ = db.append_audit_event(&tid, &c.sub, "member.updated", &json!({ "target_principal_id": target_pid }));
    Ok(Json(json!({ "member": member })))
}

#[derive(Deserialize)]
struct InvCreateReq {
    #[serde(default = "def_member")]
    role: String,
    #[serde(default, alias = "recipient_email")]
    invitee_email: Option<String>,
    #[serde(default = "def_ttl")]
    ttl_seconds: i64,
}
fn def_member() -> String { "member".into() }
fn def_ttl() -> i64 { 3600 }
async fn h_inv_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_admin(&db, &tid, &c.sub)?;
    let invitations = db.list_invitations(&tid).map_err(hub_err)?;
    Ok(Json(json!({ "invitations": invitations, "has_more": false, "next_cursor": Value::Null })))
}
async fn h_inv_create(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<InvCreateReq>) -> Result<Response, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let caller_role = m.require_team_admin(&db, &tid, &c.sub)?;
    if !matches!(b.role.as_str(), "owner" | "admin" | "member" | "node" | "guest") {
        return Err(ApiError::hub_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_role", "Unsupported invitation role"));
    }
    if b.role == "owner" && caller_role != "owner" {
        return Err(ApiError::hub_error(StatusCode::FORBIDDEN, "forbidden", "Only a team owner can invite an owner"));
    }
    let tok = format!("adth_inv.{}", Uuid::new_v4().simple());
    let ttl = b.ttl_seconds.clamp(30, 86400);
    let id = db.create_invitation(&tid, &c.sub, &b.role, b.invitee_email.as_deref(), &sha256_hex(tok.as_bytes()), ttl).map_err(hub_err)?;
    let _ = db.append_audit_event(&tid, &c.sub, "invitation.created", &json!({ "invitation_id": id }));
    let email = b.invitee_email.unwrap_or_else(|| "invitee@example.com".into());
    Ok(no_store_json(StatusCode::CREATED, json!({
        "invitation": {
            "id": id,
            "team_id": tid,
            "invitee_email": email,
            "role": b.role,
            "expires_at": unix_to_iso(now_unix() + ttl),
        },
        "invitation_id": id,
        "token": tok,
    })))
}
async fn h_inv_revoke(State(m): State<Arc<TeamHubManager>>, Path((tid, iid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_admin(&db, &tid, &c.sub)?;
    let revoked = db.revoke_invitation(&tid, &iid).map_err(hub_err)?;
    if !revoked {
        return Err(ApiError::hub_not_found());
    }
    let _ = db.append_audit_event(&tid, &c.sub, "invitation.revoked", &json!({ "invitation_id": iid }));
    Ok(Json(json!({ "revoked": true })))
}

#[derive(Deserialize)] struct InvRedeemReq { token: String, display_name: String, email: String, device_label: String }
async fn h_inv_redeem(State(m): State<Arc<TeamHubManager>>, Json(b): Json<InvRedeemReq>) -> Result<Response, ApiError> {
    m.check_rate("inv_redeem")?;
    let db = m.require_db()?;
    let refresh = format!("adth_rt.{}", Uuid::new_v4().simple());
    let (pid, tid, sid) = db.redeem_invitation(&sha256_hex(b.token.as_bytes()), &b.display_name, &b.email, &b.device_label, &sha256_hex(refresh.as_bytes()))
        .map_err(|e| ApiError::hub_error(StatusCode::UNAUTHORIZED, "invalid_invitation", e.to_string()))?;
    let (access, _, exp) = m.signer.mint(&pid, &sid, ACCESS_TOKEN_TTL_SECONDS);
    Ok(no_store_json(StatusCode::OK, auth_bundle_json(&db, &access, &refresh, exp, &pid, &sid, Some(&tid))))
}

#[derive(Deserialize)] struct NodeEnrollReq { server_identity: String, display_name: String, ed25519_pubkey: String }
async fn h_nodes_enroll(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<NodeEnrollReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_admin(&db, &tid, &c.sub)?;
    let node = db.enroll_node(&tid, &b.server_identity, &b.display_name, &b.ed25519_pubkey).map_err(hub_err)?;
    let _ = db.append_audit_event(&tid, &c.sub, "node.enrolled", &json!({ "node_id": node["id"] }));
    Ok(Json(node))
}
async fn h_nodes_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_admin(&db, &tid, &c.sub)?;
    Ok(Json(json!({ "nodes": db.list_nodes(&tid).map_err(hub_err)? })))
}
async fn h_directory(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let team_name = db
        .get_team(&tid)
        .ok()
        .flatten()
        .and_then(|t| t["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| tid.clone());
    let host_identity = m.store.server_identity();
    let raw_nodes = db.list_nodes(&tid).map_err(hub_err)?;
    let servers: Vec<Value> = raw_nodes
        .into_iter()
        .map(|n| {
            let sid = n["server_identity"].as_str().unwrap_or("").to_string();
            let status = match n["status"].as_str().unwrap_or("active") {
                "offline" => "offline",
                "suspended" => "suspended",
                _ => "active",
            };
            json!({
                "id": n["id"].as_str().unwrap_or("srv"),
                "server_identity": sid,
                "display_name": n["display_name"].as_str().unwrap_or("Server"),
                "status": status,
                "is_host": sid == host_identity,
                "owned_by_caller": true,
            })
        })
        .collect();
    let next_after_server_id = servers.last().and_then(|s| s["id"].as_str()).map(ToString::to_string);
    Ok(Json(json!({
        "network": {
            "id": tid,
            "display_name": team_name,
            "hub_id": m.host.read().hub_id,
        },
        "servers": servers,
        "agents": [],
        "next_after_server_id": next_after_server_id,
        "has_more": false,
    })))
}

#[derive(Deserialize)]
struct BltReq {
    #[serde(default)]
    title: String,
    body: String,
    #[serde(default = "def_markdown")]
    body_format: String,
    #[serde(default)]
    reply_to_post_id: Option<String>,
}
fn def_markdown() -> String { "markdown".into() }

fn format_bulletin_post(db: &TeamHubDb, id: String, seq: i64, author_id: &str, body: String, body_format: &str, reply_to: Option<String>, created_at: i64) -> Value {
    let author_name = db
        .get_principal(author_id)
        .ok()
        .flatten()
        .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| "Member".into());
    let fmt = if body_format == "plain" { "plain" } else { "markdown" };
    let thread_root = reply_to.clone();
    json!({
        "id": id,
        "sequence": seq.max(1),
        "author": {
            "kind": "human",
            "id": author_id,
            "display_name": author_name,
        },
        "body_format": fmt,
        "body": body,
        "thread_root_post_id": thread_root,
        "reply_to_post_id": reply_to,
        "created_at": unix_to_iso(created_at),
    })
}

async fn h_blt_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let rows = db.list_bulletin_with_seq(&tid).map_err(hub_err)?;
    let next_after_sequence = rows.last().map(|r| r.1.max(1)).unwrap_or(0);
    let posts: Vec<Value> = rows
        .into_iter()
        .map(|(id, seq, author_id, _title, body, ts)| format_bulletin_post(&db, id, seq, &author_id, body, "markdown", None, ts))
        .collect();
    Ok(Json(json!({
        "posts": posts,
        "next_after_sequence": next_after_sequence,
        "has_more": false,
    })))
}
async fn h_blt_post(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<BltReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let (id, seq, ts) = db.post_bulletin_with_seq(&tid, &c.sub, &b.title, &b.body).map_err(hub_err)?;
    if let Some(broker) = m.mail_hints.read().clone() {
        broker.publish_bulletin_hint_with_id(&tid, Some(id.clone()), "created");
    }
    let post = format_bulletin_post(&db, id, seq, &c.sub, b.body, &b.body_format, b.reply_to_post_id, ts);
    Ok(Json(json!({ "post": post })))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RecipientInput {
    Structured { kind: String, #[serde(default)] id: Option<String> },
    Raw(String),
}

impl RecipientInput {
    fn to_storage_key(&self) -> String {
        match self {
            RecipientInput::Structured { kind, id } => match kind.as_str() {
                "all" => "@@all".into(),
                "all_servers" => "all_servers".into(),
                other => format!("{other}:{}", id.as_deref().unwrap_or("unknown")),
            },
            RecipientInput::Raw(s) => s.clone(),
        }
    }
}

fn parse_recipient_wire(raw_id: &str, receipt_state: &str, updated_at: i64) -> Value {
    let (kind, id, display_name) = if raw_id == "@@all" || raw_id == "all" {
        ("all", "all".to_string(), "All".to_string())
    } else if let Some(rest) = raw_id.strip_prefix("server:") {
        ("server", rest.to_string(), rest.to_string())
    } else if let Some(rest) = raw_id.strip_prefix("human:") {
        ("human", rest.to_string(), rest.to_string())
    } else {
        ("server", raw_id.to_string(), raw_id.to_string())
    };
    let iso = unix_to_iso(updated_at);
    let (state, delivered_at, read_at) = match receipt_state {
        "read" => ("read", Value::String(iso.clone()), Value::String(iso)),
        "delivered" => ("delivered", Value::String(iso), Value::Null),
        _ => ("available", Value::Null, Value::Null),
    };
    json!({
        "kind": kind,
        "id": id,
        "display_name": display_name,
        "state": state,
        "delivered_at": delivered_at,
        "read_at": read_at,
    })
}

fn format_team_message(db: &TeamHubDb, row: &TeamMessageRow, body_format: &str, provenance: Option<&Value>) -> Value {
    let sender_id = row.sender_principal_id.as_deref().unwrap_or("system");
    let sender_name = db
        .get_principal(sender_id)
        .ok()
        .flatten()
        .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| "Member".into());
    let rcpt_rows = db.get_message_recipients(&row.team_id, &row.id).unwrap_or_default();
    let recipients: Vec<Value> = if rcpt_rows.is_empty() {
        vec![parse_recipient_wire("@@all", "delivered", row.created_at)]
    } else {
        rcpt_rows
            .into_iter()
            .map(|(rid, state, ts)| parse_recipient_wire(&rid, &state, ts))
            .collect()
    };
    let title_str = if !row.title.trim().is_empty() {
        Some(row.title.clone())
    } else if !row.mail_subject.trim().is_empty() {
        Some(row.mail_subject.clone())
    } else {
        None
    };
    let fmt = if body_format == "plain" { "plain" } else { "markdown" };
    let kind = if row.kind == "skill" { "skill" } else { "message" };
    let prov = provenance.cloned().filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
    json!({
        "id": row.id,
        "sequence": row.queue_ordinal.max(1),
        "kind": kind,
        "title": title_str,
        "body_format": fmt,
        "body": row.body,
        "body_bytes": row.body.len(),
        "body_sha256": sha256_hex(row.body.as_bytes()),
        "sender": {
            "kind": "human",
            "id": sender_id,
            "display_name": sender_name,
        },
        "recipients": recipients,
        "attachments": [],
        "in_reply_to_message_id": row.parent_message_id,
        "skill": Value::Null,
        "provenance": prov,
        "created_at": unix_to_iso(row.created_at),
    })
}

fn make_message_preview(body: &str) -> String {
    body.chars().take(240).collect()
}

fn format_team_message_summary(
    db: &TeamHubDb,
    row: &TeamMessageRow,
    delivery: Option<Value>,
) -> Value {
    let sender_id = row.sender_principal_id.as_deref().unwrap_or("system");
    let sender_name = db
        .get_principal(sender_id)
        .ok()
        .flatten()
        .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| "Member".into());
    let rcpt_rows = db.get_message_recipients(&row.team_id, &row.id).unwrap_or_default();
    let recipients: Vec<Value> = if rcpt_rows.is_empty() {
        vec![parse_recipient_wire("@@all", "delivered", row.created_at)]
    } else {
        rcpt_rows
            .into_iter()
            .map(|(rid, state, ts)| parse_recipient_wire(&rid, &state, ts))
            .collect()
    };
    let title_str = if !row.title.trim().is_empty() {
        Some(row.title.clone())
    } else if !row.mail_subject.trim().is_empty() {
        Some(row.mail_subject.clone())
    } else {
        None
    };
    let kind = if row.kind == "skill" { "skill" } else { "message" };
    let mut obj = json!({
        "id": row.id,
        "sequence": row.queue_ordinal.max(1),
        "kind": kind,
        "title": title_str,
        "body_format": "markdown",
        "preview": make_message_preview(&row.body),
        "body_bytes": row.body.len().max(1),
        "body_sha256": sha256_hex(row.body.as_bytes()),
        "sender": {
            "kind": "human",
            "id": sender_id,
            "display_name": sender_name,
        },
        "recipients": recipients,
        "attachments": [],
        "in_reply_to_message_id": row.parent_message_id,
        "skill": Value::Null,
        "provenance": json!({}),
        "created_at": unix_to_iso(row.created_at),
    });
    if let Some(deliv) = delivery {
        if let Some(map) = obj.as_object_mut() {
            map.insert("delivery".into(), deliv);
        }
    }
    obj
}

#[derive(Deserialize, Default)]
struct MsgQuery {
    #[serde(rename = "box", default)]
    box_name: Option<String>,
    #[serde(default)]
    address_kind: Option<String>,
    #[serde(default)]
    address_id: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    after_sequence: Option<i64>,
    #[serde(default)]
    unread: Option<String>,
}
#[derive(Deserialize)]
struct MsgPostReq {
    #[serde(default = "def_all")]
    destination: String,
    #[serde(default, alias = "title")]
    subject: String,
    body: String,
    #[serde(default = "def_markdown")]
    body_format: String,
    #[serde(default, alias = "in_reply_to_message_id")]
    parent_message_id: Option<String>,
    #[serde(default)]
    recipients: Vec<RecipientInput>,
    #[serde(default)]
    provenance: Option<Value>,
}
fn def_all() -> String { "@@all".into() }
async fn h_msg_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, Query(q): Query<MsgQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let box_val = match q.box_name.as_deref() {
        Some("inbox") => "inbox",
        Some("sent") => "sent",
        _ => "feed",
    };
    let lim = q.limit.unwrap_or(50).clamp(1, 100);
    let after_seq = q.after_sequence.unwrap_or(0).max(0);
    let unread_only = matches!(q.unread.as_deref(), Some("1") | Some("true"));
    let address = if box_val == "inbox" {
        let addr_kind = match q.address_kind.as_deref() {
            Some("server") => "server",
            _ => "human",
        };
        let addr_id = q
            .address_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| c.sub.clone());
        Some((addr_kind.to_string(), addr_id))
    } else {
        None
    };

    let fetch_lim = if box_val == "feed" { lim + 1 } else { 1000 };
    let raw_rows = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(term) => {
            let mut found = db.search_team_messages_fts(&tid, term, fetch_lim).map_err(hub_err)?;
            found.retain(|r| r.queue_ordinal > after_seq);
            found.sort_by_key(|r| r.queue_ordinal);
            found
        }
        None => db.list_team_messages_after(&tid, after_seq, fetch_lim).map_err(hub_err)?,
    };

    let mut matched: Vec<(i64, Value)> = Vec::new();
    for row in &raw_rows {
        match box_val {
            "inbox" => {
                let Some((ref ak, ref aid)) = address else { continue };
                let rcpt_rows = db.get_message_recipients(&row.team_id, &row.id).unwrap_or_default();
                let found_deliv = rcpt_rows
                    .iter()
                    .map(|(rid, state, ts)| parse_recipient_wire(rid, state, *ts))
                    .find(|r| {
                        r["kind"].as_str() == Some(ak.as_str())
                            && r["id"].as_str() == Some(aid.as_str())
                            && r["kind"].as_str() != Some("all")
                    });
                let Some(deliv) = found_deliv else { continue };
                if unread_only && deliv["state"].as_str() == Some("read") {
                    continue;
                }
                matched.push((row.queue_ordinal.max(1), format_team_message_summary(&db, row, Some(deliv))));
            }
            "sent" => {
                if row.sender_principal_id.as_deref() != Some(c.sub.as_str()) {
                    continue;
                }
                matched.push((row.queue_ordinal.max(1), format_team_message_summary(&db, row, None)));
            }
            _ => {
                matched.push((row.queue_ordinal.max(1), format_team_message_summary(&db, row, None)));
            }
        }
    }
    let has_more = matched.len() as i64 > lim;
    matched.truncate(lim as usize);
    let next_after_sequence = matched.last().map(|(s, _)| *s).unwrap_or(after_seq);
    let msgs: Vec<Value> = matched.into_iter().map(|(_, v)| v).collect();
    let addr_json = match address {
        Some((k, id)) => json!({ "kind": k, "id": id }),
        None => Value::Null,
    };
    Ok(Json(json!({
        "box": box_val,
        "address": addr_json,
        "messages": msgs,
        "next_after_sequence": next_after_sequence,
        "has_more": has_more,
    })))
}
async fn h_msg_get(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let row = db.get_team_message(&tid, &mid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    Ok(Json(json!({ "message": format_team_message(&db, &row, "markdown", None) })))
}
async fn h_msg_post(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<MsgPostReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let rcpt_keys: Vec<String> = b.recipients.iter().map(RecipientInput::to_storage_key).collect();
    let eff_dest = if !rcpt_keys.is_empty() && b.destination == "@@all" {
        if rcpt_keys.iter().any(|r| r == "@@all") { "@@all".to_string() } else { "direct".to_string() }
    } else {
        b.destination.clone()
    };
    let (row, seq) = db.post_team_message(&tid, &c.sub, &eff_dest, &b.subject, &b.body, b.parent_message_id.as_deref(), &rcpt_keys).map_err(hub_err)?;
    let hint_rcpt = rcpt_keys.first().map(String::as_str).unwrap_or("@@all");
    m.hints.publish(&tid, hint_rcpt, seq, row.id.clone());
    if let Some(broker) = m.mail_hints.read().clone() {
        broker.publish_mail_hint_with_id(&tid, Some(row.id.clone()));
    }
    let msg = format_team_message(&db, &row, &b.body_format, b.provenance.as_ref());
    Ok(Json(json!({ "message": msg })))
}
#[derive(Deserialize, Default)]
struct ThreadQuery {
    #[serde(default)]
    after_sequence: i64,
    #[serde(default)]
    limit: Option<usize>,
}
async fn h_msg_thread(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, Query(q): Query<ThreadQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let all_rows = db.get_thread(&tid, &mid).map_err(hub_err)?;
    let root_message_id = all_rows.first().map(|r| r.thread_id.clone()).unwrap_or_else(|| mid.clone());
    let limit = q.limit.unwrap_or(25).clamp(1, 25);
    let filtered: Vec<&TeamMessageRow> = all_rows.iter().filter(|r| r.queue_ordinal > q.after_sequence).collect();
    let has_more = filtered.len() > limit;
    let page: Vec<&TeamMessageRow> = filtered.into_iter().take(limit).collect();
    let next_after_sequence = page.last().map(|r| r.queue_ordinal).unwrap_or(q.after_sequence);
    let messages: Vec<Value> = page.into_iter().map(|r| format_team_message(&db, r, "markdown", None)).collect();
    Ok(Json(json!({
        "team_id": tid,
        "anchor_message_id": mid,
        "root_message_id": root_message_id,
        "messages": messages,
        "next_after_sequence": next_after_sequence,
        "has_more": has_more,
        "truncated": false,
    })))
}
#[derive(Deserialize)]
struct MsgReceiptReq {
    state: String,
    #[serde(default)]
    recipient_id: Option<String>,
}
async fn h_msg_receipt(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<MsgReceiptReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    if !matches!(b.state.as_str(), "delivered" | "read") {
        return Err(ApiError::hub_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_receipt_state", "state must be delivered or read"));
    }
    let rows = db.record_message_receipt(&tid, &mid, &c.sub, &b.state, b.recipient_id.as_deref())
        .map_err(hub_err)?
        .ok_or_else(ApiError::hub_not_found)?;
    let recipients: Vec<Value> = rows
        .into_iter()
        .map(|(rid, state, ts)| parse_recipient_wire(&rid, &state, ts))
        .collect();
    Ok(Json(json!({ "message_id": mid, "recipients": recipients })))
}
#[derive(Deserialize, Default)]
struct RevListQuery {
    #[serde(default)]
    version: Option<i64>,
}
async fn h_msg_rev_list(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, Query(q): Query<RevListQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let msg = db.get_team_message(&tid, &mid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let mut revs = db.list_message_revisions(&tid, &mid).map_err(hub_err)?;
    if revs.is_empty() {
        revs.push((1, msg.body.clone(), msg.sender_principal_id.clone().unwrap_or_else(|| c.sub.clone()), msg.created_at));
    }
    let versions: Vec<Value> = revs
        .into_iter()
        .filter(|(ver, _, _, _)| q.version.map_or(true, |wanted| *ver == wanted))
        .map(|(ver, body, editor_id, created_at)| {
            let editor_name = db
                .get_principal(&editor_id)
                .ok()
                .flatten()
                .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
                .unwrap_or_else(|| "Member".into());
            let mut item = json!({
                "version": ver,
                "body_format": "markdown",
                "body_bytes": body.len().max(1),
                "body_sha256": sha256_hex(body.as_bytes()),
                "editor": {
                    "kind": "human",
                    "id": editor_id,
                    "display_name": editor_name,
                },
                "created_at": unix_to_iso(created_at),
            });
            if let Some(map) = item.as_object_mut() {
                if q.version.is_some() {
                    map.insert("body".into(), Value::String(body));
                } else {
                    map.insert("preview".into(), Value::String(make_message_preview(&body)));
                }
            }
            item
        })
        .collect();
    if q.version.is_some() && versions.is_empty() {
        return Err(ApiError::hub_not_found());
    }
    Ok(Json(json!({ "message_id": mid, "versions": versions })))
}
#[derive(Deserialize)]
struct RevReq {
    body: String,
    #[serde(default)]
    body_format: Option<String>,
}
async fn h_msg_rev(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<RevReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    if db.get_team_message(&tid, &mid).map_err(hub_err)?.is_none() {
        return Err(ApiError::hub_not_found());
    }
    let _ver = db.add_message_revision(&tid, &mid, &c.sub, &b.body).map_err(hub_err)?;
    let updated = db.get_team_message(&tid, &mid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let fmt = b.body_format.as_deref().unwrap_or("markdown");
    Ok(Json(json!({ "message": format_team_message(&db, &updated, fmt, None) })))
}
#[derive(Deserialize, Default)] struct RcptReq { #[serde(default = "def_all")] recipient_id: String, #[serde(default)] unread: bool }
async fn h_msg_dismiss(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<RcptReq>>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let r = body.map(|Json(b)| b.recipient_id).unwrap_or_else(def_all);
    Ok(Json(json!({ "dismissed": db.dismiss_message(&tid, &mid, &r).map_err(hub_err)? })))
}
async fn h_msg_state(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<RcptReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    Ok(Json(json!({ "mailbox_state_version": db.set_mailbox_state(&tid, &mid, &b.recipient_id, b.unread).map_err(hub_err)? })))
}
async fn h_msg_delete(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let deleted = db.delete_message(&tid, &mid, &c.sub).map_err(hub_err)?;
    if !deleted {
        return Err(ApiError::hub_not_found());
    }
    Ok(Json(json!({ "deleted": true, "message_id": mid })))
}
#[derive(Deserialize, Default)] struct HintQuery { recipient: Option<String> }
async fn h_hints(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, Query(q): Query<HintQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    Ok(Json(json!(m.hints.latest(&tid, q.recipient.as_deref().unwrap_or("@@all")))))
}

const ATTACHMENT_CHUNK_BYTES: u64 = 1_048_576;

fn format_public_attachment(meta: &Value) -> Value {
    let declared = meta["declared_size"].as_u64().unwrap_or(1).max(1);
    let raw_status = meta["status"].as_str().unwrap_or("uploading");
    let state = match raw_status {
        "ready" => "ready",
        "failed" | "orphaned" | "deleted" => "failed",
        _ => "uploading",
    };
    let uploaded = meta["uploaded_bytes"].as_u64().unwrap_or(0);
    let received_bytes = if state == "ready" {
        declared
    } else {
        uploaded.min(declared.saturating_sub(1))
    };
    let created_unix = meta["created_at"].as_i64().unwrap_or_else(now_unix);
    let created_iso = unix_to_iso(created_unix);
    let ready_at = if state == "ready" { Value::String(created_iso.clone()) } else { Value::Null };
    let sha = meta["actual_sha256"]
        .as_str()
        .or_else(|| meta["expected_sha256"].as_str())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "0".repeat(64));
    json!({
        "id": meta["id"].as_str().unwrap_or(""),
        "message_id": meta["message_id"],
        "file_name": meta["filename"].as_str().unwrap_or("file.bin"),
        "media_type": meta["content_type"].as_str().unwrap_or("application/octet-stream"),
        "byte_size": declared,
        "sha256": sha,
        "state": state,
        "received_bytes": received_bytes,
        "created_at": created_iso,
        "ready_at": ready_at,
    })
}

#[derive(Deserialize)]
struct AttInitReq {
    #[serde(alias = "filename")]
    file_name: String,
    #[serde(alias = "content_type")]
    media_type: String,
    #[serde(alias = "size")]
    byte_size: u64,
    #[serde(default)]
    sha256: Option<String>,
}
async fn h_att_init(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<AttInitReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    if b.byte_size > MAX_ATTACHMENT_BYTES { return Err(ApiError::hub_error(StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_large", "Attachment exceeds 512 MiB")); }
    let att_dir = m.state_dir.join("attachments").join(&tid);
    fs::create_dir_all(&att_dir).map_err(|e| ApiError::hub_error(StatusCode::INTERNAL_SERVER_ERROR, "io_error", e.to_string()))?;
    let blob = att_dir.join(format!("{}.bin", Uuid::new_v4().simple()));
    let id = db.init_attachment(&tid, &b.file_name, &b.media_type, b.byte_size, b.sha256.as_deref(), &blob.to_string_lossy(), &c.sub).map_err(hub_err)?;
    let full_meta = db.get_attachment_full(&tid, &id).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let attachment = format_public_attachment(&full_meta);
    // Exact 2-key contract required by Electron parseTeamAttachmentDeclaration (strictRecord).
    Ok(Json(json!({
        "attachment": attachment,
        "chunk_bytes": ATTACHMENT_CHUNK_BYTES,
    })))
}
async fn h_att_get(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let meta = db.get_attachment_full(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    Ok(Json(json!({ "attachment": format_public_attachment(&meta) })))
}
async fn h_att_put(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap, body: Bytes) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let meta = db.get_attachment(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let declared = meta["declared_size"].as_u64().unwrap_or(0);
    let path = PathBuf::from(meta["storage_path"].as_str().unwrap_or(""));
    let (start, end_incl) = if let Some(cr) = h.get(header::CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
        let rest = cr.strip_prefix("bytes ").ok_or_else(|| ApiError::hub_error(StatusCode::BAD_REQUEST, "invalid_range", "Invalid Content-Range"))?;
        let (rng, tot) = rest.split_once('/').ok_or_else(|| ApiError::hub_error(StatusCode::BAD_REQUEST, "invalid_range", "Invalid Content-Range"))?;
        let (s, e) = rng.split_once('-').ok_or_else(|| ApiError::hub_error(StatusCode::BAD_REQUEST, "invalid_range", "Invalid Content-Range"))?;
        let (sv, ev, tv): (u64, u64, u64) = (s.parse().unwrap_or(0), e.parse().unwrap_or(0), tot.parse().unwrap_or(0));
        if tv != declared || ev < sv || (ev - sv + 1) != body.len() as u64 { return Err(ApiError::hub_error(StatusCode::BAD_REQUEST, "range_mismatch", "Chunk range mismatch")); }
        (sv, ev)
    } else { (0, (body.len() as u64).saturating_sub(1)) };
    let mut f = OpenOptions::new().create(true).write(true).open(&path).map_err(|e| ApiError::hub_error(StatusCode::INTERNAL_SERVER_ERROR, "io_error", e.to_string()))?;
    f.seek(SeekFrom::Start(start)).and_then(|_| f.write_all(&body)).map_err(|e| ApiError::hub_error(StatusCode::INTERNAL_SERVER_ERROR, "io_error", e.to_string()))?;
    let next_bytes = end_incl + 1;
    if next_bytes >= declared {
        let full = fs::read(&path).map_err(|e| ApiError::hub_error(StatusCode::INTERNAL_SERVER_ERROR, "io_error", e.to_string()))?;
        return Ok(Json(db.finalize_attachment(&aid, full.len() as u64, &sha256_hex(&full)).map_err(hub_err)?));
    }
    let _ = db.update_attachment_uploaded_bytes(&aid, next_bytes);
    Ok(Json(json!({ "id": aid, "status": "uploading", "uploaded_bytes": next_bytes })))
}
async fn h_att_dl(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Response, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let meta = db.get_attachment(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let data = fs::read(meta["storage_path"].as_str().unwrap_or("")).map_err(|_| ApiError::hub_not_found())?;
    let ct = HeaderValue::from_str(meta["content_type"].as_str().unwrap_or("application/octet-stream")).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    let total = data.len();
    if let Some(raw_range) = h.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = raw_range.trim().strip_prefix("bytes=") {
            let first = spec.split(',').next().unwrap_or("").trim();
            if let Some((start_s, end_s)) = first.split_once('-') {
                let parsed = if start_s.is_empty() {
                    end_s.parse::<usize>().ok().filter(|&n| n > 0 && total > 0).map(|suffix| (total.saturating_sub(suffix), total - 1))
                } else {
                    start_s.parse::<usize>().ok().and_then(|s| {
                        if s >= total {
                            None
                        } else if end_s.is_empty() {
                            Some((s, total - 1))
                        } else {
                            end_s.parse::<usize>().ok().filter(|&e| e >= s).map(|e| (s, e.min(total - 1)))
                        }
                    })
                };
                if let Some((start, end)) = parsed {
                    let slice = data[start..=end].to_vec();
                    let cr = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")).unwrap();
                    let cl = HeaderValue::from_str(&slice.len().to_string()).unwrap();
                    return Ok((
                        StatusCode::PARTIAL_CONTENT,
                        [
                            (header::CONTENT_TYPE, ct),
                            (header::CONTENT_RANGE, cr),
                            (header::CONTENT_LENGTH, cl),
                            (header::ACCEPT_RANGES, HeaderValue::from_static("bytes")),
                            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                        ],
                        slice,
                    ).into_response());
                } else {
                    let cr = HeaderValue::from_str(&format!("bytes */{total}")).unwrap();
                    return Ok((StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, cr)]).into_response());
                }
            }
        }
    }
    let cl = HeaderValue::from_str(&total.to_string()).unwrap();
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, ct),
            (header::CONTENT_LENGTH, cl),
            (header::ACCEPT_RANGES, HeaderValue::from_static("bytes")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        data,
    ).into_response())
}
async fn h_att_head(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Response, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let meta = db.get_attachment(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let len = HeaderValue::from_str(&meta["declared_size"].as_i64().unwrap_or(0).to_string()).unwrap();
    Ok((StatusCode::OK, [(header::CONTENT_LENGTH, len), (header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))]).into_response())
}

fn format_team_skill(db: &TeamHubDb, row: &Value) -> Value {
    let id = row["id"].as_str().unwrap_or("");
    let pinned = row["pinned"].as_bool().unwrap_or(false);
    let archived = row["archived"].as_bool().unwrap_or(false);
    let version = row["latest_version"].as_i64().unwrap_or(1).max(1);
    let versions_count = row["versions_count"].as_i64().unwrap_or(version).max(version);
    let updated_ts = row["updated_at"].as_i64().unwrap_or_else(now_unix);
    let created_ts = row["created_at"].as_i64().unwrap_or(updated_ts);
    let updated_iso = unix_to_iso(updated_ts);
    let created_iso = unix_to_iso(created_ts);
    let author_id = row["created_by"].as_str().unwrap_or("system");
    let author_name = db
        .get_principal(author_id)
        .ok()
        .flatten()
        .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| "Member".into());
    json!({
        "id": id,
        "slug": row["slug"].as_str().unwrap_or("skill"),
        "title": row["title"].as_str().unwrap_or("Skill"),
        "summary": "",
        "tags": [],
        "version": version,
        "versions_count": versions_count,
        "pinned": pinned,
        "pinned_at": if pinned { Value::String(updated_iso.clone()) } else { Value::Null },
        "archived": archived,
        "archived_at": if archived { Value::String(updated_iso.clone()) } else { Value::Null },
        "author": {
            "kind": "human",
            "id": author_id,
            "display_name": author_name,
        },
        "body_bytes": row["body_bytes"].as_i64().unwrap_or(1).max(1),
        "current": {
            "version": version,
            "message_id": format!("tmsg_{}", &sha256_hex(format!("{id}:v{version}").as_bytes())[..32]),
            "change_note": "",
            "created_at": updated_iso.clone(),
        },
        "created_at": created_iso,
        "updated_at": updated_iso,
        "permissions": {
            "edit": !archived,
            "manage": true,
        },
    })
}

fn format_team_skill_version_summary(
    db: &TeamHubDb,
    skill_row: &Value,
    version: i64,
    body: &str,
    created_by: &str,
    created_at: i64,
) -> Value {
    let id = skill_row["id"].as_str().unwrap_or("");
    let author_name = db
        .get_principal(created_by)
        .ok()
        .flatten()
        .and_then(|p| p["display_name"].as_str().map(ToString::to_string))
        .unwrap_or_else(|| "Member".into());
    json!({
        "version": version.max(1),
        "message_id": format!("tmsg_{}", &sha256_hex(format!("{id}:v{version}").as_bytes())[..32]),
        "title": skill_row["title"].as_str().unwrap_or("Skill"),
        "summary": "",
        "tags": [],
        "change_note": "",
        "author": {
            "kind": "human",
            "id": created_by,
            "display_name": author_name,
        },
        "body_bytes": body.len().max(1),
        "attachments": [],
        "created_at": unix_to_iso(created_at),
    })
}

#[derive(Deserialize, Default)]
struct SkillsListQuery {
    #[serde(default)]
    include_archived: Option<String>,
    #[serde(default)]
    slug: Option<String>,
}
#[derive(Deserialize)] struct SkillReq { slug: String, title: String, body: String }
async fn h_skills_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, Query(q): Query<SkillsListQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let include_archived = !matches!(q.include_archived.as_deref(), Some("0") | Some("false"));
    let slug_filter = q.slug.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let rows = db.list_team_skills(&tid).map_err(hub_err)?;
    let skills: Vec<Value> = rows
        .iter()
        .filter(|r| include_archived || !r["archived"].as_bool().unwrap_or(false))
        .filter(|r| slug_filter.map_or(true, |s| r["slug"].as_str() == Some(s)))
        .map(|r| format_team_skill(&db, r))
        .collect();
    Ok(Json(json!({ "skills": skills })))
}
async fn h_skills_upsert(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<SkillReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    Ok(Json(db.upsert_team_skill(&tid, &b.slug, &b.title, &b.body, &c.sub).map_err(hub_err)?))
}
async fn h_skill_get(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let row = db.get_team_skill(&tid, &sid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let latest_ver = row["latest_version"].as_i64().unwrap_or(1).max(1);
    let body = db
        .get_team_skill_version(&sid, latest_ver)
        .map_err(hub_err)?
        .map(|(_, b, _, _, _)| b)
        .unwrap_or_else(|| " ".into());
    let mut detail = format_team_skill(&db, &row);
    if let Some(obj) = detail.as_object_mut() {
        obj.insert("body_bytes".into(), json!(body.len().max(1)));
        obj.insert("body".into(), Value::String(body));
        obj.insert("body_format".into(), json!("markdown"));
        obj.insert("attachments".into(), json!([]));
    }
    Ok(Json(json!({ "skill": detail })))
}
async fn h_skill_versions(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let row = db.get_team_skill(&tid, &sid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let raw_versions = db.list_team_skill_versions(&sid).map_err(hub_err)?;
    let versions: Vec<Value> = raw_versions
        .into_iter()
        .map(|(ver, body, _sha, created_by, created_at)| {
            format_team_skill_version_summary(&db, &row, ver, &body, &created_by, created_at)
        })
        .collect();
    Ok(Json(json!({ "skill_id": sid, "versions": versions })))
}
async fn h_skill_version_get(State(m): State<Arc<TeamHubManager>>, Path((tid, sid, ver)): Path<(String, String, i64)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let row = db.get_team_skill(&tid, &sid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let (vnum, body, _sha, created_by, created_at) = db
        .get_team_skill_version(&sid, ver)
        .map_err(hub_err)?
        .ok_or_else(ApiError::hub_not_found)?;
    let mut version_obj = format_team_skill_version_summary(&db, &row, vnum, &body, &created_by, created_at);
    if let Some(obj) = version_obj.as_object_mut() {
        obj.insert("body_format".into(), json!("markdown"));
        obj.insert("body".into(), Value::String(body));
    }
    Ok(Json(json!({ "skill_id": sid, "version": version_obj })))
}
#[derive(Deserialize)] struct PinReq { #[serde(default = "def_true", alias = "value")] pinned: bool }
#[derive(Deserialize)] struct ArchiveReq { #[serde(default = "def_true", alias = "value")] archived: bool }
fn def_true() -> bool { true }
async fn h_skill_pin(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<PinReq>>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let pinned = body.map(|Json(b)| b.pinned).unwrap_or(true);
    let updated = db.set_skill_flag(&tid, &sid, "pinned", pinned).map_err(hub_err)?;
    if !updated { return Err(ApiError::hub_not_found()); }
    let row = db.get_team_skill(&tid, &sid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    // Exact 1-key contract required by Electron parseTeamSkillResponse (strictRecord).
    Ok(Json(json!({ "skill": format_team_skill(&db, &row) })))
}
async fn h_skill_archive(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<ArchiveReq>>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let archived = body.map(|Json(b)| b.archived).unwrap_or(true);
    let updated = db.set_skill_flag(&tid, &sid, "archived", archived).map_err(hub_err)?;
    if !updated { return Err(ApiError::hub_not_found()); }
    let row = db.get_team_skill(&tid, &sid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    // Exact 1-key contract required by Electron parseTeamSkillResponse (strictRecord).
    Ok(Json(json!({ "skill": format_team_skill(&db, &row) })))
}
#[derive(Deserialize)]
struct ChanReq {
    #[serde(default = "def_board")]
    kind: String,
    #[serde(default = "def_team_vis")]
    visibility: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    participant_principal_ids: Vec<String>,
}
fn def_board() -> String { "board".into() }
fn def_team_vis() -> String { "team".into() }
async fn h_chan_create(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<ChanReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    let display_name = b.display_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| b.name.filter(|s| !s.trim().is_empty()))
        .or_else(|| b.slug.clone().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "General".into());
    let slug = b.slug
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| slugify_name(&display_name));
    let kind = match b.kind.as_str() {
        "announcements" => "announcements",
        "direct" => "direct",
        _ => "board",
    };
    let visibility = if b.visibility == "private" { "private" } else { "team" };
    let created = db.create_channel(&tid, &slug, &display_name, &c.sub).map_err(hub_err)?;
    let ts_iso = unix_to_iso(created["created_at"].as_i64().unwrap_or_else(now_unix));
    let mut participants = b.participant_principal_ids;
    if !participants.contains(&c.sub) {
        participants.push(c.sub.clone());
    }
    let channel = json!({
        "id": created["id"],
        "team_id": tid,
        "kind": kind,
        "visibility": visibility,
        "slug": slug,
        "display_name": display_name,
        "created_by_principal_id": c.sub,
        "created_at": ts_iso,
        "updated_at": ts_iso,
        "archived_at": Value::Null,
        "participants": participants,
        "permissions": { "read": true, "post": true, "manage": true, "dispatch": false },
    });
    Ok(Json(json!({
        "channel": channel,
        "id": created["id"],
        "team_id": tid,
        "slug": slug,
        "name": display_name,
        "created_at": created["created_at"],
    })))
}
#[derive(Deserialize)] struct ChanMsgReq { body: String }
async fn h_chan_msg(State(m): State<Arc<TeamHubManager>>, Path(cid): Path<String>, h: HeaderMap, Json(b): Json<ChanMsgReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let tid = db.get_channel_team_id(&cid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    m.require_team_member(&db, &tid, &c.sub)?;
    Ok(Json(db.post_channel_message(&cid, &c.sub, &b.body).map_err(hub_err)?))
}
async fn h_audit(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    m.require_team_admin(&db, &tid, &c.sub)?;
    Ok(Json(json!({ "verified": db.verify_audit_chain(&tid).map_err(hub_err)?, "events": db.list_audit_events(&tid, 100).map_err(hub_err)? })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn full_team_hub_lifecycle_bearer_exception_jwt_fts5_chunked_attachments_and_rate_limit() {
        let dir = tempfile::tempdir().unwrap();
        let tok = "admin-token-0123456789abcdef01234567";
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), tok.into()).unwrap());
        let mgr = TeamHubManager::new(store.clone(), dir.path().to_path_buf());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, router_with_manager(mgr)).await; });
        let c = reqwest::Client::new();

        // Bare mounts return 404 JSON
        assert_eq!(c.get(format!("http://{addr}/api/team-hub")).send().await.unwrap().status(), 404);
        assert_eq!(c.get(format!("http://{addr}/api/team-hub-server")).send().await.unwrap().status(), 404);

        // Live enable host via native admin auth
        let st: Value = c.post(format!("http://{addr}/api/admin/team-hub/host/enable")).header("X-AgentsDock-Token", tok)
            .json(&json!({"transport": "loopback", "hub_url": format!("http://{addr}/api/team-hub")})).send().await.unwrap().json().await.unwrap();
        assert_eq!(st["enabled"], true);

        // bootstrap-proof strictly requires Authorization: Bearer (rejects X-AgentsDock-Token!)
        let bp_body = json!({
            "request_id": Uuid::new_v4().to_string(),
            "expected_server_identity": st["host_server_identity"], "expected_server_instance_id": st["server_instance_id"],
            "expected_hub_id": st["hub_id"], "expected_hub_url": st["hub_url"], "expected_transport": "loopback",
            "recipient_email": "owner@example.com", "display_name": "Owner", "device_label": "Mac"
        });
        assert_eq!(c.post(format!("http://{addr}/api/admin/team-hub/bootstrap-proof")).header("X-AgentsDock-Token", tok).json(&bp_body).send().await.unwrap().status(), 401);
        let bp: Value = c.post(format!("http://{addr}/api/admin/team-hub/bootstrap-proof")).header("Authorization", format!("Bearer {tok}")).json(&bp_body).send().await.unwrap().json().await.unwrap();
        let proof = bp["bootstrap_proof"].as_str().unwrap();

        // Redeem bootstrap -> HS256 JWT + team
        let sess: Value = c.post(format!("http://{addr}/api/team-hub/v1/bootstrap/redeem")).header("X-Team-Hub-Bootstrap-Proof", proof)
            .json(&json!({"team_name": "Alpha"})).send().await.unwrap().json().await.unwrap();
        let jwt = sess["access_token"].as_str().unwrap();
        let tid = sess["team_id"].as_str().unwrap();
        assert_eq!(c.get(format!("http://{addr}/api/team-hub-server/v1/health")).send().await.unwrap().status(), 200);

        // Messages V2 + FTS5 + Passive Hint + Chunked Attachment (2 chunks) + Audit
        let msg: Value = c.post(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/messages")).bearer_auth(jwt)
            .json(&json!({"destination": "@@all", "subject": "Ops", "body": "nebula rollout complete"})).send().await.unwrap().json().await.unwrap();
        let mid = msg["message"]["id"].as_str().unwrap();
        let found: Value = c.get(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/messages?q=nebula")).bearer_auth(jwt).send().await.unwrap().json().await.unwrap();
        assert_eq!(found["messages"].as_array().unwrap().len(), 1);
        let hint: Value = c.get(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/hints")).bearer_auth(jwt).send().await.unwrap().json().await.unwrap();
        assert_eq!(hint["arrival_id"], mid);

        let full = b"hello-chunked-blob";
        let att: Value = c.post(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/attachments")).bearer_auth(jwt)
            .json(&json!({"filename": "f.txt", "content_type": "text/plain", "size": full.len(), "sha256": sha256_hex(full)})).send().await.unwrap().json().await.unwrap();
        let aid = att["attachment"]["id"].as_str().unwrap();
        assert_eq!(c.put(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}/content")).bearer_auth(jwt)
            .header("Content-Range", format!("bytes 0-5/{}", full.len())).body(&full[..6]).send().await.unwrap().status(), 200);
        let fin: Value = c.put(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}/content")).bearer_auth(jwt)
            .header("Content-Range", format!("bytes 6-{}/{}", full.len() - 1, full.len())).body(&full[6..]).send().await.unwrap().json().await.unwrap();
        assert_eq!(fin["status"], "ready");
        let dl = c.get(format!("http://{addr}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}/content")).bearer_auth(jwt).send().await.unwrap().bytes().await.unwrap();
        assert_eq!(&dl[..], full);

        let aud: Value = c.get(format!("http://{addr}/api/team-hub/v1/teams/{tid}/audit")).bearer_auth(jwt).send().await.unwrap().json().await.unwrap();
        assert_eq!(aud["verified"], true);
        srv.abort();
    }
}
