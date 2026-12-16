//! Original NVIDIA Inference Hub loopback gateway + Antigravity CLI (`agy acp`)
//! JSON-RPC 2.0 driver, matching `server/gemini_gateway.py`, `server/gemini_agent_client.py`,
//! `server/gemini_history.py`, and `server/agent_server.py::run_gemini`.

use crate::gemini_history::{
    self, build_fork_memory, build_memory_augmented_prompt, CONTEXT_LABEL,
};
use crate::providers::{
    existing_resume_id, gemini_retry_waits, gemini_transient_error_label,
    gemini_turn_timeout_seconds, resolve_permission_mode, resolve_provider_binary,
    strip_gemini_warning_banner_line, GEMINI_PROVIDER_RETRY_PROMPT,
};
use crate::store::ServerStore;
use agentsdock_proto::{Backend, ChatReference, Event, Session, TeamReference};
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::StreamExt;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use uuid::Uuid;

pub const DEFAULT_UPSTREAM_HUB: &str = "https://inference-api.nvidia.com";
pub const HUB_MODEL_PREFIX: &str = "gcp/google/";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-4-neon";
pub const DEFAULT_GEMINI_EFFORT: &str = "xhigh";
pub const MCP_SERVER_NAME: &str = "agentsdock_internal_provider_9f3a2c71";
const ARGON_MODEL: &str = "gcp/google/gemini-4-argon";
const EFFORT_HEADER: &str = "x-agentsdock-gemini-effort";
// load-bearing: multimodal + 1M–2M token Gemini turns and pre-invocation context summarization
// payloads routinely exceed 16 MiB once inline images are base64-encoded (~18–50 MiB). Keep a
// bounded cap (128 MiB, 9 digits) so runaway local payloads are still rejected while legitimate
// multimodal turns and compactions reach upstream instead of failing locally with 413.
pub const MAX_GATEWAY_BODY_BYTES: usize = 128 * 1024 * 1024;
const MAX_TURN_OUTPUT_BYTES: usize = 4_000_000;
const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const DIRECT_UNREACHABLE_COOLDOWN_SECS: u64 = 300;
const GATEWAY_RETRY_WAITS_MS: [u64; 3] = [500, 1500, 3000];
const NETWORK_RETRY_WAITS_MS: [u64; 2] = [250, 750];
const MODELS_RETRY_WAITS_MS: [u64; 2] = [500, 1500];
const UNCONFIRMED_GOAL_CLEAR: &str = "Antigravity did not confirm clearing the goal. Check its status and retry.";
const GOAL_MARKERS: &[(&str, &str)] = &[
    ("<!-- GOAL_COMPLETE -->", "achieved"),
    ("<!-- GOAL_CANCELLED -->", "cleared"),
];
const SCRUBBED_CHILD_ENV_KEYS: &[&str] = &[
    "AGENTSDOCK_GEMINI_INFERENCE_KEY",
    "AGENTSDOCK_TOKEN",
    "AGENTSDOCK_AGENT_TOKEN",
    "AGENTSDOCK_PUBLISH_TOKEN",
    "AGENTSDOCK_PROVIDER_AUTHORITY_FILE",
    "ZENITHDOCK_TOKEN",
    "ZENITHDOCK_AGENT_TOKEN",
    "ZENITHBOT_TOKEN",
    "ZENITHBOT_AGENT_TOKEN",
    "CLAUDECODE",
    "CLAUDECODE_ENTRYPOINT",
    "TMUX",
    "TMUX_PANE",
];

const ISOLATED_SHARED_ENTRIES: &[&str] = &[
    "brain",
    "builtin",
    "mcp",
    "settings.json",
    "bin",
    "annotations",
    "implicit",
    "updater",
    "installation_id",
];

const REVIVAL_STATE_FILES: &[&str] = &[
    "jetbox_summaries_proto.pb",
    "conversation_summaries.db",
    "conversation_summaries.db-wal",
    "conversation_summaries.db-shm",
    "conversation_summaries.db-journal",
    "jetski_state.pbtxt",
];

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn default_config_dir() -> Option<PathBuf> {
    if let Ok(env_file) = std::env::var("AGENTSDOCK_CONFIG_ENV_FILE") {
        let trimmed = env_file.trim();
        if !trimmed.is_empty() {
            if let Some(parent) = Path::new(trimmed).parent() {
                return Some(parent.to_path_buf());
            }
        }
    }
    if let Ok(dir) = std::env::var("AGENTS_SERVER_CONFIG_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    home_dir().map(|h| h.join(".config").join("agents-server"))
}

fn is_valid_credential(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 16384
        && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Read the NVIDIA Inference Hub key from `AGENTSDOCK_GEMINI_INFERENCE_KEY` or
/// `<config_dir>/gemini-inference-key` using `O_RDONLY | O_NOFOLLOW | O_NONBLOCK` + `fstat` + `getuid()`.
pub fn load_hub_credential_from(config_dir: Option<&Path>) -> Result<String, &'static str> {
    if config_dir.is_none() {
        if let Ok(env_key) = std::env::var("AGENTSDOCK_GEMINI_INFERENCE_KEY") {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                if is_valid_credential(trimmed) {
                    return Ok(trimmed.to_string());
                }
                return Err("NVIDIA Inference Hub requires a valid Hub credential.");
            }
        }
    }
    let dir = match config_dir {
        Some(d) => d.to_path_buf(),
        None => default_config_dir()
            .ok_or("NVIDIA Inference Hub requires a valid Hub credential.")?,
    };
    let path = dir.join("gemini-inference-key");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("NVIDIA Inference Hub credential (gemini-inference-key) is not configured.");
        }
        Err(_) => return Err("NVIDIA Inference Hub requires a valid Hub credential."),
    };
    // fstat on the already-opened file descriptor (eliminates symlink/swap TOCTOU).
    let meta = file
        .metadata()
        .map_err(|_| "NVIDIA Inference Hub requires a valid Hub credential.")?;
    if !meta.file_type().is_file() {
        return Err("NVIDIA Inference Hub requires a valid Hub credential.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o077) != 0 {
            return Err("NVIDIA Inference Hub key file permissions must not be group/world readable.");
        }
        let current_uid = unsafe { nix::libc::getuid() };
        if meta.uid() != current_uid {
            return Err("NVIDIA Inference Hub key file owner does not match current user.");
        }
    }
    let mut raw = Vec::new();
    file.take(16385)
        .read_to_end(&mut raw)
        .map_err(|_| "NVIDIA Inference Hub requires a valid Hub credential.")?;
    if raw.len() > 16384 {
        return Err("NVIDIA Inference Hub requires a valid Hub credential.");
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| "NVIDIA Inference Hub requires a valid Hub credential.")?
        .trim();
    if !is_valid_credential(text) {
        return Err("NVIDIA Inference Hub requires a valid Hub credential.");
    }
    Ok(text.to_string())
}

pub fn is_hub_credential_configured() -> bool {
    load_hub_credential_from(None).is_ok()
}

pub fn normalize_model_family(model: Option<&str>) -> String {
    let raw = model.unwrap_or("").trim();
    if raw.is_empty() {
        return DEFAULT_GEMINI_MODEL.to_string();
    }
    if let Some(stripped) = raw.strip_prefix(HUB_MODEL_PREFIX) {
        return stripped.strip_suffix("-preview").unwrap_or(stripped).to_string();
    }
    raw.to_string()
}

fn is_valid_hub_model_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix(HUB_MODEL_PREFIX) else {
        return false;
    };
    let rest = rest.strip_prefix("eccn-").unwrap_or(rest);
    let Some(tail) = rest.strip_prefix("gemini-") else {
        return false;
    };
    !tail.is_empty()
        && tail.len() <= 100
        && tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn parse_generate_target(rest: &str) -> Option<(&str, &str)> {
    let (model, method) = rest.rsplit_once(':')?;
    if !matches!(method, "streamGenerateContent" | "generateContent" | "countTokens") {
        return None;
    }
    let normalized = model.strip_prefix(HUB_MODEL_PREFIX).unwrap_or(model);
    let normalized = normalized.strip_prefix("eccn-").unwrap_or(normalized);
    let tail = normalized.strip_prefix("gemini-")?;
    if tail.is_empty()
        || tail.len() > 100
        || !tail
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some((model, method))
}

fn resolve_hub_model(name: &str, offered: &[String]) -> String {
    if name.starts_with(HUB_MODEL_PREFIX) {
        return name.to_string();
    }
    let stripped = name.strip_suffix("-preview").unwrap_or(name);
    for candidate in [name, stripped] {
        let full = format!("{HUB_MODEL_PREFIX}{candidate}");
        if offered.iter().any(|item| item == &full) {
            return full;
        }
    }
    format!("{HUB_MODEL_PREFIX}{name}")
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn gateway_error_message(status: u16, budget: bool) -> &'static str {
    if budget {
        return "The NVIDIA Inference Hub budget for this credential is exhausted.";
    }
    match status {
        400 | 422 => "NVIDIA Inference Hub rejected the Gemini request.",
        401 => "NVIDIA Inference Hub requires a valid Hub credential.",
        403 => "This credential cannot access the requested Inference Hub model.",
        413 => "NVIDIA Inference Hub rejected the Gemini request because it exceeded the upstream size limit.",
        429 => "NVIDIA Inference Hub is rate limited. Try again later.",
        _ => "NVIDIA Inference Hub is unavailable.",
    }
}

fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504)
}

fn json_error_response(status: u16, kind: &str, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = serde_json::json!({
        "error": {
            "code": code.as_u16(),
            "type": kind,
            "message": message,
        }
    })
    .to_string();
    (
        code,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        body,
    )
        .into_response()
}

#[derive(Debug, Clone, Copy, Default)]
enum DirectReachability {
    #[default]
    Unknown,
    Reachable,
    Unreachable {
        cooldown_until: Instant,
    },
}

fn direct_reachability_state() -> &'static Mutex<DirectReachability> {
    static STATE: OnceLock<Mutex<DirectReachability>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DirectReachability::Unknown))
}

pub fn direct_in_cooldown() -> bool {
    matches!(
        *direct_reachability_state().lock(),
        DirectReachability::Unreachable { cooldown_until } if Instant::now() < cooldown_until
    )
}

/// True when the most recent direct Inference Hub transport attempt failed and no subsequent
/// direct request has succeeded (remains true even after `direct_in_cooldown()` expires).
pub fn direct_last_unreachable() -> bool {
    matches!(
        *direct_reachability_state().lock(),
        DirectReachability::Unreachable { .. }
    )
}

pub fn mark_direct_unreachable(cooldown: Duration) {
    let deadline = Instant::now() + cooldown;
    let mut guard = direct_reachability_state().lock();
    let next_deadline = match *guard {
        DirectReachability::Unreachable { cooldown_until } if cooldown_until > deadline => {
            cooldown_until
        }
        _ => deadline,
    };
    *guard = DirectReachability::Unreachable {
        cooldown_until: next_deadline,
    };
}

#[cfg(test)]
pub(crate) static DIRECT_STATE_TEST_LOCK: std::sync::LazyLock<Mutex<()>> =
    std::sync::LazyLock::new(|| Mutex::new(()));

pub fn mark_direct_reachable() {
    *direct_reachability_state().lock() = DirectReachability::Reachable;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubModelsError {
    pub status: u16,
    pub budget: bool,
    pub unreachable: bool,
    pub transient: bool,
    pub message: String,
}

impl std::fmt::Display for HubModelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

async fn fetch_models_over_route(
    client: &reqwest::Client,
    route: &UpstreamRoute,
    has_fallback: bool,
    revoked: Option<&AtomicBool>,
) -> Result<Vec<String>, HubModelsError> {
    let url = format!("{}/v1/models", route.base.trim_end_matches('/'));
    for attempt in 0..=MODELS_RETRY_WAITS_MS.len() {
        if revoked.is_some_and(|r| r.load(Ordering::Acquire)) {
            return Err(HubModelsError {
                status: 502,
                budget: false,
                unreachable: false,
                transient: true,
                message: gateway_error_message(502, false).to_string(),
            });
        }
        let resp = client
            .get(&url)
            .header(header::AUTHORIZATION, format!("Bearer {}", route.token))
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                if status == 200 {
                    let body = r.json::<serde_json::Value>().await.map_err(|_| HubModelsError {
                        status: 502,
                        budget: false,
                        unreachable: false,
                        transient: true,
                        message: gateway_error_message(502, false).to_string(),
                    })?;
                    let rows = body
                        .get("data")
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| HubModelsError {
                            status: 502,
                            budget: false,
                            unreachable: false,
                            transient: true,
                            message: gateway_error_message(502, false).to_string(),
                        })?;
                    let mut ids: Vec<String> = rows
                        .iter()
                        .filter_map(|row| row.get("id").and_then(|v| v.as_str()))
                        .filter(|id| is_valid_hub_model_id(id))
                        .map(ToString::to_string)
                        .collect();
                    ids.sort();
                    ids.dedup();
                    return Ok(ids);
                }
                let budget = if (400..500).contains(&status) {
                    detect_budget_exceeded(r).await
                } else {
                    false
                };
                if is_transient_http_status(status) && attempt < MODELS_RETRY_WAITS_MS.len() {
                    tokio::time::sleep(Duration::from_millis(MODELS_RETRY_WAITS_MS[attempt])).await;
                    continue;
                }
                return Err(HubModelsError {
                    status,
                    budget,
                    unreachable: false,
                    transient: is_transient_http_status(status) || status == 429,
                    message: gateway_error_message(status, budget).to_string(),
                });
            }
            Err(err) => {
                let unreachable = err.is_connect() || err.is_timeout();
                let fail_fast_direct = route.kind == UpstreamRouteKind::Direct && has_fallback && unreachable;
                if !unreachable && !fail_fast_direct && attempt < MODELS_RETRY_WAITS_MS.len() {
                    tokio::time::sleep(Duration::from_millis(MODELS_RETRY_WAITS_MS[attempt])).await;
                    continue;
                }
                return Err(HubModelsError {
                    status: 502,
                    budget: false,
                    unreachable: unreachable || route.kind == UpstreamRouteKind::Relay,
                    transient: true,
                    message: gateway_error_message(502, false).to_string(),
                });
            }
        }
    }
    Err(HubModelsError {
        status: 502,
        budget: false,
        unreachable: true,
        transient: true,
        message: gateway_error_message(502, false).to_string(),
    })
}

/// Fetch available model IDs from NVIDIA Inference Hub using direct-first with optional Hub relay fallback.
pub async fn fetch_hub_model_ids_with_route(
    route: &GatewayRouteUpdate,
) -> Result<Vec<String>, HubModelsError> {
    fetch_hub_model_ids_with_base(DEFAULT_UPSTREAM_HUB, route).await
}

pub(crate) async fn fetch_hub_model_ids_with_base(
    direct_base: &str,
    route: &GatewayRouteUpdate,
) -> Result<Vec<String>, HubModelsError> {
    let routes = build_upstream_routes(direct_base, &route.direct_key, route.relay.as_ref());
    if routes.is_empty() {
        return Err(HubModelsError {
            status: 401,
            budget: false,
            unreachable: false,
            transient: false,
            message: "NVIDIA Inference Hub credential is not configured.".into(),
        });
    }
    let has_fallback = routes.len() > 1;
    let client_direct_fallback = reqwest::Client::builder()
        .connect_timeout(DIRECT_CONNECT_TIMEOUT)
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| HubModelsError {
            status: 502,
            budget: false,
            unreachable: true,
            transient: true,
            message: e.to_string(),
        })?;
    let client_direct = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| HubModelsError {
            status: 502,
            budget: false,
            unreachable: true,
            transient: true,
            message: e.to_string(),
        })?;
    // load-bearing: never send loopback SSH relay traffic through HTTP_PROXY/HTTPS_PROXY.
    let client_relay = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| HubModelsError {
            status: 502,
            budget: false,
            unreachable: true,
            transient: true,
            message: e.to_string(),
        })?;
    let mut last_err: Option<HubModelsError> = None;
    for (idx, r) in routes.iter().enumerate() {
        let route_has_fallback = idx + 1 < routes.len();
        let client = match r.kind {
            UpstreamRouteKind::Relay => &client_relay,
            UpstreamRouteKind::Direct if has_fallback => &client_direct_fallback,
            UpstreamRouteKind::Direct => &client_direct,
        };
        match fetch_models_over_route(client, r, route_has_fallback, None).await {
            Ok(ids) => {
                if r.kind == UpstreamRouteKind::Direct {
                    mark_direct_reachable();
                }
                return Ok(ids);
            }
            Err(err) => {
                if r.kind == UpstreamRouteKind::Direct && err.unreachable {
                    mark_direct_unreachable(Duration::from_secs(DIRECT_UNREACHABLE_COOLDOWN_SECS));
                }
                let can_fallback = route_has_fallback
                    && (err.unreachable
                        || is_transient_http_status(err.status)
                        || (r.kind == UpstreamRouteKind::Relay && err.status == 403));
                let keep_prev_definitive = r.kind == UpstreamRouteKind::Direct
                    && err.unreachable
                    && last_err
                        .as_ref()
                        .is_some_and(|prev| !prev.unreachable && !prev.transient);
                if !keep_prev_definitive {
                    last_err = Some(err);
                }
                if can_fallback {
                    continue;
                }
                break;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| HubModelsError {
        status: 502,
        budget: false,
        unreachable: true,
        transient: true,
        message: "NVIDIA Inference Hub is unavailable.".to_string(),
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRouteUpdate {
    pub direct_key: String,
    pub relay: Option<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpstreamRouteKind {
    Direct,
    Relay,
}

#[derive(Debug, Clone)]
struct UpstreamRoute {
    kind: UpstreamRouteKind,
    base: String,
    token: String,
}

fn build_upstream_routes(
    direct_base: &str,
    direct_key: &str,
    relay: Option<&(String, String)>,
) -> Vec<UpstreamRoute> {
    let has_direct = is_valid_credential(direct_key);
    let clean_relay = relay.filter(|(b, t)| !b.trim().is_empty() && !t.trim().is_empty());
    let mut routes = Vec::new();
    match (has_direct, clean_relay) {
        (true, Some((rbase, rtok))) => {
            let d = UpstreamRoute {
                kind: UpstreamRouteKind::Direct,
                base: direct_base.to_string(),
                token: direct_key.to_string(),
            };
            let r = UpstreamRoute {
                kind: UpstreamRouteKind::Relay,
                base: rbase.clone(),
                token: rtok.clone(),
            };
            if direct_in_cooldown() {
                routes.push(r);
                routes.push(d);
            } else {
                routes.push(d);
                routes.push(r);
            }
        }
        (true, None) => routes.push(UpstreamRoute {
            kind: UpstreamRouteKind::Direct,
            base: direct_base.to_string(),
            token: direct_key.to_string(),
        }),
        (false, Some((rbase, rtok))) => routes.push(UpstreamRoute {
            kind: UpstreamRouteKind::Relay,
            base: rbase.clone(),
            token: rtok.clone(),
        }),
        (false, None) => {}
    }
    routes
}

type RefreshRouteCallback = Arc<dyn Fn() -> Option<GatewayRouteUpdate> + Send + Sync>;

struct GatewayState {
    token: String,
    upstream_base: String,
    route_state: Mutex<GatewayRouteUpdate>,
    refresh_route: Option<RefreshRouteCallback>,
    client_direct_fallback: reqwest::Client,
    client_default: reqwest::Client,
    client_relay: reqwest::Client,
    offered: Mutex<Vec<String>>,
    revoked: AtomicBool,
}

impl GatewayState {
    fn authorize(&self, headers: &HeaderMap) -> bool {
        if self.revoked.load(Ordering::Acquire) || headers.contains_key(header::ORIGIN) {
            return false;
        }
        let expected_bearer = format!("Bearer {}", self.token);
        let auth_ok = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| constant_time_eq(v.as_bytes(), expected_bearer.as_bytes()))
            .unwrap_or(false);
        let key_ok = headers
            .get("x-goog-api-key")
            .and_then(|v| v.to_str().ok())
            .map(|v| constant_time_eq(v.as_bytes(), self.token.as_bytes()))
            .unwrap_or(false);
        auth_ok || key_ok
    }

    fn snapshot_routes(&self) -> Vec<UpstreamRoute> {
        let guard = self.route_state.lock();
        build_upstream_routes(&self.upstream_base, &guard.direct_key, guard.relay.as_ref())
    }

    fn try_refresh_route(&self) -> bool {
        let Some(ref cb) = self.refresh_route else {
            return false;
        };
        if self.revoked.load(Ordering::Acquire) {
            return false;
        }
        let Some(updated) = cb() else {
            return false;
        };
        if !is_valid_credential(&updated.direct_key) && updated.relay.is_none() {
            return false;
        }
        let mut guard = self.route_state.lock();
        let changed = *guard != updated;
        *guard = updated;
        changed
    }

    fn client_for(&self, route: &UpstreamRoute, has_fallback: bool) -> &reqwest::Client {
        match route.kind {
            UpstreamRouteKind::Relay => &self.client_relay,
            UpstreamRouteKind::Direct if has_fallback => &self.client_direct_fallback,
            UpstreamRouteKind::Direct => &self.client_default,
        }
    }

    async fn fetch_models_from(
        &self,
        route: &UpstreamRoute,
        has_fallback: bool,
    ) -> Result<Vec<String>, HubModelsError> {
        fetch_models_over_route(
            self.client_for(route, has_fallback),
            route,
            has_fallback,
            Some(&self.revoked),
        )
        .await
    }

    async fn fetch_models(&self) -> Result<Vec<String>, (u16, bool)> {
        let mut refreshed = false;
        loop {
            let routes = self.snapshot_routes();
            if routes.is_empty() {
                return Err((401, false));
            }
            let mut last_err: Option<HubModelsError> = None;
            let mut try_again = false;
            for (idx, route) in routes.iter().enumerate() {
                let has_fallback = idx + 1 < routes.len();
                match self.fetch_models_from(route, has_fallback).await {
                    Ok(ids) => {
                        if route.kind == UpstreamRouteKind::Direct {
                            mark_direct_reachable();
                        }
                        return Ok(ids);
                    }
                    Err(err) => {
                        if route.kind == UpstreamRouteKind::Direct && err.unreachable {
                            mark_direct_unreachable(Duration::from_secs(DIRECT_UNREACHABLE_COOLDOWN_SECS));
                        }
                        let retryable_or_unreachable = err.unreachable || is_transient_http_status(err.status);
                        let keep_prev_definitive = route.kind == UpstreamRouteKind::Direct
                            && err.unreachable
                            && last_err
                                .as_ref()
                                .is_some_and(|prev| !prev.unreachable && !prev.transient);
                        let relay_403 = route.kind == UpstreamRouteKind::Relay && err.status == 403;
                        if !keep_prev_definitive {
                            last_err = Some(err);
                        }
                        if route.kind == UpstreamRouteKind::Relay
                            && (retryable_or_unreachable || relay_403)
                            && !refreshed
                            && self.try_refresh_route()
                        {
                            refreshed = true;
                            try_again = true;
                            break;
                        }
                        if (retryable_or_unreachable || relay_403) && has_fallback {
                            continue;
                        }
                        let final_err = last_err.unwrap_or_else(|| HubModelsError {
                            status: 502,
                            budget: false,
                            unreachable: true,
                            transient: true,
                            message: gateway_error_message(502, false).to_string(),
                        });
                        return Err((final_err.status, final_err.budget));
                    }
                }
            }
            if try_again {
                continue;
            }
            return Err(last_err.map_or((502, false), |e| (e.status, e.budget)));
        }
    }
}

async fn detect_budget_exceeded(resp: reqwest::Response) -> bool {
    let Ok(bytes) = resp.bytes().await else {
        return false;
    };
    let slice = &bytes[..bytes.len().min(8192)];
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(slice) else {
        return false;
    };
    let Some(err) = val.get("error").and_then(|v| v.as_object()) else {
        return false;
    };
    matches!(
        err.get("type").and_then(|v| v.as_str()),
        Some("budget_exceeded")
    ) || matches!(
        err.get("code").and_then(|v| v.as_str()),
        Some("budget_exceeded")
    )
}

fn validate_gateway_request_framing(headers: &HeaderMap) -> Result<(), Response> {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(json_error_response(
            413,
            "gateway_error",
            "Invalid Gemini request size.",
        ));
    }
    let lengths: Vec<&HeaderValue> = headers.get_all(header::CONTENT_LENGTH).iter().collect();
    if lengths.len() > 1 {
        return Err(json_error_response(
            413,
            "gateway_error",
            "Invalid Gemini request size.",
        ));
    }
    if let Some(val) = lengths.first() {
        let Ok(s) = val.to_str() else {
            return Err(json_error_response(413, "gateway_error", "Invalid Gemini request size."));
        };
        if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(json_error_response(413, "gateway_error", "Invalid Gemini request size."));
        }
        let Ok(len) = s.parse::<usize>() else {
            return Err(json_error_response(413, "gateway_error", "Invalid Gemini request size."));
        };
        if len > MAX_GATEWAY_BODY_BYTES {
            return Err(json_error_response(413, "gateway_error", "Invalid Gemini request size."));
        }
    }
    Ok(())
}

async fn gateway_models_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
) -> Response {
    if !state.authorize(&headers) {
        return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
    }
    match state.fetch_models().await {
        Ok(ids) => {
            *state.offered.lock() = ids.clone();
            let rows: Vec<serde_json::Value> = ids
                .into_iter()
                .map(|id| serde_json::json!({ "id": id }))
                .collect();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                serde_json::json!({ "data": rows }).to_string(),
            )
                .into_response()
        }
        Err((status, budget)) => json_error_response(
            status,
            if budget { "budget_exceeded" } else { "gateway_error" },
            gateway_error_message(status, budget),
        ),
    }
}

