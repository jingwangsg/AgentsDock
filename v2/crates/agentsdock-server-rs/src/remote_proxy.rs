//! `/api/remote/:remote_id/*path` HTTP & WebSocket Reverse Proxy, 4-Lane SSH Tunnel Pool,
//! Credential Swap, Pre-Turn Skills Sync Hook, and Structured Proxy Errors (`G-01`).

use crate::auth_middleware::{check_plain_http_auth, extract_ws_subprotocol_token, ApiError};
use crate::federation_quic::{FedHttpRequest, FedTunnelReqMeta, FederationQuicPool};
use crate::remote_servers_api::{RemoteServerManager, RemoteServerRecord, PROXY_PREFIX};
use crate::store::ServerStore;
use crate::ws_close::{
    close_ws_with_handshake, reject_ws_after_upgrade_owned, WS_CLOSE_POLICY_VIOLATION,
    WS_CLOSE_UNAUTHORIZED,
};
use agentsdock_proto::Priority;
use axum::body::{to_bytes, Body};
use axum::extract::ws::{CloseFrame, Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode as TungCloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as TungCloseFrame;
use tokio_tungstenite::tungstenite::Message as TungWsMsg;

pub const REMOTE_AUTH_MISMATCH_MESSAGE: &str =
    "The remote server rejected the hub's credentials. Redeploy this server from the hub to resync.";
pub const REMOTE_AUTH_MISMATCH_WS_REASON: &str = "remote rejected hub credentials";
pub const TOKEN_SUBPROTOCOL_PREFIX: &str = "agentsdock-token.";
pub const MAX_PROXY_BODY_BYTES: usize = 64 * 1024 * 1024;
pub const MIN_TUNNEL_BACKOFF_SECS: f64 = 2.0;
pub const MAX_TUNNEL_BACKOFF_SECS: f64 = 10.0;
pub const PROXY_TRANSPORT_HEADER: &str = "x-agentsdock-proxy-transport";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TunnelLane { Main, Bulk, Stream, Surface }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelLaneStatus {
    pub lane: TunnelLane,
    pub local_port: u16,
    pub state: String,
    pub backoff_seconds: f64,
    pub last_error: Option<String>,
}

/// Manages 4 dedicated SSH tunnel lanes (`main`, `bulk`, `stream`, `surface`) per remote server.
#[derive(Debug, Default)]
pub struct SshTunnelPool {
    lanes: Mutex<HashMap<(String, TunnelLane), TunnelLaneStatus>>,
}

impl SshTunnelPool {
    pub fn new() -> Arc<Self> { Arc::new(Self::default()) }
    pub fn register_lane(&self, remote_id: &str, lane: TunnelLane, local_port: u16) {
        self.lanes.lock().insert((remote_id.to_string(), lane), TunnelLaneStatus {
            lane, local_port, state: "connected".into(), backoff_seconds: MIN_TUNNEL_BACKOFF_SECS, last_error: None,
        });
    }
    pub fn mark_down(&self, remote_id: &str, lane: TunnelLane, err: impl Into<String>) {
        let mut map = self.lanes.lock();
        let e = map.entry((remote_id.to_string(), lane)).or_insert_with(|| TunnelLaneStatus {
            lane, local_port: 0, state: "down".into(), backoff_seconds: MIN_TUNNEL_BACKOFF_SECS, last_error: None,
        });
        e.state = "down".into();
        e.backoff_seconds = (e.backoff_seconds * 2.0).clamp(MIN_TUNNEL_BACKOFF_SECS, MAX_TUNNEL_BACKOFF_SECS);
        e.last_error = Some(err.into());
    }
    pub fn mark_connected(&self, remote_id: &str, lane: TunnelLane, local_port: u16) {
        self.register_lane(remote_id, lane, local_port);
    }
    pub fn lane_down_error(&self, remote_id: &str, lane: TunnelLane) -> Option<String> {
        let map = self.lanes.lock();
        let st = map.get(&(remote_id.to_string(), lane))?;
        (st.state == "down").then(|| st.last_error.clone().unwrap_or_else(|| "tunnel down".into()))
    }
    pub fn resolve_port(&self, server: &RemoteServerRecord, lane: TunnelLane) -> u16 {
        if let Some(st) = self.lanes.lock().get(&(server.id.clone(), lane)) {
            if st.state != "down" && st.local_port > 0 { return st.local_port; }
        }
        server.local_port
    }
    pub fn status_for(&self, remote_id: &str) -> Vec<TunnelLaneStatus> {
        self.lanes.lock().iter().filter(|((r, _), _)| r == remote_id).map(|(_, v)| v.clone()).collect()
    }
}

pub fn classify_http_lane(method: &Method, encoded_path: &str) -> TunnelLane {
    let parts: Vec<&str> = encoded_path.trim_start_matches('/').split('/').collect();
    if *method == Method::POST && parts.len() == 4 && parts[0] == "api" && parts[1] == "sessions" && parts[3] == "files" {
        return TunnelLane::Bulk;
    }
    if *method == Method::GET {
        if parts.len() == 3 && parts[0] == "api" && parts[1] == "files" { return TunnelLane::Bulk; }
        if parts.len() >= 4 && parts[0] == "api" && parts[1] == "sessions" {
            let tail = &parts[3..];
            if matches!(tail, ["files", _] | ["links", "file"] | ["diffs", _] | ["export"]
                | ["workspace", "preview" | "download" | "absolute-preview" | "absolute-download"])
            {
                return TunnelLane::Bulk;
            }
        }
    }
    TunnelLane::Main
}

pub fn classify_ws_lane(encoded_path: &str) -> TunnelLane {
    let parts: Vec<&str> = encoded_path.trim_start_matches('/').split('/').collect();
    if matches!(parts.as_slice(), ["api", "session-summaries", "events"] | ["api", "emergency-alerts", "events"])
        || (parts.len() == 4 && parts[0] == "api" && parts[1] == "sessions" && parts[3] == "events")
    {
        return TunnelLane::Stream;
    }
    if parts.len() == 7 && parts[0] == "api" && parts[1] == "sessions" && parts[3] == "ports"
        && !parts[4].is_empty() && parts[4].bytes().all(|b| b.is_ascii_digit()) && parts[5] == "tunnel" && parts[6] == "ws"
    {
        return TunnelLane::Surface;
    }
    TunnelLane::Main
}

pub fn should_sync_skills_pre_turn(method: &Method, encoded_path: &str) -> bool {
    if *method != Method::POST { return false; }
    let parts: Vec<&str> = encoded_path.trim_start_matches('/').split('/').collect();
    if parts.len() == 4 && parts[0] == "api" && parts[1] == "jobs" && parts[3] == "run" { return true; }
    parts.len() >= 4 && parts[0] == "api" && parts[1] == "sessions" && matches!(
        &parts[3..],
        ["turns" | "send-now" | "rewind" | "side-questions" | "side-chat"]
            | ["side-chat", "rewind"] | ["queue", _, "run-now"]
            | ["canvases", _, "comments"] | ["canvases", _, "comments", _, "messages"]
    )
}

fn is_hop_by_hop(n: &str) -> bool {
    matches!(n, "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization" | "te" | "trailer" | "transfer-encoding" | "upgrade")
}
fn is_proxy_identity(n: &str) -> bool {
    matches!(n, "forwarded" | "via" | "x-forwarded-for" | "x-forwarded-host" | "x-forwarded-proto" | "x-real-ip") || n.starts_with("tailscale-user-")
}
fn is_ws_handshake_header(n: &str) -> bool {
    matches!(n, "sec-websocket-key" | "sec-websocket-version" | "sec-websocket-protocol" | "sec-websocket-extensions")
}

/// Swaps client hub credentials to `remote_token` in place while stripping cookies & proxy headers.
pub fn build_upstream_headers(headers: &HeaderMap, remote_token: &str, drop_ws: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut families: Vec<&'static str> = Vec::new();
    for (name, val) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "host" || lower == "cookie" || is_hop_by_hop(&lower) || is_proxy_identity(&lower) || (drop_ws && is_ws_handshake_header(&lower)) {
            continue;
        }
        if matches!(lower.as_str(), "authorization" | "x-agentsdock-token" | "x-zenithdock-token") {
            let fam = match lower.as_str() { "authorization" => "authorization", "x-agentsdock-token" => "x-agentsdock-token", _ => "x-zenithdock-token" };
            if !families.contains(&fam) { families.push(fam); }
            continue;
        }
        if let Ok(s) = val.to_str() { out.push((name.as_str().to_string(), s.to_string())); }
    }
    for fam in families {
        if fam == "authorization" { out.push(("Authorization".into(), format!("Bearer {remote_token}"))); }
        else { out.push((fam.into(), remote_token.to_string())); }
    }
    out
}

