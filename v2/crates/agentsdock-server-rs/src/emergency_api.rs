//! Emergency alert API, durable startup reconciliation, and WebSocket hub (`F-01`).
//!
//! Routes:
//! - `POST /api/sessions/:id/emergency/acknowledge`
//! - `POST /api/agent/sessions/:id/emergency-alerts`
//! - `WS   /api/emergency-alerts/events` (`agentsdock-emergency-v1`)

use crate::agent_authority::{
    peer_addr_from_request, registry_for_store, sha256_hex, AgentAuthorityRegistry,
};
use crate::auth_middleware::{
    constant_time_eq_str, extract_ws_subprotocol_token, select_ws_subprotocol, ApiError,
};
use crate::store::ServerStore;
use crate::surfaces_folders::check_auth;
use crate::ws_close::{
    close_ws_with_handshake, reject_ws_after_upgrade_owned, WS_CLOSE_MISSING_PROTOCOL,
    WS_CLOSE_NORMAL, WS_CLOSE_UNAUTHORIZED,
};
use agentsdock_proto::{Event, Session};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::broadcast;

pub const EMERGENCY_MESSAGE_MAX_CHARS: usize = 500;
pub const EMERGENCY_RAISED_AT_MAX_CHARS: usize = 80;
pub const EMERGENCY_REQUESTS_PER_RUN: usize = 3;
pub const EMERGENCY_ACTIVE_ALERT_LIMIT: usize = 32;
pub const EMERGENCY_WEBSOCKET_PROTOCOL: &str = "agentsdock-emergency-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmergencyAlertRecord {
    pub id: String,
    pub status: String,
    pub severity: String,
    pub message: String,
    pub raised_at: String,
    pub source_run_id: Option<String>,
}

pub fn clean_emergency_message(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(EMERGENCY_MESSAGE_MAX_CHARS * 4));
    for ch in raw.chars().take(EMERGENCY_MESSAGE_MAX_CHARS * 4) {
        if ch.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(EMERGENCY_MESSAGE_MAX_CHARS).collect()
}

