use crate::store::ServerStore;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use parking_lot::Mutex;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;

pub const PORT_TUNNEL_PROTOCOL: &str = "agentsdock-port-tunnel-v1";
pub const PORT_TUNNEL_FLOW_CONTROL: &str = r#"{"type": "flow_control"}"#;
const TOKEN_PREFIX: &str = "agentsdock-token.";
const MIN_CHAT_PORT: u16 = 1024;
const SSH_PORT: u16 = 22;
const MAX_GLOBAL_DEFAULT: usize = 256;
const MAX_PER_SESSION_DEFAULT: usize = 64;
const MAX_CLIENT_FRAME_BYTES: usize = 1024 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const FLOW_CHUNK_BYTES: usize = 64 * 1024;
const FLOW_WINDOW_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const ERROR_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const NORMAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

pub const CLOSE_INVALID_REQUEST: u16 = 4400;
pub const CLOSE_UNAUTHORIZED: u16 = 4401;
pub const CLOSE_NOT_FOUND: u16 = 4404;
pub const CLOSE_PROTOCOL_REQUIRED: u16 = 4406;
pub const CLOSE_ARCHIVED: u16 = 4409;
pub const CLOSE_LIMIT: u16 = 4429;
pub const CLOSE_UNREACHABLE: u16 = 4502;
pub const CLOSE_SHUTDOWN: u16 = 1012;

const BLOCKED_METADATA_HOSTS: &[&str] = &["metadata.google.internal", "metadata.goog", "instance-data"];
const AWS_IPV6_IMDS: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

static NEXT_TUNNEL_ID: AtomicU64 = AtomicU64::new(1);
static REGISTRIES: OnceLock<Mutex<HashMap<String, Arc<TunnelRegistry>>>> = OnceLock::new();

struct TunnelRegistry {
    state: Mutex<RegistryState>,
}

struct RegistryState {
    closed: bool,
    sessions: HashMap<String, HashMap<u64, watch::Sender<Option<(u16, String)>>>>,
}

impl TunnelRegistry {
    fn new() -> Self {
        Self { state: Mutex::new(RegistryState { closed: false, sessions: HashMap::new() }) }
    }

    fn max_global() -> usize {
        std::env::var("AGENTSDOCK_PORT_TUNNEL_MAX_ACTIVE_GLOBAL").ok().and_then(|s| s.parse().ok()).filter(|&n| n >= 1).unwrap_or(MAX_GLOBAL_DEFAULT)
    }
    fn max_per_session() -> usize {
        std::env::var("AGENTSDOCK_PORT_TUNNEL_MAX_ACTIVE_PER_SESSION").ok().and_then(|s| s.parse().ok()).filter(|&n| n >= 1).unwrap_or(MAX_PER_SESSION_DEFAULT).min(Self::max_global())
    }

    fn reserve(self: &Arc<Self>, session_id: &str) -> Result<(SlotGuard, watch::Receiver<Option<(u16, String)>>), &'static str> {
        let mut st = self.state.lock();
        if st.closed { return Err("shutdown"); }
        let total: usize = st.sessions.values().map(HashMap::len).sum();
        if total >= Self::max_global() { return Err("global"); }
        let per = st.sessions.entry(session_id.to_string()).or_default();
        if per.len() >= Self::max_per_session() {
            if per.is_empty() { st.sessions.remove(session_id); }
            return Err("session");
        }
        let tid = NEXT_TUNNEL_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(None);
        per.insert(tid, tx);
        Ok((SlotGuard { registry: self.clone(), session_id: session_id.to_string(), tunnel_id: tid }, rx))
    }

    fn status(&self) -> (usize, usize) {
        let st = self.state.lock();
        let active_connections: usize = st.sessions.values().map(HashMap::len).sum();
        let active_sessions = st.sessions.values().filter(|m| !m.is_empty()).count();
        (active_connections, active_sessions)
    }

    fn retire_session(&self, session_id: &str, code: u16, reason: &str) -> usize {
        let senders: Vec<_> = {
            let st = self.state.lock();
            st.sessions.get(session_id).map(|m| m.values().cloned().collect()).unwrap_or_default()
        };
        let count = senders.len();
        for tx in senders { let _ = tx.send(Some((code, reason.to_string()))); }
        count
    }

    fn retire_all(&self, close_admission: bool) -> usize {
        let senders: Vec<_> = {
            let mut st = self.state.lock();
            if close_admission { st.closed = true; }
            st.sessions.values().flat_map(|m| m.values().cloned()).collect()
        };
        let count = senders.len();
        for tx in senders { let _ = tx.send(Some((CLOSE_SHUTDOWN, "AgentsServer is shutting down".into()))); }
        count
    }
}

