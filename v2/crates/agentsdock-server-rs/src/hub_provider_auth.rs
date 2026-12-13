//! On-demand hub provider authentication client matching `server/hub_provider_auth.py`
//! and `server/agent_server.py`'s remote `HUB_PROVIDER_INSTALL` behavior.
//!
//! When `AGENTSDOCK_HUB_PROVIDER_AUTH=1`, a remote Rust server requests short-lived
//! provider credentials (Codex, Cursor, Gemini/Antigravity) from the local Unix socket
//! served over SSH by the Hub (`hub_provider_auth.py`), rather than requiring separate
//! logins on every remote machine.

use crate::gemini_acp::GatewayRouteUpdate;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const LIMIT: usize = 65536;
pub const FAILURE: &str =
    "Hub provider login is unavailable. Check the hub login and its SSH connection.";
pub const HUB_PROVIDER_AUTH_ACTION: &str =
    "Reconnect the hub or sign in on the hub, then click Recheck CLIs.";
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CACHED_REQUEST_TIMEOUT: Duration = Duration::from_secs(4);
const CURSOR_EXPIRY_MARGIN_SECS: f64 = 90.0;
const CURSOR_FAST_PATH_MARGIN_SECS: f64 = 300.0;

pub const CODEX_CONFIG: &[(&str, &str)] = &[
    ("cli_auth_credentials_store", "ephemeral"),
    ("model_provider", "openai"),
    ("chatgpt_base_url", "https://chatgpt.com/backend-api/"),
    ("openai_base_url", "https://chatgpt.com/backend-api/codex"),
];

pub const CODEX_HUB_SCRUB_ENV_KEYS: &[&str] = &[
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_AUTH_TOKEN",
    "OPENAI_API_BASE",
    "OPENAI_BASE_URL",
    "CODEX_APP_SERVER_CHATGPT_BASE_URL",
    "CODEX_AUTHAPI_BASE_URL",
    "CODEX_CLOUD_TASKS_BASE_URL",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "CODEX_REVOKE_TOKEN_URL_OVERRIDE",
];