pub fn is_valid_emergency_alert_id(id: &str) -> bool {
    let Some(hex_part) = id.strip_prefix("emergency_") else {
        return false;
    };
    hex_part.len() == 32 && hex_part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_valid_request_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub fn deterministic_emergency_alert_id(
    server_identity: &str,
    session_id: &str,
    source_run_id: &str,
    request_id: &str,
) -> String {
    let preimage = format!("{server_identity}\0{session_id}\0{source_run_id}\0{request_id}");
    let digest = sha256_hex(preimage.as_bytes());
    format!("emergency_{}", &digest[..32])
}

pub fn emergency_request_digest(message: &str) -> String {
    let canonical = serde_json::to_string(&json!({ "message": message })).unwrap_or_default();
    sha256_hex(canonical.as_bytes())
}

pub fn normalize_emergency_alert(val: &Value) -> Option<EmergencyAlertRecord> {
    let obj = val.as_object()?;
    let id = obj.get("id")?.as_str()?.trim().to_string();
    let msg = clean_emergency_message(obj.get("message")?.as_str()?);
    let raised_at: String = obj
        .get("raised_at")?
        .as_str()?
        .trim()
        .chars()
        .take(EMERGENCY_RAISED_AT_MAX_CHARS)
        .collect();
    if !is_valid_emergency_alert_id(&id) || msg.is_empty() || raised_at.is_empty() {
        return None;
    }
    let source_run_id = obj
        .get("source_run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(160).collect());
    Some(EmergencyAlertRecord {
        id,
        status: "active".into(),
        severity: "critical".into(),
        message: msg,
        raised_at,
        source_run_id,
    })
}

const EMERGENCY_EVENT_TYPES: &[&str] = &[
    "emergency_alert_raised",
    "emergency_alert_acknowledged",
];

fn reduce_emergency_events(events: &[Event]) -> Vec<EmergencyAlertRecord> {
    let mut order: Vec<String> = Vec::new();
    let mut by_id: HashMap<String, EmergencyAlertRecord> = HashMap::new();
    for ev in events {
        match ev.event_type.as_str() {
            "emergency_alert_raised" => {
                if let Some(alert) = ev.extra.get("emergency_alert").and_then(normalize_emergency_alert) {
                    if !by_id.contains_key(&alert.id) {
                        order.push(alert.id.clone());
                    }
                    by_id.insert(alert.id.clone(), alert);
                }
            }
            "emergency_alert_acknowledged" => {
                if let Some(aid) = ev.extra.get("emergency_alert_id").and_then(Value::as_str) {
                    by_id.remove(aid.trim());
                }
            }
            _ => {}
        }
    }
    order.into_iter().filter_map(|id| by_id.remove(&id)).collect()
}

/// Replay durable emergency events for a session using the indexed event-type query and return
/// its active (unacknowledged) alerts in chronological order.
pub fn reconcile_session_emergency_alerts(store: &ServerStore, session_id: &str) -> Vec<EmergencyAlertRecord> {
    let Ok(events) = store.load_session_events_by_types(session_id, EMERGENCY_EVENT_TYPES) else {
        return Vec::new();
    };
    reduce_emergency_events(&events)
}

/// Reconcile active emergency alerts across all persisted sessions on startup in a single
/// indexed SQLite scan over `emergency_alert_*` rows (never loading unrelated session history).
pub fn reconcile_emergency_alerts_on_startup(
    store: &ServerStore,
) -> HashMap<String, Vec<EmergencyAlertRecord>> {
    let Ok(events) = store.load_events_by_types(EMERGENCY_EVENT_TYPES) else {
        return HashMap::new();
    };
    let mut grouped: HashMap<String, Vec<Event>> = HashMap::new();
    for ev in events {
        if !ev.session_id.is_empty() {
            grouped.entry(ev.session_id.clone()).or_default().push(ev);
        }
    }
    let mut active = HashMap::new();
    for (sid, evs) in grouped {
        let alerts = reduce_emergency_events(&evs);
        if !alerts.is_empty() {
            active.insert(sid, alerts);
        }
    }
    active
}

/// Return the durable count of unacknowledged emergency alerts for one session.
pub fn unacknowledged_emergency_count(store: &ServerStore, session_id: &str) -> usize {
    reconcile_session_emergency_alerts(store, session_id).len()
}

pub struct EmergencyAlertHub {
    store: Arc<ServerStore>,
    registry: Arc<AgentAuthorityRegistry>,
    active_by_session: RwLock<HashMap<String, Vec<EmergencyAlertRecord>>>,
    tx: broadcast::Sender<Value>,
}

impl EmergencyAlertHub {
    pub fn new(store: Arc<ServerStore>, registry: Arc<AgentAuthorityRegistry>) -> Arc<Self> {
        let reconciled = reconcile_emergency_alerts_on_startup(&store);
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            store,
            registry,
            active_by_session: RwLock::new(reconciled),
            tx,
        })
    }

    pub fn from_store(store: Arc<ServerStore>) -> Arc<Self> {
        let registry = registry_for_store(&store);
        Self::new(store, registry)
    }

    /// Creates a hub without blocking startup on a full cross-session event scan.
    /// Cache misses still fall back to `reconcile_session_emergency_alerts`, and
    /// background startup reconciliation populates `active_by_session` via `apply_reconciled`.
    pub fn from_store_deferred(store: Arc<ServerStore>) -> Arc<Self> {
        let registry = registry_for_store(&store);
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            store,
            registry,
            active_by_session: RwLock::new(HashMap::new()),
            tx,
        })
    }

    pub fn apply_reconciled(&self, fresh: HashMap<String, Vec<EmergencyAlertRecord>>) {
        *self.active_by_session.write() = fresh;
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.tx.subscribe()
    }

    pub fn reconcile_on_startup(&self) -> usize {
        let fresh = reconcile_emergency_alerts_on_startup(&self.store);
        let total: usize = fresh.values().map(Vec::len).sum();
        *self.active_by_session.write() = fresh;
        total
    }

    pub fn session_alerts(&self, session_id: &str) -> Vec<EmergencyAlertRecord> {
        if let Some(list) = self.active_by_session.read().get(session_id) {
            return list.clone();
        }
        reconcile_session_emergency_alerts(&self.store, session_id)
    }

    pub fn total_unacknowledged(&self) -> usize {
        self.active_by_session.read().values().map(Vec::len).sum()
    }

    pub fn public_emergency_session(&self, sess: &Session) -> Value {
        let alerts = self.session_alerts(&sess.id);
        let latest = alerts.last().cloned();
        let mut val = serde_json::to_value(sess).unwrap_or_else(|_| json!({ "id": sess.id }));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("emergency_alert".into(), serde_json::to_value(&latest).unwrap_or(Value::Null));
            obj.insert("emergency_alerts".into(), serde_json::to_value(&alerts).unwrap_or_else(|_| json!([])));
            obj.insert("unacknowledged_emergency_count".into(), json!(alerts.len()));
        }
        val
    }

    pub fn snapshot_payload(&self) -> Value {
        let mut sessions_out = Vec::new();
        let mut total = 0usize;
        if let Ok(sessions) = self.store.list_sessions() {
            for sess in sessions {
                let alerts = self.session_alerts(&sess.id);
                if !alerts.is_empty() {
                    total += alerts.len();
                    sessions_out.push(self.public_emergency_session(&sess));
                }
            }
        }
        json!({
            "type": "emergency_snapshot",
            "server_identity": self.store.server_identity(),
            "sessions": sessions_out,
            "unacknowledged_emergency_count": total,
        })
    }

    pub fn broadcast_changed(&self, sess: &Session) {
        let pkt = json!({
            "type": "emergency_changed",
            "server_identity": self.store.server_identity(),
            "session": self.public_emergency_session(sess),
            "unacknowledged_emergency_count": self.total_unacknowledged(),
        });
        let _ = self.tx.send(pkt);
    }

    pub fn broadcast_removed(&self, session_id: &str) {
        self.active_by_session.write().remove(session_id);
        let pkt = json!({
            "type": "emergency_removed",
            "server_identity": self.store.server_identity(),
            "session_id": session_id,
            "unacknowledged_emergency_count": self.total_unacknowledged(),
        });
        let _ = self.tx.send(pkt);
    }

    fn apply_raised(&self, session_id: &str, alert: EmergencyAlertRecord) {
        let mut guard = self.active_by_session.write();
        let entry = guard.entry(session_id.to_string()).or_default();
        if !entry.iter().any(|a| a.id == alert.id) {
            entry.push(alert);
        }
    }

    fn apply_acknowledged(&self, session_id: &str, alert_id: &str) {
        let mut guard = self.active_by_session.write();
        if let Some(list) = guard.get_mut(session_id) {
            list.retain(|a| a.id != alert_id);
            if list.is_empty() {
                guard.remove(session_id);
            }
        }
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let hub = EmergencyAlertHub::from_store(store);
    router_with_hub(hub)
}