pub fn swap_token_query(raw_query: &str, remote_token: &str) -> String {
    if raw_query.is_empty() { return String::new(); }
    let mut has_tok = false;
    let pairs: Vec<(String, String)> = raw_query.split('&').filter(|s| !s.is_empty()).map(|part| match part.split_once('=') {
        Some((k, _)) if k == "token" => { has_tok = true; (k.to_string(), remote_token.to_string()) }
        Some((k, v)) => (k.to_string(), v.to_string()),
        None => (part.to_string(), String::new()),
    }).collect();
    if !has_tok { return raw_query.to_string(); }
    pairs.into_iter().map(|(k, v)| if v.is_empty() { k } else { format!("{k}={v}") }).collect::<Vec<_>>().join("&")
}

pub(crate) fn b64url_nopad(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4 + 2) / 3);
    for chunk in input.chunks(3) {
        let n = ((chunk[0] as u32) << 16) | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8) | (chunk.get(2).copied().unwrap_or(0) as u32);
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 { out.push(TBL[((n >> 6) & 63) as usize] as char); }
        if chunk.len() > 2 { out.push(TBL[(n & 63) as usize] as char); }
    }
    out
}

pub fn rewrite_ws_protocols(offered: &[String], remote_token: &str) -> (Vec<String>, Option<String>) {
    let mut protocols = Vec::new();
    let mut echo = None;
    for proto in offered {
        if proto.starts_with(TOKEN_SUBPROTOCOL_PREFIX) {
            if echo.is_none() {
                echo = Some(proto.clone());
                protocols.push(format!("{TOKEN_SUBPROTOCOL_PREFIX}{}", b64url_nopad(remote_token.as_bytes())));
            }
        } else { protocols.push(proto.clone()); }
    }
    (protocols, echo)
}

fn has_upstream_credential(headers: &[(String, String)], query: &str) -> bool {
    headers.iter().any(|(k, _)| matches!(k.to_ascii_lowercase().as_str(), "authorization" | "x-agentsdock-token" | "x-zenithdock-token"))
        || query.split('&').any(|p| p.split('=').next() == Some("token"))
}

pub type SkillsSyncHook = Arc<dyn Fn(&RemoteServerRecord) + Send + Sync>;

const WRITE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(2);
// load-bearing: at most half of server `keep-alive: timeout=75`, leaving 45s headroom for slow
// tunnel responses while avoiding 2 extra TCP/SSH RTTs on sequential reads (matches Python 774ac525).
const READ_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct RemoteProxyState {
    pub manager: Arc<RemoteServerManager>,
    pub tunnels: Arc<SshTunnelPool>,
    pub http: reqwest::Client,
    pub read_http: reqwest::Client,
    pub skills_sync_hook: Option<SkillsSyncHook>,
    pub request_timeout: Option<Duration>,
}

fn build_proxy_http_client(idle_timeout: Duration) -> reqwest::Client {
    // Match Python `remote_servers.py`: 5s connect timeout, no total read timeout (the downstream
    // client controls request timeout and Axum drops the upstream future on disconnect), bypass
    // ambient HTTP_PROXY env vars for loopback tunnels, and disable automatic gzip so upstream
    // `Content-Encoding` and compressed bytes pass straight through to the client unchanged.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(idle_timeout)
        .no_gzip()
        .no_proxy()
        .build()
        .unwrap()
}

fn format_upstream_proxy_error(err: &reqwest::Error, clean_path: &str) -> String {
    let path_label = if clean_path.starts_with('/') {
        clean_path.to_string()
    } else {
        format!("/{clean_path}")
    };
    if err.is_timeout() {
        return format!("Remote server timed out handling {path_label}.");
    }
    let mut leaf: Option<String> = None;
    let mut src = std::error::Error::source(err);
    while let Some(cur) = src {
        let text = cur.to_string();
        if !text.trim().is_empty() && !text.contains("127.0.0.1:") {
            leaf = Some(text);
        }
        src = cur.source();
    }
    if err.is_connect() {
        match leaf {
            Some(reason) => format!("Could not connect to remote server for {path_label}: {reason}"),
            None => format!("Could not connect to remote server for {path_label}."),
        }
    } else {
        match leaf {
            Some(reason) => format!("Remote proxy request failed for {path_label}: {reason}"),
            None => format!("Remote proxy request failed for {path_label}."),
        }
    }
}

impl RemoteProxyState {
    pub fn new(manager: Arc<RemoteServerManager>) -> Arc<Self> {
        Arc::new(Self {
            manager,
            tunnels: SshTunnelPool::new(),
            http: build_proxy_http_client(WRITE_KEEPALIVE_TIMEOUT),
            read_http: build_proxy_http_client(READ_KEEPALIVE_TIMEOUT),
            skills_sync_hook: None,
            request_timeout: None,
        })
    }
    pub fn with_skills_hook(manager: Arc<RemoteServerManager>, tunnels: Arc<SshTunnelPool>, hook: SkillsSyncHook, request_timeout: Duration) -> Arc<Self> {
        Arc::new(Self {
            manager,
            tunnels,
            http: build_proxy_http_client(WRITE_KEEPALIVE_TIMEOUT),
            read_http: build_proxy_http_client(READ_KEEPALIVE_TIMEOUT),
            skills_sync_hook: Some(hook),
            request_timeout: (!request_timeout.is_zero()).then_some(request_timeout),
        })
    }
    fn target_base_http(&self, s: &RemoteServerRecord, lane: TunnelLane) -> String {
        if s.ssh_host.starts_with("http://") || s.ssh_host.starts_with("https://") { s.ssh_host.trim_end_matches('/').to_string() }
        else { format!("http://127.0.0.1:{}", self.tunnels.resolve_port(s, lane)) }
    }
    fn target_tcp_addr(&self, s: &RemoteServerRecord, lane: TunnelLane) -> String {
        if let Some(r) = s.ssh_host.strip_prefix("http://").or_else(|| s.ssh_host.strip_prefix("https://")) {
            let auth = r.split('/').next().unwrap_or("127.0.0.1:80");
            if auth.contains(':') { auth.to_string() } else { format!("{auth}:80") }
        } else { format!("127.0.0.1:{}", self.tunnels.resolve_port(s, lane)) }
    }
}

pub fn router(store: Arc<ServerStore>) -> Router { router_with_manager(RemoteServerManager::from_store(store)) }
pub fn router_with_manager(manager: Arc<RemoteServerManager>) -> Router { router_with_state(RemoteProxyState::new(manager)) }
pub fn router_with_state(state: Arc<RemoteProxyState>) -> Router {
    Router::new().route(&format!("{PROXY_PREFIX}/:remote_id/*path"), any(proxy_dispatch)).with_state(state)
}

fn query_token(raw_query: Option<&str>) -> Option<String> {
    raw_query?.split('&').find_map(|p| { let (k, v) = p.split_once('=')?; (k == "token" && !v.is_empty()).then(|| v.to_string()) })
}

fn check_hub_http_auth(store: &ServerStore, headers: &HeaderMap, raw_query: Option<&str>) -> Result<(), ApiError> {
    if !store.has_auth_token() { return Ok(()); }
    if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer "))
        .is_some_and(|t| store.authorize_token(Some(t.trim()))) { return Ok(()); }
    for name in ["x-agentsdock-token", "x-zenithdock-token"] {
        if headers.get(name).and_then(|v| v.to_str().ok()).is_some_and(|t| store.authorize_token(Some(t.trim()))) { return Ok(()); }
    }
    if query_token(raw_query).as_deref().is_some_and(|t| store.authorize_token(Some(t))) { return Ok(()); }
    check_plain_http_auth(Some("__never__"), headers, None).map_err(|_| ApiError::unauthorized())
}

fn check_hub_ws_auth(store: &ServerStore, headers: &HeaderMap, raw_query: Option<&str>) -> bool {
    !store.has_auth_token()
        || extract_ws_subprotocol_token(headers).is_some_and(|(_, tok)| store.authorize_token(Some(&tok)))
        || check_hub_http_auth(store, headers, raw_query).is_ok()
}

fn proxy_err(status: StatusCode, code: &str, remote_id: &str, msg: impl Into<String>, retryable: bool, tunnel: Option<Value>) -> Response {
    let mut detail = json!({ "code": code, "remote_id": remote_id, "message": msg.into(), "retryable": retryable });
    if let Some(t) = tunnel { detail["tunnel"] = t; }
    (status, Json(json!({ "detail": detail }))).into_response()
}

