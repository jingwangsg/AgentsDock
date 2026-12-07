//! Server Lifecycle Control Plane: `/api/admin/restart`, 5 `/api/admin/update*` Routes with
//! Ed25519 Signed Release Verification, `/api/admin/execution/{status,maintenance}`, and the
//! 19-Phase Activation Transaction Journal & Recovery State Machine (`G-04`).

use crate::auth_middleware::{
    constant_time_eq_str, require_native_admin_control, require_restart_header_auth, ApiError,
    MaintenanceState, UnsafeMutationGate,
};
use crate::config::{is_valid_release_version, RELEASE_VERSION};
use crate::remote_servers_api::write_private_json;
use crate::secure_peer_api::{ed25519_verify, parse_ed25519_spki_pem};
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use crate::team_hub_db::{decode_std_base64, now_unix, sha256_hex};
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path as StdPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use uuid::Uuid;

pub const DEFAULT_RELEASE_PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAdQ/g4Ta92ClC4Qx2L0Z339ylFhOyE2M6GK5nfXdPk8Y=\n-----END PUBLIC KEY-----";
pub const MAX_NPM_MANIFEST_BYTES: usize = 8192;

// ============================================================================
// 19-Phase Activation Transaction Journal & Recovery (`activation_transaction.py`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivationPhase {
    Prepared, Guarded, Quiescing, Quiesced, Linking, Linked, Stopping, Stopped,
    Fencing, Fenced, Authorizing, Authority, CandidateStarting, CandidateHealthy,
    Committing, Committed, RollingBack, RolledBack, RollbackHealthy,
}

impl ActivationPhase {
    pub fn can_transition(self, next: Self) -> bool {
        use ActivationPhase::*;
        match self {
            Prepared => matches!(next, Guarded | Quiescing | Linking | RollingBack),
            Guarded => matches!(next, Quiescing | Linking | RollingBack),
            Quiescing => matches!(next, Quiesced | RollingBack),
            Quiesced => matches!(next, Linking | RollingBack),
            Linking => matches!(next, Linked | RollingBack),
            Linked => matches!(next, Stopping | CandidateStarting | RollingBack),
            Stopping => matches!(next, Stopped | RollingBack),
            Stopped => matches!(next, Fencing | Fenced | Authorizing | RollingBack),
            Fencing => matches!(next, Fenced | RollingBack),
            Fenced => matches!(next, Authorizing | RollingBack),
            Authorizing => matches!(next, Authority | RollingBack),
            Authority => matches!(next, CandidateStarting | RollingBack),
            CandidateStarting => matches!(next, CandidateHealthy | RollingBack),
            CandidateHealthy => matches!(next, Committing | RollingBack),
            Committing => matches!(next, Committed),
            Committed | RollbackHealthy => false,
            RollingBack => matches!(next, RolledBack),
            RolledBack => matches!(next, RollbackHealthy),
        }
    }
    pub fn is_terminal(self) -> bool { matches!(self, Self::Committed | Self::RollbackHealthy) }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivationTransaction {
    pub format: u8,
    pub transaction_id: String,
    pub old_release: String,
    pub candidate_release: String,
    pub phase: ActivationPhase,
    pub rollback_from: Option<ActivationPhase>,
    pub updated_at: String,
}

impl ActivationTransaction {
    pub fn begin(path: &StdPath, old_release: &str, candidate_release: &str) -> Result<Self, ApiError> {
        let tx = Self {
            format: 3, transaction_id: Uuid::new_v4().to_string(),
            old_release: old_release.into(), candidate_release: candidate_release.into(),
            phase: ActivationPhase::Prepared, rollback_from: None, updated_at: Utc::now().to_rfc3339(),
        };
        tx.persist(path)?;
        Ok(tx)
    }
    pub fn load(path: &StdPath) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    }
    pub fn persist(&self, path: &StdPath) -> Result<(), ApiError> {
        write_private_json(path, &serde_json::to_value(self).unwrap())
    }
    pub fn advance(&mut self, path: &StdPath, next: ActivationPhase) -> Result<(), ApiError> {
        if !self.phase.can_transition(next) {
            return Err(ApiError::detail(StatusCode::CONFLICT, format!("Illegal activation transition {:?} -> {:?}", self.phase, next)));
        }
        if next == ActivationPhase::RollingBack { self.rollback_from = Some(self.phase); }
        self.phase = next;
        self.updated_at = Utc::now().to_rfc3339();
        self.persist(path)
    }
    /// Crash recovery: finishes `committing` or rolls back any unfinished non-terminal phase.
    pub fn recover(&mut self, path: &StdPath) -> Result<ActivationPhase, ApiError> {
        if self.phase.is_terminal() { return Ok(self.phase); }
        if self.phase == ActivationPhase::Committing {
            self.advance(path, ActivationPhase::Committed)?;
            return Ok(self.phase);
        }
        if !matches!(self.phase, ActivationPhase::RollingBack | ActivationPhase::RolledBack) {
            self.advance(path, ActivationPhase::RollingBack)?;
        }
        if self.phase == ActivationPhase::RollingBack { self.advance(path, ActivationPhase::RolledBack)?; }
        if self.phase == ActivationPhase::RolledBack { self.advance(path, ActivationPhase::RollbackHealthy)?; }
        Ok(self.phase)
    }
}

