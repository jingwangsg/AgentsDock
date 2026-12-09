//! Native auth realms, constant-time token comparison, global JSON error envelope,
//! pre-parse strict JSON framing, ETag/compression predicates, CORS, and unsafe-mutation gate.

use crate::config::agentsdock_setting;
use crate::store::ServerStore;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Arc;
use uuid::Uuid;

/// Constant-time equality comparison via fixed-width SHA-256 digest XOR + length check.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let (da, db) = (Sha256::digest(a), Sha256::digest(b));
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= da[i] ^ db[i];
    }
    (diff == 0) & ((a.len() ^ b.len()) == 0)
}

pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    constant_time_eq(a.as_bytes(), b.as_bytes())
}

// ============================================================================
// Global FastAPI / Team Hub JSON Error Envelope (`A-12`)
// ============================================================================

#[derive(Debug, Clone, Serialize)]
pub struct ValidationErrorItem {
    pub loc: Vec<Value>,
    #[serde(rename = "type")]
    pub err_type: String,
    pub msg: String,
}

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub body: Value,
}

impl ApiError {
    pub fn detail(status: StatusCode, msg: impl Into<String>) -> Self { Self { status, body: json!({ "detail": msg.into() }) } }
    pub fn detail_value(status: StatusCode, detail: Value) -> Self { Self { status, body: json!({ "detail": detail }) } }
    pub fn not_found() -> Self { Self::detail(StatusCode::NOT_FOUND, "Not Found") }
    pub fn unauthorized() -> Self { Self::detail(StatusCode::UNAUTHORIZED, "unauthorized") }
    pub fn forbidden() -> Self { Self::detail(StatusCode::FORBIDDEN, "forbidden") }
    pub fn hub_error(status: StatusCode, code: &str, message: impl Into<String>) -> Self { Self { status, body: json!({ "error": { "code": code, "message": message.into() } }) } }
    pub fn hub_not_found() -> Self { Self::hub_error(StatusCode::NOT_FOUND, "not_found", "Resource not found") }
    pub fn hub_maintenance() -> Self { Self::hub_error(StatusCode::SERVICE_UNAVAILABLE, "hub_maintenance", "Team Hub is unavailable during server maintenance") }
    pub fn stale_latest_seq(expected: i64, latest: i64) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "stale_latest_seq", "message": "Session changed since the rewind preview was prepared.", "expected_latest_seq": expected, "latest_seq": latest })) }
    pub fn rewind_provider_busy(retry_after_seconds: u64, msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "rewind_provider_busy", "message": msg.into(), "retry_after_seconds": retry_after_seconds })) }
    pub fn pin_revision_conflict(expected: u64, current: u64) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "pin_revision_conflict", "message": "Timeline pins changed concurrently; reload and retry.", "expected_revision": expected, "current_revision": current })) }
    pub fn git_stale_revision(expected: &str, current: &str) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "git_stale_revision", "message": "Git repository state changed since last snapshot.", "expected_revision": expected, "current_revision": current })) }
    /// Matches client branch `detail.error_code === "server_update_pending"`.
    pub fn server_update_pending(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "error_code": "server_update_pending", "message": msg.into() })) }
    pub fn server_update_channel_conflict(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "server_update_channel_conflict", "message": msg.into(), "retryable": false })) }
    pub fn server_force_update_changed(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "server_force_update_changed", "message": msg.into(), "retryable": false })) }
    pub fn server_force_update_busy(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::SERVICE_UNAVAILABLE, json!({ "code": "server_force_update_busy", "message": msg.into(), "retryable": true })) }
    pub fn server_restarting() -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "server_restarting", "message": "AgentsServer is restarting and is not accepting server changes.", "action": "Wait for the server to reconnect, then retry.", "retryable": true })) }
    pub fn server_update_preparing() -> Self { Self::detail(StatusCode::CONFLICT, "AgentsServer is preparing a managed update") }
    pub fn server_force_update_armed() -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "server_force_update_armed", "message": "AgentsServer is restarting to apply a confirmed force update and is not accepting server changes.", "action": "Wait for the managed update to finish, then retry.", "retryable": true })) }
    pub fn workspace_file_conflict(msg: impl Into<String>, current_revision: Option<&str>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "workspace_file_conflict", "message": msg.into(), "current_revision": current_revision })) }
    pub fn workspace_permission_denied(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::FORBIDDEN, json!({ "code": "workspace_permission_denied", "message": msg.into() })) }
    pub fn route_revision_conflict(expected: u64, current: u64) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "route_revision_conflict", "message": "Route revision conflict.", "expected_revision": expected, "current_revision": current })) }
    pub fn route_revision_conflict_with_route(expected: u64, current: Option<u64>, current_route: Value) -> Self {
        Self::detail_value(
            StatusCode::CONFLICT,
            json!({
                "code": "route_revision_conflict",
                "message": "Route revision conflict.",
                "expected_revision": expected,
                "current_revision": current,
                "current_route": current_route,
            }),
        )
    }
    pub fn force_send_delivery_uncertain(msg: impl Into<String>) -> Self { Self::detail_value(StatusCode::CONFLICT, json!({ "code": "force_send_delivery_uncertain", "message": msg.into(), "delivery_uncertain": true })) }
    pub fn claude_mcp_error(status: StatusCode, code: &str, msg: impl Into<String>) -> Self { Self::detail_value(status, json!({ "code": code, "message": msg.into() })) }
    pub fn remote_error(status: StatusCode, code: &str, msg: impl Into<String>, retryable: bool) -> Self { Self::detail_value(status, json!({ "code": code, "message": msg.into(), "retryable": retryable })) }
    pub fn validation_422(items: Vec<ValidationErrorItem>) -> Self { Self::detail_value(StatusCode::UNPROCESSABLE_ENTITY, json!(items)) }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