async fn proxy_dispatch(State(state): State<Arc<RemoteProxyState>>, Path((remote_id, path)): Path<(String, String)>, req: Request) -> Response {
    let is_ws = *req.method() == Method::GET
        && req.headers().get(header::UPGRADE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let (mut parts, body) = req.into_parts();
    if is_ws {
        return match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
            Ok(ws) => handle_ws_proxy(state, remote_id, path, parts, ws).await,
            Err(err) => err.into_response(),
        };
    }
    if !matches!(parts.method, Method::GET | Method::HEAD | Method::POST | Method::PUT | Method::PATCH | Method::DELETE) {
        return ApiError::detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response();
    }
    handle_http_proxy(state, remote_id, path, parts, body).await
}

async fn handle_http_proxy(state: Arc<RemoteProxyState>, remote_id: String, path: String, parts: Parts, body: Body) -> Response {
    let raw_query = parts.uri.query().unwrap_or("");
    if let Err(err) = check_hub_http_auth(&state.manager.store, &parts.headers, (!raw_query.is_empty()).then_some(raw_query)) {
        return err.into_response();
    }
    let Some(server) = state.manager.get(&remote_id) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "detail": { "code": "remote_not_found", "remote_id": remote_id } }))).into_response();
    };
    let clean_path = path.trim_start_matches('/');
    if should_sync_skills_pre_turn(&parts.method, clean_path) {
        if let Some(ref hook) = state.skills_sync_hook { hook(&server); }
    }
    let up_headers = build_upstream_headers(&parts.headers, &server.token, false);
    let up_query = swap_token_query(raw_query, &server.token);
    let lane = classify_http_lane(&parts.method, clean_path);
    let quic_target = server.quic_federation_target();
    if quic_target.is_none() {
        if let Some(down_err) = state.tunnels.lane_down_error(&server.id, lane) {
            if lane == TunnelLane::Main || state.tunnels.lane_down_error(&server.id, TunnelLane::Main).is_some() {
                return proxy_err(StatusCode::BAD_GATEWAY, "remote_unreachable", &remote_id, down_err, true, state.manager.tunnel_status(&server.id));
            }
        }
    }
    // Stream request bodies directly on the HTTP/SSH tunnel path only when the request actually
    // carries a body (`Content-Length > 0` or `Transfer-Encoding`), QUIC is unavailable, and no
    // Bulk->Main retry is needed. Bodyless requests (such as `DELETE /gemini/goal`) must NOT wrap
    // an empty stream, which forces `Transfer-Encoding: chunked` and blocks clean connection reuse.
    let has_req_body = !matches!(parts.method, Method::GET | Method::HEAD)
        && (parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() != "0" && !v.trim().is_empty())
            || parts.headers.contains_key(header::TRANSFER_ENCODING));
    let can_stream_req_body = quic_target.is_none() && lane != TunnelLane::Bulk && has_req_body;
    let (mut streamed_body, body_bytes) = if can_stream_req_body {
        (Some(body), bytes::Bytes::new())
    } else {
        match to_bytes(body, MAX_PROXY_BODY_BYTES).await {
            Ok(b) => (None, b),
            Err(e) => return proxy_err(StatusCode::BAD_REQUEST, "remote_proxy_error", &remote_id, e.to_string(), false, None),
        }
    };

    if let Some(ref target) = quic_target {
        let path_and_query = if up_query.is_empty() {
            format!("/{clean_path}")
        } else {
            format!("/{clean_path}?{up_query}")
        };
        let priority = match lane {
            TunnelLane::Bulk => Priority::P3InteractiveBulk as u8,
            TunnelLane::Surface => Priority::P2Metadata as u8,
            TunnelLane::Main | TunnelLane::Stream => Priority::P1ActiveStream as u8,
        };
        let fed_req = FedHttpRequest {
            auth_token: server.token.clone(),
            method: parts.method.as_str().to_string(),
            path_and_query,
            headers: up_headers.clone(),
            priority,
            body: if matches!(parts.method, Method::GET | Method::HEAD) {
                Vec::new()
            } else {
                body_bytes.to_vec()
            },
        };
        match FederationQuicPool::global()
            .proxy_http_with_timeout(
                target,
                fed_req,
                state.request_timeout.unwrap_or(Duration::from_secs(120)),
            )
            .await
        {
            Ok(fed_resp) => {
                let status = StatusCode::from_u16(fed_resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
                if status == StatusCode::UNAUTHORIZED && has_upstream_credential(&up_headers, &up_query) {
                    let is_health = parts.method == Method::GET && clean_path == "api/health";
                    let rejected = is_health || {
                        let probe_req = FedHttpRequest {
                            auth_token: server.token.clone(),
                            method: "GET".into(),
                            path_and_query: "/api/health".into(),
                            headers: vec![("X-AgentsDock-Token".into(), server.token.clone())],
                            priority: Priority::P2Metadata as u8,
                            body: Vec::new(),
                        };
                        FederationQuicPool::global()
                            .proxy_http_with_timeout(target, probe_req, Duration::from_secs(5))
                            .await
                            .is_ok_and(|r| r.status == StatusCode::UNAUTHORIZED.as_u16())
                    };
                    if rejected {
                        state.manager.mark_auth_mismatch(&server.id);
                        let mut err_resp = proxy_err(
                            StatusCode::BAD_GATEWAY,
                            "remote_auth_mismatch",
                            &remote_id,
                            REMOTE_AUTH_MISMATCH_MESSAGE,
                            false,
                            None,
                        );
                        err_resp.headers_mut().insert(
                            HeaderName::from_static(PROXY_TRANSPORT_HEADER),
                            HeaderValue::from_static("quic-mux"),
                        );
                        return err_resp;
                    }
                } else if status == StatusCode::OK && parts.method == Method::GET && clean_path == "api/health" {
                    state.manager.clear_auth_mismatch(&server.id);
                }
                let mut resp_headers = HeaderMap::new();
                for (k, v) in &fed_resp.headers {
                    if !is_hop_by_hop(&k.to_ascii_lowercase()) {
                        if let (Ok(hn), Ok(hv)) = (
                            HeaderName::from_bytes(k.as_bytes()),
                            HeaderValue::from_str(v),
                        ) {
                            resp_headers.append(hn, hv);
                        }
                    }
                }
                resp_headers.insert(
                    HeaderName::from_static(PROXY_TRANSPORT_HEADER),
                    HeaderValue::from_static("quic-mux"),
                );
                return (status, resp_headers, fed_resp.body).into_response();
            }
            Err(err) => {
                FederationQuicPool::global().record_fallback();
                tracing::warn!(
                    "QUIC federation proxy failed for remote {} ({}); falling back to HTTP/SSH tunnel",
                    server.id,
                    err
                );
                if let Some(down_err) = state.tunnels.lane_down_error(&server.id, lane) {
                    if lane == TunnelLane::Main || state.tunnels.lane_down_error(&server.id, TunnelLane::Main).is_some() {
                        return proxy_err(StatusCode::BAD_GATEWAY, "remote_unreachable", &remote_id, down_err, true, state.manager.tunnel_status(&server.id));
                    }
                }
            }
        }
    }

    let is_read = matches!(parts.method, Method::GET | Method::HEAD);
    let upstream_res = if let Some(req_body) = streamed_body.take() {
        let base = state.target_base_http(&server, lane);
        let url = if up_query.is_empty() { format!("{base}/{clean_path}") } else { format!("{base}/{clean_path}?{up_query}") };
        let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let mut rb = state.http.request(method, url);
        if let Some(timeout) = state.request_timeout { rb = rb.timeout(timeout); }
        for (k, v) in &up_headers { rb = rb.header(k.as_str(), v.as_str()); }
        rb = rb.body(reqwest::Body::wrap_stream(req_body.into_data_stream()));
        rb.send().await
    } else {
        let client = if is_read { &state.read_http } else { &state.http };
        let send_once = |target_lane: TunnelLane| {
            let base = state.target_base_http(&server, target_lane);
            let url = if up_query.is_empty() { format!("{base}/{clean_path}") } else { format!("{base}/{clean_path}?{up_query}") };
            let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
            let mut rb = client.request(method, url);
            if let Some(timeout) = state.request_timeout { rb = rb.timeout(timeout); }
            for (k, v) in &up_headers { rb = rb.header(k.as_str(), v.as_str()); }
            if !body_bytes.is_empty() && !is_read { rb = rb.body(body_bytes.clone()); }
            rb.send()
        };
        match send_once(lane).await {
            Ok(r) => Ok(r),
            Err(e) if !e.is_timeout() && lane == TunnelLane::Bulk && (e.is_connect() || is_read)
                && state.tunnels.lane_down_error(&server.id, TunnelLane::Main).is_none() =>
            {
                send_once(TunnelLane::Main).await
            }
            // Idempotent read hit a pooled keepalive socket that the upstream closed mid-flight
            // (e.g. an older 5s-keepalive server or slow tunnel drain); retry once on a fresh socket.
            Err(e) if is_read && !e.is_timeout() && !e.is_connect() => {
                tracing::debug!(
                    remote_id = %remote_id,
                    method = %parts.method,
                    path = %clean_path,
                    error = %e,
                    "Remote closed pooled read connection before response; retrying read once"
                );
                send_once(lane).await
            }
            Err(e) => Err(e),
        }
    };
    let upstream = match upstream_res {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            let msg = format_upstream_proxy_error(&e, clean_path);
            tracing::warn!(remote_id = %remote_id, method = %parts.method, path = %clean_path, error = %e, "Remote HTTP proxy timed out");
            return proxy_err(StatusCode::GATEWAY_TIMEOUT, "remote_timeout", &remote_id, msg, true, None);
        }
        Err(e) if e.is_connect() => {
            let msg = format_upstream_proxy_error(&e, clean_path);
            tracing::warn!(remote_id = %remote_id, method = %parts.method, path = %clean_path, error = %e, "Remote HTTP proxy connection failed");
            return proxy_err(StatusCode::BAD_GATEWAY, "remote_unreachable", &remote_id, msg, true, state.manager.tunnel_status(&server.id));
        }
        Err(e) => {
            let msg = format_upstream_proxy_error(&e, clean_path);
            tracing::warn!(remote_id = %remote_id, method = %parts.method, path = %clean_path, error = %e, "Remote HTTP proxy error");
            return proxy_err(StatusCode::BAD_GATEWAY, "remote_proxy_error", &remote_id, msg, true, None);
        }
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if status == StatusCode::UNAUTHORIZED && has_upstream_credential(&up_headers, &up_query) {
        let is_health = parts.method == Method::GET && clean_path == "api/health";
        let rejected = is_health || state.read_http.get(format!("{}/api/health", state.target_base_http(&server, TunnelLane::Main)))
            .header("X-AgentsDock-Token", &server.token).timeout(Duration::from_secs(5)).send().await
            .is_ok_and(|r| r.status() == StatusCode::UNAUTHORIZED);
        if rejected {
            state.manager.mark_auth_mismatch(&server.id);
            return proxy_err(StatusCode::BAD_GATEWAY, "remote_auth_mismatch", &remote_id, REMOTE_AUTH_MISMATCH_MESSAGE, false, None);
        }
    } else if status == StatusCode::OK && parts.method == Method::GET && clean_path == "api/health" {
        state.manager.clear_auth_mismatch(&server.id);
    }
    let mut resp_headers = HeaderMap::new();
    for (k, v) in upstream.headers() {
        if !is_hop_by_hop(&k.as_str().to_ascii_lowercase()) {
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(k.as_str().as_bytes()), HeaderValue::from_bytes(v.as_bytes())) {
                resp_headers.append(hn, hv);
            }
        }
    }
    resp_headers.insert(
        HeaderName::from_static(PROXY_TRANSPORT_HEADER),
        HeaderValue::from_static("http-tunnel"),
    );
    (status, resp_headers, Body::from_stream(upstream.bytes_stream())).into_response()
}