// ============================================================================
// Execution Maintenance Lease (`execution_maintenance.py` + `execution_control.py`)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionMaintenanceLease {
    pub lease_id: String,
    pub operation_id: String,
    pub sealed: bool,
    pub expires_at: Option<i64>,
}

pub struct ExecutionMaintenanceState {
    path: PathBuf,
    worker_instance_id: String,
    lease: Mutex<Option<ExecutionMaintenanceLease>>,
}

impl ExecutionMaintenanceState {
    pub fn new(path: PathBuf, worker_instance_id: String) -> Self {
        let loaded = fs::read_to_string(&path).ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v["schema"] == 1 && v["worker_instance_id"] == worker_instance_id)
            .and_then(|v| serde_json::from_value::<Option<ExecutionMaintenanceLease>>(v["lease"].clone()).ok())
            .flatten();
        Self { path, worker_instance_id, lease: Mutex::new(loaded) }
    }
    fn is_held_inner(lease: &Option<ExecutionMaintenanceLease>) -> bool {
        lease.as_ref().is_some_and(|l| l.sealed || l.expires_at.is_some_and(|e| e > now_unix()))
    }
    pub fn status(&self, blockers: &Value) -> Value {
        let g = self.lease.lock();
        let idle = blockers.as_object().is_none_or(|m| m.values().all(|v| v.as_u64().unwrap_or(0) == 0));
        json!({ "worker_instance_id": self.worker_instance_id, "idle": idle, "blockers": blockers, "lease": if Self::is_held_inner(&g) { serde_json::to_value(&*g).unwrap() } else { Value::Null } })
    }
    pub fn apply(&self, action: &str, op_id: &str, lease_id: Option<&str>, lifetime: i64, blockers: &Value) -> Result<Value, ApiError> {
        if Uuid::parse_str(op_id).map(|u| u.to_string()).as_deref() != Ok(op_id) || !(30..=300).contains(&lifetime) {
            return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid maintenance operation"));
        }
        let busy = blockers.as_object().is_some_and(|m| m.values().any(|v| v.as_u64().unwrap_or(0) > 0));
        let mut g = self.lease.lock();
        match action {
            "acquire" => {
                if lease_id.is_some() { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Acquire must not supply a lease ID")); }
                if Self::is_held_inner(&g) {
                    if g.as_ref().unwrap().operation_id != op_id { return Err(ApiError::detail(StatusCode::CONFLICT, "Another execution operation owns admission")); }
                } else {
                    if busy { return Err(ApiError::detail(StatusCode::CONFLICT, "Execution is busy; running agents were left untouched")); }
                    *g = Some(ExecutionMaintenanceLease { lease_id: Uuid::new_v4().to_string(), operation_id: op_id.into(), sealed: false, expires_at: Some(now_unix() + lifetime) });
                }
            }
            "renew" | "seal" | "release" => {
                let matches = g.as_ref().is_some_and(|l| l.operation_id == op_id && Some(l.lease_id.as_str()) == lease_id);
                if !matches { return Err(ApiError::detail(StatusCode::CONFLICT, "Execution maintenance ownership changed")); }
                if action == "release" { *g = None; }
                else {
                    if !Self::is_held_inner(&g) { return Err(ApiError::detail(StatusCode::CONFLICT, "Execution maintenance lease expired")); }
                    if action == "seal" {
                        if busy { return Err(ApiError::detail(StatusCode::CONFLICT, "Execution work appeared before retirement")); }
                        if let Some(ref mut l) = *g { l.sealed = true; l.expires_at = None; }
                    } else if let Some(ref mut l) = *g {
                        if !l.sealed { l.expires_at = Some(now_unix() + lifetime); }
                    }
                }
            }
            _ => return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Unknown maintenance action")),
        }
        let doc = json!({ "schema": 1, "worker_instance_id": self.worker_instance_id, "lease": *g });
        write_private_json(&self.path, &doc)?;
        drop(g);
        Ok(self.status(blockers))
    }
}

// ============================================================================
// Ed25519 Signed Release Envelope Verification (`update_runner.py`)
// ============================================================================