// ============================================================================
// 4 Distinct Native Auth Realms + CSRF & WS Subprotocol Auth (`A-04`)
// ============================================================================

fn has_browser_ambient_headers(headers: &HeaderMap) -> bool {
    headers.keys().any(|k| matches!(k.as_str(), "origin" | "cookie") || k.as_str().starts_with("sec-fetch-"))
}

pub(crate) fn has_query_token(raw_query: Option<&str>) -> bool {
    raw_query.is_some_and(|q| q.split('&').any(|p| p.split('=').next().unwrap_or("").eq_ignore_ascii_case("token")))
}

fn decoded_exact_header_secret(val: &HeaderValue) -> Option<&str> {
    let s = val.to_str().ok()?;
    (!s.is_empty() && s.is_ascii() && !s.chars().any(|c| c.is_whitespace())).then_some(s)
}

/// Realm 1: single `X-AgentsDock-Token` OR `X-ZenithDock-Token` (reject `Authorization`, `Cookie`,
/// `?token=`, duplicates, browser CSRF headers, `OPTIONS`).
pub fn require_native_admin_control(
    store: &ServerStore,
    method: &Method,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<(), ApiError> {
    if *method == Method::OPTIONS || has_browser_ambient_headers(headers) {
        return Err(ApiError::forbidden());
    }
    if !store.has_auth_token() {
        return Err(ApiError::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "This administrative control requires authenticated AgentsServer mode",
        ));
    }
    if has_query_token(raw_query) || headers.contains_key(header::AUTHORIZATION) || headers.contains_key(header::COOKIE) {
        return Err(ApiError::unauthorized());
    }
    let vals: Vec<&HeaderValue> = headers
        .get_all("x-agentsdock-token")
        .iter()
        .chain(headers.get_all("x-zenithdock-token").iter())
        .collect();
    if vals.len() != 1 {
        return Err(ApiError::unauthorized());
    }
    let candidate = decoded_exact_header_secret(vals[0]).ok_or_else(ApiError::unauthorized)?;
    if !store.authorize_token(Some(candidate)) {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

/// Realm 2: ONLY single `X-AgentsDock-Token` (reject `X-ZenithDock-Token`, `Cookie`, `?token=`,
/// duplicates, browser CSRF headers, `OPTIONS`; reserves `Authorization` for Team Hub JWT).
pub fn require_secure_peer_control(
    store: &ServerStore,
    method: &Method,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<(), ApiError> {
    if *method == Method::OPTIONS || has_browser_ambient_headers(headers) {
        return Err(ApiError::forbidden());
    }
    if !store.has_auth_token() {
        return Err(ApiError::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Secure peer transport requires authenticated AgentsServer mode",
        ));
    }
    if has_query_token(raw_query) || headers.contains_key("x-zenithdock-token") || headers.contains_key(header::COOKIE) {
        return Err(ApiError::unauthorized());
    }
    let vals: Vec<&HeaderValue> = headers.get_all("x-agentsdock-token").iter().collect();
    if vals.len() != 1 {
        return Err(ApiError::unauthorized());
    }
    let candidate = decoded_exact_header_secret(vals[0]).ok_or_else(ApiError::unauthorized)?;
    if !store.authorize_token(Some(candidate)) {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

/// Realm 3: single `Authorization: Bearer <tok>` OR `X-AgentsDock-Token` OR `X-ZenithDock-Token` (`/api/admin/restart`).
pub fn require_restart_header_auth(
    store: &ServerStore,
    method: &Method,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<(), ApiError> {
    let bad_sec_fetch = headers.iter().any(|(k, v)| match k.as_str() {
        "sec-fetch-site" => v.to_str().map_or(true, |s| !s.trim().eq_ignore_ascii_case("none")),
        n => n.starts_with("sec-fetch-"),
    });
    if *method == Method::OPTIONS || headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE) || bad_sec_fetch {
        return Err(ApiError::forbidden());
    }
    if !store.has_auth_token() {
        return Err(ApiError::detail_value(StatusCode::SERVICE_UNAVAILABLE, json!({
            "code": "server_restart_auth_required",
            "message": "Server restart requires authenticated AgentsServer mode.",
            "retryable": false,
        })));
    }
    let unauth = || ApiError::detail_value(StatusCode::UNAUTHORIZED, json!({
        "code": "server_restart_unauthorized",
        "message": "Server restart requires an access token in an authorization header.",
        "retryable": false,
    }));
    if has_query_token(raw_query) {
        return Err(unauth());
    }
    let mut entries = Vec::new();
    for name in ["authorization", "x-agentsdock-token", "x-zenithdock-token"] {
        for v in headers.get_all(name) {
            entries.push((name, v));
        }
    }
    if entries.len() != 1 {
        return Err(unauth());
    }
    let (name, raw) = entries[0];
    let candidate = if name == "authorization" {
        let s = raw.to_str().map_err(|_| unauth())?;
        let (scheme, rest) = s.split_once(' ').ok_or_else(unauth)?;
        if !scheme.eq_ignore_ascii_case("bearer") || rest.is_empty() || rest.chars().any(|c| c.is_whitespace()) {
            return Err(unauth());
        }
        rest
    } else {
        decoded_exact_header_secret(raw).ok_or_else(unauth)?
    };
    if !store.authorize_token(Some(candidate)) {
        return Err(unauth());
    }
    Ok(())
}

/// Realm 4: ONLY single `Authorization: Bearer <token>` (`POST /api/admin/team-hub/bootstrap-proof`).
pub fn require_bearer_only_auth(
    store: &ServerStore,
    method: &Method,
    headers: &HeaderMap,
    raw_query: Option<&str>,
) -> Result<(), ApiError> {
    if *method == Method::OPTIONS || has_browser_ambient_headers(headers) {
        return Err(ApiError::forbidden());
    }
    if !store.has_auth_token() {
        return Err(ApiError::detail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Team Hub bootstrap proof issuance requires authenticated AgentsServer mode",
        ));
    }
    if has_query_token(raw_query)
        || headers.contains_key("x-agentsdock-token")
        || headers.contains_key("x-zenithdock-token")
        || headers.contains_key(header::COOKIE)
    {
        return Err(ApiError::unauthorized());
    }
    let vals: Vec<&HeaderValue> = headers.get_all(header::AUTHORIZATION).iter().collect();
    if vals.len() != 1 {
        return Err(ApiError::unauthorized());
    }
    let raw = vals[0].to_str().map_err(|_| ApiError::unauthorized())?;
    let candidate = raw.strip_prefix("Bearer ").ok_or_else(ApiError::unauthorized)?;
    if candidate.is_empty() || !candidate.is_ascii() || candidate.chars().any(|c| c.is_whitespace()) {
        return Err(ApiError::unauthorized());
    }
    if !store.authorize_token(Some(candidate)) {
        return Err(ApiError::unauthorized());
    }
    Ok(())
}

/// When auth token is unset, forbid cross-origin browser requests to `/api/surfaces*` and
/// `/api/sessions/*/terminal*`, exempting `http(s)://agentsdock.invalid`.
pub fn unauthenticated_surface_or_terminal_browser_forbidden(
    has_auth_token: bool,
    path: &str,
    headers: &HeaderMap,
) -> bool {
    if has_auth_token || !is_surface_or_terminal_path(path) {
        return false;
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase());
    if matches!(origin.as_deref(), Some("http://agentsdock.invalid") | Some("https://agentsdock.invalid")) {
        return false;
    }
    origin.is_some()
        || headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.trim().eq_ignore_ascii_case("none"))
}

pub fn is_surface_or_terminal_path(path: &str) -> bool {
    path == "/api/surfaces"
        || path.starts_with("/api/surfaces/")
        || path
            .strip_prefix("/api/sessions/")
            .and_then(|r| r.split_once('/'))
            .is_some_and(|(_, tail)| tail == "terminal" || tail.starts_with("terminal/"))
}

/// Extract base64url-only `agentsdock-token.<b64>` from `Sec-WebSocket-Protocol` headers.
/// NEVER accepted on plain HTTP routes.
pub fn extract_ws_subprotocol_token(headers: &HeaderMap) -> Option<(String, String)> {
    for hdr in headers.get_all("sec-websocket-protocol") {
        let Ok(raw) = hdr.to_str() else { continue };
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let Some(encoded) = part.strip_prefix("agentsdock-token.") else { continue };
            if let Some(bytes) = decode_base64url_strict(encoded) {
                if let Ok(token) = String::from_utf8(bytes) {
                    if !token.is_empty() {
                        return Some((part.to_string(), token));
                    }
                }
            }
        }
    }
    None
}

/// Echo `endpoint_protocol` if offered, else echo matching token subprotocol for legacy token-only WS clients.
pub fn select_ws_subprotocol(
    headers: &HeaderMap,
    endpoint_protocol: Option<&str>,
    expected_token: Option<&str>,
) -> Option<String> {
    if let Some(ep) = endpoint_protocol {
        for hdr in headers.get_all("sec-websocket-protocol") {
            if hdr.to_str().is_ok_and(|r| r.split(',').map(str::trim).any(|p| p == ep)) {
                return Some(ep.to_string());
            }
        }
    }
    extract_ws_subprotocol_token(headers)
        .filter(|(_, tok)| expected_token.map_or(true, |exp| constant_time_eq_str(tok, exp)))
        .map(|(proto, _)| proto)
}

/// Plain HTTP auth check that explicitly NEVER accepts `Sec-WebSocket-Protocol`.
pub fn check_plain_http_auth(
    expected_token: Option<&str>,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), ApiError> {
    let Some(expected) = expected_token.filter(|t| !t.is_empty()) else { return Ok(()) };
    if headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let (scheme, tok) = s.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(tok)
        })
        .is_some_and(|tok| constant_time_eq_str(tok.trim(), expected))
    {
        return Ok(());
    }
    for name in ["x-agentsdock-token", "x-zenithdock-token"] {
        if headers.get(name).and_then(|v| v.to_str().ok()).is_some_and(|t| constant_time_eq_str(t.trim(), expected)) {
            return Ok(());
        }
    }
    if query_token.is_some_and(|t| constant_time_eq_str(t, expected)) {
        return Ok(());
    }
    Err(ApiError::unauthorized())
}

