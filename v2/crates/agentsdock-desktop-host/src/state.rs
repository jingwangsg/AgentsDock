//! Multi-server desktop host state: local profiles, `agentsdock-core` SQLite WAL + ADK2 QUIC
//! sync, live Hub WebSocket event pump, interactive Terminal WebSocket bridge, and port tunnels.

use agentsdock_core::storage::LocalStore;
use agentsdock_core::sync::DualTransportClient;
use agentsdock_proto::model::{BandwidthMode, ServerProfile, Session, TransportKind};
use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Event envelope pushed to all connected WKWebView renderer subscribers.
#[derive(Debug, Clone, Serialize)]
pub struct HostEventEnvelope {
    pub name: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProfile {
    pub id: String,
    pub name: String,
    #[serde(rename = "serverUrl")]
    pub server_url: String,
    #[serde(rename = "accessToken", default)]
    pub access_token: String,
    #[serde(rename = "serverIdentity", default)]
    pub server_identity: Option<String>,
    #[serde(rename = "serverSetupComplete", default = "default_true")]
    pub server_setup_complete: bool,
    #[serde(rename = "sshHost", default)]
    pub ssh_host: Option<String>,
    #[serde(rename = "sshForward", default)]
    pub ssh_forward: bool,
    #[serde(default)]
    pub hidden: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedProfilesFile {
    active_profile_id: String,
    profiles: Vec<StoredProfile>,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileRuntime {
    pub connection_state: String,
    pub last_connection_error: Option<String>,
    pub server_version: Option<String>,
    pub health: Option<Value>,
    pub quic_addr: Option<String>,
    pub cert_fingerprint_sha256: Option<String>,
    pub server_global_lsn: u64,
    pub cached_unread_count: usize,
    pub sessions: Vec<Value>,
    pub jobs: Vec<Value>,
    pub runtime_catalog: Option<Value>,
    pub folder_order: Vec<String>,
    pub shared_folder_order: bool,
}

#[derive(Debug, Clone)]
pub struct ActiveTerminal {
    pub tx: mpsc::UnboundedSender<TerminalCmd>,
    pub abort: tokio::task::AbortHandle,
}

#[derive(Debug, Clone)]
pub enum TerminalCmd {
    Write(String),
    Resize(u16, u16),
}

#[derive(Debug, Clone, Serialize)]
pub struct ForwardedPortRecord {
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "remotePort")]
    pub remote_port: u16,
    #[serde(rename = "localPort")]
    pub local_port: u16,
    pub url: String,
}

pub struct ActivePortTunnel {
    pub record: ForwardedPortRecord,
    pub abort: tokio::task::AbortHandle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubAuthMode {
    /// Standard plain-HTTP Bearer auth (most `/api/...` routes).
    Bearer,
    /// Native admin control auth Realm 1 (`X-AgentsDock-Token` only, no Bearer).
    NativeAdmin,
}

pub struct DesktopHostState {
    pub user_data_dir: PathBuf,
    pub renderer_dir: PathBuf,
    pub bridge_token: String,
    pub http: reqwest::Client,
    pub local_store: Mutex<LocalStore>,
    pub quic_client: DualTransportClient,
    pub event_tx: broadcast::Sender<HostEventEnvelope>,
    pub updater: Arc<crate::updater::AppUpdater>,
    pub browser_proxy: Arc<crate::browser_proxy::BrowserProxyManager>,
    pub team_hub: Arc<crate::team_hub::TeamHubManager>,

    profiles: RwLock<Vec<StoredProfile>>,
    active_profile_id: RwLock<String>,
    mirror_origin_profile_id: RwLock<Option<String>>,
    profile_generation: AtomicU64,
    runtimes: RwLock<HashMap<String, ProfileRuntime>>,
    preferences: RwLock<HashMap<String, Value>>,
    view_states: RwLock<HashMap<String, Value>>,
    language_pref: RwLock<String>,
    selected_session_id: RwLock<Option<String>>,
    canvas_runtime_cache: RwLock<HashMap<String, (String, String)>>,
    staged_files: RwLock<HashMap<String, PathBuf>>,
    terminals: Mutex<HashMap<String, ActiveTerminal>>,
    ports: Mutex<HashMap<String, ActivePortTunnel>>,
    hub_ws_abort: Mutex<Option<tokio::task::AbortHandle>>,
    runtime_retry_abort: Mutex<Option<tokio::task::AbortHandle>>,
    session_ws_aborts: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    group_ws_aborts: Mutex<HashMap<String, tokio::task::AbortHandle>>,
}

impl DesktopHostState {
    pub fn new(
        user_data_dir: PathBuf,
        renderer_dir: PathBuf,
        bridge_token: String,
        initial_hub_url: Option<String>,
        initial_token: Option<String>,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&user_data_dir)
            .with_context(|| format!("creating desktop user_data_dir {:?}", user_data_dir))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&user_data_dir, std::fs::Permissions::from_mode(0o700));
        }

        let db_path = user_data_dir.join("desktop_cache.sqlite3");
        let local_store = LocalStore::open(db_path.to_str().ok_or_else(|| anyhow!("Invalid UTF-8 db path"))?)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;

        let (profiles, active_id) = load_or_discover_profiles(
            &user_data_dir,
            initial_hub_url.as_deref(),
            initial_token.as_deref(),
        );
        let preferences = load_json_map(&user_data_dir.join("preferences.json"));
        let view_states = load_json_map(&user_data_dir.join("view_states.json"));
        let language_pref = preferences
            .get("__language")
            .and_then(|v| v.as_str())
            .unwrap_or("system")
            .to_string();

        let (event_tx, _) = broadcast::channel(512);
        let mut runtimes = HashMap::new();
        for p in &profiles {
            runtimes.insert(
                p.id.clone(),
                ProfileRuntime {
                    connection_state: "connecting".to_string(),
                    ..Default::default()
                },
            );
        }

        let updater = crate::updater::AppUpdater::new(user_data_dir.clone(), http.clone());
        let browser_proxy = crate::browser_proxy::BrowserProxyManager::new();
        let team_hub = crate::team_hub::TeamHubManager::new(user_data_dir.clone(), http.clone());