async fn gateway_generate_handler(
    State(state): State<Arc<GatewayState>>,
    AxumPath(rest): AxumPath<String>,
    req: Request,
) -> Response {
    if !state.authorize(req.headers()) {
        return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
    }
    let Some((raw_model, method)) = parse_generate_target(&rest) else {
        return json_error_response(404, "gateway_error", "Unsupported Gemini operation.");
    };
    let query_suffix = match req.uri().query() {
        Some("alt=sse") => "?alt=sse",
        None => "",
        Some(_) => {
            return json_error_response(404, "gateway_error", "Unsupported Gemini operation.");
        }
    };
    if let Err(resp) = validate_gateway_request_framing(req.headers()) {
        return resp;
    }
    let effort_hdr = req
        .headers()
        .get(EFFORT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);

    let Ok(body_bytes) = axum::body::to_bytes(req.into_body(), MAX_GATEWAY_BODY_BYTES).await else {
        return json_error_response(413, "gateway_error", "Invalid Gemini request size.");
    };
    let mut payload = body_bytes.to_vec();
    if let Some(effort) = effort_hdr.as_deref() {
        if raw_model == ARGON_MODEL && method != "countTokens" {
            if !matches!(effort, "low" | "medium" | "high") {
                return json_error_response(400, "gateway_error", gateway_error_message(400, false));
            }
            let Ok(mut json_val) = serde_json::from_slice::<serde_json::Value>(&payload) else {
                return json_error_response(400, "gateway_error", gateway_error_message(400, false));
            };
            if let Some(obj) = json_val.as_object_mut() {
                let gen_cfg = obj
                    .entry("generationConfig")
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(gen_obj) = gen_cfg.as_object_mut() {
                    let thinking = gen_obj
                        .entry("thinkingConfig")
                        .or_insert_with(|| serde_json::json!({}));
                    if let Some(t_obj) = thinking.as_object_mut() {
                        t_obj.remove("thinkingBudget");
                        t_obj.insert("thinkingLevel".into(), serde_json::json!(effort.to_ascii_uppercase()));
                    }
                }
            }
            if let Ok(encoded) = serde_json::to_vec(&json_val) {
                payload = encoded;
            }
        }
    }

    let mut http_retries = 0usize;
    let mut network_retries = 0usize;
    let mut route_refreshed = false;
    loop {
        if state.revoked.load(Ordering::Acquire) {
            return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
        }
        let routes = state.snapshot_routes();
        if routes.is_empty() {
            return json_error_response(401, "gateway_error", gateway_error_message(401, false));
        }

        let mut last_err: Option<(u16, bool, bool)> = None; // (status, budget, unreachable)
        let mut refreshed_this_pass = false;

        for (idx, route) in routes.iter().enumerate() {
            if state.revoked.load(Ordering::Acquire) {
                return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
            }
            let has_fallback = idx + 1 < routes.len();
            let target_model = if route.kind == UpstreamRouteKind::Relay || raw_model.starts_with(HUB_MODEL_PREFIX) {
                raw_model.to_string()
            } else {
                let cached = state.offered.lock().clone();
                let offered = if cached.is_empty() {
                    match state.fetch_models_from(route, has_fallback).await {
                        Ok(ids) => {
                            *state.offered.lock() = ids.clone();
                            ids
                        }
                        Err(err) => {
                            if err.unreachable {
                                mark_direct_unreachable(Duration::from_secs(DIRECT_UNREACHABLE_COOLDOWN_SECS));
                            }
                            last_err = Some((err.status, err.budget, err.unreachable));
                            if (err.unreachable || is_transient_http_status(err.status)) && has_fallback {
                                continue;
                            }
                            if !is_transient_http_status(err.status) && !err.unreachable {
                                return json_error_response(
                                    err.status,
                                    if err.budget { "budget_exceeded" } else { "gateway_error" },
                                    gateway_error_message(err.status, err.budget),
                                );
                            }
                            break;
                        }
                    }
                } else {
                    cached
                };
                resolve_hub_model(raw_model, &offered)
            };

            // The Hub supplies the Vertex project. Peer gateways still accept the CLI's /v1beta path.
            let models_path = match route.kind {
                UpstreamRouteKind::Direct => {
                    "/vertex_ai/v1/projects/-/locations/global/publishers/google/models"
                }
                UpstreamRouteKind::Relay => "/v1beta/models",
            };
            let upstream_url = format!(
                "{}{models_path}/{target_model}:{method}{query_suffix}",
                route.base.trim_end_matches('/')
            );

            let resp = state
                .client_for(route, has_fallback)
                .post(&upstream_url)
                .header(header::AUTHORIZATION, format!("Bearer {}", route.token))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "text/event-stream, application/json")
                .body(payload.clone())
                .send()
                .await;

            match resp {
                Ok(r) => {
                    if route.kind == UpstreamRouteKind::Direct {
                        mark_direct_reachable();
                    }
                    let status = r.status().as_u16();
                    if status == 200 {
                        let is_sse = r
                            .headers()
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(|ct| {
                                ct.split(';')
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .eq_ignore_ascii_case("text/event-stream")
                            })
                            .unwrap_or(false);
                        let ct = if is_sse {
                            HeaderValue::from_static("text/event-stream")
                        } else {
                            HeaderValue::from_static("application/json")
                        };
                        let st_clone = state.clone();
                        // Returning Err from the stream instructs Hyper to abort chunked transfer
                        // without writing the terminating `0\r\n\r\n` chunk, signaling truncation.
                        let stream = r.bytes_stream().map(move |item| {
                            if st_clone.revoked.load(Ordering::Acquire) {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::ConnectionAborted,
                                    "gateway session revoked mid-stream",
                                ));
                            }
                            item.map_err(|e| {
                                std::io::Error::new(
                                    std::io::ErrorKind::UnexpectedEof,
                                    format!("upstream stream truncated: {e}"),
                                )
                            })
                        });
                        return (
                            StatusCode::OK,
                            [
                                (header::CONTENT_TYPE, ct),
                                (header::CONNECTION, HeaderValue::from_static("close")),
                            ],
                            Body::from_stream(stream),
                        )
                            .into_response();
                    }
                    let budget = if (400..500).contains(&status) {
                        detect_budget_exceeded(r).await
                    } else {
                        false
                    };
                    if route.kind == UpstreamRouteKind::Relay
                        && (is_transient_http_status(status) || status == 403)
                    {
                        if !route_refreshed && state.try_refresh_route() {
                            route_refreshed = true;
                            refreshed_this_pass = true;
                            break;
                        }
                        if status == 403 {
                            last_err = Some((502, false, true));
                            if has_fallback {
                                continue;
                            }
                            break;
                        }
                    }
                    if is_transient_http_status(status) {
                        last_err = Some((status, budget, false));
                        if has_fallback {
                            continue;
                        }
                        break;
                    }
                    return json_error_response(
                        status,
                        if budget { "budget_exceeded" } else { "gateway_error" },
                        gateway_error_message(status, budget),
                    );
                }
                Err(err) => {
                    let unreachable = err.is_connect() || err.is_timeout();
                    if route.kind == UpstreamRouteKind::Direct && unreachable {
                        mark_direct_unreachable(Duration::from_secs(DIRECT_UNREACHABLE_COOLDOWN_SECS));
                    }
                    if route.kind == UpstreamRouteKind::Relay
                        && !route_refreshed
                        && state.try_refresh_route()
                    {
                        route_refreshed = true;
                        refreshed_this_pass = true;
                        break;
                    }
                    last_err = Some((502, false, unreachable || route.kind == UpstreamRouteKind::Relay));
                    if has_fallback {
                        continue;
                    }
                    break;
                }
            }
        }

        if refreshed_this_pass {
            continue;
        }
        if let Some((status, budget, unreachable)) = last_err {
            if unreachable && network_retries < NETWORK_RETRY_WAITS_MS.len() {
                let wait = NETWORK_RETRY_WAITS_MS[network_retries];
                network_retries += 1;
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            if !unreachable && is_transient_http_status(status) && http_retries < GATEWAY_RETRY_WAITS_MS.len() {
                let wait = GATEWAY_RETRY_WAITS_MS[http_retries];
                http_retries += 1;
                tokio::time::sleep(Duration::from_millis(wait)).await;
                continue;
            }
            return json_error_response(
                status,
                if budget { "budget_exceeded" } else { "gateway_error" },
                gateway_error_message(status, budget),
            );
        }
        return json_error_response(502, "gateway_error", gateway_error_message(502, false));
    }
}

async fn gateway_fallback_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
) -> Response {
    if !state.authorize(&headers) {
        return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
    }
    json_error_response(404, "gateway_error", "Unsupported Gemini operation.")
}

pub struct GeminiGateway {
    pub port: u16,
    pub token: String,
    state: Arc<GatewayState>,
    shutdown_tx: Option<watch::Sender<bool>>,
}

impl GeminiGateway {
    pub async fn start(hub_key: String, upstream_base: String) -> anyhow::Result<Self> {
        Self::start_with_routes(hub_key, upstream_base, None, None).await
    }

    pub async fn start_with_routes(
        hub_key: String,
        upstream_base: String,
        relay: Option<(String, String)>,
        refresh_route: Option<RefreshRouteCallback>,
    ) -> anyhow::Result<Self> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        // load-bearing: use per-read `read_timeout(240s)` instead of total `.timeout(240s)` so
        // long-running >4-minute SSE generation streams are never forcibly aborted mid-response.
        let client_default = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(240))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let client_direct_fallback = reqwest::Client::builder()
            .connect_timeout(DIRECT_CONNECT_TIMEOUT)
            .read_timeout(Duration::from_secs(240))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        // load-bearing: never route loopback SSH relay traffic through HTTP_PROXY/HTTPS_PROXY.
        let client_relay = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(240))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let state = Arc::new(GatewayState {
            token: token.clone(),
            upstream_base,
            route_state: Mutex::new(GatewayRouteUpdate {
                direct_key: hub_key,
                relay,
            }),
            refresh_route,
            client_direct_fallback,
            client_default,
            client_relay,
            offered: Mutex::new(Vec::new()),
            revoked: AtomicBool::new(false),
        });
        let router = Router::new()
            .route("/v1/models", get(gateway_models_handler))
            .route("/v1beta/models/*rest", post(gateway_generate_handler))
            .fallback(gateway_fallback_handler)
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.changed().await;
                })
                .await;
        });
        Ok(Self {
            port,
            token,
            state,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub fn revoke(&mut self) {
        self.state.revoked.store(true, Ordering::Release);
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for GeminiGateway {
    fn drop(&mut self) {
        self.revoke();
    }
}

fn is_valid_uuid_session_id(id: &str) -> bool {
    Uuid::parse_str(id)
        .map(|u| u.hyphenated().to_string() == id)
        .unwrap_or(false)
}

fn canonical_gemini_store(home: &Path) -> PathBuf {
    home.join(".gemini").join("antigravity-cli")
}

fn conversation_db_path(home: &Path, native_id: &str) -> Option<PathBuf> {
    if !is_valid_uuid_session_id(native_id) {
        return None;
    }
    Some(
        canonical_gemini_store(home)
            .join("conversations")
            .join(format!("{native_id}.db")),
    )
}

fn clear_revival_state(app_dir: &Path) {
    for name in REVIVAL_STATE_FILES {
        let _ = std::fs::remove_file(app_dir.join(name));
    }
}

fn checkpoint_and_copy_sqlite(source: &Path, target: &Path) -> anyhow::Result<()> {
    gemini_history::backup_conversation_file(source, target)
}

fn checkpoint_and_copy_sqlite_cancellable(
    source: &Path,
    target: &Path,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<()> {
    gemini_history::backup_conversation_file_cancellable(source, target, cancel)
}

/// Sanitize a single path segment strictly: rejects empty strings, `.`, `..`, control chars,
/// and path separators so a crafted `session_id` can never traverse out of `.agentsdock-sessions/`.
pub fn sanitize_path_segment(id: &str) -> anyhow::Result<String> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.bytes().any(|b| b < 0x20 || b == 0x7f)
        || id.contains('/')
        || id.contains('\\')
    {
        anyhow::bail!("Invalid isolated Antigravity path segment.");
    }
    let clean: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." || clean.starts_with('.') {
        anyhow::bail!("Invalid isolated Antigravity path segment.");
    }
    Ok(clean)
}

fn prepare_isolated_app_data(
    home: &Path,
    rel_app_data: &str,
    resume_id: Option<&str>,
) -> anyhow::Result<PathBuf> {
    prepare_isolated_app_data_cancellable(home, rel_app_data, resume_id, None)
}

fn prepare_isolated_app_data_cancellable(
    home: &Path,
    rel_app_data: &str,
    resume_id: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> anyhow::Result<PathBuf> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        anyhow::bail!("Isolated app-data preparation cancelled.");
    }
    let rel_path = Path::new(rel_app_data);
    let mut comps = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(s) => comps.push(s.to_string_lossy().to_string()),
            _ => anyhow::bail!("Isolated app-data path must be relative without traversal."),
        }
    }
    if comps.len() != 3
        || comps[0] != "antigravity-cli"
        || !matches!(comps[1].as_str(), ".agentsdock-sessions" | ".agentsdock-runs")
    {
        anyhow::bail!("Isolated app-data path outside .agentsdock-sessions.");
    }
    sanitize_path_segment(&comps[2])?;

    let canonical = canonical_gemini_store(home);
    let container_root = canonical.join(&comps[1]);
    std::fs::create_dir_all(&container_root)?;
    let canon_root = std::fs::canonicalize(&container_root)?;
    let app_dir = canon_root.join(&comps[2]);
    // Verify canonical containment BEFORE touching or deleting ANY directory.
    if let Ok(meta) = std::fs::symlink_metadata(&app_dir) {
        if meta.file_type().is_symlink() {
            anyhow::bail!("Isolated app-data directory must not be a symlink.");
        }
    }
    std::fs::create_dir_all(&app_dir)?;
    let canon_app_dir = std::fs::canonicalize(&app_dir)?;
    if !canon_app_dir.starts_with(&canon_root) || canon_app_dir == canon_root {
        anyhow::bail!("Isolated app-data directory escaped .agentsdock-sessions root.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&canon_app_dir, std::fs::Permissions::from_mode(0o700));
    }
    clear_revival_state(&canon_app_dir);
    for name in ISOLATED_SHARED_ENTRIES {
        let src = canonical.join(name);
        let dst = canon_app_dir.join(name);
        if src.exists() && std::fs::symlink_metadata(&dst).is_err() {
            #[cfg(unix)]
            {
                let _ = std::os::unix::fs::symlink(&src, &dst);
            }
        }
    }
    let conv_dir = canon_app_dir.join("conversations");
    if let Ok(meta) = std::fs::symlink_metadata(&conv_dir) {
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&conv_dir);
        }
    }
    std::fs::create_dir_all(&conv_dir)?;
    let canon_conv = std::fs::canonicalize(&conv_dir)?;
    if !canon_conv.starts_with(&canon_app_dir) {
        anyhow::bail!("Isolated conversations directory escaped session root.");
    }
    if let Ok(rd) = std::fs::read_dir(&canon_conv) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && !p.is_symlink() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    if let Some(rid) = resume_id {
        if let Some(src) = conversation_db_path(home, rid) {
            if src.is_file() {
                let _ = checkpoint_and_copy_sqlite_cancellable(
                    &src,
                    &canon_conv.join(format!("{rid}.db")),
                    cancel,
                );
            }
        }
    }
    Ok(canon_app_dir)
}

fn sync_conversation_back(home: &Path, app_dir: &Path, native_id: &str) {
    clear_revival_state(app_dir);
    let Some(canonical) = conversation_db_path(home, native_id) else {
        return;
    };
    let staged = app_dir.join("conversations").join(format!("{native_id}.db"));
    if staged.is_file() {
        let _ = checkpoint_and_copy_sqlite(&staged, &canonical);
    }
}

async fn supports_isolated_app_data_async(executable: String) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&v) = cache.lock().get(&executable) {
        return v;
    }
    let exe_clone = executable.clone();
    let ok = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || {
            std::process::Command::new(&exe_clone)
                .args(["acp", "--help"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map(|o| {
                    let combined = format!(
                        "{}\n{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    );
                    combined.contains("--gemini-dir") && combined.contains("--app-data-dir")
                })
                .unwrap_or(false)
        }),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(false);
    cache.lock().insert(executable, ok);
    ok
}

fn append_no_proxy_entry(existing: Option<String>, host: &str) -> String {
    let Some(raw) = existing else {
        return host.to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return host.to_string();
    }
    if trimmed.split(',').any(|p| p.trim().eq_ignore_ascii_case(host)) {
        return trimmed.to_string();
    }
    format!("{trimmed},{host}")
}

fn strip_goal_markers(text: &str) -> (String, Option<&'static str>) {
    let mut out = text.to_string();
    let mut status = None;
    for &(marker, outcome) in GOAL_MARKERS {
        if out.contains(marker) {
            status = Some(outcome);
            out = out.replace(marker, "");
        }
    }
    (out, status)
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "[redacted]");
        }
    }
    out
}

const SUBAGENT_POLL_INTERVAL: Duration = Duration::from_millis(750);
const SUBAGENT_LOG_LIMIT: usize = 80;
const SUBAGENT_TRANSCRIPT_READ_LIMIT: usize = 2 * 1024 * 1024;

fn is_gemini_subagent_tool_name(name: &str) -> bool {
    let leaf = name
        .rsplit(|c| matches!(c, ':' | '.' | '/'))
        .next()
        .unwrap_or(name);
    leaf.eq_ignore_ascii_case("invoke_subagent") || leaf.eq_ignore_ascii_case("invoke_agent")
}

fn is_async_subagent_launch_output(tool_name: &str, output: &str) -> bool {
    let leaf = tool_name
        .rsplit(|c| matches!(c, ':' | '.' | '/'))
        .next()
        .unwrap_or(tool_name);
    if !leaf.eq_ignore_ascii_case("invoke_subagent") {
        return false;
    }
    let trimmed = output.trim();
    if trimmed == "Antigravity CLI stopped before reporting the tool result." {
        return false;
    }
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("created the following subagent")
        || trimmed.contains("\"conversationId\"")
        || (lower.contains("conversationid") && trimmed.contains(':'))
        || lower.contains("the subagent will send you a message when it has completed")
}

fn extract_json_conversation_id(text: &str) -> Option<String> {
    let mut search = text;
    while let Some(pos) = search.find("\"conversationId\"") {
        let rest = &search[pos + "\"conversationId\"".len()..];
        let rest = rest.trim_start();
        if let Some(after_colon) = rest.strip_prefix(':') {
            let after_colon = after_colon.trim_start();
            if let Some(after_quote) = after_colon.strip_prefix('"') {
                if let Some(end_quote) = after_quote.find('"') {
                    let candidate = &after_quote[..end_quote];
                    if let Some(valid) = gemini_history::valid_session_id(candidate) {
                        return Some(valid);
                    }
                }
            }
        }
        search = &search[pos + "\"conversationId\"".len()..];
    }
    None
}

fn compact_subagent_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut clipped: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

fn unwrap_transcript_arg(val: &serde_json::Value) -> Option<String> {
    let raw = val.as_str()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        if let Ok(unquoted) = serde_json::from_str::<String>(trimmed) {
            let clean = unquoted.trim();
            return (!clean.is_empty()).then(|| clean.to_string());
        }
    }
    Some(trimmed.to_string())
}

fn format_child_tool_activity(tc: &serde_json::Value) -> Option<String> {
    let name = tc.get("name").and_then(|v| v.as_str())?.trim();
    if name.is_empty() {
        return None;
    }
    let args = tc.get("args").and_then(|v| v.as_object());
    let detail = match name {
        "send_message" => return Some("Sent message to parent".to_string()),
        "run_command" => args
            .and_then(|a| a.get("toolSummary").and_then(unwrap_transcript_arg))
            .or_else(|| args.and_then(|a| a.get("CommandLine").and_then(unwrap_transcript_arg))),
        "read_file" | "edit_file" | "write_file" => args
            .and_then(|a| a.get("Path").and_then(unwrap_transcript_arg))
            .map(|p| {
                Path::new(&p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToString::to_string)
                    .unwrap_or(p)
            }),
        "search_web" => args.and_then(|a| a.get("query").and_then(unwrap_transcript_arg)),
        _ => None,
    };
    match detail {
        Some(d) => Some(compact_subagent_text(&format!("{name}: {d}"), 160)),
        None => Some(compact_subagent_text(name, 80)),
    }
}

fn normalize_sqlite_rfc3339(raw: &str, floor_rfc3339: &str) -> String {
    let normalized = raw.trim().replacen(' ', "T", 1);
    let parsed = chrono::DateTime::parse_from_rfc3339(&normalized).ok();
    let floor = chrono::DateTime::parse_from_rfc3339(floor_rfc3339).ok();
    match (parsed, floor) {
        (Some(dt), Some(fl)) if dt < fl => fl.to_rfc3339(),
        (Some(dt), _) => dt.to_rfc3339(),
        (None, _) => chrono::Utc::now().to_rfc3339(),
    }
}

fn map_gemini_subagent_status(
    raw_status: &str,
    killed: i64,
    not_fully_idle: i64,
    step_count: i64,
    final_pass: bool,
    ended_with_error: bool,
) -> &'static str {
    if killed != 0 {
        return "killed";
    }
    let upper = raw_status.to_ascii_uppercase();
    if upper.contains("ERROR") || upper.contains("FAIL") {
        return "failed";
    }
    if upper.contains("CANCEL")
        || upper.contains("STOP")
        || upper.contains("INTERRUPT")
        || upper.contains("ABORT")
    {
        return "stopped";
    }
    if upper.contains("RUNNING")
        || upper.contains("PENDING")
        || upper.contains("WAITING")
        || not_fully_idle != 0
    {
        return "running";
    }
    if upper.contains("IDLE") || upper.contains("DONE") || upper.contains("COMPLETE") {
        if step_count <= 0 && !final_pass {
            return "running";
        }
        return if ended_with_error { "failed" } else { "completed" };
    }
    "running"
}

fn open_sqlite_readonly(path: &Path) -> Option<rusqlite::Connection> {
    if !path.is_file() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(200));
    Some(conn)
}

#[derive(Debug, Clone)]
struct TrackedGeminiSubagent {
    tool_id: String,
    name: String,
    kind: String,
    started_at: String,
    prompt_snippet: String,
    child_id: Option<String>,
    closed_by_tool_result: bool,
    transcript_offset: u64,
    log: Vec<serde_json::Value>,
    latest_activity: Option<String>,
    final_response: Option<String>,
    last_error: Option<String>,
    ended_with_error: bool,
    last_emitted: Option<(String, Option<String>, Option<String>, usize)>,
}

/// Live on-disk tracker for Antigravity (`agy acp`) background subagents.
///
/// `agy acp` emits `tool_call_update(status="completed")` for `invoke_subagent` with empty output
/// and sends no ACP notifications when children progress or finish. It persists authoritative child
/// lifecycle state in `<app_data_dir>/conversations/<parent>.db` (`steps`),
/// `<app_data_dir>/conversation_summaries.db` (`conversation_summaries`), and
/// `<app_data_dir>/brain/<child>/.system_generated/logs/transcript.jsonl`.
struct GeminiSubagentTracker {
    app_data_dir: PathBuf,
    parent_native_id: String,
    run_id: String,
    secrets: Vec<String>,
    turn_start_step_idx: i64,
    preexisting_children: HashSet<String>,
    entries: Vec<TrackedGeminiSubagent>,
}

impl GeminiSubagentTracker {
    fn new(
        app_data_dir: PathBuf,
        parent_native_id: String,
        run_id: String,
        secrets: Vec<String>,
    ) -> Self {
        let turn_start_step_idx = open_sqlite_readonly(
            &app_data_dir
                .join("conversations")
                .join(format!("{parent_native_id}.db")),
        )
        .and_then(|conn| {
            conn.query_row("SELECT COALESCE(MAX(idx), -1) FROM steps", [], |r| {
                r.get::<_, i64>(0)
            })
            .ok()
        })
        .unwrap_or(-1);
        let mut preexisting_children = HashSet::new();
        if let Some(conn) = open_sqlite_readonly(&app_data_dir.join("conversation_summaries.db")) {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT conversation_id FROM conversation_summaries WHERE parent_conversation_id = ?1",
            ) {
                if let Ok(rows) =
                    stmt.query_map([parent_native_id.as_str()], |r| r.get::<_, String>(0))
                {
                    for cid in rows.flatten() {
                        preexisting_children.insert(cid);
                    }
                }
            }
        }
        Self {
            app_data_dir,
            parent_native_id,
            run_id,
            secrets,
            turn_start_step_idx,
            preexisting_children,
            entries: Vec::new(),
        }
    }

    fn record_tool_started(&mut self, tool_id: &str, tool_name: &str, raw_input: &serde_json::Value) {
        if !is_gemini_subagent_tool_name(tool_name)
            || self.entries.iter().any(|e| e.tool_id == tool_id)
        {
            return;
        }
        let get_str = |keys: &[&str]| -> Option<String> {
            keys.iter().find_map(|k| {
                raw_input
                    .get(*k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
        };
        let name = get_str(&["Role", "role", "agent_name", "TypeName", "type_name"])
            .unwrap_or_else(|| "Antigravity subagent".to_string());
        let kind = get_str(&["TypeName", "type_name", "agent_name"])
            .unwrap_or_else(|| "agent".to_string());
        let prompt_snippet = get_str(&["Prompt", "prompt"])
            .map(|p| p.chars().take(160).collect::<String>())
            .unwrap_or_default();
        self.entries.push(TrackedGeminiSubagent {
            tool_id: tool_id.to_string(),
            name,
            kind,
            started_at: chrono::Utc::now().to_rfc3339(),
            prompt_snippet,
            child_id: None,
            closed_by_tool_result: false,
            transcript_offset: 0,
            log: Vec::new(),
            latest_activity: None,
            final_response: None,
            last_error: None,
            ended_with_error: false,
            last_emitted: None,
        });
    }

    fn record_tool_finished(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        status: &str,
        exit_code: i64,
        output: &str,
    ) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.tool_id == tool_id) else {
            return false;
        };
        let failed = status == "failed" || exit_code != 0;
        if failed || !is_async_subagent_launch_output(tool_name, output) {
            entry.closed_by_tool_result = true;
            return false;
        }
        if entry.child_id.is_none() {
            entry.child_id = extract_json_conversation_id(output);
        }
        true
    }

    fn has_tracked(&self) -> bool {
        self.entries.iter().any(|e| !e.closed_by_tool_result)
    }

    fn read_child_transcript_updates(&self, entry: &mut TrackedGeminiSubagent, child_id: &str) {
        let path = self
            .app_data_dir
            .join("brain")
            .join(child_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        let len = meta.len();
        if len <= entry.transcript_offset {
            return;
        }
        if file.seek(SeekFrom::Start(entry.transcript_offset)).is_err() {
            return;
        }
        let to_read = (len - entry.transcript_offset).min(SUBAGENT_TRANSCRIPT_READ_LIMIT as u64) as usize;
        let mut buf = vec![0u8; to_read];
        let Ok(n) = file.read(&mut buf) else {
            return;
        };
        buf.truncate(n);
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        entry.transcript_offset = entry.transcript_offset.saturating_add((last_nl + 1) as u64);
        let chunk = String::from_utf8_lossy(&buf[..=last_nl]);
        for line in chunk.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            let step_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let step_status = obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let ts = obj
                .get("created_at")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339());

            if step_type == "PLANNER_RESPONSE" {
                let tool_calls = obj.get("tool_calls").and_then(|v| v.as_array());
                if let Some(calls) = tool_calls.filter(|c| !c.is_empty()) {
                    entry.ended_with_error = false;
                    for tc in calls {
                        if let Some(label) = format_child_tool_activity(tc) {
                            let safe = redact_secrets(&label, &self.secrets);
                            Self::push_log(&mut entry.log, &ts, &safe);
                            entry.latest_activity = Some(safe);
                        }
                    }
                } else if let Some(content) = obj
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let safe = compact_subagent_text(&redact_secrets(content, &self.secrets), 240);
                    if !safe.is_empty() {
                        entry.ended_with_error = false;
                        entry.final_response = Some(safe.clone());
                        entry.latest_activity = Some(safe.clone());
                        Self::push_log(&mut entry.log, &ts, &safe);
                    }
                }
            } else if step_status.eq_ignore_ascii_case("ERROR")
                || step_type.eq_ignore_ascii_case("ERROR")
            {
                entry.ended_with_error = true;
                if let Some(content) = obj
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let safe = compact_subagent_text(&redact_secrets(content, &self.secrets), 240);
                    if !safe.is_empty() {
                        entry.last_error = Some(safe.clone());
                        Self::push_log(&mut entry.log, &ts, &safe);
                    }
                }
            }
        }
    }

    fn push_log(log: &mut Vec<serde_json::Value>, ts: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let dup = log
            .last()
            .and_then(|v| v.get("text"))
            .and_then(|v| v.as_str())
            == Some(text);
        if dup {
            return;
        }
        log.push(serde_json::json!({ "ts": ts, "text": text }));
        if log.len() > SUBAGENT_LOG_LIMIT {
            let overflow = log.len() - SUBAGENT_LOG_LIMIT;
            log.drain(..overflow);
        }
    }

    fn resolve_unmapped_tool_ids(&mut self, summary_child_ids: &[String]) {
        if !self
            .entries
            .iter()
            .any(|e| !e.closed_by_tool_result && e.child_id.is_none())
        {
            return;
        }
        let parent_db = self
            .app_data_dir
            .join("conversations")
            .join(format!("{}.db", self.parent_native_id));
        if let Some(conn) = open_sqlite_readonly(&parent_db) {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT metadata, step_payload FROM steps \
                 WHERE idx > ?1 AND instr(CAST(step_payload AS BLOB), CAST('\"conversationId\"' AS BLOB)) > 0 \
                 ORDER BY idx ASC",
            ) {
                if let Ok(rows) = stmt.query_map([self.turn_start_step_idx], |r| {
                    Ok((
                        r.get::<_, Option<Vec<u8>>>(0)?,
                        r.get::<_, Option<Vec<u8>>>(1)?,
                    ))
                }) {
                    for (meta, payload) in rows.flatten() {
                        let payload_str = payload
                            .as_deref()
                            .map(|b| String::from_utf8_lossy(b))
                            .unwrap_or_default();
                        let Some(cid) = extract_json_conversation_id(&payload_str) else {
                            continue;
                        };
                        if self.entries.iter().any(|e| e.child_id.as_deref() == Some(cid.as_str())) {
                            continue;
                        }
                        let meta_str = meta
                            .as_deref()
                            .map(|b| String::from_utf8_lossy(b))
                            .unwrap_or_default();
                        if let Some(entry) = self.entries.iter_mut().find(|e| {
                            !e.closed_by_tool_result
                                && e.child_id.is_none()
                                && (meta_str.contains(&e.tool_id)
                                    || payload_str.contains(&e.tool_id))
                        }) {
                            entry.child_id = Some(cid);
                        }
                    }
                }
            }
        }

        // Fallback: match any remaining unmapped tool call against new child transcripts' step 0 prompt.
        let already_mapped: HashSet<String> = self
            .entries
            .iter()
            .filter_map(|e| e.child_id.clone())
            .collect();
        let unmapped_children: Vec<String> = summary_child_ids
            .iter()
            .filter(|cid| !self.preexisting_children.contains(*cid) && !already_mapped.contains(*cid))
            .cloned()
            .collect();
        if unmapped_children.is_empty() {
            return;
        }
        let mut claimed: HashSet<String> = HashSet::new();
        for entry in &mut self.entries {
            if entry.closed_by_tool_result || entry.child_id.is_some() || entry.prompt_snippet.is_empty() {
                continue;
            }
            for cid in &unmapped_children {
                if claimed.contains(cid) {
                    continue;
                }
                let path = self
                    .app_data_dir
                    .join("brain")
                    .join(cid)
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl");
                let Ok(mut f) = std::fs::File::open(&path) else {
                    continue;
                };
                let mut head = vec![0u8; 4096];
                let Ok(n) = f.read(&mut head) else {
                    continue;
                };
                head.truncate(n);
                if String::from_utf8_lossy(&head).contains(&entry.prompt_snippet) {
                    entry.child_id = Some(cid.clone());
                    claimed.insert(cid.clone());
                    break;
                }
            }
        }
    }

    /// Poll Antigravity's local SQLite & child transcripts and return new `subagent_state` events
    /// for every subagent whose status, activity, summary, or log changed.
    fn poll_events(&mut self, final_pass: bool, fallback_terminal_status: Option<&str>) -> Vec<Event> {
        if !self.has_tracked() {
            return Vec::new();
        }
        struct SummaryRow {
            conversation_id: String,
            agent_name: String,
            status: String,
            step_count: i64,
            not_fully_idle: i64,
            killed: i64,
            last_modified_time: String,
        }
        let mut summaries: HashMap<String, SummaryRow> = HashMap::new();
        let mut summary_ids: Vec<String> = Vec::new();
        if let Some(conn) = open_sqlite_readonly(&self.app_data_dir.join("conversation_summaries.db"))
        {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT conversation_id, agent_name, status, step_count, not_fully_idle, killed, last_modified_time \
                 FROM conversation_summaries WHERE parent_conversation_id = ?1",
            ) {
                if let Ok(rows) = stmt.query_map([self.parent_native_id.as_str()], |r| {
                    Ok(SummaryRow {
                        conversation_id: r.get::<_, String>(0)?,
                        agent_name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        status: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        step_count: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                        not_fully_idle: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                        killed: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        last_modified_time: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    })
                }) {
                    for row in rows.flatten() {
                        summary_ids.push(row.conversation_id.clone());
                        summaries.insert(row.conversation_id.clone(), row);
                    }
                }
            }
        }

        self.resolve_unmapped_tool_ids(&summary_ids);

        let mut events = Vec::new();
        let app_dir_entries = std::mem::take(&mut self.entries);
        let mut updated_entries = Vec::with_capacity(app_dir_entries.len());
        for mut entry in app_dir_entries {
            if entry.closed_by_tool_result {
                updated_entries.push(entry);
                continue;
            }
            let mapped_child = entry.child_id.clone();
            let summary_opt = mapped_child.as_deref().and_then(|cid| summaries.get(cid));
            if let Some(ref cid) = mapped_child {
                self.read_child_transcript_updates(&mut entry, cid);
            }

            let (status_str, ev_ts, resolved_kind) = match summary_opt {
                Some(row) => {
                    let mut st = map_gemini_subagent_status(
                        &row.status,
                        row.killed,
                        row.not_fully_idle,
                        row.step_count,
                        final_pass,
                        entry.ended_with_error,
                    );
                    if final_pass && st == "running" {
                        if let Some(fb) = fallback_terminal_status {
                            st = match fb {
                                "stopped" => "stopped",
                                "failed" => "failed",
                                "killed" => "killed",
                                _ => "completed",
                            };
                        }
                    }
                    let ts = if st == "running" {
                        chrono::Utc::now().to_rfc3339()
                    } else {
                        normalize_sqlite_rfc3339(&row.last_modified_time, &entry.started_at)
                    };
                    let kind = if !entry.kind.is_empty() && entry.kind != "agent" {
                        entry.kind.clone()
                    } else if !row.agent_name.trim().is_empty() {
                        row.agent_name.trim().to_string()
                    } else {
                        "agent".to_string()
                    };
                    (Some(st), ts, kind)
                }
                None if final_pass => {
                    let already_terminal = entry
                        .last_emitted
                        .as_ref()
                        .is_some_and(|(st, _, _, _)| st != "running" && st != "starting");
                    if already_terminal {
                        (None, String::new(), entry.kind.clone())
                    } else {
                        let st = match fallback_terminal_status.unwrap_or("completed") {
                            "stopped" => "stopped",
                            "failed" => "failed",
                            "killed" => "killed",
                            _ => "completed",
                        };
                        (Some(st), chrono::Utc::now().to_rfc3339(), entry.kind.clone())
                    }
                }
                None => (None, String::new(), entry.kind.clone()),
            };

            if let Some(status) = status_str {
                let is_terminal = status != "running" && status != "starting";
                let summary_text = if is_terminal {
                    match status {
                        "failed" => entry.last_error.clone().or_else(|| entry.final_response.clone()),
                        "stopped" => Some("Parent turn stopped".to_string()),
                        "killed" => Some("Subagent killed".to_string()),
                        _ => entry.final_response.clone(),
                    }
                } else {
                    None
                };
                let activity_text = if is_terminal {
                    summary_text.clone().or_else(|| {
                        Some(match status {
                            "failed" => "Subagent failed".to_string(),
                            "stopped" => "Parent turn stopped".to_string(),
                            "killed" => "Subagent killed".to_string(),
                            _ => "Subagent completed".to_string(),
                        })
                    })
                } else {
                    entry
                        .latest_activity
                        .clone()
                        .or_else(|| Some("Running in the background".to_string()))
                };
                let fingerprint = (
                    status.to_string(),
                    activity_text.clone(),
                    summary_text.clone(),
                    entry.log.len(),
                );
                if entry.last_emitted.as_ref() != Some(&fingerprint) {
                    let subagent_id = mapped_child
                        .clone()
                        .unwrap_or_else(|| entry.tool_id.clone());
                    let mut ev = Event {
                        event_type: "subagent_state".into(),
                        ts: ev_ts,
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Gemini),
                        subagent_id: Some(subagent_id.clone()),
                        ..Default::default()
                    };
                    ev.extra
                        .insert("subagent_tool_id".into(), serde_json::json!(&entry.tool_id));
                    ev.extra
                        .insert("subagent_name".into(), serde_json::json!(&entry.name));
                    ev.extra
                        .insert("subagent_kind".into(), serde_json::json!(&resolved_kind));
                    ev.extra
                        .insert("subagent_status".into(), serde_json::json!(status));
                    ev.extra.insert(
                        "subagent_started_at".into(),
                        serde_json::json!(&entry.started_at),
                    );
                    if let Some(ref cid) = mapped_child {
                        ev.extra
                            .insert("subagent_provider_ref".into(), serde_json::json!(cid));
                    }
                    if let Some(ref act) = activity_text {
                        ev.extra
                            .insert("subagent_activity".into(), serde_json::json!(act));
                    }
                    if let Some(ref sum) = summary_text {
                        ev.extra
                            .insert("subagent_summary".into(), serde_json::json!(sum));
                    }
                    if !entry.log.is_empty() {
                        ev.extra
                            .insert("subagent_log".into(), serde_json::Value::Array(entry.log.clone()));
                    }
                    entry.last_emitted = Some(fingerprint);
                    events.push(ev);
                }
            }
            updated_entries.push(entry);
        }
        self.entries = updated_entries;
        events
    }
}