fn decode_base64url_strict(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let pad = input.len() - trimmed.len();
    if trimmed.is_empty() || pad > 2 || (pad > 0 && input.len() % 4 != 0) || trimmed.len() % 4 == 1 {
        return None;
    }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    };
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut i = 0;
    while i < bytes.len() {
        let (a, b) = (val(bytes[i])?, val(bytes[i + 1])?);
        out.push((a << 2) | (b >> 4));
        if i + 2 < bytes.len() {
            let c = val(bytes[i + 2])?;
            out.push((b << 4) | (c >> 2));
            if i + 3 < bytes.len() {
                out.push((c << 6) | val(bytes[i + 3])?);
            }
        }
        i += 4;
    }
    Some(out)
}

// ============================================================================
// Strict JSON Framing, Bare Mount 404, ETag & Compression Predicates (`A-13`)
// ============================================================================

pub fn validate_strict_json_framing(
    headers: &HeaderMap,
    max_body_bytes: usize,
    min_body_bytes: usize,
    label: &str,
) -> Result<usize, ApiError> {
    let cts: Vec<&HeaderValue> = headers.get_all(header::CONTENT_TYPE).iter().collect();
    let ct_ok = cts.len() == 1
        && cts[0].to_str().ok().and_then(|s| s.split(';').next()).is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"));
    if !ct_ok {
        return Err(ApiError::detail(StatusCode::UNSUPPORTED_MEDIA_TYPE, format!("{label} requests require application/json")));
    }
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, format!("{label} requests do not accept transfer encoding")));
    }
    let cls: Vec<&HeaderValue> = headers.get_all(header::CONTENT_LENGTH).iter().collect();
    if cls.is_empty() {
        return Err(ApiError::detail(StatusCode::LENGTH_REQUIRED, format!("{label} request content length is required")));
    }
    if cls.len() > 1 {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, format!("{label} request content length is invalid")));
    }
    let raw_len = cls[0].to_str().map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, format!("{label} request content length is invalid")))?;
    let size = raw_len.parse::<usize>().map_err(|_| ApiError::detail(StatusCode::BAD_REQUEST, format!("{label} request content length is invalid")))?;
    if raw_len != size.to_string() || size < min_body_bytes {
        return Err(ApiError::detail(StatusCode::BAD_REQUEST, format!("{label} request content length is invalid")));
    }
    if size > max_body_bytes {
        return Err(ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, format!("{label} request body is too large")));
    }
    Ok(size)
}