pub struct SlotGuard {
    registry: Arc<TunnelRegistry>,
    session_id: String,
    tunnel_id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut st = self.registry.state.lock();
        if let Some(map) = st.sessions.get_mut(&self.session_id) {
            map.remove(&self.tunnel_id);
            if map.is_empty() { st.sessions.remove(&self.session_id); }
        }
    }
}

fn registry_for(server_identity: &str) -> Arc<TunnelRegistry> {
    let map = REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock();
    guard.entry(server_identity.to_string()).or_insert_with(|| Arc::new(TunnelRegistry::new())).clone()
}

pub fn port_tunnel_status(store: &ServerStore) -> serde_json::Value {
    let (active_connections, active_sessions) = registry_for(store.server_identity()).status();
    serde_json::json!({ "active_connections": active_connections, "active_sessions": active_sessions })
}

pub async fn retire_session_tunnels(session_id: &str) -> usize {
    retire_session_tunnels_with_reason(session_id, CLOSE_ARCHIVED, "Session was archived or deleted").await
}

pub async fn retire_session_tunnels_with_reason(session_id: &str, code: u16, reason: &str) -> usize {
    let regs: Vec<_> = {
        let map = REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()));
        map.lock().values().cloned().collect()
    };
    let mut retired = 0;
    for r in regs { retired += r.retire_session(session_id, code, reason); }
    retired
}

pub async fn retire_all_tunnels() -> usize {
    let regs: Vec<_> = {
        let map = REGISTRIES.get_or_init(|| Mutex::new(HashMap::new()));
        map.lock().values().cloned().collect()
    };
    let mut retired = 0;
    for r in regs { retired += r.retire_all(true); }
    retired
}

pub fn router(store: Arc<ServerStore>) -> Router {
    Router::new()
        .route("/api/sessions/:id/ports/:port/tunnel/ws", get(port_tunnel_ws))
        .with_state(store)
}

// --- Auth, Port & SSRF Validation ---

fn decode_canonical_b64url(encoded: &str) -> Option<String> {
    if encoded.is_empty() || !encoded.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let (mut out, mut buf, mut bits) = (Vec::with_capacity(encoded.len() * 3 / 4), 0u32, 0u32);
    for b in encoded.bytes() {
        let v = match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'-' => 62, b'_' => 63, _ => return None };
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 { bits -= 8; out.push(((buf >> bits) & 0xff) as u8); }
    }
    if bits > 0 && (buf & ((1 << bits) - 1)) != 0 { return None; }
    // Verify canonical unpadded encoding round-trips exactly
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut re = String::with_capacity(encoded.len());
    for chunk in out.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        re.push(TBL[((triple >> 18) & 0x3f) as usize] as char);
        re.push(TBL[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 { re.push(TBL[((triple >> 6) & 0x3f) as usize] as char); }
        if chunk.len() > 2 { re.push(TBL[(triple & 0x3f) as usize] as char); }
    }
    if re != encoded { return None; }
    String::from_utf8(out).ok()
}