struct AcpTurnProjector {
    run_id: String,
    secrets: Vec<String>,
    block: usize,
    text_open: bool,
    text_part_block: Option<usize>,
    thought_id: Option<String>,
    thought_after_seq: Option<i64>,
    thought_buf: String,
    text_suffix: String,
    thought_suffix: String,
    at_line_start: bool,
    pending_leading_ws: String,
    pending_warning_line: Option<String>,
    emitted_visible_in_block: bool,
    suppressed_in_block: bool,
    need_newline_after_suppress: bool,
    total_output_bytes: usize,
    goal_status: Option<&'static str>,
    calls: HashMap<String, serde_json::Value>,
    tool_kinds: HashMap<String, String>,
    seen: HashSet<String>,
    parts: Vec<String>,
    attempt_text_acc: String,
    attempt_tool_finished: bool,
    subagent_tracker: Option<(Arc<Mutex<GeminiSubagentTracker>>, Arc<Notify>)>,
}

impl AcpTurnProjector {
    fn new(run_id: String, secrets: Vec<String>, block_offset: usize) -> Self {
        Self {
            run_id,
            secrets: secrets.into_iter().filter(|s| !s.is_empty()).collect(),
            block: block_offset,
            text_open: false,
            text_part_block: None,
            thought_id: None,
            thought_after_seq: None,
            thought_buf: String::new(),
            text_suffix: String::new(),
            thought_suffix: String::new(),
            at_line_start: true,
            pending_leading_ws: String::new(),
            pending_warning_line: None,
            emitted_visible_in_block: false,
            suppressed_in_block: false,
            need_newline_after_suppress: false,
            total_output_bytes: 0,
            goal_status: None,
            calls: HashMap::new(),
            tool_kinds: HashMap::new(),
            seen: HashSet::new(),
            parts: Vec::new(),
            attempt_text_acc: String::new(),
            attempt_tool_finished: false,
            subagent_tracker: None,
        }
    }

    /// Release sanitized text for a stream, holding back any suffix that could be the prefix of a
    /// secret or (on the text stream) a `GOAL_MARKERS` sentinel so cross-chunk splits never leak.
    fn release(&mut self, is_text: bool, delta: &str, end: bool) -> String {
        let mut combined = if is_text {
            std::mem::take(&mut self.text_suffix)
        } else {
            std::mem::take(&mut self.thought_suffix)
        };
        combined.push_str(delta);

        let mut held: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
        if is_text {
            let (stripped, status) = strip_goal_markers(&combined);
            combined = stripped;
            if status.is_some() {
                self.goal_status = status;
            }
            for &(marker, _) in GOAL_MARKERS {
                held.push(marker);
            }
        }
        combined = redact_secrets(&combined, &self.secrets);

        if !end && !combined.is_empty() {
            let mut max_tail = 0usize;
            for pattern in &held {
                let pbytes = pattern.as_bytes();
                let cbytes = combined.as_bytes();
                let max_n = cbytes.len().min(pbytes.len().saturating_sub(1));
                for n in 1..=max_n {
                    if cbytes.ends_with(&pbytes[..n])
                        && combined.is_char_boundary(cbytes.len() - n)
                        && n > max_tail
                    {
                        max_tail = n;
                    }
                }
            }
            if max_tail > 0 {
                let split_at = combined.len() - max_tail;
                let tail = combined[split_at..].to_string();
                combined.truncate(split_at);
                if is_text {
                    self.text_suffix = tail;
                } else {
                    self.thought_suffix = tail;
                }
            }
        }
        combined
    }

    fn record_attempt_text(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        if !self.attempt_text_acc.is_empty()
            && !self.attempt_text_acc.ends_with('\n')
            && raw.trim_start().starts_with('⚠')
        {
            self.attempt_text_acc.push('\n');
        }
        self.attempt_text_acc.push_str(raw);
    }

    fn emit_visible_text_event(&mut self, clean: String) -> Event {
        if self.text_part_block == Some(self.block) {
            if let Some(last) = self.parts.last_mut() {
                last.push_str(&clean);
            } else {
                self.parts.push(clean.clone());
            }
        } else {
            self.parts.push(clean.clone());
            self.text_part_block = Some(self.block);
        }
        let item_id = format!("gemini-text-{}", self.block);
        Event {
            event_type: "assistant_text".into(),
            run_id: Some(self.run_id.clone()),
            backend: Some(Backend::Gemini),
            text: Some(clean),
            item_id: Some(item_id),
            delta: Some(true),
            ..Default::default()
        }
    }

    fn finish_warning_line(&mut self, ws: &str, line: &str, had_newline: bool, emit_buf: &mut String) {
        self.record_attempt_text(ws);
        self.record_attempt_text(line);
        // load-bearing: agy acp emits transient cascade failures (HTTP 502/503/504/429,
        // network/high-traffic banners) as `agent_message_chunk` text before either self-retrying
        // or returning so AgentsServer retries with `"go on"`. Recording the raw line in
        // `attempt_text_acc` preserves retry detection while omitting transient banners from
        // user-facing `assistant_text` bubbles. Permanent errors (400/422) and ordinary `⚠` prose
        // still stream normally.
        if gemini_transient_error_label(line, true).is_some() {
            if had_newline {
                self.record_attempt_text("\n");
            }
            self.suppressed_in_block = true;
            if had_newline || ws.contains('\n') {
                self.need_newline_after_suppress = true;
            }
            return;
        }
        if self.need_newline_after_suppress && self.emitted_visible_in_block && !ws.contains('\n') {
            emit_buf.push('\n');
        }
        self.need_newline_after_suppress = false;
        emit_buf.push_str(ws);
        emit_buf.push_str(line);
        self.emitted_visible_in_block = true;
        if had_newline {
            self.pending_leading_ws.push('\n');
        }
    }

    /// Filter sanitized assistant text chunks so transient `⚠` warning banners never leak as
    /// `assistant_text` bubbles, while non-warning text streams immediately with zero line delay.
    fn consume_text_for_emit(&mut self, input: &str, end: bool) -> Vec<Event> {
        let mut emit_buf = String::new();
        let mut rest = input;
        while !rest.is_empty() {
            if let Some(ref mut warning) = self.pending_warning_line {
                if let Some(nl) = rest.find('\n') {
                    warning.push_str(&rest[..nl]);
                    let line = self.pending_warning_line.take().unwrap();
                    let ws = std::mem::take(&mut self.pending_leading_ws);
                    self.finish_warning_line(&ws, &line, true, &mut emit_buf);
                    rest = &rest[nl + 1..];
                    self.at_line_start = true;
                } else {
                    warning.push_str(rest);
                    rest = "";
                }
                continue;
            }
            if self.at_line_start {
                let mut non_ws = None;
                for (idx, ch) in rest.char_indices() {
                    if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
                        non_ws = Some((idx, ch));
                        break;
                    }
                }
                let Some((idx, ch)) = non_ws else {
                    self.pending_leading_ws.push_str(rest);
                    rest = "";
                    continue;
                };
                self.pending_leading_ws.push_str(&rest[..idx]);
                rest = &rest[idx..];
                if ch == '⚠' {
                    self.pending_warning_line = Some(String::new());
                    continue;
                }
                let ws = std::mem::take(&mut self.pending_leading_ws);
                if self.need_newline_after_suppress && self.emitted_visible_in_block && !ws.contains('\n') {
                    emit_buf.push('\n');
                }
                self.need_newline_after_suppress = false;
                if !ws.is_empty() {
                    self.record_attempt_text(&ws);
                    emit_buf.push_str(&ws);
                }
                self.at_line_start = false;
            }
            if let Some(nl) = rest.find('\n') {
                let seg = &rest[..nl];
                if !seg.is_empty() {
                    self.record_attempt_text(seg);
                    emit_buf.push_str(seg);
                    self.emitted_visible_in_block = true;
                }
                self.pending_leading_ws.push('\n');
                self.at_line_start = true;
                rest = &rest[nl + 1..];
            } else {
                self.record_attempt_text(rest);
                emit_buf.push_str(rest);
                self.emitted_visible_in_block = true;
                rest = "";
            }
        }
        if end {
            if let Some(line) = self.pending_warning_line.take() {
                let ws = std::mem::take(&mut self.pending_leading_ws);
                self.finish_warning_line(&ws, &line, false, &mut emit_buf);
            } else if !self.pending_leading_ws.is_empty() {
                let ws = std::mem::take(&mut self.pending_leading_ws);
                self.record_attempt_text(&ws);
                if self.emitted_visible_in_block || !self.suppressed_in_block {
                    emit_buf.push_str(&ws);
                }
            }
        }
        if emit_buf.is_empty() {
            Vec::new()
        } else {
            vec![self.emit_visible_text_event(emit_buf)]
        }
    }

    fn flush(&mut self, keep_partial_thought: bool) -> Vec<Event> {
        let mut out = Vec::new();
        let rest_text = self.release(true, "", true);
        if !rest_text.is_empty() || self.pending_warning_line.is_some() || !self.pending_leading_ws.is_empty() {
            out.extend(self.consume_text_for_emit(&rest_text, true));
        }
        self.text_open = false;
        self.text_part_block = None;
        self.at_line_start = true;
        self.emitted_visible_in_block = false;
        self.suppressed_in_block = false;
        self.need_newline_after_suppress = false;
        if let Some(tid) = self.thought_id.take() {
            let after_seq = self.thought_after_seq.take();
            let rest_thought = self.release(false, "", true);
            if !rest_thought.is_empty() {
                self.thought_buf.push_str(&rest_thought);
                let delta_ev = Event {
                    event_type: "reasoning_delta".into(),
                    run_id: Some(self.run_id.clone()),
                    backend: Some(Backend::Gemini),
                    text: Some(rest_thought),
                    item_id: Some(tid.clone()),
                    reasoning_after_seq: after_seq,
                    ..Default::default()
                };
                out.push(delta_ev);
            }
            let cleaned = std::mem::take(&mut self.thought_buf);
            if !cleaned.trim().is_empty() {
                let summary = Event {
                    event_type: "reasoning_summary".into(),
                    run_id: Some(self.run_id.clone()),
                    backend: Some(Backend::Gemini),
                    phase: Some("summary".into()),
                    text: Some(cleaned),
                    item_id: Some(tid.clone()),
                    reasoning_after_seq: after_seq,
                    partial: keep_partial_thought,
                    ..Default::default()
                };
                out.push(summary);
            }
            if !keep_partial_thought {
                let done_ev = Event {
                    event_type: "reasoning_done".into(),
                    run_id: Some(self.run_id.clone()),
                    backend: Some(Backend::Gemini),
                    item_id: Some(tid),
                    reasoning_after_seq: after_seq,
                    ..Default::default()
                };
                out.push(done_ev);
            }
        }
        out
    }

    fn close_open_tools(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        for (call_id, tool) in self.calls.drain() {
            let mut ev = Event {
                event_type: "tool_finished".into(),
                run_id: Some(self.run_id.clone()),
                backend: Some(Backend::Gemini),
                tool_id: Some(call_id),
                tool_name: tool.get("name").and_then(|v| v.as_str()).map(ToString::to_string),
                tool: Some(tool),
                output: Some("Antigravity CLI stopped before reporting the tool result.".into()),
                ..Default::default()
            };
            ev.extra.insert("exit_code".into(), serde_json::Value::Null);
            out.push(ev);
        }
        out
    }

    fn handle_update(&mut self, update: &serde_json::Value, current_seq: i64) -> Result<Vec<Event>, String> {
        let kind = update.get("sessionUpdate").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "agent_thought_chunk" => {
                let content = update.get("content");
                let text = content
                    .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if text.is_empty() {
                    return Ok(Vec::new());
                }
                self.total_output_bytes = self.total_output_bytes.saturating_add(text.len());
                if self.total_output_bytes > MAX_TURN_OUTPUT_BYTES {
                    return Err("Antigravity response exceeds the output limit.".into());
                }
                let mut out = if self.thought_id.is_some() {
                    Vec::new()
                } else {
                    self.flush(false)
                };
                if self.thought_id.is_none() {
                    self.block += 1;
                    self.thought_id = Some(format!("gemini-thought-{}", self.block));
                    self.thought_after_seq = Some(current_seq);
                }
                let clean_delta = self.release(false, text, false);
                if !clean_delta.is_empty() {
                    self.thought_buf.push_str(&clean_delta);
                    let tid = self.thought_id.clone().unwrap_or_default();
                    let ev = Event {
                        event_type: "reasoning_delta".into(),
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Gemini),
                        text: Some(clean_delta),
                        item_id: Some(tid),
                        reasoning_after_seq: self.thought_after_seq,
                        ..Default::default()
                    };
                    out.push(ev);
                }
                Ok(out)
            }
            "agent_message_chunk" => {
                let content = update.get("content");
                let text = content
                    .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if text.is_empty() {
                    return Ok(Vec::new());
                }
                self.total_output_bytes = self.total_output_bytes.saturating_add(text.len());
                if self.total_output_bytes > MAX_TURN_OUTPUT_BYTES {
                    return Err("Antigravity response exceeds the output limit.".into());
                }
                let mut out = if self.text_open {
                    Vec::new()
                } else {
                    self.flush(false)
                };
                if !self.text_open {
                    self.block += 1;
                    self.text_open = true;
                }
                let clean = self.release(true, text, false);
                if !clean.is_empty() {
                    out.extend(self.consume_text_for_emit(&clean, false));
                }
                Ok(out)
            }
            "tool_call" | "tool_call_update" => {
                let Some(call_id) = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .filter(|s| {
                        !s.is_empty()
                            && s.len() <= 256
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
                    })
                else {
                    return Ok(Vec::new());
                };
                let mut out = self.flush(false);
                let redacted_str = redact_secrets(&update.to_string(), &self.secrets);
                let safe_update: serde_json::Value =
                    serde_json::from_str(&redacted_str).unwrap_or_else(|_| update.clone());

                if !self.seen.contains(call_id) && self.seen.len() < 4096 {
                    let raw_input = safe_update
                        .get("rawInput")
                        .filter(|v| v.is_object())
                        .or_else(|| safe_update.get("args").filter(|v| v.is_object()))
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    let name = safe_update
                        .get("name")
                        .or_else(|| safe_update.get("title"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .chars()
                        .take(256)
                        .collect::<String>();
                    let mut tool = serde_json::json!({
                        "id": call_id,
                        "name": name,
                        "input": raw_input,
                    });
                    if let Some(title) = safe_update.get("title").and_then(|v| v.as_str()) {
                        if let Some(obj) = tool.as_object_mut() {
                            obj.insert(
                                "title".into(),
                                serde_json::json!(title.chars().take(1000).collect::<String>()),
                            );
                        }
                    }
                    self.seen.insert(call_id.to_string());
                    if let Some(tk) = safe_update.get("kind").and_then(|v| v.as_str()) {
                        self.tool_kinds.insert(call_id.to_string(), tk.to_string());
                    }
                    self.calls.insert(call_id.to_string(), tool.clone());
                    if let Some((ref tracker, _)) = self.subagent_tracker {
                        tracker.lock().record_tool_started(call_id, &name, &raw_input);
                    }
                    let ev = Event {
                        event_type: "tool_started".into(),
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Gemini),
                        tool_id: Some(call_id.to_string()),
                        tool: Some(tool),
                        tool_name: Some(name),
                        tool_input: Some(raw_input),
                        ..Default::default()
                    };
                    out.push(ev);
                }

                let status = safe_update
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if matches!(status, "completed" | "failed") {
                    if let Some(tool) = self.calls.remove(call_id) {
                        self.attempt_tool_finished = true;
                        let raw_out = safe_update.get("rawOutput");
                        let mut output_str = raw_out
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string)
                            .or_else(|| {
                                raw_out
                                    .and_then(|v| v.get("output"))
                                    .and_then(|v| v.as_str())
                                    .map(ToString::to_string)
                            })
                            .unwrap_or_default();
                        if output_str.is_empty() {
                            if let Some(parts) =
                                safe_update.get("content").and_then(|v| v.as_array())
                            {
                                for part in parts {
                                    if let Some(t) = part
                                        .pointer("/content/text")
                                        .and_then(|v| v.as_str())
                                    {
                                        output_str.push_str(t);
                                    }
                                }
                            }
                        }
                        if output_str.is_empty() {
                            if let Some(raw_val) = raw_out {
                                let non_empty_structured = match raw_val {
                                    serde_json::Value::Object(map) => !map.is_empty(),
                                    serde_json::Value::Array(arr) => !arr.is_empty(),
                                    _ => false,
                                };
                                if non_empty_structured {
                                    output_str = raw_val.to_string();
                                }
                            }
                        }
                        let exit_code = raw_out
                            .and_then(|v| v.get("exit_code"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(if status == "failed" { 1 } else { 0 });
                        let truncated: String = output_str.chars().take(12000).collect();
                        let tname_ref = tool.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        if let Some((ref tracker, ref notify)) = self.subagent_tracker {
                            if tracker.lock().record_tool_finished(
                                call_id,
                                tname_ref,
                                status,
                                exit_code,
                                &truncated,
                            ) {
                                notify.notify_one();
                            }
                        }
                        let ev = Event {
                            event_type: "tool_finished".into(),
                            run_id: Some(self.run_id.clone()),
                            backend: Some(Backend::Gemini),
                            tool_id: Some(call_id.to_string()),
                            tool_name: tool
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string),
                            tool: Some(tool),
                            output: Some(truncated),
                            exit_code: Some(exit_code as i32),
                            ..Default::default()
                        };
                        out.push(ev);
                    }
                }
                Ok(out)
            }
            _ => Ok(Vec::new()),
        }
    }
}

fn build_decline_permission_reply(params: &serde_json::Value) -> serde_json::Value {
    let reject_id = params
        .get("options")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|opt| {
                (opt.get("kind").and_then(|v| v.as_str()) == Some("reject_once"))
                    .then(|| opt.get("optionId").and_then(|v| v.as_str()))
                    .flatten()
            })
        });
    match reject_id {
        Some(opt_id) => serde_json::json!({
            "result": { "outcome": { "outcome": "selected", "optionId": opt_id } }
        }),
        None => serde_json::json!({
            "result": { "outcome": { "outcome": "cancelled" } }
        }),
    }
}

/// Approve any `session/request_permission` prompt in `full_access` Antigravity chats
/// (preferring `allow_always`, then `allow_once`, then any non-reject option).
pub(crate) fn build_allow_all_permission_reply(params: &serde_json::Value) -> serde_json::Value {
    let allow_id = params
        .get("options")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            let pick = |target: &str| {
                arr.iter().find_map(|opt| {
                    (opt.get("kind").and_then(|v| v.as_str()) == Some(target))
                        .then(|| opt.get("optionId").and_then(|v| v.as_str()))
                        .flatten()
                })
            };
            pick("allow_always").or_else(|| pick("allow_once")).or_else(|| {
                arr.iter().find_map(|opt| {
                    let kind = opt.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                    (!kind.starts_with("reject"))
                        .then(|| opt.get("optionId").and_then(|v| v.as_str()))
                        .flatten()
                })
            })
        });
    match allow_id {
        Some(opt_id) => serde_json::json!({
            "result": { "outcome": { "outcome": "selected", "optionId": opt_id } }
        }),
        None => build_decline_permission_reply(params),
    }
}

/// Answer read-only side chat permission requests (`gemini_agent_client.allow_commands` parity):
/// allow read/search/fetch/execute via `allow_once`; decline edits, MCP tools, and everything else.
pub(crate) fn build_allow_commands_permission_reply(
    params: &serde_json::Value,
    allow_execute: bool,
) -> serde_json::Value {
    let tool_kind = params
        .get("toolCall")
        .and_then(|t| t.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let allowed_kind = matches!(tool_kind, "read" | "search" | "fetch")
        || (allow_execute && tool_kind == "execute");
    if allowed_kind {
        let allow_id = params
            .get("options")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find_map(|opt| {
                    (opt.get("kind").and_then(|v| v.as_str()) == Some("allow_once"))
                        .then(|| opt.get("optionId").and_then(|v| v.as_str()))
                        .flatten()
                })
            });
        if let Some(opt_id) = allow_id {
            return serde_json::json!({
                "result": { "outcome": { "outcome": "selected", "optionId": opt_id } }
            });
        }
    }
    build_decline_permission_reply(params)
}

#[derive(Debug, Clone)]
pub(crate) struct AntigravityQuestionMapping {
    pub id: String,
    pub multi_select: bool,
    pub other_key: Option<String>,
    pub options: Vec<(String, String)>, // (const_id, title_label)
}

#[derive(Debug, Clone)]
pub(crate) enum AntigravityElicitationPlan {
    Questions {
        params: serde_json::Value,
        mappings: Vec<AntigravityQuestionMapping>,
    },
    GenericForm {
        params: serde_json::Value,
    },
}

fn parse_antigravity_question_index(key: &str) -> Option<usize> {
    let rest = key.strip_prefix('q')?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok().filter(|&n| n > 0)
}