pub fn verify_signed_release_envelope(manifest_b64: &str, signature_b64: &str, pubkey: &[u8; 32]) -> Result<Value, ApiError> {
    if signature_b64.len() != 88 || manifest_b64.is_empty() || manifest_b64.len() > ((MAX_NPM_MANIFEST_BYTES + 2) / 3) * 4 {
        return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Signed release envelope exceeds bounds"));
    }
    let payload = decode_std_base64(manifest_b64).ok_or_else(|| ApiError::detail(StatusCode::BAD_REQUEST, "Invalid manifest_base64"))?;
    let sig_vec = decode_std_base64(signature_b64).ok_or_else(|| ApiError::detail(StatusCode::BAD_REQUEST, "Invalid signature_base64"))?;
    if payload.len() > MAX_NPM_MANIFEST_BYTES || sig_vec.len() != 64 {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, "Invalid signed release payload or signature length"));
    }
    let sig: [u8; 64] = sig_vec.try_into().unwrap();
    if !ed25519_verify(pubkey, &payload, &sig) {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, "Ed25519 release signature verification failed"));
    }
    let manifest: Value = serde_json::from_slice(&payload).map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, "Invalid release manifest JSON"))?;
    let version = manifest["version"].as_str().unwrap_or("");
    let track = manifest["track"].as_str().unwrap_or("");
    if !is_valid_release_version(version) || !matches!(track, "stable" | "beta") {
        return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Release manifest version or track is invalid"));
    }
    Ok(manifest)
}

pub fn detect_managed_service_kind(install_root: &StdPath) -> Option<&'static str> {
    if install_root.join("current").symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Some(if cfg!(target_os = "macos") { "launchd" } else { "systemd" });
    }
    None
}

// ============================================================================
// ServerLifecycleManager: Restart, 5 Update Routes & Execution Control
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestartJournal {
    pub phase: String,
    pub message: String,
    pub forced: bool,
    #[serde(skip_serializing_if = "Option::is_none")] pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub request_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub requested_at: Option<String>,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub forced_audit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")] pub interrupted_work: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")] pub update_schedule_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatusRecord {
    pub phase: String,
    pub current_version: String,
    pub channel: String,
    #[serde(skip_serializing_if = "Option::is_none")] pub target_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub available_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub schedule_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub update_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub message: Option<String>,
    pub updated_at: String,
}

pub struct ServerLifecycleManager {
    pub store: Arc<ServerStore>,
    state_dir: PathBuf,
    pub mutation_gate: Arc<UnsafeMutationGate>,
    pub release_pubkey: [u8; 32],
    pub managed_service: RwLock<Option<String>>,
    pub force_update_busy: AtomicBool,
    pub execution_control_token: Option<String>,
    restart: RwLock<RestartJournal>,
    update: RwLock<UpdateStatusRecord>,
    pub maintenance: ExecutionMaintenanceState,
}

