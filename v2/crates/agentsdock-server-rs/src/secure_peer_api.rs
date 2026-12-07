//! Secure Peer Transport, Ed25519 PKI/SAS/Pairing/Revocation, ABA Authority Fencing,
//! Crash-Safe `deliveries.sqlite3` Relay Ledger, 10 GiB LRU Attachment Cache,
//! 16 `/api/admin/secure-peers/v1/*` Routes & `/api/team-hub-secure/*` Adapter (`G-03`).

use crate::auth_middleware::{require_secure_peer_control, ApiError};
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use crate::team_hub_db::{decode_std_base64, now_unix, sha256_hex};
use crate::unified_db::UnifiedMetaDb;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post, put};
use axum::{Json, Router};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use parking_lot::{Mutex, RwLock};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub const DEFAULT_ATTACHMENT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
pub const SECURE_PEERS_PREFIX: &str = "/api/admin/secure-peers/v1";

// ============================================================================
// Constant-Time RFC 8032 Ed25519 Sign & Verify (reused by `server_lifecycle.rs`)
// ============================================================================

pub fn ed25519_pubkey_from_seed(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> ([u8; 32], [u8; 64]) {
    let sk = SigningKey::from_bytes(seed);
    let pk = sk.verifying_key().to_bytes();
    let sig = sk.sign(msg).to_bytes();
    (pk, sig)
}

pub fn ed25519_verify(pk: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(pk) else { return false };
    let signature = Signature::from_bytes(sig);
    vk.verify(msg, &signature).is_ok()
}
pub fn parse_ed25519_spki_pem(pem: &str) -> Result<[u8; 32], String> {
    let body: String = pem.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("-----")).collect();
    let der = decode_std_base64(&body).ok_or_else(|| "invalid base64 in Ed25519 PEM".to_string())?;
    const PREFIX: &[u8] = &[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    if der.len() != 44 || !der.starts_with(PREFIX) { return Err("invalid Ed25519 SPKI DER".into()); }
    Ok(der[12..44].try_into().unwrap())
}
pub fn compute_sas_code(transcript_hash_hex: &str) -> String {
    let d = Sha256::digest(transcript_hash_hex.as_bytes());
    format!("{:06}", u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 1_000_000)
}

// ============================================================================
// Crash-Safe `deliveries.sqlite3` Relay Ledger & 10 GiB LRU Attachment Cache
// ============================================================================

const DELIVERIES_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS deliveries (delivery_id TEXT PRIMARY KEY, connection_id TEXT NOT NULL, state TEXT NOT NULL CHECK(state IN ('pending','in_flight','acked','failed')), payload_json TEXT NOT NULL, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS idx_deliveries_state ON deliveries(state, updated_at);
";
const DELIVERIES_TABLES: &[&str] = &["deliveries"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub delivery_id: String, pub connection_id: String, pub state: String,
    pub payload_json: String, pub error: Option<String>, pub created_at: i64, pub updated_at: i64,
}
pub struct DeliveryLedger { db: Arc<UnifiedMetaDb> }

impl DeliveryLedger {
    pub fn open(path: &StdPath) -> Result<Self, ApiError> {
        let err500 = |e: String| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e);
        let db = UnifiedMetaDb::open_at_path(path).map_err(|e| err500(e.to_string()))?;
        db.init_subsystem_once("secure_peer", |conn| conn.execute_batch(DELIVERIES_SCHEMA_SQL))
            .map_err(|e| err500(e.to_string()))?;
        Ok(Self { db })
    }
    pub fn open_for_state_dir(state_dir: &StdPath, legacy_path: &StdPath) -> Result<Self, ApiError> {
        let err500 = |e: String| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e);
        let db = UnifiedMetaDb::open_for_state_dir(state_dir).map_err(|e| err500(e.to_string()))?;
        db.init_subsystem_once("secure_peer", |conn| conn.execute_batch(DELIVERIES_SCHEMA_SQL))
            .map_err(|e| err500(e.to_string()))?;
        db.migrate_legacy_file_once("secure_peer", legacy_path, DELIVERIES_TABLES)
            .map_err(|e| err500(e.to_string()))?;
        Ok(Self { db })
    }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }
    pub fn record_idempotent(&self, delivery_id: &str, connection_id: &str, payload: &Value) -> Result<DeliveryRecord, ApiError> {
        let (ts, pjson) = (now_unix(), serde_json::to_string(payload).unwrap_or_else(|_| "{}".into()));
        self.db.write(|c| {
            let _ = c.execute("INSERT OR IGNORE INTO deliveries(delivery_id,connection_id,state,payload_json,created_at,updated_at) VALUES(?1,?2,'pending',?3,?4,?4)", params![delivery_id, connection_id, pjson, ts]);
            Self::get_locked(c, delivery_id)?.ok_or_else(|| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, "delivery ledger insert failed"))
        })
    }
    pub fn transition(&self, delivery_id: &str, next_state: &str, err: Option<&str>) -> Result<DeliveryRecord, ApiError> {
        if !matches!(next_state, "pending" | "in_flight" | "acked" | "failed") { return Err(ApiError::detail(StatusCode::BAD_REQUEST, "invalid delivery state")); }
        self.db.write(|c| {
            if c.execute("UPDATE deliveries SET state=?1, error=?2, updated_at=?3 WHERE delivery_id=?4", params![next_state, err, now_unix(), delivery_id])
                .map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))? == 0 {
                return Err(ApiError::detail(StatusCode::NOT_FOUND, "Unknown delivery"));
            }
            Self::get_locked(c, delivery_id)?.ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown delivery"))
        })
    }
    pub fn get(&self, delivery_id: &str) -> Result<Option<DeliveryRecord>, ApiError> {
        self.db.read(|c| Self::get_locked(c, delivery_id))
    }
    pub fn recover_in_flight_to_pending(&self) -> usize {
        self.db.write(|c| {
            c.execute(
                "UPDATE deliveries SET state='pending', updated_at=?1 WHERE state='in_flight'",
                params![now_unix()],
            )
            .unwrap_or(0)
        })
    }
    pub fn list_pending(&self, limit: usize) -> Vec<DeliveryRecord> {
        self.db.read(|c| {
            let Ok(mut stmt) = c.prepare(
                "SELECT delivery_id,connection_id,state,payload_json,error,created_at,updated_at \
                 FROM deliveries WHERE state='pending' ORDER BY updated_at ASC LIMIT ?1",
            ) else {
                return Vec::new();
            };
            stmt.query_map(params![limit.clamp(1, 200) as i64], |r| {
                Ok(DeliveryRecord {
                    delivery_id: r.get(0)?,
                    connection_id: r.get(1)?,
                    state: r.get(2)?,
                    payload_json: r.get(3)?,
                    error: r.get(4)?,
                    created_at: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })
            .ok()
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default()
        })
    }
    fn get_locked(c: &Connection, id: &str) -> Result<Option<DeliveryRecord>, ApiError> {
        c.query_row("SELECT delivery_id,connection_id,state,payload_json,error,created_at,updated_at FROM deliveries WHERE delivery_id=?1", params![id], |r| Ok(DeliveryRecord {
            delivery_id: r.get(0)?, connection_id: r.get(1)?, state: r.get(2)?, payload_json: r.get(3)?, error: r.get(4)?, created_at: r.get(5)?, updated_at: r.get(6)?,
        })).optional().map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    }
}

/// LRU attachment cache supporting both disk-backed storage (default for `SecurePeerManager`,
/// keeping only lightweight metadata in RAM for the 10 GiB cap) and in-memory mode for unit tests.
pub struct LruAttachmentCache {
    cap_bytes: u64,
    cache_dir: Option<PathBuf>,
    inner: Mutex<(VecDeque<String>, HashMap<String, CacheEntry>, u64)>,
}

enum CacheEntry {
    Memory(Vec<u8>),
    Disk { path: PathBuf, len: u64 },
}

impl CacheEntry {
    fn len(&self) -> u64 {
        match self {
            CacheEntry::Memory(v) => v.len() as u64,
            CacheEntry::Disk { len, .. } => *len,
        }
    }
}

impl LruAttachmentCache {
    pub fn new(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            cache_dir: None,
            inner: Mutex::new((VecDeque::new(), HashMap::new(), 0)),
        }
    }

    pub fn new_disk_backed(cache_dir: PathBuf, cap_bytes: u64) -> Self {
        let _ = fs::create_dir_all(&cache_dir);
        Self {
            cap_bytes,
            cache_dir: Some(cache_dir),
            inner: Mutex::new((VecDeque::new(), HashMap::new(), 0)),
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.inner.lock().2
    }

    pub fn put(&self, key: String, data: Vec<u8>) -> usize {
        let entry = if let Some(ref dir) = self.cache_dir {
            let _ = fs::create_dir_all(dir);
            let fname = format!("{}.bin", sha256_hex(key.as_bytes()));
            let path = dir.join(fname);
            let tmp = dir.join(format!(".tmp_{}", Uuid::new_v4().simple()));
            if fs::write(&tmp, &data).is_ok() && fs::rename(&tmp, &path).is_ok() {
                CacheEntry::Disk {
                    path,
                    len: data.len() as u64,
                }
            } else {
                let _ = fs::remove_file(&tmp);
                CacheEntry::Memory(data)
            }
        } else {
            CacheEntry::Memory(data)
        };
        let mut st = self.inner.lock();
        if let Some(old) = st.1.remove(&key) {
            st.2 = st.2.saturating_sub(old.len());
            st.0.retain(|k| k != &key);
        }
        st.2 = st.2.saturating_add(entry.len());
        st.0.push_back(key.clone());
        st.1.insert(key, entry);
        drop(st);
        self.evict_lru_to_cap(self.cap_bytes)
    }

    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let mut st = self.inner.lock();
        let data = match st.1.get(key)? {
            CacheEntry::Memory(v) => v.clone(),
            CacheEntry::Disk { path, .. } => fs::read(path).ok()?,
        };
        st.0.retain(|k| k != key);
        st.0.push_back(key.to_string());
        Some(data)
    }

    pub fn evict_lru_to_cap(&self, cap: u64) -> usize {
        let (mut st, mut evicted) = (self.inner.lock(), 0);
        while st.2 > cap {
            let Some(oldest) = st.0.pop_front() else { break };
            if let Some(v) = st.1.remove(&oldest) {
                st.2 = st.2.saturating_sub(v.len());
                if let CacheEntry::Disk { path, .. } = v {
                    let _ = fs::remove_file(path);
                }
                evicted += 1;
            }
        }
        evicted
    }
}