pub fn is_bare_team_hub_mount(path: &str) -> bool {
    path == "/api/team-hub" || path == "/api/team-hub-server"
}

pub fn is_etag_polled_list_route(path: &str) -> bool {
    path == "/api/sessions"
        || path
            .strip_prefix("/api/sessions/")
            .and_then(|r| r.split_once('/'))
            .is_some_and(|(sid, tail)| !sid.is_empty() && matches!(tail, "subagents" | "files"))
}

pub fn json_with_conditional_etag(path: &str, req_headers: &HeaderMap, value: &Value) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    if !is_etag_polled_list_route(path) {
        return (StatusCode::OK, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))], body).into_response();
    }
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
    let etag_hdr = HeaderValue::from_str(&etag).unwrap();
    let vary_hdr = HeaderValue::from_static("Accept-Encoding");
    if req_headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag_hdr), (header::VARY, vary_hdr)]).into_response();
    }
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json")), (header::ETAG, etag_hdr), (header::VARY, vary_hdr)],
        body,
    ).into_response()
}

/// Preserved client `Accept-Encoding` header when global middleware strips it from `CompressionLayer`
/// so route-level handlers (e.g. non-Range text/HTML file downloads) can still emit exact-length gzip.
#[derive(Debug, Clone)]
pub struct OriginalAcceptEncoding(pub Option<String>);

