//! Original NVIDIA Inference Hub loopback gateway + Antigravity CLI (`agy acp`)
//! JSON-RPC 2.0 driver, matching `server/gemini_gateway.py`, `server/gemini_agent_client.py`,
//! `server/gemini_history.py`, and `server/agent_server.py::run_gemini`.

use crate::providers::{
    existing_resume_id, gemini_retry_waits, gemini_transient_error_label,
    gemini_turn_timeout_seconds, resolve_permission_mode, resolve_provider_binary,
    strip_gemini_warning_banner_line, GEMINI_PROVIDER_RETRY_PROMPT,
};
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, Session};
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures_util::TryStreamExt;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

pub const DEFAULT_UPSTREAM_HUB: &str = "https://inference-api.nvidia.com";
pub const HUB_MODEL_PREFIX: &str = "gcp/google/";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-4-neon";
pub const DEFAULT_GEMINI_EFFORT: &str = "xhigh";
const ARGON_MODEL: &str = "gcp/google/gemini-4-argon";
const EFFORT_HEADER: &str = "x-agentsdock-gemini-effort";
const MAX_GATEWAY_BODY_BYTES: usize = 16 * 1024 * 1024;
const GATEWAY_RETRY_WAITS_MS: [u64; 3] = [500, 1500, 3000];
const NETWORK_RETRY_WAITS_MS: [u64; 2] = [250, 750];
const MODELS_RETRY_WAITS_MS: [u64; 2] = [500, 1500];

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
    if let Ok(dir) = std::env::var("AGENTSDOCK_CONFIG_DIR") {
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
/// `<config_dir>/gemini-inference-key` (enforcing private permissions & non-symlink checks).
pub fn load_hub_credential_from(config_dir: Option<&Path>) -> Result<String, &'static str> {
    if let Ok(env_key) = std::env::var("AGENTSDOCK_GEMINI_INFERENCE_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            if is_valid_credential(trimmed) {
                return Ok(trimmed.to_string());
            }
            return Err("NVIDIA Inference Hub requires a valid Hub credential.");
        }
    }
    let dir = match config_dir {
        Some(d) => d.to_path_buf(),
        None => default_config_dir()
            .ok_or("NVIDIA Inference Hub requires a valid Hub credential.")?,
    };
    let path = dir.join("gemini-inference-key");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("NVIDIA Inference Hub credential (gemini-inference-key) is not configured.");
        }
        Err(_) => return Err("NVIDIA Inference Hub requires a valid Hub credential."),
    };
    if !meta.file_type().is_file() {
        return Err("NVIDIA Inference Hub requires a valid Hub credential.");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o077) != 0 {
            return Err("NVIDIA Inference Hub key file permissions must not be group/world readable.");
        }
        if let Some(home_meta) = home_dir().and_then(|h| std::fs::metadata(h).ok()) {
            if meta.uid() != home_meta.uid() {
                return Err("NVIDIA Inference Hub key file owner does not match current user.");
            }
        }
    }
    if meta.len() > 16385 {
        return Err("NVIDIA Inference Hub requires a valid Hub credential.");
    }
    let raw = std::fs::read(&path)
        .map_err(|_| "NVIDIA Inference Hub requires a valid Hub credential.")?;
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

struct GatewayState {
    token: String,
    hub_key: String,
    upstream_base: String,
    client: reqwest::Client,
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