fn requested_protocols(headers: &HeaderMap) -> Vec<String> {
    headers.get_all("sec-websocket-protocol").iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(crate) fn port_tunnel_authorized(store: &ServerStore, headers: &HeaderMap, raw_query: Option<&str>, protos: &[String]) -> bool {
    if !store.has_auth_token() { return false; }
    if let Some(qs) = raw_query {
        if qs.split('&').any(|pair| pair.split('=').next().map(|k| k.eq_ignore_ascii_case("token")).unwrap_or(false)) {
            return false;
        }
    }
    for forbidden in ["authorization", "cookie", "x-agentsdock-token", "x-zenithdock-token"] {
        if headers.contains_key(forbidden) { return false; }
    }
    let token_protos: Vec<&String> = protos.iter().filter(|p| p.to_ascii_lowercase().starts_with(TOKEN_PREFIX)).collect();
    if token_protos.len() != 1 { return false; }
    let Some(encoded) = token_protos[0].strip_prefix(TOKEN_PREFIX) else { return false; };
    let Some(decoded) = decode_canonical_b64url(encoded) else { return false; };
    store.authorize_token(Some(&decoded))
}

fn parse_tunnel_port(raw: &str, is_browser: bool) -> Result<u16, &'static str> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("port must be an explicit decimal TCP port");
    }
    let port: u16 = raw.parse().map_err(|_| "port out of range")?;
    if port == 0 { return Err("port must be between 1 and 65535"); }
    if !is_browser && port < MIN_CHAT_PORT && port != SSH_PORT {
        return Err("port must be between 1024 and 65535 (or 22 for SSH)");
    }
    Ok(port)
}

pub fn validate_tunnel_ip(ip: IpAddr, allow_non_loopback: bool) -> Result<(), &'static str> {
    let normalized = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    };
    let forbidden = match normalized {
        IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast()
            || (!allow_non_loopback && !v4.is_loopback()),
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            is_link_local || v6.is_unspecified() || v6.is_multicast() || v6 == AWS_IPV6_IMDS
                || (!allow_non_loopback && !v6.is_loopback())
        }
    };
    if forbidden { Err("destination address is not allowed for port tunnels") } else { Ok(()) }
}

fn validate_host_input(host: Option<&str>, is_browser: bool) -> Result<String, &'static str> {
    let Some(raw) = host.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("127.0.0.1".into());
    };
    let clean = raw.trim_end_matches('.');
    if clean.is_empty() || clean.len() > 253 || clean.contains('%') {
        return Err("host must be a DNS name or IP literal");
    }
    let literal = clean.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(clean);
    if let Ok(ip) = literal.parse::<IpAddr>() {
        validate_tunnel_ip(ip, is_browser)?;
        return Ok(ip.to_string());
    }
    if !is_browser {
        if !clean.eq_ignore_ascii_case("localhost") {
            return Err("only loopback targets are allowed for chat port tunnels");
        }
        return Ok("localhost".into());
    }
    let labels: Vec<&str> = clean.split('.').collect();
    let valid_dns = labels.iter().all(|l| {
        !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    if !valid_dns { return Err("host must be a DNS name or IP literal"); }
    let all_numeric = labels.iter().all(|l| {
        l.bytes().all(|b| b.is_ascii_digit())
            || l.strip_prefix("0x").or_else(|| l.strip_prefix("0X")).map(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit())).unwrap_or(false)
    });
    if all_numeric { return Err("non-canonical numeric IP literals are not allowed"); }
    let lower = clean.to_ascii_lowercase();
    if BLOCKED_METADATA_HOSTS.iter().any(|b| lower == *b || lower.ends_with(&format!(".{b}"))) {
        return Err("destination host is not allowed for port tunnels");
    }
    Ok(clean.to_string())
}

async fn send_close_and_drain(socket: &mut WebSocket, code: u16, reason: &str, timeout: Duration) {
    let _ = socket.send(Message::Close(Some(CloseFrame { code, reason: Cow::Owned(reason.to_string()) }))).await;
    let _ = tokio::time::timeout(timeout, async {
        while let Some(msg) = socket.recv().await {
            if matches!(msg, Ok(Message::Close(_)) | Err(_)) { break; }
        }
    }).await;
}

// --- WebSocket Route & Bridge ---