impl ServerLifecycleManager {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf, managed_service: Option<String>, release_pubkey: Option<[u8; 32]>, exec_token: Option<String>) -> Arc<Self> {
        let admin_dir = state_dir.join("admin");
        let _ = fs::create_dir_all(&admin_dir);
        let pubkey = release_pubkey.unwrap_or_else(|| parse_ed25519_spki_pem(DEFAULT_RELEASE_PUBLIC_KEY_PEM).unwrap());
        let restart_path = admin_dir.join("server-restart.json");
        let restart = fs::read_to_string(&restart_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| RestartJournal {
            phase: "idle".into(), message: "AgentsServer is ready.".into(), forced: false, request_id: None,
            request_fingerprint: None, requested_at: None, updated_at: Utc::now().to_rfc3339(),
            forced_audit: None, interrupted_work: None, update_schedule_id: None,
        });
        let update_path = admin_dir.join("server-update.json");
        let update = fs::read_to_string(&update_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| UpdateStatusRecord {
            phase: "idle".into(), current_version: RELEASE_VERSION.into(), channel: if RELEASE_VERSION.contains("-beta.") { "beta".into() } else { "stable".into() },
            target_version: None, available_version: None, schedule_id: None, update_id: None, message: None, updated_at: Utc::now().to_rfc3339(),
        });
        let inst = store.server_instance_id().to_string();
        let maintenance = ExecutionMaintenanceState::new(admin_dir.join("execution-maintenance.json"), inst);
        Arc::new(Self {
            store, state_dir, mutation_gate: UnsafeMutationGate::new(), release_pubkey: pubkey,
            managed_service: RwLock::new(managed_service), force_update_busy: AtomicBool::new(false),
            execution_control_token: exec_token, restart: RwLock::new(restart), update: RwLock::new(update), maintenance,
        })
    }
    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> {
        let d = default_state_dir(&store);
        let svc = detect_managed_service_kind(&d).map(ToString::to_string);
        Self::new(store, d, svc, None, None)
    }
    pub fn server_instance_id(&self) -> String { self.store.server_instance_id().to_string() }
    pub fn blocker_snapshot(&self) -> Value {
        let active_runs = self.store.health().map(|h| h.active.len()).unwrap_or(0);
        let active_mutations = self.mutation_gate.active_lease_count();
        let active_terminals = 0usize;
        let total = active_runs + active_terminals + active_mutations;
        let rev = sha256_hex(format!("{active_runs}:{active_terminals}:{active_mutations}").as_bytes());
        json!({
            "version": 2,
            "active_runs": active_runs,
            "active_terminals": active_terminals,
            "active_mutations": active_mutations,
            "total": total,
            "revision": rev,
            "active_count": active_runs,
            "restart_blocking_queued_count": 0,
            "provider_background_count": 0,
            "tmux_server_in_service_cgroup": false,
            "tmux_server_cgroup_unknown": false,
            "server_maintenance_count": 0,
            "mutation_count": active_mutations,
            "deleting_session_count": 0,
            "codex_goals_reconfiguring": false,
            "has_forceable_blockers": active_runs > 0,
            "has_safety_blockers": active_mutations > 0,
            "has_blockers": total > 0,
            "force_restart_available": true,
        })
    }
    fn persist_restart(&self, j: &RestartJournal) -> Result<(), ApiError> {
        write_private_json(&self.state_dir.join("admin/server-restart.json"), &serde_json::to_value(j).unwrap())
    }
    fn persist_update(&self, u: &UpdateStatusRecord) -> Result<(), ApiError> {
        write_private_json(&self.state_dir.join("admin/server-update.json"), &serde_json::to_value(u).unwrap())
    }
    fn public_restart(&self, j: &RestartJournal, blockers: Option<Value>) -> Value {
        let mut obj = json!({
            "phase": j.phase, "current_version": RELEASE_VERSION, "server_identity": self.store.server_identity(),
            "server_instance_id": self.server_instance_id(), "message": j.message, "forced": j.forced, "updated_at": j.updated_at,
        });
        if let Some(ref rid) = j.request_id { obj["request_id"] = json!(rid); }
        if let Some(ref ts) = j.requested_at { obj["requested_at"] = json!(ts); }
        if let Some(ref aud) = j.forced_audit { obj["forced_audit"] = aud.clone(); }
        if let Some(ref iw) = j.interrupted_work { obj["interrupted_work"] = iw.clone(); }
        if let Some(ref sid) = j.update_schedule_id { obj["update_schedule_id"] = json!(sid); }
        if let Some(b) = blockers { obj["blocker_snapshot"] = b; }
        obj
    }
    fn public_update(&self, u: &UpdateStatusRecord) -> Value {
        let active_runs = self.store.health().map(|h| h.active.len()).unwrap_or(0);
        let active_mutations = self.mutation_gate.active_lease_count();
        let latest_version = u
            .available_version
            .clone()
            .or_else(|| u.target_version.clone())
            .unwrap_or_else(|| u.current_version.clone());
        let update_available = u
            .available_version
            .as_deref()
            .is_some_and(|v| !v.is_empty() && v != u.current_version);
        let when_idle = u.phase == "pending";
        let cancelable = when_idle && u.schedule_id.is_some();
        json!({
            "phase": u.phase,
            "current_version": u.current_version,
            "channel": u.channel,
            "track": u.channel,
            "latest_version": latest_version,
            "target_version": u.target_version,
            "available_version": u.available_version,
            "update_available": update_available,
            "schedule_id": u.schedule_id,
            "update_id": u.update_id,
            "when_idle": when_idle,
            "cancelable": cancelable,
            "blocker_counts": {
                "active_runs": active_runs,
                "queued_turns": 0,
                "provider_background_tasks": 0,
                "in_flight_server_changes": active_mutations,
            },
            "message": u.message,
            "updated_at": u.updated_at,
            "server_identity": self.store.server_identity(),
            "server_instance_id": self.server_instance_id(),
        })
    }
    fn verify_target(&self, exp_id: Option<&str>, exp_inst: Option<&str>) -> Result<(), ApiError> {
        if exp_id.is_some_and(|id| id != self.store.server_identity()) || exp_inst.is_some_and(|i| i != self.server_instance_id()) {
            return Err(ApiError::detail_value(StatusCode::CONFLICT, json!({
                "code": "server_target_changed", "message": "The connected AgentsServer instance changed before confirmation.", "retryable": true
            })));
        }
        Ok(())
    }
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_manager(ServerLifecycleManager::from_store(store)) }