pub const MAX_GZIP_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub fn accepts_gzip_encoding(value: Option<&str>) -> bool {
    value.is_some_and(|ae| ae.to_ascii_lowercase().contains("gzip"))
}

pub fn is_compressible_file_mime(content_type: &str) -> bool {
    let base = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.starts_with("text/")
        || matches!(
            base.as_str(),
            "application/json"
                | "application/javascript"
                | "application/x-javascript"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/x-ndjson"
                | "application/toml"
                | "application/yaml"
                | "image/svg+xml"
        )
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

/// Build an HTTP 200 response with exact `Content-Length` and `X-Uncompressed-Length`,
/// gzip-compressing when the client accepts gzip and compression actually shrinks the body.
/// Because `Content-Encoding: gzip` is set directly, outer `CompressionLayer` passes it through
/// without converting `Content-Length` to chunked transfer encoding.
pub fn gzip_buffered_response(
    accept_encoding: Option<&str>,
    content_type: &str,
    raw: Vec<u8>,
    extra_headers: Vec<(header::HeaderName, HeaderValue)>,
) -> Response {
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    let raw_len = raw.len();
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Ok(v) = HeaderValue::from_str(&raw_len.to_string()) {
        headers.insert(header::HeaderName::from_static("x-uncompressed-length"), v);
    }
    for (k, v) in extra_headers {
        headers.insert(k, v);
    }
    let body = if raw_len >= 128 && accepts_gzip_encoding(accept_encoding) {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        if enc.write_all(&raw).is_ok() {
            if let Ok(packed) = enc.finish() {
                if packed.len() < raw_len {
                    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                    packed
                } else {
                    raw
                }
            } else {
                raw
            }
        } else {
            raw
        }
    } else {
        raw
    };
    if let Ok(v) = HeaderValue::from_str(&body.len().to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    (StatusCode::OK, headers, body).into_response()
}

pub fn should_skip_compression(path: &str) -> bool {
    path == "/api/connect-proof"
        || path.starts_with("/api/files/")
        || path.starts_with("/files/")
        || path.starts_with("/diffs/")
        || path == "/workspace/preview"
        || path == "/workspace/absolute-preview"
        || path.strip_prefix("/api/sessions/").and_then(|r| r.split_once('/')).is_some_and(|(_, tail)| {
            tail.starts_with("diffs/")
                || tail.starts_with("files/")
                || tail == "workspace/preview"
                || tail == "workspace/absolute-preview"
        })
        || (path.ends_with("/content")
            && (path.starts_with("/api/team-hub/")
                || path.starts_with("/api/team-hub-server/")
                || path.starts_with("/api/team-hub-secure/")))
}

// ============================================================================
// Global HTTP Unsafe-Mutation Maintenance Gate (`A-16`) & AgentsServerCORS
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceState { Normal, Restarting, PreparingUpdate, ForceUpdateArmed }

pub struct UnsafeMutationGate {
    state: RwLock<MaintenanceState>,
    active_leases: Mutex<HashSet<String>>,
}

pub struct MutationLease { id: String, gate: Arc<UnsafeMutationGate> }

impl Drop for MutationLease {
    fn drop(&mut self) { self.gate.active_leases.lock().remove(&self.id); }
}

impl UnsafeMutationGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: RwLock::new(MaintenanceState::Normal), active_leases: Mutex::new(HashSet::new()) })
    }
    pub fn state(&self) -> MaintenanceState { *self.state.read() }
    pub fn set_state(&self, next: MaintenanceState) { *self.state.write() = next; }
    pub fn active_lease_count(&self) -> usize { self.active_leases.lock().len() }
    pub fn is_unsafe_method(m: &Method) -> bool { matches!(*m, Method::POST | Method::PUT | Method::PATCH | Method::DELETE) }
    pub fn is_exempt_path(path: &str) -> bool {
        matches!(
            path,
            "/api/admin/restart"
                | "/api/admin/remote-servers/hub/restart"
                | "/api/admin/remote-servers/update-all"
                | "/api/admin/update/cancel"
                | "/api/admin/update/check"
                | "/api/admin/update/start"
                | "/api/admin/update/ensure"
        )
    }
    pub fn is_durable_turn_route(path: &str) -> bool {
        path.strip_prefix("/api/sessions/").and_then(|r| r.strip_suffix("/turns")).is_some_and(|s| !s.is_empty() && !s.contains('/'))
    }
    pub fn is_hub_maintenance_route(path: &str) -> bool {
        path == "/api/team-hub" || path.starts_with("/api/team-hub/")
            || path == "/api/team-hub-server" || path.starts_with("/api/team-hub-server/")
            || path == "/api/admin/team-hub/bootstrap-proof"
    }

    pub fn try_admit(self: &Arc<Self>, method: &Method, path: &str) -> Result<Option<MutationLease>, ApiError> {
        if !Self::is_unsafe_method(method) || Self::is_exempt_path(path) {
            return Ok(None);
        }
        let hub = Self::is_hub_maintenance_route(path);
        match *self.state.read() {
            MaintenanceState::Normal => {}
            MaintenanceState::Restarting => return Err(if hub { ApiError::hub_maintenance() } else { ApiError::server_restarting() }),
            MaintenanceState::PreparingUpdate => return Err(if hub { ApiError::hub_maintenance() } else { ApiError::server_update_preparing() }),
            MaintenanceState::ForceUpdateArmed if !Self::is_durable_turn_route(path) => {
                return Err(if hub { ApiError::hub_maintenance() } else { ApiError::server_force_update_armed() });
            }
            MaintenanceState::ForceUpdateArmed => {}
        }
        let id = Uuid::new_v4().simple().to_string();
        self.active_leases.lock().insert(id.clone());
        Ok(Some(MutationLease { id, gate: Arc::clone(self) }))
    }
}