fn extract_schema_options(schema: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in ["oneOf", "anyOf"] {
        if let Some(items) = schema.get(key).and_then(|v| v.as_array()) {
            for item in items {
                if let Some(const_id) = item.get("const").and_then(|v| v.as_str()) {
                    let label = item
                        .get("title")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(const_id);
                    out.push((const_id.to_string(), label.to_string()));
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
    }
    if let Some(enums) = schema.get("enum").and_then(|v| v.as_array()) {
        for item in enums {
            if let Some(s) = item.as_str() {
                out.push((s.to_string(), s.to_string()));
            }
        }
    }
    out
}

/// Classify an Antigravity ACP `elicitation/create` payload: `agy` encodes built-in `ask_question`
/// tool calls as `mode: "form"` with `q1`/`q1_other`, `q2`/`q2_other`, ... properties; convert
/// those to canonical `item/tool/requestUserInput` questions while preserving non-question forms.
pub(crate) fn parse_antigravity_elicitation(params: &serde_json::Value) -> AntigravityElicitationPlan {
    let is_form = params
        .get("mode")
        .and_then(|v| v.as_str())
        .map(|m| m.eq_ignore_ascii_case("form"))
        .unwrap_or(true);
    let Some(props) = params
        .pointer("/requestedSchema/properties")
        .and_then(|v| v.as_object())
    else {
        return AntigravityElicitationPlan::GenericForm { params: params.clone() };
    };
    if !is_form || props.is_empty() {
        return AntigravityElicitationPlan::GenericForm { params: params.clone() };
    }
    let mut indexed: Vec<(usize, String)> = Vec::new();
    let mut q_keys: HashSet<String> = HashSet::new();
    for k in props.keys() {
        if let Some(idx) = parse_antigravity_question_index(k) {
            indexed.push((idx, k.clone()));
            q_keys.insert(k.clone());
        }
    }
    if indexed.is_empty() {
        return AntigravityElicitationPlan::GenericForm { params: params.clone() };
    }
    let all_belong_to_questions = props.keys().all(|k| {
        q_keys.contains(k)
            || k.strip_suffix("_other")
                .is_some_and(|base| q_keys.contains(base))
    });
    if !all_belong_to_questions {
        return AntigravityElicitationPlan::GenericForm { params: params.clone() };
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let mut questions = Vec::with_capacity(indexed.len());
    let mut mappings = Vec::with_capacity(indexed.len());
    for (_, key) in indexed {
        let Some(prop) = props.get(&key) else {
            continue;
        };
        let multi_select = prop.get("type").and_then(|v| v.as_str()) == Some("array");
        let option_source = if multi_select {
            prop.get("items").unwrap_or(prop)
        } else {
            prop
        };
        let options = extract_schema_options(option_source);
        let other_candidate = format!("{key}_other");
        let other_key = props.contains_key(&other_candidate).then_some(other_candidate);
        let question_text = prop
            .get("title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&key);
        let ui_options: Vec<serde_json::Value> = options
            .iter()
            .map(|(_, label)| serde_json::json!({ "label": label }))
            .collect();
        questions.push(serde_json::json!({
            "id": key,
            "question": question_text,
            "isOther": other_key.is_some(),
            "multiSelect": multi_select,
            "options": ui_options,
        }));
        mappings.push(AntigravityQuestionMapping {
            id: key,
            multi_select,
            other_key,
            options,
        });
    }
    AntigravityElicitationPlan::Questions {
        params: serde_json::json!({ "questions": questions }),
        mappings,
    }
}

/// Convert a resolved AgentsDock interaction response back into an ACP `elicitation/create` result.
pub(crate) fn build_antigravity_elicitation_reply(
    plan: &AntigravityElicitationPlan,
    response: &serde_json::Value,
) -> serde_json::Value {
    let AntigravityElicitationPlan::Questions { mappings, .. } = plan else {
        return serde_json::json!({ "result": response });
    };
    if response.get("decision").and_then(|v| v.as_str()) == Some("cancel") {
        return serde_json::json!({ "result": { "action": "cancel" } });
    }
    let Some(answers_obj) = response.get("answers").and_then(|v| v.as_object()) else {
        return serde_json::json!({ "result": { "action": "decline" } });
    };
    let mut content = serde_json::Map::new();
    for m in mappings {
        let Some(raw) = answers_obj.get(&m.id) else {
            continue;
        };
        let values: Vec<String> = match raw {
            serde_json::Value::Object(o) => o
                .get("answers")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            serde_json::Value::Array(arr) => arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                .collect(),
            serde_json::Value::String(s) => {
                let t = s.trim();
                if t.is_empty() { Vec::new() } else { vec![t.to_string()] }
            }
            _ => Vec::new(),
        };
        if values.is_empty() {
            continue;
        }
        let mut matched_consts: Vec<String> = Vec::new();
        let mut other_texts: Vec<String> = Vec::new();
        for val in values {
            if let Some((cid, _)) = m.options.iter().find(|(cid, lbl)| lbl == &val || cid == &val) {
                if !matched_consts.contains(cid) {
                    matched_consts.push(cid.clone());
                }
            } else {
                other_texts.push(val);
            }
        }
        if m.multi_select {
            if !matched_consts.is_empty() {
                content.insert(m.id.clone(), serde_json::json!(matched_consts));
            }
            if !other_texts.is_empty() {
                if let Some(ref ok) = m.other_key {
                    content.insert(ok.clone(), serde_json::json!(other_texts.join(", ")));
                } else {
                    let mut combined = matched_consts;
                    combined.extend(other_texts);
                    content.insert(m.id.clone(), serde_json::json!(combined));
                }
            }
        } else {
            if let Some(cid) = matched_consts.first() {
                content.insert(m.id.clone(), serde_json::json!(cid));
            }
            if !other_texts.is_empty() {
                if let Some(ref ok) = m.other_key {
                    content.insert(ok.clone(), serde_json::json!(other_texts.join(", ")));
                } else if !content.contains_key(&m.id) {
                    content.insert(m.id.clone(), serde_json::json!(other_texts.join(", ")));
                }
            }
        }
    }
    if content.is_empty() {
        serde_json::json!({ "result": { "action": "decline" } })
    } else {
        serde_json::json!({ "result": { "action": "accept", "content": serde_json::Value::Object(content) } })
    }
}

/// Allow `session/request_permission` for `default`/`accept_edits` Antigravity chats ONLY when
/// the requested command directly invokes `$AGENTSDOCK_HELPER_BIN helper ...` without chaining.
fn is_scoped_helper_permission_request(params: &serde_json::Value) -> bool {
    let Some(tool) = params.get("toolCall") else {
        return false;
    };
    if tool.get("kind").and_then(|v| v.as_str()) != Some("execute") {
        return false;
    }
    let cmd = tool
        .pointer("/rawInput/command")
        .or_else(|| tool.pointer("/rawInput/cmd"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if cmd.is_empty() {
        return false;
    }
    // Reject obvious command chaining / subshell expansion outside the helper invocation.
    if cmd.contains("&&")
        || cmd.contains("||")
        || cmd.contains(';')
        || cmd.contains('|')
        || cmd.contains('`')
        || cmd.contains("$(")
    {
        return false;
    }
    let starts_with_helper_var = cmd.starts_with("\"$AGENTSDOCK_HELPER_BIN\" helper ")
        || cmd.starts_with("$AGENTSDOCK_HELPER_BIN helper ");
    let starts_with_exe = std::env::current_exe().ok().is_some_and(|exe| {
        let s = exe.to_string_lossy();
        cmd.starts_with(&format!("\"{s}\" helper ")) || cmd.starts_with(&format!("{s} helper "))
    });
    starts_with_helper_var || starts_with_exe
}

/// Allow `session/request_permission` for the run-bound AgentsDock internal MCP server
/// (`agentsdock_internal_provider_9f3a2c71`) outside `full_access` without opening any other MCP
/// server or file-mutation tool.
fn is_scoped_provider_mcp_permission_request(params: &serde_json::Value) -> bool {
    let Some(tool) = params.get("toolCall") else {
        return false;
    };
    let kind = tool.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if matches!(kind, "execute" | "edit" | "delete" | "write") {
        return false;
    }
    let matches_internal = |raw: &str| {
        let s = raw.trim();
        s == MCP_SERVER_NAME
            || s == format!("mcp__{MCP_SERVER_NAME}__run")
            || s == format!("{MCP_SERVER_NAME}:run")
            || s == format!("{MCP_SERVER_NAME}/run")
            || s == format!("{MCP_SERVER_NAME}.run")
            || s.contains(MCP_SERVER_NAME)
    };
    let name_match = tool.get("name").and_then(|v| v.as_str()).is_some_and(matches_internal);
    let title_match = tool.get("title").and_then(|v| v.as_str()).is_some_and(matches_internal);
    let server_match = tool
        .get("serverName")
        .or_else(|| tool.get("mcpServer"))
        .or_else(|| tool.pointer("/rawInput/serverName"))
        .or_else(|| tool.pointer("/rawInput/mcpServer"))
        .or_else(|| tool.pointer("/_meta/mcpServer"))
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.trim() == MCP_SERVER_NAME);
    name_match || title_match || server_match
}

fn build_allow_once_permission_reply(params: &serde_json::Value) -> serde_json::Value {
    let allow_id = params
        .get("options")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|opt| {
                (opt.get("kind").and_then(|v| v.as_str()) == Some("allow_once"))
                    .then(|| opt.get("optionId").and_then(|v| v.as_str()))
                    .flatten()
            })
        });
    match allow_id {
        Some(opt_id) => serde_json::json!({
            "result": { "outcome": { "outcome": "selected", "optionId": opt_id } }
        }),
        None => build_decline_permission_reply(params),
    }
}

/// Return only known, public, credential/prompt-free failure messages (never leak raw prompts).
pub fn map_public_acp_failure(raw: &str) -> String {
    if raw.contains("Authentication required") {
        return "Antigravity CLI could not sign in with the gateway's Gemini API key.".into();
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("not found") && lower.contains("conversation") {
        return "Antigravity CLI could not resume this conversation in its original workspace."
            .into();
    }
    for known in [
        gateway_error_message(422, true),
        gateway_error_message(400, false),
        gateway_error_message(401, false),
        gateway_error_message(403, false),
        gateway_error_message(429, false),
        gateway_error_message(502, false),
        "Antigravity response exceeds the output limit.",
        UNCONFIRMED_GOAL_CLEAR,
        "The model declined to answer.",
        "Antigravity CLI timed out.",
        "The original Antigravity workspace is unavailable.",
    ] {
        if raw.contains(known) {
            return known.to_string();
        }
    }
    if raw.starts_with("Antigravity kept failing with ") {
        return raw.to_string();
    }
    "Antigravity CLI could not complete the turn.".into()
}

/// Build an ACP `mcpServers` entry for run-bound provider tools (redacting `secret` in projector).
pub fn build_run_bound_mcp_server(port: u16, secret: &str, script_path: &Path) -> serde_json::Value {
    serde_json::json!({
        "name": MCP_SERVER_NAME,
        "command": "python3",
        "args": [script_path.to_string_lossy().to_string(), "--mcp"],
        "env": [
            { "name": "AGENTSDOCK_CURSOR_TOOL_PORT", "value": port.to_string() },
            { "name": "AGENTSDOCK_CURSOR_TOOL_SECRET", "value": secret },
        ],
    })
}

#[derive(Debug, Clone, Default)]
pub struct GeminiSteerInput {
    pub queued_id: Option<String>,
    pub prompt: String,
    pub display_prompt: Option<String>,
    pub file_ids: Vec<String>,
    pub chat_references: Vec<ChatReference>,
    pub team_references: Vec<TeamReference>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GeminiSteerResult {
    pub ok: bool,
    pub queued_id: Option<String>,
    pub run_id: String,
    pub native_steer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<Event>,
}

struct GeminiSteerRequest {
    input: GeminiSteerInput,
    reply: oneshot::Sender<Result<GeminiSteerResult, String>>,
}

fn active_steer_queues() -> &'static Mutex<HashMap<String, (String, mpsc::Sender<GeminiSteerRequest>)>> {
    static QUEUES: OnceLock<Mutex<HashMap<String, (String, mpsc::Sender<GeminiSteerRequest>)>>> =
        OnceLock::new();
    QUEUES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn is_gemini_session_steerable(session_id: &str) -> bool {
    active_steer_queues().lock().contains_key(session_id)
}

/// Deliver a native mid-turn ACP steering message to a live Gemini turn.
pub async fn steer_gemini_turn(
    session_id: &str,
    input: GeminiSteerInput,
) -> Result<GeminiSteerResult, String> {
    let tx = {
        active_steer_queues()
            .lock()
            .get(session_id)
            .map(|(_, tx)| tx.clone())
    }
    .ok_or_else(|| "No active steerable Antigravity turn for this session.".to_string())?;
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.send(GeminiSteerRequest { input, reply: reply_tx })
        .await
        .map_err(|_| "The active Antigravity turn finished before steering delivery.".to_string())?;
    reply_rx
        .await
        .map_err(|_| "The active Antigravity turn closed before acknowledging steer.".to_string())?
}

fn effective_gemini_turn_timeout_seconds(override_secs: Option<u64>) -> u64 {
    if let Some(s) = override_secs {
        return s;
    }
    if let Ok(raw) = std::env::var("AGENTSDOCK_GEMINI_TURN_TIMEOUT_SECONDS") {
        if let Ok(parsed) = raw.trim().parse::<u64>() {
            return parsed;
        }
    }
    gemini_turn_timeout_seconds()
}

fn default_state_dir() -> PathBuf {
    for key in ["AGENTSDOCK_STATE_DIR", "ZENITHDOCK_STATE_DIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return PathBuf::from(v.trim());
            }
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".agentsdock")
}

#[derive(Default)]
pub struct GeminiRunOverrides {
    pub program: Option<String>,
    pub hub_key: Option<String>,
    pub upstream_base: Option<String>,
    pub retry_waits: Option<Vec<Duration>>,
    pub isolate_app_data: Option<bool>,
    pub mcp_servers: Vec<serde_json::Value>,
    pub extra_env: BTreeMap<String, String>,
    pub extra_secrets: Vec<String>,
    pub additional_directories: Vec<String>,
    pub runtime_context: Option<String>,
    pub provider_instructions: Option<String>,
    pub instruction_hash: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub turn_timeout_secs: Option<u64>,
    pub home_dir: Option<PathBuf>,
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

fn collect_additional_directories(
    state_dir: &Path,
    home: Option<&Path>,
    session_id: &str,
    extra: &[String],
) -> Vec<String> {
    let mut dirs = Vec::new();
    if let Ok(safe_sid) = sanitize_path_segment(session_id) {
        // Rust uploads live under sessions; an imported chat can still have the legacy file tree.
        for dir in [
            state_dir.join("canvases").join(&safe_sid),
            state_dir.join("sessions").join(&safe_sid).join("files"),
            state_dir.join("files").join(&safe_sid),
        ] {
            if dir.is_dir() {
                if let Ok(canon) = std::fs::canonicalize(&dir) {
                    let s = canon.to_string_lossy().to_string();
                    if !dirs.contains(&s) {
                        dirs.push(s);
                    }
                }
            }
        }
    }
    let is_remote = crate::hub_provider_auth::hub_provider_install().is_some();
    for s in crate::gemini_skills::runtime_skill_directories_for(home, state_dir, is_remote) {
        if !dirs.contains(&s) {
            dirs.push(s);
        }
    }
    for d in extra {
        if !d.trim().is_empty() && !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    dirs
}

/// Run one Antigravity (`Backend::Gemini`) turn through the NVIDIA Inference Hub loopback gateway
/// and `agy acp` JSON-RPC 2.0 protocol (`initialize` -> `authenticate: gemini-api-key` ->
/// `session/new|resume` -> `session/set_config_option` -> `session/set_mode` -> `session/prompt`),
/// with bounded-backoff auto-recovery, fuseable cancellation, env secret scrubbing, native mid-turn
/// steering, context envelopes, and `additionalDirectories` / `mcpServers` support.
pub async fn run_gemini_acp_turn(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
    cancel_rx: oneshot::Receiver<()>,
    overrides: Option<GeminiRunOverrides>,
) {
    // Bridge the one-shot cancellation signal to a fuseable watch channel so polling cancellation
    // across multiple RPC calls and retry waits can NEVER double-poll panic!
    let (cancel_watch_tx, mut cancel_watch_rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = cancel_rx.await;
        let _ = cancel_watch_tx.send(true);
    });

    let session_id = sess.id.clone();
    let ov = overrides.unwrap_or_default();
    let program_override = ov.program;
    let hub_key_override = ov.hub_key;
    let upstream_base = ov.upstream_base.unwrap_or_else(|| DEFAULT_UPSTREAM_HUB.to_string());
    let retry_waits = ov.retry_waits.unwrap_or_else(gemini_retry_waits);
    let isolate_override = ov.isolate_app_data;
    let mcp_servers = ov.mcp_servers;
    let extra_env = ov.extra_env;
    let extra_secrets = ov.extra_secrets;
    let extra_dirs = ov.additional_directories;
    let runtime_context = ov.runtime_context.unwrap_or_default();
    let provider_instructions = ov.provider_instructions;
    let instruction_hash = ov.instruction_hash;
    let state_dir = ov.state_dir.unwrap_or_else(default_state_dir);
    let timeout_secs = effective_gemini_turn_timeout_seconds(ov.turn_timeout_secs);
    let home = ov.home_dir.or_else(home_dir);

    let executable = match program_override {
        Some(p) if !p.is_empty() => p,
        _ => match resolve_provider_binary(Backend::Gemini) {
            Some(p) => p,
            None => {
                emit_terminal_error(&store, &session_id, &run_id, "Antigravity CLI (agy) is not installed or not on PATH.");
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        },
    };

    // Fail-closed `gemini_session_cwd` guard: reject missing workspaces or mismatched resume cwd.
    let raw_cwd = sess
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));
    let Ok(cwd) = std::fs::canonicalize(&raw_cwd) else {
        emit_terminal_error(&store, &session_id, &run_id, "The original Antigravity workspace is unavailable.");
        store.finish_active_run(&session_id, &run_id);
        return;
    };
    if !cwd.is_dir() {
        emit_terminal_error(&store, &session_id, &run_id, "The original Antigravity workspace is unavailable.");
        store.finish_active_run(&session_id, &run_id);
        return;
    }

    let raw_resume = existing_resume_id(&sess);
    let initial_resume_id = raw_resume.clone();
    if raw_resume.is_some() {
        if let Some(expected_cwd) = sess.extra.get("gemini_session_cwd").and_then(|v| v.as_str()) {
            let expected_canon = std::fs::canonicalize(expected_cwd).ok();
            if expected_canon.as_deref() != Some(cwd.as_path()) {
                emit_terminal_error(
                    &store,
                    &session_id,
                    &run_id,
                    "The original Antigravity workspace is unavailable.",
                );
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        }
    }

    let perm_mode = resolve_permission_mode(&sess);
    let full_access = perm_mode == "full_access";
    let acp_mode = match perm_mode {
        "accept_edits" => "accept-edits",
        "plan" => "plan",
        _ => "default",
    };
    let active_model = normalize_model_family(sess.model.as_deref());
    let active_effort = sess
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_GEMINI_EFFORT)
        .to_string();

    let isolate = match isolate_override {
        Some(v) => v,
        None => supports_isolated_app_data_async(executable.clone()).await,
    };
    let rel_app_data = sanitize_path_segment(&session_id)
        .ok()
        .map(|safe| format!("antigravity-cli/.agentsdock-sessions/{safe}"));

    // Determine whether native conversation DB exists; if absent, fall back to `build_fork_memory`.
    let mut synthesized_memory: Option<String> = sess
        .extra
        .get("memory_seed")
        .and_then(|v| v.as_str())
        .filter(|_| !sess.memory_seed_used)
        .map(ToString::to_string);

    let mut current_resume: Option<String> = match raw_resume {
        Some(id) if is_valid_uuid_session_id(&id) => {
            if isolate_override == Some(false) {
                Some(id)
            } else {
                let exists = home
                    .as_deref()
                    .and_then(|h| conversation_db_path(h, &id))
                    .map(|p| p.is_file())
                    .unwrap_or(false);
                if exists {
                    Some(id)
                } else {
                    if let Ok(events) = store.load_events_page(&session_id, 0, None, 1000) {
                        synthesized_memory = Some(build_fork_memory(
                            &sess,
                            &events,
                            Some("The chat's earlier conversation is not available to the Antigravity CLI."),
                            Some(&run_id),
                        ));
                    }
                    None
                }
            }
        }
        _ => None,
    };

    let prompts_before_turn: usize = match (&home, &current_resume) {
        (Some(h), Some(rid)) => gemini_history::prompt_count(h, rid).unwrap_or(0),
        _ => 0,
    };
    let mut steered_total: usize = 0;
    let mut last_committed_steer: Option<String> = None;

    let inject_provider_instructions = provider_instructions
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
        && (current_resume.is_none()
            || instruction_hash.is_none()
            || sess.extra.get("gemini_instruction_hash").and_then(|v| v.as_str())
                != instruction_hash.as_deref());
    let context_parts: Vec<&str> = if provider_instructions.is_some() {
        [
            inject_provider_instructions
                .then(|| provider_instructions.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                .flatten(),
            synthesized_memory.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            (!runtime_context.trim().is_empty()).then_some(runtime_context.trim()),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        [
            sess.system_prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            synthesized_memory.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            (!runtime_context.trim().is_empty()).then_some(runtime_context.trim()),
        ]
        .into_iter()
        .flatten()
        .collect()
    };
    let full_context = context_parts.join("\n\n");
    let initial_prompt = if full_context.is_empty() {
        prompt.clone()
    } else {
        build_memory_augmented_prompt(CONTEXT_LABEL, &full_context, &prompt)
    };
    let retry_prompt = if runtime_context.trim().is_empty() {
        GEMINI_PROVIDER_RETRY_PROMPT.to_string()
    } else {
        build_memory_augmented_prompt(
            CONTEXT_LABEL,
            runtime_context.trim(),
            GEMINI_PROVIDER_RETRY_PROMPT,
        )
    };

    let _ = crate::canvas_api::provision_session_canvas_dir(&state_dir, &session_id);
    let additional_dirs = collect_additional_directories(&state_dir, home.as_deref(), &session_id, &extra_dirs);
    let goal_objective = gemini_history::gemini_goal_objective(&prompt);
    // "clear the cache" is an objective. Only the entire argument "clear" cancels a goal.
    let is_goal_clear = goal_objective.is_none() && gemini_history::strip_chat_route_blocks(&prompt)
        .trim().strip_prefix("/goal").is_some_and(|rest| {
            rest.starts_with(char::is_whitespace) && rest.trim().eq_ignore_ascii_case("clear")
        });
    let mut goal_before: Option<gemini_history::GeminiGoalRecord> = None;
    let mut goal_replaced = false;
    let mut goal_set_this_turn = false;
    let mut goal_cleared_this_turn = false;

    let mut attempt_prompt = initial_prompt;
    let mut consecutive_retries = 0usize;
    let mut relay_retries = 0usize;
    let mut block_offset = 0usize;
    let mut all_clean_parts: Vec<String> = Vec::new();
    let mut last_usage: Option<serde_json::Value> = None;
    let mut last_stop_reason: Option<String> = None;
    let mut final_goal_status: Option<&'static str> = None;
    let mut last_attempt_had_error = false;
    let mut stopped = false;

    loop {
        if *cancel_watch_rx.borrow() {
            stopped = true;
            break;
        }
        let mut gateway = if let Some(k) = hub_key_override.clone() {
            match GeminiGateway::start(k, upstream_base.clone()).await {
                Ok(g) => g,
                Err(e) => {
                    emit_terminal_error(
                        &store,
                        &session_id,
                        &run_id,
                        &format!("Failed to start local NVIDIA Inference Hub gateway: {e}"),
                    );
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
            }
        } else if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
            let install_req = install.clone();
            let mut route_task = tokio::task::spawn_blocking(move || {
                crate::hub_provider_auth::resolve_hub_gemini_route(&install_req, false)
            });
            let route = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_watch_rx) => {
                    stopped = true;
                    break;
                }
                res = &mut route_task => match res {
                    Ok(Ok(r)) => {
                        relay_retries = 0;
                        r
                    }
                    Ok(Err(crate::hub_provider_auth::HubAuthError::Transport(_))) if relay_retries < retry_waits.len() => {
                        // No CLI started here. Retain the prompt and native session chosen by
                        // the previous pass, including after a mid-turn gateway failure.
                        let wait = retry_waits[relay_retries];
                        relay_retries += 1;
                        let _ = store.append_event(&session_id, Event {
                            event_type: "reasoning_summary".into(),
                            run_id: Some(run_id.clone()),
                            backend: Some(Backend::Gemini),
                            phase: Some("commentary".into()),
                            text: Some(format!(
                                "Hub connection unavailable. Retrying in {:.1}s (attempt {relay_retries}/{}).",
                                wait.as_secs_f64(), retry_waits.len()
                            )),
                            ..Default::default()
                        }, 4096);
                        tokio::select! {
                            biased;
                            _ = wait_cancelled(&mut cancel_watch_rx) => { stopped = true; break; }
                            _ = tokio::time::sleep(wait) => continue,
                        }
                    }
                    Ok(Err(e)) => {
                        emit_terminal_error(&store, &session_id, &run_id, &e.to_string());
                        store.finish_active_run(&session_id, &run_id);
                        return;
                    }
                    Err(_) => {
                        emit_terminal_error(&store, &session_id, &run_id, crate::hub_provider_auth::FAILURE);
                        store.finish_active_run(&session_id, &run_id);
                        return;
                    }
                }
            };
            let refresh_cb: RefreshRouteCallback = Arc::new(move || {
                crate::hub_provider_auth::resolve_hub_gemini_route_fresh(&install, false).ok()
            });
            match GeminiGateway::start_with_routes(
                route.direct_key,
                upstream_base.clone(),
                route.relay,
                Some(refresh_cb),
            )
            .await
            {
                Ok(g) => g,
                Err(e) => {
                    emit_terminal_error(
                        &store,
                        &session_id,
                        &run_id,
                        &format!("Failed to start local NVIDIA Inference Hub gateway: {e}"),
                    );
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
            }
        } else {
            let hub_key = match load_hub_credential_from(None) {
                Ok(k) => k,
                Err(msg) => {
                    emit_terminal_error(&store, &session_id, &run_id, msg);
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
            };
            match GeminiGateway::start(hub_key, upstream_base.clone()).await {
                Ok(g) => g,
                Err(e) => {
                    emit_terminal_error(
                        &store,
                        &session_id,
                        &run_id,
                        &format!("Failed to start local NVIDIA Inference Hub gateway: {e}"),
                    );
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
            }
        };

        let mut isolated_app_dir: Option<PathBuf> = None;
        let mut args = vec!["acp".to_string(), "--disable-telemetry".to_string()];
        if perm_mode == "full_access" {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if isolate {
            if let (Some(ref h), Some(ref rel)) = (&home, &rel_app_data) {
                let h_bg = h.clone();
                let rel_bg = rel.clone();
                let resume_bg = current_resume.clone();
                let prep_cancel = Arc::new(AtomicBool::new(false));
                let prep_cancel_bg = Arc::clone(&prep_cancel);
                let mut prep_task = tokio::task::spawn_blocking(move || {
                    prepare_isolated_app_data_cancellable(
                        &h_bg,
                        &rel_bg,
                        resume_bg.as_deref(),
                        Some(prep_cancel_bg.as_ref()),
                    )
                });
                let prep_res = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_watch_rx) => {
                        prep_cancel.store(true, Ordering::Release);
                        let _ = tokio::time::timeout(Duration::from_secs(2), &mut prep_task).await;
                        gateway.revoke();
                        stopped = true;
                        break;
                    }
                    res = &mut prep_task => res,
                };
                match prep_res {
                    Ok(Ok(dir)) => {
                        args.push("--gemini-dir".to_string());
                        args.push(h.join(".gemini").to_string_lossy().to_string());
                        args.push("--app-data-dir".to_string());
                        args.push(rel.clone());
                        isolated_app_dir = Some(dir);
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Could not prepare isolated Antigravity app-data dir: {e}");
                    }
                    Err(e) => {
                        tracing::warn!("Isolated Antigravity app-data task failed: {e}");
                    }
                }
            }
        }

        let mut cmd = Command::new(&executable);
        cmd.args(&args)
            .current_dir(&cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        // Scrub server/provider secret env vars from child `agy` environment.
        for key in SCRUBBED_CHILD_ENV_KEYS {
            cmd.env_remove(key);
        }
        for (k, _) in std::env::vars() {
            if k.starts_with("ZENITHDOCK_") || k.starts_with("ZENITHBOT_") {
                cmd.env_remove(k);
            }
        }
        // Inject per-run scoped AgentsDock helper/canvas env vars (never overriding gateway vars).
        for (k, v) in &extra_env {
            if !matches!(
                k.as_str(),
                "GEMINI_API_KEY" | "GOOGLE_GEMINI_BASE_URL" | "NO_PROXY" | "no_proxy"
            ) {
                cmd.env(k, v);
            }
        }
        cmd.env("GEMINI_API_KEY", &gateway.token)
            .env("GOOGLE_GEMINI_BASE_URL", format!("http://127.0.0.1:{}", gateway.port))
            .env(
                "NO_PROXY",
                append_no_proxy_entry(std::env::var("NO_PROXY").ok(), "127.0.0.1"),
            )
            .env(
                "no_proxy",
                append_no_proxy_entry(std::env::var("no_proxy").ok(), "127.0.0.1"),
            );

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                gateway.revoke();
                emit_terminal_error(
                    &store,
                    &session_id,
                    &run_id,
                    &format!("Failed to spawn Antigravity CLI ({executable}): {e}"),
                );
                store.finish_active_run(&session_id, &run_id);
                return;
            }
        };

        let mut stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut lines_buf: std::collections::VecDeque<String> = std::collections::VecDeque::new();
            let mut total_bytes = 0usize;
            if let Some(se) = stderr {
                let mut rdr = BufReader::new(se).lines();
                while let Ok(Some(line)) = rdr.next_line().await {
                    total_bytes += line.len() + 1;
                    lines_buf.push_back(line);
                    while total_bytes > 65536 && lines_buf.len() > 1 {
                        if let Some(dropped) = lines_buf.pop_front() {
                            total_bytes = total_bytes.saturating_sub(dropped.len() + 1);
                        }
                    }
                }
            }
            lines_buf.into_iter().collect::<Vec<_>>().join("\n")
        });

        let mut turn_secrets = vec![gateway.token.clone()];
        turn_secrets.extend(extra_secrets.iter().cloned());
        let mut projector = AcpTurnProjector::new(run_id.clone(), turn_secrets.clone(), block_offset);
        let mut next_rpc_id: u64 = 0;
        let mut native_id = current_resume.clone();
        let mut attempt_error: Option<String> = None;
        let mut startup_phase = true;
        let mut startup_timed_out = false;
        let mut subagent_tracker: Option<Arc<Mutex<GeminiSubagentTracker>>> = None;

        if let (Some(mut child_in), Some(child_out)) = (stdin.take(), stdout) {
            let mut lines = BufReader::new(child_out).lines();

            async fn rpc_call(
                child_in: &mut tokio::process::ChildStdin,
                lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
                next_rpc_id: &mut u64,
                method: &str,
                params: serde_json::Value,
                timeout: Option<Duration>,
                cancel_rx: &mut watch::Receiver<bool>,
                native_id: Option<&str>,
                projector: &mut AcpTurnProjector,
                store: &Arc<ServerStore>,
                session_id: &str,
                stopped: &mut bool,
                mut steer_rx: Option<(&mut mpsc::Receiver<GeminiSteerRequest>, &mut Vec<String>)>,
                run_id: &str,
                per_attempt_timeout_secs: u64,
                full_access: bool,
            ) -> Result<serde_json::Value, String> {
                *next_rpc_id += 1;
                let mut active_req_id = *next_rpc_id;
                let msg = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": active_req_id,
                    "method": method,
                    "params": params,
                });
                child_in
                    .write_all(format!("{msg}\n").as_bytes())
                    .await
                    .map_err(|e| format!("Failed to write ACP request {method}: {e}"))?;
                child_in
                    .flush()
                    .await
                    .map_err(|e| format!("Failed to flush ACP request {method}: {e}"))?;

                struct PendingSteer {
                    steer_req_id: u64,
                    old_req_id: u64,
                    deadline: tokio::time::Instant,
                    req: GeminiSteerRequest,
                }
                let mut pending_steer: Option<PendingSteer> = None;
                let mut superseded_usage: Option<serde_json::Value> = None;

                let commit_steer = |pending: PendingSteer,
                                    active_req_id: &mut u64,
                                    step_deadline: &mut Option<tokio::time::Instant>,
                                    projector: &mut AcpTurnProjector,
                                    committed_prompts: Option<&mut Vec<String>>| {
                    *active_req_id = pending.steer_req_id;
                    if let Some(list) = committed_prompts {
                        list.push(pending.req.input.prompt.clone());
                    }
                    if per_attempt_timeout_secs > 0 {
                        *step_deadline = Some(
                            tokio::time::Instant::now()
                                + Duration::from_secs(per_attempt_timeout_secs),
                        );
                    }
                    for ev in projector.flush(false) {
                        let _ = store.emit_runner_event(session_id, ev, 4096);
                    }
                    let mut steered_ev = Event {
                        event_type: "turn_steered".into(),
                        run_id: Some(run_id.to_string()),
                        queued_id: pending.req.input.queued_id.clone(),
                        backend: Some(Backend::Gemini),
                        prompt: Some(
                            pending
                                .req
                                .input
                                .display_prompt
                                .clone()
                                .unwrap_or_else(|| pending.req.input.prompt.clone()),
                        ),
                        file_ids: pending.req.input.file_ids.clone(),
                        chat_references: pending.req.input.chat_references.clone(),
                        team_references: pending.req.input.team_references.clone(),
                        ..Default::default()
                    };
                    steered_ev
                        .extra
                        .insert("native_steer".into(), serde_json::json!(true));
                    steered_ev
                        .extra
                        .insert("provider_user_authored".into(), serde_json::json!(true));
                    let written = store.append_event(session_id, steered_ev, 4096).ok();
                    let _ = pending.req.reply.send(Ok(GeminiSteerResult {
                        ok: true,
                        queued_id: pending.req.input.queued_id,
                        run_id: run_id.to_string(),
                        native_steer: true,
                        event: written,
                    }));
                };

                let mut step_deadline = timeout.map(|d| tokio::time::Instant::now() + d);
                loop {
                    let remaining = step_deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    if matches!(remaining, Some(r) if r.is_zero()) {
                        if let Some(pending) = pending_steer.take() {
                            let _ = pending
                                .req
                                .reply
                                .send(Err(format!("Antigravity CLI timed out during {method}.")));
                        }
                        return Err(format!("Antigravity CLI timed out during {method}."));
                    }
                    let steer_handoff_remaining = pending_steer
                        .as_ref()
                        .map(|p| p.deadline.saturating_duration_since(tokio::time::Instant::now()));
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(cancel_rx) => {
                            *stopped = true;
                            if let Some(pending) = pending_steer.take() {
                                let _ = pending
                                    .req
                                    .reply
                                    .send(Err("run is stopping or finished".into()));
                            }
                            if let Some(nid) = native_id {
                                let cancel_msg = serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/cancel",
                                    "params": { "sessionId": nid },
                                });
                                let _ = child_in.write_all(format!("{cancel_msg}\n").as_bytes()).await;
                                let _ = child_in.flush().await;
                            }
                            return Err("Stopped by user".into());
                        }
                        _ = async {
                            match steer_handoff_remaining {
                                Some(d) => tokio::time::sleep(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            // Verified with agy acp 1.5.24: if the CLI does not reject the new
                            // session/prompt within 1s, the mid-turn steer is accepted.
                            if let Some(pending) = pending_steer.take() {
                                commit_steer(pending, &mut active_req_id, &mut step_deadline, projector, steer_rx.as_mut().map(|(_, v)| &mut **v));
                            }
                        }
                        steer_opt = async {
                            if pending_steer.is_some() {
                                std::future::pending().await
                            } else {
                                match steer_rx.as_mut() {
                                    Some((rx, _)) => rx.recv().await,
                                    None => std::future::pending().await,
                                }
                            }
                        } => {
                            if let Some(req) = steer_opt {
                                if *cancel_rx.borrow() {
                                    let _ = req.reply.send(Err("run is stopping or finished".into()));
                                } else if let Some(nid) = native_id {
                                    *next_rpc_id += 1;
                                    let steer_req_id = *next_rpc_id;
                                    let steer_msg = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": steer_req_id,
                                        "method": "session/prompt",
                                        "params": {
                                            "sessionId": nid,
                                            "prompt": [{ "type": "text", "text": req.input.prompt }],
                                        },
                                    });
                                    match child_in.write_all(format!("{steer_msg}\n").as_bytes()).await {
                                        Ok(()) => {
                                            let _ = child_in.flush().await;
                                            pending_steer = Some(PendingSteer {
                                                steer_req_id,
                                                old_req_id: active_req_id,
                                                deadline: tokio::time::Instant::now() + Duration::from_secs(1),
                                                req,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = req.reply.send(Err(format!("Failed to write ACP steer: {e}")));
                                        }
                                    }
                                } else {
                                    let _ = req.reply.send(Err("Antigravity session is not ready for steering.".into()));
                                }
                            }
                        }
                        _ = async {
                            match remaining {
                                Some(d) => tokio::time::sleep(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if let Some(pending) = pending_steer.take() {
                                let _ = pending
                                    .req
                                    .reply
                                    .send(Err(format!("Antigravity CLI timed out during {method}.")));
                            }
                            return Err(format!("Antigravity CLI timed out during {method}."));
                        }
                        line_res = lines.next_line() => {
                            match line_res {
                                Ok(Some(line)) => {
                                    let trimmed = line.trim();
                                    if trimmed.is_empty() {
                                        continue;
                                    }
                                    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                                        continue;
                                    };
                                    if val.get("method").is_none() {
                                        let resp_id = val.get("id").and_then(|v| v.as_u64());
                                        if let Some(pending) = pending_steer.take() {
                                            if resp_id == Some(pending.steer_req_id) {
                                                if let Some(err) = val.get("error") {
                                                    // Steer rejected: report error to steer caller while keeping
                                                    // the original prompt (`active_req_id`) alive and untouched.
                                                    let msg = err
                                                        .get("message")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("Antigravity CLI rejected the steering message.");
                                                    let _ = pending.req.reply.send(Err(msg.to_string()));
                                                    continue;
                                                }
                                                commit_steer(pending, &mut active_req_id, &mut step_deadline, projector, steer_rx.as_mut().map(|(_, v)| &mut **v));
                                                let mut res = val.get("result").cloned().unwrap_or_else(|| serde_json::json!({}));
                                                if res.get("usage").is_none() {
                                                    if let Some(u) = superseded_usage.take() {
                                                        if let Some(obj) = res.as_object_mut() {
                                                            obj.insert("usage".into(), u);
                                                        }
                                                    }
                                                }
                                                return Ok(res);
                                            }
                                            if resp_id == Some(pending.old_req_id) {
                                                // Accepting a mid-turn session/prompt immediately resolves
                                                // the previous prompt with end_turn while keeping running tools alive.
                                                if let Some(u) = val.pointer("/result/usage").filter(|v| v.is_object()) {
                                                    superseded_usage = Some(u.clone());
                                                }
                                                commit_steer(pending, &mut active_req_id, &mut step_deadline, projector, steer_rx.as_mut().map(|(_, v)| &mut **v));
                                                continue;
                                            }
                                            pending_steer = Some(pending);
                                        }
                                        if resp_id == Some(active_req_id) {
                                            if let Some(err) = val.get("error") {
                                                let msg = err
                                                    .get("message")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("Antigravity CLI rejected the request.");
                                                return Err(msg.to_string());
                                            }
                                            let mut res = val.get("result").cloned().unwrap_or_else(|| serde_json::json!({}));
                                            if res.get("usage").is_none() {
                                                if let Some(u) = superseded_usage.take() {
                                                    if let Some(obj) = res.as_object_mut() {
                                                        obj.insert("usage".into(), u);
                                                    }
                                                }
                                            }
                                            return Ok(res);
                                        } else if let Some(u) = val.pointer("/result/usage").filter(|v| v.is_object()) {
                                            superseded_usage = Some(u.clone());
                                        }
                                    } else if let Some(in_id) = val.get("id") {
                                        let in_method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
                                        let in_params = val.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
                                        let reply = if in_method == "session/request_permission" {
                                            if full_access {
                                                build_allow_all_permission_reply(&in_params)
                                            } else if is_scoped_provider_mcp_permission_request(&in_params) {
                                                build_allow_once_permission_reply(&in_params)
                                            } else if is_scoped_helper_permission_request(&in_params) {
                                                build_allow_commands_permission_reply(&in_params, true)
                                            } else {
                                                build_decline_permission_reply(&in_params)
                                            }
                                        } else if in_method == "elicitation/create" && native_id.is_some() {
                                            let plan = parse_antigravity_elicitation(&in_params);
                                            let (method_name, public_params) = match &plan {
                                                AntigravityElicitationPlan::Questions { params, .. } => {
                                                    ("item/tool/requestUserInput", params.clone())
                                                }
                                                AntigravityElicitationPlan::GenericForm { params } => {
                                                    ("mcpServer/elicitation/request", params.clone())
                                                }
                                            };
                                            let item_id = in_params
                                                .get("toolCallId")
                                                .and_then(|v| v.as_str())
                                                .map(ToString::to_string);
                                            let (public, rx) = store.provider_interactions.register_with_prefix(
                                                "geminireq",
                                                session_id.to_string(),
                                                native_id.map(ToString::to_string),
                                                Some(run_id.to_string()),
                                                item_id,
                                                Some(600_000),
                                                method_name.to_string(),
                                                public_params,
                                            );
                                            let iid = public.interaction_id.clone();
                                            store.emit_provider_interaction_requested(session_id, Backend::Gemini, &public);
                                            let wait_start = tokio::time::Instant::now();
                                            let elicit_reply = tokio::select! {
                                                biased;
                                                _ = wait_cancelled(cancel_rx) => {
                                                    *stopped = true;
                                                    if store.provider_interactions.mark_expired(session_id, &iid) {
                                                        store.emit_provider_interaction_resolved(
                                                            session_id,
                                                            Backend::Gemini,
                                                            &iid,
                                                            Some(run_id.to_string()),
                                                            "dismissed",
                                                        );
                                                    }
                                                    serde_json::json!({ "result": { "action": "cancel" } })
                                                }
                                                res = tokio::time::timeout(Duration::from_secs(600), rx) => {
                                                    match res {
                                                        Ok(Ok(user_resp)) => build_antigravity_elicitation_reply(&plan, &user_resp),
                                                        _ => {
                                                            if store.provider_interactions.mark_expired(session_id, &iid) {
                                                                store.emit_provider_interaction_resolved(
                                                                    session_id,
                                                                    Backend::Gemini,
                                                                    &iid,
                                                                    Some(run_id.to_string()),
                                                                    "dismissed",
                                                                );
                                                            }
                                                            serde_json::json!({ "result": { "action": "decline" } })
                                                        }
                                                    }
                                                }
                                            };
                                            if let Some(ref mut d) = step_deadline {
                                                *d += wait_start.elapsed();
                                            }
                                            elicit_reply
                                        } else {
                                            serde_json::json!({
                                                "error": { "code": -32601, "message": "Method not found" }
                                            })
                                        };
                                        let mut envelope = serde_json::Map::new();
                                        envelope.insert("jsonrpc".into(), serde_json::json!("2.0"));
                                        envelope.insert("id".into(), in_id.clone());
                                        if let Some(obj) = reply.as_object() {
                                            for (k, v) in obj {
                                                envelope.insert(k.clone(), v.clone());
                                            }
                                        }
                                        let _ = child_in
                                            .write_all(format!("{}\n", serde_json::Value::Object(envelope)).as_bytes())
                                            .await;
                                        let _ = child_in.flush().await;
                                        if *stopped {
                                            if let Some(nid) = native_id {
                                                let cancel_msg = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "method": "session/cancel",
                                                    "params": { "sessionId": nid },
                                                });
                                                let _ = child_in.write_all(format!("{cancel_msg}\n").as_bytes()).await;
                                                let _ = child_in.flush().await;
                                            }
                                            return Err("Stopped by user".into());
                                        }
                                    } else if val.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                                        let params = val.get("params").unwrap_or(&serde_json::Value::Null);
                                        let sid_matches = match (native_id, params.get("sessionId").and_then(|v| v.as_str())) {
                                            (Some(expected), Some(actual)) => expected == actual,
                                            _ => false,
                                        };
                                        if sid_matches {
                                            if let Some(upd) = params.get("update") {
                                                let cur_seq = store.max_event_seq(session_id).unwrap_or(0);
                                                match projector.handle_update(upd, cur_seq) {
                                                    Ok(events) => {
                                                        for ev in events {
                                                            let _ = store.emit_runner_event(session_id, ev, 4096);
                                                        }
                                                    }
                                                    Err(limit_err) => return Err(limit_err),
                                                }
                                            }
                                        }
                                    }
                                }
                                Ok(None) => return Err("Antigravity CLI closed its connection.".into()),
                                Err(e) => return Err(format!("Antigravity CLI read error: {e}")),
                            }
                        }
                    }
                }
            }

            let step_result: Result<serde_json::Value, String> = async {
                // 1. initialize
                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "initialize",
                    serde_json::json!({
                        "protocolVersion": 1,
                        "clientInfo": { "name": "AgentsServer", "version": "1" },
                        "clientCapabilities": {
                            "fs": { "readTextFile": false, "writeTextFile": false },
                            "terminal": false,
                            "elicitation": { "form": {} }
                        }
                    }),
                    Some(Duration::from_secs(60)),
                    &mut cancel_watch_rx,
                    None,
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                    None,
                    &run_id,
                    timeout_secs,
                    full_access,
                )
                .await?;

                // 2. authenticate with loopback NVIDIA Inference Hub gateway token
                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "authenticate",
                    serde_json::json!({ "methodId": "gemini-api-key" }),
                    Some(Duration::from_secs(60)),
                    &mut cancel_watch_rx,
                    None,
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                    None,
                    &run_id,
                    timeout_secs,
                    full_access,
                )
                .await?;

                // 3. session/resume or session/new (with additionalDirectories + run-bound mcpServers)
                let cwd_str = cwd.to_string_lossy().to_string();
                let open_id = if let Some(ref rid) = native_id {
                    rpc_call(
                        &mut child_in,
                        &mut lines,
                        &mut next_rpc_id,
                        "session/resume",
                        serde_json::json!({
                            "sessionId": rid,
                            "cwd": cwd_str,
                            "mcpServers": mcp_servers,
                            "additionalDirectories": additional_dirs,
                        }),
                        Some(Duration::from_secs(60)),
                        &mut cancel_watch_rx,
                        Some(rid.as_str()),
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
                        None,
                        &run_id,
                        timeout_secs,
                        full_access,
                    )
                    .await?;
                    rid.clone()
                } else {
                    let created = rpc_call(
                        &mut child_in,
                        &mut lines,
                        &mut next_rpc_id,
                        "session/new",
                        serde_json::json!({
                            "cwd": cwd_str,
                            "mcpServers": mcp_servers,
                            "additionalDirectories": additional_dirs,
                        }),
                        Some(Duration::from_secs(60)),
                        &mut cancel_watch_rx,
                        None,
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
                        None,
                        &run_id,
                        timeout_secs,
                        full_access,
                    )
                    .await?;
                    created
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "Antigravity CLI returned an invalid conversation id.".to_string())?
                        .to_string()
                };
                native_id = Some(open_id.clone());
                current_resume = Some(open_id.clone());
                let _ = store.record_provider_session_id(&session_id, Backend::Gemini, &open_id);
                if consecutive_retries == 0 {
                    let mut ps = Event {
                        session_id: session_id.clone(),
                        event_type: "process_started".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Gemini),
                        ..Default::default()
                    };
                    ps.extra.insert("cwd".into(), serde_json::json!(&cwd_str));
                    ps.extra.insert(
                        "gemini_conversation".into(),
                        serde_json::json!(initial_resume_id.as_deref().unwrap_or("")),
                    );
                    ps.extra.insert(
                        "gemini_prompt_count".into(),
                        serde_json::json!(prompts_before_turn),
                    );
                    let _ = store.append_event(&session_id, ps, 4096);
                }

                // 4. session/set_config_option (model + thought_level) & session/set_mode
                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "session/set_config_option",
                    serde_json::json!({
                        "sessionId": open_id,
                        "configId": "model",
                        "value": active_model,
                    }),
                    Some(Duration::from_secs(30)),
                    &mut cancel_watch_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                    None,
                    &run_id,
                    timeout_secs,
                    full_access,
                )
                .await?;

                if !active_effort.is_empty() {
                    // Propagate cancellation and ACP errors (never swallow `thought_level` errors!).
                    rpc_call(
                        &mut child_in,
                        &mut lines,
                        &mut next_rpc_id,
                        "session/set_config_option",
                        serde_json::json!({
                            "sessionId": open_id,
                            "configId": "thought_level",
                            "value": active_effort,
                        }),
                        Some(Duration::from_secs(30)),
                        &mut cancel_watch_rx,
                        Some(open_id.as_str()),
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
                        None,
                        &run_id,
                        timeout_secs,
                        full_access,
                    )
                    .await?;
                }

                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "session/set_mode",
                    serde_json::json!({
                        "sessionId": open_id,
                        "modeId": acp_mode,
                    }),
                    Some(Duration::from_secs(30)),
                    &mut cancel_watch_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                    None,
                    &run_id,
                    timeout_secs,
                    full_access,
                )
                .await?;

                startup_phase = false;

                // Clear an inherited active goal on a forked/rewound copy before sending the user prompt.
                let cancel_pending = current_resume.is_some()
                    && !goal_cleared_this_turn
                    && store
                        .get_session(&session_id)
                        .ok()
                        .flatten()
                        .and_then(|s| s.extra.get("gemini_goal_cancel_pending").and_then(|v| v.as_bool()))
                        .unwrap_or(false);
                if cancel_pending {
                    let mut clear_proj = AcpTurnProjector::new(
                        format!("{run_id}_goal_clear"),
                        turn_secrets.clone(),
                        0,
                    );
                    let _ = rpc_call(
                        &mut child_in,
                        &mut lines,
                        &mut next_rpc_id,
                        "session/prompt",
                        serde_json::json!({
                            "sessionId": open_id,
                            "prompt": [{ "type": "text", "text": "/goal clear" }],
                        }),
                        Some(Duration::from_secs(600)),
                        &mut cancel_watch_rx,
                        Some(open_id.as_str()),
                        &mut clear_proj,
                        &store,
                        &session_id,
                        &mut stopped,
                        None,
                        &run_id,
                        600,
                        full_access,
                    )
                    .await?;
                    if clear_proj.goal_status != Some("cleared") {
                        return Err(
                            "Antigravity CLI did not end the goal this chat's conversation copied. Send the message again."
                                .to_string(),
                        );
                    }
                    goal_cleared_this_turn = true;
                    let _ = store.patch_session(
                        &session_id,
                        &serde_json::json!({ "gemini_goal_cancel_pending": serde_json::Value::Null }),
                    );
                    let _ = gemini_history::clear_goal(&store, &session_id);
                }

                // Publish the active goal only once the CLI has opened/resumed the conversation.
                if let Some(ref obj) = goal_objective {
                    if !goal_set_this_turn {
                        goal_before = gemini_history::get_gemini_goal(&store, &session_id);
                        goal_replaced = true;
                        goal_set_this_turn = true;
                        let _ = gemini_history::set_goal(
                            &store,
                            &session_id,
                            Some(gemini_history::GeminiGoalRecord {
                                objective: obj.clone(),
                                status: "active".into(),
                                set_at: chrono::Utc::now().to_rfc3339(),
                                ended_at: None,
                            }),
                        );
                    }
                }

                // 5. session/prompt with per-attempt timeout, live mid-turn steering & subagent watcher
                let tracker_app_dir = isolated_app_dir
                    .clone()
                    .or_else(|| home.as_deref().map(gemini_history::store_dir));
                let mut subagent_watch_handle: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)> = None;
                if let Some(app_dir) = tracker_app_dir {
                    let open_id_bg = open_id.clone();
                    let run_id_bg = run_id.clone();
                    let secrets_bg = turn_secrets.clone();
                    if let Ok(built) = tokio::task::spawn_blocking(move || {
                        GeminiSubagentTracker::new(app_dir, open_id_bg, run_id_bg, secrets_bg)
                    })
                    .await
                    {
                        let tracker = Arc::new(Mutex::new(built));
                        let notify = Arc::new(Notify::new());
                        projector.subagent_tracker = Some((Arc::clone(&tracker), Arc::clone(&notify)));
                        subagent_tracker = Some(Arc::clone(&tracker));
                        let (stop_tx, mut stop_rx) = watch::channel(false);
                        let watch_store = Arc::clone(&store);
                        let watch_sid = session_id.clone();
                        let handle = tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = stop_rx.changed() => {
                                        if *stop_rx.borrow() {
                                            break;
                                        }
                                    }
                                    _ = notify.notified() => {}
                                }
                                loop {
                                    if *stop_rx.borrow() {
                                        break;
                                    }
                                    let tracker_bg = Arc::clone(&tracker);
                                    let emitted = tokio::task::spawn_blocking(move || {
                                        tracker_bg.lock().poll_events(false, None)
                                    })
                                    .await
                                    .unwrap_or_default();
                                    for ev in emitted {
                                        let _ = watch_store.emit_runner_event(&watch_sid, ev, 4096);
                                    }
                                    tokio::select! {
                                        biased;
                                        _ = stop_rx.changed() => {
                                            if *stop_rx.borrow() {
                                                break;
                                            }
                                        }
                                        _ = tokio::time::sleep(SUBAGENT_POLL_INTERVAL) => {}
                                    }
                                }
                                if *stop_rx.borrow() {
                                    break;
                                }
                            }
                        });
                        subagent_watch_handle = Some((stop_tx, handle));
                    }
                }
                let (steer_tx, mut steer_rx) = mpsc::channel::<GeminiSteerRequest>(1);
                let mut attempt_steers: Vec<String> = Vec::new();
                active_steer_queues()
                    .lock()
                    .insert(session_id.clone(), (run_id.clone(), steer_tx));
                let prompt_timeout = (timeout_secs > 0).then(|| Duration::from_secs(timeout_secs));
                let prompt_res = rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "session/prompt",
                    serde_json::json!({
                        "sessionId": open_id,
                        "prompt": [{ "type": "text", "text": attempt_prompt }],
                    }),
                    prompt_timeout,
                    &mut cancel_watch_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                    Some((&mut steer_rx, &mut attempt_steers)),
                    &run_id,
                    timeout_secs,
                    full_access,
                )
                .await;
                projector.subagent_tracker = None;
                if let Some((stop_tx, handle)) = subagent_watch_handle.take() {
                    let _ = stop_tx.send(true);
                    let _ = handle.await;
                }
                let mut queues = active_steer_queues().lock();
                if queues.get(&session_id).map(|(r, _)| r == &run_id).unwrap_or(false) {
                    queues.remove(&session_id);
                }
                drop(queues);
                if let Some(last_steer) = attempt_steers.last() {
                    steered_total = steered_total.saturating_add(attempt_steers.len());
                    last_committed_steer = Some(last_steer.clone());
                }
                prompt_res
            }
            .await;

            match step_result {
                Ok(res) => {
                    if let Some(u) = res.get("usage").filter(|v| v.is_object()) {
                        last_usage = Some(u.clone());
                    }
                    if let Some(sr) = res.get("stopReason").and_then(|v| v.as_str()) {
                        last_stop_reason = Some(sr.to_string());
                        if sr == "cancelled" {
                            stopped = true;
                        } else if sr == "refusal" {
                            attempt_error = Some("The model declined to answer.".into());
                        }
                    }
                }
                Err(err) => {
                    if startup_phase && err.contains("timed out during") {
                        startup_timed_out = true;
                    }
                    attempt_error = Some(err);
                }
            }

            if projector.goal_status.is_some() {
                final_goal_status = projector.goal_status;
            }
            block_offset = projector.block;

            let keep_partial = stopped || attempt_error.is_some();
            for ev in projector.flush(keep_partial) {
                let _ = store.emit_runner_event(&session_id, ev, 4096);
            }
            for ev in projector.close_open_tools() {
                let _ = store.emit_runner_event(&session_id, ev, 4096);
            }
            store.decline_pending_interactions_for_session(&session_id, Backend::Gemini);
            drop(child_in);
        }

        let wait_limit = if stopped { Duration::from_secs(5) } else { Duration::from_secs(10) };
        let exit_status = match tokio::time::timeout(wait_limit, child.wait()).await {
            Ok(Ok(status)) => Some(status),
            _ => {
                let _ = child.kill().await;
                child.wait().await.ok()
            }
        };
        let stderr_text = match tokio::time::timeout(Duration::from_secs(1), stderr_task).await {
            Ok(Ok(s)) => redact_secrets(&s, &turn_secrets),
            _ => String::new(),
        };
        gateway.revoke();

        if let Some(tracker) = subagent_tracker.take() {
            let fallback_status = if stopped {
                "stopped"
            } else if attempt_error.is_some()
                || !exit_status.map(|s| s.success()).unwrap_or(false)
            {
                "failed"
            } else {
                "completed"
            };
            let final_events = tokio::task::spawn_blocking(move || {
                tracker.lock().poll_events(true, Some(fallback_status))
            })
            .await
            .unwrap_or_default();
            for ev in final_events {
                let _ = store.emit_runner_event(&session_id, ev, 4096);
            }
        }

        if !(stopped && startup_phase) {
            if let (Some(ref h), Some(ref app_dir), Some(ref nid)) = (&home, &isolated_app_dir, &native_id)
            {
                let h_bg = h.clone();
                let app_dir_bg = app_dir.clone();
                let nid_bg = nid.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    sync_conversation_back(&h_bg, &app_dir_bg, &nid_bg);
                })
                .await;
            }
        }

        if stopped {
            break;
        }

        let attempt_clean = projector
            .attempt_text_acc
            .lines()
            .filter(|line| strip_gemini_warning_banner_line(line).is_none())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if !attempt_clean.is_empty() {
            all_clean_parts.push(attempt_clean.clone());
        }

        let exit_ok = exit_status.map(|s| s.success()).unwrap_or(false);
        let retry_reason = if startup_timed_out {
            Some("an Antigravity CLI startup timeout")
        } else {
            gemini_transient_error_label(&projector.attempt_text_acc, true)
                .or_else(|| {
                    attempt_error
                        .as_deref()
                        .and_then(|msg| gemini_transient_error_label(msg, false))
                })
                .or_else(|| {
                    if !exit_ok || attempt_error.is_some() {
                        gemini_transient_error_label(&stderr_text, false)
                    } else {
                        None
                    }
                })
        };

        if let Some(label) = retry_reason {
            if projector.attempt_tool_finished || !attempt_clean.is_empty() {
                consecutive_retries = 0;
            }
            if consecutive_retries >= retry_waits.len() {
                attempt_error = Some(format!(
                    "Antigravity kept failing with {label}: {consecutive_retries} retries in a row made no progress."
                ));
            } else {
                let wait = retry_waits[consecutive_retries];
                consecutive_retries += 1;
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "reasoning_summary".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Gemini),
                        phase: Some("commentary".into()),
                        text: Some(format!(
                            "Antigravity hit {label}; retrying automatically (attempt {consecutive_retries}/{}) in {:.1}s.",
                            retry_waits.len(),
                            wait.as_secs_f64()
                        )),
                        ..Default::default()
                    },
                    4096,
                );
                tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_watch_rx) => {
                        stopped = true;
                        break;
                    }
                    _ = tokio::time::sleep(wait) => {}
                }
                // Check `prompt_count` before switching retry prompt to `"go on"` so we never lose
                // the original prompt if the CLI failed before persisting it to SQLite.
                if let Some(ref nid) = native_id {
                    let db_exists = home
                        .as_deref()
                        .and_then(|h| conversation_db_path(h, nid))
                        .map(|p| p.is_file())
                        .unwrap_or(false);
                    let expected_prompts = prompts_before_turn.saturating_add(1).saturating_add(steered_total);
                    let current_prompts = home
                        .as_deref()
                        .and_then(|h| gemini_history::prompt_count(h, nid).ok())
                        .unwrap_or(0);
                    let prompt_saved = if db_exists {
                        if steered_total > 0 {
                            current_prompts >= expected_prompts
                        } else {
                            projector.attempt_tool_finished
                                || !attempt_clean.is_empty()
                                || current_prompts > prompts_before_turn
                        }
                    } else {
                        isolate_override == Some(false)
                    };
                    if prompt_saved {
                        attempt_prompt = retry_prompt.clone();
                    } else if let Some(ref steered_text) = last_committed_steer {
                        // Retry the steered prompt directly if the CLI failed before persisting it.
                        attempt_prompt = steered_text.clone();
                    }
                }
                continue;
            }
        }

        // agy can finish the RPC normally after returning a provider error as its last text chunk.
        // Do this after retry handling so an earlier, recovered banner cannot undo a successful goal.
        if (goal_set_this_turn || is_goal_clear) && attempt_error.is_none() && final_goal_status.is_none() {
            let warning = projector.attempt_text_acc.lines().rev().find(|line| !line.trim().is_empty())
                .and_then(strip_gemini_warning_banner_line);
            if let Some(detail) = warning {
                attempt_error = Some(detail.to_owned());
            } else if is_goal_clear {
                attempt_error = Some(UNCONFIRMED_GOAL_CLEAR.into());
            }
        }
        if let Some(ref err_raw) = attempt_error {
            let public_msg = map_public_acp_failure(err_raw);
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "error".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(Backend::Gemini),
                    message: Some(public_msg),
                    ..Default::default()
                },
                4096,
            );
        } else if !exit_ok && all_clean_parts.is_empty() && !stderr_text.trim().is_empty() {
            let _ = store.append_event(
                &session_id,
                Event {
                    event_type: "error".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(Backend::Gemini),
                    message: Some(map_public_acp_failure(stderr_text.trim())),
                    ..Default::default()
                },
                4096,
            );
        }
        last_attempt_had_error = attempt_error.is_some() || !exit_ok;
        break;
    }

    if let Some(status) = final_goal_status {
        if let Some(mut g) = gemini_history::get_gemini_goal(&store, &session_id) {
            if g.status == "active" {
                g.status = status.to_string();
                g.ended_at = Some(chrono::Utc::now().to_rfc3339());
                let _ = gemini_history::set_goal(&store, &session_id, Some(g));
            }
        } else if status == "cleared" {
            let _ = gemini_history::clear_goal(&store, &session_id);
        }
    }

    let conversation_saved = initial_resume_id.is_some()
        || current_resume
            .as_deref()
            .and_then(|rid| home.as_deref().and_then(|h| gemini_history::conversation_path(h, rid).ok()))
            .is_some_and(|p| p.is_file());
    // Opening a conversation is not confirmation that the subsequent goal command succeeded.
    if goal_replaced && (last_attempt_had_error || !conversation_saved) {
        let _ = gemini_history::set_goal(&store, &session_id, goal_before);
    }

    if stopped {
        let _ = store.append_event(
            &session_id,
            Event {
                event_type: "turn_stopped".into(),
                run_id: Some(run_id.clone()),
                backend: Some(Backend::Gemini),
                message: Some("Stopped by user".into()),
                ..Default::default()
            },
            4096,
        );
        store.finish_active_run(&session_id, &run_id);
        return;
    }

    if !last_attempt_had_error {
        crate::runtime_catalog::record_runtime_success("gemini");
    }
    if inject_provider_instructions && !last_attempt_had_error && current_resume.is_some() {
        if let Some(ref hash) = instruction_hash {
            let _ = store.patch_session(
                &session_id,
                &serde_json::json!({ "gemini_instruction_hash": hash }),
            );
        }
    }
    let final_text = if all_clean_parts.is_empty() {
        None
    } else {
        Some(all_clean_parts.join("\n"))
    };
    let mut finished_ev = Event {
        event_type: "turn_finished".into(),
        run_id: Some(run_id.clone()),
        backend: Some(Backend::Gemini),
        result_text: final_text,
        ..Default::default()
    };
    if let Some(usage) = last_usage {
        finished_ev.extra.insert("usage".into(), usage);
    }
    if let Some(sr) = last_stop_reason {
        finished_ev.extra.insert("stopReason".into(), serde_json::json!(sr));
    }
    let _ = store.emit_runner_event(&session_id, finished_ev, 4096);
    store.finish_active_run(&session_id, &run_id);
}