fn deserialize_query_bool<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    struct BoolVisitor;
    impl<'de> serde::de::Visitor<'de> for BoolVisitor {
        type Value = bool;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a boolean query value (true/false/1/0/yes/no/on/off)")
        }
        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<bool, E> { Ok(v) }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<bool, E> {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
                "" | "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
                other => Err(E::custom(format!("invalid boolean query value: {other}"))),
            }
        }
    }
    deserializer.deserialize_any(BoolVisitor)
}

#[derive(Deserialize)]
struct TunnelQuery {
    #[serde(default)] host: Option<String>,
    #[serde(default, deserialize_with = "deserialize_query_bool")] flow_control: bool,
}

/// Validates session/surface admission, port rules, DNS/IP SSRF policy, and slot limits,
/// then opens a TCP connection to the target destination. Shared by WebSocket port tunnels
/// and native QUIC `OP_FED_TUNNEL_STREAM` tunnels so both transports enforce identical guards.
pub async fn open_validated_port_tunnel(
    store: &ServerStore,
    session_id: &str,
    port_str: &str,
    host: Option<&str>,
) -> Result<(TcpStream, SlotGuard, watch::Receiver<Option<(u16, String)>>), (u16, String)> {
    let is_browser = session_id.starts_with("browser_");
    let target_port = parse_tunnel_port(port_str, is_browser)
        .map_err(|e| (CLOSE_INVALID_REQUEST, e.to_string()))?;
    let target_host = validate_host_input(host, is_browser)
        .map_err(|e| (CLOSE_INVALID_REQUEST, e.to_string()))?;

    let reg = registry_for(store.server_identity());
    let (slot_guard, retire_rx) = reg.reserve(session_id).map_err(|err| match err {
        "shutdown" => (CLOSE_SHUTDOWN, "AgentsServer is shutting down".to_string()),
        limit => (CLOSE_LIMIT, format!("Port tunnel {limit} connection limit reached")),
    })?;

    if let Some((code, msg)) = verify_session_active(store, session_id, is_browser) {
        return Err((code, msg.to_string()));
    }

    // Resolve DNS (or parse IP literal) and validate EVERY resolved IP against SSRF policy.
    let addrs: Vec<SocketAddr> = if let Ok(ip) = target_host.parse::<IpAddr>() {
        validate_tunnel_ip(ip, is_browser)
            .map_err(|e| (CLOSE_INVALID_REQUEST, e.to_string()))?;
        vec![SocketAddr::new(ip, target_port)]
    } else {
        let lookup = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio::net::lookup_host((target_host.as_str(), target_port)),
        )
        .await;
        match lookup {
            Ok(Ok(iter)) => {
                let mut list = Vec::new();
                for sa in iter {
                    validate_tunnel_ip(sa.ip(), is_browser)
                        .map_err(|e| (CLOSE_INVALID_REQUEST, e.to_string()))?;
                    if !list.contains(&sa) {
                        list.push(sa);
                    }
                }
                if list.is_empty() {
                    return Err((CLOSE_UNREACHABLE, "No service is reachable at the destination".to_string()));
                }
                list
            }
            Ok(Err(_)) | Err(_) => {
                return Err((CLOSE_UNREACHABLE, "Destination host resolution failed or timed out".to_string()));
            }
        }
    };

    let mut stream = None;
    for sa in addrs {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(sa)).await {
            Ok(Ok(s)) => {
                stream = Some(s);
                break;
            }
            Ok(Err(_)) => continue,
            Err(_) => {
                return Err((CLOSE_UNREACHABLE, "Destination connection timed out".to_string()));
            }
        }
    }
    let Some(stream) = stream else {
        return Err((CLOSE_UNREACHABLE, "No service is reachable at the destination".to_string()));
    };

    // Re-verify session was not archived/deleted while TCP connect was in flight.
    if let Some((code, msg)) = verify_session_active(store, session_id, is_browser) {
        drop(stream);
        return Err((code, msg.to_string()));
    }
    let _ = stream.set_nodelay(true);
    Ok((stream, slot_guard, retire_rx))
}