pub fn router_with_manager(mgr: Arc<ServerLifecycleManager>) -> Router {
    Router::new()
        .route("/api/admin/restart", get(h_restart_get).post(h_restart_post))
        .route("/api/admin/update", get(h_update_get))
        .route("/api/admin/update/check", post(h_update_check))
        .route("/api/admin/update/start", post(h_update_start))
        .route("/api/admin/update/ensure", post(h_update_ensure))
        .route("/api/admin/update/cancel", post(h_update_cancel))
        .route("/api/admin/execution/status", get(h_exec_status))
        .route("/api/admin/execution/maintenance", post(h_exec_maint))
        .with_state(mgr)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartPostReq {
    request_id: String,
    expected_server_identity: String,
    expected_server_instance_id: String,
    confirmed: Value,
    #[serde(default)] force: Option<Value>,
    #[serde(default)] force_confirmed: Option<Value>,
    #[serde(default)] expected_blocker_revision: Option<String>,
    #[serde(default)] expected_update_schedule_id: Option<String>,
}

async fn h_restart_get(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    require_restart_header_auth(&m.store, &Method::GET, &h, q.as_deref())?;
    if m.managed_service.read().is_none() {
        return Err(ApiError::detail_value(StatusCode::SERVICE_UNAVAILABLE, json!({ "code": "server_restart_unmanaged", "message": "Server restart is unavailable for an unmanaged server process.", "retryable": false })));
    }
    let j = m.restart.read().clone();
    Ok(Json(m.public_restart(&j, Some(m.blocker_snapshot()))))
}

async fn h_restart_post(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RestartPostReq>) -> Result<Response, ApiError> {
    require_restart_header_auth(&m.store, &Method::POST, &h, q.as_deref())?;
    if m.managed_service.read().is_none() {
        return Err(ApiError::detail_value(StatusCode::SERVICE_UNAVAILABLE, json!({ "code": "server_restart_unmanaged", "message": "Server restart is unavailable for an unmanaged server process.", "retryable": false })));
    }
    let req_uuid = Uuid::parse_str(&b.request_id).map(|u| u.to_string()).map_err(|_| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "request_id must be a canonical UUID"))?;
    if b.confirmed != Value::Bool(true) { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "confirmed must be the JSON boolean true")); }
    let force_true = matches!(b.force, Some(Value::Bool(true)));
    let force_conf_true = matches!(b.force_confirmed, Some(Value::Bool(true)));
    if (b.force.is_some() && !force_true) || (b.force_confirmed.is_some() && !force_conf_true) || (force_true != force_conf_true) {
        return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "force and force_confirmed must both be the JSON boolean true"));
    }
    if (b.expected_blocker_revision.is_some() || b.expected_update_schedule_id.is_some()) && !force_true {
        return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "force-only fields require force=true and force_confirmed=true"));
    }
    let fp = sha256_hex(format!("{}|{}|{}|{force_true}|{:?}", req_uuid, b.expected_server_identity, b.expected_server_instance_id, b.expected_update_schedule_id).as_bytes());
    let cur_j = m.restart.read().clone();
    if cur_j.request_id.as_deref() == Some(req_uuid.as_str()) {
        if cur_j.request_fingerprint.as_deref() != Some(fp.as_str()) {
            return Err(ApiError::detail_value(StatusCode::CONFLICT, json!({ "code": "server_restart_request_changed", "message": "The restart request ID was already used with different confirmation details.", "retryable": false })));
        }
        return Ok((StatusCode::ACCEPTED, Json(m.public_restart(&cur_j, None))).into_response());
    }
    if b.expected_server_identity != m.store.server_identity() || b.expected_server_instance_id != m.server_instance_id() {
        return Err(ApiError::detail_value(StatusCode::CONFLICT, json!({ "code": "server_restart_target_changed", "message": "The connected AgentsServer instance changed before restart confirmation.", "retryable": true })));
    }
    let blockers = m.blocker_snapshot();
    if force_true {
        if let Some(ref exp_sched) = b.expected_update_schedule_id {
            if exp_sched.len() != 32 || !exp_sched.bytes().all(|x| matches!(x, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "expected_update_schedule_id must be 32 lowercase hex chars"));
            }
            if m.force_update_busy.load(Ordering::Acquire) {
                return Err(ApiError::server_force_update_busy("AgentsServer is busy applying a scheduled update."));
            }
            let u = m.update.read();
            if u.phase != "pending" || u.schedule_id.as_deref() != Some(exp_sched.as_str()) {
                return Err(ApiError::server_force_update_changed("The scheduled server update changed before force update confirmation."));
            }
            m.mutation_gate.set_state(MaintenanceState::ForceUpdateArmed);
        } else {
            m.mutation_gate.set_state(MaintenanceState::Restarting);
        }
        let rev_match = b.expected_blocker_revision.as_deref().map(|r| r == blockers["revision"].as_str().unwrap_or(""));
        let now = Utc::now().to_rfc3339();
        let next = RestartJournal {
            phase: "accepted".into(), message: "Forced AgentsServer restart accepted.".into(), forced: true,
            request_id: Some(req_uuid), request_fingerprint: Some(fp), requested_at: Some(now.clone()), updated_at: now,
            forced_audit: Some(json!({ "expected_blocker_revision": b.expected_blocker_revision, "actual_blocker_revision": blockers["revision"], "blocker_revision_matched": rev_match })),
            interrupted_work: Some(blockers), update_schedule_id: b.expected_update_schedule_id,
        };
        m.persist_restart(&next)?;
        *m.restart.write() = next.clone();
        return Ok((StatusCode::ACCEPTED, Json(m.public_restart(&next, None))).into_response());
    }
    if blockers["total"].as_u64().unwrap_or(0) > 0 {
        return Err(ApiError::detail_value(StatusCode::CONFLICT, json!({ "code": "server_restart_busy", "message": "AgentsServer has active work.", "blocker_snapshot": blockers, "retryable": true })));
    }
    m.mutation_gate.set_state(MaintenanceState::Restarting);
    let now = Utc::now().to_rfc3339();
    let next = RestartJournal {
        phase: "accepted".into(), message: "Cooperative AgentsServer restart accepted.".into(), forced: false,
        request_id: Some(req_uuid), request_fingerprint: Some(fp), requested_at: Some(now.clone()), updated_at: now,
        forced_audit: None, interrupted_work: None, update_schedule_id: None,
    };
    m.persist_restart(&next)?;
    *m.restart.write() = next.clone();
    Ok((StatusCode::ACCEPTED, Json(m.public_restart(&next, None))).into_response())
}