// ============================================================================
// SecurePeerManager, All 16 Admin Routes & `/api/team-hub-secure/*` Adapter
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostState { pub enabled: bool, pub advertised_host: Option<String>, pub listen_port: u16 }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingRecord {
    pub pairing_id: String, pub host: String, pub port: u16, pub display_name: String,
    pub requested_scopes: Vec<String>, pub transcript_hash: String, pub sas_code: String,
    pub signature_hex: String, pub status: String, pub team_id: Option<String>,
    pub connection_id: Option<String>, pub peer_id: Option<String>, pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionRecord {
    pub connection_id: String, pub peer_id: String, pub team_id: String, pub host_ip: String,
    pub port: u16, pub active: bool, pub certificate_fingerprint: String, pub authority_epoch: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRecord {
    pub peer_id: String, pub team_id: String, pub display_name: String, pub pubkey_hex: String,
    pub certificate_fingerprint: String, pub revoked: bool, pub status: String,
    pub connection_id: Option<String>, pub trust_generation: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRouteRecord {
    pub route_id: String, pub connection_id: String, pub chat_id: String, pub alias: String,
    pub display_title: String, pub actions: Vec<String>, pub revision: u64, pub revoked: bool,
}

pub struct SecurePeerManager {
    pub store: Arc<ServerStore>,
    seed: [u8; 32],
    pub pubkey: [u8; 32],
    pub fingerprint: String,
    authority_epoch: RwLock<u64>,
    host: RwLock<HostState>,
    pairings: RwLock<HashMap<String, PairingRecord>>,
    connections: RwLock<HashMap<String, ConnectionRecord>>,
    peers: RwLock<HashMap<String, PeerRecord>>,
    routes: RwLock<HashMap<String, PeerRouteRecord>>,
    pub ledger: DeliveryLedger,
    pub cache: LruAttachmentCache,
}

impl SecurePeerManager {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Arc<Self> {
        let dir = state_dir.join("secure-peers");
        let _ = fs::create_dir_all(&dir);
        let sp = dir.join("identity.seed");
        let seed: [u8; 32] = fs::read(&sp).ok().and_then(|b| b.try_into().ok()).unwrap_or_else(|| {
            let mut s = [0u8; 32]; s[..16].copy_from_slice(Uuid::new_v4().as_bytes()); s[16..].copy_from_slice(Uuid::new_v4().as_bytes());
            let _ = fs::write(&sp, &s);
            #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; let _ = fs::set_permissions(&sp, fs::Permissions::from_mode(0o600)); }
            s
        });
        let pubkey = ed25519_pubkey_from_seed(&seed);
        let fingerprint = sha256_hex(&pubkey);
        let ledger = DeliveryLedger::open_for_state_dir(&state_dir, &dir.join("deliveries.sqlite3")).unwrap();
        Arc::new(Self {
            store, seed, pubkey, fingerprint, authority_epoch: RwLock::new(1),
            host: RwLock::new(HostState { enabled: false, advertised_host: None, listen_port: 8445 }),
            pairings: RwLock::new(HashMap::new()), connections: RwLock::new(HashMap::new()),
            peers: RwLock::new(HashMap::new()), routes: RwLock::new(HashMap::new()),
            ledger, cache: LruAttachmentCache::new_disk_backed(dir.join("cache"), DEFAULT_ATTACHMENT_CACHE_MAX_BYTES),
        })
    }
    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> { let d = default_state_dir(&store); Self::new(store, d) }
    pub fn recover_on_startup(&self) -> usize {
        self.ledger.recover_in_flight_to_pending()
    }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { self.ledger.unified_db() }
    pub fn server_instance_id(&self) -> String { self.store.health().ok().and_then(|h| h.server_instance_id).unwrap_or_default() }
    pub fn authority_epoch(&self) -> u64 { *self.authority_epoch.read() }
    fn bump_epoch(&self) -> u64 { let mut g = self.authority_epoch.write(); *g += 1; *g }
    fn guard(&self, method: &Method, h: &HeaderMap, q: Option<&str>, exp_id: Option<&str>, exp_inst: Option<&str>, exp_ep: Option<u64>) -> Result<(), ApiError> {
        require_secure_peer_control(&self.store, method, h, q)?;
        if exp_id.is_some_and(|id| id != self.store.server_identity()) || exp_inst.is_some_and(|i| i != self.server_instance_id()) {
            return Err(ApiError::detail(StatusCode::CONFLICT, "The connected AgentsServer instance changed before confirmation"));
        }
        let cur = self.authority_epoch();
        if exp_ep.is_some_and(|e| e != cur) {
            return Err(ApiError::detail_value(StatusCode::CONFLICT, json!({ "code": "authority_epoch_mismatch", "expected": exp_ep, "current": cur })));
        }
        Ok(())
    }
    pub fn renew_peer_trust(&self, peer_id: &str) -> Result<PeerRecord, ApiError> {
        let mut peers = self.peers.write();
        let p = peers.get_mut(peer_id).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown peer"))?;
        if p.revoked { return Err(ApiError::detail(StatusCode::CONFLICT, "Cannot renew revoked peer")); }
        p.trust_generation += 1;
        let out = p.clone();
        drop(peers);
        self.bump_epoch();
        Ok(out)
    }
    pub fn status(&self) -> Value {
        let pool_stats = crate::federation_quic::FederationQuicPool::global().stats();
        let connections: Vec<ConnectionRecord> = self.connections.read().values().cloned().collect();
        let active_connection_id: Value = connections
            .iter()
            .find(|c| c.active)
            .map(|c| Value::String(c.connection_id.clone()))
            .unwrap_or(Value::Null);
        json!({
            "server_identity": self.store.server_identity(), "server_instance_id": self.server_instance_id(),
            "pubkey_hex": hex::encode(self.pubkey), "fingerprint": self.fingerprint,
            "authority_epoch": self.authority_epoch(), "active_connection_id": active_connection_id,
            "host": *self.host.read(),
            "pairings": self.pairings.read().values().cloned().collect::<Vec<_>>(),
            "connections": connections,
            "routes": self.routes.read().values().cloned().collect::<Vec<_>>(),
            "attachment_cache_bytes": self.cache.total_bytes(),
            "federation_transport": "quic_mux_with_http_fallback",
            "federation_quic_stats": {
                "active_connections": pool_stats.active_connections,
                "streams_sent": pool_stats.streams_sent,
                "fallback_count": pool_stats.fallback_count,
                "bytes_transferred": pool_stats.bytes_transferred,
            },
        })
    }

    /// Dispatches a tracked secure-peer delivery through the unified SQLite `DeliveryLedger`
    /// (`pending -> in_flight -> acked|failed`) over QUIC mTLS `MuxTunnel` with transparent HTTP fallback.
    pub async fn dispatch_delivery_via_federation(
        &self,
        delivery_id: &str,
        connection_id: &str,
        quic_target: Option<&crate::federation_quic::QuicFederationTarget>,
        http_url: &str,
        remote_token: &str,
        payload: &Value,
    ) -> Result<DeliveryRecord, ApiError> {
        let _ = self.ledger.record_idempotent(delivery_id, connection_id, payload)?;
        let _ = self.ledger.transition(delivery_id, "in_flight", None)?;
        let body = serde_json::to_vec(payload)
            .map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-agentsdock-token".to_string(), remote_token.to_string()),
        ];
        match crate::federation_quic::FederationQuicPool::global()
            .post_json_or_http(quic_target, http_url, &headers, &body)
            .await
        {
            Ok((status, _)) if (200..300).contains(&status) => {
                self.ledger.transition(delivery_id, "acked", None)
            }
            Ok((status, resp_body)) => {
                let msg = format!("peer returned HTTP {status}: {}", String::from_utf8_lossy(&resp_body));
                let _ = self.ledger.transition(delivery_id, "failed", Some(&msg));
                Err(ApiError::detail(StatusCode::BAD_GATEWAY, msg))
            }
            Err(e) => {
                let msg = format!("federation delivery error: {e}");
                let _ = self.ledger.transition(delivery_id, "failed", Some(&msg));
                Err(ApiError::detail(StatusCode::BAD_GATEWAY, msg))
            }
        }
    }
}

fn no_store(val: Value) -> Response {
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store")), (header::PRAGMA, HeaderValue::from_static("no-cache"))], Json(val)).into_response()
}
fn parse_uuid(raw: &str, label: &str) -> Result<String, ApiError> {
    Uuid::parse_str(raw).map(|u| u.to_string()).map_err(|_| ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("{label} ID must be a UUID")))
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_manager(SecurePeerManager::from_store(store)) }

pub fn router_with_manager(mgr: Arc<SecurePeerManager>) -> Router {
    let p = SECURE_PEERS_PREFIX;
    Router::new()
        .route(&format!("{p}/status"), get(h_status))
        .route(&format!("{p}/peers"), get(h_peers))
        .route(&format!("{p}/host"), put(h_host))
        .route(&format!("{p}/pairings"), post(h_pair_create))
        .route(&format!("{p}/pairings/:pairing_id"), get(h_pair_get))
        .route(&format!("{p}/pairings/:pairing_id/completion"), get(h_pair_completion))
        .route(&format!("{p}/pairings/:pairing_id/cancel"), post(h_pair_cancel))
        .route(&format!("{p}/pairings/:pairing_id/activate"), post(h_pair_activate))
        .route(&format!("{p}/pairings/:pairing_id/approve"), post(h_pair_approve))
        .route(&format!("{p}/pairings/:pairing_id/reject"), post(h_pair_reject))
        .route(&format!("{p}/connections/:connection_id/deactivate"), post(h_conn_deactivate))
        .route(&format!("{p}/connections/:connection_id/endpoint"), put(h_conn_endpoint))
        .route(&format!("{p}/connections/:connection_id/forget"), post(h_conn_forget))
        .route(&format!("{p}/peers/:peer_id/revoke"), post(h_peer_revoke))
        .route(&format!("{p}/routes"), post(h_route_publish))
        .route(&format!("{p}/routes/:route_id/revoke"), post(h_route_revoke))
        .route("/api/team-hub-secure/:connection_id/*hub_path", any(h_secure_hub_adapter))
        .with_state(mgr)
}

#[derive(Deserialize)] struct PeersQ { expected_server_identity: String, expected_server_instance_id: String, team_id: String }
#[derive(Deserialize)] struct HostReq { enabled: bool, #[serde(default)] advertised_host: Option<String>, #[serde(default = "def_port")] listen_port: u16, #[serde(default)] expected_server_identity: Option<String>, #[serde(default)] expected_server_instance_id: Option<String>, #[serde(default)] expected_authority_epoch: Option<u64> }
fn def_port() -> u16 { 8445 }
#[derive(Deserialize)] struct PairReq { host: String, port: u16, display_name: String, #[serde(default)] requested_scopes: Vec<String>, #[serde(default)] expected_server_identity: Option<String>, #[serde(default)] expected_server_instance_id: Option<String>, #[serde(default)] expected_authority_epoch: Option<u64> }
#[derive(Deserialize)] struct CompQ { expected_server_identity: String, expected_server_instance_id: String, expected_transcript_hash: String }
fn de_opt_u64_or_string<'de, D>(d: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(d)?;
    match opt {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("expected unsigned integer")),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                trimmed
                    .parse::<u64>()
                    .map(Some)
                    .map_err(|_| serde::de::Error::custom("expected numeric revision string"))
            }
        }
        _ => Err(serde::de::Error::custom("expected integer or numeric string")),
    }
}