    async fn fetch_models(&self) -> Result<Vec<String>, (u16, bool)> {
        let url = format!("{}/v1/models", self.upstream_base.trim_end_matches('/'));
        for attempt in 0..=MODELS_RETRY_WAITS_MS.len() {
            if self.revoked.load(Ordering::Acquire) {
                return Err((502, false));
            }
            let resp = self
                .client
                .get(&url)
                .header(header::AUTHORIZATION, format!("Bearer {}", self.hub_key))
                .timeout(Duration::from_secs(10))
                .send()
                .await;
            match resp {
                Ok(r) => {
                    let status = r.status().as_u16();
                    if status == 200 {
                        let body = r.json::<serde_json::Value>().await.map_err(|_| (502, false))?;
                        let rows = body
                            .get("data")
                            .and_then(|v| v.as_array())
                            .ok_or((502, false))?;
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
                        tokio::time::sleep(Duration::from_millis(MODELS_RETRY_WAITS_MS[attempt]))
                            .await;
                        continue;
                    }
                    return Err((status, budget));
                }
                Err(_) => {
                    if attempt < MODELS_RETRY_WAITS_MS.len() {
                        tokio::time::sleep(Duration::from_millis(MODELS_RETRY_WAITS_MS[attempt]))
                            .await;
                        continue;
                    }
                    return Err((502, false));
                }
            }
        }
        Err((502, false))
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

    let resolved_model = if raw_model.starts_with(HUB_MODEL_PREFIX) {
        raw_model.to_string()
    } else {
        let cached = state.offered.lock().clone();
        let offered = if cached.is_empty() {
            match state.fetch_models().await {
                Ok(ids) => {
                    *state.offered.lock() = ids.clone();
                    ids
                }
                Err((status, budget)) => {
                    return json_error_response(
                        status,
                        if budget { "budget_exceeded" } else { "gateway_error" },
                        gateway_error_message(status, budget),
                    );
                }
            }
        } else {
            cached
        };
        resolve_hub_model(raw_model, &offered)
    };

    let upstream_url = format!(
        "{}/v1beta/models/{}:{}{}",
        state.upstream_base.trim_end_matches('/'),
        resolved_model,
        method,
        query_suffix
    );

    let mut http_retries = 0usize;
    let mut network_retries = 0usize;
    loop {
        if state.revoked.load(Ordering::Acquire) {
            return json_error_response(403, "gateway_error", "Invalid Gemini gateway session.");
        }
        let resp = state
            .client
            .post(&upstream_url)
            .header(header::AUTHORIZATION, format!("Bearer {}", state.hub_key))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "text/event-stream, application/json")
            .body(payload.clone())
            .send()
            .await;

        match resp {
            Ok(r) => {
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
                    let stream = r
                        .bytes_stream()
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()));
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, ct)],
                        Body::from_stream(stream),
                    )
                        .into_response();
                }
                let budget = if (400..500).contains(&status) {
                    detect_budget_exceeded(r).await
                } else {
                    false
                };
                if is_transient_http_status(status) && http_retries < GATEWAY_RETRY_WAITS_MS.len() {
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
            Err(_) => {
                if network_retries < NETWORK_RETRY_WAITS_MS.len() {
                    let wait = NETWORK_RETRY_WAITS_MS[network_retries];
                    network_retries += 1;
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    continue;
                }
                return json_error_response(502, "gateway_error", gateway_error_message(502, false));
            }
        }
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
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(240))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let state = Arc::new(GatewayState {
            token: token.clone(),
            hub_key,
            upstream_base,
            client,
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
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(conn) = rusqlite::Connection::open(source) {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    let tmp = target.with_file_name(format!(
        ".{}.{}.tmp",
        target.file_name().and_then(|n| n.to_str()).unwrap_or("conv"),
        Uuid::new_v4().simple()
    ));
    std::fs::copy(source, &tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, target)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = PathBuf::from(format!("{}{}", target.display(), suffix));
        let _ = std::fs::remove_file(sidecar);
    }
    Ok(())
}

fn prepare_isolated_app_data(
    home: &Path,
    rel_app_data: &str,
    resume_id: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let canonical = canonical_gemini_store(home);
    let app_dir = home.join(".gemini").join(rel_app_data);
    std::fs::create_dir_all(&app_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&app_dir, std::fs::Permissions::from_mode(0o700));
    }
    clear_revival_state(&app_dir);
    for name in ISOLATED_SHARED_ENTRIES {
        let src = canonical.join(name);
        let dst = app_dir.join(name);
        if src.exists() && std::fs::symlink_metadata(&dst).is_err() {
            #[cfg(unix)]
            {
                let _ = std::os::unix::fs::symlink(&src, &dst);
            }
        }
    }
    let conv_dir = app_dir.join("conversations");
    if let Ok(meta) = std::fs::symlink_metadata(&conv_dir) {
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&conv_dir);
        }
    }
    std::fs::create_dir_all(&conv_dir)?;
    if let Ok(rd) = std::fs::read_dir(&conv_dir) {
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
                let _ = checkpoint_and_copy_sqlite(&src, &conv_dir.join(format!("{rid}.db")));
            }
        }
    }
    Ok(app_dir)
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

fn supports_isolated_app_data(executable: &str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&v) = cache.lock().get(executable) {
        return v;
    }
    let ok = std::process::Command::new(executable)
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
        .unwrap_or(false);
    cache.lock().insert(executable.to_string(), ok);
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