pub async fn unsafe_mutation_gate_middleware(
    State(gate): State<Arc<UnsafeMutationGate>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_bare_team_hub_mount(&path) {
        return ApiError::hub_not_found().into_response();
    }
    match gate.try_admit(req.method(), &path) {
        Ok(_lease) => next.run(req).await,
        Err(err) => err.into_response(),
    }
}

#[derive(Debug, Clone)]
pub struct AgentsServerCors {
    pub allowed_origins: Vec<String>,
    pub has_auth_token: bool,
}

impl AgentsServerCors {
    pub fn from_env(has_auth_token: bool) -> Self {
        let raw = agentsdock_setting("CORS_ORIGINS").unwrap_or_else(|| "*".into());
        let allowed_origins: Vec<String> = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string).collect();
        Self { allowed_origins: if allowed_origins.is_empty() { vec!["*".into()] } else { allowed_origins }, has_auth_token }
    }
    pub fn should_skip_cors(&self, path: &str) -> bool {
        path == "/api/team-hub" || path.starts_with("/api/team-hub/")
            || path == "/api/team-hub-server" || path.starts_with("/api/team-hub-server/")
            || path == "/api/admin/secure-peers/v1" || path.starts_with("/api/admin/secure-peers/v1/")
            || path.starts_with("/api/team-hub-secure/")
            || (!self.has_auth_token && is_surface_or_terminal_path(path))
    }
    pub fn resolve_allow_origin(&self, request_origin: Option<&str>) -> Option<String> {
        if self.allowed_origins.iter().any(|o| o == "*") {
            return Some("*".into());
        }
        let orig = request_origin?.trim();
        self.allowed_origins.iter().find(|a| a.eq_ignore_ascii_case(orig)).cloned()
    }
}