pub fn router_with_hub(hub: Arc<EmergencyAlertHub>) -> Router {
    Router::new()
        .route("/api/sessions/:id/emergency/acknowledge", post(acknowledge_emergency_handler))
        .route("/api/agent/sessions/:id/emergency-alerts", post(raise_emergency_alert_handler))
        .route("/api/emergency-alerts/events", get(emergency_alerts_ws_handler))
        .with_state(hub)
}

#[derive(Debug, Deserialize)]
struct AcknowledgeEmergencyBody {
    expected_alert_id: String,
}

#[derive(Debug, Deserialize)]
struct RaiseEmergencyBody {
    request_id: String,
    message: String,
}

#[derive(Debug, Deserialize, Default)]
struct WsTokenQuery {
    token: Option<String>,
}

async fn acknowledge_emergency_handler(State(hub): State<Arc<EmergencyAlertHub>>, Path(session_id): Path<String>, headers: HeaderMap, Json(body): Json<AcknowledgeEmergencyBody>) -> Response {
    if let Err(resp) = check_auth(&hub.store, &headers) { return resp; }
    let alert_id = body.expected_alert_id.trim().to_string();
    if !is_valid_emergency_alert_id(&alert_id) { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "expected_alert_id is invalid").into_response(); }
    let sess = match hub.store.get_session(&session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return ApiError::detail(StatusCode::NOT_FOUND, "session not found").into_response(),
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let events = hub.store.load_session_events_by_types(&session_id, EMERGENCY_EVENT_TYPES).unwrap_or_default();
    if events.iter().any(|ev| ev.event_type == "emergency_alert_acknowledged" && ev.extra.get("emergency_alert_id").and_then(Value::as_str) == Some(alert_id.as_str())) {
        hub.apply_acknowledged(&session_id, &alert_id);
        return (StatusCode::OK, Json(json!({ "session": hub.public_emergency_session(&sess), "acknowledged": false }))).into_response();
    }
    if !hub.session_alerts(&session_id).iter().any(|a| a.id == alert_id) {
        return ApiError::detail(StatusCode::CONFLICT, "that emergency alert is no longer active").into_response();
    }
    let extra = BTreeMap::from([("emergency_alert_id".into(), json!(alert_id))]);
    let ev = Event { event_type: "emergency_alert_acknowledged".into(), message: Some("Emergency acknowledged by the user.".into()), extra, ..Default::default() };
    if let Err(e) = hub.store.append_event(&session_id, ev, 32 * 1024) { return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(); }
    hub.apply_acknowledged(&session_id, &alert_id);
    let refreshed = hub.store.get_session(&session_id).ok().flatten().unwrap_or(sess);
    hub.broadcast_changed(&refreshed);
    (StatusCode::OK, Json(json!({ "session": hub.public_emergency_session(&refreshed), "acknowledged": true }))).into_response()
}