async fn handle_ws_proxy(state: Arc<RemoteProxyState>, remote_id: String, path: String, parts: Parts, ws: WebSocketUpgrade) -> Response {
    let raw_query = parts.uri.query().unwrap_or("");
    let clean_path = path.trim_start_matches('/');
    let lane = classify_ws_lane(clean_path);
    if !check_hub_ws_auth(&state.manager.store, &parts.headers, (!raw_query.is_empty()).then_some(raw_query)) {
        let code = if lane == TunnelLane::Surface { WS_CLOSE_UNAUTHORIZED } else { WS_CLOSE_POLICY_VIOLATION };
        return reject_ws_after_upgrade_owned(ws, code, "unauthorized".into(), None);
    }
    let Some(server) = state.manager.get(&remote_id) else {
        return reject_ws_after_upgrade_owned(ws, WS_CLOSE_POLICY_VIOLATION, "unknown remote server".into(), None);
    };
    let offered: Vec<String> = parts.headers.get_all("sec-websocket-protocol").iter()
        .filter_map(|v| v.to_str().ok()).flat_map(|s| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(ToString::to_string)).collect();
    let (up_protos, echo_proto) = rewrite_ws_protocols(&offered, &server.token);
    let up_headers = build_upstream_headers(&parts.headers, &server.token, true);
    let mut up_query = swap_token_query(raw_query, &server.token);
    if lane == TunnelLane::Surface { up_query = if up_query.is_empty() { "flow_control=1".into() } else { format!("{up_query}&flow_control=1") }; }
    let sent_cred = has_upstream_credential(&up_headers, &up_query) || echo_proto.is_some();
    if sent_cred && state.manager.is_auth_mismatched(&server.id) {
        return reject_ws_after_upgrade_owned(ws, 1011, REMOTE_AUTH_MISMATCH_WS_REASON.into(), echo_proto);
    }
    let quic_target = server.quic_federation_target();
    if quic_target.is_none() && state.tunnels.lane_down_error(&server.id, lane).is_some() {
        return reject_ws_after_upgrade_owned(ws, 1011, "remote server unreachable".into(), echo_proto);
    }
    let tcp_addr = state.target_tcp_addr(&server, lane);
    let full_path = if up_query.is_empty() { format!("/{clean_path}") } else { format!("/{clean_path}?{up_query}") };
    let remote_token = server.token.clone();
    let priority = match lane {
        TunnelLane::Bulk => Priority::P3InteractiveBulk as u8,
        TunnelLane::Surface => Priority::P2Metadata as u8,
        TunnelLane::Main | TunnelLane::Stream => Priority::P1ActiveStream as u8,
    };
    let client_echo = echo_proto
        .clone()
        .or_else(|| offered.iter().find(|p| !p.starts_with(TOKEN_SUBPROTOCOL_PREFIX)).cloned());
    let ws = match client_echo { Some(p) => ws.protocols([p]), None => ws };
    ws.on_upgrade(move |client_ws| async move {
        relay_ws_upstream(
            client_ws,
            quic_target,
            &remote_token,
            priority,
            &tcp_addr,
            &full_path,
            &up_headers,
            &up_protos,
        )
        .await;
    })
}

fn build_ws_client_request(
    ws_url: &str,
    headers: &[(String, String)],
    protos: &[String],
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, String> {
    let mut req = ws_url
        .into_client_request()
        .map_err(|e| format!("invalid upstream websocket URL: {e}"))?;
    if !protos.is_empty() {
        let joined = protos.join(", ");
        if let Ok(hv) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&joined) {
            req.headers_mut().insert("Sec-WebSocket-Protocol", hv);
        }
    }
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            tokio_tungstenite::tungstenite::http::header::HeaderName::from_bytes(k.as_bytes()),
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(v),
        ) {
            req.headers_mut().insert(hn, hv);
        }
    }
    Ok(req)
}

async fn bridge_axum_and_tungstenite_ws<S>(
    mut client: WebSocket,
    upstream: tokio_tungstenite::WebSocketStream<S>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut up_tx, mut up_rx) = upstream.split();
    loop {
        tokio::select! {
            msg = client.recv() => match msg {
                Some(Ok(AxumWsMsg::Text(t))) => {
                    if up_tx.send(TungWsMsg::Text(t)).await.is_err() { break; }
                }
                Some(Ok(AxumWsMsg::Binary(d))) => {
                    if up_tx.send(TungWsMsg::Binary(d)).await.is_err() { break; }
                }
                Some(Ok(AxumWsMsg::Ping(d))) => {
                    if up_tx.send(TungWsMsg::Ping(d)).await.is_err() { break; }
                }
                Some(Ok(AxumWsMsg::Pong(d))) => {
                    if up_tx.send(TungWsMsg::Pong(d)).await.is_err() { break; }
                }
                Some(Ok(AxumWsMsg::Close(cf))) => {
                    let close = cf.map(|c| TungCloseFrame {
                        code: TungCloseCode::from(c.code),
                        reason: c.reason,
                    });
                    let _ = up_tx.send(TungWsMsg::Close(close)).await;
                    break;
                }
                _ => {
                    let _ = up_tx.send(TungWsMsg::Close(None)).await;
                    break;
                }
            },
            up_msg = up_rx.next() => match up_msg {
                Some(Ok(TungWsMsg::Text(t))) => {
                    if client.send(AxumWsMsg::Text(t)).await.is_err() { break; }
                }
                Some(Ok(TungWsMsg::Binary(d))) => {
                    if client.send(AxumWsMsg::Binary(d)).await.is_err() { break; }
                }
                Some(Ok(TungWsMsg::Ping(d))) => {
                    if client.send(AxumWsMsg::Ping(d)).await.is_err() { break; }
                }
                Some(Ok(TungWsMsg::Pong(d))) => {
                    if client.send(AxumWsMsg::Pong(d)).await.is_err() { break; }
                }
                Some(Ok(TungWsMsg::Close(cf))) => {
                    let close = cf.map(|c| CloseFrame {
                        code: u16::from(c.code),
                        reason: Cow::Owned(c.reason.into_owned()),
                    });
                    let _ = client.send(AxumWsMsg::Close(close)).await;
                    break;
                }
                Some(Ok(TungWsMsg::Frame(_))) => {}
                _ => break,
            }
        }
    }
}