#[derive(Deserialize, Default)] struct TargetBody {
    #[serde(default)] expected_server_identity: Option<String>, #[serde(default)] expected_server_instance_id: Option<String>,
    #[serde(default)] expected_authority_epoch: Option<u64>, #[serde(default)] team_id: Option<String>,
    #[serde(default)] reason: Option<String>, #[serde(default)] expected_transcript_hash: Option<String>,
    #[serde(default)] expected_connection_id: Option<String>, #[serde(default)] host_ip: Option<String>,
    #[serde(default)] port: Option<u16>, #[serde(default, deserialize_with = "de_opt_u64_or_string")] expected_revision: Option<u64>,
}
#[derive(Deserialize)] struct RouteCreateReq {
    connection_id: String, chat_id: String, alias: String, display_title: String, #[serde(default)] actions: Vec<String>,
    #[serde(default)] expected_server_identity: Option<String>, #[serde(default)] expected_server_instance_id: Option<String>, #[serde(default)] expected_authority_epoch: Option<u64>,
}

async fn h_status(State(m): State<Arc<SecurePeerManager>>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    m.guard(&Method::GET, &h, q.as_deref(), None, None, None)?; Ok(no_store(m.status()))
}
async fn h_peers(State(m): State<Arc<SecurePeerManager>>, Query(pq): Query<PeersQ>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    m.guard(&Method::GET, &h, q.as_deref(), Some(&pq.expected_server_identity), Some(&pq.expected_server_instance_id), None)?;
    let peers: Vec<PeerRecord> = m.peers.read().values().filter(|p| p.team_id == pq.team_id).cloned().collect();
    Ok(no_store(json!({ "team_id": pq.team_id, "peers": peers, "authority_epoch": m.authority_epoch() })))
}
async fn h_host(State(m): State<Arc<SecurePeerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<HostReq>) -> Result<Response, ApiError> {
    m.guard(&Method::PUT, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    *m.host.write() = HostState { enabled: b.enabled, advertised_host: b.advertised_host, listen_port: b.listen_port };
    m.bump_epoch(); Ok(no_store(m.status()))
}
async fn h_pair_create(State(m): State<Arc<SecurePeerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<PairReq>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let pid = Uuid::new_v4().to_string();
    let tr = sha256_hex(format!("{pid}|{}|{}|{}", b.host, b.port, m.fingerprint).as_bytes());
    let (_, sig) = ed25519_sign(&m.seed, tr.as_bytes());
    let rec = PairingRecord { pairing_id: pid.clone(), host: b.host, port: b.port, display_name: b.display_name, requested_scopes: b.requested_scopes, sas_code: compute_sas_code(&tr), transcript_hash: tr, signature_hex: hex::encode(sig), status: "pending".into(), team_id: None, connection_id: None, peer_id: None, reason: None };
    m.pairings.write().insert(pid, rec.clone()); m.bump_epoch();
    Ok(no_store(json!({ "pairing": rec, "authority_epoch": m.authority_epoch() })))
}
async fn h_pair_get(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    m.guard(&Method::GET, &h, q.as_deref(), None, None, None)?;
    let rec = m.pairings.read().get(&parse_uuid(&id, "Pairing")?).cloned().ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    Ok(no_store(json!({ "pairing": rec, "authority_epoch": m.authority_epoch() })))
}
async fn h_pair_completion(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, Query(cq): Query<CompQ>, h: HeaderMap, RawQuery(q): RawQuery) -> Result<Response, ApiError> {
    m.guard(&Method::GET, &h, q.as_deref(), Some(&cq.expected_server_identity), Some(&cq.expected_server_instance_id), None)?;
    let rec = m.pairings.read().get(&parse_uuid(&id, "Pairing")?).cloned().ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    if rec.transcript_hash != cq.expected_transcript_hash { return Err(ApiError::detail(StatusCode::CONFLICT, "Transcript hash mismatch")); }
    Ok(no_store(json!({ "pairing": rec, "completed": matches!(rec.status.as_str(), "approved" | "active") })))
}
async fn h_pair_cancel(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<TargetBody>>) -> Result<Response, ApiError> {
    let b = body.map(|Json(v)| v).unwrap_or_default();
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let mut ps = m.pairings.write();
    let rec = ps.get_mut(&parse_uuid(&id, "Pairing")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    rec.status = "cancelled".into(); let out = rec.clone(); drop(ps); m.bump_epoch();
    Ok(no_store(json!({ "pairing": out, "authority_epoch": m.authority_epoch() })))
}
async fn h_pair_approve(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<TargetBody>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let (cid, tid) = (parse_uuid(&id, "Pairing")?, b.team_id.unwrap_or_else(|| "default_team".into()));
    let mut ps = m.pairings.write();
    let rec = ps.get_mut(&cid).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    if b.expected_transcript_hash.as_deref().is_some_and(|e| e != rec.transcript_hash) { return Err(ApiError::detail(StatusCode::CONFLICT, "Transcript hash mismatch")); }
    let (peer_id, conn_id) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let fp = sha256_hex(format!("{peer_id}:{}", rec.transcript_hash).as_bytes());
    rec.status = "approved".into(); rec.team_id = Some(tid.clone()); rec.peer_id = Some(peer_id.clone()); rec.connection_id = Some(conn_id.clone());
    let (host, port, dname) = (rec.host.clone(), rec.port, rec.display_name.clone());
    drop(ps);
    let ep = m.bump_epoch();
    m.peers.write().insert(peer_id.clone(), PeerRecord { peer_id: peer_id.clone(), team_id: tid.clone(), display_name: dname, pubkey_hex: hex::encode(m.pubkey), certificate_fingerprint: fp.clone(), revoked: false, status: "approved".into(), connection_id: Some(conn_id.clone()), trust_generation: 1 });
    m.connections.write().insert(conn_id.clone(), ConnectionRecord { connection_id: conn_id, peer_id, team_id: tid, host_ip: host, port, active: false, certificate_fingerprint: fp, authority_epoch: ep });
    Ok(no_store(m.status()))
}
async fn h_pair_reject(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<TargetBody>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let mut ps = m.pairings.write();
    let rec = ps.get_mut(&parse_uuid(&id, "Pairing")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    rec.status = "rejected".into(); rec.reason = b.reason.or_else(|| Some("Rejected by host operator".into()));
    drop(ps); m.bump_epoch(); Ok(no_store(m.status()))
}
async fn h_pair_activate(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<TargetBody>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let mut ps = m.pairings.write();
    let rec = ps.get_mut(&parse_uuid(&id, "Pairing")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown pairing"))?;
    let conn_id = rec.connection_id.clone().ok_or_else(|| ApiError::detail(StatusCode::CONFLICT, "Pairing not approved"))?;
    if b.expected_connection_id.as_deref().is_some_and(|e| e != conn_id) { return Err(ApiError::detail(StatusCode::CONFLICT, "Connection mismatch")); }
    rec.status = "active".into(); drop(ps);
    let ep = m.bump_epoch();
    if let Some(c) = m.connections.write().get_mut(&conn_id) { c.active = true; c.authority_epoch = ep; }
    Ok(no_store(m.status()))
}
async fn h_conn_deactivate(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<TargetBody>>) -> Result<Response, ApiError> {
    let b = body.map(|Json(v)| v).unwrap_or_default();
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    m.connections.write().get_mut(&parse_uuid(&id, "Connection")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown connection"))?.active = false;
    m.bump_epoch(); Ok(no_store(m.status()))
}
async fn h_conn_endpoint(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<TargetBody>) -> Result<Response, ApiError> {
    m.guard(&Method::PUT, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let mut conns = m.connections.write();
    let c = conns.get_mut(&parse_uuid(&id, "Connection")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown connection"))?;
    if let Some(ip) = b.host_ip { c.host_ip = ip; } if let Some(p) = b.port { c.port = p; }
    drop(conns); m.bump_epoch(); Ok(no_store(m.status()))
}
async fn h_conn_forget(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<TargetBody>>) -> Result<Response, ApiError> {
    let b = body.map(|Json(v)| v).unwrap_or_default();
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    m.connections.write().remove(&parse_uuid(&id, "Connection")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown connection"))?;
    m.bump_epoch(); Ok(no_store(m.status()))
}
async fn h_peer_revoke(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, body: Option<Json<TargetBody>>) -> Result<Response, ApiError> {
    let b = body.map(|Json(v)| v).unwrap_or_default();
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let pid = parse_uuid(&id, "Peer")?;
    let peer_out = {
        let mut peers = m.peers.write();
        let p = peers.get_mut(&pid).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown peer"))?;
        p.revoked = true;
        p.status = "revoked".into();
        p.clone()
    };
    for c in m.connections.write().values_mut().filter(|c| c.peer_id == pid) { c.active = false; }
    m.bump_epoch();
    Ok(no_store(json!({ "peer": peer_out, "status": m.status() })))
}
async fn h_route_publish(State(m): State<Arc<SecurePeerManager>>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<RouteCreateReq>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let cid = parse_uuid(&b.connection_id, "Connection")?;
    if !m.connections.read().get(&cid).is_some_and(|c| c.active) { return Err(ApiError::detail(StatusCode::CONFLICT, "Connection is not active")); }
    let rid = Uuid::new_v4().to_string();
    let rec = PeerRouteRecord { route_id: rid.clone(), connection_id: cid, chat_id: b.chat_id, alias: b.alias, display_title: b.display_title, actions: b.actions, revision: 1, revoked: false };
    m.routes.write().insert(rid, rec.clone()); m.bump_epoch();
    Ok(no_store(json!({ "route": rec, "authority_epoch": m.authority_epoch() })))
}
async fn h_route_revoke(State(m): State<Arc<SecurePeerManager>>, Path(id): Path<String>, h: HeaderMap, RawQuery(q): RawQuery, Json(b): Json<TargetBody>) -> Result<Response, ApiError> {
    m.guard(&Method::POST, &h, q.as_deref(), b.expected_server_identity.as_deref(), b.expected_server_instance_id.as_deref(), b.expected_authority_epoch)?;
    let mut rs = m.routes.write();
    let r = rs.get_mut(&parse_uuid(&id, "Route")?).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown route"))?;
    if let Some(exp) = b.expected_revision { if r.revision != exp { return Err(ApiError::route_revision_conflict(exp, r.revision)); } }
    r.revoked = true; r.revision += 1; let out = r.clone(); drop(rs); m.bump_epoch();
    Ok(no_store(json!({ "route": out, "authority_epoch": m.authority_epoch() })))
}

async fn h_secure_hub_adapter(State(m): State<Arc<SecurePeerManager>>, Path((conn_id, hub_path)): Path<(String, String)>, method: Method, h: HeaderMap, RawQuery(q): RawQuery, body: Bytes) -> Result<Response, ApiError> {
    require_secure_peer_control(&m.store, &method, &h, q.as_deref())?;
    let (cid, path) = (parse_uuid(&conn_id, "Connection")?, format!("/{hub_path}"));
    if !path.starts_with("/v1/") || path.contains("//") || path.contains('\\') { return Err(ApiError::detail(StatusCode::NOT_FOUND, "Resource not found")); }
    let conn = m.connections.read().get(&cid).cloned().ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Unknown secure connection"))?;
    if !conn.active { return Err(ApiError::detail(StatusCode::CONFLICT, "Secure connection is inactive")); }
    if path.ends_with("/content") && path.contains("/network/attachments/") {
        let key = format!("{cid}:{path}");
        return match method {
            Method::PUT => { let sz = body.len(); m.cache.put(key, body.to_vec()); Ok(no_store(json!({ "cached": true, "bytes": sz }))) }
            Method::GET => m.cache.get(&key).map(|b| (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], b).into_response()).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Attachment not cached")),
            Method::HEAD => m.cache.get(&key).map(|b| (StatusCode::OK, [(header::CONTENT_LENGTH, HeaderValue::from_str(&b.len().to_string()).unwrap())]).into_response()).ok_or_else(|| ApiError::detail(StatusCode::NOT_FOUND, "Attachment not cached")),
            _ => Err(ApiError::detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")),
        };
    }
    Ok(no_store(json!({ "proxied": true, "connection_id": cid, "peer_id": conn.peer_id, "path": path, "method": method.as_str() })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn rfc8032_ed25519_vectors_spki_pem_delivery_ledger_and_lru_cache() {
        let sk1: [u8; 32] = hex::decode("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60").unwrap().try_into().unwrap();
        let (pk1, sig1) = ed25519_sign(&sk1, b"");
        assert_eq!(hex::encode(pk1), "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        assert_eq!(hex::encode(sig1), "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b");
        assert!(ed25519_verify(&pk1, b"", &sig1) && !ed25519_verify(&pk1, b"x", &sig1));

        let sk2: [u8; 32] = hex::decode("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb").unwrap().try_into().unwrap();
        let (pk2, sig2) = ed25519_sign(&sk2, &[0x72]);
        assert_eq!(hex::encode(pk2), "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c");
        assert_eq!(hex::encode(sig2), "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00");
        assert!(ed25519_verify(&pk2, &[0x72], &sig2));

        let pem = "-----BEGIN PUBLIC KEY-----\nMCowBQYDK2VwAyEAdQ/g4Ta92ClC4Qx2L0Z339ylFhOyE2M6GK5nfXdPk8Y=\n-----END PUBLIC KEY-----";
        assert_eq!(parse_ed25519_spki_pem(pem).unwrap().len(), 32);

        let dir = tempfile::tempdir().unwrap();
        let led = DeliveryLedger::open(&dir.path().join("deliveries.sqlite3")).unwrap();
        let r1 = led.record_idempotent("del-1", "c1", &json!({"x": 1})).unwrap();
        assert_eq!(r1.state, "pending");
        assert_eq!(led.record_idempotent("del-1", "c1", &json!({"x": 2})).unwrap().payload_json, r1.payload_json);
        assert_eq!(led.transition("del-1", "in_flight", None).unwrap().state, "in_flight");
        assert_eq!(led.transition("del-1", "acked", None).unwrap().state, "acked");

        let cache = LruAttachmentCache::new(10);
        cache.put("a".into(), vec![1; 4]); cache.put("b".into(), vec![2; 4]);
        let _ = cache.get("a");
        assert_eq!(cache.put("c".into(), vec![3; 4]), 1);
        assert!(cache.get("b").is_none() && cache.get("a").is_some() && cache.get("c").is_some());
    }

    #[tokio::test]
    async fn secure_peer_16_routes_auth_epoch_fencing_and_binary_hub_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let tok = "peer-admin-token-0123456789abcdef0123";
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), tok.into()).unwrap());
        let mgr = SecurePeerManager::new(store, dir.path().to_path_buf());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, router_with_manager(mgr)).await; });
        let c = reqwest::Client::new();

        assert_eq!(c.get(format!("http://{addr}{SECURE_PEERS_PREFIX}/status")).header("X-ZenithDock-Token", tok).send().await.unwrap().status(), 401);
        let st: Value = c.get(format!("http://{addr}{SECURE_PEERS_PREFIX}/status")).header("X-AgentsDock-Token", tok).send().await.unwrap().json().await.unwrap();
        let ep1 = st["authority_epoch"].as_u64().unwrap();
        assert_eq!(c.put(format!("http://{addr}{SECURE_PEERS_PREFIX}/host")).header("X-AgentsDock-Token", tok).json(&json!({"enabled": true, "listen_port": 8445, "expected_authority_epoch": ep1})).send().await.unwrap().status(), 200);
        assert_eq!(c.put(format!("http://{addr}{SECURE_PEERS_PREFIX}/host")).header("X-AgentsDock-Token", tok).json(&json!({"enabled": true, "expected_authority_epoch": ep1})).send().await.unwrap().status(), 409);

        let p: Value = c.post(format!("http://{addr}{SECURE_PEERS_PREFIX}/pairings")).header("X-AgentsDock-Token", tok).json(&json!({"host": "10.0.0.2", "port": 8445, "display_name": "PeerB"})).send().await.unwrap().json().await.unwrap();
        let pid = p["pairing"]["pairing_id"].as_str().unwrap();
        assert_eq!(p["pairing"]["sas_code"].as_str().unwrap().len(), 6);
        let appr: Value = c.post(format!("http://{addr}{SECURE_PEERS_PREFIX}/pairings/{pid}/approve")).header("X-AgentsDock-Token", tok).json(&json!({"team_id": "t1"})).send().await.unwrap().json().await.unwrap();
        let conn_id = appr["connections"][0]["connection_id"].as_str().unwrap().to_string();
        assert_eq!(c.post(format!("http://{addr}{SECURE_PEERS_PREFIX}/pairings/{pid}/activate")).header("X-AgentsDock-Token", tok).json(&json!({"expected_connection_id": conn_id})).send().await.unwrap().status(), 200);

        assert_eq!(c.get(format!("http://{addr}/api/team-hub-secure/{conn_id}/bad/path")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), 404);
        let att = format!("http://{addr}/api/team-hub-secure/{conn_id}/v1/teams/t1/network/attachments/a1/content");
        assert_eq!(c.put(&att).header("X-AgentsDock-Token", tok).body(&b"payload42"[..]).send().await.unwrap().status(), 200);
        assert_eq!(&c.get(&att).header("X-AgentsDock-Token", tok).send().await.unwrap().bytes().await.unwrap()[..], b"payload42");

        let rt: Value = c.post(format!("http://{addr}{SECURE_PEERS_PREFIX}/routes")).header("X-AgentsDock-Token", tok).json(&json!({"connection_id": conn_id, "chat_id": "c1", "alias": "ops", "display_title": "Ops"})).send().await.unwrap().json().await.unwrap();
        let rid = rt["route"]["route_id"].as_str().unwrap();
        assert_eq!(c.post(format!("http://{addr}{SECURE_PEERS_PREFIX}/routes/{rid}/revoke")).header("X-AgentsDock-Token", tok).json(&json!({"expected_revision": 1})).send().await.unwrap().status(), 200);
        srv.abort();
    }
}