        let state = Arc::new(Self {
            user_data_dir,
            renderer_dir,
            bridge_token,
            http,
            local_store: Mutex::new(local_store),
            quic_client: DualTransportClient::new()?,
            event_tx,
            updater,
            browser_proxy,
            team_hub,
            profiles: RwLock::new(profiles),
            active_profile_id: RwLock::new(active_id),
            mirror_origin_profile_id: RwLock::new(None),
            profile_generation: AtomicU64::new(1),
            runtimes: RwLock::new(runtimes),
            preferences: RwLock::new(preferences),
            view_states: RwLock::new(view_states),
            language_pref: RwLock::new(language_pref),
            selected_session_id: RwLock::new(None),
            canvas_runtime_cache: RwLock::new(HashMap::new()),
            staged_files: RwLock::new(HashMap::new()),
            terminals: Mutex::new(HashMap::new()),
            ports: Mutex::new(HashMap::new()),
            hub_ws_abort: Mutex::new(None),
            runtime_retry_abort: Mutex::new(None),
            session_ws_aborts: Mutex::new(HashMap::new()),
            group_ws_aborts: Mutex::new(HashMap::new()),
        });
        state.persist_profiles();
        Ok(state)
    }

    pub fn emit(&self, name: impl Into<String>, payload: Value) {
        let _ = self.event_tx.send(HostEventEnvelope {
            name: name.into(),
            payload,
        });
    }

    pub fn active_profile_id(&self) -> String {
        self.active_profile_id.read().clone()
    }

    pub fn profile_generation(&self) -> u64 {
        self.profile_generation.load(Ordering::SeqCst)
    }

    pub fn active_profile(&self) -> Result<StoredProfile> {
        let active = self.active_profile_id();
        let list = self.profiles.read();
        list.iter()
            .find(|p| p.id == active)
            .or_else(|| list.first())
            .cloned()
            .ok_or_else(|| anyhow!("No server profile configured"))
    }

    pub fn profile_by_id(&self, id: &str) -> Option<StoredProfile> {
        self.profiles.read().iter().find(|p| p.id == id).cloned()
    }

    pub fn public_profile(&self, p: &StoredProfile) -> Value {
        let rt = self.runtimes.read();
        let r = rt.get(&p.id);
        json!({
            "id": p.id,
            "name": p.name,
            "serverUrl": p.server_url,
            "serverIdentity": p.server_identity,
            "hasAccessToken": !p.access_token.trim().is_empty(),
            "serverSetupComplete": p.server_setup_complete,
            "connectionState": r.map(|x| x.connection_state.as_str()).unwrap_or("connecting"),
            "cachedUnreadCount": r.map(|x| x.cached_unread_count).unwrap_or(0),
            "lastConnectionError": r.and_then(|x| x.last_connection_error.clone()),
            "serverVersion": r.and_then(|x| x.server_version.clone()),
            "sshHost": p.ssh_host,
            "sshForward": p.ssh_forward,
            "hidden": p.hidden,
        })
    }

    pub fn public_profiles(&self) -> Vec<Value> {
        let list = self.profiles.read().clone();
        list.iter().map(|p| self.public_profile(p)).collect()
    }

    pub fn public_settings(&self) -> Value {
        if let Ok(p) = self.active_profile() {
            json!({
                "serverUrl": p.server_url,
                "hasAccessToken": !p.access_token.trim().is_empty(),
                "serverIdentity": p.server_identity,
                "serverSetupComplete": p.server_setup_complete,
            })
        } else {
            json!({
                "serverUrl": "http://127.0.0.1:7850",
                "hasAccessToken": false,
                "serverIdentity": Value::Null,
                "serverSetupComplete": false,
            })
        }
    }

    pub fn emit_profiles_snapshot(&self) {
        self.emit(
            "server:profiles",
            json!({
                "activeProfileId": self.active_profile_id(),
                "profiles": self.public_profiles(),
                "profileGeneration": self.profile_generation(),
            }),
        );
    }

    pub fn upsert_profile(&self, profile_id: Option<&str>, patch: &Value, switch_to: bool) -> Result<Value> {
        let mut profiles = self.profiles.write();
        let target_id = if let Some(id) = profile_id.filter(|s| !s.is_empty()) {
            if let Some(existing) = profiles.iter_mut().find(|p| p.id == id) {
                apply_profile_patch(existing, patch);
                existing.id.clone()
            } else {
                let mut created = StoredProfile {
                    id: id.to_string(),
                    name: patch.get("name").and_then(|v| v.as_str()).unwrap_or("AgentsDock Server").to_string(),
                    server_url: normalize_url(patch.get("serverUrl").and_then(|v| v.as_str()).unwrap_or("http://127.0.0.1:7850")),
                    access_token: patch.get("accessToken").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    server_identity: patch.get("serverIdentity").and_then(|v| v.as_str()).map(String::from),
                    server_setup_complete: patch.get("serverSetupComplete").and_then(|v| v.as_bool()).unwrap_or(true),
                    ssh_host: patch.get("sshHost").and_then(|v| v.as_str()).map(String::from),
                    ssh_forward: patch.get("sshForward").and_then(|v| v.as_bool()).unwrap_or(false),
                    hidden: patch.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false),
                };
                apply_profile_patch(&mut created, patch);
                let cid = created.id.clone();
                profiles.push(created);
                cid
            }
        } else {
            let cid = format!("profile-{}", uuid::Uuid::new_v4().simple());
            let mut created = StoredProfile {
                id: cid.clone(),
                name: patch.get("name").and_then(|v| v.as_str()).unwrap_or("AgentsDock Server").to_string(),
                server_url: normalize_url(patch.get("serverUrl").and_then(|v| v.as_str()).unwrap_or("http://127.0.0.1:7850")),
                access_token: patch.get("accessToken").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                server_identity: patch.get("serverIdentity").and_then(|v| v.as_str()).map(String::from),
                server_setup_complete: patch.get("serverSetupComplete").and_then(|v| v.as_bool()).unwrap_or(true),
                ssh_host: patch.get("sshHost").and_then(|v| v.as_str()).map(String::from),
                ssh_forward: patch.get("sshForward").and_then(|v| v.as_bool()).unwrap_or(false),
                hidden: patch.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false),
            };
            apply_profile_patch(&mut created, patch);
            profiles.push(created);
            cid
        };
        drop(profiles);

        let connection_changed = patch.get("serverUrl").is_some()
            || patch.get("accessToken").is_some()
            || patch.get("resetServerIdentity").and_then(|v| v.as_bool()) == Some(true);
        {
            let mut rts = self.runtimes.write();
            let rt = rts.entry(target_id.clone()).or_default();
            if connection_changed {
                rt.quic_addr = None;
                rt.cert_fingerprint_sha256 = None;
                rt.last_connection_error = None;
                rt.health = None;
                rt.connection_state = "connecting".to_string();
            }
        }
        if switch_to {
            *self.active_profile_id.write() = target_id.clone();
            self.profile_generation.fetch_add(1, Ordering::SeqCst);
        }
        self.persist_profiles();
        self.emit_profiles_snapshot();
        let prof = self.profile_by_id(&target_id).ok_or_else(|| anyhow!("Profile disappeared"))?;
        Ok(self.public_profile(&prof))
    }

    pub fn switch_profile(self: &Arc<Self>, profile_id: &str) -> Result<Value> {
        if self.profile_by_id(profile_id).is_none() {
            return Err(anyhow!("Unknown server profile: {profile_id}"));
        }
        *self.active_profile_id.write() = profile_id.to_string();
        self.profile_generation.fetch_add(1, Ordering::SeqCst);
        if let Some(old) = self.runtime_retry_abort.lock().take() {
            old.abort();
        }
        self.persist_profiles();
        self.emit_profiles_snapshot();
        self.spawn_hub_event_stream();
        Ok(json!({
            "activeProfileId": self.active_profile_id(),
            "profiles": self.public_profiles(),
            "profileGeneration": self.profile_generation(),
        }))
    }

    pub fn remove_profile(&self, profile_id: &str) -> Result<bool> {
        let mut profiles = self.profiles.write();
        let before = profiles.len();
        profiles.retain(|p| p.id != profile_id);
        let removed = profiles.len() != before;
        if removed && *self.active_profile_id.read() == profile_id {
            if let Some(first) = profiles.first() {
                *self.active_profile_id.write() = first.id.clone();
                self.profile_generation.fetch_add(1, Ordering::SeqCst);
            }
        }
        drop(profiles);
        self.runtimes.write().remove(profile_id);
        self.persist_profiles();
        self.emit_profiles_snapshot();
        Ok(removed)
    }

    pub fn reorder_profiles(&self, ids: &[String]) -> Vec<Value> {
        let mut profiles = self.profiles.write();
        let mut ordered = Vec::with_capacity(profiles.len());
        for id in ids {
            if let Some(pos) = profiles.iter().position(|p| &p.id == id) {
                ordered.push(profiles.remove(pos));
            }
        }
        ordered.append(&mut *profiles);
        *profiles = ordered;
        drop(profiles);
        self.persist_profiles();
        self.emit_profiles_snapshot();
        self.public_profiles()
    }

    fn persist_profiles(&self) {
        let file = PersistedProfilesFile {
            active_profile_id: self.active_profile_id(),
            profiles: self.profiles.read().clone(),
        };
        let path = self.user_data_dir.join("profiles.json");
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            let _ = std::fs::write(&path, bytes);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn get_preference(&self, key: &str, fallback: Value) -> Value {
        self.preferences.read().get(key).cloned().unwrap_or(fallback)
    }

    pub fn set_preference(&self, key: &str, value: Value) {
        self.preferences.write().insert(key.to_string(), value);
        save_json_map(&self.user_data_dir.join("preferences.json"), &self.preferences.read());
    }

    pub fn get_view_state(&self, key: &str) -> Value {
        self.view_states.read().get(key).cloned().unwrap_or(Value::Null)
    }

    pub fn set_view_state(&self, key: &str, value: Value) {
        self.view_states.write().insert(key.to_string(), value);
        save_json_map(&self.user_data_dir.join("view_states.json"), &self.view_states.read());
    }

    pub fn language_snapshot(&self) -> Value {
        let pref = self.language_pref.read().clone();
        let sys = std::env::var("LANG")
            .unwrap_or_else(|_| "en-US".to_string())
            .split('.')
            .next()
            .unwrap_or("en-US")
            .replace('_', "-");
        json!({ "preference": pref, "systemLocale": sys })
    }

    pub fn set_language(&self, pref: &str) -> Value {
        *self.language_pref.write() = pref.to_string();
        self.set_preference("__language", Value::String(pref.to_string()));
        let snap = self.language_snapshot();
        self.emit("app:language", snap.clone());
        snap
    }

    pub fn set_selected_session(&self, sid: Option<String>) {
        *self.selected_session_id.write() = sid;
    }

    pub fn stage_file_path(&self, path: PathBuf) -> Value {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let id = format!("staged-{}", uuid::Uuid::new_v4().simple());
        self.staged_files.write().insert(id.clone(), path.clone());
        json!({
            "path": path.to_string_lossy(),
            "id": id,
            "name": name,
            "size": size,
        })
    }

    pub fn stage_bytes(&self, bytes: &[u8], name: &str) -> Result<Value> {
        let dir = self.user_data_dir.join("staged");
        std::fs::create_dir_all(&dir)?;
        let safe_name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let path = dir.join(format!("{}_{}", uuid::Uuid::new_v4().simple(), safe_name));
        std::fs::write(&path, bytes)?;
        Ok(self.stage_file_path(path))
    }

    pub fn resolve_staged_path(&self, path_or_id: &str) -> PathBuf {
        if let Some(p) = self.staged_files.read().get(path_or_id) {
            return p.clone();
        }
        PathBuf::from(path_or_id)
    }

    /// Perform an authenticated JSON HTTP request against the active (or specified) Hub profile.
    pub async fn hub_json_with_status(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
    ) -> Result<(u16, Value)> {
        let profile = match profile_override {
            Some(pid) => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            None => self.active_profile()?,
        };
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.request(method, &url);
        if !profile.access_token.trim().is_empty() {
            match auth_mode {
                HubAuthMode::Bearer => {
                    req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
                }
                HubAuthMode::NativeAdmin => {
                    req = req.header("X-AgentsDock-Token", profile.access_token.trim());
                }
            }
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.with_context(|| format!("HTTP request failed: {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let parsed = if text.trim().is_empty() || status == reqwest::StatusCode::NO_CONTENT {
            Value::Null
        } else {
            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| Value::String(text))
        };
        Ok((status.as_u16(), parsed))
    }

    pub fn format_hub_error(status: u16, parsed: &Value) -> String {
        let from_field = parsed
            .get("detail")
            .or_else(|| parsed.get("error"))
            .or_else(|| parsed.get("message"))
            .and_then(|d| {
                d.as_str()
                    .map(String::from)
                    .or_else(|| d.get("message").and_then(|m| m.as_str()).map(String::from))
            });
        from_field.unwrap_or_else(|| match parsed {
            Value::String(s) if !s.is_empty() => s.chars().take(240).collect(),
            Value::Null => format!("HTTP {status}"),
            other => other.to_string().chars().take(240).collect(),
        })
    }

    pub async fn hub_json(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
    ) -> Result<Value> {
        let (status, parsed) = self
            .hub_json_with_status(profile_override, method, path, body, auth_mode)
            .await?;
        if !(200..300).contains(&status) {
            return Err(anyhow!("{}", Self::format_hub_error(status, &parsed)));
        }
        Ok(parsed)
    }

    pub async fn hub_text(
        &self,
        profile_override: Option<&str>,
        path: &str,
        auth_mode: HubAuthMode,
    ) -> Result<String> {
        let profile = match profile_override {
            Some(pid) => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            None => self.active_profile()?,
        };
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.get(&url);
        if !profile.access_token.trim().is_empty() {
            match auth_mode {
                HubAuthMode::Bearer => {
                    req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
                }
                HubAuthMode::NativeAdmin => {
                    req = req.header("X-AgentsDock-Token", profile.access_token.trim());
                }
            }
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status().as_u16()));
        }
        Ok(resp.text().await.unwrap_or_default())
    }

    /// Proxy a raw/Range HTTP response from the Hub (for `agentsdock-media://`).
    pub async fn hub_raw_media(
        &self,
        profile_id: &str,
        path: &str,
        range_header: Option<&str>,
    ) -> Result<(u16, HeaderMap, Bytes)> {
        let profile = self
            .profile_by_id(profile_id)
            .or_else(|| self.active_profile().ok())
            .ok_or_else(|| anyhow!("No profile for media request"))?;
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.get(&url);
        if !profile.access_token.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
        }
        if let Some(r) = range_header {
            req = req.header("Range", r);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let mut out_headers = HeaderMap::new();
        for key in [
            "content-type",
            "content-length",
            "content-range",
            "accept-ranges",
            "etag",
            "cache-control",
            "content-disposition",
        ] {
            if let Some(v) = resp.headers().get(key) {
                if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_bytes(v.as_bytes())) {
                    out_headers.insert(hn, hv);
                }
            }
        }
        let bytes = resp.bytes().await?;
        Ok((status, out_headers, bytes))
    }

    /// Build a sandboxed Canvas HTML page matching `electron/src/main/canvas-protocol.ts`.
    pub async fn build_canvas_html(
        &self,
        profile_id: &str,
        session_id: &str,
        name: &str,
        theme: &str,
    ) -> Result<String> {
        let profile_opt = Some(profile_id);
        let canvas = self
            .hub_json(
                profile_opt,
                reqwest::Method::GET,
                &format!(
                    "/api/sessions/{}/canvases/{}?source=false",
                    pct_encode(session_id),
                    pct_encode(name)
                ),
                None,
                HubAuthMode::Bearer,
            )
            .await?;

        let cache_key = profile_id.to_string();
        let cached_runtime = self.canvas_runtime_cache.read().get(&cache_key).cloned();
        let (shell, vendor) = if let Some(pair) = cached_runtime {
            pair
        } else {
            let shell = self
                .hub_text(profile_opt, "/api/canvas-runtime/shell.html", HubAuthMode::Bearer)
                .await
                .unwrap_or_else(|_| {
                    "<!doctype html><html><head><meta charset=\"utf-8\"></head><body><div id=\"root\"></div><!--CANVAS_SCRIPTS--></body></html>".to_string()
                });
            let vendor = self
                .hub_text(profile_opt, "/api/canvas-runtime/vendor.js", HubAuthMode::Bearer)
                .await
                .unwrap_or_default();
            self.canvas_runtime_cache
                .write()
                .insert(cache_key, (shell.clone(), vendor.clone()));
            (shell, vendor)
        };

        let javascript = canvas
            .get("javascript")
            .or_else(|| canvas.get("compiled_js"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let state = canvas.get("state").cloned().unwrap_or_else(|| json!({}));
        let theme_obj = json!({ "appearance": if theme == "light" { "light" } else { "dark" } });
        let mount = format!(
            "if (globalThis.__zedCanvasHost && __zedCanvasHost.mount) {{ __zedCanvasHost.mount({}, {}); }}",
            serde_json::to_string(&state).unwrap_or_else(|_| "{}".to_string()),
            serde_json::to_string(&theme_obj).unwrap_or_else(|_| "{}".to_string()),
        );
        let bridge_shim = r#"(function(){
  const post = (msg) => { try { window.parent.postMessage(Object.assign({ __zedCanvas: true }, msg), '*'); } catch(_) {} };
  globalThis.__zedCanvasBridge = {
    postState: (s) => post({ kind: 'state', state: s }),
    postError: (e) => post({ kind: 'error', error: String(e) }),
    postReady: (info) => post({ kind: 'ready', info: info || {} }),
    postOpenLink: (url) => post({ kind: 'open-link', url: String(url) }),
  };
  window.addEventListener('message', (ev) => {
    const d = ev.data;
    if (!d || !d.__zedCanvasHostCall) return;
    const h = globalThis.__zedCanvasHost;
    if (!h || typeof h[d.call] !== 'function') return;
    try { h[d.call](...(Array.isArray(d.args) ? d.args : [])); } catch (err) { post({ kind: 'error', error: String(err) }); }
  });
})();"#;
        let scripts: String = [bridge_shim, vendor.as_str(), javascript, mount.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(|src| format!("<script src=\"data:application/javascript;base64,{}\"></script>", base64_encode(src.as_bytes())))
            .collect();
        if shell.contains("<!--CANVAS_SCRIPTS-->") {
            Ok(shell.replace("<!--CANVAS_SCRIPTS-->", &scripts))
        } else {
            Ok(format!("{shell}{scripts}"))
        }
    }

    /// Sync the active profile via ADK2 QUIC (falling back to HTTP `/api/sessions?summary=true`)
    /// and populate `ProfileBootstrapPayload` matching `electron/src/shared/types.ts`.
    pub async fn bootstrap_active(self: &Arc<Self>) -> Result<Value> {
        let profile = self.active_profile()?;
        let pid = profile.id.clone();
        let gen = self.profile_generation();

        // 1. Fetch live /api/health (preserving HTTP 401/403 vs unreachable errors for UI status).
        let (health, health_err) = match self
            .hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer)
            .await
        {
            Ok(h) => (Some(h), None),
            Err(e) => (None, Some(e.to_string())),
        };

        let mut quic_addr: Option<String> = None;
        let mut cert_fp: Option<String> = None;
        let mut server_version: Option<String> = None;
        let mut server_identity = profile.server_identity.clone();

        if let Some(ref h) = health {
            server_version = h.get("version").and_then(|v| v.as_str()).map(String::from);
            if let Some(id) = h.get("server_identity").and_then(|v| v.as_str()) {
                server_identity = Some(id.to_string());
                let mut list = self.profiles.write();
                if let Some(p) = list.iter_mut().find(|p| p.id == pid) {
                    p.server_identity = Some(id.to_string());
                }
            }
            if let Some(q) = h.get("capabilities").and_then(|c| c.get("adk2_quic_v1")) {
                let qport = q.get("quic_port").or_else(|| q.get("port")).and_then(|v| v.as_u64());
                let fp = q.get("cert_fingerprint_sha256").and_then(|v| v.as_str()).map(String::from);
                if let Some(port) = qport {
                    let host = extract_host(&profile.server_url);
                    let quic_host = if host == "::1" || host == "[::1]" { "127.0.0.1" } else { host.as_str() };
                    quic_addr = Some(format!("{quic_host}:{port}"));
                }
                cert_fp = fp;
            }
        }

        // 2. Fetch sessions via ADK2 QUIC first (fast binary + Zstd!), fallback to HTTP summary
        let mut sessions_json: Vec<Value> = Vec::new();
        let mut synced_lsn = 0u64;
        if let (Some(qaddr), Some(fp)) = (quic_addr.as_deref(), cert_fp.as_deref()) {
            let core_profile = ServerProfile {
                id: pid.clone(),
                name: profile.name.clone(),
                server_url: profile.server_url.clone(),
                quic_addr: Some(qaddr.to_string()),
                cert_fingerprint_sha256: Some(fp.to_string()),
                access_token: profile.access_token.clone(),
                server_identity: server_identity.clone(),
                ssh_host: profile.ssh_host.clone(),
                hidden: profile.hidden,
                preferred_transport: TransportKind::Adk2Quic,
                bandwidth_mode: BandwidthMode::Auto,
            };
            if let Ok(qsock) = qaddr.parse::<std::net::SocketAddr>() {
                if let Ok(delta) = self.quic_client.sync_quic_delta(&core_profile, qsock, 0, Vec::new()).await {
                    synced_lsn = delta.server_global_lsn;
                    let store = self.local_store.lock();
                    for raw in delta.session_upserts_json {
                        if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
                            if let Ok(s) = serde_json::from_value::<Session>(v.clone()) {
                                let _ = store.upsert_session(&pid, &s);
                            }
                            sessions_json.push(v);
                        }
                    }
                }
            }
        }
        if sessions_json.is_empty() {
            if let Ok(resp) = self
                .hub_json(Some(&pid), reqwest::Method::GET, "/api/sessions?summary=true", None, HubAuthMode::Bearer)
                .await
            {
                if let Some(arr) = resp.get("sessions").and_then(|v| v.as_array()) {
                    sessions_json = arr.clone();
                    let store = self.local_store.lock();
                    for v in arr {
                        if let Ok(s) = serde_json::from_value::<Session>(v.clone()) {
                            let _ = store.upsert_session(&pid, &s);
                        }
                    }
                }
            } else {
                // Offline fallback: read from local SQLite WAL cache
                let store = self.local_store.lock();
                if let Ok(cached) = store.list_sessions(&pid) {
                    sessions_json = cached
                        .into_iter()
                        .filter_map(|s| serde_json::to_value(s).ok())
                        .collect();
                }
            }
        }

        // 3. Concurrently fetch jobs, folder order, and runtime catalog
        let (jobs_res, folder_res, catalog_res) = tokio::join!(
            self.hub_json(Some(&pid), reqwest::Method::GET, "/api/jobs", None, HubAuthMode::Bearer),
            self.hub_json(Some(&pid), reqwest::Method::GET, "/api/folders/order", None, HubAuthMode::Bearer),
            self.hub_json(Some(&pid), reqwest::Method::GET, "/api/runtime/catalog", None, HubAuthMode::Bearer),
        );

        let jobs = jobs_res
            .ok()
            .and_then(|v| v.get("jobs").and_then(|j| j.as_array()).cloned())
            .unwrap_or_default();
        let response = folder_res.unwrap_or(Value::Null);
        let (folder_order, shared_folder_order) = match response["order"].as_array() {
            Some(order) => (
                order.iter().filter_map(|name| name.as_str().map(str::to_owned)).collect(),
                response.get("shared").and_then(Value::as_bool).unwrap_or(true),
            ),
            None => {
                let saved = self.get_preference(&format!("{pid}:folderOrder"), json!([]));
                (serde_json::from_value::<Vec<String>>(saved).unwrap_or_default(), false)
            }
        };
        let runtime_catalog = catalog_res.ok();
        let unread_count = sessions_json
            .iter()
            .filter(|s| s.get("unread_count").and_then(|u| u.as_u64()).unwrap_or(0) > 0)
            .count();

        let conn_state = if health.is_some() { "online" } else { "cached" }.to_string();
        {
            let mut rts = self.runtimes.write();
            let rt = rts.entry(pid.clone()).or_default();
            rt.connection_state = conn_state.clone();
            rt.last_connection_error = if health.is_some() {
                None
            } else {
                Some(health_err.unwrap_or_else(|| "Server unreachable".to_string()))
            };
            rt.server_version = server_version;
            rt.health = health.clone();
            rt.quic_addr = quic_addr;
            rt.cert_fingerprint_sha256 = cert_fp;
            rt.server_global_lsn = synced_lsn;
            rt.cached_unread_count = unread_count;
            rt.sessions = sessions_json.clone();
            rt.jobs = jobs.clone();
            rt.runtime_catalog = runtime_catalog.clone();
            rt.folder_order = folder_order.clone();
            rt.shared_folder_order = shared_folder_order;
        }
        self.persist_profiles();

        // Emit connection & profiles events so the renderer flips straight to live online state.
        self.emit(
            "server:connection",
            json!({
                "profileId": pid,
                "profileGeneration": gen,
                "serverIdentity": server_identity,
                "connected": health.is_some(),
                "connectionState": conn_state,
                "health": health,
            }),
        );
        self.emit_profiles_snapshot();
        self.spawn_hub_event_stream();
        self.schedule_single_degraded_runtime_recheck(&pid, gen, server_identity.clone(), health.is_some(), runtime_catalog.as_ref());

        let collapsed = self.get_preference(&format!("collapsedFolders:{pid}"), json!([]));
        let selected = self.selected_session_id.read().clone();
        Ok(json!({
            "storageFull": false,
            "settings": self.public_settings(),
            "mailHints": Value::Null,
            "health": health,
            "sessions": sessions_json,
            "jobs": jobs,
            "runtimeCatalog": runtime_catalog,
            "selectedSessionId": selected,
            "folderOrder": folder_order,
            "sharedFolderOrder": shared_folder_order,
            "collapsedFolders": collapsed,
            "archivedCollapsed": true,
            "activeProfileId": pid,
            "profiles": self.public_profiles(),
            "profileGeneration": gen,
        }))
    }

    /// Connect a live real-time event stream to the active Hub (ADK2 QUIC push primary over the
    /// pooled connection; `/api/events` WebSocket fallback for legacy Python Hubs) and fan updates
    /// out to `WKWebView` subscribers.
    pub fn spawn_hub_event_stream(self: &Arc<Self>) {
        if let Some(old) = self.hub_ws_abort.lock().take() {
            old.abort();
        }
        let state = Arc::clone(self);
        let handle = tokio::spawn(async move {
            loop {
                let Ok(profile) = state.active_profile() else {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                };
                let pid = profile.id.clone();
                let gen = state.profile_generation();

                // 1. Primary transport: ADK2 QUIC server-push multiplexed on the pooled QUIC connection.
                let (qaddr_opt, cert_fp_opt) = state.profile_quic_target(&pid);
                if let Some(qaddr) = qaddr_opt.filter(|s| !s.trim().is_empty()) {
                    let core_profile = ServerProfile {
                        id: pid.clone(),
                        name: profile.name.clone(),
                        server_url: profile.server_url.clone(),
                        quic_addr: Some(qaddr.clone()),
                        cert_fingerprint_sha256: cert_fp_opt.clone(),
                        access_token: profile.access_token.clone(),
                        server_identity: profile.server_identity.clone(),
                        ssh_host: profile.ssh_host.clone(),
                        hidden: profile.hidden,
                        preferred_transport: TransportKind::Adk2Quic,
                        bandwidth_mode: BandwidthMode::Auto,
                    };
                    if let Ok((_addr, mut push_stream)) = state
                        .quic_client
                        .open_quic_push_stream_any_addr(&core_profile, &qaddr, Vec::new(), true, 0)
                        .await
                    {
                        while let Ok(Some(ev)) = push_stream.recv().await {
                            let ident = state.profile_by_id(&pid).and_then(|p| p.server_identity);
                            match ev.kind.as_str() {
                                "session_summary" | "global_lsn" => {
                                    if let Ok(resp) = state
                                        .hub_json(Some(&pid), reqwest::Method::GET, "/api/sessions?summary=true", None, HubAuthMode::Bearer)
                                        .await
                                    {
                                        if let Some(arr) = resp.get("sessions").and_then(|v| v.as_array()) {
                                            state.emit(
                                                "server:sessions",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "sessions": arr,
                                                }),
                                            );
                                        }
                                    }
                                }
                                "timeline_event" => {
                                    if let Ok(parsed) = serde_json::from_slice::<Value>(&ev.payload_json) {
                                        state.emit(
                                            "server:event",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "event": parsed,
                                            }),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }

                // 2. Fallback transport: `/api/events` WebSocket for legacy Python Hubs or UDP-blocked networks.
                let ws_url = http_to_ws_url(&profile.server_url, "/api/events", &profile.access_token);
                if let Ok(mut req) = ws_url.into_client_request() {
                    if !profile.access_token.trim().is_empty() {
                        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim())) {
                            req.headers_mut().insert("Authorization", hv);
                        }
                    }
                    if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(req).await {
                        while let Some(Ok(msg)) = ws.next().await {
                            let WsMessage::Text(txt) = msg else { continue };
                            let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                            let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                            let ident = state.profile_by_id(&pid).and_then(|p| p.server_identity);
                            match kind {
                                "session_updated" | "session_created" | "session_deleted" | "sessions_changed" => {
                                    // Refresh sessions via fast ADK2 QUIC or HTTP summary
                                    if let Ok(resp) = state
                                        .hub_json(Some(&pid), reqwest::Method::GET, "/api/sessions?summary=true", None, HubAuthMode::Bearer)
                                        .await
                                    {
                                        if let Some(arr) = resp.get("sessions").and_then(|v| v.as_array()) {
                                            state.emit(
                                                "server:sessions",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "sessions": arr,
                                                }),
                                            );
                                        }
                                    }
                                }
                                "event" | "agent_event" => {
                                    let ev = val.get("event").cloned().unwrap_or(val);
                                    state.emit(
                                        "server:event",
                                        json!({
                                            "profileId": pid,
                                            "profileGeneration": gen,
                                            "serverIdentity": ident,
                                            "event": ev,
                                        }),
                                    );
                                }
                                "jobs_changed" => {
                                    if let Ok(resp) = state
                                        .hub_json(Some(&pid), reqwest::Method::GET, "/api/jobs", None, HubAuthMode::Bearer)
                                        .await
                                    {
                                        if let Some(arr) = resp.get("jobs").and_then(|v| v.as_array()) {
                                            state.emit(
                                                "server:jobs",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "jobs": arr,
                                                }),
                                            );
                                        }
                                    }
                                }
                                "folder_order" | "folder_order_changed" => {
                                    // An unset shared order is null; keep the sidebar's local order.
                                    if let Some(order) = val.get("order").and_then(Value::as_array) {
                                        state.emit(
                                            "server:folder-order",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "folderOrder": order,
                                                "sharedFolderOrder": true,
                                            }),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        *self.hub_ws_abort.lock() = Some(handle.abort_handle());
    }

    /// If initial bootstrap returned no runtime catalog or an installed backend
    /// had a non-ready status (e.g. cold startup or transient Hub relay delay),
    /// schedule a single one-shot refresh after 5.5s (well inside the renderer's
    /// 10s warning grace window) so transient probe failures clear silently
    /// without idle polling loops.
    fn schedule_single_degraded_runtime_recheck(
        self: &Arc<Self>,
        profile_id: &str,
        profile_gen: u64,
        server_identity: Option<String>,
        connected: bool,
        runtime_catalog: Option<&Value>,
    ) {
        if let Some(old) = self.runtime_retry_abort.lock().take() {
            old.abort();
        }
        if !connected {
            return;
        }
        let needs_recheck = match runtime_catalog {
            None => true,
            Some(cat) => cat
                .get("backends")
                .and_then(|v| v.as_object())
                .is_some_and(|backends| {
                    backends.values().any(|entry| {
                        let Some(diag) = entry.get("diagnostic").and_then(|d| d.as_object()) else {
                            return false;
                        };
                        let installed = diag.get("installed").and_then(|v| v.as_bool()).unwrap_or(false);
                        let status = diag.get("status").and_then(|v| v.as_str()).unwrap_or("unknown");
                        installed && status != "ready"
                    })
                }),
        };
        if !needs_recheck {
            return;
        }
        let state = Arc::clone(self);
        let pid = profile_id.to_string();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5500)).await;
            if state.profile_generation() != profile_gen || state.active_profile_id() != pid {
                return;
            }
            let (health_res, cat_res) = tokio::join!(
                state.hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer),
                state.hub_json(Some(&pid), reqwest::Method::GET, "/api/runtime/catalog", None, HubAuthMode::Bearer),
            );
            if state.profile_generation() != profile_gen || state.active_profile_id() != pid {
                return;
            }
            if let Ok(cat) = cat_res {
                {
                    let mut rts = state.runtimes.write();
                    let rt = rts.entry(pid.clone()).or_default();
                    rt.runtime_catalog = Some(cat.clone());
                    if let Ok(ref h) = health_res {
                        rt.health = Some(h.clone());
                    }
                }
                if let Ok(h) = health_res {
                    state.emit(
                        "server:connection",
                        json!({
                            "profileId": pid,
                            "profileGeneration": profile_gen,
                            "serverIdentity": server_identity,
                            "connected": true,
                            "connectionState": "online",
                            "health": h,
                        }),
                    );
                }
                state.emit(
                    "server:runtime",
                    json!({
                        "profileId": pid,
                        "profileGeneration": profile_gen,
                        "serverIdentity": server_identity,
                        "runtimeCatalog": cat,
                    }),
                );
            }
        });
        *self.runtime_retry_abort.lock() = Some(handle.abort_handle());
    }

    pub fn subscribe_session_ws(self: &Arc<Self>, session_id: String, after: Option<u64>) {
        self.unsubscribe_session_ws(&session_id);
        let state = Arc::clone(self);
        let sid = session_id.clone();
        let handle = tokio::spawn(async move {
            let Ok(profile) = state.active_profile() else { return };
            let pid = profile.id.clone();
            let gen = state.profile_generation();
            let ident = profile.server_identity.clone();
            let qs = after.map(|a| format!("?after={a}")).unwrap_or_default();
            let path = format!("/api/sessions/{}/events{qs}", pct_encode(&sid));
            let ws_url = http_to_ws_url(&profile.server_url, &path, &profile.access_token);
            let Ok(mut req) = ws_url.into_client_request() else { return };
            req.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static("agentsdock-events-v1"),
            );
            if !profile.access_token.trim().is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim())) {
                    req.headers_mut().insert("Authorization", hv);
                }
            }
            if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(req).await {
                state.emit("server:sync", json!({ "profileId": pid, "profileGeneration": gen, "serverIdentity": ident, "sessionId": sid, "state": "live" }));
                while let Some(Ok(msg)) = ws.next().await {
                    let WsMessage::Text(txt) = msg else { continue };
                    let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                    if val.get("seq").is_some() || val.get("type").and_then(|t| t.as_str()) == Some("event") {
                        let ev = val.get("event").cloned().unwrap_or(val);
                        state.emit(
                            "server:event",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "event": ev,
                            }),
                        );
                    }
                }
            }
        });
        self.session_ws_aborts
            .lock()
            .insert(session_id, handle.abort_handle());
    }

    pub fn unsubscribe_session_ws(&self, session_id: &str) {
        if let Some(h) = self.session_ws_aborts.lock().remove(session_id) {
            h.abort();
        }
    }

    pub fn subscribe_group_ws(self: &Arc<Self>, group_id: String, after_seq: Option<u64>) {
        self.unsubscribe_group_ws(&group_id);
        let state = Arc::clone(self);
        let gid = group_id.clone();
        let handle = tokio::spawn(async move {
            let Ok(profile) = state.active_profile() else { return };
            let pid = profile.id.clone();
            let gen = state.profile_generation();
            let ident = profile.server_identity.clone();
            let qs = after_seq.map(|a| format!("?after_seq={a}")).unwrap_or_default();
            let path = format!("/api/group-chats/{}/events{qs}", pct_encode(&gid));
            let ws_url = http_to_ws_url(&profile.server_url, &path, &profile.access_token);
            let Ok(mut req) = ws_url.into_client_request() else { return };
            req.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static("agentsdock-events-v1"),
            );
            if !profile.access_token.trim().is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim())) {
                    req.headers_mut().insert("Authorization", hv);
                }
            }
            if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(req).await {
                while let Some(Ok(WsMessage::Text(txt))) = ws.next().await {
                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                        state.emit(
                            "group-chats:event",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "groupId": gid,
                                "event": val,
                            }),
                        );
                    }
                }
            }
        });
        self.group_ws_aborts
            .lock()
            .insert(group_id, handle.abort_handle());
    }

    pub fn unsubscribe_group_ws(&self, group_id: &str) {
        if let Some(h) = self.group_ws_aborts.lock().remove(group_id) {
            h.abort();
        }
    }

    pub async fn connect_terminal(
        self: &Arc<Self>,
        profile_id: String,
        profile_gen: u64,
        session_id: String,
        options: Option<Value>,
    ) -> Result<Value> {
        let key = format!("{profile_id}:{session_id}");
        self.disconnect_terminal(&profile_id, &session_id);
        let profile = self
            .profile_by_id(&profile_id)
            .or_else(|| self.active_profile().ok())
            .ok_or_else(|| anyhow!("No profile for terminal"))?;
        let cols = options
            .as_ref()
            .and_then(|o| o.get("cols").or_else(|| o.get("columns")).and_then(|v| v.as_u64()))
            .unwrap_or(120);
        let rows = options
            .as_ref()
            .and_then(|o| o.get("rows").and_then(|v| v.as_u64()))
            .unwrap_or(32);
        let path = format!(
            "/api/sessions/{}/terminal/ws?columns={cols}&rows={rows}",
            pct_encode(&session_id)
        );
        let ws_url = http_to_ws_url(&profile.server_url, &path, &profile.access_token);
        let mut req = ws_url.into_client_request()?;
        req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_static("agentsdock-terminal-v1"),
        );
        if !profile.access_token.trim().is_empty() {
            req.headers_mut().insert(
                "Authorization",
                HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim()))?,
            );
        }
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<TerminalCmd>();
        let state = Arc::clone(self);
        let pid = profile_id.clone();
        let sid = session_id.clone();
        let ident = profile.server_identity.clone();

        let task = tokio::spawn(async move {
            state.emit(
                "terminal:state",
                json!({
                    "profileId": pid,
                    "profileGeneration": profile_gen,
                    "serverIdentity": ident,
                    "sessionId": sid,
                    "state": "connected",
                }),
            );
            loop {
                tokio::select! {
                    Some(cmd) = rx.recv() => {
                        let res = match cmd {
                            TerminalCmd::Write(data) => sink.send(WsMessage::Binary(data.into_bytes())).await,
                            TerminalCmd::Resize(c, r) => {
                                let msg = json!({ "type": "resize", "cols": c, "rows": r }).to_string();
                                sink.send(WsMessage::Text(msg)).await
                            }
                        };
                        if res.is_err() { break; }
                    }
                    msg = stream.next() => {
                        match msg {
                            Some(Ok(WsMessage::Binary(bin))) => {
                                let text = String::from_utf8_lossy(&bin).into_owned();
                                state.emit("terminal:data", json!({
                                    "profileId": pid,
                                    "profileGeneration": profile_gen,
                                    "serverIdentity": ident,
                                    "sessionId": sid,
                                    "data": text,
                                }));
                            }
                            Some(Ok(WsMessage::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    if v.get("type").and_then(|t| t.as_str()) == Some("data") {
                                        if let Some(d) = v.get("data").and_then(|s| s.as_str()) {
                                            state.emit("terminal:data", json!({
                                                "profileId": pid,
                                                "profileGeneration": profile_gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                                "data": d,
                                            }));
                                        }
                                    }
                                }
                            }
                            Some(Ok(WsMessage::Close(_))) | None => break,
                            Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                }
            }
            state.emit(
                "terminal:state",
                json!({
                    "profileId": pid,
                    "profileGeneration": profile_gen,
                    "serverIdentity": ident,
                    "sessionId": sid,
                    "state": "disconnected",
                }),
            );
        });

        self.terminals.lock().insert(
            key,
            ActiveTerminal {
                tx,
                abort: task.abort_handle(),
            },
        );
        Ok(json!({ "connected": true }))
    }

    pub fn write_terminal(&self, profile_id: &str, session_id: &str, data: String) {
        let key = format!("{profile_id}:{session_id}");
        if let Some(t) = self.terminals.lock().get(&key) {
            let _ = t.tx.send(TerminalCmd::Write(data));
        }
    }

    pub fn resize_terminal(&self, profile_id: &str, session_id: &str, cols: u16, rows: u16) {
        let key = format!("{profile_id}:{session_id}");
        if let Some(t) = self.terminals.lock().get(&key) {
            let _ = t.tx.send(TerminalCmd::Resize(cols, rows));
        }
    }

    pub fn disconnect_terminal(&self, profile_id: &str, session_id: &str) {
        let key = format!("{profile_id}:{session_id}");
        if let Some(t) = self.terminals.lock().remove(&key) {
            t.abort.abort();
        }
    }

    pub fn list_ports(&self) -> Vec<ForwardedPortRecord> {
        self.ports
            .lock()
            .values()
            .map(|p| p.record.clone())
            .collect()
    }

    pub async fn start_port_forward(
        self: &Arc<Self>,
        profile_id: String,
        profile_gen: u64,
        session_id: String,
        remote_port: u16,
        preferred_local: Option<u16>,
    ) -> Result<ForwardedPortRecord> {
        let key = format!("{profile_id}:{session_id}:{remote_port}");
        if let Some(existing) = self.ports.lock().get(&key) {
            return Ok(existing.record.clone());
        }
        let profile = self
            .profile_by_id(&profile_id)
            .or_else(|| self.active_profile().ok())
            .ok_or_else(|| anyhow!("No profile for port forward"))?;
        let bind_port = preferred_local.unwrap_or(0);
        let listener = match TcpListener::bind(("127.0.0.1", bind_port)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind(("127.0.0.1", 0)).await?,
        };
        let local_port = listener.local_addr()?.port();
        let record = ForwardedPortRecord {
            session_id: session_id.clone(),
            remote_port,
            local_port,
            url: format!("http://127.0.0.1:{local_port}"),
        };
        let server_url = profile.server_url.clone();
        let token = profile.access_token.clone();
        let sid = session_id.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else { break };
                let s_url = server_url.clone();
                let tok = token.clone();
                let sid_c = sid.clone();
                tokio::spawn(async move {
                    let path = format!("/api/sessions/{}/port-tunnel?port={remote_port}", pct_encode(&sid_c));
                    let ws_url = http_to_ws_url(&s_url, &path, &tok);
                    let Ok(mut req) = ws_url.into_client_request() else { return };
                    if !tok.trim().is_empty() {
                        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", tok.trim())) {
                            req.headers_mut().insert("Authorization", hv);
                        }
                    }
                    let _ = req.headers_mut().insert(
                        "Sec-WebSocket-Protocol",
                        HeaderValue::from_static("agentsdock-port-tunnel-v1"),
                    );
                    let Ok((ws, _)) = tokio_tungstenite::connect_async(req).await else { return };
                    let (mut ws_tx, mut ws_rx) = ws.split();
                    let (mut tcp_r, mut tcp_w) = tcp.split();
                    let mut buf = vec![0u8; 32 * 1024];
                    loop {
                        tokio::select! {
                            n = tcp_r.read(&mut buf) => {
                                match n {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        if ws_tx.send(WsMessage::Binary(buf[..n].to_vec())).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            msg = ws_rx.next() => {
                                match msg {
                                    Some(Ok(WsMessage::Binary(data))) => {
                                        if tcp_w.write_all(&data).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                                    _ => {}
                                }
                            }
                        }
                    }
                });
            }
        });

        self.ports.lock().insert(
            key,
            ActivePortTunnel {
                record: record.clone(),
                abort: task.abort_handle(),
            },
        );
        self.emit(
            "ports:changed",
            json!({
                "profileId": profile_id,
                "profileGeneration": profile_gen,
                "ports": self.list_ports(),
            }),
        );
        Ok(record)
    }

    pub fn stop_port_forward(&self, profile_id: &str, profile_gen: u64, session_id: &str, remote_port: u16) {
        let key = format!("{profile_id}:{session_id}:{remote_port}");
        if let Some(p) = self.ports.lock().remove(&key) {
            p.abort.abort();
        }
        self.emit(
            "ports:changed",
            json!({
                "profileId": profile_id,
                "profileGeneration": profile_gen,
                "ports": self.list_ports(),
            }),
        );
    }

    pub fn server_supports_browser_tunnel_hosts(&self, profile_id: &str) -> bool {
        let rt = self.runtimes.read();
        rt.get(profile_id)
            .and_then(|r| r.health.as_ref())
            .and_then(|h| h.get("capabilities"))
            .and_then(|c| c.get("browser_tunnel_hosts_v1"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn profile_quic_target(&self, profile_id: &str) -> (Option<String>, Option<String>) {
        let rt = self.runtimes.read();
        rt.get(profile_id)
            .map(|r| (r.quic_addr.clone(), r.cert_fingerprint_sha256.clone()))
            .unwrap_or((None, None))
    }

    pub fn hub_local_token_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            let hp = PathBuf::from(home);
            for rel in [".agentsdock/env", ".agentsdock/token", "Library/Application Support/AgentsDock/env"] {
                let p = hp.join(rel);
                if p.exists() {
                    out.push(p.to_string_lossy().into_owned());
                }
            }
        }
        out
    }

    pub fn zed_workspace_folders(&self, _input: &Value) -> Vec<String> {
        let mut folders = Vec::new();
        let active_sid = self.selected_session_id.read().clone();
        let pid = self.active_profile_id();
        if let Some(rt) = self.runtimes.read().get(&pid) {
            if let Some(sid) = active_sid {
                if let Some(sess) = rt.sessions.iter().find(|s| s.get("id").and_then(|v| v.as_str()) == Some(sid.as_str())) {
                    if let Some(cwd) = sess.get("cwd").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        folders.push(cwd.to_string());
                    }
                }
            }
            for sess in rt.sessions.iter().take(20) {
                if let Some(cwd) = sess.get("cwd").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    if !folders.iter().any(|f| f == cwd) {
                        folders.push(cwd.to_string());
                    }
                }
            }
        }
        folders
    }

    pub fn start_mirror(&self, input: &Value) -> Result<Value> {
        let url = input
            .get("serverUrl")
            .or_else(|| input.get("url"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("Mirror hub URL is required"))?;
        let token = input
            .get("accessToken")
            .or_else(|| input.get("token"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let name = input
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Mirrored Hub");
        let prev = self.active_profile_id();
        *self.mirror_origin_profile_id.write() = Some(prev);
        self.upsert_profile(
            Some("mirror-hub"),
            &json!({ "name": name, "serverUrl": url, "accessToken": token }),
            true,
        )
    }

    pub fn stop_mirror(self: &Arc<Self>) -> Result<Value> {
        let origin = self.mirror_origin_profile_id.write().take();
        let _ = self.remove_profile("mirror-hub");
        if let Some(orig) = origin {
            if self.profile_by_id(&orig).is_some() {
                return self.switch_profile(&orig);
            }
        }
        Ok(json!({ "ok": true }))
    }

    /// Downloads a session attachment or workspace file from the active Hub into `dest_path`
    /// (or a safe temporary file under `temp_dir()/AgentsDockFiles/` if `dest_path` is None).
    pub async fn download_session_file_to_path(
        &self,
        session_id: &str,
        file_obj: &Value,
        dest_path: Option<&str>,
    ) -> Result<String> {
        let pid = self.active_profile_id();
        let (hub_path, default_name) = if let Some(fid) = file_obj.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let fname = file_obj
                .get("filename")
                .or_else(|| file_obj.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("download.bin")
                .to_string();
            (
                format!("/api/sessions/{}/files/{}", pct_encode(session_id), pct_encode(fid)),
                fname,
            )
        } else if let Some(rel) = file_obj.get("path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let fname = Path::new(rel)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file.bin")
                .to_string();
            (
                format!("/api/sessions/{}/workspace/download?path={}", pct_encode(session_id), pct_encode(rel)),
                fname,
            )
        } else {
            return Err(anyhow!("File descriptor missing id and path"));
        };

        let (status, _headers, bytes) = self.hub_raw_media(&pid, &hub_path, None).await?;
        if status >= 400 {
            return Err(anyhow!("Hub file download failed (HTTP {status})"));
        }
        let target = if let Some(d) = dest_path.filter(|s| !s.trim().is_empty()) {
            let p = PathBuf::from(d);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            p
        } else {
            let safe_name: String = default_name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
                .collect();
            let dir = std::env::temp_dir()
                .join("AgentsDockFiles")
                .join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir_all(&dir)?;
            dir.join(if safe_name.is_empty() { "file.bin".to_string() } else { safe_name })
        };
        std::fs::write(&target, &bytes)?;
        Ok(target.to_string_lossy().into_owned())
    }

    pub fn shutdown(&self) {
        self.browser_proxy.dispose_all();
        if let Some(h) = self.hub_ws_abort.lock().take() {
            h.abort();
        }
        for (_, h) in self.session_ws_aborts.lock().drain() {
            h.abort();
        }
        for (_, h) in self.group_ws_aborts.lock().drain() {
            h.abort();
        }
        for (_, t) in self.terminals.lock().drain() {
            t.abort.abort();
        }
        for (_, p) in self.ports.lock().drain() {
            p.abort.abort();
        }
    }
}

fn apply_profile_patch(target: &mut StoredProfile, patch: &Value) {
    if let Some(name) = patch.get("name").and_then(|v| v.as_str()) {
        if !name.trim().is_empty() {
            target.name = name.trim().to_string();
        }
    }
    if let Some(url) = patch.get("serverUrl").and_then(|v| v.as_str()) {
        if !url.trim().is_empty() {
            let next_url = normalize_url(url);
            if next_url != target.server_url {
                target.server_url = next_url;
                // Re-pin server identity on the new endpoint rather than failing with stale identity.
                target.server_identity = None;
            }
        }
    }
    if let Some(tok) = patch.get("accessToken") {
        if tok.is_null() {
            target.access_token.clear();
        } else if let Some(s) = tok.as_str() {
            target.access_token = s.trim().to_string();
        }
    }
    if patch.get("resetServerIdentity").and_then(|v| v.as_bool()) == Some(true) {
        target.server_identity = None;
    }
    if let Some(s) = patch.get("serverSetupComplete").and_then(|v| v.as_bool()) {
        target.server_setup_complete = s;
    }
    if let Some(ssh) = patch.get("sshHost") {
        target.ssh_host = ssh.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    }
    if let Some(f) = patch.get("sshForward").and_then(|v| v.as_bool()) {
        target.ssh_forward = f;
    }
    if let Some(h) = patch.get("hidden").and_then(|v| v.as_bool()) {
        target.hidden = h;
    }
}

fn load_or_discover_profiles(
    user_data_dir: &Path,
    initial_hub_url: Option<&str>,
    initial_token: Option<&str>,
) -> (Vec<StoredProfile>, String) {
    let profiles_path = user_data_dir.join("profiles.json");
    if let Ok(raw) = std::fs::read_to_string(&profiles_path) {
        if let Ok(file) = serde_json::from_str::<PersistedProfilesFile>(&raw) {
            if !file.profiles.is_empty() {
                let mut profiles = file.profiles;
                let mut active = file.active_profile_id;
                if let Some(url) = initial_hub_url.filter(|s| !s.trim().is_empty()) {
                    let norm = normalize_url(url);
                    if let Some(p) = profiles.iter_mut().find(|p| p.server_url == norm) {
                        if let Some(tok) = initial_token.filter(|t| !t.trim().is_empty()) {
                            p.access_token = tok.trim().to_string();
                        }
                        active = p.id.clone();
                    } else {
                        let id = "local-override".to_string();
                        profiles.insert(
                            0,
                            StoredProfile {
                                id: id.clone(),
                                name: "Local Hub".to_string(),
                                server_url: norm,
                                access_token: initial_token.unwrap_or("").trim().to_string(),
                                server_identity: None,
                                server_setup_complete: true,
                                ssh_host: None,
                                ssh_forward: false,
                                hidden: false,
                            },
                        );
                        active = id;
                    }
                }
                return (profiles, active);
            }
        }
    }

    let mut discovered = Vec::new();
    if let Some(url) = initial_hub_url.filter(|s| !s.trim().is_empty()) {
        discovered.push(StoredProfile {
            id: "local-hub".to_string(),
            name: "Local Hub".to_string(),
            server_url: normalize_url(url),
            access_token: initial_token.unwrap_or("").trim().to_string(),
            server_identity: None,
            server_setup_complete: true,
            ssh_host: None,
            ssh_forward: false,
            hidden: false,
        });
        let active = discovered[0].id.clone();
        return (discovered, active);
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        // Auto-discover the standard local Hub on 7850 if a local token/env file exists.
        let tok_7850 = read_token_file(&home_path.join(".agentsdock").join("token"))
            .or_else(|| read_token_file(&home_path.join(".agentsdock").join("auth.json")))
            .or_else(|| read_token_file(&home_path.join(".agentsdock").join("env")))
            .or_else(|| {
                read_token_file(
                    &home_path
                        .join("Library")
                        .join("Application Support")
                        .join("AgentsDock")
                        .join("env"),
                )
            });
        if let Some(tok) = tok_7850 {
            if !discovered.iter().any(|p| p.server_url.contains(":7850")) {
                discovered.push(StoredProfile {
                    id: "local-hub-7850".to_string(),
                    name: "Local Server".to_string(),
                    server_url: "http://127.0.0.1:7850".to_string(),
                    access_token: tok,
                    server_identity: None,
                    server_setup_complete: true,
                    ssh_host: None,
                    ssh_forward: false,
                    hidden: false,
                });
            }
        }
    }

    if discovered.is_empty() {
        discovered.push(StoredProfile {
            id: "local-default".to_string(),
            name: "Local Server".to_string(),
            server_url: "http://127.0.0.1:7850".to_string(),
            access_token: String::new(),
            server_identity: None,
            server_setup_complete: false,
            ssh_host: None,
            ssh_forward: false,
            hidden: false,
        });
    }
    let active = discovered[0].id.clone();
    (discovered, active)
}

fn read_token_file(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).ok()?;
        for k in ["token", "auth_token", "access_token", "api_token"] {
            if let Some(s) = v.get(k).and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                return Some(s.trim().to_string());
            }
        }
        return None;
    }
    if path.file_name().and_then(|n| n.to_str()) == Some("env") || trimmed.contains('=') {
        for line in trimmed.lines() {
            let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let key = k.trim();
                if matches!(key, "AGENT_TOKEN" | "AGENTSDOCK_TOKEN" | "AGENT_ACCESS_TOKEN" | "ACCESS_TOKEN") {
                    let val = v.trim().trim_matches('"').trim_matches('\'').trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
        return None;
    }
    Some(trimmed.to_string())
}

fn load_json_map(path: &Path) -> HashMap<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_json_map(path: &Path, map: &HashMap<String, Value>) {
    if let Ok(bytes) = serde_json::to_vec_pretty(map) {
        let _ = std::fs::write(path, bytes);
    }
}

pub fn normalize_url(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_string()
    } else {
        format!("http://{s}")
    }
}

fn extract_host(url: &str) -> String {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("127.0.0.1");
    if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_else(|| "127.0.0.1".to_string())
    } else {
        authority.split(':').next().unwrap_or("127.0.0.1").to_string()
    }
}

fn http_to_ws_url(base_url: &str, path: &str, _token: &str) -> String {
    let ws_base = if let Some(rest) = base_url.trim_end_matches('/').strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base_url.trim_end_matches('/').strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{}", base_url.trim_end_matches('/'))
    };
    format!("{ws_base}{path}")
}

pub fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}