fn emit_terminal_error(store: &ServerStore, session_id: &str, run_id: &str, msg: &str) {
    let _ = store.append_event(
        session_id,
        Event {
            event_type: "error".into(),
            run_id: Some(run_id.to_string()),
            backend: Some(Backend::Gemini),
            message: Some(msg.to_string()),
            ..Default::default()
        },
        4096,
    );
    let _ = store.append_event(
        session_id,
        Event {
            event_type: "turn_finished".into(),
            run_id: Some(run_id.to_string()),
            backend: Some(Backend::Gemini),
            ..Default::default()
        },
        4096,
    );
}

#[derive(Debug, Clone)]
pub struct GeminiSideChatOutput {
    pub answer: String,
    pub context_note: String,
}

#[derive(Debug, Clone, Copy)]
pub enum GeminiSideMode {
    Ask { allow_execute: bool },
    CanvasEdit,
}

/// Run an Antigravity question or Canvas edit against a temporary copy of the chat's
/// native conversation DB (`~/.gemini/antigravity-cli/conversations/<copy_id>.db`), matching
/// `server/agent_server.py::AntigravitySideChat`.
pub async fn run_gemini_side_chat(
    session: &Session,
    state_dir: &Path,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    mode: GeminiSideMode,
    on_step: Arc<dyn Fn(serde_json::Value) + Send + Sync>,
    record_copy: Arc<dyn Fn(&str, &str) + Send + Sync>,
    forget_copy: Arc<dyn Fn(&str) + Send + Sync>,
    overrides: Option<GeminiRunOverrides>,
) -> Result<GeminiSideChatOutput, (StatusCode, String)> {
    let (acp_mode, full_access) = match mode {
        GeminiSideMode::Ask { .. } => ("default", false),
        GeminiSideMode::CanvasEdit => match resolve_permission_mode(session) {
            "full_access" => ("default", true),
            "accept_edits" => ("accept-edits", false),
            _ => return Err((
                StatusCode::CONFLICT,
                "Antigravity Canvas edits require Full access or Accept edits.".into(),
            )),
        },
    };
    let on_permission = |params: &serde_json::Value| match mode {
        GeminiSideMode::Ask { allow_execute } => build_allow_commands_permission_reply(params, allow_execute),
        GeminiSideMode::CanvasEdit if full_access => build_allow_all_permission_reply(params),
        // In accept-edits, agy performs permitted edits itself. Anything it still asks about needs approval.
        GeminiSideMode::CanvasEdit => build_decline_permission_reply(params),
    };
    let ov = overrides.unwrap_or_default();
    let home = ov.home_dir.or_else(home_dir).ok_or_else(|| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not resolve HOME directory for Antigravity side chat.".into(),
        )
    })?;
    let parent_id = existing_resume_id(session)
        .and_then(|id| gemini_history::valid_session_id(&id))
        .ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                "This chat has no Antigravity conversation yet: send a message in the chat first."
                    .into(),
            )
        })?;
    // If the main chat is currently active in its isolated app-data directory, sync any newer
    // live conversation snapshot back so Side Chat sees live turns (including turn 1).
    if let Ok(safe_sid) = sanitize_path_segment(&session.id) {
        let iso_app = home
            .join(".gemini")
            .join("antigravity-cli")
            .join(".agentsdock-sessions")
            .join(safe_sid);
        let iso_db = iso_app.join("conversations").join(format!("{parent_id}.db"));
        if iso_db.is_file() {
            let shared_db = gemini_history::conversation_path(&home, &parent_id).ok();
            let iso_newer = match shared_db.as_ref().and_then(|p| std::fs::metadata(p).ok()) {
                None => true,
                Some(sm) => std::fs::metadata(&iso_db)
                    .ok()
                    .and_then(|im| im.modified().ok().zip(sm.modified().ok()))
                    .map(|(it, st)| it > st)
                    .unwrap_or(false),
            };
            if iso_newer {
                sync_conversation_back(&home, &iso_app, &parent_id);
            }
        }
    }
    let conv_exists = gemini_history::conversation_path(&home, &parent_id)
        .map(|p| p.is_file())
        .unwrap_or(false);
    if !conv_exists {
        return Err((
            StatusCode::CONFLICT,
            "This chat has no Antigravity conversation yet: send a message in the chat first."
                .into(),
        ));
    }

    let raw_cwd = session
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));
    let cwd = std::fs::canonicalize(&raw_cwd).map_err(|_| {
        (
            StatusCode::CONFLICT,
            "The original Antigravity workspace is unavailable.".into(),
        )
    })?;
    if !cwd.is_dir() {
        return Err((
            StatusCode::CONFLICT,
            "The original Antigravity workspace is unavailable.".into(),
        ));
    }
    if let Some(expected_cwd) = session.extra.get("gemini_session_cwd").and_then(|v| v.as_str()) {
        if std::fs::canonicalize(expected_cwd).ok().as_deref() != Some(cwd.as_path()) {
            return Err((
                StatusCode::CONFLICT,
                "The original Antigravity workspace is unavailable.".into(),
            ));
        }
    }
    let cwd_str = cwd.to_string_lossy().to_string();

    let executable = match ov.program {
        Some(p) if !p.is_empty() => p,
        _ => resolve_provider_binary(Backend::Gemini).ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Antigravity CLI (agy) is not installed or not on PATH.".into(),
            )
        })?,
    };
    let upstream_base = ov
        .upstream_base
        .unwrap_or_else(|| DEFAULT_UPSTREAM_HUB.to_string());
    // load-bearing: `effective_gemini_turn_timeout_seconds` returns 0 when unset (unlimited
    // main turns); clamping `0` with `.max(60)` previously killed Antigravity side chats at 60s.
    let configured_timeout = effective_gemini_turn_timeout_seconds(ov.turn_timeout_secs);
    let timeout_secs = if configured_timeout > 0 {
        configured_timeout
    } else {
        crate::side_chat::SIDE_CHAT_TIMEOUT_SECS
    };

    let gateway = if let Some(k) = ov.hub_key {
        GeminiGateway::start(k, upstream_base)
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Antigravity gateway: {e}")))?
    } else if let Some(install) = crate::hub_provider_auth::hub_provider_install() {
        let install_req = install.clone();
        let route = tokio::task::spawn_blocking(move || {
            crate::hub_provider_auth::resolve_hub_gemini_route(&install_req, false)
        })
        .await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, crate::hub_provider_auth::FAILURE.into()))?
        .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        let refresh_cb: RefreshRouteCallback = Arc::new(move || {
            crate::hub_provider_auth::resolve_hub_gemini_route_fresh(&install, false).ok()
        });
        GeminiGateway::start_with_routes(route.direct_key, upstream_base, route.relay, Some(refresh_cb))
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Antigravity gateway: {e}")))?
    } else {
        let hub_key = load_hub_credential_from(None)
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        GeminiGateway::start(hub_key, upstream_base)
            .await
            .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to start Antigravity gateway: {e}")))?
    };

    let copy_id = Uuid::new_v4().hyphenated().to_string();
    // load-bearing: record before copying so crash recovery cleans up copies if the server dies mid-run.
    (record_copy)(&copy_id, &cwd_str);

    struct SideCleanupGuard {
        child_pid: Arc<std::sync::atomic::AtomicU32>,
        isolated_app_dir: Arc<Mutex<Option<PathBuf>>>,
        home: PathBuf,
        copy_id: String,
        forget_copy: Arc<dyn Fn(&str) + Send + Sync>,
        cleaned: Arc<AtomicBool>,
    }
    impl Drop for SideCleanupGuard {
        fn drop(&mut self) {
            if self.cleaned.swap(true, Ordering::AcqRel) {
                return;
            }
            let pid = self.child_pid.swap(0, Ordering::AcqRel);
            #[cfg(unix)]
            if pid > 0 {
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
                let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL);
            }
            if let Some(dir) = self.isolated_app_dir.lock().take() {
                let _ = std::fs::remove_dir_all(dir);
            }
            let _ = gemini_history::remove_copy_files(&self.home, &self.copy_id);
            (self.forget_copy)(&self.copy_id);
        }
    }

    let child_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let isolated_app_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let cleaned = Arc::new(AtomicBool::new(false));
    let guard = SideCleanupGuard {
        child_pid: child_pid.clone(),
        isolated_app_dir: isolated_app_dir.clone(),
        home: home.clone(),
        copy_id: copy_id.clone(),
        forget_copy: forget_copy.clone(),
        cleaned: cleaned.clone(),
    };

    let home_copy = home.clone();
    let parent_copy = parent_id.clone();
    let copy_id_copy = copy_id.clone();
    tokio::task::spawn_blocking(move || {
        gemini_history::copy_conversation(&home_copy, &parent_copy, None, Some(&copy_id_copy))
    })
    .await
    .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Failed to copy Antigravity conversation.".into()))?
    .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, format!("Failed to copy Antigravity conversation: {e}")))?;

    let isolate = match ov.isolate_app_data {
        Some(v) => v,
        None => supports_isolated_app_data_async(executable.clone()).await,
    };
    let mut args = vec!["acp".to_string(), "--disable-telemetry".to_string()];
    if full_access {
        args.push("--dangerously-skip-permissions".to_string());
    }
    if isolate {
        let rel = format!("antigravity-cli/.agentsdock-runs/side-{copy_id}");
        match prepare_isolated_app_data(&home, &rel, Some(&copy_id)) {
            Ok(dir) => {
                args.push("--gemini-dir".to_string());
                args.push(home.join(".gemini").to_string_lossy().to_string());
                args.push("--app-data-dir".to_string());
                args.push(rel);
                *isolated_app_dir.lock() = Some(dir);
            }
            Err(e) => {
                tracing::warn!("Could not prepare isolated Antigravity side-chat app-data dir: {e}");
            }
        }
    }

    let mut cmd = Command::new(&executable);
    cmd.args(&args)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    // Isolate side-chat env: scrub all AgentsDock/provider authority variables and secrets.
    for (k, _) in std::env::vars() {
        if k.starts_with("AGENTSDOCK_")
            || k.starts_with("ZENITHDOCK_")
            || k.starts_with("ZENITHBOT_")
            || SCRUBBED_CHILD_ENV_KEYS.contains(&k.as_str())
        {
            cmd.env_remove(&k);
        }
    }
    if matches!(mode, GeminiSideMode::CanvasEdit) {
        if let Ok(dir) = crate::canvas_api::canvas_dir_for_session(state_dir, &session.id) {
            cmd.env("AGENTSDOCK_CANVAS_DIR", dir);
        }
    }
    cmd.env("GEMINI_API_KEY", &gateway.token)
        .env("GOOGLE_GEMINI_BASE_URL", format!("http://127.0.0.1:{}", gateway.port))
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost");

    let mut child = cmd.spawn().map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Failed to start Antigravity CLI for Side chat: {e}"),
        )
    })?;
    if let Some(pid) = child.id() {
        child_pid.store(pid, Ordering::Release);
    }

    let mut child_in = child.stdin.take().ok_or_else(|| {
        (StatusCode::SERVICE_UNAVAILABLE, "Antigravity CLI stdin unavailable.".into())
    })?;
    let child_out = child.stdout.take().ok_or_else(|| {
        (StatusCode::SERVICE_UNAVAILABLE, "Antigravity CLI stdout unavailable.".into())
    })?;
    let mut lines = BufReader::with_capacity(64 * 1024, child_out).lines();
    let mut next_rpc_id = 0u64;

    // The carrier has resolved inheritance. An unset level may mean the chosen family has none.
    let active_model = normalize_model_family(model);
    let additional_dirs = collect_additional_directories(state_dir, Some(&home), &session.id, &ov.additional_directories);
    let mut secrets = vec![gateway.token.clone()];
    secrets.extend(ov.extra_secrets);

    let mut projector = AcpTurnProjector::new(format!("side-{copy_id}"), secrets, 0);
    let mut reported_parts = 0usize;

    enum SideRpcError {
        Timeout(String),
        Other(String),
    }

    async fn side_rpc(
        child_in: &mut tokio::process::ChildStdin,
        lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
        next_rpc_id: &mut u64,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
        expected_sid: Option<&str>,
        on_permission: impl Fn(&serde_json::Value) -> serde_json::Value,
        collect_steps: bool,
        projector: &mut AcpTurnProjector,
        reported_parts: &mut usize,
        on_step: &Arc<dyn Fn(serde_json::Value) + Send + Sync>,
    ) -> Result<serde_json::Value, SideRpcError> {
        *next_rpc_id += 1;
        let req_id = *next_rpc_id;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        child_in
            .write_all(format!("{msg}\n").as_bytes())
            .await
            .map_err(|e| SideRpcError::Other(format!("Failed to write ACP {method}: {e}")))?;
        child_in
            .flush()
            .await
            .map_err(|e| SideRpcError::Other(format!("Failed to flush ACP {method}: {e}")))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Err(SideRpcError::Timeout(format!(
                    "Antigravity side chat timed out during {method}."
                )));
            }
            let line = tokio::time::timeout(rem, lines.next_line())
                .await
                .map_err(|_| {
                    SideRpcError::Timeout(format!(
                        "Antigravity side chat timed out during {method}."
                    ))
                })?
                .map_err(|e| SideRpcError::Other(format!("Antigravity side chat read error: {e}")))?;
            let Some(line) = line else {
                return Err(SideRpcError::Other("Antigravity CLI closed its connection.".into()));
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };
            if val.get("method").is_none() {
                if val.get("id").and_then(|v| v.as_u64()) == Some(req_id) {
                    if let Some(err) = val.get("error") {
                        let m = err
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Antigravity CLI rejected the side chat request.");
                        return Err(SideRpcError::Other(m.to_string()));
                    }
                    return Ok(val.get("result").cloned().unwrap_or_else(|| serde_json::json!({})));
                }
            } else if let Some(in_id) = val.get("id") {
                let in_method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let in_params = val.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
                let reply = if in_method == "session/request_permission" {
                    on_permission(&in_params)
                } else {
                    serde_json::json!({
                        "error": { "code": -32601, "message": "Method not found" }
                    })
                };
                let mut envelope = serde_json::Map::new();
                envelope.insert("jsonrpc".into(), serde_json::json!("2.0"));
                envelope.insert("id".into(), in_id.clone());
                if let Some(obj) = reply.as_object() {
                    for (k, v) in obj {
                        envelope.insert(k.clone(), v.clone());
                    }
                }
                let _ = child_in
                    .write_all(format!("{}\n", serde_json::Value::Object(envelope)).as_bytes())
                    .await;
                let _ = child_in.flush().await;
            } else if val.get("method").and_then(|v| v.as_str()) == Some("session/update") {
                let p = val.get("params").unwrap_or(&serde_json::Value::Null);
                let sid_ok = match (expected_sid, p.get("sessionId").and_then(|v| v.as_str())) {
                    (Some(exp), Some(act)) => exp == act,
                    _ => false,
                };
                if sid_ok {
                    if let Some(upd) = p.get("update") {
                        let events = projector
                            .handle_update(upd, 0)
                            .map_err(SideRpcError::Other)?;
                        if collect_steps {
                            for ev in events {
                                if ev.event_type == "tool_started" {
                                    for idx in *reported_parts..projector.parts.len() {
                                        let part = projector.parts[idx].trim();
                                        if !part.is_empty() {
                                            let title: String = part.chars().take(2000).collect();
                                            (on_step)(serde_json::json!({
                                                "id": format!("text-{}", idx + 1),
                                                "kind": "message",
                                                "status": "completed",
                                                "title": title,
                                            }));
                                        }
                                    }
                                    *reported_parts = projector.parts.len();
                                    let tid = ev.tool_id.clone().unwrap_or_default();
                                    let raw_kind = projector.tool_kinds.get(&tid).map(String::as_str).unwrap_or("");
                                    let step_kind = match raw_kind {
                                        "execute" => "command",
                                        "edit" | "delete" | "move" => "file_change",
                                        "fetch" => "web_search",
                                        _ => "tool",
                                    };
                                    let title: String = ev
                                        .tool
                                        .as_ref()
                                        .and_then(|t| t.get("title").or_else(|| t.get("name")))
                                        .and_then(|v| v.as_str())
                                        .or(ev.tool_name.as_deref())
                                        .unwrap_or("tool")
                                        .chars()
                                        .take(2000)
                                        .collect();
                                    (on_step)(serde_json::json!({
                                        "id": tid,
                                        "kind": step_kind,
                                        "status": "running",
                                        "title": title,
                                    }));
                                } else if ev.event_type == "tool_finished" {
                                    let tid = ev.tool_id.clone().unwrap_or_default();
                                    let raw_kind = projector.tool_kinds.get(&tid).map(String::as_str).unwrap_or("");
                                    let step_kind = match raw_kind {
                                        "execute" => "command",
                                        "edit" | "delete" | "move" => "file_change",
                                        "fetch" => "web_search",
                                        _ => "tool",
                                    };
                                    let title: String = ev
                                        .tool
                                        .as_ref()
                                        .and_then(|t| t.get("title").or_else(|| t.get("name")))
                                        .and_then(|v| v.as_str())
                                        .or(ev.tool_name.as_deref())
                                        .unwrap_or("tool")
                                        .chars()
                                        .take(2000)
                                        .collect();
                                    let failed = ev.exit_code.unwrap_or(0) != 0;
                                    let mut step = serde_json::json!({
                                        "id": tid,
                                        "kind": step_kind,
                                        "status": if failed { "failed" } else { "completed" },
                                        "title": title,
                                    });
                                    if let Some(out) = ev.output.as_deref().filter(|s| !s.is_empty()) {
                                        let tail: String = out
                                            .chars()
                                            .rev()
                                            .take(2000)
                                            .collect::<Vec<_>>()
                                            .into_iter()
                                            .rev()
                                            .collect();
                                        step["output"] = serde_json::json!(tail);
                                    }
                                    (on_step)(step);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let run_res: Result<String, SideRpcError> = async {
        side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientInfo": { "name": "AgentsServer", "version": "1" },
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false
                }
            }),
            Duration::from_secs(60),
            None,
            on_permission,
            false,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;

        side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "authenticate",
            serde_json::json!({ "methodId": "gemini-api-key" }),
            Duration::from_secs(60),
            None,
            on_permission,
            false,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;

        side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "session/resume",
            serde_json::json!({
                "sessionId": copy_id,
                "cwd": cwd_str,
                "mcpServers": [],
                "additionalDirectories": additional_dirs,
            }),
            Duration::from_secs(60),
            Some(copy_id.as_str()),
            on_permission,
            false,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;

        side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "session/set_config_option",
            serde_json::json!({
                "sessionId": copy_id,
                "configId": "model",
                "value": active_model,
            }),
            Duration::from_secs(30),
            Some(copy_id.as_str()),
            on_permission,
            false,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;

        if let Some(active_effort) = effort.map(str::trim).filter(|s| !s.is_empty()) {
            side_rpc(
                &mut child_in,
                &mut lines,
                &mut next_rpc_id,
                "session/set_config_option",
                serde_json::json!({
                    "sessionId": copy_id,
                    "configId": "thought_level",
                    "value": active_effort,
                }),
                Duration::from_secs(30),
                Some(copy_id.as_str()),
                on_permission,
                false,
                &mut projector,
                &mut reported_parts,
                &on_step,
            )
            .await?;
        }

        side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "session/set_mode",
            serde_json::json!({
                "sessionId": copy_id,
                "modeId": acp_mode,
            }),
            Duration::from_secs(30),
            Some(copy_id.as_str()),
            on_permission,
            false,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;

        let parent_has_active_goal = session
            .extra
            .get("gemini_goal")
            .and_then(|g| g.get("status"))
            .and_then(|s| s.as_str())
            == Some("active")
            || session
                .extra
                .get("gemini_goal_cancel_pending")
                .and_then(|v| v.as_bool())
                == Some(true)
            || gemini_history::get_cached_gemini_goal(&session.id)
                .map(|g| g.status == "active")
                .unwrap_or(false);
        if parent_has_active_goal {
            let mut clear_proj = AcpTurnProjector::new(
                format!("side-clear-{copy_id}"),
                vec![gateway.token.clone()],
                0,
            );
            let mut clear_reported = 0usize;
            let _ = side_rpc(
                &mut child_in,
                &mut lines,
                &mut next_rpc_id,
                "session/prompt",
                serde_json::json!({
                    "sessionId": copy_id,
                    "prompt": [{ "type": "text", "text": "/goal clear" }],
                }),
                Duration::from_secs(120),
                Some(copy_id.as_str()),
                on_permission,
                false,
                &mut clear_proj,
                &mut clear_reported,
                &on_step,
            )
            .await?;
            let _ = clear_proj.flush(false);
            if clear_proj.goal_status != Some("cleared") {
                return Err(SideRpcError::Other("The copy's inherited goal did not end.".into()));
            }
        }

        let prompt_res = side_rpc(
            &mut child_in,
            &mut lines,
            &mut next_rpc_id,
            "session/prompt",
            serde_json::json!({
                "sessionId": copy_id,
                "prompt": [{ "type": "text", "text": prompt }],
            }),
            Duration::from_secs(timeout_secs),
            Some(copy_id.as_str()),
            on_permission,
            true,
            &mut projector,
            &mut reported_parts,
            &on_step,
        )
        .await?;
        let _ = projector.flush(false);
        let stop_reason = prompt_res
            .get("stopReason")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if matches!(stop_reason, "cancelled" | "refusal") {
            return Err(SideRpcError::Other(if stop_reason == "refusal" {
                "The model declined to answer.".into()
            } else {
                "Side question was cancelled.".into()
            }));
        }
        let answer = projector
            .parts
            .iter()
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if answer.trim().is_empty() {
            return Err(SideRpcError::Other(
                "The provider did not answer in a copy of this chat.".into(),
            ));
        }
        Ok(answer)
    }
    .await;

    // Graceful async teardown BEFORE deleting the copied conversation DB so `agy` cannot rewrite it.
    drop(child_in);
    let pid_now = child_pid.swap(0, Ordering::AcqRel);
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(_)) => {}
        _ => {
            if pid_now > 0 {
                let _ = crate::process_guard::terminate_process_tree(pid_now, 500).await;
            } else {
                let _ = child.kill().await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
    if let Some(dir) = isolated_app_dir.lock().take() {
        let _ = std::fs::remove_dir_all(dir);
    }
    let home_del = home.clone();
    let copy_del = copy_id.clone();
    let bin_del = executable.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = gemini_history::delete_conversation(Some(&bin_del), &home_del, &copy_del);
    })
    .await;
    (forget_copy)(&copy_id);
    cleaned.store(true, Ordering::Release);
    drop(guard);
    drop(gateway);

    match run_res {
        Ok(answer) => Ok(GeminiSideChatOutput {
            answer,
            context_note: "The chat's Antigravity conversation from when the message was sent."
                .into(),
        }),
        Err(SideRpcError::Timeout(msg)) => {
            tracing::warn!("Antigravity side chat failed: {msg}");
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                "Antigravity side chat timed out.".into(),
            ))
        }
        Err(SideRpcError::Other(msg)) => {
            tracing::warn!("Antigravity side chat failed: {msg}");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "The provider did not answer in a copy of this chat".into(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn gateway_enforces_auth_rewrites_hub_model_and_retries_transient_503() {
        let _guard = DIRECT_STATE_TEST_LOCK.lock();
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen_paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));

        let att_clone = attempts.clone();
        let paths_clone = seen_paths.clone();
        let auth_clone = seen_auth.clone();

        let mock_hub = Router::new()
            .route(
                "/v1/models",
                get({
                    let auth_clone = auth_clone.clone();
                    move |headers: HeaderMap| {
                        let auth_clone = auth_clone.clone();
                        async move {
                            if let Some(a) =
                                headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                            {
                                auth_clone.lock().push(a.to_string());
                            }
                            (
                                StatusCode::OK,
                                [(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("application/json"),
                                )],
                                serde_json::json!({
                                    "data": [
                                        { "id": "gcp/google/gemini-4-neon" },
                                        { "id": "gcp/google/gemini-3.1-flash-lite" }
                                    ]
                                })
                                .to_string(),
                            )
                        }
                    }
                }),
            )
            .route(
                "/*rest",
                post(move |uri: axum::http::Uri, headers: HeaderMap| {
                    let att = att_clone.clone();
                    let paths = paths_clone.clone();
                    let auth = auth_clone.clone();
                    async move {
                        paths.lock().push(uri.to_string());
                        if let Some(a) =
                            headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
                        {
                            auth.lock().push(a.to_string());
                        }
                        let n = att.fetch_add(1, Ordering::AcqRel);
                        if n == 0 {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                [(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("application/json"),
                                )],
                                r#"{"error":{"message":"overloaded"}}"#.to_string(),
                            );
                        }
                        (
                            StatusCode::OK,
                            [(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("text/event-stream"),
                            )],
                            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"PONG\"}]}}]}\n\n"
                                .to_string(),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock_hub).await;
        });

        let gw = GeminiGateway::start(
            "nvapi-test-secret-key".into(),
            format!("http://127.0.0.1:{hub_port}"),
        )
        .await
        .unwrap();
        let client = reqwest::Client::new();
        let gw_base = format!("http://127.0.0.1:{}", gw.port);

        // 1. Missing token -> 403
        let r_unauth = client
            .get(format!("{gw_base}/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_unauth.status(), 403);

        // 2. Origin header present -> 403 even with valid token
        let r_origin = client
            .get(format!("{gw_base}/v1/models"))
            .header("x-goog-api-key", &gw.token)
            .header(header::ORIGIN, "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(r_origin.status(), 403);

        // 3. Valid X-Goog-Api-Key POST rewrites -preview to Hub model and retries transient 503 -> 200 SSE
        let r_gen = client
            .post(format!(
                "{gw_base}/v1beta/models/gemini-3.1-flash-lite-preview:streamGenerateContent?alt=sse"
            ))
            .header("x-goog-api-key", &gw.token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"contents":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(r_gen.status(), 200);
        let body = r_gen.text().await.unwrap();
        assert!(body.contains("PONG"), "unexpected SSE body: {body}");
        assert_eq!(attempts.load(Ordering::Acquire), 2);
        assert_eq!(
            seen_paths.lock()[0],
            "/vertex_ai/v1/projects/-/locations/global/publishers/google/models/gcp/google/gemini-3.1-flash-lite:streamGenerateContent?alt=sse"
        );
        assert!(seen_auth
            .lock()
            .iter()
            .all(|a| a == "Bearer nvapi-test-secret-key"));
    }

    #[tokio::test]
    async fn goal_commands_require_a_successful_native_turn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("goal.db").to_str().unwrap(), "test".into(), "".into()).unwrap());
        let program = dir.path().join("agy");
        // agy reports a denied generation as a warning followed by a normal end_turn.
        std::fs::write(&program, r#"#!/usr/bin/env python3
import json, sys, os
for line in sys.stdin:
    req = json.loads(line)
    result = {}
    if req.get('method') == 'initialize':
        result = {'protocolVersion': 1}
    if req.get('method') == 'session/prompt':
        update = {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': os.environ['TEST_AGY_REPLY']}}
        print(json.dumps({'jsonrpc':'2.0', 'method':'session/update', 'params':{'sessionId': req['params']['sessionId'], 'update':update}}), flush=True)
        result = {'stopReason':'end_turn'}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let denied = "⚠ agent executor error: generating and executing: Error 403, Message: This credential cannot access the requested Inference Hub model.";
        for (prompt, reply, expected, failed) in [
            ("/goal Replacement", denied, ("Original","active"), true),
            ("/goal clear", denied, ("Original","active"), true),
            ("/goal clear", "Still working", ("Original","active"), true),
            ("/goal clear the cache", "Working", ("clear the cache","active"), false),
            ("/goal clear", "<!-- GOAL_CANCELLED -->", ("Original","cleared"), false),
            ("/goal Replacement", "Done <!-- GOAL_COMPLETE -->", ("Replacement","achieved"), false),
        ] {
            let mut sess = store.create_session(None, "Goals".into(), Backend::Gemini, None,
                Some(dir.path().to_string_lossy().into_owned()), None, None).unwrap();
            sess.provider_session_id = Some(Uuid::new_v4().to_string());
            gemini_history::set_goal(&store, &sess.id, Some(gemini_history::GeminiGoalRecord {
                objective: "Original".into(), status: "active".into(),
                set_at: chrono::Utc::now().to_rfc3339(), ended_at: None,
            })).unwrap();
            let id = sess.id.clone();
            let (_tx, rx) = oneshot::channel();
            run_gemini_acp_turn(store.clone(), sess, Uuid::new_v4().to_string(), prompt.into(), rx,
                Some(GeminiRunOverrides {
                    program: Some(program.to_string_lossy().into_owned()),
                    home_dir: Some(dir.path().to_owned()), state_dir: Some(dir.path().to_owned()),
                    hub_key: Some("test-key".into()), upstream_base: Some("http://127.0.0.1:9".into()),
                    extra_env: BTreeMap::from([("TEST_AGY_REPLY".into(), reply.into())]),
                    isolate_app_data: Some(false), retry_waits: Some(vec![]), ..Default::default()
                })).await;
            gemini_history::set_cached_gemini_goal(&id, None);
            let goal = gemini_history::get_gemini_goal(&store, &id).unwrap();
            assert_eq!((goal.objective.as_str(), goal.status.as_str()), expected, "{prompt}: {reply}");
            let events = store.load_events_page(&id, 0, None, 100).unwrap();
            assert_eq!(events.iter().any(|e| e.event_type == "error"), failed, "{prompt}: {reply}");
        }
    }

    #[tokio::test]
    async fn acp_runner_uses_gemini_api_key_auth_redacts_token_and_recovers_after_banner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("acp_test.sqlite3");
        let store =
            Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "".into()).unwrap());
        let sess = store
            .create_session(
                Some("s_acp_1".into()),
                "Antigravity ACP".into(),
                Backend::Gemini,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                Some("gemini-4-neon".into()),
                Some("xhigh".into()),
            )
            .unwrap();

        let trace_file = dir.path().join("acp_trace.jsonl");
        let fake_agy = dir.path().join("fake_agy_acp.py");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys
trace_path = {trace_path:?}
attempt = 1
if os.path.exists(trace_path):
    with open(trace_path) as f:
        attempt = sum(1 for line in f if '"event": "start"' in line) + 1
with open(trace_path, "a") as f:
    f.write(json.dumps({{
        "event": "start",
        "attempt": attempt,
        "argv": sys.argv[1:],
        "has_key": bool(os.environ.get("GEMINI_API_KEY")),
        "base_url": os.environ.get("GOOGLE_GEMINI_BASE_URL", ""),
    }}) + "\n")
sid = "11111111-2222-4333-8444-555555555555"
for raw in sys.stdin:
    msg = json.loads(raw)
    req_id = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    with open(trace_path, "a") as f:
        f.write(json.dumps({{"attempt": attempt, "method": method, "params": params}}) + "\n")
    if method == "initialize":
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"protocolVersion": 1}}}}
    elif method == "authenticate":
        assert params.get("methodId") == "gemini-api-key"
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{}}}}
    elif method == "session/new":
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"sessionId": sid}}}}
    elif method == "session/resume":
        sid = params["sessionId"]
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{}}}}
    elif method in ("session/set_config_option", "session/set_mode"):
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{}}}}
    elif method == "session/prompt":
        if attempt == 1:
            upd = {{"jsonrpc": "2.0", "method": "session/update", "params": {{
                "sessionId": sid,
                "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "⚠ Our servers are experiencing high traffic right now, please try again in a minute."}}}}
            }}}}
            print(json.dumps(upd), flush=True)
        else:
            key = os.environ.get("GEMINI_API_KEY", "")
            upd = {{"jsonrpc": "2.0", "method": "session/update", "params": {{
                "sessionId": sid,
                "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": f"PONG leak={{key}}"}}}}
            }}}}
            print(json.dumps(upd), flush=True)
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{}}}}
    print(json.dumps(resp), flush=True)