async fn relay_ws_upstream(
    client: WebSocket,
    quic_target: Option<crate::federation_quic::QuicFederationTarget>,
    remote_token: &str,
    priority: u8,
    addr: &str,
    path: &str,
    headers: &[(String, String)],
    protos: &[String],
) {
    // 1. Primary path: RFC-6455 WebSocket directly over QUIC MuxTunnel (`OP_FED_TUNNEL_STREAM`),
    // eliminating TCP-over-TCP and SSH lane head-of-line blocking.
    if let Some(ref target) = quic_target {
        let meta = FedTunnelReqMeta {
            auth_token: remote_token.to_string(),
            mode: "local_http_raw".to_string(),
            session_id: None,
            port: None,
            host: None,
            priority,
        };
        if let Ok(quic_stream) = FederationQuicPool::global().open_tunnel_stream(target, meta).await {
            let ws_url = format!("ws://127.0.0.1{path}");
            if let Ok(req) = build_ws_client_request(&ws_url, headers, protos) {
                match tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio_tungstenite::client_async(req, quic_stream),
                )
                .await
                {
                    Ok(Ok((up_ws, _))) => {
                        bridge_axum_and_tungstenite_ws(client, up_ws).await;
                        return;
                    }
                    Ok(Err(e)) => {
                        FederationQuicPool::global().record_fallback();
                        tracing::debug!("QUIC WS handshake failed ({e}); falling back to TCP WS");
                    }
                    Err(_) => {
                        FederationQuicPool::global().record_fallback();
                        tracing::debug!("QUIC WS handshake timed out; falling back to TCP WS");
                    }
                }
            }
        } else {
            FederationQuicPool::global().record_fallback();
        }
    }

    // 2. Fallback path: RFC-6455 WebSocket over TCP/SSH tunnel via `tokio-tungstenite`.
    let ws_url = format!("ws://{addr}{path}");
    let req = match build_ws_client_request(&ws_url, headers, protos) {
        Ok(r) => r,
        Err(e) => {
            close_ws_with_handshake(client, 1011, &e).await;
            return;
        }
    };
    match tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok((up_ws, _))) => {
            bridge_axum_and_tungstenite_ws(client, up_ws).await;
        }
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(_))) => {
            close_ws_with_handshake(client, 1011, "upstream websocket rejected").await;
        }
        _ => {
            close_ws_with_handshake(client, 1011, "remote server unreachable").await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_servers_api::{router_with_manager as admin_router, ADMIN_PATH};
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn classifies_4_lanes_swaps_credentials_and_triggers_skills_sync() {
        assert_eq!(classify_http_lane(&Method::POST, "api/sessions/s1/files"), TunnelLane::Bulk);
        assert_eq!(classify_http_lane(&Method::GET, "api/sessions/s1/diffs/r1"), TunnelLane::Bulk);
        assert_eq!(classify_http_lane(&Method::GET, "api/sessions"), TunnelLane::Main);
        assert_eq!(classify_ws_lane("api/sessions/s1/events"), TunnelLane::Stream);
        assert_eq!(classify_ws_lane("api/sessions/s1/ports/8080/tunnel/ws"), TunnelLane::Surface);
        assert_eq!(classify_ws_lane("api/sessions/s1/terminal/ws"), TunnelLane::Main);
        assert!(should_sync_skills_pre_turn(&Method::POST, "api/sessions/s1/turns"));
        assert!(should_sync_skills_pre_turn(&Method::POST, "api/jobs/j1/run"));
        assert!(!should_sync_skills_pre_turn(&Method::GET, "api/sessions/s1/turns"));

        let mut h = HeaderMap::new();
        h.insert("x-agentsdock-token", HeaderValue::from_static("hub-tok"));
        h.insert("cookie", HeaderValue::from_static("sid=1"));
        h.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        let out = build_upstream_headers(&h, "remote-tok", false);
        assert!(out.iter().any(|(k, v)| k == "x-agentsdock-token" && v == "remote-tok"));
        assert!(!out.iter().any(|(k, _)| k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("x-forwarded-for")));
        assert_eq!(swap_token_query("a=1&token=old&b=2", "new"), "a=1&token=new&b=2");
        let (protos, echo) = rewrite_ws_protocols(&["agentsdock-events-v1".into(), "agentsdock-token.aHVi".into()], "rem");
        assert_eq!(echo.as_deref(), Some("agentsdock-token.aHVi"));
        assert!(protos.iter().any(|p| p == "agentsdock-token.cmVt"));
    }

    #[tokio::test]
    async fn end_to_end_http_credential_swap_auth_mismatch_timeout_and_ws_relay() {
        let up_tok = "remote-secret-token-0123456789abcdef";
        let up_app = Router::new()
            .route("/api/health", get(|h: HeaderMap| async move {
                if h.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) == Some("remote-secret-token-0123456789abcdef") { StatusCode::OK } else { StatusCode::UNAUTHORIZED }
            }))
            .route("/api/sessions/s1/turns", post(|h: HeaderMap| async move {
                Json(json!({ "seen_token": h.get("x-agentsdock-token").and_then(|v| v.to_str().ok()).unwrap_or("") }))
            }))
            .route("/api/slow", get(|| async { tokio::time::sleep(Duration::from_millis(300)).await; "slow" }))
            .route("/api/ws/echo", get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut s| async move {
                    if let Some(Ok(AxumWsMsg::Text(t))) = s.recv().await { let _ = s.send(AxumWsMsg::Text(format!("echo:{t}"))).await; }
                })
            }));
        let up_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_l.local_addr().unwrap();
        let up_srv = tokio::spawn(async move { let _ = axum::serve(up_l, up_app).await; });

        let dir = tempfile::tempdir().unwrap();
        let hub_tok = "hub-secret-token-0123456789abcdef0123";
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), hub_tok.into()).unwrap());
        let mgr = RemoteServerManager::new(store, dir.path().to_path_buf());
        let sync_hits = Arc::new(AtomicUsize::new(0));
        let hits_cl = sync_hits.clone();
        let tunnels = SshTunnelPool::new();
        let pstate = RemoteProxyState::with_skills_hook(mgr.clone(), tunnels.clone(), Arc::new(move |_| { hits_cl.fetch_add(1, Ordering::SeqCst); }), Duration::from_millis(120));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, admin_router(mgr).merge(router_with_state(pstate))).await; });
        let c = reqwest::Client::new();

        let good: Value = c.post(format!("http://{addr}{ADMIN_PATH}")).header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok})).send().await.unwrap().json().await.unwrap();
        let gid = good["id"].as_str().unwrap();
        let bad: Value = c.post(format!("http://{addr}{ADMIN_PATH}")).header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": "wrong-secret-token-0123456789abcdef00"})).send().await.unwrap().json().await.unwrap();
        let bid = bad["id"].as_str().unwrap();

        let turn: Value = c.post(format!("http://{addr}{PROXY_PREFIX}/{gid}/api/sessions/s1/turns")).header("X-AgentsDock-Token", hub_tok).send().await.unwrap().json().await.unwrap();
        assert_eq!(turn["seen_token"], up_tok);
        assert_eq!(sync_hits.load(Ordering::SeqCst), 1);

        let mm = c.get(format!("http://{addr}{PROXY_PREFIX}/{bid}/api/health")).header("X-AgentsDock-Token", hub_tok).send().await.unwrap();
        assert_eq!(mm.status(), 502);
        assert_eq!(mm.json::<Value>().await.unwrap()["detail"]["code"], "remote_auth_mismatch");

        let to = c.get(format!("http://{addr}{PROXY_PREFIX}/{gid}/api/slow")).header("X-AgentsDock-Token", hub_tok).send().await.unwrap();
        assert_eq!(to.status(), 504);
        assert_eq!(to.json::<Value>().await.unwrap()["detail"]["code"], "remote_timeout");

        // Real WS echo relay through proxy
        let mut ws_tcp = TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {PROXY_PREFIX}/{gid}/api/ws/echo HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nX-AgentsDock-Token: {hub_tok}\r\n\r\n");
        ws_tcp.write_all(req.as_bytes()).await.unwrap();
        let (mut hdr, mut b) = (Vec::new(), [0u8; 1]);
        while !hdr.ends_with(b"\r\n\r\n") { ws_tcp.read_exact(&mut b).await.unwrap(); hdr.push(b[0]); }
        assert!(String::from_utf8_lossy(&hdr).starts_with("HTTP/1.1 101"));
        let mask = [1u8, 2, 3, 4];
        let mut frame = vec![0x81, 0x82, mask[0], mask[1], mask[2], mask[3], b'h' ^ mask[0], b'i' ^ mask[1]];
        ws_tcp.write_all(&frame).await.unwrap();
        let mut rhdr = [0u8; 2];
        ws_tcp.read_exact(&mut rhdr).await.unwrap();
        frame = vec![0u8; (rhdr[1] & 0x7f) as usize];
        ws_tcp.read_exact(&mut frame).await.unwrap();
        assert_eq!(String::from_utf8(frame).unwrap(), "echo:hi");

        tunnels.mark_down(gid, TunnelLane::Main, "ssh closed");
        let unr = c.get(format!("http://{addr}{PROXY_PREFIX}/{gid}/api/health")).header("X-AgentsDock-Token", hub_tok).send().await.unwrap();
        assert_eq!(unr.status(), 502);
        assert_eq!(unr.json::<Value>().await.unwrap()["detail"]["code"], "remote_unreachable");

        srv.abort();
        up_srv.abort();
    }

    #[tokio::test]
    async fn two_hub_live_quic_mux_remote_proxy_credential_swap_and_http_fallback() {
        use crate::http_compat::build_router;
        use crate::quic_api::serve_quic_with_router;
        use agentsdock_proto::{QuicServer, QuicServerConfig};

        // Start Hub B (real Rust Hub: ServerStore + Axum HTTP router + QUIC server with router).
        let dir_b = tempfile::tempdir().unwrap();
        let db_b = dir_b.path().join("hub_b.sqlite3");
        let tok_b = "hub-b-federation-token-0123456789abcdef";
        let store_b = Arc::new(
            ServerStore::open(db_b.to_str().unwrap(), "Hub B".into(), tok_b.into()).unwrap(),
        );
        let http_l_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr_b = http_l_b.local_addr().unwrap();
        store_b.set_http_port(http_addr_b.port());
        let router_b = build_router(store_b.clone());
        let router_b_quic = router_b.clone();
        let http_srv_b = tokio::spawn(async move {
            let _ = axum::serve(http_l_b, router_b).await;
        });
        let quic_srv_b = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let quic_addr_b = quic_srv_b.local_addr().unwrap();
        let quic_fp_b = quic_srv_b.cert_fingerprint_sha256().to_string();
        store_b.set_quic_port(quic_addr_b.port());
        store_b.set_quic_cert_fingerprint(quic_fp_b.clone());
        let quic_task_b = tokio::spawn(serve_quic_with_router(
            quic_srv_b.clone(),
            store_b.clone(),
            Some(db_b),
            Some(router_b_quic),
        ));

        // Start Hub A (real Rust Hub with admin + remote proxy + QUIC server).
        let dir_a = tempfile::tempdir().unwrap();
        let db_a = dir_a.path().join("hub_a.sqlite3");
        let tok_a = "hub-a-federation-token-0123456789abcdef";
        let store_a = Arc::new(
            ServerStore::open(db_a.to_str().unwrap(), "Hub A".into(), tok_a.into()).unwrap(),
        );
        let http_l_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr_a = http_l_a.local_addr().unwrap();
        store_a.set_http_port(http_addr_a.port());
        let router_a = build_router(store_a.clone());
        let router_a_quic = router_a.clone();
        let http_srv_a = tokio::spawn(async move {
            let _ = axum::serve(http_l_a, router_a).await;
        });
        let quic_srv_a = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let quic_addr_a = quic_srv_a.local_addr().unwrap();
        let quic_fp_a = quic_srv_a.cert_fingerprint_sha256().to_string();
        store_a.set_quic_port(quic_addr_a.port());
        store_a.set_quic_cert_fingerprint(quic_fp_a);
        let quic_task_a = tokio::spawn(serve_quic_with_router(
            quic_srv_a.clone(),
            store_a.clone(),
            Some(db_a),
            Some(router_a_quic),
        ));

        let client = reqwest::Client::new();

        // 1. Register Hub B on Hub A with QUIC port + cert fingerprint (pointing ssh_host at a
        //    non-HTTP SSH alias with an unused local_port so traffic MUST travel via QUIC MuxTunnel!).
        let reg_good: Value = client
            .post(format!("http://{http_addr_a}{ADMIN_PATH}"))
            .header("X-AgentsDock-Token", tok_a)
            .json(&json!({
                "name": "Hub B QUIC",
                "ssh_host": "oci@hub-b-pod",
                "install_dir": "~/.agentsdock-server",
                "remote_port": http_addr_b.port(),
                "token": tok_b,
                "quic_host": "127.0.0.1",
                "quic_port": quic_addr_b.port(),
                "quic_cert_fingerprint": quic_fp_b,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let good_id = reg_good["id"].as_str().unwrap().to_string();
        assert_eq!(reg_good["transport_status"], "quic_mux");

        // Verify remote status reports quic_mux and live Hub B health over QUIC.
        let status_body: Value = client
            .get(format!("http://{http_addr_a}{ADMIN_PATH}/{good_id}/status"))
            .header("X-AgentsDock-Token", tok_a)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status_body["transport_status"], "quic_mux");
        assert_eq!(status_body["tunnel"]["transport_status"], "quic_mux");
        assert_eq!(status_body["health"]["server_name"], "Hub B");

        // 2. Proxy GET /api/health through Hub A -> Hub B over QUIC MuxTunnel.
        let health_resp = client
            .get(format!("http://{http_addr_a}{PROXY_PREFIX}/{good_id}/api/health"))
            .header("Authorization", format!("Bearer {tok_a}"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
        assert_eq!(
            health_resp
                .headers()
                .get(PROXY_TRANSPORT_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("quic-mux")
        );
        let health_json: Value = health_resp.json().await.unwrap();
        assert_eq!(health_json["server_name"], "Hub B");

        // 3. Proxy POST /api/sessions through Hub A -> Hub B over QUIC MuxTunnel (credential swap!).
        let create_resp = client
            .post(format!("http://{http_addr_a}{PROXY_PREFIX}/{good_id}/api/sessions"))
            .header("X-AgentsDock-Token", tok_a)
            .json(&json!({ "title": "Federated Over QUIC", "backend": "claude" }))
            .send()
            .await
            .unwrap();
        assert!(
            create_resp.status() == StatusCode::OK || create_resp.status() == StatusCode::CREATED,
            "unexpected status: {}",
            create_resp.status()
        );
        assert_eq!(
            create_resp
                .headers()
                .get(PROXY_TRANSPORT_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("quic-mux")
        );
        let created_sess: Value = create_resp.json().await.unwrap();
        let created_sid = created_sess["id"].as_str().unwrap();
        let persisted_b = store_b.get_session(created_sid).unwrap().unwrap();
        assert_eq!(persisted_b.title, "Federated Over QUIC");

        // 4. Reject bad Hub A client token with 401.
        let bad_hub_tok = client
            .get(format!("http://{http_addr_a}{PROXY_PREFIX}/{good_id}/api/health"))
            .header("X-AgentsDock-Token", "wrong-hub-a-token")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_hub_tok.status(), StatusCode::UNAUTHORIZED);

        // 5. Reject bad Hub B remote token over QUIC with 502 remote_auth_mismatch.
        let reg_bad: Value = client
            .post(format!("http://{http_addr_a}{ADMIN_PATH}"))
            .header("X-AgentsDock-Token", tok_a)
            .json(&json!({
                "name": "Hub B Bad Token",
                "ssh_host": "oci@hub-b-bad",
                "install_dir": "~/.agentsdock-server",
                "remote_port": http_addr_b.port(),
                "token": "wrong-hub-b-token-0123456789abcdef0123",
                "quic_host": "127.0.0.1",
                "quic_port": quic_addr_b.port(),
                "quic_cert_fingerprint": quic_fp_b,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let bad_id = reg_bad["id"].as_str().unwrap();
        let bad_resp = client
            .post(format!("http://{http_addr_a}{PROXY_PREFIX}/{bad_id}/api/sessions"))
            .header("X-AgentsDock-Token", tok_a)
            .json(&json!({ "title": "Should Fail", "backend": "claude" }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            bad_resp
                .headers()
                .get(PROXY_TRANSPORT_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("quic-mux")
        );
        let bad_json: Value = bad_resp.json().await.unwrap();
        assert_eq!(bad_json["detail"]["code"], "remote_auth_mismatch");

        // 6. Transparent fallback to HTTP when QUIC target is unreachable / handshake rejected!
        let reg_fallback: Value = client
            .post(format!("http://{http_addr_a}{ADMIN_PATH}"))
            .header("X-AgentsDock-Token", tok_a)
            .json(&json!({
                "name": "Hub B Fallback",
                "ssh_host": format!("http://{http_addr_b}"),
                "install_dir": "~/.agentsdock-server",
                "remote_port": http_addr_b.port(),
                "token": tok_b,
                "quic_host": "127.0.0.1",
                "quic_port": quic_addr_b.port(),
                "quic_cert_fingerprint": "00".repeat(32),
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let fb_id = reg_fallback["id"].as_str().unwrap();
        let fb_before = FederationQuicPool::global().stats().fallback_count;
        let fb_resp = client
            .get(format!("http://{http_addr_a}{PROXY_PREFIX}/{fb_id}/api/health"))
            .header("X-AgentsDock-Token", tok_a)
            .send()
            .await
            .unwrap();
        assert_eq!(fb_resp.status(), StatusCode::OK);
        assert_eq!(
            fb_resp
                .headers()
                .get(PROXY_TRANSPORT_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("http-tunnel")
        );
        let fb_json: Value = fb_resp.json().await.unwrap();
        assert_eq!(fb_json["server_name"], "Hub B");
        assert!(FederationQuicPool::global().stats().fallback_count > fb_before);

        // 7. Remote WebSocket proxy over QUIC MuxTunnel (`OP_FED_TUNNEL_STREAM` + RFC-6455 tokio-tungstenite).
        let mut ws_req = format!(
            "ws://{http_addr_a}{PROXY_PREFIX}/{good_id}/api/session-summaries/events?token={tok_a}"
        )
        .into_client_request()
        .unwrap();
        ws_req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            "agentsdock-session-summaries-v3".parse().unwrap(),
        );
        let (mut ws_stream, ws_resp) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
        assert_eq!(ws_resp.status().as_u16(), 101);
        // Receiving initial `folder_order` frame confirms Hub A -> Hub B QUIC MuxTunnel WS handshake & subscription completed.
        let init_ws = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match init_ws {
            TungWsMsg::Text(txt) => assert!(txt.contains("folder_order"), "unexpected init frame: {txt}"),
            other => panic!("expected folder_order text frame, got {other:?}"),
        }
        let live_b = store_b
            .create_session(None, "Live Remote QUIC WS".into(), agentsdock_proto::Backend::Claude, None, None, None, None)
            .unwrap();
        let first_ws = tokio::time::timeout(Duration::from_secs(3), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match first_ws {
            TungWsMsg::Text(txt) => assert!(txt.contains(&live_b.id), "unexpected ws frame: {txt}"),
            other => panic!("expected text frame, got {other:?}"),
        }
        let _ = ws_stream.close(None).await;

        quic_srv_a.close();
        quic_srv_b.close();
        quic_task_a.abort();
        quic_task_b.abort();
        http_srv_a.abort();
        http_srv_b.abort();
    }

    #[tokio::test]
    async fn delete_goal_proxy_avoids_chunked_empty_body_and_redacts_internal_tunnel_url_on_error() {
        use axum::routing::delete;
        let up_tok = "remote-secret-token-0123456789abcdef";
        let up_app = Router::new()
            .route("/api/sessions/s1/gemini/goal", delete(|h: HeaderMap| async move {
                Json(json!({
                    "accepted": true,
                    "cl": h.get("content-length").and_then(|v| v.to_str().ok()),
                    "te": h.get("transfer-encoding").and_then(|v| v.to_str().ok()),
                }))
            }))
            .route("/api/sessions/s_slow/gemini/goal", delete(|| async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                Json(json!({ "accepted": true }))
            }));
        let up_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_l.local_addr().unwrap();
        let up_srv = tokio::spawn(async move { let _ = axum::serve(up_l, up_app).await; });

        let dir = tempfile::tempdir().unwrap();
        let hub_tok = "hub-secret-token-0123456789abcdef0123";
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), hub_tok.into()).unwrap());
        let mgr = RemoteServerManager::new(store, dir.path().to_path_buf());
        let tunnels = SshTunnelPool::new();
        // 1. Default RemoteProxyState::new has no hardcoded 30s total request timeout (matching Python).
        let default_state = RemoteProxyState::new(mgr.clone());
        assert!(default_state.request_timeout.is_none());
        let l_def = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_def = l_def.local_addr().unwrap();
        let srv_def = tokio::spawn(async move { let _ = axum::serve(l_def, admin_router(mgr.clone()).merge(router_with_state(default_state))).await; });

        let c = reqwest::Client::new();
        let good: Value = c.post(format!("http://{addr_def}{ADMIN_PATH}")).header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok}))
            .send().await.unwrap().json().await.unwrap();
        let gid = good["id"].as_str().unwrap();

        // Bodyless DELETE without Content-Length must NOT add `Transfer-Encoding: chunked`.
        let r1: Value = c.delete(format!("http://{addr_def}{PROXY_PREFIX}/{gid}/api/sessions/s1/gemini/goal"))
            .header("X-AgentsDock-Token", hub_tok)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(r1["accepted"], true);
        assert!(r1["te"].is_null(), "bodyless DELETE must not send Transfer-Encoding: chunked: {r1}");

        // Bodyless DELETE with explicit Content-Length: 0 also succeeds without chunked framing.
        let r2: Value = c.delete(format!("http://{addr_def}{PROXY_PREFIX}/{gid}/api/sessions/s1/gemini/goal"))
            .header("X-AgentsDock-Token", hub_tok)
            .header("Content-Length", "0")
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(r2["accepted"], true);
        assert!(r2["te"].is_null());

        // Slow DELETE succeeds through default proxy state (no premature proxy read timeout).
        let r_slow = c.delete(format!("http://{addr_def}{PROXY_PREFIX}/{gid}/api/sessions/s_slow/gemini/goal"))
            .header("X-AgentsDock-Token", hub_tok)
            .send().await.unwrap();
        assert_eq!(r_slow.status(), StatusCode::OK);

        // 2. When an explicit timeout is configured and expires, the error must never leak `127.0.0.1:<port>`
        //    or raw `reqwest` `"error sending request for url (...)"`.
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Arc::new(ServerStore::open(dir2.path().join("s2.sqlite3").to_str().unwrap(), "hub2".into(), hub_tok.into()).unwrap());
        let mgr2 = RemoteServerManager::new(store2, dir2.path().to_path_buf());
        let timed_state = RemoteProxyState::with_skills_hook(mgr2.clone(), tunnels, Arc::new(|_| {}), Duration::from_millis(80));
        let l_to = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_to = l_to.local_addr().unwrap();
        let srv_to = tokio::spawn(async move { let _ = axum::serve(l_to, admin_router(mgr2).merge(router_with_state(timed_state))).await; });

        let reg2: Value = c.post(format!("http://{addr_to}{ADMIN_PATH}")).header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok}))
            .send().await.unwrap().json().await.unwrap();
        let gid2 = reg2["id"].as_str().unwrap();

        let r_to = c.delete(format!("http://{addr_to}{PROXY_PREFIX}/{gid2}/api/sessions/s_slow/gemini/goal"))
            .header("X-AgentsDock-Token", hub_tok)
            .send().await.unwrap();
        assert_eq!(r_to.status(), StatusCode::GATEWAY_TIMEOUT);
        let to_body: Value = r_to.json().await.unwrap();
        assert_eq!(to_body["detail"]["code"], "remote_timeout");
        let to_msg = to_body["detail"]["message"].as_str().unwrap_or("");
        assert!(!to_msg.contains("127.0.0.1"), "proxy timeout must not leak internal loopback URL: {to_msg}");
        assert!(!to_msg.contains("error sending request for url"), "proxy timeout must use clear message: {to_msg}");
        assert!(to_msg.contains("timed out") && to_msg.contains("/api/sessions/s_slow/gemini/goal"), "unexpected timeout message: {to_msg}");

        // 3. Connect failure on a closed loopback port must return 502 `remote_unreachable` without
        //    leaking `http://127.0.0.1:<port>` or raw `reqwest` `"error sending request for url (...)"`.
        let closed_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed_l.local_addr().unwrap();
        drop(closed_l);
        let dead_reg: Value = c.post(format!("http://{addr_to}{ADMIN_PATH}")).header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{closed_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok}))
            .send().await.unwrap().json().await.unwrap();
        let dead_id = dead_reg["id"].as_str().unwrap();
        let r_unr = c.delete(format!("http://{addr_to}{PROXY_PREFIX}/{dead_id}/api/sessions/s1/gemini/goal"))
            .header("X-AgentsDock-Token", hub_tok)
            .send().await.unwrap();
        assert_eq!(r_unr.status(), StatusCode::BAD_GATEWAY);
        let unr_body: Value = r_unr.json().await.unwrap();
        assert_eq!(unr_body["detail"]["code"], "remote_unreachable");
        let unr_msg = unr_body["detail"]["message"].as_str().unwrap_or("");
        assert!(!unr_msg.contains("127.0.0.1"), "proxy connect error must not leak internal loopback URL: {unr_msg}");
        assert!(!unr_msg.contains("error sending request for url"), "proxy connect error must use clear message: {unr_msg}");
        assert!(unr_msg.contains("/api/sessions/s1/gemini/goal"), "unexpected connect error message: {unr_msg}");

        srv_def.abort();
        srv_to.abort();
        up_srv.abort();
    }

    #[tokio::test]
    async fn remote_proxy_preserves_accept_encoding_and_gzip_passthrough() {
        use axum::middleware;
        use flate2::read::GzDecoder;
        use std::io::Read;

        let up_tok = "remote-gzip-token-0123456789abcdef";
        let payload = format!("<!doctype html><html><body>{}</body></html>", "<p>remote trajectory frame</p>\n".repeat(2000));
        let payload_up = payload.clone();
        let up_app = Router::new()
            .route("/api/health", get(|| async { StatusCode::OK }))
            .route("/api/sessions/s1/files/f1", get(move |h: HeaderMap| {
                let body = payload_up.clone();
                async move {
                    let ae = h.get("accept-encoding").and_then(|v| v.to_str().ok()).map(str::to_string);
                    crate::auth_middleware::gzip_buffered_response(
                        ae.as_deref(),
                        "text/html; charset=utf-8",
                        body.into_bytes(),
                        Vec::new(),
                    )
                }
            }));
        let up_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_l.local_addr().unwrap();
        let up_srv = tokio::spawn(async move { let _ = axum::serve(up_l, up_app).await; });

        let dir = tempfile::tempdir().unwrap();
        let hub_tok = "hub-gzip-token-0123456789abcdef012345";
        let store = Arc::new(ServerStore::open(dir.path().join("gzp.sqlite3").to_str().unwrap(), "hub".into(), hub_tok.into()).unwrap());
        let mgr = RemoteServerManager::new(store.clone(), dir.path().to_path_buf());
        let pstate = RemoteProxyState::with_skills_hook(mgr.clone(), SshTunnelPool::new(), Arc::new(|_| {}), Duration::from_secs(5));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let hub_app = admin_router(mgr)
            .merge(router_with_state(pstate))
            .layer(middleware::from_fn_with_state(store, crate::http_compat::global_security_and_framing_middleware));
        let srv = tokio::spawn(async move { let _ = axum::serve(l, hub_app).await; });

        let raw = reqwest::Client::builder().no_gzip().build().unwrap();
        let reg: Value = raw.post(format!("http://{addr}{ADMIN_PATH}"))
            .header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok}))
            .send().await.unwrap().json().await.unwrap();
        let rid = reg["id"].as_str().unwrap();

        let resp = raw.get(format!("http://{addr}{PROXY_PREFIX}/{rid}/api/sessions/s1/files/f1"))
            .header("X-AgentsDock-Token", hub_tok)
            .header("Accept-Encoding", "gzip, deflate")
            .send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()), Some("gzip"));
        assert_eq!(resp.headers().get("x-uncompressed-length").and_then(|v| v.to_str().ok()), Some(payload.len().to_string().as_str()));
        let wire_cl: usize = resp.headers().get("content-length").unwrap().to_str().unwrap().parse().unwrap();
        let wire = resp.bytes().await.unwrap();
        assert_eq!(wire_cl, wire.len());
        assert!(wire.len() < payload.len() / 5, "proxied gzip response must stay compressed end-to-end");
        let mut decoded = String::new();
        GzDecoder::new(&wire[..]).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, payload);

        srv.abort();
        up_srv.abort();
    }

    #[tokio::test]
    async fn read_proxy_reuses_keepalive_past_write_timeout_and_retries_stale_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let accepted_conns = Arc::new(AtomicUsize::new(0));
        let get_reqs = Arc::new(AtomicUsize::new(0));
        let post_reqs = Arc::new(AtomicUsize::new(0));
        let drop_next_get_on_reused = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        let ac_cl = accepted_conns.clone();
        let gr_cl = get_reqs.clone();
        let pr_cl = post_reqs.clone();
        let drop_cl = drop_next_get_on_reused.clone();

        let up_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let conn_id = ac_cl.fetch_add(1, Ordering::SeqCst) + 1;
                let gr = gr_cl.clone();
                let pr = pr_cl.clone();
                let drop_flag = drop_cl.clone();
                tokio::spawn(async move {
                    let mut req_on_conn = 0usize;
                    let mut buf = vec![0u8; 8192];
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else { break };
                        if n == 0 { break; }
                        req_on_conn += 1;
                        let head = String::from_utf8_lossy(&buf[..n]);
                        if head.starts_with("POST ") {
                            pr.fetch_add(1, Ordering::SeqCst);
                            // Simulate upstream dropping socket after receiving write: proxy must NOT retry.
                            let _ = stream.shutdown().await;
                            break;
                        }
                        if req_on_conn > 1 && drop_flag.swap(false, Ordering::SeqCst) {
                            // Simulate remote closing a reused keepalive socket as a read arrives.
                            let _ = stream.shutdown().await;
                            break;
                        }
                        let g = gr.fetch_add(1, Ordering::SeqCst) + 1;
                        let body = format!(r#"{{"ok":true,"conn":{conn_id},"get":{g}}}"#);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nKeep-Alive: timeout=75\r\nConnection: keep-alive\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err() { break; }
                    }
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let hub_tok = "hub-secret-token-0123456789abcdef0123";
        let up_tok = "up-secret-token-0123456789abcdef01234";
        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), hub_tok.into()).unwrap());
        let mgr = RemoteServerManager::new(store, dir.path().to_path_buf());
        let pstate = RemoteProxyState::new(mgr.clone());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(l, admin_router(mgr).merge(router_with_state(pstate))).await;
        });

        let c = reqwest::Client::new();
        let reg: Value = c.post(format!("http://{hub_addr}{ADMIN_PATH}"))
            .header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"ssh_host": format!("http://{up_addr}"), "install_dir": "~/.agentsdock-server", "remote_port": 7850, "token": up_tok}))
            .send().await.unwrap().json().await.unwrap();
        let rid = reg["id"].as_str().unwrap();

        // 1. Two GETs spaced past WRITE_KEEPALIVE_TIMEOUT (2s) must reuse the single 30s read socket.
        let r1: Value = c.get(format!("http://{hub_addr}{PROXY_PREFIX}/{rid}/api/sessions"))
            .header("X-AgentsDock-Token", hub_tok).send().await.unwrap().json().await.unwrap();
        assert_eq!(r1["conn"], 1);
        tokio::time::sleep(Duration::from_millis(2200)).await;
        let r2: Value = c.get(format!("http://{hub_addr}{PROXY_PREFIX}/{rid}/api/sessions"))
            .header("X-AgentsDock-Token", hub_tok).send().await.unwrap().json().await.unwrap();
        assert_eq!(r2["conn"], 1, "GET past 2s must reuse 30s read_http keepalive connection");
        assert_eq!(accepted_conns.load(Ordering::SeqCst), 1);

        // 2. A GET hitting a closed pooled keepalive socket transparently retries once and succeeds.
        drop_next_get_on_reused.store(true, Ordering::SeqCst);
        let r3: Value = c.get(format!("http://{hub_addr}{PROXY_PREFIX}/{rid}/api/sessions"))
            .header("X-AgentsDock-Token", hub_tok).send().await.unwrap().json().await.unwrap();
        assert_eq!(r3["ok"], true);
        assert_eq!(r3["conn"], 2, "retried GET must open a fresh upstream connection");
        assert_eq!(get_reqs.load(Ordering::SeqCst), 3);

        // 3. A POST whose upstream socket drops must NEVER retry (exact single attempt -> 502).
        let r_post = c.post(format!("http://{hub_addr}{PROXY_PREFIX}/{rid}/api/sessions/s1/turns"))
            .header("X-AgentsDock-Token", hub_tok)
            .json(&json!({"prompt": "hi"}))
            .send().await.unwrap();
        assert_eq!(r_post.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(post_reqs.load(Ordering::SeqCst), 1, "writes must never be retried after dispatch");

        srv.abort();
        up_task.abort();
    }
}