fn sanitize_path_segment(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn strip_goal_markers(text: &str) -> String {
    text.replace("<!-- GOAL_COMPLETE -->", "")
        .replace("<!-- GOAL_CANCELLED -->", "")
}

fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[redacted]")
}

struct AcpTurnProjector {
    run_id: String,
    secret: String,
    block: usize,
    text_open: bool,
    thought_id: Option<String>,
    thought_buf: String,
    calls: HashMap<String, serde_json::Value>,
    seen: HashSet<String>,
    attempt_text_acc: String,
    attempt_tool_finished: bool,
}

impl AcpTurnProjector {
    fn new(run_id: String, secret: String) -> Self {
        Self {
            run_id,
            secret,
            block: 0,
            text_open: false,
            thought_id: None,
            thought_buf: String::new(),
            calls: HashMap::new(),
            seen: HashSet::new(),
            attempt_text_acc: String::new(),
            attempt_tool_finished: false,
        }
    }

    fn flush(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        self.text_open = false;
        if let Some(tid) = self.thought_id.take() {
            let cleaned = redact_secret(&self.thought_buf, &self.secret);
            self.thought_buf.clear();
            if !cleaned.trim().is_empty() {
                let mut ev = Event {
                    event_type: "reasoning_summary".into(),
                    run_id: Some(self.run_id.clone()),
                    backend: Some(Backend::Gemini),
                    phase: Some("summary".into()),
                    text: Some(cleaned),
                    ..Default::default()
                };
                ev.extra.insert("item_id".into(), serde_json::json!(tid));
                out.push(ev);
            }
        }
        out
    }

    fn handle_update(&mut self, update: &serde_json::Value) -> Vec<Event> {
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
                    return Vec::new();
                }
                let mut out = if self.thought_id.is_some() {
                    Vec::new()
                } else {
                    self.flush()
                };
                if self.thought_id.is_none() {
                    self.block += 1;
                    self.thought_id = Some(format!("gemini-thought-{}", self.block));
                }
                self.thought_buf.push_str(text);
                // Keep live thinking updates non-empty once buffered at flush boundaries
                out.shrink_to_fit();
                out
            }
            "agent_message_chunk" => {
                let content = update.get("content");
                let text = content
                    .filter(|c| c.get("type").and_then(|v| v.as_str()) == Some("text"))
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                let mut out = if self.text_open {
                    Vec::new()
                } else {
                    self.flush()
                };
                if !self.text_open {
                    self.block += 1;
                    self.text_open = true;
                }
                let clean = redact_secret(&strip_goal_markers(text), &self.secret);
                if !clean.is_empty() {
                    if !self.attempt_text_acc.is_empty()
                        && !self.attempt_text_acc.ends_with('\n')
                        && clean.trim_start().starts_with('⚠')
                    {
                        self.attempt_text_acc.push('\n');
                    }
                    self.attempt_text_acc.push_str(&clean);
                    let mut ev = Event {
                        event_type: "assistant_text".into(),
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Gemini),
                        text: Some(clean),
                        ..Default::default()
                    };
                    ev.extra.insert("delta".into(), serde_json::json!(true));
                    ev.extra.insert(
                        "item_id".into(),
                        serde_json::json!(format!("gemini-text-{}", self.block)),
                    );
                    out.push(ev);
                }
                out
            }
            "tool_call" | "tool_call_update" => {
                let Some(call_id) = update
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty() && s.len() <= 256)
                else {
                    return Vec::new();
                };
                let mut out = self.flush();
                let redacted_str = redact_secret(&update.to_string(), &self.secret);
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
                    self.calls.insert(call_id.to_string(), tool.clone());
                    let mut ev = Event {
                        event_type: "tool_started".into(),
                        run_id: Some(self.run_id.clone()),
                        backend: Some(Backend::Gemini),
                        tool_name: Some(name),
                        tool_input: Some(raw_input),
                        ..Default::default()
                    };
                    ev.extra.insert("tool_id".into(), serde_json::json!(call_id));
                    ev.extra.insert("tool".into(), tool);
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
                        let exit_code = raw_out
                            .and_then(|v| v.get("exit_code"))
                            .and_then(|v| v.as_i64())
                            .unwrap_or(if status == "failed" { 1 } else { 0 });
                        let truncated: String = output_str.chars().take(12000).collect();
                        let mut ev = Event {
                            event_type: "tool_finished".into(),
                            run_id: Some(self.run_id.clone()),
                            backend: Some(Backend::Gemini),
                            tool_name: tool
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(ToString::to_string),
                            output: Some(truncated),
                            ..Default::default()
                        };
                        ev.extra.insert("tool_id".into(), serde_json::json!(call_id));
                        ev.extra.insert("tool".into(), tool);
                        ev.extra.insert("exit_code".into(), serde_json::json!(exit_code));
                        out.push(ev);
                    }
                }
                out
            }
            _ => Vec::new(),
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