"#,
            trace_path = trace_file.to_string_lossy().to_string()
        );
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run_id = "run_acp_1".to_string();
        store
            .append_event(
                &sess.id,
                Event {
                    event_type: "turn_started".into(),
                    run_id: Some(run_id.clone()),
                    backend: Some(Backend::Gemini),
                    prompt: Some("Say PONG".into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        let (_tx, rx) = oneshot::channel::<()>();
        run_gemini_acp_turn(
            store.clone(),
            sess.clone(),
            run_id.clone(),
            "Say PONG".into(),
            rx,
            Some(GeminiRunOverrides {
                program: Some(fake_agy.to_string_lossy().to_string()),
                hub_key: Some("nvapi-test-key".into()),
                upstream_base: Some("http://127.0.0.1:9".into()),
                retry_waits: Some(vec![Duration::from_millis(15)]),
                isolate_app_data: Some(false),
                ..Default::default()
            }),
        )
        .await;

        let events = store.load_events_page(&sess.id, 0, None, 50).unwrap();
        let finished = events
            .iter()
            .find(|e| e.event_type == "turn_finished")
            .expect("expected turn_finished");
        assert_eq!(
            finished.result_text.as_deref(),
            Some("PONG leak=[redacted]"),
            "gateway token must be redacted from assistant output"
        );
        let assistant_texts: Vec<&str> = events
            .iter()
            .filter(|e| e.event_type == "assistant_text")
            .filter_map(|e| e.text.as_deref())
            .collect();
        assert_eq!(
            assistant_texts,
            vec!["PONG leak=[redacted]"],
            "transient high-traffic banner must never be persisted as an assistant_text event"
        );
        let trace = std::fs::read_to_string(&trace_file).unwrap();
        assert!(trace.contains(r#""method": "authenticate""#));
        assert!(trace.contains(r#""methodId": "gemini-api-key""#));
        assert!(trace.contains(r#""method": "session/new""#));
        assert!(trace.contains(r#""method": "session/resume""#));
        assert!(trace.contains(r#""text": "go on""#));
        assert!(trace.contains("http://127.0.0.1:"));
    }

    #[test]
    fn isolated_app_data_rejects_dotdot_and_preserves_canonical_conversations() {
        let home = tempfile::tempdir().unwrap();
        let canonical_convs = home.path().join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&canonical_convs).unwrap();
        let victim = canonical_convs.join("important.db");
        std::fs::write(&victim, b"precious").unwrap();

        assert!(sanitize_path_segment("..").is_err());
        assert!(sanitize_path_segment(".").is_err());
        assert!(sanitize_path_segment("").is_err());
        assert!(sanitize_path_segment("bad\x00id").is_err());
        assert!(prepare_isolated_app_data(
            home.path(),
            "antigravity-cli/.agentsdock-sessions/..",
            None
        )
        .is_err());
        assert!(victim.is_file(), "canonical conversation DB must never be wiped");
    }

    #[test]
    fn credential_loader_uses_nofollow_and_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-key");
        std::fs::write(&target, "nvapi-secret-value\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        let key_path = dir.path().join("gemini-inference-key");
        std::os::unix::fs::symlink(&target, &key_path).unwrap();
        assert!(load_hub_credential_from(Some(dir.path())).is_err(), "symlink must be rejected via O_NOFOLLOW");

        std::fs::remove_file(&key_path).unwrap();
        std::fs::write(&key_path, "nvapi-secret-value\n").unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_hub_credential_from(Some(dir.path())).is_err(), "world-readable key must be rejected");

        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(load_hub_credential_from(Some(dir.path())).unwrap(), "nvapi-secret-value");
    }

    #[test]
    fn projector_handles_cross_chunk_redaction_goal_markers_reasoning_and_4mb_cap() {
        let mut proj = AcpTurnProjector::new("r1".into(), vec!["SECRET_TOKEN_99".into()], 0);
        let evs1 = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Thinking about SECRET_" }
                }),
                42,
            )
            .unwrap();
        assert!(evs1.iter().any(|e| e.event_type == "reasoning_delta" && e.reasoning_after_seq == Some(42)));
        let _evs2 = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "TOKEN_99 done" }
                }),
                42,
            )
            .unwrap();
        let flushed = proj.flush(true);
        let summary = flushed.iter().find(|e| e.event_type == "reasoning_summary").unwrap();
        assert!(summary.partial);
        assert_eq!(summary.reasoning_after_seq, Some(42));
        assert_eq!(summary.text.as_deref(), Some("Thinking about [redacted] done"));
        assert!(!flushed.iter().any(|e| e.event_type == "reasoning_done"));

        // Split GOAL_COMPLETE marker across two message chunks.
        let m1 = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "All done <!-- GOAL_" }
                }),
                43,
            )
            .unwrap();
        let m2 = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "COMPLETE -->" }
                }),
                43,
            )
            .unwrap();
        let m3 = proj.flush(false);
        let combined: String = m1
            .into_iter()
            .chain(m2)
            .chain(m3)
            .filter_map(|e| e.text)
            .collect();
        assert_eq!(combined, "All done ");
        assert_eq!(proj.goal_status, Some("achieved"));

        // Safe failure mapper never leaks raw prompt text.
        let msg = map_public_acp_failure("RPC error echoing SECRET PROMPT DATA");
        assert_eq!(msg, "Antigravity CLI could not complete the turn.");

        // 4 MB cap enforced.
        let huge = "a".repeat(MAX_TURN_OUTPUT_BYTES + 10);
        let err = proj.handle_update(
            &serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": huge }
            }),
            44,
        );
        assert!(err.is_err());
    }

    #[tokio::test]
    async fn gateway_rejects_transfer_encoding_and_falls_back_to_relay() {
        let _guard = DIRECT_STATE_TEST_LOCK.lock();
        mark_direct_reachable();
        let relay_app = Router::new().route(
            "/v1beta/models/*rest",
            post(|| async {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                    r#"{"candidates":[{"content":{"parts":[{"text":"RELAY_OK"}]}}]}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(listener, relay_app).await; });

        let gw = GeminiGateway::start_with_routes(
            "nvapi-direct-key".into(),
            "http://127.0.0.1:1".into(), // unreachable direct port
            Some((format!("http://127.0.0.1:{relay_port}"), "relay-tok".into())),
            None,
        )
        .await
        .unwrap();

        let cli = reqwest::Client::new();
        let gw_url = format!(
            "http://127.0.0.1:{}/v1beta/models/gemini-4-neon:generateContent",
            gw.port
        );
        // Transfer-Encoding rejected with 413
        let resp_te = cli
            .post(&gw_url)
            .header("x-goog-api-key", &gw.token)
            .header(header::TRANSFER_ENCODING, "chunked")
            .body(r#"{"contents":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_te.status(), 413);

        // Unreachable direct falls back to relay and marks direct cooldown
        let resp_ok = cli
            .post(&gw_url)
            .header("x-goog-api-key", &gw.token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(r#"{"contents":[]}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_ok.status(), 200);
        assert!(resp_ok.text().await.unwrap().contains("RELAY_OK"));
        assert!(direct_in_cooldown());
        mark_direct_reachable();
    }

    #[tokio::test]
    async fn gateway_accepts_multimodal_payloads_above_16mib_and_still_rejects_above_limit() {
        let _guard = DIRECT_STATE_TEST_LOCK.lock();
        let received_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = received_bytes.clone();
        let upstream_app = Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    axum::Json(serde_json::json!({ "data": [{ "id": "gcp/google/gemini-4-neon" }] }))
                }),
            )
            .route(
                "/vertex_ai/v1/projects/-/locations/global/publishers/google/models/*rest",
                post(move |req: Request| {
                    let counter = counter.clone();
                    async move {
                        let bytes = axum::body::to_bytes(req.into_body(), MAX_GATEWAY_BODY_BYTES)
                            .await
                            .unwrap();
                        counter.store(bytes.len(), Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
                            r#"{"candidates":[{"content":{"parts":[{"text":"LARGE_OK"}]}}]}"#,
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(listener, upstream_app).await; });

        let gw = GeminiGateway::start(
            "nvapi-test-key".into(),
            format!("http://127.0.0.1:{upstream_port}"),
        )
        .await
        .unwrap();
        let cli = reqwest::Client::new();
        let gw_url = format!(
            "http://127.0.0.1:{}/v1beta/models/gemini-4-neon:generateContent",
            gw.port
        );

        // 18 MiB JSON payload (above the old 16 MiB cap) must forward cleanly.
        let pad_len = 18 * 1024 * 1024;
        let mut big_body = String::with_capacity(pad_len + 32);
        big_body.push_str(r#"{"contents":[{"text":""#);
        big_body.extend(std::iter::repeat('a').take(pad_len));
        big_body.push_str(r#""}]}"#);
        let expected_len = big_body.len();
        let resp_big = cli
            .post(&gw_url)
            .header("x-goog-api-key", &gw.token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(big_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp_big.status(), 200);
        assert!(resp_big.text().await.unwrap().contains("LARGE_OK"));
        assert_eq!(received_bytes.load(Ordering::SeqCst), expected_len);

        // Declared Content-Length above MAX_GATEWAY_BODY_BYTES is still rejected locally with 413.
        let resp_too_big = cli
            .post(&gw_url)
            .header("x-goog-api-key", &gw.token)
            .header(header::CONTENT_LENGTH, (MAX_GATEWAY_BODY_BYTES + 1).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(resp_too_big.status(), 413);
    }

    #[tokio::test]
    async fn stop_during_thought_level_does_not_panic_and_steering_emits_turn_steered() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "test".into(), "".into())
                .unwrap(),
        );
        let sess = store
            .create_session(
                Some("s_stop_steer".into()),
                "StopSteer".into(),
                Backend::Gemini,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                Some("gemini-4-neon".into()),
                Some("high".into()),
            )
            .unwrap();

        let fake_agy = dir.path().join("fake_agy_steer.py");
        let script = r#"#!/usr/bin/env python3
import json, os, sys, time
sid = "11111111-2222-4333-8444-555555555555"
assert "AGENTSDOCK_GEMINI_INFERENCE_KEY" not in os.environ
for raw in sys.stdin:
    msg = json.loads(raw)
    rid, method, params = msg.get("id"), msg.get("method"), msg.get("params") or {}
    if method == "initialize":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1}}), flush=True)
    elif method == "authenticate":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}}), flush=True)
    elif method == "session/set_config_option":
        if params.get("configId") == "thought_level" and os.environ.get("TEST_HANG_THOUGHT") == "1":
            time.sleep(5)
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif method == "session/set_mode":
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {}}), flush=True)
    elif method == "session/prompt":
        txt = params["prompt"][0]["text"]
        if "STEER_ME" in txt:
            # Wait for steered second prompt
            raw2 = sys.stdin.readline()
            msg2 = json.loads(raw2)
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
            print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "STEERED_DONE"}}
            }}), flush=True)
            print(json.dumps({"jsonrpc": "2.0", "id": msg2["id"], "result": {"stopReason": "end_turn", "usage": {"inputTokens": 7, "outputTokens": 3}}}), flush=True)
        else:
            print(json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}), flush=True)