async fn raise_emergency_alert_handler(State(hub): State<Arc<EmergencyAlertHub>>, Path(session_id): Path<String>, req: Request) -> Response {
    let (peer, headers) = (peer_addr_from_request(&req), req.headers().clone());
    if let Err(e) = hub.registry.authorize(peer, &headers, crate::agent_authority::AgentScope::Emergency, Some(&session_id)) { return e.into_response(); }
    let bytes = match axum::body::to_bytes(req.into_body(), 256 * 1024).await { Ok(b) => b, Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "invalid request body").into_response() };
    let body: RaiseEmergencyBody = match serde_json::from_slice(&bytes) { Ok(b) => b, Err(e) => return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, format!("invalid payload: {e}")).into_response() };
    if !is_valid_request_id(body.request_id.trim()) { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "request_id is invalid").into_response(); }
    let request_id = body.request_id.trim().to_string();
    let message = clean_emergency_message(&body.message);
    if message.is_empty() { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "emergency message is empty").into_response(); }
    if body.message.trim().chars().count() > EMERGENCY_MESSAGE_MAX_CHARS { return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "emergency message exceeds 500 characters").into_response(); }
    let sess = match hub.store.get_session(&session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return ApiError::detail(StatusCode::NOT_FOUND, "session not found").into_response(),
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    if sess.archived { return ApiError::detail(StatusCode::CONFLICT, "an archived chat cannot raise an emergency alert").into_response(); }
    let request_digest = emergency_request_digest(&message);
    let cap = match hub.registry.reserve_emergency_request(peer, &headers, &session_id, &request_id, &request_digest, EMERGENCY_REQUESTS_PER_RUN) { Ok(c) => c, Err(e) => return e.into_response() };
    let alert_id = deterministic_emergency_alert_id(hub.store.server_identity(), &session_id, &cap.run_id, &request_id);
    let events = hub.store.load_session_events_by_types(&session_id, EMERGENCY_EVENT_TYPES).unwrap_or_default();
    if let Some(existing) = events.iter().rev().find(|ev| {
        ev.event_type == "emergency_alert_raised"
            && ev.run_id.as_deref() == Some(cap.run_id.as_str())
            && (ev.extra.get("emergency_request_id").and_then(Value::as_str) == Some(request_id.as_str())
                || ev.extra.get("emergency_alert_id").and_then(Value::as_str) == Some(alert_id.as_str())
                || ev.extra.get("emergency_alert").and_then(|a| a.get("id")).and_then(Value::as_str) == Some(alert_id.as_str()))
    }) {
        let existing_digest = existing
            .extra
            .get("emergency_request_digest")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| {
                existing
                    .extra
                    .get("emergency_alert")
                    .and_then(normalize_emergency_alert)
                    .map(|a| emergency_request_digest(&a.message))
            });
        if existing_digest.as_deref() != Some(request_digest.as_str()) {
            return ApiError::detail(StatusCode::CONFLICT, "emergency request receipt does not match this live turn").into_response();
        }
        let alert = existing.extra.get("emergency_alert").and_then(normalize_emergency_alert);
        return (StatusCode::OK, Json(json!({ "ok": true, "chat_id": session_id, "alert": alert, "event_id": existing.id, "event_seq": existing.seq, "duplicate": true, "unacknowledged_emergency_count": hub.session_alerts(&session_id).len() }))).into_response();
    }
    if hub.session_alerts(&session_id).len() >= EMERGENCY_ACTIVE_ALERT_LIMIT {
        return ApiError::detail(StatusCode::TOO_MANY_REQUESTS, "acknowledge an existing emergency before raising another").into_response();
    }
    let raised_at: String = Utc::now().to_rfc3339().chars().take(EMERGENCY_RAISED_AT_MAX_CHARS).collect();
    let alert = EmergencyAlertRecord { id: alert_id.clone(), status: "active".into(), severity: "critical".into(), message: message.clone(), raised_at, source_run_id: Some(cap.run_id.clone()) };
    let extra = BTreeMap::from([
        ("emergency_alert".into(), serde_json::to_value(&alert).unwrap_or(Value::Null)),
        ("emergency_alert_id".into(), json!(alert_id)), ("emergency_request_id".into(), json!(request_id)), ("emergency_request_digest".into(), json!(request_digest)),
    ]);
    let ev = Event { event_type: "emergency_alert_raised".into(), run_id: Some(cap.run_id.clone()), message: Some(message), extra, ..Default::default() };
    let committed = match hub.store.append_event(&session_id, ev, 32 * 1024) { Ok(c) => c, Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response() };
    hub.apply_raised(&session_id, alert.clone());
    let refreshed = hub.store.get_session(&session_id).ok().flatten().unwrap_or(sess);
    hub.broadcast_changed(&refreshed);
    (StatusCode::OK, Json(json!({ "ok": true, "chat_id": session_id, "alert": alert, "event_id": committed.id, "event_seq": committed.seq, "duplicate": false, "unacknowledged_emergency_count": hub.session_alerts(&session_id).len() }))).into_response()
}