fn map_public_acp_failure(raw: &str) -> String {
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
    ] {
        if raw.contains(known) {
            return known.to_string();
        }
    }
    raw.to_string()
}

pub struct GeminiRunOverrides {
    pub program: Option<String>,
    pub hub_key: Option<String>,
    pub upstream_base: Option<String>,
    pub retry_waits: Option<Vec<Duration>>,
    pub isolate_app_data: Option<bool>,
}

/// Run one Antigravity (`Backend::Gemini`) turn through the NVIDIA Inference Hub loopback gateway
/// and `agy acp` JSON-RPC 2.0 protocol (`initialize` -> `authenticate: gemini-api-key` ->
/// `session/new|resume` -> `session/set_config_option` -> `session/set_mode` -> `session/prompt`),
/// with bounded-backoff auto-recovery on transient provider/gateway errors and warning banners.
pub async fn run_gemini_acp_turn(
    store: Arc<ServerStore>,
    sess: Session,
    run_id: String,
    prompt: String,
    mut cancel_rx: oneshot::Receiver<()>,
    overrides: Option<GeminiRunOverrides>,
) {
    let session_id = sess.id.clone();
    let program_override = overrides.as_ref().and_then(|o| o.program.clone());
    let hub_key_override = overrides.as_ref().and_then(|o| o.hub_key.clone());
    let upstream_base = overrides
        .as_ref()
        .and_then(|o| o.upstream_base.clone())
        .unwrap_or_else(|| DEFAULT_UPSTREAM_HUB.to_string());
    let retry_waits = overrides
        .as_ref()
        .and_then(|o| o.retry_waits.clone())
        .unwrap_or_else(gemini_retry_waits);
    let isolate_override = overrides.as_ref().and_then(|o| o.isolate_app_data);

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

    let cwd = sess
        .cwd
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp")));

    let perm_mode = resolve_permission_mode(&sess);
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

    let timeout_secs = gemini_turn_timeout_seconds();
    let deadline = (timeout_secs > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_secs(timeout_secs));
    let isolate = isolate_override.unwrap_or_else(|| supports_isolated_app_data(&executable));
    let home = home_dir();
    let rel_app_data = format!(
        "antigravity-cli/.agentsdock-sessions/{}",
        sanitize_path_segment(&session_id)
    );

    let mut current_resume: Option<String> = existing_resume_id(&sess).filter(|id| {
        if !is_valid_uuid_session_id(id) {
            return false;
        }
        if isolate_override == Some(false) {
            return true;
        }
        home.as_deref()
            .and_then(|h| conversation_db_path(h, id))
            .map(|p| p.is_file())
            .unwrap_or(false)
    });

    let mut attempt_prompt = prompt;
    let mut consecutive_retries = 0usize;
    let mut all_clean_parts: Vec<String> = Vec::new();
    let mut stopped = false;

    loop {
        let hub_key = match hub_key_override.clone() {
            Some(k) => k,
            None => match load_hub_credential_from(None) {
                Ok(k) => k,
                Err(msg) => {
                    emit_terminal_error(&store, &session_id, &run_id, msg);
                    store.finish_active_run(&session_id, &run_id);
                    return;
                }
            },
        };

        let mut gateway = match GeminiGateway::start(hub_key, upstream_base.clone()).await {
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
        };

        let mut isolated_app_dir: Option<PathBuf> = None;
        let mut args = vec!["acp".to_string(), "--disable-telemetry".to_string()];
        if perm_mode == "full_access" {
            args.push("--dangerously-skip-permissions".to_string());
        }
        if isolate {
            if let Some(ref h) = home {
                match prepare_isolated_app_data(h, &rel_app_data, current_resume.as_deref()) {
                    Ok(dir) => {
                        args.push("--gemini-dir".to_string());
                        args.push(h.join(".gemini").to_string_lossy().to_string());
                        args.push("--app-data-dir".to_string());
                        args.push(rel_app_data.clone());
                        isolated_app_dir = Some(dir);
                    }
                    Err(e) => {
                        tracing::warn!("Could not prepare isolated Antigravity app-data dir: {e}");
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
            .kill_on_drop(true)
            .env("GEMINI_API_KEY", &gateway.token)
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
            let mut acc = String::new();
            if let Some(se) = stderr {
                let mut rdr = BufReader::new(se).lines();
                while let Ok(Some(line)) = rdr.next_line().await {
                    if acc.len() < 8192 {
                        if !acc.is_empty() {
                            acc.push('\n');
                        }
                        acc.push_str(&line);
                    }
                }
            }
            acc
        });

        let mut projector = AcpTurnProjector::new(run_id.clone(), gateway.token.clone());
        let mut next_rpc_id: u64 = 0;
        let mut native_id = current_resume.clone();
        let mut attempt_error: Option<String> = None;

        if let (Some(mut child_in), Some(child_out)) = (stdin.take(), stdout) {
            let mut lines = BufReader::new(child_out).lines();

            // Helper macro for one JSON-RPC request/response roundtrip while handling live
            // `session/update` notifications, incoming permission requests, stop cancel, and timeouts.
            async fn rpc_call(
                child_in: &mut tokio::process::ChildStdin,
                lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
                next_rpc_id: &mut u64,
                method: &str,
                params: serde_json::Value,
                timeout: Option<Duration>,
                cancel_rx: &mut oneshot::Receiver<()>,
                native_id: Option<&str>,
                projector: &mut AcpTurnProjector,
                store: &Arc<ServerStore>,
                session_id: &str,
                stopped: &mut bool,
            ) -> Result<serde_json::Value, String> {
                *next_rpc_id += 1;
                let req_id = *next_rpc_id;
                let msg = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": params,
                });
                let encoded = format!("{msg}\n");
                child_in
                    .write_all(encoded.as_bytes())
                    .await
                    .map_err(|e| format!("Failed to write ACP request {method}: {e}"))?;
                child_in
                    .flush()
                    .await
                    .map_err(|e| format!("Failed to flush ACP request {method}: {e}"))?;

                let step_deadline = timeout.map(|d| tokio::time::Instant::now() + d);
                loop {
                    let remaining = step_deadline
                        .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                    if matches!(remaining, Some(r) if r.is_zero()) {
                        return Err(format!("Antigravity CLI timed out during {method}."));
                    }
                    tokio::select! {
                        biased;
                        _ = &mut *cancel_rx => {
                            *stopped = true;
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
                            match remaining {
                                Some(d) => tokio::time::sleep(d).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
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
                                        if val.get("id").and_then(|v| v.as_u64()) == Some(req_id) {
                                            if let Some(err) = val.get("error") {
                                                let msg = err
                                                    .get("message")
                                                    .and_then(|v| v.as_str())
                                                    .unwrap_or("Antigravity CLI rejected the request.");
                                                return Err(msg.to_string());
                                            }
                                            return Ok(val.get("result").cloned().unwrap_or_else(|| serde_json::json!({})));
                                        }
                                    } else if let Some(in_id) = val.get("id") {
                                        let in_method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
                                        let in_params = val.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
                                        let reply = if in_method == "session/request_permission" {
                                            build_decline_permission_reply(&in_params)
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
                                        let params = val.get("params").unwrap_or(&serde_json::Value::Null);
                                        let sid_matches = match (native_id, params.get("sessionId").and_then(|v| v.as_str())) {
                                            (Some(expected), Some(actual)) => expected == actual,
                                            _ => false,
                                        };
                                        if sid_matches {
                                            if let Some(upd) = params.get("update") {
                                                for ev in projector.handle_update(upd) {
                                                    let _ = store.append_event(session_id, ev, 4096);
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

            let step_result: Result<(), String> = async {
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
                            "terminal": false
                        }
                    }),
                    Some(Duration::from_secs(60)),
                    &mut cancel_rx,
                    None,
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                )
                .await?;

                // 2. authenticate with loopback NVIDIA Inference Hub gateway token (NEVER Google OAuth!)
                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "authenticate",
                    serde_json::json!({ "methodId": "gemini-api-key" }),
                    Some(Duration::from_secs(60)),
                    &mut cancel_rx,
                    None,
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                )
                .await?;

                // 3. session/resume or session/new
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
                            "mcpServers": [],
                            "additionalDirectories": [],
                        }),
                        Some(Duration::from_secs(60)),
                        &mut cancel_rx,
                        Some(rid.as_str()),
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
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
                            "mcpServers": [],
                            "additionalDirectories": [],
                        }),
                        Some(Duration::from_secs(60)),
                        &mut cancel_rx,
                        None,
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
                    )
                    .await?;
                    let sid = created
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "Antigravity CLI returned an invalid conversation id.".to_string())?
                        .to_string();
                    sid
                };
                native_id = Some(open_id.clone());
                current_resume = Some(open_id.clone());
                let _ = store.record_provider_session_id(&session_id, Backend::Gemini, &open_id);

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
                    &mut cancel_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                )
                .await?;

                if !active_effort.is_empty() {
                    let _ = rpc_call(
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
                        &mut cancel_rx,
                        Some(open_id.as_str()),
                        &mut projector,
                        &store,
                        &session_id,
                        &mut stopped,
                    )
                    .await;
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
                    &mut cancel_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                )
                .await?;

                // 5. session/prompt
                let prompt_timeout = deadline
                    .map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
                rpc_call(
                    &mut child_in,
                    &mut lines,
                    &mut next_rpc_id,
                    "session/prompt",
                    serde_json::json!({
                        "sessionId": open_id,
                        "prompt": [{ "type": "text", "text": attempt_prompt }],
                    }),
                    prompt_timeout,
                    &mut cancel_rx,
                    Some(open_id.as_str()),
                    &mut projector,
                    &store,
                    &session_id,
                    &mut stopped,
                )
                .await?;

                Ok(())
            }
            .await;

            if let Err(err) = step_result {
                attempt_error = Some(err);
            }

            // Flush any buffered thought block and close stdin so `agy acp` persists its SQLite DB cleanly.
            for ev in projector.flush() {
                let _ = store.append_event(&session_id, ev, 4096);
            }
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
            Ok(Ok(s)) => redact_secret(&s, &gateway.token),
            _ => String::new(),
        };
        gateway.revoke();

        if let (Some(ref h), Some(ref app_dir), Some(ref nid)) = (&home, &isolated_app_dir, &native_id)
        {
            sync_conversation_back(h, app_dir, nid);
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
        let retry_reason = gemini_transient_error_label(&projector.attempt_text_acc, true)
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
            });

        if let Some(label) = retry_reason {
            if projector.attempt_tool_finished || !attempt_clean.is_empty() {
                consecutive_retries = 0;
            }
            if consecutive_retries < retry_waits.len() {
                let wait = retry_waits[consecutive_retries];
                consecutive_retries += 1;
                let _ = store.append_event(
                    &session_id,
                    Event {
                        event_type: "reasoning_summary".into(),
                        run_id: Some(run_id.clone()),
                        backend: Some(Backend::Gemini),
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
                    _ = &mut cancel_rx => {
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
                    _ = tokio::time::sleep(wait) => {}
                }
                if native_id.is_some() {
                    attempt_prompt = GEMINI_PROVIDER_RETRY_PROMPT.to_string();
                }
                continue;
            }
        }

        if let Some(err_raw) = attempt_error {
            let public_msg = map_public_acp_failure(&err_raw);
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

        let final_text = if all_clean_parts.is_empty() {
            None
        } else {
            Some(all_clean_parts.join("\n"))
        };
        let _ = store.append_event(
            &session_id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some(run_id.clone()),
                backend: Some(Backend::Gemini),
                result_text: final_text,
                ..Default::default()
            },
            4096,
        );
        store.finish_active_run(&session_id, &run_id);
        return;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn gateway_enforces_auth_rewrites_hub_model_and_retries_transient_503() {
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
                "/v1beta/models/*rest",
                post(move |AxumPath(rest): AxumPath<String>, headers: HeaderMap| {
                    let att = att_clone.clone();
                    let paths = paths_clone.clone();
                    let auth = auth_clone.clone();
                    async move {
                        paths.lock().push(rest);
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
            "gcp/google/gemini-3.1-flash-lite:streamGenerateContent"
        );
        assert!(seen_auth
            .lock()
            .iter()
            .all(|a| a == "Bearer nvapi-test-secret-key"));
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
        let trace = std::fs::read_to_string(&trace_file).unwrap();
        assert!(trace.contains(r#""method": "authenticate""#));
        assert!(trace.contains(r#""methodId": "gemini-api-key""#));
        assert!(trace.contains(r#""method": "session/new""#));
        assert!(trace.contains(r#""method": "session/resume""#));
        assert!(trace.contains(r#""text": "go on""#));
        assert!(trace.contains("http://127.0.0.1:"));
    }
}