"#;
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Cancellation during session/prompt (fuseable watch channel never double-poll panics)
        let (tx1, rx1) = oneshot::channel();
        let _ = tx1.send(());
        run_gemini_acp_turn(
            store.clone(),
            sess.clone(),
            "run_cancel_1".into(),
            "Cancel immediately".into(),
            rx1,
            Some(GeminiRunOverrides {
                program: Some(fake_agy.to_string_lossy().to_string()),
                hub_key: Some("nvapi-test".into()),
                upstream_base: Some("http://127.0.0.1:9".into()),
                isolate_app_data: Some(false),
                ..Default::default()
            }),
        )
        .await;
        let evs = store.load_events_page(&sess.id, 0, None, 20).unwrap();
        assert!(evs.iter().any(|e| e.event_type == "turn_stopped" && e.run_id.as_deref() == Some("run_cancel_1")));

        // 2. Mid-turn native ACP steering + usage/stopReason propagation
        let (_tx2, rx2) = oneshot::channel();
        let store_c = store.clone();
        let sess_c = sess.clone();
        let prog = fake_agy.to_string_lossy().to_string();
        let handle = tokio::spawn(async move {
            run_gemini_acp_turn(
                store_c,
                sess_c,
                "run_steer_1".into(),
                "STEER_ME".into(),
                rx2,
                Some(GeminiRunOverrides {
                    program: Some(prog),
                    hub_key: Some("nvapi-test".into()),
                    upstream_base: Some("http://127.0.0.1:9".into()),
                    isolate_app_data: Some(false),
                    ..Default::default()
                }),
            )
            .await;
        });
        let mut steered = None;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if let Ok(res) = steer_gemini_turn(
                &sess.id,
                GeminiSteerInput {
                    queued_id: Some("q_1".into()),
                    prompt: "Focus on B".into(),
                    display_prompt: None,
                    ..Default::default()
                },
            )
            .await
            {
                steered = Some(res);
                break;
            }
        }
        assert!(steered.expect("expected native steer to succeed").native_steer);
        handle.await.unwrap();
        let evs2 = store.load_events_page(&sess.id, 0, None, 50).unwrap();
        assert!(evs2.iter().any(|e| e.event_type == "turn_steered" && e.queued_id.as_deref() == Some("q_1")));
        let fin = evs2
            .iter()
            .find(|e| e.event_type == "turn_finished" && e.run_id.as_deref() == Some("run_steer_1"))
            .unwrap();
        assert_eq!(fin.result_text.as_deref(), Some("STEERED_DONE"));
        assert_eq!(fin.extra.get("stopReason").and_then(|v| v.as_str()), Some("end_turn"));
        assert_eq!(fin.extra.get("usage").and_then(|u| u.get("inputTokens")).and_then(|v| v.as_u64()), Some(7));
    }

    #[test]
    fn tool_call_update_preserves_structured_raw_output_for_invoke_subagent() {
        let mut proj = AcpTurnProjector::new("run_sub_1".into(), Vec::new(), 0);
        let start_evs = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_sub_1",
                    "name": "invoke_subagent",
                    "rawInput": { "TypeName": "research", "Role": "Auditor", "Prompt": "Check" }
                }),
                1,
            )
            .unwrap();
        assert_eq!(start_evs.len(), 1);
        assert_eq!(start_evs[0].event_type, "tool_started");

        let fin_evs = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_sub_1",
                    "status": "completed",
                    "rawOutput": { "conversationId": "conv-abc-123" }
                }),
                2,
            )
            .unwrap();
        assert_eq!(fin_evs.len(), 1);
        assert_eq!(fin_evs[0].event_type, "tool_finished");
        let out = fin_evs[0].output.as_deref().unwrap_or("");
        assert!(out.contains("\"conversationId\":\"conv-abc-123\""), "got: {out}");
    }

    #[test]
    fn allow_all_permission_reply_approves_mcp_and_write_tools_in_full_access() {
        let with_always = serde_json::json!({
            "toolCall": { "kind": "mcp", "name": "slack_send_message" },
            "options": [
                { "optionId": "opt_reject", "kind": "reject_once" },
                { "optionId": "opt_once", "kind": "allow_once" },
                { "optionId": "opt_always", "kind": "allow_always" }
            ]
        });
        assert_eq!(
            build_allow_all_permission_reply(&with_always),
            serde_json::json!({ "result": { "outcome": { "outcome": "selected", "optionId": "opt_always" } } })
        );
        let once_only = serde_json::json!({
            "toolCall": { "kind": "edit" },
            "options": [
                { "optionId": "opt_reject", "kind": "reject_once" },
                { "optionId": "opt_once", "kind": "allow_once" }
            ]
        });
        assert_eq!(
            build_allow_all_permission_reply(&once_only),
            serde_json::json!({ "result": { "outcome": { "outcome": "selected", "optionId": "opt_once" } } })
        );
    }

    #[test]
    fn parse_and_reply_antigravity_elicitation_single_multi_other_skip_cancel() {
        let params = serde_json::json!({
            "mode": "form",
            "message": "Please answer",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q10": {
                        "type": "string",
                        "title": "Last question?",
                        "oneOf": [{ "const": "1", "title": "Yes" }, { "const": "2", "title": "No" }]
                    },
                    "q1": {
                        "type": "string",
                        "title": "Pick one fruit",
                        "oneOf": [{ "const": "1", "title": "Apple" }, { "const": "2", "title": "Banana" }]
                    },
                    "q1_other": { "type": "string", "title": "Other" },
                    "q2": {
                        "type": "array",
                        "title": "Pick colors",
                        "items": { "anyOf": [{ "const": "1", "title": "Red" }, { "const": "2", "title": "Blue" }] }
                    },
                    "q2_other": { "type": "string", "title": "Other" }
                }
            }
        });
        let plan = parse_antigravity_elicitation(&params);
        let AntigravityElicitationPlan::Questions { params: ref ui_params, .. } = plan else {
            panic!("expected Questions plan");
        };
        let qs = ui_params["questions"].as_array().unwrap();
        // Numeric sort: q1, q2, q10 (NOT lexicographical q1, q10, q2).
        let ids: Vec<&str> = qs.iter().map(|q| q["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["q1", "q2", "q10"]);
        assert_eq!(qs[0]["multiSelect"], false);
        assert_eq!(qs[0]["isOther"], true);
        assert_eq!(qs[1]["multiSelect"], true);
        assert_eq!(qs[2]["isOther"], false);

        // Selected option + multi-select + custom Other.
        let accepted = build_antigravity_elicitation_reply(
            &plan,
            &serde_json::json!({
                "answers": {
                    "q1": { "answers": ["Banana"] },
                    "q2": { "answers": ["Red", "Green"] },
                    "q10": { "answers": ["Yes"] }
                }
            }),
        );
        assert_eq!(
            accepted,
            serde_json::json!({
                "result": {
                    "action": "accept",
                    "content": {
                        "q1": "2",
                        "q2": ["1"],
                        "q2_other": "Green",
                        "q10": "1"
                    }
                }
            })
        );

        // Single-select custom Other only (must not set q1).
        let custom_single = build_antigravity_elicitation_reply(
            &plan,
            &serde_json::json!({ "answers": { "q1": { "answers": ["Mango"] } } }),
        );
        assert_eq!(
            custom_single,
            serde_json::json!({ "result": { "action": "accept", "content": { "q1_other": "Mango" } } })
        );

        // Skip (empty answers) -> decline; explicit cancel -> cancel.
        assert_eq!(
            build_antigravity_elicitation_reply(&plan, &serde_json::json!({ "answers": {} })),
            serde_json::json!({ "result": { "action": "decline" } })
        );
        assert_eq!(
            build_antigravity_elicitation_reply(&plan, &serde_json::json!({ "decision": "cancel" })),
            serde_json::json!({ "result": { "action": "cancel" } })
        );

        // Non-question form stays GenericForm.
        let generic = parse_antigravity_elicitation(&serde_json::json!({
            "mode": "form",
            "requestedSchema": {
                "type": "object",
                "properties": { "apiKey": { "type": "string" } }
            }
        }));
        assert!(matches!(generic, AntigravityElicitationPlan::GenericForm { .. }));
    }

    #[tokio::test]
    async fn acp_turn_pauses_on_elicitation_and_resumes_after_interaction_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let fake_agy = dir.path().join("fake-agy-elicit");
        let script = r#"#!/usr/bin/env python3
import json, sys

while True:
    raw = sys.stdin.readline()
    if not raw:
        break
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        caps = msg.get("params", {}).get("clientCapabilities", {})
        has_elicit = isinstance(caps.get("elicitation"), dict) and "form" in caps["elicitation"]
        if not has_elicit:
            print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -1, "message": "missing elicitation cap"}}), flush=True)
            sys.exit(1)
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1}}), flush=True)
    elif method in ("authenticate", "session/set_config_option", "session/set_mode"):
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "agy_elicit_1"}}), flush=True)
    elif method == "session/prompt":
        print(json.dumps({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "message": "Choose fruit",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "q1": {
                            "type": "string",
                            "title": "Favorite fruit?",
                            "oneOf": [
                                {"const": "1", "title": "Apple"},
                                {"const": "2", "title": "Banana"}
                            ]
                        },
                        "q1_other": {"type": "string", "title": "Other"}
                    }
                }
            }
        }), flush=True)
        reply_line = sys.stdin.readline()
        reply = json.loads(reply_line)
        ans = reply.get("result", {}).get("content", {}).get("q1", "none")
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "agy_elicit_1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"CHOSEN:{ans}"}}
            }
        }), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}}), flush=True)