fn ws_is_authorized(store: &ServerStore, headers: &HeaderMap, query: &WsTokenQuery) -> bool {
    if !store.has_auth_token() {
        return true;
    }
    if check_auth(store, headers).is_ok() {
        return true;
    }
    if let Some((_, tok)) = extract_ws_subprotocol_token(headers) {
        if store.authorize_token(Some(&tok)) {
            return true;
        }
    }
    if let Some(qtok) = query.token.as_deref() {
        if store.authorize_token(Some(qtok)) && !qtok.is_empty() {
            return constant_time_eq_str(qtok, qtok);
        }
    }
    false
}

fn has_requested_protocol(headers: &HeaderMap, expected: &str) -> bool {
    headers.get_all("sec-websocket-protocol").iter().any(|v| {
        v.to_str().is_ok_and(|raw| raw.split(',').map(str::trim).any(|p| p == expected))
    })
}

async fn emergency_alerts_ws_handler(State(hub): State<Arc<EmergencyAlertHub>>, headers: HeaderMap, Query(query): Query<WsTokenQuery>, ws: WebSocketUpgrade) -> Response {
    let selected = select_ws_subprotocol(&headers, Some(EMERGENCY_WEBSOCKET_PROTOCOL), None);
    if !ws_is_authorized(&hub.store, &headers, &query) {
        return reject_ws_after_upgrade_owned(ws, WS_CLOSE_UNAUTHORIZED, "unauthorized".into(), selected);
    }
    if !has_requested_protocol(&headers, EMERGENCY_WEBSOCKET_PROTOCOL) {
        return reject_ws_after_upgrade_owned(ws, WS_CLOSE_MISSING_PROTOCOL, "missing required subprotocol agentsdock-emergency-v1".into(), selected);
    }
    ws.protocols([EMERGENCY_WEBSOCKET_PROTOCOL]).on_upgrade(move |socket| serve_emergency_ws(socket, hub))
}