pub async fn agents_server_cors_middleware(
    State(cors): State<Arc<AgentsServerCors>>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if cors.should_skip_cors(&path) {
        return next.run(req).await;
    }
    let req_origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    let allow_origin = cors.resolve_allow_origin(req_origin.as_deref());
    let mut resp = if *req.method() == Method::OPTIONS && req_origin.is_some() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    if let Some(origin_val) = allow_origin {
        if let Ok(hv) = HeaderValue::from_str(&origin_val) {
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS"));
            resp.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("*"));
            if origin_val != "*" {
                resp.headers_mut().insert(header::VARY, HeaderValue::from_static("Origin"));
            }
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{middleware, routing::{get, post}, Router};
    use tokio::net::TcpListener;

    fn test_store(token: &str) -> Arc<ServerStore> {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.keep().join("auth_test.sqlite3");
        Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), token.into()).unwrap())
    }

    #[test]
    fn constant_time_eq_and_ws_subprotocol_base64url_strict() {
        assert!(constant_time_eq_str("secret-tok", "secret-tok") && !constant_time_eq_str("secret-tok", "secret-toX"));
        let mut h = HeaderMap::new();
        h.insert("sec-websocket-protocol", HeaderValue::from_static("agentsdock-token.bXktc2VjcmV0"));
        assert_eq!(extract_ws_subprotocol_token(&h), Some(("agentsdock-token.bXktc2VjcmV0".into(), "my-secret".into())));
        assert!(check_plain_http_auth(Some("my-secret"), &h, None).is_err());
        let mut bad = HeaderMap::new();
        bad.insert("sec-websocket-protocol", HeaderValue::from_static("agentsdock-token.ab+cd/ef"));
        assert_eq!(extract_ws_subprotocol_token(&bad), None);
        assert_eq!(select_ws_subprotocol(&h, Some("agentsdock-events-v1"), Some("my-secret")), Some("agentsdock-token.bXktc2VjcmV0".into()));
    }

    #[test]
    fn all_four_native_auth_realms_enforce_exact_contracts() {
        let (store, unauth) = (test_store("tok-alpha"), test_store(""));
        let mut h = HeaderMap::new();
        h.insert("x-agentsdock-token", HeaderValue::from_static("tok-alpha"));
        assert!(require_native_admin_control(&store, &Method::POST, &h, None).is_ok());
        assert_eq!(require_native_admin_control(&unauth, &Method::POST, &h, None).unwrap_err().status, StatusCode::SERVICE_UNAVAILABLE);
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-alpha"));
        assert_eq!(require_native_admin_control(&store, &Method::POST, &h, None).unwrap_err().status, StatusCode::UNAUTHORIZED);
        h.remove(header::AUTHORIZATION);
        h.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert_eq!(require_native_admin_control(&store, &Method::POST, &h, None).unwrap_err().status, StatusCode::FORBIDDEN);

        let mut h2 = HeaderMap::new();
        h2.insert("x-zenithdock-token", HeaderValue::from_static("tok-alpha"));
        assert_eq!(require_secure_peer_control(&store, &Method::POST, &h2, None).unwrap_err().status, StatusCode::UNAUTHORIZED);
        h2.remove("x-zenithdock-token");
        h2.insert("x-agentsdock-token", HeaderValue::from_static("tok-alpha"));
        assert!(require_secure_peer_control(&store, &Method::POST, &h2, None).is_ok());

        let mut h3 = HeaderMap::new();
        h3.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-alpha"));
        assert!(require_restart_header_auth(&store, &Method::POST, &h3, None).is_ok());
        h3.insert("x-agentsdock-token", HeaderValue::from_static("tok-alpha"));
        assert_eq!(require_restart_header_auth(&store, &Method::POST, &h3, None).unwrap_err().status, StatusCode::UNAUTHORIZED);

        let mut h4 = HeaderMap::new();
        h4.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-alpha"));
        assert!(require_bearer_only_auth(&store, &Method::POST, &h4, None).is_ok());
        h4.insert("x-agentsdock-token", HeaderValue::from_static("tok-alpha"));
        assert_eq!(require_bearer_only_auth(&store, &Method::POST, &h4, None).unwrap_err().status, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn framing_compression_etag_and_browser_surface_guards() {
        let mut h = HeaderMap::new();
        assert_eq!(validate_strict_json_framing(&h, 1024, 2, "t").unwrap_err().status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        assert_eq!(validate_strict_json_framing(&h, 1024, 2, "t").unwrap_err().status, StatusCode::LENGTH_REQUIRED);
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("2048"));
        assert_eq!(validate_strict_json_framing(&h, 1024, 2, "t").unwrap_err().status, StatusCode::PAYLOAD_TOO_LARGE);
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("32"));
        assert_eq!(validate_strict_json_framing(&h, 1024, 2, "t").unwrap(), 32);
        h.insert(header::TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        assert_eq!(validate_strict_json_framing(&h, 1024, 2, "t").unwrap_err().status, StatusCode::BAD_REQUEST);

        assert!(should_skip_compression("/api/connect-proof") && should_skip_compression("/api/sessions/s1/diffs/r1") && !should_skip_compression("/api/sessions"));
        assert!(should_skip_compression("/api/team-hub/v1/teams/t1/network/attachments/a1/content"));

        let mut bh = HeaderMap::new();
        bh.insert(header::ORIGIN, HeaderValue::from_static("https://evil.site"));
        assert!(unauthenticated_surface_or_terminal_browser_forbidden(false, "/api/surfaces", &bh));
        bh.insert(header::ORIGIN, HeaderValue::from_static("https://agentsdock.invalid"));
        assert!(!unauthenticated_surface_or_terminal_browser_forbidden(false, "/api/sessions/s1/terminal", &bh));
        assert_eq!(ApiError::server_update_pending("w").body["detail"]["error_code"], "server_update_pending");
        assert_eq!(ApiError::rewind_provider_busy(15, "b").body["detail"]["retry_after_seconds"], 15);
    }

    #[tokio::test]
    async fn unsafe_mutation_gate_and_cors_axum_integration() {
        let gate = UnsafeMutationGate::new();
        let cors = Arc::new(AgentsServerCors { allowed_origins: vec!["https://app.example".into()], has_auth_token: true });
        let app = Router::new()
            .route("/api/sessions", get(|| async { Json(json!({"sessions": []})) }).post(|| async { Json(json!({"ok": true})) }))
            .route("/api/sessions/:id/turns", post(|| async { Json(json!({"queued": true})) }))
            .route("/api/admin/restart", post(|| async { Json(json!({"restarting": true})) }))
            .route("/api/team-hub/v1/messages", post(|| async { Json(json!({"ok": true})) }))
            .layer(middleware::from_fn_with_state(gate.clone(), unsafe_mutation_gate_middleware))
            .layer(middleware::from_fn_with_state(cors, agents_server_cors_middleware));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let client = reqwest::Client::new();

        let bare = client.get(format!("http://{addr}/api/team-hub")).send().await.unwrap();
        assert_eq!(bare.status(), 404);
        assert_eq!(bare.json::<Value>().await.unwrap()["error"]["code"], "not_found");

        gate.set_state(MaintenanceState::ForceUpdateArmed);
        assert_eq!(client.post(format!("http://{addr}/api/sessions")).send().await.unwrap().status(), 409);
        assert_eq!(client.post(format!("http://{addr}/api/team-hub/v1/messages")).send().await.unwrap().status(), 503);
        assert_eq!(client.post(format!("http://{addr}/api/sessions/s1/turns")).send().await.unwrap().status(), 200);
        assert_eq!(client.post(format!("http://{addr}/api/admin/restart")).send().await.unwrap().status(), 200);

        let ok_cors = client.get(format!("http://{addr}/api/sessions")).header("Origin", "https://app.example").send().await.unwrap();
        assert_eq!(ok_cors.headers().get("access-control-allow-origin").unwrap(), "https://app.example");
        let bad_cors = client.get(format!("http://{addr}/api/sessions")).header("Origin", "https://other.example").send().await.unwrap();
        assert!(bad_cors.headers().get("access-control-allow-origin").is_none());
        assert_eq!(gate.active_lease_count(), 0);
        srv.abort();
    }
}