pub const CURSOR_HUB_SCRUB_ENV_KEYS: &[&str] = &[
    "CURSOR_API_KEY",
    "CURSOR_API_ENDPOINT",
    "CURSOR_API_BASE_URL",
    "CURSOR_BACKEND_URL",
    "CURSOR_WEBSITE_URL",
    "CURSOR_AGENT_CLI_AUTHLESS_MODE",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubAuthError {
    /// The hub provider-auth relay socket could not be reached or did not reply.
    Transport(String),
    /// The hub denied the grant, returned an invalid payload, or local socket permissions failed.
    Login(String),
}

impl std::fmt::Display for HubAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(m) | Self::Login(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for HubAuthError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexHubGrant {
    pub access_token: String,
    pub chatgpt_account_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorHubGrant {
    pub access_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiHubGrant {
    pub access_token: String,
    pub port: u16,
    pub supports_antigravity: bool,
    pub direct_key: String,
}

#[derive(Debug, Clone)]
struct CachedGeminiGrant {
    direct_key: String,
    port: u16,
    access_token: String,
    supports_antigravity: bool,
    socket_sig: Option<(u64, i128)>,
}

// In-memory-only fallbacks when the hub SSH auth relay is temporarily unreachable or congested.
// Never persisted to disk; cleared immediately if a reachable hub denies a grant.
static CODEX_GRANT_CACHE: LazyLock<Mutex<HashMap<PathBuf, (CodexHubGrant, String, f64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CURSOR_TOKEN_CACHE: LazyLock<Mutex<HashMap<PathBuf, (String, f64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GEMINI_GRANT_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedGeminiGrant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
// Cache resolved install paths so /api/health's socket_signature checks only stat /tmp
// instead of calling canonicalize() on shared filesystems (Lustre/NFS) on every probe.
static CANONICAL_INSTALL_CACHE: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn clear_caches() {
    CODEX_GRANT_CACHE.lock().clear();
    CURSOR_TOKEN_CACHE.lock().clear();
    GEMINI_GRANT_CACHE.lock().clear();
    CANONICAL_INSTALL_CACHE.lock().clear();
}

/// Returns the managed installation directory when this server delegates provider
/// login to its Hub (`AGENTSDOCK_HUB_PROVIDER_AUTH=1`).
pub fn hub_provider_install() -> Option<PathBuf> {
    if std::env::var("AGENTSDOCK_HUB_PROVIDER_AUTH")
        .ok()
        .as_deref()
        .map(str::trim)
        != Some("1")
    {
        return None;
    }
    crate::config::config_env_file()
        .parent()
        .map(Path::to_path_buf)
}

pub fn codex_config_args() -> Vec<String> {
    let mut args = Vec::with_capacity(CODEX_CONFIG.len() * 2);
    for (k, v) in CODEX_CONFIG {
        args.push("-c".to_string());
        args.push(format!(
            "{k}={}",
            serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""))
        ));
    }
    args
}

pub fn codex_config_json() -> Map<String, Value> {
    let mut map = Map::new();
    for (k, v) in CODEX_CONFIG {
        map.insert((*k).to_string(), json!(v));
    }
    map
}

fn unix_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn decode_b64url(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u32;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => continue,
            _ => return None,
        };
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

pub fn jwt_claims(token: &str) -> Result<Value, HubAuthError> {
    let mut parts = token.split('.');
    let _header = parts.next();
    let payload_b64 = parts
        .next()
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    let raw = decode_b64url(payload_b64).ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    let val: Value =
        serde_json::from_slice(&raw).map_err(|_| HubAuthError::Login(FAILURE.into()))?;
    if !val.is_object() {
        return Err(HubAuthError::Login(FAILURE.into()));
    }
    Ok(val)
}

/// Computes the exact same SHA-256 identity digest as Python `hub_provider_auth.codex_identity`:
/// `sha256(json.dumps([account, subject]).encode()).hexdigest()`.
pub fn codex_identity(token: &str) -> Result<String, HubAuthError> {
    let payload = jwt_claims(token)?;
    let account = payload
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    let subject = payload
        .get("sub")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    // Match Python `json.dumps([account, subject])` default separator `", "`.
    let encoded_account =
        serde_json::to_string(account).map_err(|_| HubAuthError::Login(FAILURE.into()))?;
    let encoded_subject =
        serde_json::to_string(subject).map_err(|_| HubAuthError::Login(FAILURE.into()))?;
    let canonical = format!("[{encoded_account}, {encoded_subject}]");
    Ok(hex::encode(Sha256::digest(canonical.as_bytes())))
}

#[cfg(unix)]
fn canonicalize_install_cached(install: &Path) -> PathBuf {
    if let Some(cached) = CANONICAL_INSTALL_CACHE.lock().get(install).cloned() {
        return cached;
    }
    match std::fs::canonicalize(install) {
        Ok(resolved) => {
            CANONICAL_INSTALL_CACHE
                .lock()
                .insert(install.to_path_buf(), resolved.clone());
            resolved
        }
        Err(_) => install.to_path_buf(),
    }
}

#[cfg(unix)]
pub fn socket_path(install: &Path) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let resolved = canonicalize_install_cached(install);
    let digest = hex::encode(Sha256::digest(resolved.as_os_str().as_bytes()));
    let uid = unsafe { nix::libc::getuid() };
    PathBuf::from(format!("/tmp/agentsdock-auth-{uid}-{}", &digest[..24])).join("socket")
}

#[cfg(not(unix))]
pub fn socket_path(install: &Path) -> PathBuf {
    let digest = hex::encode(Sha256::digest(install.to_string_lossy().as_bytes()));
    PathBuf::from(format!("/tmp/agentsdock-auth-0-{}", &digest[..24])).join("socket")
}

/// Returns `(ino, mtime_ns)` for the active hub auth relay socket if present,
/// allowing the runtime catalog cache to invalidate as soon as the relay connects.
#[cfg(unix)]
pub fn socket_signature(install: &Path) -> Option<(u64, i128)> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(socket_path(install)).ok()?;
    if !meta.file_type().is_socket() {
        return None;
    }
    let mtime_ns = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
    Some((meta.ino(), mtime_ns))
}

#[cfg(not(unix))]
pub fn socket_signature(_install: &Path) -> Option<(u64, i128)> {
    None
}

#[cfg(unix)]
fn request_raw_grant(
    install: &Path,
    backend: &str,
    previous: &str,
    refresh: bool,
    timeout: Duration,
) -> Result<Value, HubAuthError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;

    let path = socket_path(install);
    let parent = path
        .parent()
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    let uid = unsafe { nix::libc::getuid() };
    // SSH replaces the socket during reconnect. Recheck its private directory on each
    // attempt and never replay a request once it has been written.
    let mut waits = [50, 150, 300].into_iter();
    let mut stream = loop {
        let result = match std::fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0 =>
                UnixStream::connect(&path),
            Ok(_) => return Err(HubAuthError::Login(FAILURE.into())),
            Err(err) => Err(err),
        };
        match result {
            Ok(stream) => break stream,
            Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
                let delay = waits.next().ok_or_else(|| HubAuthError::Transport(FAILURE.into()))?;
                std::thread::sleep(Duration::from_millis(delay));
            }
            Err(_) => return Err(HubAuthError::Transport(FAILURE.into())),
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut payload = serde_json::to_vec(&json!([backend, previous, refresh]))
        .map_err(|_| HubAuthError::Login(FAILURE.into()))?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .and_then(|_| stream.flush())
        .map_err(|_| HubAuthError::Transport(FAILURE.into()))?;

    let mut reader = BufReader::new(stream.take((LIMIT + 1) as u64));
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .map_err(|_| HubAuthError::Transport(FAILURE.into()))?;
    if !line.ends_with(b"\n") || line.len() > LIMIT {
        return Err(HubAuthError::Transport(FAILURE.into()));
    }
    let val: Value =
        serde_json::from_slice(&line).map_err(|_| HubAuthError::Transport(FAILURE.into()))?;
    if val == json!({"transient": true}) {
        return Err(HubAuthError::Transport(FAILURE.into()));
    }
    if !val.is_object()
        || val
            .get("accessToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .is_none()
    {
        return Err(HubAuthError::Login(FAILURE.into()));
    }
    Ok(val)
}

#[cfg(not(unix))]
fn request_raw_grant(
    _install: &Path,
    _backend: &str,
    _previous: &str,
    _refresh: bool,
    _timeout: Duration,
) -> Result<Value, HubAuthError> {
    Err(HubAuthError::Transport(FAILURE.into()))
}

pub fn request_codex_grant(
    install: &Path,
    previous: &str,
    refresh: bool,
) -> Result<CodexHubGrant, HubAuthError> {
    let key = cache_key(install);
    let now = unix_now_secs();
    let cached = if refresh {
        None
    } else {
        let mut cache = CODEX_GRANT_CACHE.lock();
        match cache.get(&key).cloned() {
            Some((grant, identity, exp)) if exp > now + CURSOR_EXPIRY_MARGIN_SECS => {
                if previous.is_empty() || identity == previous {
                    Some((grant, exp))
                } else {
                    None
                }
            }
            Some(_) => {
                cache.remove(&key);
                None
            }
            None => None,
        }
    };
    let timeout = match &cached {
        Some((_, exp)) if *exp > now + CURSOR_FAST_PATH_MARGIN_SECS => CACHED_REQUEST_TIMEOUT,
        _ => DEFAULT_REQUEST_TIMEOUT,
    };
    let val = match request_raw_grant(install, "codex", previous, refresh, timeout) {
        Ok(v) => v,
        Err(HubAuthError::Transport(msg)) => {
            if let Some((grant, exp)) = cached {
                if exp > unix_now_secs() + CURSOR_EXPIRY_MARGIN_SECS {
                    tracing::info!(
                        "Using cached in-memory Codex hub token while hub auth relay is unavailable"
                    );
                    return Ok(grant);
                }
            }
            return Err(HubAuthError::Transport(msg));
        }
        Err(err @ HubAuthError::Login(_)) => {
            CODEX_GRANT_CACHE.lock().remove(&key);
            return Err(err);
        }
    };
    let access_token = val
        .get("accessToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?
        .to_string();
    let chatgpt_account_id = val
        .get("chatgptAccountId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?
        .to_string();
    let grant = CodexHubGrant {
        access_token,
        chatgpt_account_id,
    };
    if let Ok(identity) = codex_identity(&grant.access_token) {
        let exp = jwt_claims(&grant.access_token)
            .ok()
            .and_then(|c| c.get("exp").and_then(|v| v.as_f64()))
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let mut cache = CODEX_GRANT_CACHE.lock();
        if exp > unix_now_secs() + CURSOR_EXPIRY_MARGIN_SECS {
            cache.insert(key, (grant.clone(), identity, exp));
        } else {
            cache.remove(&key);
        }
    }
    Ok(grant)
}

pub fn request_cursor_grant(
    install: &Path,
    timeout: Duration,
) -> Result<CursorHubGrant, HubAuthError> {
    let val = request_raw_grant(install, "cursor", "", false, timeout)?;
    let access_token = val
        .get("accessToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?
        .to_string();
    Ok(CursorHubGrant { access_token })
}

pub fn request_gemini_grant(
    install: &Path,
    timeout: Duration,
) -> Result<GeminiHubGrant, HubAuthError> {
    let val = request_raw_grant(install, "gemini", "", false, timeout)?;
    let access_token = val
        .get("accessToken")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?
        .to_string();
    let raw_port = val
        .get("port")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| HubAuthError::Login(FAILURE.into()))?;
    if !(1..=65535).contains(&raw_port) {
        return Err(HubAuthError::Login(FAILURE.into()));
    }
    let supports_antigravity = val
        .get("supportsAntigravity")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let direct_key = val
        .get("directKey")
        .and_then(|v| v.as_str())
        .filter(|s| is_valid_gemini_direct_key(s))
        .unwrap_or("")
        .to_string();
    Ok(GeminiHubGrant {
        access_token,
        port: raw_port as u16,
        supports_antigravity,
        direct_key,
    })
}

fn is_valid_gemini_direct_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 16384
        && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn cache_key(install: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        canonicalize_install_cached(install)
    }
    #[cfg(not(unix))]
    {
        std::fs::canonicalize(install).unwrap_or_else(|_| install.to_path_buf())
    }
}

/// Applies the Hub Cursor token to `env`, matching Python `agent_server.py::cursor_hub_env`.
pub fn apply_cursor_hub_env(
    install: &Path,
    env: &mut BTreeMap<String, String>,
) -> Result<(), HubAuthError> {
    let key = cache_key(install);
    let now = unix_now_secs();
    let cached = {
        let mut cache = CURSOR_TOKEN_CACHE.lock();
        match cache.get(&key).cloned() {
            Some((tok, exp)) if exp > now + CURSOR_EXPIRY_MARGIN_SECS => Some((tok, exp)),
            Some(_) => {
                cache.remove(&key);
                None
            }
            None => None,
        }
    };
    let timeout = match &cached {
        Some((_, exp)) if *exp > now + CURSOR_FAST_PATH_MARGIN_SECS => CACHED_REQUEST_TIMEOUT,
        _ => DEFAULT_REQUEST_TIMEOUT,
    };
    let token = match request_cursor_grant(install, timeout) {
        Ok(grant) => {
            let exp = jwt_claims(&grant.access_token)
                .ok()
                .and_then(|c| c.get("exp").and_then(|v| v.as_f64()))
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            let mut cache = CURSOR_TOKEN_CACHE.lock();
            if exp > unix_now_secs() + CURSOR_EXPIRY_MARGIN_SECS {
                cache.insert(key, (grant.access_token.clone(), exp));
            } else {
                cache.remove(&key);
            }
            grant.access_token
        }
        Err(HubAuthError::Transport(msg)) => {
            if let Some((tok, exp)) = cached {
                if exp > unix_now_secs() + CURSOR_EXPIRY_MARGIN_SECS {
                    tracing::info!(
                        "Using cached in-memory Cursor hub token while hub auth relay is unavailable"
                    );
                    tok
                } else {
                    return Err(HubAuthError::Transport(msg));
                }
            } else {
                return Err(HubAuthError::Transport(msg));
            }
        }
        Err(err @ HubAuthError::Login(_)) => {
            CURSOR_TOKEN_CACHE.lock().remove(&key);
            return Err(err);
        }
    };

    // Cursor persists `--auth-token` into its active store; use memory store + CURSOR_AUTH_TOKEN.
    env.retain(|k, _| {
        !CURSOR_HUB_SCRUB_ENV_KEYS
            .iter()
            .any(|scrub| k.eq_ignore_ascii_case(scrub))
    });
    env.insert("CURSOR_AUTH_TOKEN".into(), token);
    env.insert("AGENT_CLI_CREDENTIAL_STORE".into(), "memory".into());
    Ok(())
}

/// Resolves the Hub Gemini/Antigravity route (direct-first + SSH loopback relay),
/// matching Python `agent_server.py::resolve_hub_gemini_route`.
pub fn resolve_hub_gemini_route(
    install: &Path,
    require_antigravity: bool,
) -> Result<GatewayRouteUpdate, HubAuthError> {
    resolve_hub_gemini_route_inner(install, require_antigravity, true)
}

/// Refreshes the Hub Gemini/Antigravity route without falling back to a previously cached
/// SSH relay port (used by `GeminiGateway` after an actual relay failure).
pub fn resolve_hub_gemini_route_fresh(
    install: &Path,
    require_antigravity: bool,
) -> Result<GatewayRouteUpdate, HubAuthError> {
    resolve_hub_gemini_route_inner(install, require_antigravity, false)
}

fn resolve_hub_gemini_route_inner(
    install: &Path,
    require_antigravity: bool,
    allow_cached_relay: bool,
) -> Result<GatewayRouteUpdate, HubAuthError> {
    let key = cache_key(install);
    let cached = GEMINI_GRANT_CACHE.lock().get(&key).cloned();
    let current_sig = socket_signature(install);
    // load-bearing: `direct_in_cooldown()` expires every 300s so requests that hold a live
    // relay can re-probe direct egress with the relay as safety net. On air-gapped hosts where
    // direct egress has never succeeded since its last failure, we must NOT cut the Hub auth
    // timeout to 4s or drop the relay for a dead direct-only fallback when the socket rotates.
    let can_use_cached_direct = cached
        .as_ref()
        .is_some_and(|c| !c.direct_key.is_empty())
        && !crate::gemini_acp::direct_last_unreachable();
    // load-bearing: `hub_provider_auth.py` keeps the same SSH reverse forward port and token for
    // the lifetime of its Unix socket. Matching `socket_signature` lets air-gapped OCI pods reuse
    // the live relay when active Gemini uploads temporarily congest the shared SSH auth channel.
    let can_use_cached_relay = allow_cached_relay
        && cached.as_ref().is_some_and(|c| {
            c.port > 0
                && !c.access_token.is_empty()
                && (!require_antigravity || c.supports_antigravity)
                && c.socket_sig.is_some()
                && current_sig == c.socket_sig
        });
    let can_use_cached = can_use_cached_direct || can_use_cached_relay;
    let timeout = if can_use_cached {
        CACHED_REQUEST_TIMEOUT
    } else {
        DEFAULT_REQUEST_TIMEOUT
    };
    let grant = match request_gemini_grant(install, timeout) {
        Ok(g) => g,
        Err(HubAuthError::Transport(msg)) => {
            if let Some(c) = cached {
                let relay_still_alive = can_use_cached_relay
                    && c.socket_sig.is_some()
                    && socket_signature(install) == c.socket_sig;
                if can_use_cached_direct || relay_still_alive {
                    tracing::info!(
                        direct = can_use_cached_direct,
                        relay = relay_still_alive,
                        "Using cached in-memory Gemini hub route while hub auth relay is unavailable"
                    );
                    return Ok(GatewayRouteUpdate {
                        direct_key: if can_use_cached_direct {
                            c.direct_key
                        } else {
                            String::new()
                        },
                        relay: relay_still_alive
                            .then(|| (format!("http://127.0.0.1:{}", c.port), c.access_token)),
                    });
                }
            }
            return Err(HubAuthError::Transport(msg));
        }
        Err(err @ HubAuthError::Login(_)) => {
            GEMINI_GRANT_CACHE.lock().remove(&key);
            return Err(err);
        }
    };
    if require_antigravity && !grant.supports_antigravity {
        GEMINI_GRANT_CACHE.lock().remove(&key);
        return Err(HubAuthError::Login(
            "Update the hub: its Gemini gateway predates the Antigravity CLI.".into(),
        ));
    }
    let grant_sig = socket_signature(install);
    {
        let mut cache = GEMINI_GRANT_CACHE.lock();
        cache.insert(
            key,
            CachedGeminiGrant {
                direct_key: grant.direct_key.clone(),
                port: grant.port,
                access_token: grant.access_token.clone(),
                supports_antigravity: grant.supports_antigravity,
                socket_sig: grant_sig,
            },
        );
    }
    Ok(GatewayRouteUpdate {
        direct_key: grant.direct_key,
        relay: Some((
            format!("http://127.0.0.1:{}", grant.port),
            grant.access_token,
        )),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;

    fn make_jwt(claims: &Value) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        fn b64url(data: &[u8]) -> String {
            let mut out = String::new();
            let mut i = 0;
            while i < data.len() {
                let b0 = data[i];
                let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
                let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
                out.push(TABLE[(b0 >> 2) as usize] as char);
                out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
                if i + 1 < data.len() {
                    out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
                }
                if i + 2 < data.len() {
                    out.push(TABLE[(b2 & 0x3f) as usize] as char);
                }
                i += 3;
            }
            out
        }
        format!(
            "{}.{}.sig",
            b64url(b"{\"alg\":\"none\"}"),
            b64url(&serde_json::to_vec(claims).unwrap())
        )
    }

    fn spawn_mock_relay(
        install: &Path,
        handler: impl Fn(Value) -> Value + Send + Sync + 'static,
    ) -> (PathBuf, std::thread::JoinHandle<()>) {
        let sock = socket_path(install);
        let dir = sock.parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(false).unwrap();
        let h = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut conn) = stream else { break };
                let mut rdr = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                if rdr.read_line(&mut line).is_err() || line.trim().is_empty() {
                    continue;
                }
                if line.trim() == "\"__stop__\"" {
                    break;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let resp = h(req);
                let mut bytes = serde_json::to_vec(&resp).unwrap();
                bytes.push(b'\n');
                let _ = conn.write_all(&bytes);
                let _ = conn.flush();
            }
        });
        (dir, handle)
    }

    #[test]
    fn codex_identity_matches_python_json_dumps_format() {
        let tok = make_jwt(&json!({
            "sub": "user-123",
            "exp": unix_now_secs() + 3600.0,
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-abc" }
        }));
        let expected = hex::encode(Sha256::digest(b"[\"acct-abc\", \"user-123\"]"));
        assert_eq!(codex_identity(&tok).unwrap(), expected);
    }

    #[test]
    fn transient_hub_reply_preserves_route_until_explicit_denial() {
        let _guard = crate::gemini_acp::DIRECT_STATE_TEST_LOCK.lock();
        let install = tempfile::tempdir().unwrap();
        let replies = Mutex::new(vec![
            json!({"transient":true}), json!({}), json!({"transient":true}),
            json!({"accessToken":"token", "port":43210}), json!({"transient":true}),
        ]);
        let (dir, worker) = spawn_mock_relay(install.path(), move |_| replies.lock().pop().unwrap());
        let route = || resolve_hub_gemini_route(install.path(), false);
        assert!(matches!(route(), Err(HubAuthError::Transport(_))));
        let expected = route().unwrap().relay;
        assert!(expected.is_some());
        assert_eq!(route().unwrap().relay, expected);
        assert!(matches!(route(), Err(HubAuthError::Login(_))));
        assert!(matches!(route(), Err(HubAuthError::Transport(_))));
        std::os::unix::net::UnixStream::connect(dir.join("socket")).unwrap().write_all(b"\"__stop__\"\n").unwrap();
        worker.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relay_grants_cursor_cache_and_gemini_direct_fallback_work_and_evict_on_denial() {
        let _guard = crate::gemini_acp::DIRECT_STATE_TEST_LOCK.lock();
        crate::gemini_acp::mark_direct_reachable();
        clear_caches();
        let install_dir = tempfile::tempdir().unwrap();
        let future_exp = unix_now_secs() + 3600.0;
        let codex_tok = make_jwt(&json!({
            "sub": "sub-1",
            "exp": future_exp,
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1" }
        }));
        let cursor_tok = make_jwt(&json!({ "sub": "cur-1", "exp": future_exp }));
        let codex_tok_c = codex_tok.clone();
        let cursor_tok_c = cursor_tok.clone();
        let deny = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let deny_c = deny.clone();

        let (sock_dir, _handle) = spawn_mock_relay(install_dir.path(), move |req| {
            if deny_c.load(std::sync::atomic::Ordering::Acquire) {
                return json!({});
            }
            match req[0].as_str().unwrap_or("") {
                "codex" => json!({ "accessToken": codex_tok_c, "chatgptAccountId": "acct-1" }),
                "cursor" => json!({ "accessToken": cursor_tok_c }),
                "gemini" => json!({
                    "accessToken": "relay-tok-1",
                    "port": 43210,
                    "supportsAntigravity": true,
                    "directKey": "nvapi-direct-123"
                }),
                _ => json!({}),
            }
        });

        // 1. Codex grant
        let cg = request_codex_grant(install_dir.path(), "", false).unwrap();
        assert_eq!(cg.access_token, codex_tok);
        assert_eq!(cg.chatgpt_account_id, "acct-1");

        // 2. Cursor env scrubbing + cache population
        let mut env = BTreeMap::from([
            ("CURSOR_API_KEY".into(), "stale-key".into()),
            ("HOME".into(), "/tmp".into()),
        ]);
        apply_cursor_hub_env(install_dir.path(), &mut env).unwrap();
        assert!(!env.contains_key("CURSOR_API_KEY"));
        assert_eq!(env.get("CURSOR_AUTH_TOKEN").map(String::as_str), Some(cursor_tok.as_str()));
        assert_eq!(env.get("AGENT_CLI_CREDENTIAL_STORE").map(String::as_str), Some("memory"));

        // 3. Gemini direct + relay route
        let route = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(route.direct_key, "nvapi-direct-123");
        assert_eq!(route.relay, Some(("http://127.0.0.1:43210".into(), "relay-tok-1".into())));

        // 4. Explicit denial from reachable hub evicts both caches
        deny.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(apply_cursor_hub_env(install_dir.path(), &mut env), Err(HubAuthError::Login(_))));
        assert!(matches!(resolve_hub_gemini_route(install_dir.path(), true), Err(HubAuthError::Login(_))));

        // 5. Repopulate caches, then remove socket -> transport fallback uses cached in-memory token/key
        deny.store(false, std::sync::atomic::Ordering::Release);
        apply_cursor_hub_env(install_dir.path(), &mut env).unwrap();
        resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        let _ = std::fs::remove_file(sock_dir.join("socket"));

        let mut env2 = BTreeMap::new();
        apply_cursor_hub_env(install_dir.path(), &mut env2).unwrap();
        assert_eq!(env2.get("CURSOR_AUTH_TOKEN").map(String::as_str), Some(cursor_tok.as_str()));

        let route2 = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(route2.direct_key, "nvapi-direct-123");
        assert_eq!(route2.relay, None);

        // 6. Group-writable directory is rejected as Login error (not Transport fallback)
        std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(request_codex_grant(install_dir.path(), "", false), Err(HubAuthError::Login(_))));

        let _ = std::fs::remove_dir_all(&sock_dir);
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_caches_canonicalized_install_dir() {
        let _guard = crate::gemini_acp::DIRECT_STATE_TEST_LOCK.lock();
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real-install");
        let link_dir = dir.path().join("link-install");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let p_real = socket_path(&real_dir);
        let p_link_before = socket_path(&link_dir);
        assert_eq!(p_real, p_link_before);

        // Removing the symlink leaves canonicalize(&link_dir) failing; socket_path must still
        // return the cached canonical path without hitting the filesystem again.
        std::fs::remove_file(&link_dir).unwrap();
        let p_link_after = socket_path(&link_dir);
        assert_eq!(p_link_after, p_real);
        clear_caches();
    }

    #[cfg(unix)]
    #[test]
    fn congested_same_relay_falls_back_to_cached_gemini_relay_and_codex_grant_under_direct_cooldown() {
        let _guard = crate::gemini_acp::DIRECT_STATE_TEST_LOCK.lock();
        crate::gemini_acp::mark_direct_reachable();
        clear_caches();
        let install_dir = tempfile::tempdir().unwrap();
        let future_exp = unix_now_secs() + 3600.0;
        let codex_tok = make_jwt(&json!({
            "sub": "sub-oci",
            "exp": future_exp,
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct-oci" }
        }));
        let codex_tok_c = codex_tok.clone();
        let stall = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stall_c = stall.clone();

        let (sock_dir, _handle) = spawn_mock_relay(install_dir.path(), move |req| {
            if stall_c.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::sleep(Duration::from_secs(10));
            }
            match req[0].as_str().unwrap_or("") {
                "codex" => json!({ "accessToken": codex_tok_c, "chatgptAccountId": "acct-oci" }),
                "gemini" => json!({
                    "accessToken": "relay-oci-tok",
                    "port": 38905,
                    "supportsAntigravity": true,
                    "directKey": "nvapi-oci-key"
                }),
                _ => json!({}),
            }
        });

        // Populate both caches while relay is healthy, then mark direct egress unreachable (air-gapped OCI pod).
        let route1 = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(route1.relay, Some(("http://127.0.0.1:38905".into(), "relay-oci-tok".into())));
        let codex1 = request_codex_grant(install_dir.path(), "", false).unwrap();
        assert_eq!(codex1.access_token, codex_tok);

        crate::gemini_acp::mark_direct_unreachable(Duration::from_secs(300));
        stall.store(true, std::sync::atomic::Ordering::Release);

        // Same live relay socket is congested -> falls back cleanly in ~4s to cached relay & Codex grant.
        let started = std::time::Instant::now();
        let route_fallback = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert!(started.elapsed() < Duration::from_secs(8));
        assert_eq!(route_fallback.direct_key, "");
        assert_eq!(
            route_fallback.relay,
            Some(("http://127.0.0.1:38905".into(), "relay-oci-tok".into()))
        );

        let codex_fallback = request_codex_grant(install_dir.path(), "", false).unwrap();
        assert_eq!(codex_fallback.access_token, codex_tok);

        // Once the socket disappears (relay actually died), air-gapped Gemini must fail closed
        // instead of reusing a dead forward port, while Codex still falls back on !refresh
        // and fails closed on explicit refresh=true.
        let _ = std::fs::remove_file(sock_dir.join("socket"));
        assert!(matches!(
            resolve_hub_gemini_route(install_dir.path(), true),
            Err(HubAuthError::Transport(_))
        ));
        assert!(matches!(
            resolve_hub_gemini_route_fresh(install_dir.path(), true),
            Err(HubAuthError::Transport(_))
        ));
        assert_eq!(
            request_codex_grant(install_dir.path(), "", false).unwrap().access_token,
            codex_tok
        );
        assert!(matches!(
            request_codex_grant(install_dir.path(), "", true),
            Err(HubAuthError::Transport(_))
        ));

        crate::gemini_acp::mark_direct_reachable();
        clear_caches();
        let _ = std::fs::remove_dir_all(&sock_dir);
    }

    #[cfg(unix)]
    #[test]
    fn expired_direct_cooldown_on_airgapped_host_waits_for_rotated_relay_instead_of_direct_only() {
        let _guard = crate::gemini_acp::DIRECT_STATE_TEST_LOCK.lock();
        crate::gemini_acp::mark_direct_reachable();
        clear_caches();
        let install_dir = tempfile::tempdir().unwrap();

        // Populate cache with directKey + relay from relay #1.
        let (sock_dir1, _h1) = spawn_mock_relay(install_dir.path(), |req| match req[0].as_str().unwrap_or("") {
            "gemini" => json!({
                "accessToken": "relay-old",
                "port": 38911,
                "supportsAntigravity": true,
                "directKey": "nvapi-airgapped-key"
            }),
            _ => json!({}),
        });
        let r1 = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(r1.relay, Some(("http://127.0.0.1:38911".into(), "relay-old".into())));
        drop(_h1);
        let _ = std::fs::remove_dir_all(&sock_dir1);

        // Simulate air-gapped host whose 300s direct probe cooldown already expired:
        // direct_in_cooldown() is false, yet direct_last_unreachable() remains true.
        crate::gemini_acp::mark_direct_unreachable(Duration::ZERO);
        assert!(!crate::gemini_acp::direct_in_cooldown());
        assert!(crate::gemini_acp::direct_last_unreachable());

        // When relay #2 binds a new socket (rotated signature) and its first Gemini grant takes
        // > CACHED_REQUEST_TIMEOUT (4s), resolve_hub_gemini_route must wait up to DEFAULT_REQUEST_TIMEOUT
        // and return the live relay instead of timing out at 4s and falling back to dead direct_key-only.
        let (sock_dir2, _h2) = spawn_mock_relay(install_dir.path(), |req| {
            std::thread::sleep(Duration::from_secs(5));
            match req[0].as_str().unwrap_or("") {
                "gemini" => json!({
                    "accessToken": "relay-rotated",
                    "port": 38912,
                    "supportsAntigravity": true,
                    "directKey": "nvapi-airgapped-key"
                }),
                _ => json!({}),
            }
        });
        let r2 = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(
            r2.relay,
            Some(("http://127.0.0.1:38912".into(), "relay-rotated".into()))
        );

        // If the rotated relay then vanishes, air-gapped host still fails closed with Transport
        // rather than substituting a dead direct-only route.
        let _ = std::fs::remove_file(sock_dir2.join("socket"));
        assert!(matches!(
            resolve_hub_gemini_route(install_dir.path(), true),
            Err(HubAuthError::Transport(_))
        ));

        // Once direct egress actually succeeds, offline direct-key fallback is re-enabled.
        crate::gemini_acp::mark_direct_reachable();
        let offline_direct = resolve_hub_gemini_route(install_dir.path(), true).unwrap();
        assert_eq!(offline_direct.direct_key, "nvapi-airgapped-key");
        assert_eq!(offline_direct.relay, None);

        clear_caches();
        let _ = std::fs::remove_dir_all(&sock_dir2);
    }
}