async fn serve_emergency_ws(mut socket: WebSocket, hub: Arc<EmergencyAlertHub>) {
    let mut rx = hub.subscribe();
    if socket.send(Message::Text(hub.snapshot_payload().to_string())).await.is_err() { return; }
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(pkt) => if socket.send(Message::Text(pkt.to_string())).await.is_err() { break; },
                Err(broadcast::error::RecvError::Lagged(_)) => if socket.send(Message::Text(hub.snapshot_payload().to_string())).await.is_err() { break; },
                Err(broadcast::error::RecvError::Closed) => break,
            },
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Close(_))) | None => { close_ws_with_handshake(socket, WS_CLOSE_NORMAL, "bye").await; return; }
                Some(Ok(Message::Ping(p))) => if socket.send(Message::Pong(p)).await.is_err() { break; },
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_authority::{AgentScope, MintCapabilityRequest, PROVIDER_CAPABILITY_HEADER};
    use agentsdock_proto::Backend;
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn make_store(tmp: &TempDir) -> Arc<ServerStore> {
        let db = tmp.path().join("emg.sqlite3");
        Arc::new(ServerStore::open(db.to_str().unwrap(), "emg".into(), "secret-token".into()).unwrap())
    }

    async fn ws_upgrade_raw(addr: SocketAddr, path: &str, headers_extra: &str) -> (TcpStream, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{headers_extra}\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = s.read(&mut b).await.unwrap();
            assert!(n > 0);
            buf.push(b[0]);
        }
        (s, String::from_utf8(buf).unwrap())
    }

    async fn read_ws_frame(s: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        s.read_exact(&mut hdr).await.unwrap();
        let opcode = hdr[0] & 0x0f;
        let len_code = hdr[1] & 0x7f;
        let len = match len_code {
            126 => {
                let mut ext = [0u8; 2];
                s.read_exact(&mut ext).await.unwrap();
                u16::from_be_bytes(ext) as usize
            }
            127 => {
                let mut ext = [0u8; 8];
                s.read_exact(&mut ext).await.unwrap();
                u64::from_be_bytes(ext) as usize
            }
            n => n as usize,
        };
        let mut payload = vec![0u8; len];
        s.read_exact(&mut payload).await.unwrap();
        (opcode, payload)
    }

    #[tokio::test]
    async fn raise_acknowledge_caps_reconcile_and_conflicts() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let sess = store.create_session(Some("sess_emg".into()), "Emg".into(), Backend::Claude, None, None, None, None).unwrap();
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let minted = reg.mint(MintCapabilityRequest::new(&sess.id, "run_emg1", [AgentScope::Emergency])).unwrap();
        let hub = EmergencyAlertHub::new(store.clone(), reg.clone());

        let app = router_with_hub(hub.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });

        let client = reqwest::Client::new();
        let raise_url = format!("http://{addr}/api/agent/sessions/{}/emergency-alerts", sess.id);
        let ack_url = format!("http://{addr}/api/sessions/{}/emergency/acknowledge", sess.id);

        // Raise 1st alert
        let r1 = client.post(&raise_url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"request_id": "req_00000001", "message": "Disk full\n\ton host"}))
            .send().await.unwrap();
        assert_eq!(r1.status(), StatusCode::OK);
        let b1: Value = r1.json().await.unwrap();
        let aid1 = b1["alert"]["id"].as_str().unwrap().to_string();
        assert!(is_valid_emergency_alert_id(&aid1));
        assert_eq!(b1["alert"]["status"], "active");
        assert_eq!(b1["alert"]["severity"], "critical");
        assert_eq!(b1["alert"]["message"], "Disk full on host");
        assert_eq!(b1["duplicate"], false);
        assert_eq!(unacknowledged_emergency_count(&store, &sess.id), 1);

        // Replay same request_id + message -> duplicate: true
        let r1_dup = client.post(&raise_url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"request_id": "req_00000001", "message": "Disk full on host"}))
            .send().await.unwrap();
        assert_eq!(r1_dup.status(), StatusCode::OK);
        assert_eq!(r1_dup.json::<Value>().await.unwrap()["duplicate"], true);

        // Reuse request_id with different message -> 409
        let r_conf = client.post(&raise_url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"request_id": "req_00000001", "message": "Different"}))
            .send().await.unwrap();
        assert_eq!(r_conf.status(), StatusCode::CONFLICT);

        // 2nd & 3rd succeed; 4th hits per-run cap of 3 -> 429
        for req_id in ["req_00000002", "req_00000003"] {
            let r = client.post(&raise_url)
                .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
                .json(&json!({"request_id": req_id, "message": format!("Alert {req_id}")}))
                .send().await.unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        let r4 = client.post(&raise_url)
            .header(PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&json!({"request_id": "req_00000004", "message": "Over cap"}))
            .send().await.unwrap();
        assert_eq!(r4.status(), StatusCode::TOO_MANY_REQUESTS);

        // Acknowledge wrong alert ID -> 409
        let wrong_ack = client.post(&ack_url)
            .header("x-agentsdock-token", "secret-token")
            .json(&json!({"expected_alert_id": "emergency_00000000000000000000000000000000"}))
            .send().await.unwrap();
        assert_eq!(wrong_ack.status(), StatusCode::CONFLICT);

        // Acknowledge real alert ID -> 200 acknowledged: true
        let ok_ack = client.post(&ack_url)
            .header("x-agentsdock-token", "secret-token")
            .json(&json!({"expected_alert_id": aid1}))
            .send().await.unwrap();
        assert_eq!(ok_ack.status(), StatusCode::OK);
        assert_eq!(ok_ack.json::<Value>().await.unwrap()["acknowledged"], true);

        // Startup reconciliation reflects remaining 2 alerts durably
        let reconciled = reconcile_emergency_alerts_on_startup(&store);
        assert_eq!(reconciled.get(&sess.id).map(Vec::len), Some(2));

        srv.abort();
    }

    #[tokio::test]
    async fn ws_enforces_4401_4406_and_streams_snapshot_changed_removed() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let sess = store.create_session(Some("sess_ws".into()), "WS".into(), Backend::Claude, None, None, None, None).unwrap();
        let reg = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let hub = EmergencyAlertHub::new(store.clone(), reg);

        let app = router_with_hub(hub.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 4401 on unauthorized
        let (mut s1, h1) = ws_upgrade_raw(addr, "/api/emergency-alerts/events", "Sec-WebSocket-Protocol: agentsdock-emergency-v1\r\n").await;
        assert!(h1.starts_with("HTTP/1.1 101"));
        let (op1, p1) = read_ws_frame(&mut s1).await;
        assert_eq!(op1, 0x8);
        assert_eq!(u16::from_be_bytes([p1[0], p1[1]]), 4401);

        // 4406 on missing subprotocol
        let (mut s2, h2) = ws_upgrade_raw(addr, "/api/emergency-alerts/events", "X-AgentsDock-Token: secret-token\r\n").await;
        assert!(h2.starts_with("HTTP/1.1 101"));
        let (op2, p2) = read_ws_frame(&mut s2).await;
        assert_eq!(op2, 0x8);
        assert_eq!(u16::from_be_bytes([p2[0], p2[1]]), 4406);

        // Valid upgrade receives snapshot + live changed + removed tombstones
        let (mut s3, h3) = ws_upgrade_raw(
            addr,
            "/api/emergency-alerts/events",
            "X-AgentsDock-Token: secret-token\r\nSec-WebSocket-Protocol: agentsdock-emergency-v1\r\n",
        ).await;
        assert!(h3.starts_with("HTTP/1.1 101"));
        assert!(h3.to_ascii_lowercase().contains("sec-websocket-protocol: agentsdock-emergency-v1"));
        let (op_snap, snap_bytes) = read_ws_frame(&mut s3).await;
        assert_eq!(op_snap, 0x1);
        let snap: Value = serde_json::from_slice(&snap_bytes).unwrap();
        assert_eq!(snap["type"], "emergency_snapshot");
        assert_eq!(snap["server_identity"], store.server_identity());

        hub.broadcast_changed(&sess);
        let (_, ch_bytes) = read_ws_frame(&mut s3).await;
        assert_eq!(serde_json::from_slice::<Value>(&ch_bytes).unwrap()["type"], "emergency_changed");

        hub.broadcast_removed(&sess.id);
        let (_, rm_bytes) = read_ws_frame(&mut s3).await;
        let rm: Value = serde_json::from_slice(&rm_bytes).unwrap();
        assert_eq!(rm["type"], "emergency_removed");
        assert_eq!(rm["session_id"], sess.id);

        srv.abort();
    }
}