async fn port_tunnel_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    AxumPath((session_id, port_str)): AxumPath<(String, String)>,
    Query(q): Query<TunnelQuery>,
) -> Response {
    let protos = requested_protocols(&headers);
    let proto_ok = protos.iter().filter(|p| p.as_str() == PORT_TUNNEL_PROTOCOL).count() == 1;
    let authorized = port_tunnel_authorized(&store, &headers, raw_query.as_deref(), &protos);

    // NEVER acquire a slot before on_upgrade! Slot acquisition happens exclusively inside on_upgrade with RAII Drop guard.
    let ws = ws.max_message_size(MAX_CLIENT_FRAME_BYTES);
    let ws = if proto_ok { ws.protocols([PORT_TUNNEL_PROTOCOL]) } else { ws };
    ws.on_upgrade(move |mut socket| async move {
        if !authorized {
            send_close_and_drain(&mut socket, CLOSE_UNAUTHORIZED, "AgentsServer authentication is required", ERROR_CLOSE_TIMEOUT).await;
            return;
        }
        if !proto_ok {
            send_close_and_drain(&mut socket, CLOSE_PROTOCOL_REQUIRED, "WebSocket protocol agentsdock-port-tunnel-v1 is required", ERROR_CLOSE_TIMEOUT).await;
            return;
        }
        let (stream, _slot_guard, mut retire_rx) = match open_validated_port_tunnel(
            &store,
            &session_id,
            &port_str,
            q.host.as_deref(),
        )
        .await
        {
            Ok(ok) => ok,
            Err((code, msg)) => {
                send_close_and_drain(&mut socket, code, &msg, ERROR_CLOSE_TIMEOUT).await;
                return;
            }
        };
        if q.flow_control {
            if socket.send(Message::Text(PORT_TUNNEL_FLOW_CONTROL.into())).await.is_err() { return; }
        }
        let (code, reason) = bridge_tunnel(&mut socket, stream, q.flow_control, &mut retire_rx).await;
        send_close_and_drain(&mut socket, code, &reason, if code == 1000 { NORMAL_CLOSE_TIMEOUT } else { ERROR_CLOSE_TIMEOUT }).await;
    })
}

fn verify_session_active(store: &ServerStore, sid: &str, is_browser: bool) -> Option<(u16, &'static str)> {
    if is_browser {
        let ok = store.list_surfaces().ok().map(|l| l.iter().any(|s| s.id == sid && s.kind == "browser")).unwrap_or(false);
        if ok { None } else { Some((CLOSE_NOT_FOUND, "Browser surface not found")) }
    } else {
        match store.get_session(sid).ok().flatten() {
            Some(s) if !s.archived => None,
            Some(_) => Some((CLOSE_ARCHIVED, "Archived sessions cannot open port tunnels")),
            None => Some((CLOSE_NOT_FOUND, "Session was not found")),
        }
    }
}