#[derive(Deserialize, Default)] struct UpdateTargetQ { expected_server_identity: Option<String>, expected_server_instance_id: Option<String> }
#[derive(Deserialize, Default)] struct UpdateCheckReq { expected_server_identity: Option<String>, expected_server_instance_id: Option<String>, track: Option<String> }
#[derive(Deserialize, Default)] struct UpdateStartReq { expected_server_identity: Option<String>, expected_server_instance_id: Option<String>, version: Option<String>, track: Option<String>, #[serde(default)] when_idle: bool }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct UpdateEnsureReq { expected_server_identity: Option<String>, expected_server_instance_id: Option<String>, manifest_base64: String, signature_base64: String }
#[derive(Deserialize)] #[serde(deny_unknown_fields)] struct UpdateCancelReq { expected_server_identity: Option<String>, expected_server_instance_id: Option<String>, schedule_id: String }

async fn h_update_get(State(m): State<Arc<ServerLifecycleManager>>, Query(tq): Query<UpdateTargetQ>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::GET, &h, q.as_deref())?;
    m.verify_target(tq.expected_server_identity.as_deref(), tq.expected_server_instance_id.as_deref())?;
    let u = m.update.read().clone();
    Ok(Json(m.public_update(&u)))
}
async fn h_update_check(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<UpdateCheckReq>>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    let b = body.map(|Json(v)| v).unwrap_or_default();
    m.verify_target(b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref())?;
    let mut u = m.update.write();
    if let Some(ref tr) = b.track {
        if !matches!(tr.as_str(), "stable" | "beta") { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid update track")); }
        if u.phase == "pending" && u.channel != *tr { return Err(ApiError::server_update_channel_conflict("Another update channel is already scheduled.")); }
        u.channel = tr.clone();
    }
    u.updated_at = Utc::now().to_rfc3339();
    m.persist_update(&u)?;
    Ok(Json(m.public_update(&u)))
}
async fn h_update_start(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<UpdateStartReq>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    m.verify_target(b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref())?;
    let mut u = m.update.write();
    let track = b.track.unwrap_or_else(|| u.channel.clone());
    if !matches!(track.as_str(), "stable" | "beta") { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid update track")); }
    if matches!(u.phase.as_str(), "pending" | "starting" | "installing") && u.channel != track {
        return Err(ApiError::server_update_channel_conflict("Cannot switch release channel while another update is active or pending."));
    }
    let ver = b.version.unwrap_or_else(|| if track == "beta" { "2.0.0-beta.2".into() } else { "2.0.1".into() });
    if !is_valid_release_version(&ver) { return Err(ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid target release version")); }
    let ver_track = if ver.contains("-beta.") { "beta" } else { "stable" };
    if ver_track != track { return Err(ApiError::server_update_channel_conflict("Target version does not match requested release channel.")); }
    u.channel = track; u.target_version = Some(ver); u.updated_at = Utc::now().to_rfc3339();
    if b.when_idle { u.phase = "pending".into(); u.schedule_id = Some(Uuid::new_v4().simple().to_string()); }
    else { u.phase = "starting".into(); u.update_id = Some(Uuid::new_v4().simple().to_string()); m.mutation_gate.set_state(MaintenanceState::PreparingUpdate); }
    m.persist_update(&u)?;
    Ok(Json(m.public_update(&u)))
}
async fn h_update_ensure(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<UpdateEnsureReq>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    m.verify_target(b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref())?;
    let manifest = verify_signed_release_envelope(&b.manifest_base64, &b.signature_base64, &m.release_pubkey)?;
    let ver = manifest["version"].as_str().unwrap().to_string();
    let track = manifest["track"].as_str().unwrap().to_string();
    let mut u = m.update.write();
    if matches!(u.phase.as_str(), "pending" | "starting") && u.channel != track {
        return Err(ApiError::server_update_channel_conflict("Signed release channel conflicts with active update channel."));
    }
    u.channel = track; u.target_version = Some(ver); u.phase = "pending".into();
    u.schedule_id = Some(Uuid::new_v4().simple().to_string()); u.updated_at = Utc::now().to_rfc3339();
    m.persist_update(&u)?;
    let mut out = m.public_update(&u);
    out["reconciliation"] = json!("pending");
    out["signature_verified"] = json!(true);
    Ok(Json(out))
}
async fn h_update_cancel(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<UpdateCancelReq>) -> Result<Json<Value>, ApiError> {
    require_native_admin_control(&m.store, &Method::POST, &h, q.as_deref())?;
    m.verify_target(b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref())?;
    let mut u = m.update.write();
    if u.phase != "pending" || u.schedule_id.as_deref() != Some(b.schedule_id.as_str()) {
        return Err(ApiError::detail(StatusCode::CONFLICT, "Scheduled update does not match schedule_id"));
    }
    u.phase = "idle".into(); u.schedule_id = None; u.target_version = None; u.updated_at = Utc::now().to_rfc3339();
    m.persist_update(&u)?;
    Ok(Json(m.public_update(&u)))
}

fn check_exec_auth(m: &ServerLifecycleManager, h: &HeaderMap, q: Option<&str>) -> Result<(), ApiError> {
    if q.is_some_and(|s| !s.is_empty()) || h.keys().any(|k| matches!(k.as_str(), "origin" | "cookie" | "forwarded" | "via" | "x-real-ip") || k.as_str().starts_with("sec-fetch-") || k.as_str().starts_with("x-forwarded-")) {
        return Err(ApiError::detail(StatusCode::FORBIDDEN, "Private control transport is forbidden"));
    }
    if let Some(ref tok) = m.execution_control_token {
        let ok = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer ")).is_some_and(|t| constant_time_eq_str(t, tok));
        return if ok { Ok(()) } else { Err(ApiError::detail(StatusCode::UNAUTHORIZED, "Execution control authentication required")) };
    }
    require_native_admin_control(&m.store, &Method::POST, h, q)
}

#[derive(Deserialize)] #[serde(deny_unknown_fields)]
struct ExecMaintReq { action: String, expected_worker_instance_id: String, operation_id: String, #[serde(default)] lease_id: Option<String>, #[serde(default = "def_life")] lifetime_seconds: i64 }
fn def_life() -> i64 { 120 }

async fn h_exec_status(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    check_exec_auth(&m, &h, q.as_deref())?;
    let blockers = m.blocker_snapshot();
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(m.maintenance.status(&json!({"active_runs": blockers["active_runs"], "active_mutations": blockers["active_mutations"]})))).into_response())
}
async fn h_exec_maint(State(m): State<Arc<ServerLifecycleManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<ExecMaintReq>) -> Result<Response, ApiError> {
    check_exec_auth(&m, &h, q.as_deref())?;
    if b.expected_worker_instance_id != m.server_instance_id() { return Err(ApiError::detail(StatusCode::CONFLICT, "Execution worker instance changed")); }
    let bl = m.blocker_snapshot();
    let res = m.maintenance.apply(&b.action, &b.operation_id, b.lease_id.as_deref(), b.lifetime_seconds, &json!({"active_runs": bl["active_runs"], "active_mutations": bl["active_mutations"]}))?;
    Ok((StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(res)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secure_peer_api::ed25519_sign;
    use tokio::net::TcpListener;

    fn b64_std(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for ch in data.chunks(3) {
            let n = ((ch[0] as u32) << 16) | ((ch.get(1).copied().unwrap_or(0) as u32) << 8) | (ch.get(2).copied().unwrap_or(0) as u32);
            out.push(T[((n >> 18) & 63) as usize] as char); out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
            out.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
        }
        out
    }

    #[test]
    fn activation_19_phase_state_machine_and_crash_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let jp = dir.path().join("admin/activation-transaction.json");
        let mut tx = ActivationTransaction::begin(&jp, "2.0.0-beta.1", "2.0.0-beta.2").unwrap();
        for next in [ActivationPhase::Guarded, ActivationPhase::Quiescing, ActivationPhase::Quiesced, ActivationPhase::Linking, ActivationPhase::Linked, ActivationPhase::Stopping, ActivationPhase::Stopped, ActivationPhase::Fencing, ActivationPhase::Fenced, ActivationPhase::Authorizing, ActivationPhase::Authority, ActivationPhase::CandidateStarting] {
            tx.advance(&jp, next).unwrap();
        }
        assert!(tx.advance(&jp, ActivationPhase::Committed).is_err()); // must pass CandidateHealthy -> Committing
        // Simulate crash at CandidateStarting -> crash recovery rolls back to RollbackHealthy
        let mut recovered = ActivationTransaction::load(&jp).unwrap();
        assert_eq!(recovered.recover(&jp).unwrap(), ActivationPhase::RollbackHealthy);
        assert_eq!(recovered.rollback_from, Some(ActivationPhase::CandidateStarting));
    }

    #[tokio::test]
    async fn restart_update_ed25519_ensure_channel_conflict_and_execution_maintenance() {
        let dir = tempfile::tempdir().unwrap();
        let tok = "lifecycle-admin-token-0123456789abcdef";
        let seed = [42u8; 32];
        let (pk, _) = ed25519_sign(&seed, b"");
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "srv".into(), tok.into()).unwrap());
        let mgr = ServerLifecycleManager::new(store.clone(), dir.path().to_path_buf(), Some("launchd".into()), Some(pk), Some("e".repeat(64)));
        let sid = store.server_identity().to_string();
        let inst = mgr.server_instance_id();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, router_with_manager(mgr)).await; });
        let c = reqwest::Client::new();

        // GET /api/admin/update echoes server_identity & server_instance_id; mismatch -> 409
        let u0: Value = c.get(format!("http://{addr}/api/admin/update?expected_server_identity={sid}&expected_server_instance_id={inst}")).header("X-AgentsDock-Token", tok).send().await.unwrap().json().await.unwrap();
        assert_eq!(u0["server_identity"], sid);
        assert_eq!(c.get(format!("http://{addr}/api/admin/update?expected_server_identity=wrong")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 409);

        // Signed Ed25519 POST /api/admin/update/ensure + bad signature rejected + channel conflict 409
        let manifest = br#"{"schema":2,"distribution":"npm","version":"2.0.0-beta.2","track":"beta"}"#;
        let (_, sig) = ed25519_sign(&seed, manifest);
        assert_eq!(c.post(format!("http://{addr}/api/admin/update/ensure")).header("X-AgentsDock-Token", tok)
            .json(&json!({"manifest_base64": b64_std(manifest), "signature_base64": b64_std(&[0u8; 64])})).send().await.unwrap().status(), 400);
        let ens: Value = c.post(format!("http://{addr}/api/admin/update/ensure")).header("X-AgentsDock-Token", tok)
            .json(&json!({"expected_server_identity": sid, "expected_server_instance_id": inst, "manifest_base64": b64_std(manifest), "signature_base64": b64_std(&sig)})).send().await.unwrap().json().await.unwrap();
        assert_eq!(ens["signature_verified"], true);
        let sched_id = ens["schedule_id"].as_str().unwrap().to_string();
        // Channel conflict on stable while beta is pending -> 409 server_update_channel_conflict
        let cc = c.post(format!("http://{addr}/api/admin/update/start")).header("X-AgentsDock-Token", tok).json(&json!({"track": "stable", "version": "2.0.1"})).send().await.unwrap();
        assert_eq!(cc.status(), 409);
        assert_eq!(cc.json::<Value>().await.unwrap()["detail"]["code"], "server_update_channel_conflict");

        // Schedule-bound force restart: wrong schedule_id -> 409 server_force_update_changed; right -> 202
        let bad_r = c.post(format!("http://{addr}/api/admin/restart")).header("Authorization", format!("Bearer {tok}"))
            .json(&json!({"request_id": Uuid::new_v4().to_string(), "expected_server_identity": sid, "expected_server_instance_id": inst, "confirmed": true, "force": true, "force_confirmed": true, "expected_update_schedule_id": "0".repeat(32)})).send().await.unwrap();
        assert_eq!(bad_r.status(), 409);
        assert_eq!(bad_r.json::<Value>().await.unwrap()["detail"]["code"], "server_force_update_changed");
        let ok_r = c.post(format!("http://{addr}/api/admin/restart")).header("Authorization", format!("Bearer {tok}"))
            .json(&json!({"request_id": Uuid::new_v4().to_string(), "expected_server_identity": sid, "expected_server_instance_id": inst, "confirmed": true, "force": true, "force_confirmed": true, "expected_update_schedule_id": sched_id})).send().await.unwrap();
        assert_eq!(ok_r.status(), 202);
        assert_eq!(c.post(format!("http://{addr}/api/admin/update/cancel")).header("X-AgentsDock-Token", tok).json(&json!({"schedule_id": sched_id})).send().await.unwrap().status(), 200);

        // Execution status + maintenance acquire -> renew -> seal -> release
        let etok = "e".repeat(64);
        assert_eq!(c.get(format!("http://{addr}/api/admin/execution/status")).bearer_auth(&etok).send().await.unwrap().status(), 200);
        let op = Uuid::new_v4().to_string();
        let acq: Value = c.post(format!("http://{addr}/api/admin/execution/maintenance")).bearer_auth(&etok)
            .json(&json!({"action": "acquire", "expected_worker_instance_id": inst, "operation_id": op})).send().await.unwrap().json().await.unwrap();
        let lid = acq["lease"]["lease_id"].as_str().unwrap().to_string();
        let sealed: Value = c.post(format!("http://{addr}/api/admin/execution/maintenance")).bearer_auth(&etok)
            .json(&json!({"action": "seal", "expected_worker_instance_id": inst, "operation_id": op, "lease_id": lid})).send().await.unwrap().json().await.unwrap();
        assert_eq!(sealed["lease"]["sealed"], true);
        assert_eq!(c.post(format!("http://{addr}/api/admin/execution/maintenance")).bearer_auth(&etok)
            .json(&json!({"action": "release", "expected_worker_instance_id": inst, "operation_id": op, "lease_id": lid})).send().await.unwrap().status(), 200);
        srv.abort();
    }
}
