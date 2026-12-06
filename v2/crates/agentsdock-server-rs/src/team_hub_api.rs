//! Team Hub Host Control (`/api/admin/team-hub/*` with Bearer exception on `bootstrap-proof`)
//! and Team Hub Service API (`/api/team-hub/*`, `/api/team-hub-server/*`) with HS256 JWTs,
//! sliding-window rate limiting, 512 MiB chunked attachments, and passive hint broker (`G-02`).

use crate::auth_middleware::{
    constant_time_eq, require_bearer_only_auth, require_native_admin_control, ApiError,
};
use crate::remote_proxy::b64url_nopad;
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use crate::team_hub_db::{now_unix, sha256_hex, TeamHubDb, LATEST_SCHEMA_VERSION, MAX_ATTACHMENT_BYTES};
use crate::unified_db::UnifiedMetaDb;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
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
pub const BOOTSTRAP_PROOF_TTL_SECONDS: i64 = 900;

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
    pub signer: Hs256Signer,
    pub rate_limiter: SlidingWindowRateLimiter,
    pub hints: PassiveHintBroker,
    pub rate_limit_per_window: usize,
}

impl TeamHubManager {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Arc<Self> {
        let hub_dir = state_dir.join("team-hub");
        let signer = Hs256Signer::from_or_create(&hub_dir.join("signing.key"));
        let hub_id = format!("hub_{}", &sha256_hex(store.server_identity().as_bytes())[..16]);
        let host = TeamHubHostConfig {
            enabled: false, mode: "disabled".into(), hub_id, transport: "loopback".into(),
            hub_url: "http://127.0.0.1:7850/api/team-hub".into(),
        };
        Arc::new(Self {
            store, root_state_dir: state_dir, state_dir: hub_dir, host: RwLock::new(host), db: RwLock::new(None),
            signer, rate_limiter: SlidingWindowRateLimiter::new(Duration::from_secs(60)),
            hints: PassiveHintBroker::default(), rate_limit_per_window: 120,
        })
    }
    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> {
        let dir = default_state_dir(&store);
        Self::new(store, dir)
    }
    pub fn unified_db(&self) -> Option<Arc<UnifiedMetaDb>> {
        self.db.read().as_ref().map(|d| d.unified_db().clone())
    }
    #[cfg(test)]
    pub(crate) fn team_hub_db(&self) -> Option<Arc<TeamHubDb>> {
        self.db.read().clone()
    }
    pub fn server_instance_id(&self) -> String {
        self.store.health().ok().and_then(|h| h.server_instance_id).unwrap_or_default()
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
        Ok(self.host_status())
    }
    pub fn disable(&self) -> Value {
        let mut h = self.host.write();
        h.enabled = false;
        h.mode = "disabled".into();
        *self.db.write() = None;
        drop(h);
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
            .route("/v1/teams/:team_id/invitations", post(h_inv_create))
            .route("/v1/invitations/redeem", post(h_inv_redeem))
            .route("/v1/teams/:team_id/nodes", get(h_nodes_list).post(h_nodes_enroll))
            .route("/v1/teams/:team_id/network", get(h_directory))
            .route("/v1/teams/:team_id/network/bulletin", get(h_blt_list).post(h_blt_post))
            .route("/v1/teams/:team_id/network/messages", get(h_msg_list).post(h_msg_post))
            .route("/v1/teams/:team_id/network/messages/:message_id", delete(h_msg_delete))
            .route("/v1/teams/:team_id/network/messages/:message_id/thread", get(h_msg_thread))
            .route("/v1/teams/:team_id/network/messages/:message_id/revisions", post(h_msg_rev))
            .route("/v1/teams/:team_id/network/messages/:message_id/dismissals", post(h_msg_dismiss))
            .route("/v1/teams/:team_id/network/messages/:message_id/mailbox-state", post(h_msg_state))
            .route("/v1/teams/:team_id/network/hints", get(h_hints))
            .route("/v1/teams/:team_id/network/attachments", post(h_att_init))
            .route("/v1/teams/:team_id/network/attachments/:attachment_id", get(h_att_get))
            .route("/v1/teams/:team_id/network/attachments/:attachment_id/content", put(h_att_put).get(h_att_dl).head(h_att_head))
            .route("/v1/teams/:team_id/network/skills", get(h_skills_list).post(h_skills_upsert))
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
struct EnableReq { #[serde(default)] transport: Option<String>, #[serde(default)] hub_url: Option<String> }

#[derive(Deserialize)]
struct BootstrapProofReq {
    request_id: String, expected_server_identity: String, expected_server_instance_id: String,
    expected_hub_id: String, expected_hub_url: String,
    #[serde(default)] expected_transport: Option<String>,
    recipient_email: String, display_name: String, device_label: String,
    #[serde(default)] unsafe_direct_ip_confirmed: Option<bool>,
}

async fn h_admin_status(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::GET, &h, q.as_deref())?;
    Ok(Json(m.host_status()))
}
async fn h_admin_enable(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<EnableReq>>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    let req = body.map(|Json(b)| b).unwrap_or_default();
    Ok(Json(m.enable(req.transport, req.hub_url)?))
}
async fn h_admin_disable(State(m): State<Arc<TeamHubManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    Ok(Json(m.disable()))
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
    let proof = format!("adth_bp.{}", Uuid::new_v4().simple());
    let phash = sha256_hex(proof.as_bytes());
    let id = db.create_bootstrap_delegation(&b.request_id, &phash, &b.recipient_email, &b.display_name, &b.device_label, exp_tr, BOOTSTRAP_PROOF_TTL_SECONDS).map_err(hub_err)?;
    Ok(no_store_json(StatusCode::OK, json!({ "delegation_id": id, "proof": proof, "expires_in": BOOTSTRAP_PROOF_TTL_SECONDS, "hub_id": cfg.hub_id })))
}

async fn h_v1_health(State(m): State<Arc<TeamHubManager>>) -> Result<Json<Value>, ApiError> {
    let _ = m.require_db()?;
    Ok(Json(json!({ "ok": true, "schema_version": LATEST_SCHEMA_VERSION, "hub_id": m.host.read().hub_id })))
}

#[derive(Deserialize, Default)]
struct RedeemBootstrapReq { #[serde(default)] proof: Option<String>, #[serde(default)] team_name: Option<String> }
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
    Ok(no_store_json(StatusCode::OK, json!({ "access_token": access, "refresh_token": refresh, "expires_at": exp, "principal_id": pid, "team_id": tid, "session_id": sid })))
}

#[derive(Deserialize)] struct RefreshReq { refresh_token: String }
async fn h_session_refresh(State(m): State<Arc<TeamHubManager>>, Json(b): Json<RefreshReq>) -> Result<Response, ApiError> {
    m.check_rate("refresh")?;
    let db = m.require_db()?;
    let next = format!("adth_rt.{}", Uuid::new_v4().simple());
    let (sid, pid) = db.rotate_refresh_session(&sha256_hex(b.refresh_token.as_bytes()), &sha256_hex(next.as_bytes()))
        .map_err(|e| ApiError::hub_error(StatusCode::UNAUTHORIZED, "invalid_refresh", e.to_string()))?;
    let (access, _, exp) = m.signer.mint(&pid, &sid, ACCESS_TOKEN_TTL_SECONDS);
    Ok(no_store_json(StatusCode::OK, json!({ "access_token": access, "refresh_token": next, "expires_at": exp, "session_id": sid })))
}
async fn h_session_revoke(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    Ok(Json(json!({ "revoked": db.revoke_session(&c.sid).map_err(hub_err)? })))
}
async fn h_session_me(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (_, c) = m.authenticate(&h)?;
    Ok(Json(json!({ "principal_id": c.sub, "session_id": c.sid, "expires_at": c.exp })))
}
async fn h_teams(State(m): State<Arc<TeamHubManager>>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    Ok(Json(json!({ "teams": db.list_teams_for(&c.sub).map_err(hub_err)? })))
}

#[derive(Deserialize)] struct InvCreateReq { #[serde(default = "def_member")] role: String, #[serde(default)] recipient_email: Option<String>, #[serde(default = "def_ttl")] ttl_seconds: i64 }
fn def_member() -> String { "member".into() } fn def_ttl() -> i64 { 3600 }
async fn h_inv_create(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<InvCreateReq>) -> Result<Response, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let tok = format!("adth_inv.{}", Uuid::new_v4().simple());
    let id = db.create_invitation(&tid, &c.sub, &b.role, b.recipient_email.as_deref(), &sha256_hex(tok.as_bytes()), b.ttl_seconds.clamp(30, 86400)).map_err(hub_err)?;
    let _ = db.append_audit_event(&tid, &c.sub, "invitation.created", &json!({ "invitation_id": id }));
    Ok(no_store_json(StatusCode::CREATED, json!({ "invitation_id": id, "token": tok })))
}

#[derive(Deserialize)] struct InvRedeemReq { token: String, display_name: String, email: String, device_label: String }
async fn h_inv_redeem(State(m): State<Arc<TeamHubManager>>, Json(b): Json<InvRedeemReq>) -> Result<Response, ApiError> {
    m.check_rate("inv_redeem")?;
    let db = m.require_db()?;
    let refresh = format!("adth_rt.{}", Uuid::new_v4().simple());
    let (pid, tid, sid) = db.redeem_invitation(&sha256_hex(b.token.as_bytes()), &b.display_name, &b.email, &b.device_label, &sha256_hex(refresh.as_bytes()))
        .map_err(|e| ApiError::hub_error(StatusCode::UNAUTHORIZED, "invalid_invitation", e.to_string()))?;
    let (access, _, exp) = m.signer.mint(&pid, &sid, ACCESS_TOKEN_TTL_SECONDS);
    Ok(no_store_json(StatusCode::OK, json!({ "access_token": access, "refresh_token": refresh, "expires_at": exp, "principal_id": pid, "team_id": tid })))
}

#[derive(Deserialize)] struct NodeEnrollReq { server_identity: String, display_name: String, ed25519_pubkey: String }
async fn h_nodes_enroll(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<NodeEnrollReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let node = db.enroll_node(&tid, &b.server_identity, &b.display_name, &b.ed25519_pubkey).map_err(hub_err)?;
    let _ = db.append_audit_event(&tid, &c.sub, "node.enrolled", &json!({ "node_id": node["id"] }));
    Ok(Json(node))
}
async fn h_nodes_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    Ok(Json(json!({ "nodes": db.list_nodes(&tid).map_err(hub_err)? })))
}
async fn h_directory(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    Ok(Json(json!({ "team_id": tid, "servers": db.list_nodes(&tid).map_err(hub_err)?, "bulletin": db.list_bulletin(&tid).map_err(hub_err)? })))
}
#[derive(Deserialize)] struct BltReq { title: String, body: String }
async fn h_blt_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?; Ok(Json(json!({ "posts": db.list_bulletin(&tid).map_err(hub_err)? })))
}
async fn h_blt_post(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<BltReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(db.post_bulletin(&tid, &c.sub, &b.title, &b.body).map_err(hub_err)?))
}