async fn bridge_tunnel(
    socket: &mut WebSocket,
    stream: TcpStream,
    flow_control: bool,
    retire_rx: &mut watch::Receiver<Option<(u16, String)>>,
) -> (u16, String) {
    let (mut tcp_r, mut tcp_w) = stream.into_split();
    let chunk_size = if flow_control { FLOW_CHUNK_BYTES } else { READ_CHUNK_BYTES };
    let mut buf = vec![0u8; chunk_size];
    let mut unacked: usize = 0;

    loop {
        let pending_retire = retire_rx.borrow().clone();
        if let Some(sig) = pending_retire {
            let _ = tcp_w.shutdown().await;
            return sig;
        }
        let can_read_tcp = !flow_control || unacked < FLOW_WINDOW_BYTES;
        tokio::select! {
            _ = retire_rx.changed() => {
                let sig = retire_rx.borrow().clone().unwrap_or((CLOSE_SHUTDOWN, "Tunnel retired".into()));
                let _ = tcp_w.shutdown().await;
                return sig;
            }
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if data.len() > MAX_CLIENT_FRAME_BYTES {
                            return (CLOSE_INVALID_REQUEST, "Binary tunnel frame exceeds the server limit".into());
                        }
                        if tokio::time::timeout(IO_TIMEOUT, tcp_w.write_all(&data)).await.map(|r| r.is_err()).unwrap_or(true) {
                            return (1011, "Destination connection was lost".into());
                        }
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if !flow_control {
                            return (CLOSE_PROTOCOL_REQUIRED, "Port tunnels accept binary WebSocket frames only".into());
                        }
                        let parsed = serde_json::from_str::<serde_json::Value>(&txt).ok();
                        let count = parsed.as_ref().and_then(|v| v.get("bytes")).and_then(|b| if b.is_u64() { b.as_u64() } else { None }).map(|n| n as usize);
                        match count {
                            Some(n) if n > 0 && n <= unacked => unacked -= n,
                            _ => return (CLOSE_INVALID_REQUEST, "Port tunnel acknowledgement does not match the bytes sent".into()),
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if tokio::time::timeout(IO_TIMEOUT, socket.send(Message::Pong(p))).await.is_err() {
                            return (1011, "Port tunnel pong failed".into());
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        let _ = tcp_w.shutdown().await;
                        return (1000, "Port tunnel closed".into());
                    }
                }
            }
            tcp_res = tcp_r.read(&mut buf), if can_read_tcp => {
                match tcp_res {
                    Ok(0) => return (1000, "Loopback service closed the connection".into()),
                    Ok(n) => {
                        if flow_control { unacked += n; }
                        if tokio::time::timeout(IO_TIMEOUT, socket.send(Message::Binary(buf[..n].to_vec()))).await.map(|r| r.is_err()).unwrap_or(true) {
                            return (1011, "Port tunnel backpressure timed out".into());
                        }
                    }
                    Err(_) => return (1011, "Destination connection was lost".into()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64url(s: &str) -> String {
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for c in s.as_bytes().chunks(3) {
            let t = ((c[0] as u32) << 16) | ((*c.get(1).unwrap_or(&0) as u32) << 8) | (*c.get(2).unwrap_or(&0) as u32);
            out.push(TBL[((t >> 18) & 0x3f) as usize] as char);
            out.push(TBL[((t >> 12) & 0x3f) as usize] as char);
            if c.len() > 1 { out.push(TBL[((t >> 6) & 0x3f) as usize] as char); }
            if c.len() > 2 { out.push(TBL[(t & 0x3f) as usize] as char); }
        }
        out
    }

    async fn ws_connect(addr: SocketAddr, path: &str, protos: Option<&str>) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n");
        if let Some(p) = protos { req.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n")); }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut hdr = Vec::new();
        let mut b = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") { s.read_exact(&mut b).await.unwrap(); hdr.push(b[0]); }
        assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 101"));
        s
    }

    async fn ws_read_frame(s: &mut TcpStream) -> (u8, Vec<u8>) {
        let mut h = [0u8; 2];
        s.read_exact(&mut h).await.unwrap();
        let op = h[0] & 0x0f;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 { let mut b = [0u8; 2]; s.read_exact(&mut b).await.unwrap(); len = u16::from_be_bytes(b) as usize; }
        let mut payload = vec![0u8; len];
        s.read_exact(&mut payload).await.unwrap();
        (op, payload)
    }

    async fn ws_send_masked(s: &mut TcpStream, opcode: u8, data: &[u8]) {
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = vec![0x80 | opcode, 0x80 | (data.len() as u8)];
        frame.extend_from_slice(&mask);
        for (i, &b) in data.iter().enumerate() { frame.push(b ^ mask[i % 4]); }
        s.write_all(&frame).await.unwrap();
    }

    #[test]
    fn ssrf_ip_validation_blocks_metadata_link_local_multicast_unspecified_and_non_loopback() {
        assert!(validate_tunnel_ip("127.0.0.1".parse().unwrap(), false).is_ok());
        assert!(validate_tunnel_ip("::1".parse().unwrap(), false).is_ok());
        assert!(validate_tunnel_ip("::ffff:127.0.0.1".parse().unwrap(), false).is_ok());
        for bad in ["169.254.169.254", "fe80::1", "fd00:ec2::254", "224.0.0.1", "0.0.0.0", "::", "::ffff:169.254.169.254", "::ffff:10.0.0.1", "10.0.0.1", "8.8.8.8"] {
            assert!(validate_tunnel_ip(bad.parse().unwrap(), false).is_err(), "chat tunnel should block {bad}");
        }
        assert!(validate_tunnel_ip("169.254.169.254".parse().unwrap(), true).is_err());
        assert!(validate_tunnel_ip("::ffff:169.254.169.254".parse().unwrap(), true).is_err());
        assert!(validate_tunnel_ip("fd00:ec2::254".parse().unwrap(), true).is_err());
    }

    #[tokio::test]
    async fn port_tunnel_close_codes_binary_only_echo_and_live_retirement() {
        let state = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "tok-tun".into()).unwrap());
        let sess = store.create_session(None, "Tun".into(), agentsdock_proto::Backend::Claude, None, None, None, None).unwrap();
        let arch = store.create_session(None, "Arch".into(), agentsdock_proto::Backend::Claude, None, None, None, None).unwrap();
        store.patch_session(&arch.id, &serde_json::json!({"archived": true})).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let good_proto = format!("{PORT_TUNNEL_PROTOCOL}, {TOKEN_PREFIX}{}", b64url("tok-tun"));

        // 1. Unauthorized -> 4401, Missing protocol -> 4406, Bad port -> 4400, Unknown -> 4404, Archived -> 4409
        for (path, protos, expected) in [
            (format!("/api/sessions/{}/ports/8080/tunnel/ws", sess.id), Some(PORT_TUNNEL_PROTOCOL), CLOSE_UNAUTHORIZED),
            (format!("/api/sessions/{}/ports/8080/tunnel/ws", sess.id), Some(&format!("{TOKEN_PREFIX}{}", b64url("tok-tun")) as &str), CLOSE_PROTOCOL_REQUIRED),
            (format!("/api/sessions/{}/ports/80/tunnel/ws", sess.id), Some(good_proto.as_str()), CLOSE_INVALID_REQUEST),
            (format!("/api/sessions/nope/ports/8080/tunnel/ws"), Some(good_proto.as_str()), CLOSE_NOT_FOUND),
            (format!("/api/sessions/{}/ports/8080/tunnel/ws", arch.id), Some(good_proto.as_str()), CLOSE_ARCHIVED),
        ] {
            let mut s = ws_connect(addr, &path, protos).await;
            let (op, pl) = ws_read_frame(&mut s).await;
            assert_eq!(op, 0x8, "expected close for {path}");
            assert_eq!(u16::from_be_bytes([pl[0], pl[1]]), expected, "close code mismatch for {path}");
            ws_send_masked(&mut s, 0x8, &[]).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(port_tunnel_status(&store)["active_connections"], 0);

        // 2. Unreachable loopback port -> 4502
        let dead_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_l.local_addr().unwrap().port();
        drop(dead_l);
        let mut s_dead = ws_connect(addr, &format!("/api/sessions/{}/ports/{dead_port}/tunnel/ws", sess.id), Some(&good_proto)).await;
        let (op, pl) = ws_read_frame(&mut s_dead).await;
        assert_eq!(op, 0x8);
        assert_eq!(u16::from_be_bytes([pl[0], pl[1]]), CLOSE_UNREACHABLE);
        ws_send_masked(&mut s_dead, 0x8, &[]).await;

        // 3. Binary-only TCP echo + text frame rejection (4406) + live status counters + live retirement
        let echo_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            for _ in 0..4 {
                if let Ok((mut s, _)) = echo_l.accept().await {
                    tokio::spawn(async move {
                        let mut b = [0u8; 256];
                        while let Ok(n) = s.read(&mut b).await { if n == 0 || s.write_all(&b[..n]).await.is_err() { break; } }
                    });
                }
            }
        });
        let mut ws = ws_connect(addr, &format!("/api/sessions/{}/ports/{echo_port}/tunnel/ws", sess.id), Some(&good_proto)).await;
        ws_send_masked(&mut ws, 0x2, b"ping-binary").await;
        let (op, pl) = ws_read_frame(&mut ws).await;
        assert_eq!(op, 0x2); // Binary-only invariant: NO text frame sent!
        assert_eq!(pl, b"ping-binary");
        assert_eq!(port_tunnel_status(&store)["active_connections"], 1);
        assert_eq!(port_tunnel_status(&store)["active_sessions"], 1);

        // Flow-control mode accepts both `flow_control=true` and `flow_control=1` (matching FastAPI hubs),
        // sends {"type": "flow_control"} text frame, and accepts ack.
        let mut ws_fc = ws_connect(addr, &format!("/api/sessions/{}/ports/{echo_port}/tunnel/ws?flow_control=true", sess.id), Some(&good_proto)).await;
        let (op_fc, pl_fc) = ws_read_frame(&mut ws_fc).await;
        assert_eq!(op_fc, 0x1);
        assert!(String::from_utf8_lossy(&pl_fc).contains("flow_control"));
        ws_send_masked(&mut ws_fc, 0x2, b"fc-data").await;
        let (op_d, pl_d) = ws_read_frame(&mut ws_fc).await;
        assert_eq!(op_d, 0x2);
        assert_eq!(pl_d, b"fc-data");
        ws_send_masked(&mut ws_fc, 0x1, br#"{"type":"ack","bytes":7}"#).await;

        let mut ws_fc_num = ws_connect(addr, &format!("/api/sessions/{}/ports/{echo_port}/tunnel/ws?flow_control=1", sess.id), Some(&good_proto)).await;
        let (op_fcn, pl_fcn) = ws_read_frame(&mut ws_fc_num).await;
        assert_eq!(op_fcn, 0x1);
        assert_eq!(String::from_utf8_lossy(&pl_fcn), PORT_TUNNEL_FLOW_CONTROL);
        ws_send_masked(&mut ws_fc_num, 0x2, b"fc-1").await;
        let (op_d1, pl_d1) = ws_read_frame(&mut ws_fc_num).await;
        assert_eq!(op_d1, 0x2);
        assert_eq!(pl_d1, b"fc-1");
        ws_send_masked(&mut ws_fc_num, 0x1, br#"{"type": "ack", "bytes": 4}"#).await;

        let mut ws_fc_zero = ws_connect(addr, &format!("/api/sessions/{}/ports/{echo_port}/tunnel/ws?flow_control=0", sess.id), Some(&good_proto)).await;
        ws_send_masked(&mut ws_fc_zero, 0x2, b"no-fc").await;
        let (op_d0, pl_d0) = ws_read_frame(&mut ws_fc_zero).await;
        assert_eq!(op_d0, 0x2);
        assert_eq!(pl_d0, b"no-fc");
        ws_send_masked(&mut ws_fc_zero, 0x8, &[]).await;
        let _ = ws_read_frame(&mut ws_fc_zero).await;

        // Live retirement closes active tunnels with 4409 and drops RAII slot guards
        assert_eq!(retire_session_tunnels(&sess.id).await, 3);
        let (op, pl) = ws_read_frame(&mut ws).await;
        assert_eq!(op, 0x8);
        assert_eq!(u16::from_be_bytes([pl[0], pl[1]]), CLOSE_ARCHIVED);
        ws_send_masked(&mut ws, 0x8, &[]).await;
        let (op2, pl2) = ws_read_frame(&mut ws_fc).await;
        assert_eq!(op2, 0x8);
        assert_eq!(u16::from_be_bytes([pl2[0], pl2[1]]), CLOSE_ARCHIVED);
        ws_send_masked(&mut ws_fc, 0x8, &[]).await;
        let (op3, pl3) = ws_read_frame(&mut ws_fc_num).await;
        assert_eq!(op3, 0x8);
        assert_eq!(u16::from_be_bytes([pl3[0], pl3[1]]), CLOSE_ARCHIVED);
        ws_send_masked(&mut ws_fc_num, 0x8, &[]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(port_tunnel_status(&store)["active_connections"], 0);
    }
}