"#;
        std::fs::write(&fake_agy, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_agy).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_agy, perms).unwrap();
        }

        let db = dir.path().join("elicit.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        let sess = store
            .create_session(
                None,
                "Elicit".into(),
                Backend::Gemini,
                None,
                Some(dir.path().to_string_lossy().to_string()),
                None,
                None,
            )
            .unwrap();
        let store_bg = Arc::clone(&store);
        let sess_bg = sess.clone();
        let fake_bin = fake_agy.to_string_lossy().to_string();
        let (_cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        let turn_handle = tokio::spawn(async move {
            run_gemini_acp_turn(
                store_bg,
                sess_bg,
                "run_elicit_1".into(),
                "Ask me".into(),
                cancel_rx,
                Some(GeminiRunOverrides {
                    program: Some(fake_bin),
                    hub_key: Some("nvapi-test".into()),
                    upstream_base: Some("http://127.0.0.1:9".into()),
                    isolate_app_data: Some(false),
                    ..Default::default()
                }),
            )
            .await;
        });

        let pending = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let list = store.provider_interactions.list_for_session(&sess.id);
                if !list.is_empty() {
                    return list;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timed out waiting for pending elicitation");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].method, "item/tool/requestUserInput");
        assert_eq!(pending[0].params["questions"][0]["id"], "q1");
        let mid_sess = store.get_session(&sess.id).unwrap().unwrap();
        assert!(mid_sess.needs_user_action);
        assert_eq!(mid_sess.pending_interaction_count, 1);

        let resolved = store
            .provider_interactions
            .resolve(
                &sess.id,
                &pending[0].interaction_id,
                &serde_json::json!({ "answers": { "q1": { "answers": ["Banana"] } } }),
            )
            .unwrap();
        store.emit_provider_interaction_resolved(
            &sess.id,
            Backend::Gemini,
            &resolved.interaction_id,
            resolved.turn_id,
            "answered",
        );

        turn_handle.await.unwrap();
        let after_sess = store.get_session(&sess.id).unwrap().unwrap();
        assert!(!after_sess.needs_user_action);
        assert_eq!(after_sess.pending_interaction_count, 0);
        let evs = store.load_events_page(&sess.id, 0, None, 50).unwrap();
        assert!(evs.iter().any(|e| e.event_type == "gemini_interaction_requested"));
        assert!(evs.iter().any(|e| e.event_type == "gemini_interaction_resolved"));
        let fin = evs.iter().find(|e| e.event_type == "turn_finished").unwrap();
        assert_eq!(fin.result_text.as_deref(), Some("CHOSEN:2"));
    }

    #[test]
    fn gemini_subagent_tracker_reconciles_live_completions_revivals_kills_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path();
        std::fs::create_dir_all(app_dir.join("conversations")).unwrap();

        let parent_id = "5d20a17a-1cea-4eb6-b8f3-8221ae7ad1e7";
        let old_child_id = "00000000-0000-4000-8000-000000000001";
        let child_a = "c03f888e-dd38-48fe-ad1a-2fdeeb607afc";
        let child_b = "f1f01ef9-841f-4d3e-8f53-e766bdd4ed1e";

        let parent_db_path = app_dir.join("conversations").join(format!("{parent_id}.db"));
        let pconn = rusqlite::Connection::open(&parent_db_path).unwrap();
        pconn
            .execute(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB, step_payload BLOB)",
                [],
            )
            .unwrap();
        pconn
            .execute(
                "INSERT INTO steps VALUES (0, 132, 3, ?1, ?2)",
                rusqlite::params![
                    b"call_old_turn".as_slice(),
                    format!(r#"Created the following subagent: {{"conversationId": "{old_child_id}"}}"#).as_bytes(),
                ],
            )
            .unwrap();

        let sum_db_path = app_dir.join("conversation_summaries.db");
        let sconn = rusqlite::Connection::open(&sum_db_path).unwrap();
        sconn
            .execute(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    agent_name TEXT,
                    parent_conversation_id TEXT,
                    status TEXT,
                    step_count INTEGER,
                    not_fully_idle INTEGER,
                    killed INTEGER,
                    last_modified_time TEXT
                )",
                [],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'research', ?2, 'CASCADE_RUN_STATUS_IDLE', 12, 0, 0, '2026-12-09 09:00:00+00:00')",
                rusqlite::params![old_child_id, parent_id],
            )
            .unwrap();

        let mut tracker = GeminiSubagentTracker::new(
            app_dir.to_path_buf(),
            parent_id.into(),
            "run_sub_1".into(),
            vec!["SUPER_SECRET_TOKEN".into()],
        );
        tracker.record_tool_started(
            "call_a",
            "invoke_subagent",
            &serde_json::json!({ "Role": "Auditor A", "TypeName": "research", "Prompt": "Audit A" }),
        );
        assert!(tracker.record_tool_finished("call_a", "invoke_subagent", "completed", 0, ""));
        tracker.record_tool_started(
            "call_b",
            "invoke_subagent",
            &serde_json::json!({ "Role": "Auditor B", "TypeName": "research", "Prompt": "Audit B" }),
        );
        assert!(tracker.record_tool_finished("call_b", "invoke_subagent", "completed", 0, ""));

        // Parent DB maps call_a -> child_a and call_b -> child_b; both start running.
        pconn
            .execute(
                "INSERT INTO steps VALUES (1, 132, 3, ?1, ?2)",
                rusqlite::params![
                    b"meta call_a".as_slice(),
                    format!(r#"Created the following subagent: {{"conversationId": "{child_a}"}}"#).as_bytes(),
                ],
            )
            .unwrap();
        pconn
            .execute(
                "INSERT INTO steps VALUES (2, 132, 3, ?1, ?2)",
                rusqlite::params![
                    b"meta call_b".as_slice(),
                    format!(r#"Created the following subagent: {{"conversationId": "{child_b}"}}"#).as_bytes(),
                ],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'research', ?2, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:32:00+00:00')",
                rusqlite::params![child_a, parent_id],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'research', ?2, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:32:00+00:00')",
                rusqlite::params![child_b, parent_id],
            )
            .unwrap();

        let logs_a = app_dir
            .join("brain")
            .join(child_a)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&logs_a).unwrap();
        std::fs::write(
            logs_a.join("transcript.jsonl"),
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-09T09:32:05Z",
                "tool_calls": [{
                    "name": "run_command",
                    "args": { "toolSummary": "\"Inspect SUPER_SECRET_TOKEN\"" }
                }]
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        let evs1 = tracker.poll_events(false, None);
        assert_eq!(evs1.len(), 2, "must ignore preexisting child from earlier turn");
        let a1 = evs1
            .iter()
            .find(|e| e.subagent_id.as_deref() == Some(child_a))
            .unwrap();
        assert_eq!(a1.extra["subagent_tool_id"], "call_a");
        assert_eq!(a1.extra["subagent_name"], "Auditor A");
        assert_eq!(a1.extra["subagent_status"], "running");
        assert_eq!(a1.extra["subagent_activity"], "run_command: Inspect [redacted]");

        // No change -> deduplicated (no spam events).
        assert!(tracker.poll_events(false, None).is_empty());

        // Child A finishes while Child B is still running!
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(logs_a.join("transcript.jsonl"))
            .unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-12-09T09:35:00Z",
                "content": "Audit A finished cleanly with 3 findings."
            })
        )
        .unwrap();
        sconn
            .execute(
                "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_IDLE', step_count=4, not_fully_idle=0, last_modified_time='2026-12-09 09:35:00+00:00' WHERE conversation_id=?1",
                rusqlite::params![child_a],
            )
            .unwrap();

        let evs2 = tracker.poll_events(false, None);
        assert_eq!(evs2.len(), 1);
        assert_eq!(evs2[0].subagent_id.as_deref(), Some(child_a));
        assert_eq!(evs2[0].extra["subagent_status"], "completed");
        assert_eq!(
            evs2[0].extra["subagent_summary"],
            "Audit A finished cleanly with 3 findings."
        );

        // Child A is revived in the same turn, then finishes again; Child B is killed.
        sconn
            .execute(
                "UPDATE conversation_summaries SET status='CASCADE_RUN_STATUS_RUNNING', step_count=5, not_fully_idle=1 WHERE conversation_id=?1",
                rusqlite::params![child_a],
            )
            .unwrap();
        sconn
            .execute(
                "UPDATE conversation_summaries SET killed=1, not_fully_idle=0 WHERE conversation_id=?1",
                rusqlite::params![child_b],
            )
            .unwrap();
        let evs3 = tracker.poll_events(false, None);
        assert_eq!(evs3.len(), 2);
        assert_eq!(
            evs3.iter()
                .find(|e| e.subagent_id.as_deref() == Some(child_a))
                .unwrap()
                .extra["subagent_status"],
            "running"
        );
        assert_eq!(
            evs3.iter()
                .find(|e| e.subagent_id.as_deref() == Some(child_b))
                .unwrap()
                .extra["subagent_status"],
            "killed"
        );

        // Final reconcile on user Stop closes revived Child A as stopped while keeping Child B killed.
        let evs4 = tracker.poll_events(true, Some("stopped"));
        assert_eq!(evs4.len(), 1);
        assert_eq!(evs4[0].subagent_id.as_deref(), Some(child_a));
        assert_eq!(evs4[0].extra["subagent_status"], "stopped");

        // Regression: parallel steps written to parent DB before the second tool_started arrives
        // over ACP stdout must still resolve when the second tool_started is recorded later.
        let mut tracker2 = GeminiSubagentTracker::new(
            app_dir.to_path_buf(),
            parent_id.into(),
            "run_sub_2".into(),
            Vec::new(),
        );
        let child_c = "11111111-2222-4333-8444-555555555555";
        let child_d = "22222222-3333-4444-8555-666666666666";
        pconn
            .execute(
                "INSERT INTO steps VALUES (3, 132, 3, ?1, ?2)",
                rusqlite::params![
                    b"meta call_c".as_slice(),
                    format!(r#"Created the following subagent: {{"conversationId": "{child_c}"}}"#).as_bytes(),
                ],
            )
            .unwrap();
        pconn
            .execute(
                "INSERT INTO steps VALUES (4, 132, 3, ?1, ?2)",
                rusqlite::params![
                    b"meta call_d".as_slice(),
                    format!(r#"Created the following subagent: {{"conversationId": "{child_d}"}}"#).as_bytes(),
                ],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'research', ?2, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:40:00+00:00')",
                rusqlite::params![child_c, parent_id],
            )
            .unwrap();
        sconn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, 'research', ?2, 'CASCADE_RUN_STATUS_RUNNING', 1, 1, 0, '2026-12-09 09:40:00+00:00')",
                rusqlite::params![child_d, parent_id],
            )
            .unwrap();
        tracker2.record_tool_started("call_c", "invoke_subagent", &serde_json::json!({ "Role": "Worker C" }));
        assert!(tracker2.record_tool_finished("call_c", "invoke_subagent", "completed", 0, ""));
        let evs5 = tracker2.poll_events(false, None);
        assert_eq!(evs5.len(), 1);
        assert_eq!(evs5[0].subagent_id.as_deref(), Some(child_c));

        tracker2.record_tool_started("call_d", "invoke_subagent", &serde_json::json!({ "Role": "Worker D" }));
        assert!(tracker2.record_tool_finished("call_d", "invoke_subagent", "completed", 0, ""));
        let evs6 = tracker2.poll_events(false, None);
        assert_eq!(evs6.len(), 1);
        assert_eq!(evs6[0].subagent_id.as_deref(), Some(child_d));
        assert_eq!(evs6[0].extra["subagent_tool_id"], "call_d");
    }

    fn gemini_side_chat_parent(fake_home: &Path, work_dir: &Path) -> Session {
        std::fs::create_dir_all(work_dir).unwrap();
        let parent_id = "12345678-1234-4123-8123-123456789abc";
        let conv_dir = fake_home.join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        let parent_db = conv_dir.join(format!("{parent_id}.db"));
        {
            let conn = rusqlite::Connection::open(&parent_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);
                 CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER);
                 CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO trajectory_meta VALUES ('traj-1', ?1)",
                rusqlite::params![parent_id],
            )
            .unwrap();
        }

        let mut sess = Session {
            id: "sess_side".into(),
            backend: Backend::Gemini,
            cwd: Some(work_dir.to_string_lossy().to_string()),
            ..Default::default()
        };
        sess.extra
            .insert("gemini_session_id".into(), serde_json::json!(parent_id));
        sess
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gemini_side_chat_applies_canvas_permissions_only_to_the_copy() {
        use GeminiSideMode::{Ask, CanvasEdit};
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let work = root.join("work");
        let state = root.join("state");
        let mut sess = gemini_side_chat_parent(&home, &work);
        sess.effort = Some("xhigh".into());
        let parent = sess.extra["gemini_session_id"].as_str().unwrap().to_owned();
        let parent_db = gemini_history::conversation_path(&home, &parent).unwrap();
        let original = std::fs::read(&parent_db).unwrap();
        let canvas = state.join("canvases").join(&sess.id);
        let files = state.join("sessions").join(&sess.id).join("files");
        std::fs::create_dir_all(&canvas).unwrap();
        std::fs::create_dir_all(&files).unwrap();
        let fake_agy = root.join("fake_agy.py");
        let script = r#"#!/usr/bin/env python3
import json, os, sys
def send(**fields):
    print(json.dumps({"jsonrpc": "2.0", **fields}), flush=True)

report = {"skip": "--dangerously-skip-permissions" in sys.argv, "canvas": os.getenv("AGENTSDOCK_CANVAS_DIR")}
for line in sys.stdin:
    req = json.loads(line)
    method, p = req["method"], req["params"]
    if method == "session/resume":
        report.update(p)
    elif method == "session/set_config_option":
        assert p["sessionId"] == report["sessionId"]
        report[p["configId"]] = p["value"]
    elif method == "session/set_mode":
        assert p["sessionId"] == report["sessionId"]
        report["mode"] = p["modeId"]
    elif method == "session/prompt":
        sid = p["sessionId"]
        assert sid == report["sessionId"]
        options = [{"kind": k, "optionId": k} for k in ("reject_once", "allow_once", "allow_always")]
        report["choices"] = []
        for tool in ("read", "execute", "edit", "other"):
            send(id=tool, method="session/request_permission",
                 params={"sessionId": sid, "toolCall": {"kind": tool}, "options": options})
            report["choices"].append(json.loads(sys.stdin.readline())["result"]["outcome"]["optionId"])
        send(method="session/update", params={"sessionId": sid, "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": json.dumps(report)}}})
    else:
        assert method in ("initialize", "authenticate")
    send(id=req["id"], result={})
"#;
        std::fs::write(&fake_agy, script).unwrap();
        std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

        let deny = "reject_once";
        let once = "allow_once";
        for (permission, mode, expected) in [
            ("accept_edits", CanvasEdit, Some(("accept-edits", false, [deny; 4]))),
            ("full_access", CanvasEdit, Some(("default", true, ["allow_always"; 4]))),
            ("full_access", Ask { allow_execute: true }, Some(("default", false, [once, once, deny, deny]))),
            ("full_access", Ask { allow_execute: false }, Some(("default", false, [once, deny, deny, deny]))),
            ("default", CanvasEdit, None),
            ("plan", CanvasEdit, None),
        ] {
            sess.extra.insert("gemini_permission_mode".into(), json!(permission));
            let level = (permission != "accept_edits").then_some("low");
            let result = run_gemini_side_chat(
                &sess,
                &state,
                "Canvas comment",
                Some("gemini-4-argon"),
                level,
                mode,
                Arc::new(|_| {}),
                Arc::new(move |_, _| assert!(expected.is_some(), "copied in {permission}")),
                Arc::new(|_| {}),
                Some(GeminiRunOverrides {
                    program: Some(fake_agy.to_string_lossy().into_owned()),
                    hub_key: Some("nvapi-test".into()),
                    upstream_base: Some("http://127.0.0.1:9".into()),
                    isolate_app_data: Some(true),
                    home_dir: Some(home.clone()),
                    turn_timeout_secs: Some(5),
                    ..Default::default()
                }),
            )
            .await;
            let Some((acp_mode, skip, choices)) = expected else {
                assert_eq!(result.unwrap_err().0, StatusCode::CONFLICT);
                continue;
            };
            let report: serde_json::Value = serde_json::from_str(&result.unwrap().answer).unwrap();
            assert_eq!(report["mode"], acp_mode, "{permission} {mode:?}");
            assert_eq!(report["skip"], skip);
            assert_eq!(report["choices"], json!(choices));
            assert_eq!(report["model"], "gemini-4-argon");
            assert_eq!(report["thought_level"], json!(level));
            assert_eq!(report["cwd"], json!(work));
            let dirs = report["additionalDirectories"].as_array().unwrap();
            assert!(dirs.contains(&json!(canvas)) && dirs.contains(&json!(files)));
            assert_eq!(report["canvas"], json!(matches!(mode, CanvasEdit).then_some(&canvas)));
            let copy = report["sessionId"].as_str().unwrap();
            assert_ne!(copy, parent);
            assert!(!gemini_history::conversation_path(&home, copy).unwrap().exists());
            assert_eq!(std::fs::read(&parent_db).unwrap(), original);
        }
    }

    #[tokio::test]
    async fn gemini_side_chat_uses_long_default_timeout_and_returns_504_on_prompt_timeout() {
        assert_eq!(crate::side_chat::SIDE_CHAT_TIMEOUT_SECS, 3600);
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path().join("home");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let sess = gemini_side_chat_parent(&fake_home, &dir.path().join("work"));
        let fake_agy = dir.path().join("fake_agy_side.py");
        let script = r#"#!/usr/bin/env python3
import json, os, sys, time
hang = os.environ.get("FAKE_SIDE_HANG") == "1"
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method in ("initialize", "authenticate", "session/resume", "session/set_config_option", "session/set_mode"):
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {}}), flush=True)
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_read_1",
                    "title": "Read README",
                    "kind": "read",
                    "status": "in_progress",
                    "rawInput": {"Path": "README.md"},
                }
            }
        }), flush=True)
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_read_1",
                    "status": "completed",
                    "rawOutput": {"output": "ok", "exit_code": 0},
                }
            }
        }), flush=True)
        if hang:
            time.sleep(30)
            sys.exit(0)
        print(json.dumps({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Side answer ok."}}
            }
        }), flush=True)
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}}), flush=True)
"#;
        std::fs::write(&fake_agy, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_agy).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_agy, perms).unwrap();
        }

        let steps = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let steps_cb = Arc::clone(&steps);
        let on_step: Arc<dyn Fn(serde_json::Value) + Send + Sync> = Arc::new(move |s| {
            steps_cb.lock().push(s);
        });
        let noop_rec: Arc<dyn Fn(&str, &str) + Send + Sync> = Arc::new(|_, _| {});
        let noop_fgt: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});

        // 1) Normal answer with default timeout (None -> 0 -> 3600s, not 60s).
        let ok = run_gemini_side_chat(
            &sess,
            &state_dir,
            "Explain baseline",
            None,
            None,
            GeminiSideMode::Ask { allow_execute: true },
            Arc::clone(&on_step),
            Arc::clone(&noop_rec),
            Arc::clone(&noop_fgt),
            Some(GeminiRunOverrides {
                program: Some(fake_agy.to_string_lossy().to_string()),
                hub_key: Some("nvapi-test".into()),
                upstream_base: Some("http://127.0.0.1:9".into()),
                isolate_app_data: Some(false),
                home_dir: Some(fake_home.clone()),
                turn_timeout_secs: None,
                ..Default::default()
            }),
        )
        .await
        .expect("default side chat should succeed");
        assert_eq!(ok.answer, "Side answer ok.");
        assert!(steps.lock().len() >= 2);

        // 2) Explicit 1s timeout triggers promptly (never clamped to 60s) and returns HTTP 504.
        let fake_agy_hang = dir.path().join("fake_agy_hang.sh");
        std::fs::write(
            &fake_agy_hang,
            format!("#!/bin/sh\nFAKE_SIDE_HANG=1 exec {}\n", fake_agy.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&fake_agy_hang).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_agy_hang, perms).unwrap();
        }
        let started = Instant::now();
        let err = run_gemini_side_chat(
            &sess,
            &state_dir,
            "Hang please",
            None,
            None,
            GeminiSideMode::Ask { allow_execute: true },
            on_step,
            noop_rec,
            noop_fgt,
            Some(GeminiRunOverrides {
                program: Some(fake_agy_hang.to_string_lossy().to_string()),
                hub_key: Some("nvapi-test".into()),
                upstream_base: Some("http://127.0.0.1:9".into()),
                isolate_app_data: Some(false),
                home_dir: Some(fake_home),
                turn_timeout_secs: Some(1),
                ..Default::default()
            }),
        )
        .await
        .expect_err("hanging side chat must time out");
        assert_eq!(err.0, StatusCode::GATEWAY_TIMEOUT, "timeout must return 504, not 503");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "explicit 1s timeout must not be clamped to 60s (elapsed={:?})",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn fetch_hub_model_ids_marks_direct_unreachable_without_fallback_and_keeps_http_502_transient() {
        let _guard = DIRECT_STATE_TEST_LOCK.lock();
        mark_direct_reachable();
        // Bind and drop a listener to obtain a deterministically closed loopback port.
        let closed_port = {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            l.local_addr().unwrap().port()
        };
        let direct_only = GatewayRouteUpdate {
            direct_key: "nvapi-direct-only".into(),
            relay: None,
        };
        let err = fetch_hub_model_ids_with_base(&format!("http://127.0.0.1:{closed_port}"), &direct_only)
            .await
            .expect_err("unreachable direct-only route must fail");
        assert!(err.transient && err.unreachable);
        assert_eq!(err.message, "NVIDIA Inference Hub is unavailable.");
        assert!(direct_in_cooldown(), "direct-only connect failure must still enter cooldown");
        assert!(direct_last_unreachable(), "direct-only connect failure must mark direct unreachable");

        // HTTP 502 from a reachable direct upstream falls back to relay without marking direct unreachable.
        mark_direct_reachable();
        let direct_502_app = Router::new().route(
            "/v1/models",
            get(|| async { (StatusCode::BAD_GATEWAY, r#"{"error":{"message":"bad gateway"}}"#) }),
        );
        let l_direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_port = l_direct.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(l_direct, direct_502_app).await; });

        let relay_ok_app = Router::new().route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    r#"{"data":[{"id":"gcp/google/gemini-4-neon-preview"}]}"#,
                )
            }),
        );
        let l_relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = l_relay.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(l_relay, relay_ok_app).await; });

        let both = GatewayRouteUpdate {
            direct_key: "nvapi-direct-502".into(),
            relay: Some((format!("http://127.0.0.1:{relay_port}"), "relay-tok".into())),
        };
        let ids = fetch_hub_model_ids_with_base(&format!("http://127.0.0.1:{direct_port}"), &both)
            .await
            .expect("relay fallback should recover from direct HTTP 502");
        assert_eq!(ids, vec!["gcp/google/gemini-4-neon-preview".to_string()]);
        assert!(!direct_in_cooldown(), "HTTP 502 from reachable direct host must not set unreachable cooldown");
        assert!(!direct_last_unreachable(), "HTTP 502 from reachable direct host must not mark direct unreachable");

        // HTTP 429 is transient (preserves ready catalog) but does not fall back to relay; 401/403 are definitive.
        let status_code = Arc::new(std::sync::atomic::AtomicU16::new(429));
        let status_c = status_code.clone();
        let status_app = Router::new().route(
            "/v1/models",
            get(move || {
                let code = status_c.load(Ordering::Acquire);
                async move {
                    (
                        StatusCode::from_u16(code).unwrap(),
                        r#"{"error":{"type":"gateway_error"}}"#,
                    )
                }
            }),
        );
        let l_stat = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stat_port = l_stat.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(l_stat, status_app).await; });

        let e429 = fetch_hub_model_ids_with_base(&format!("http://127.0.0.1:{stat_port}"), &both)
            .await
            .expect_err("429 should propagate without falling back to relay");
        assert_eq!(e429.status, 429);
        assert!(e429.transient);

        status_code.store(403, Ordering::Release);
        let e403 = fetch_hub_model_ids_with_base(&format!("http://127.0.0.1:{stat_port}"), &both)
            .await
            .expect_err("403 should propagate as definitive");
        assert_eq!(e403.status, 403);
        assert!(!e403.transient);

        mark_direct_reachable();
    }

    #[test]
    fn projector_suppresses_transient_warning_banners_while_keeping_retry_signal_and_permanent_errors() {
        // 1) Pure transient 502 banner (split across chunks) between two reasoning blocks emits
        // zero assistant_text events while still populating attempt_text_acc for auto-retry.
        let mut proj = AcpTurnProjector::new("r_502".into(), Vec::new(), 0);
        let mut emitted_text_events = Vec::new();
        for chunk in [
            "\n⚠",
            " agent executor error: generating and executing: ",
            "Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []",
        ] {
            let evs = proj
                .handle_update(
                    &serde_json::json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": chunk }
                    }),
                    10,
                )
                .unwrap();
            emitted_text_events.extend(evs.into_iter().filter(|e| e.event_type == "assistant_text"));
        }
        // Next thought chunk flushes the text block.
        let thought_evs = proj
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_thought_chunk",
                    "content": { "type": "text", "text": "Retrying step" }
                }),
                11,
            )
            .unwrap();
        emitted_text_events.extend(thought_evs.into_iter().filter(|e| e.event_type == "assistant_text"));
        assert!(emitted_text_events.is_empty(), "transient 502 must not emit assistant_text");
        assert!(proj.parts.is_empty(), "transient 502 must not pollute parts");
        assert_eq!(
            gemini_transient_error_label(&proj.attempt_text_acc, true),
            Some("NVIDIA Inference Hub unavailability (HTTP 502)"),
            "attempt_text_acc must keep the raw banner so retry logic still triggers"
        );

        // 2) Progress text followed by transient 502 banner keeps only the progress text.
        let mut proj2 = AcpTurnProjector::new("r_mix".into(), Vec::new(), 0);
        let mut out2 = Vec::new();
        for chunk in [
            "Waiting for benchmark.\n",
            "\n⚠ agent executor error: generating and executing: Error 502, Message: NVIDIA Inference Hub is unavailable., Status: , Details: []",
        ] {
            out2.extend(
                proj2
                    .handle_update(
                        &serde_json::json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": chunk }
                        }),
                        20,
                    )
                    .unwrap(),
            );
        }
        out2.extend(proj2.flush(false));
        let text2: String = out2.into_iter().filter_map(|e| e.text).collect();
        assert_eq!(text2, "Waiting for benchmark.");
        assert_eq!(
            gemini_transient_error_label(&proj2.attempt_text_acc, true),
            Some("NVIDIA Inference Hub unavailability (HTTP 502)")
        );

        // 3) Mid-block transient banner between two normal lines preserves newline separation.
        let mut proj3 = AcpTurnProjector::new("r_mid".into(), Vec::new(), 0);
        let mut out3 = proj3
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "First line\n⚠ There was a network issue connecting to the server, please try again.\nSecond line"
                    }
                }),
                30,
            )
            .unwrap();
        out3.extend(proj3.flush(false));
        let text3: String = out3.into_iter().filter_map(|e| e.text).collect();
        assert_eq!(text3, "First line\nSecond line");

        // 4) Permanent Error 400 and ordinary `⚠` prose STILL emit normally.
        let mut proj4 = AcpTurnProjector::new("r_perm".into(), Vec::new(), 0);
        let mut out4 = proj4
            .handle_update(
                &serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": {
                        "type": "text",
                        "text": "⚠ Note: check CI.\n⚠ agent executor error: generating and executing: Error 400, Message: NVIDIA Inference Hub rejected the Gemini request."
                    }
                }),
                40,
            )
            .unwrap();
        out4.extend(proj4.flush(false));
        let text4: String = out4.into_iter().filter_map(|e| e.text).collect();
        assert_eq!(
            text4,
            "⚠ Note: check CI.\n⚠ agent executor error: generating and executing: Error 400, Message: NVIDIA Inference Hub rejected the Gemini request."
        );
    }
}