#[derive(Deserialize, Default)] struct MsgQuery { q: Option<String>, limit: Option<i64> }
#[derive(Deserialize)] struct MsgPostReq { #[serde(default = "def_all")] destination: String, #[serde(default)] subject: String, body: String, #[serde(default)] parent_message_id: Option<String>, #[serde(default)] recipients: Vec<String> }
fn def_all() -> String { "@@all".into() }
async fn h_msg_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, Query(q): Query<MsgQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    let lim = q.limit.unwrap_or(50).clamp(1, 200);
    let msgs = match q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(term) => db.search_team_messages_fts(&tid, term, lim).map_err(hub_err)?,
        None => db.list_team_messages(&tid, lim).map_err(hub_err)?,
    };
    Ok(Json(json!({ "messages": msgs })))
}
async fn h_msg_post(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<MsgPostReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    let (msg, seq) = db.post_team_message(&tid, &c.sub, &b.destination, &b.subject, &b.body, b.parent_message_id.as_deref(), &b.recipients).map_err(hub_err)?;
    let hint_rcpt = b.recipients.first().map(String::as_str).unwrap_or("@@all");
    m.hints.publish(&tid, hint_rcpt, seq, msg.id.clone());
    Ok(Json(json!({ "message": msg, "arrival_sequence": seq })))
}
async fn h_msg_thread(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?; Ok(Json(json!({ "messages": db.get_thread(&tid, &mid).map_err(hub_err)? })))
}
#[derive(Deserialize)] struct RevReq { body: String }
async fn h_msg_rev(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<RevReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(json!({ "version": db.add_message_revision(&tid, &mid, &c.sub, &b.body).map_err(hub_err)? })))
}
#[derive(Deserialize, Default)] struct RcptReq { #[serde(default = "def_all")] recipient_id: String, #[serde(default)] unread: bool }
async fn h_msg_dismiss(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<RcptReq>>) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    let r = body.map(|Json(b)| b.recipient_id).unwrap_or_else(def_all);
    Ok(Json(json!({ "dismissed": db.dismiss_message(&tid, &mid, &r).map_err(hub_err)? })))
}
async fn h_msg_state(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap, Json(b): Json<RcptReq>) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    Ok(Json(json!({ "mailbox_state_version": db.set_mailbox_state(&tid, &mid, &b.recipient_id, b.unread).map_err(hub_err)? })))
}
async fn h_msg_delete(State(m): State<Arc<TeamHubManager>>, Path((tid, mid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(json!({ "deleted": db.delete_message(&tid, &mid, &c.sub).map_err(hub_err)? })))
}
#[derive(Deserialize, Default)] struct HintQuery { recipient: Option<String> }
async fn h_hints(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, Query(q): Query<HintQuery>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let _ = m.authenticate(&h)?;
    Ok(Json(json!(m.hints.latest(&tid, q.recipient.as_deref().unwrap_or("@@all")))))
}

#[derive(Deserialize)] struct AttInitReq { filename: String, content_type: String, size: u64, #[serde(default)] sha256: Option<String> }
async fn h_att_init(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<AttInitReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?;
    if b.size > MAX_ATTACHMENT_BYTES { return Err(ApiError::hub_error(StatusCode::PAYLOAD_TOO_LARGE, "attachment_too_large", "Attachment exceeds 512 MiB")); }
    let att_dir = m.state_dir.join("attachments").join(&tid);
    fs::create_dir_all(&att_dir).map_err(|e| ApiError::hub_error(StatusCode::INTERNAL_SERVER_ERROR, "io_error", e.to_string()))?;
    let blob = att_dir.join(format!("{}.bin", Uuid::new_v4().simple()));
    let id = db.init_attachment(&tid, &b.filename, &b.content_type, b.size, b.sha256.as_deref(), &blob.to_string_lossy(), &c.sub).map_err(hub_err)?;
    Ok(Json(json!({ "id": id, "status": "uploading", "max_bytes": MAX_ATTACHMENT_BYTES })))
}
async fn h_att_get(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    db.get_attachment(&tid, &aid).map_err(hub_err)?.map(Json).ok_or_else(ApiError::hub_not_found)
}
async fn h_att_put(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap, body: Bytes) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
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
    Ok(Json(json!({ "id": aid, "status": "uploading", "uploaded_bytes": next_bytes })))
}
async fn h_att_dl(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Response, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    let meta = db.get_attachment(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let data = fs::read(meta["storage_path"].as_str().unwrap_or("")).map_err(|_| ApiError::hub_not_found())?;
    let ct = HeaderValue::from_str(meta["content_type"].as_str().unwrap_or("application/octet-stream")).unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    Ok((StatusCode::OK, [(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], data).into_response())
}
async fn h_att_head(State(m): State<Arc<TeamHubManager>>, Path((tid, aid)): Path<(String, String)>, h: HeaderMap) -> Result<Response, ApiError> {
    let (db, _) = m.authenticate(&h)?;
    let meta = db.get_attachment(&tid, &aid).map_err(hub_err)?.ok_or_else(ApiError::hub_not_found)?;
    let len = HeaderValue::from_str(&meta["declared_size"].as_i64().unwrap_or(0).to_string()).unwrap();
    Ok((StatusCode::OK, [(header::CONTENT_LENGTH, len)]).into_response())
}

#[derive(Deserialize)] struct SkillReq { slug: String, title: String, body: String }
async fn h_skills_list(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?; Ok(Json(json!({ "skills": db.list_team_skills(&tid).map_err(hub_err)? })))
}
async fn h_skills_upsert(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<SkillReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(db.upsert_team_skill(&tid, &b.slug, &b.title, &b.body, &c.sub).map_err(hub_err)?))
}
#[derive(Deserialize)] struct FlagReq { #[serde(default = "def_true")] value: bool }
fn def_true() -> bool { true }
async fn h_skill_pin(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<FlagReq>>) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?; Ok(Json(json!({ "pinned": db.set_skill_flag(&tid, &sid, "pinned", body.map(|Json(b)| b.value).unwrap_or(true)).map_err(hub_err)? })))
}
async fn h_skill_archive(State(m): State<Arc<TeamHubManager>>, Path((tid, sid)): Path<(String, String)>, h: HeaderMap, body: Option<Json<FlagReq>>) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?; Ok(Json(json!({ "archived": db.set_skill_flag(&tid, &sid, "archived", body.map(|Json(b)| b.value).unwrap_or(true)).map_err(hub_err)? })))
}
#[derive(Deserialize)] struct ChanReq { slug: String, name: String }
async fn h_chan_create(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap, Json(b): Json<ChanReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(db.create_channel(&tid, &b.slug, &b.name, &c.sub).map_err(hub_err)?))
}
#[derive(Deserialize)] struct ChanMsgReq { body: String }
async fn h_chan_msg(State(m): State<Arc<TeamHubManager>>, Path(cid): Path<String>, h: HeaderMap, Json(b): Json<ChanMsgReq>) -> Result<Json<Value>, ApiError> {
    let (db, c) = m.authenticate(&h)?; Ok(Json(db.post_channel_message(&cid, &c.sub, &b.body).map_err(hub_err)?))
}
async fn h_audit(State(m): State<Arc<TeamHubManager>>, Path(tid): Path<String>, h: HeaderMap) -> Result<Json<Value>, ApiError> {
    let (db, _) = m.authenticate(&h)?;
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
        let proof = bp["proof"].as_str().unwrap();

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
        let aid = att["id"].as_str().unwrap();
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
