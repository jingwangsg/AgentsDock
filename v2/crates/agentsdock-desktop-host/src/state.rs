//! Multi-server desktop host state: local profiles, `agentsdock-core` SQLite WAL + ADK2 QUIC
//! sync, live Hub WebSocket event pump, interactive Terminal WebSocket bridge, and port tunnels.

mod media_cache;

use agentsdock_core::storage::LocalStore;
use agentsdock_core::sync::DualTransportClient;
use agentsdock_proto::model::{BandwidthMode, ServerProfile, Session, TransportKind};
use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use futures_util::{future::BoxFuture, FutureExt, SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

pub(crate) type SessionWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WS_RETRY_MAX_MS: u64 = 2_000;
pub(crate) const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PRECONNECT_WS_GRACE: Duration = Duration::from_millis(250);

pub(crate) fn build_session_ws_req(
    profile: &StoredProfile,
    sid: &str,
    cursor: u64,
    skeleton: bool,
) -> Option<tokio_tungstenite::tungstenite::http::Request<()>> {
    let skel_q = if skeleton { "&skeleton=true" } else { "" };
    let path = format!(
        "/api/sessions/{}/events?after={cursor}&visible=true{skel_q}&reasoning_stream=true&reasoning_text=true",
        pct_encode(sid)
    );
    let ws_url = http_to_ws_url(&profile.server_url, &path, &profile.access_token);
    let mut req = ws_url.into_client_request().ok()?;
    let proto_header = ws_protocol_header(&["agentsdock-events-v1"], &profile.access_token);
    if let Ok(hv) = HeaderValue::from_str(&proto_header) {
        req.headers_mut().insert("Sec-WebSocket-Protocol", hv);
    }
    if !profile.access_token.trim().is_empty() {
        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim())) {
            req.headers_mut().insert("Authorization", hv);
        }
    }
    Some(req)
}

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
struct PersistedMirrorSet {
    hub_url: String,
    active_profile_id: String,
    profiles: Vec<StoredProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedProfilesFile {
    active_profile_id: String,
    profiles: Vec<StoredProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mirror: Option<PersistedMirrorSet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mirror_hub_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mirror_origin_profile_id: Option<String>,
}

/// Holds this Mac's own server profiles separately from the mirrored Mac's profile set so
/// mirror mode never mixes, exposes, or mutates this Mac's own profiles and Stop mirroring
/// discards every mirrored profile (hub + its remotes) cleanly.
#[derive(Debug, Clone)]
struct ProfileStore {
    own_profiles: Vec<StoredProfile>,
    own_active_profile_id: String,
    mirror: Option<PersistedMirrorSet>,
}

impl ProfileStore {
    fn active_profiles(&self) -> &[StoredProfile] {
        match &self.mirror {
            Some(m) => &m.profiles,
            None => &self.own_profiles,
        }
    }

    fn active_profiles_mut(&mut self) -> &mut Vec<StoredProfile> {
        match &mut self.mirror {
            Some(m) => &mut m.profiles,
            None => &mut self.own_profiles,
        }
    }

    fn active_id(&self) -> &str {
        match &self.mirror {
            Some(m) => &m.active_profile_id,
            None => &self.own_active_profile_id,
        }
    }

    fn set_active_id(&mut self, id: String) {
        match &mut self.mirror {
            Some(m) => m.active_profile_id = id,
            None => self.own_active_profile_id = id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckedMirrorHub {
    pub hub_url: String,
    pub server_identity: Option<String>,
    pub access_token: String,
    pub ssh_host: String,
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
    pending_catalog: Option<watch::Sender<()>>,
    pub folder_order: Vec<String>,
    pub shared_folder_order: bool,
    pub skeleton_events_supported: bool,
    pub session_prefetch_supported: bool,
    pub quic_consecutive_failures: u32,
    pub quic_backoff_until: Option<Instant>,
    pub last_bootstrap_at: Option<Instant>,
    pub last_bootstrap_gen: u64,
    pub last_remotes_reconciled_at: Option<Instant>,
}

struct LiveSessionStream {
    profile_id: String,
    profile_gen: u64,
    abort: tokio::task::AbortHandle,
    foreground: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    latest_seq: Arc<AtomicU64>,
    history_revision: Arc<AtomicU64>,
    parked_order: u64,
}

#[derive(Debug, Clone, Default)]
struct WarmedChatMeta {
    caught_up_at: Option<Instant>,
    stalled_at_seq: Option<u64>,
}

pub(crate) struct InteractiveOpGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for InteractiveOpGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone)]
pub struct ActiveTerminal {
    pub conn_id: u64,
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
    #[serde(rename = "localUrl")]
    pub local_url: String,
    pub url: String,
    pub state: String,
    pub error: Option<String>,
}

pub struct ActivePortTunnel {
    pub profile_id: String,
    pub record: ForwardedPortRecord,
    pub abort: tokio::task::AbortHandle,
    pub conn_aborts: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubAuthMode {
    /// Standard plain-HTTP Bearer auth (most `/api/...` routes).
    Bearer,
    /// Native admin control auth Realm 1 (`X-AgentsDock-Token` only, no Bearer).
    NativeAdmin,
}

#[derive(PartialEq, Eq)]
struct MediaSource {
    profile_id: String,
    server_url: String,
    server_identity: Option<String>,
    token_hash: [u8; 32],
    generation: String,
    path: String,
}

struct MediaWindow {
    source: MediaSource,
    // None is a whole-file GET, never interchangeable with a 206 response.
    range: Option<(u64, u64)>,
    data: tokio::sync::Mutex<Option<media_cache::Preview>>,
}

pub struct DesktopHostState {
    pub user_data_dir: PathBuf,
    pub renderer_dir: PathBuf,
    pub bridge_token: String,
    pub http: reqwest::Client,
    pub download_http: reqwest::Client,
    pub local_store: Mutex<LocalStore>,
    pub quic_client: DualTransportClient,
    pub event_tx: broadcast::Sender<HostEventEnvelope>,
    pub updater: Arc<crate::updater::AppUpdater>,
    pub browser_proxy: Arc<crate::browser_proxy::BrowserProxyManager>,
    pub team_hub: Arc<crate::team_hub::TeamHubManager>,

    profile_store: RwLock<ProfileStore>,
    profile_generation: AtomicU64,
    runtimes: RwLock<HashMap<String, ProfileRuntime>>,
    preferences: RwLock<HashMap<String, Value>>,
    view_states: RwLock<HashMap<String, Value>>,
    language_pref: RwLock<String>,
    selected_session_id: RwLock<Option<String>>,
    canvas_runtime_cache: RwLock<HashMap<String, (String, String)>>,
    cache_tick: AtomicU64,
    session_revisions: Mutex<HashMap<String, u64>>,
    session_deletions: RwLock<HashMap<(String, String), u64>>,
    timeline_cache: RwLock<HashMap<(String, String), (u64, Value)>>,
    etag_cache: Mutex<HashMap<String, (String, Value, u64)>>,
    blob_cache: Mutex<HashMap<(String, String), (Value, u64)>>,
    media_windows: Mutex<VecDeque<Arc<MediaWindow>>>,
    files_refreshed_at: Mutex<HashMap<(String, String), Instant>>,
    canvas_cache: RwLock<HashMap<(String, String, String), Value>>,
    staged_files: RwLock<HashMap<String, PathBuf>>,
    admitted_upload_paths: RwLock<HashSet<PathBuf>>,
    ephemeral_secrets: Mutex<HashMap<String, (String, String, Instant)>>,
    active_hub_deploy_job_id: Mutex<Option<String>>,
    hub_deploy_cancel: Arc<AtomicBool>,
    next_conn_id: AtomicU64,
    terminals: Mutex<HashMap<String, ActiveTerminal>>,
    ports: Mutex<HashMap<String, ActivePortTunnel>>,
    hub_ws_abort: Mutex<Option<tokio::task::AbortHandle>>,
    startup: tokio::sync::Mutex<()>,
    runtime_retry_abort: Mutex<Option<tokio::task::AbortHandle>>,
    chat_warmer_abort: Mutex<Option<tokio::task::AbortHandle>>,
    session_streams: Mutex<HashMap<String, LiveSessionStream>>,
    group_ws_aborts: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    interactive_ops_in_flight: Arc<AtomicUsize>,
    warmed_chats: Mutex<HashMap<(String, String), WarmedChatMeta>>,
    power_suspended_tx: watch::Sender<bool>,
}

impl DesktopHostState {
    pub fn new(
        user_data_dir: PathBuf,
        renderer_dir: PathBuf,
        bridge_token: String,
        initial_hub_url: Option<String>,
        initial_token: Option<String>,
    ) -> Result<Arc<Self>> {
        let http = reqwest::Client::builder()
            // load-bearing: never follow redirects so X-AgentsDock-Token cannot leak cross-origin
            // and browser proxy HTTP requests cannot redirect onto local Mac / IMDS endpoints.
            .redirect(reqwest::redirect::Policy::none())
            // load-bearing: ignore HTTP_PROXY/ALL_PROXY so loopback hub/server requests never fail through a system proxy.
            .no_proxy()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        let download_http = reqwest::Client::builder()
            // load-bearing: never follow redirects so auth tokens cannot leak cross-origin;
            // omit a total wall-clock timeout so large or slow downloads never abort at 30s.
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(120))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Self::new_inner(
            user_data_dir,
            renderer_dir,
            bridge_token,
            initial_hub_url,
            initial_token,
            http,
            download_http,
        )
    }

    #[cfg(test)]
    pub fn new_with_http(
        user_data_dir: PathBuf,
        renderer_dir: PathBuf,
        bridge_token: String,
        initial_hub_url: Option<String>,
        initial_token: Option<String>,
        http: reqwest::Client,
    ) -> Result<Arc<Self>> {
        let download_http = http.clone();
        Self::new_inner(
            user_data_dir,
            renderer_dir,
            bridge_token,
            initial_hub_url,
            initial_token,
            http,
            download_http,
        )
    }

    fn new_inner(
        user_data_dir: PathBuf,
        renderer_dir: PathBuf,
        bridge_token: String,
        initial_hub_url: Option<String>,
        initial_token: Option<String>,
        http: reqwest::Client,
        download_http: reqwest::Client,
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

        let profile_store = load_or_discover_profiles(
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
        let (power_suspended_tx, _) = watch::channel(false);
        let mut runtimes = HashMap::new();
        for p in profile_store.active_profiles() {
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
            download_http,
            local_store: Mutex::new(local_store),
            quic_client: DualTransportClient::new()?,
            event_tx,
            updater,
            browser_proxy,
            team_hub,
            profile_store: RwLock::new(profile_store),
            profile_generation: AtomicU64::new(1),
            runtimes: RwLock::new(runtimes),
            preferences: RwLock::new(preferences),
            view_states: RwLock::new(view_states),
            language_pref: RwLock::new(language_pref),
            selected_session_id: RwLock::new(None),
            canvas_runtime_cache: RwLock::new(HashMap::new()),
            cache_tick: AtomicU64::new(1),
            session_revisions: Mutex::new(HashMap::new()),
            session_deletions: RwLock::new(HashMap::new()),
            timeline_cache: RwLock::new(HashMap::new()),
            etag_cache: Mutex::new(HashMap::new()),
            blob_cache: Mutex::new(HashMap::new()),
            media_windows: Mutex::new(VecDeque::new()),
            files_refreshed_at: Mutex::new(HashMap::new()),
            canvas_cache: RwLock::new(HashMap::new()),
            staged_files: RwLock::new(HashMap::new()),
            admitted_upload_paths: RwLock::new(HashSet::new()),
            ephemeral_secrets: Mutex::new(HashMap::new()),
            active_hub_deploy_job_id: Mutex::new(None),
            hub_deploy_cancel: Arc::new(AtomicBool::new(false)),
            next_conn_id: AtomicU64::new(1),
            terminals: Mutex::new(HashMap::new()),
            ports: Mutex::new(HashMap::new()),
            hub_ws_abort: Mutex::new(None),
            startup: tokio::sync::Mutex::new(()),
            runtime_retry_abort: Mutex::new(None),
            chat_warmer_abort: Mutex::new(None),
            session_streams: Mutex::new(HashMap::new()),
            group_ws_aborts: Mutex::new(HashMap::new()),
            interactive_ops_in_flight: Arc::new(AtomicUsize::new(0)),
            warmed_chats: Mutex::new(HashMap::new()),
            power_suspended_tx,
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

    /// Suspends or resumes background Hub/QUIC/WebSocket loops (e.g. on macOS sleep/wake).
    /// Suspending closes pooled QUIC connections immediately and pauses retry loops; resuming
    /// wakes waiting loops immediately with reset backoff.
    pub fn set_power_suspended(&self, suspended: bool) {
        self.power_suspended_tx.send_replace(suspended);
        if suspended {
            self.quic_client.close_all_quic();
            self.browser_proxy.suspend_quic();
            // Abort parked background timeline streams immediately on sleep so no idle sockets linger.
            let mut streams = self.session_streams.lock();
            streams.retain(|_, s| {
                if !s.foreground.load(Ordering::SeqCst) {
                    s.abort.abort();
                    false
                } else {
                    true
                }
            });
        }
    }

    pub(crate) fn begin_interactive_op(&self) -> InteractiveOpGuard {
        self.interactive_ops_in_flight.fetch_add(1, Ordering::SeqCst);
        InteractiveOpGuard {
            counter: Arc::clone(&self.interactive_ops_in_flight),
        }
    }

    pub fn profile_supports_skeleton(&self, profile_id: &str) -> bool {
        self.runtimes
            .read()
            .get(profile_id)
            .is_some_and(|r| r.skeleton_events_supported)
    }

    pub fn profile_supports_prefetch(&self, profile_id: &str) -> bool {
        self.runtimes
            .read()
            .get(profile_id)
            .is_some_and(|r| r.session_prefetch_supported)
    }

    fn timeline_cache_scope(&self, profile_id: &str) -> String {
        self.profile_by_id(profile_id)
            .and_then(|p| p.server_identity)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| profile_id.to_string())
    }

    fn clear_profile_http_caches(&self, profile_id: &str) {
        let prefix = format!("{profile_id}|");
        self.etag_cache.lock().retain(|k, _| !k.starts_with(&prefix));
        self.blob_cache.lock().retain(|(pid, _), _| pid != profile_id);
        self.media_windows.lock().retain(|w| w.source.profile_id != profile_id);
        media_cache::purge(&self.user_data_dir, profile_id);
        self.files_refreshed_at.lock().retain(|(pid, _), _| pid != profile_id);
        self.warmed_chats.lock().retain(|(pid, _), _| pid != profile_id);
    }

    fn purge_profile_caches(&self, profile_id: &str, scope_override: Option<&str>) {
        let scope = scope_override
            .map(String::from)
            .unwrap_or_else(|| self.timeline_cache_scope(profile_id));
        self.timeline_cache.write().retain(|(pid, _), _| pid != profile_id);
        self.clear_profile_http_caches(profile_id);
        let store = self.local_store.lock();
        let _ = store.delete_pref_prefix(&scope, "timeline_snap:");
        if scope != profile_id {
            let _ = store.delete_pref_prefix(profile_id, "timeline_snap:");
        }
    }

    pub fn is_power_suspended(&self) -> bool {
        *self.power_suspended_tx.borrow()
    }

    pub fn active_profile_id(&self) -> String {
        self.profile_store.read().active_id().to_string()
    }

    pub fn profile_generation(&self) -> u64 {
        self.profile_generation.load(Ordering::SeqCst)
    }

    pub fn active_profile(&self) -> Result<StoredProfile> {
        let store = self.profile_store.read();
        let active = store.active_id();
        let list = store.active_profiles();
        list.iter()
            .find(|p| p.id == active)
            .or_else(|| list.first())
            .cloned()
            .ok_or_else(|| anyhow!("No server profile configured"))
    }

    pub fn profile_by_id(&self, id: &str) -> Option<StoredProfile> {
        self.profile_store
            .read()
            .active_profiles()
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    pub(crate) fn bound_profile(&self, pid: &str) -> Result<StoredProfile> {
        let mut profile = self.profile_by_id(pid).ok_or_else(|| anyhow!("Unknown profile {pid}"))?;
        if profile.server_identity.is_none() {
            profile.server_identity = self.runtimes.read().get(pid)
                .and_then(|rt| rt.health.as_ref())
                .and_then(|h| h.get("server_identity")?.as_str())
                .map(String::from);
        }
        Ok(profile)
    }

    // A switch can leave the original endpoint valid. Editing that profile in place cannot.
    pub(crate) fn endpoint_matches(&self, profile: &StoredProfile) -> bool {
        self.bound_profile(&profile.id).is_ok_and(|current| {
            current.server_url == profile.server_url
                && current.server_identity == profile.server_identity
                && current.access_token == profile.access_token
        })
    }

    pub fn all_profiles(&self) -> Vec<StoredProfile> {
        self.profile_store.read().active_profiles().to_vec()
    }

    pub fn mirror_hub_url(&self) -> Option<String> {
        self.profile_store
            .read()
            .mirror
            .as_ref()
            .map(|m| m.hub_url.clone())
    }

    /// Returns the hub server profile (matching `mirror_hub_url` or local `:7850`, falling back to active).
    pub fn hub_profile(&self) -> Option<StoredProfile> {
        let store = self.profile_store.read();
        let list = store.active_profiles();
        if let Some(mirror) = store.mirror.as_ref() {
            let norm = normalize_url(&mirror.hub_url);
            if let Some(p) = list.iter().find(|p| normalize_url(&p.server_url) == norm) {
                return Some(p.clone());
            }
        }
        if let Some(p) = list.iter().find(|p| {
            let u = normalize_url(&p.server_url);
            u == "http://127.0.0.1:7850" || u == "http://localhost:7850"
        }) {
            return Some(p.clone());
        }
        let active = store.active_id();
        list.iter()
            .find(|p| p.id == active)
            .or_else(|| list.first())
            .cloned()
    }

    pub fn hub_profile_id(&self) -> Result<String> {
        self.hub_profile()
            .map(|p| p.id)
            .ok_or_else(|| anyhow!("No hub server profile configured"))
    }

    /// Extracts `<remoteId>` from a profile whose URL is `<hubUrl>/api/remote/<remoteId>`,
    /// falling back to `profile_id_or_remote_id` if already a raw remote ID or non-remote profile.
    pub fn extract_hub_remote_id(&self, profile_id_or_remote_id: &str) -> String {
        if let Some(profile) = self.profile_by_id(profile_id_or_remote_id) {
            let url = normalize_url(&profile.server_url);
            if let Some(hub) = self.hub_profile() {
                let prefix = format!("{}/api/remote/", normalize_url(&hub.server_url));
                if let Some(rest) = url.strip_prefix(&prefix) {
                    let id = rest.trim_matches('/');
                    if !id.is_empty() {
                        return id.to_string();
                    }
                }
            }
            if let Some((_, rest)) = url.split_once("/api/remote/") {
                let id = rest.trim_matches('/');
                if !id.is_empty() {
                    return id.to_string();
                }
            }
        }
        profile_id_or_remote_id.to_string()
    }

    /// Reconciles hub remote server entries (`GET /api/admin/remote-servers`) into local profiles.
    pub async fn reconcile_hub_remotes(&self) -> Result<Vec<Value>> {
        let hub = self
            .hub_profile()
            .ok_or_else(|| anyhow!("No hub server profile configured"))?;
        let hub_base = normalize_url(&hub.server_url);
        let listing = self
            .hub_json(
                Some(&hub.id),
                reqwest::Method::GET,
                "/api/admin/remote-servers",
                None,
                HubAuthMode::NativeAdmin,
            )
            .await?;
        let servers = listing
            .get("servers")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let active_id = self.active_profile_id();
        let prefix = format!("{hub_base}/api/remote/");

        let mut wanted: HashMap<String, Value> = HashMap::new();
        let mut order_urls: Vec<String> = Vec::new();
        for s in &servers {
            let proxy_path = s
                .get("proxy_path")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    s.get("id")
                        .and_then(|v| v.as_str())
                        .filter(|id| !id.is_empty())
                        .map(|id| format!("/api/remote/{id}"))
                });
            let Some(pp) = proxy_path else { continue };
            let full_url = normalize_url(&format!("{hub_base}{pp}"));
            if !wanted.contains_key(&full_url) {
                order_urls.push(full_url.clone());
                wanted.insert(full_url, s.clone());
            }
        }

        let mut removed_ids: Vec<String> = Vec::new();
        let mut added_ids: Vec<String> = Vec::new();
        {
            let mut store = self.profile_store.write();
            let profiles = store.active_profiles_mut();
            let mut kept_urls = std::collections::HashSet::new();
            profiles.retain_mut(|p| {
                let u = normalize_url(&p.server_url);
                if !u.starts_with(&prefix) {
                    return true;
                }
                if let Some(remote) = wanted.get(&u) {
                    if let Some(name) = remote.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        p.name = name.to_string();
                    }
                    if let Some(ssh) = remote.get("ssh_host").and_then(|v| v.as_str()) {
                        p.ssh_host = (!ssh.trim().is_empty()).then(|| ssh.trim().to_string());
                    }
                    if let Some(hidden) = remote.get("hidden").and_then(|v| v.as_bool()) {
                        p.hidden = hidden;
                    }
                    if !hub.access_token.trim().is_empty() && p.access_token != hub.access_token {
                        p.access_token = hub.access_token.clone();
                    }
                    kept_urls.insert(u);
                    true
                } else if p.id == active_id {
                    true
                } else {
                    removed_ids.push(p.id.clone());
                    false
                }
            });

            for url in &order_urls {
                if kept_urls.contains(url) {
                    continue;
                }
                let Some(remote) = wanted.get(url) else { continue };
                let remote_id = remote
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("remote-{id}"))
                    .unwrap_or_else(|| format!("profile-{}", uuid::Uuid::new_v4().simple()));
                let name = remote
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Remote Server")
                    .to_string();
                let ssh_host = remote
                    .get("ssh_host")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let hidden = remote.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
                added_ids.push(remote_id.clone());
                profiles.push(StoredProfile {
                    id: remote_id,
                    name,
                    server_url: url.clone(),
                    access_token: hub.access_token.clone(),
                    server_identity: None,
                    server_setup_complete: true,
                    ssh_host,
                    ssh_forward: false,
                    hidden,
                });
            }

            // Preserve hub-first ordering followed by the hub's registry order for its remotes.
            let mut ordered = Vec::with_capacity(profiles.len());
            if let Some(pos) = profiles.iter().position(|p| p.id == hub.id) {
                ordered.push(profiles.remove(pos));
            }
            for url in &order_urls {
                if let Some(pos) = profiles.iter().position(|p| normalize_url(&p.server_url) == *url) {
                    ordered.push(profiles.remove(pos));
                }
            }
            ordered.append(profiles);
            *profiles = ordered;
        }
        if !removed_ids.is_empty() || !added_ids.is_empty() {
            let mut rts = self.runtimes.write();
            for id in removed_ids {
                rts.remove(&id);
            }
            for id in added_ids {
                rts.entry(id).or_insert_with(|| ProfileRuntime {
                    connection_state: "connecting".to_string(),
                    ..Default::default()
                });
            }
        }
        self.persist_profiles();
        self.emit_profiles_snapshot();
        Ok(self.public_profiles())
    }

    pub fn copy_hub_token_to_remotes(&self, hub_url: &str, token: &str) {
        let prefix = format!("{}/api/remote/", normalize_url(hub_url));
        let mut changed = false;
        {
            let mut store = self.profile_store.write();
            for p in store.active_profiles_mut().iter_mut() {
                if normalize_url(&p.server_url).starts_with(&prefix) && p.access_token != token {
                    p.access_token = token.to_string();
                    changed = true;
                }
            }
        }
        if changed {
            self.persist_profiles();
        }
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
        let list = self.all_profiles();
        list.iter().map(|p| self.public_profile(p)).collect()
    }

    pub fn public_settings(&self) -> Value {
        let mirror_hub_url = self.mirror_hub_url();
        if let Ok(p) = self.active_profile() {
            json!({
                "serverUrl": p.server_url,
                "hasAccessToken": !p.access_token.trim().is_empty(),
                "serverIdentity": p.server_identity,
                "serverSetupComplete": p.server_setup_complete,
                "mirrorHubUrl": mirror_hub_url,
            })
        } else {
            json!({
                "serverUrl": "http://127.0.0.1:7850",
                "hasAccessToken": false,
                "serverIdentity": Value::Null,
                "serverSetupComplete": false,
                "mirrorHubUrl": mirror_hub_url,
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
        let target_id = {
            let mut store = self.profile_store.write();
            let profiles = store.active_profiles_mut();
            let target_id = if let Some(id) = profile_id.filter(|s| !s.is_empty()) {
                if let Some(existing) = profiles.iter_mut().find(|p| p.id == id) {
                    apply_profile_patch(existing, patch);
                    existing.id.clone()
                } else {
                    let initial_tok = patch
                        .get("accessToken")
                        .and_then(|v| v.as_str())
                        .filter(|s| s.trim() != "__KEEP__")
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let mut created = StoredProfile {
                        id: id.to_string(),
                        name: patch.get("name").and_then(|v| v.as_str()).unwrap_or("AgentsDock Server").to_string(),
                        server_url: normalize_url(patch.get("serverUrl").and_then(|v| v.as_str()).unwrap_or("http://127.0.0.1:7850")),
                        access_token: initial_tok,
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
                let initial_tok = patch
                    .get("accessToken")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.trim() != "__KEEP__")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut created = StoredProfile {
                    id: cid.clone(),
                    name: patch.get("name").and_then(|v| v.as_str()).unwrap_or("AgentsDock Server").to_string(),
                    server_url: normalize_url(patch.get("serverUrl").and_then(|v| v.as_str()).unwrap_or("http://127.0.0.1:7850")),
                    access_token: initial_tok,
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
            if switch_to {
                store.set_active_id(target_id.clone());
            }
            target_id
        };

        let token_changed = match patch.get("accessToken") {
            Some(Value::String(s)) => s.trim() != "__KEEP__",
            Some(_) => true,
            None => false,
        };
        let connection_changed = patch.get("serverUrl").is_some()
            || token_changed
            || patch.get("resetServerIdentity").and_then(|v| v.as_bool()) == Some(true);
        {
            let mut rts = self.runtimes.write();
            let rt = rts.entry(target_id.clone()).or_default();
            if connection_changed {
                rt.quic_addr = None;
                rt.cert_fingerprint_sha256 = None;
                rt.last_connection_error = None;
                rt.health = None;
                rt.skeleton_events_supported = false;
                rt.session_prefetch_supported = false;
                rt.quic_consecutive_failures = 0;
                rt.quic_backoff_until = None;
                rt.pending_catalog = None;
                rt.last_bootstrap_at = None;
                rt.last_remotes_reconciled_at = None;
                rt.connection_state = "connecting".to_string();
            }
        }
        if connection_changed {
            self.clear_profile_http_caches(&target_id);
        }
        if switch_to {
            self.profile_generation.fetch_add(1, Ordering::SeqCst);
            self.abort_profile_scoped_streams();
            self.team_hub.reset_runtime_for_profile_switch();
        }
        self.persist_profiles();
        self.emit_profiles_snapshot();
        let prof = self.profile_by_id(&target_id).ok_or_else(|| anyhow!("Profile disappeared"))?;
        Ok(self.public_profile(&prof))
    }

    fn abort_runtime_refresh(&self) {
        for rt in self.runtimes.write().values_mut() {
            rt.pending_catalog = None;
        }
        if let Some(old) = self.runtime_retry_abort.lock().take() {
            old.abort();
        }
    }

    fn abort_profile_scoped_streams(&self) {
        self.abort_runtime_refresh();
        if let Some(old) = self.hub_ws_abort.lock().take() {
            old.abort();
        }
        if let Some(old) = self.chat_warmer_abort.lock().take() {
            old.abort();
        }
        for (_, s) in self.session_streams.lock().drain() {
            s.abort.abort();
        }
        for (_, h) in self.group_ws_aborts.lock().drain() {
            h.abort();
        }
    }

    pub fn switch_profile(self: &Arc<Self>, profile_id: &str) -> Result<Value> {
        {
            let mut store = self.profile_store.write();
            if !store.active_profiles().iter().any(|p| p.id == profile_id) {
                return Err(anyhow!("Unknown server profile: {profile_id}"));
            }
            store.set_active_id(profile_id.to_string());
        }
        self.profile_generation.fetch_add(1, Ordering::SeqCst);
        self.abort_profile_scoped_streams();
        self.team_hub.reset_runtime_for_profile_switch();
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
        let removed_scope = self.timeline_cache_scope(profile_id);
        let removed = {
            let mut store = self.profile_store.write();
            if profile_id == store.active_id() {
                return Err(anyhow!(
                    "Cannot remove the active server profile. Switch to another server first."
                ));
            }
            let profiles = store.active_profiles_mut();
            if profiles.len() <= 1 {
                return Err(anyhow!("Cannot remove the last remaining server profile."));
            }
            let before = profiles.len();
            profiles.retain(|p| p.id != profile_id);
            profiles.len() != before
        };
        if removed {
            self.runtimes.write().remove(profile_id);
            self.purge_profile_caches(profile_id, Some(&removed_scope));
            self.persist_profiles();
            self.emit_profiles_snapshot();
        }
        Ok(removed)
    }

    pub fn reorder_profiles(&self, ids: &[String]) -> Vec<Value> {
        {
            let mut store = self.profile_store.write();
            let profiles = store.active_profiles_mut();
            let mut ordered = Vec::with_capacity(profiles.len());
            for id in ids {
                if let Some(pos) = profiles.iter().position(|p| &p.id == id) {
                    ordered.push(profiles.remove(pos));
                }
            }
            ordered.append(profiles);
            *profiles = ordered;
        }
        self.persist_profiles();
        self.emit_profiles_snapshot();
        self.public_profiles()
    }

    fn persist_profiles(&self) {
        let file = {
            let store = self.profile_store.read();
            PersistedProfilesFile {
                active_profile_id: store.own_active_profile_id.clone(),
                profiles: store.own_profiles.clone(),
                mirror_hub_url: store.mirror.as_ref().map(|m| m.hub_url.clone()),
                mirror_origin_profile_id: None,
                mirror: store.mirror.clone(),
            }
        };
        let path = self.user_data_dir.join("profiles.json");
        let tmp = self
            .user_data_dir
            .join(format!("profiles.{}.tmp", uuid::Uuid::new_v4().simple()));
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            if std::fs::write(&tmp, bytes).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
                }
                let _ = std::fs::rename(&tmp, &path);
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

    pub fn get_scoped_preference(&self, profile_id: &str, key: &str, fallback: Value) -> Value {
        let map = self.preferences.read();
        let scoped_key = format!("{profile_id}:{key}");
        if let Some(v) = map.get(&scoped_key) {
            return v.clone();
        }
        // Legacy fallback for keys written as `<key>:<pid>` (e.g. `collapsedFolders:<pid>`) or unscoped `<key>`.
        let legacy_rev = format!("{key}:{profile_id}");
        if let Some(v) = map.get(&legacy_rev) {
            return v.clone();
        }
        if let Some(v) = map.get(key) {
            return v.clone();
        }
        fallback
    }

    pub fn set_scoped_preference(&self, profile_id: &str, key: &str, value: Value) {
        self.set_preference(&format!("{profile_id}:{key}"), value);
    }

    pub fn get_runtime_health(&self, profile_id: &str) -> Option<Value> {
        self.runtimes.read().get(profile_id).and_then(|r| r.health.clone())
    }

    pub fn set_runtime_health(&self, profile_id: &str, health: Value) {
        let mut rts = self.runtimes.write();
        let rt = rts.entry(profile_id.to_string()).or_default();
        rt.health = Some(health);
    }

    /// Synchronizes `rt.health`'s `active` / `active_sessions` / `active_runs` with authoritative
    /// session activity updates, optionally emitting `server:connection` when activity changed.
    pub fn sync_runtime_health_activity(
        &self,
        profile_id: &str,
        profile_gen: u64,
        updates: &[(&str, bool, Option<&str>)],
        emit_if_changed: bool,
    ) -> bool {
        if updates.is_empty() {
            return false;
        }
        let updated_health = {
            let mut rts = self.runtimes.write();
            let Some(rt) = rts.get_mut(profile_id) else {
                return false;
            };
            let Some(health) = rt.health.as_mut() else {
                return false;
            };
            let Some(obj) = health.as_object_mut() else {
                return false;
            };
            let mut active: Vec<String> = obj
                .get("active")
                .or_else(|| obj.get("active_sessions"))
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let prev_active = active.clone();
            let has_active_sessions = obj.contains_key("active_sessions");
            let mut runs = obj.get("active_runs").and_then(|v| v.as_array()).cloned();
            let prev_runs = runs.clone();

            for &(sid, is_active, run_id) in updates {
                if sid.is_empty() {
                    continue;
                }
                if is_active {
                    if !active.iter().any(|x| x == sid) {
                        active.push(sid.to_string());
                    }
                    if let Some(rid) = run_id.filter(|r| !r.is_empty()) {
                        let list = runs.get_or_insert_with(Vec::new);
                        list.retain(|row| row.get("session_id").and_then(|v| v.as_str()) != Some(sid));
                        list.push(json!({ "session_id": sid, "run_id": rid }));
                    }
                } else {
                    active.retain(|x| x != sid);
                    if let Some(list) = runs.as_mut() {
                        list.retain(|row| row.get("session_id").and_then(|v| v.as_str()) != Some(sid));
                    }
                }
            }

            if active == prev_active && runs == prev_runs {
                return false;
            }
            let active_val = Value::Array(active.iter().cloned().map(Value::String).collect());
            obj.insert("active".to_string(), active_val.clone());
            if has_active_sessions {
                obj.insert("active_sessions".to_string(), active_val);
            }
            if let Some(list) = runs {
                obj.insert("active_runs".to_string(), Value::Array(list));
            }
            health.clone()
        };
        if emit_if_changed && self.profile_generation() == profile_gen && self.active_profile_id() == profile_id {
            let ident = self.profile_by_id(profile_id).and_then(|p| p.server_identity);
            self.emit(
                "server:connection",
                json!({
                    "profileId": profile_id,
                    "profileGeneration": profile_gen,
                    "serverIdentity": ident,
                    "connected": true,
                    "connectionState": "online",
                    "health": updated_health,
                }),
            );
        }
        true
    }

    pub fn sync_runtime_health_from_sessions(
        &self,
        profile_id: &str,
        profile_gen: u64,
        sessions: &[Value],
        emit_if_changed: bool,
    ) -> bool {
        let stream_seqs: HashMap<String, u64> = {
            let streams = self.session_streams.lock();
            streams
                .iter()
                .filter(|(_, entry)| entry.profile_id == profile_id && entry.profile_gen == profile_gen)
                .map(|(sid, entry)| (sid.clone(), entry.latest_seq.load(Ordering::SeqCst)))
                .collect()
        };
        let mut updates: Vec<(&str, bool, Option<&str>)> = Vec::new();
        for sess in sessions {
            let Some(running) = sess.get("running").and_then(|v| v.as_bool()) else {
                continue;
            };
            let Some(sid) = sess.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let summary_seq = sess.get("latest_event_seq").and_then(|v| v.as_u64()).unwrap_or(0);
            if stream_seqs.get(sid).is_some_and(|&live_seq| live_seq > summary_seq) {
                continue;
            }
            updates.push((sid, running, None));
        }
        self.sync_runtime_health_activity(profile_id, profile_gen, &updates, emit_if_changed)
    }

    pub fn get_runtime_sessions(&self, profile_id: &str) -> Vec<Value> {
        self.runtimes
            .read()
            .get(profile_id)
            .map(|r| r.sessions.clone())
            .unwrap_or_default()
    }

    pub fn set_runtime_sessions(&self, profile_id: &str, sessions: Vec<Value>) {
        let mut revisions = self.session_revisions.lock();
        *revisions.entry(profile_id.to_owned()).or_default() += 1;
        let mut rts = self.runtimes.write();
        let rt = rts.entry(profile_id.to_string()).or_default();
        rt.sessions = sessions;
    }

    pub fn set_runtime_jobs(&self, profile_id: &str, jobs: Vec<Value>) {
        let mut rts = self.runtimes.write();
        let rt = rts.entry(profile_id.to_string()).or_default();
        rt.jobs = jobs;
    }

    pub fn get_runtime_folder_order(&self, profile_id: &str) -> (Vec<String>, bool) {
        self.runtimes
            .read()
            .get(profile_id)
            .map(|r| (r.folder_order.clone(), r.shared_folder_order))
            .unwrap_or_default()
    }

    pub fn set_runtime_folder_order(&self, profile_id: &str, order: Vec<String>, shared: bool) {
        let mut rts = self.runtimes.write();
        let rt = rts.entry(profile_id.to_string()).or_default();
        rt.folder_order = order;
        rt.shared_folder_order = shared;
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
        self.stage_bytes_with_type(bytes, name, None)
    }

    pub fn stage_bytes_with_type(
        &self,
        bytes: &[u8],
        name: &str,
        content_type: Option<&str>,
    ) -> Result<Value> {
        let dir = self.user_data_dir.join("staged");
        std::fs::create_dir_all(&dir)?;
        let safe_name: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect();
        let path = dir.join(format!("{}_{}", uuid::Uuid::new_v4().simple(), safe_name));
        std::fs::write(&path, bytes)?;
        self.admit_upload_path(path.clone());
        let mut val = self.stage_file_path(path);
        if let (Some(ct), Some(obj)) = (content_type.filter(|s| !s.trim().is_empty()), val.as_object_mut()) {
            obj.insert("type".to_string(), Value::String(ct.trim().to_string()));
        }
        Ok(val)
    }

    pub fn admit_upload_path(&self, path: std::path::PathBuf) {
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        self.admitted_upload_paths.write().insert(canonical);
    }

    pub fn resolve_admitted_upload_path(&self, path_or_id: &str) -> Result<std::path::PathBuf, String> {
        let trimmed = path_or_id.trim();
        if trimmed.is_empty() {
            return Err("Upload path is empty".to_string());
        }
        if let Some(p) = self.staged_files.read().get(trimmed) {
            return Ok(p.clone());
        }
        let canon = std::fs::canonicalize(trimmed)
            .map_err(|_| format!("Upload path is not admitted or does not exist: {trimmed}"))?;
        if self.admitted_upload_paths.read().contains(&canon) {
            Ok(canon)
        } else {
            Err(format!("Upload path is not admitted: {trimmed}"))
        }
    }

    pub fn store_ephemeral_secret(&self, purpose: &str, secret: &str) -> String {
        let mut map = self.ephemeral_secrets.lock();
        let ttl = Duration::from_secs(120);
        map.retain(|_, (_, _, created)| created.elapsed() <= ttl);
        let handle = uuid::Uuid::new_v4().to_string();
        map.insert(handle.clone(), (purpose.to_string(), secret.to_string(), Instant::now()));
        handle
    }

    pub fn take_ephemeral_secret(&self, purpose: &str, handle: &str) -> Option<String> {
        let mut map = self.ephemeral_secrets.lock();
        let ttl = Duration::from_secs(120);
        map.retain(|_, (_, _, created)| created.elapsed() <= ttl);
        let matches = map
            .get(handle)
            .is_some_and(|(p, _, created)| p == purpose && created.elapsed() <= ttl);
        if matches {
            map.remove(handle).map(|(_, secret, _)| secret)
        } else {
            None
        }
    }

    pub fn get_cached_timeline(&self, profile_id: &str, session_id: &str) -> Option<Value> {
        let key = (profile_id.to_string(), session_id.to_string());
        let hit = self.timeline_cache.read().get(&key).map(|(_, v)| v.clone());
        if let Some(hit) = hit {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            if let Some(slot) = self.timeline_cache.write().get_mut(&key) {
                slot.0 = tick;
            }
            return Some(hit);
        }
        // Disk fallback via LocalStore SQLite WAL so chat opens paint immediately after restarts.
        let scope = self.timeline_cache_scope(profile_id);
        let pref_key = format!("timeline_snap:{session_id}");
        let raw = {
            let store = self.local_store.lock();
            store
                .get_pref(&scope, &pref_key)
                .ok()
                .flatten()
                .or_else(|| {
                    if scope != profile_id {
                        store.get_pref(profile_id, &pref_key).ok().flatten()
                    } else {
                        None
                    }
                })
        }?;
        let mut parsed: Value = serde_json::from_str(&raw).ok()?;
        if let Some(obj) = parsed.as_object_mut() {
            obj.insert("historyVerified".to_string(), Value::Bool(false));
        }
        self.insert_ram_timeline_cache(key, parsed.clone());
        Some(parsed)
    }

    fn insert_ram_timeline_cache(&self, key: (String, String), snap: Value) {
        const MAX_RAM_TIMELINES: usize = 64;
        let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
        let mut cache = self.timeline_cache.write();
        if !cache.contains_key(&key) && cache.len() >= MAX_RAM_TIMELINES {
            if let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }
        cache.insert(key, (tick, snap));
    }

    fn persist_timeline_to_disk(&self, profile_id: &str, session_id: &str, snap: &Value) {
        const PERSISTED_TIMELINE_EVENTS: usize = 200;
        let mut to_store = snap.clone();
        if let Some(obj) = to_store.as_object_mut() {
            obj.insert("historyVerified".to_string(), Value::Bool(false));
            let trimmed_first_seq = if let Some(events) = obj.get_mut("events").and_then(|v| v.as_array_mut()) {
                if events.len() > PERSISTED_TIMELINE_EVENTS {
                    let drop_n = events.len() - PERSISTED_TIMELINE_EVENTS;
                    events.drain(0..drop_n);
                    Some(events.first().and_then(|e| e.get("seq")).cloned())
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(first_seq_opt) = trimmed_first_seq {
                obj.insert("has_more".to_string(), Value::Bool(true));
                obj.insert("hasMoreEvents".to_string(), Value::Bool(true));
                if let Some(first_seq) = first_seq_opt {
                    obj.insert("nextTimelineBefore".to_string(), first_seq);
                }
            }
        }
        let Ok(serialized) = serde_json::to_string(&to_store) else {
            return;
        };
        let scope = self.timeline_cache_scope(profile_id);
        let pref_key = format!("timeline_snap:{session_id}");
        let _ = self.local_store.lock().set_pref(&scope, &pref_key, &serialized);
    }

    pub fn set_cached_timeline(&self, profile_id: &str, session_id: &str, mut snap: Value) {
        compact_timeline_events_in_value(&mut snap);
        if let Some(obj) = snap.as_object_mut() {
            // load-bearing: cached copy is marked unverified until timeline:subscribe or timeline:open reconciles with the server.
            obj.insert("historyVerified".to_string(), Value::Bool(false));
        }
        self.persist_timeline_to_disk(profile_id, session_id, &snap);
        self.insert_ram_timeline_cache((profile_id.to_string(), session_id.to_string()), snap);
    }

    pub fn append_cached_timeline_event(
        &self,
        profile_id: &str,
        session_id: &str,
        event: &Value,
        flush_disk: bool,
    ) {
        const MAX_CACHED_EVENTS: usize = 500;
        let key = (profile_id.to_string(), session_id.to_string());
        // Hydrate from SQLite if not yet in RAM so live WS updates never leave disk stale.
        if !self.timeline_cache.read().contains_key(&key) {
            let _ = self.get_cached_timeline(profile_id, session_id);
        }
        let mut ev = event.clone();
        compact_tool_output_event(&mut ev);
        let snap_for_disk = {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            let mut cache = self.timeline_cache.write();
            let Some((slot_tick, existing)) = cache.get_mut(&key) else {
                return;
            };
            *slot_tick = tick;
            let Some(existing_obj) = existing.as_object_mut() else {
                return;
            };
            let ev_end_seq = ev
                .get("merged_through_seq")
                .and_then(|v| v.as_u64())
                .into_iter()
                .chain(ev.get("seq").and_then(|v| v.as_u64()))
                .max();
            if let Some(end_seq) = ev_end_seq {
                let prev = existing_obj.get("latest_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                let prev_queued_as_of = existing_obj
                    .get("queuedAsOfSeq")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(prev);
                existing_obj.insert("latest_seq".to_string(), json!(prev.max(end_seq)));
                // load-bearing: never advance queuedAsOfSeq without reducing queuedTurns on the
                // event, or reopening/promoting from cache skips turn_steered/turn_started and
                // resurrects already-consumed queued rows.
                if end_seq > prev_queued_as_of {
                    let turns = existing_obj
                        .entry("queuedTurns".to_string())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = turns.as_array_mut() {
                        reduce_cached_queued_turns_event(arr, &ev);
                    }
                    existing_obj.insert("queuedAsOfSeq".to_string(), json!(end_seq));
                }
            }
            let activity_edge = event_turn_activity(&ev);
            if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                let trimmed_first_seq = {
                    let events = existing_obj
                        .entry("events".to_string())
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(arr) = events.as_array_mut() {
                        if let Some(pos) = arr.iter().position(|e| e.get("seq").and_then(|v| v.as_u64()) == Some(seq)) {
                            let prev_end = arr[pos]
                                .get("merged_through_seq")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(seq)
                                .max(seq);
                            let next_end = ev_end_seq.unwrap_or(seq).max(seq);
                            if next_end >= prev_end {
                                arr[pos] = ev;
                            }
                        } else {
                            let insert_at = arr
                                .iter()
                                .rposition(|e| e.get("seq").and_then(|v| v.as_u64()).is_some_and(|s| s < seq))
                                .map(|idx| idx + 1)
                                .unwrap_or(0);
                            arr.insert(insert_at, ev);
                        }
                        if arr.len() > MAX_CACHED_EVENTS {
                            let drop_count = arr.len() - MAX_CACHED_EVENTS;
                            arr.drain(0..drop_count);
                            Some(arr.first().and_then(|e| e.get("seq")).cloned())
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(first_seq_opt) = trimmed_first_seq {
                    existing_obj.insert("has_more".to_string(), Value::Bool(true));
                    existing_obj.insert("hasMoreEvents".to_string(), Value::Bool(true));
                    if let Some(first_seq) = first_seq_opt {
                        existing_obj.insert("nextTimelineBefore".to_string(), first_seq);
                    }
                }
            }
            if let Some(running) = activity_edge {
                if let Some(sess_obj) = existing_obj.get_mut("session").and_then(|v| v.as_object_mut()) {
                    sess_obj.insert("running".to_string(), Value::Bool(running));
                }
            }
            existing_obj.insert("cachedAt".to_string(), json!(chrono::Utc::now().timestamp_millis()));
            flush_disk.then(|| existing.clone())
        };
        if let Some(snap) = snap_for_disk {
            self.persist_timeline_to_disk(profile_id, session_id, &snap);
        }
    }

    pub fn flush_cached_timeline_to_disk(&self, profile_id: &str, session_id: &str) {
        let key = (profile_id.to_string(), session_id.to_string());
        let snap = self.timeline_cache.read().get(&key).map(|(_, v)| v.clone());
        if let Some(s) = snap {
            self.persist_timeline_to_disk(profile_id, session_id, &s);
        }
    }

    pub fn merge_cached_timeline(&self, profile_id: &str, session_id: &str, after: u64, delta_snap: &Value) {
        const MAX_CACHED_EVENTS: usize = 500;
        let key = (profile_id.to_string(), session_id.to_string());
        if !self.timeline_cache.read().contains_key(&key) {
            let _ = self.get_cached_timeline(profile_id, session_id);
        }
        let persisted = {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            let mut cache = self.timeline_cache.write();
            let Some((slot_tick, existing)) = cache.get_mut(&key) else {
                return;
            };
            *slot_tick = tick;
            let existing_end_seq = existing
                .get("latest_seq")
                .and_then(|v| v.as_u64())
                .into_iter()
                .chain(
                    existing
                        .get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| json_events_max_end_seq(a)),
                )
                .max()
                .unwrap_or(0);
            // load-bearing: never splice a forward delta onto a cache entry whose tail stopped
            // before `after` (which would leave a silent hole in history).
            if existing_end_seq < after {
                cache.remove(&key);
                drop(cache);
                let scope = self.timeline_cache_scope(profile_id);
                let _ = self.local_store.lock().delete_pref(&scope, &format!("timeline_snap:{session_id}"));
                return;
            }
            let Some(existing_obj) = existing.as_object_mut() else {
                return;
            };
            let Some(delta_obj) = delta_snap.as_object() else {
                return;
            };

            let existing_rev = existing_obj
                .get("session")
                .and_then(|s| s.get("history_revision"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let delta_rev = delta_obj
                .get("session")
                .and_then(|s| s.get("history_revision"))
                .and_then(|v| v.as_u64())
                .unwrap_or(existing_rev);
            let delta_end_seq = delta_obj
                .get("latest_seq")
                .and_then(|v| v.as_u64())
                .into_iter()
                .chain(
                    delta_obj
                        .get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| json_events_max_end_seq(a)),
                )
                .max()
                .unwrap_or(after);
            let stale_http_session = delta_rev <= existing_rev && delta_end_seq < existing_end_seq;

            if !stale_http_session {
                if let Some(sess) = delta_obj.get("session") {
                    if !sess.is_null() {
                        let mut next_sess = sess.clone();
                        // If cached events at `existing_end_seq` already reflect a live WS
                        // activity edge (e.g. `turn_finished`) at the same seq, preserve it.
                        if delta_end_seq == existing_end_seq {
                            let existing_running = existing_obj
                                .get("session")
                                .and_then(|s| s.get("running"))
                                .and_then(|v| v.as_bool());
                            let cached_edge = existing_obj
                                .get("events")
                                .and_then(|v| v.as_array())
                                .and_then(|a| a.iter().rev().find_map(event_turn_activity));
                            if let (Some(edge), Some(obj)) = (cached_edge, next_sess.as_object_mut()) {
                                if existing_running == Some(edge) {
                                    obj.insert("running".to_string(), Value::Bool(edge));
                                }
                            }
                        }
                        existing_obj.insert("session".to_string(), next_sess);
                    }
                }
            }
            if let Some(total) = delta_obj.get("eventsTotal") {
                if !total.is_null() {
                    existing_obj.insert("eventsTotal".to_string(), total.clone());
                }
            }
            if let Some(latest) = delta_obj.get("latest_seq").and_then(|v| v.as_u64()) {
                let prev = existing_obj.get("latest_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                existing_obj.insert("latest_seq".to_string(), json!(prev.max(latest)));
            }

            if let Some(new_events) = delta_obj.get("events").and_then(|v| v.as_array()) {
                if !new_events.is_empty() {
                    let mut by_seq: std::collections::BTreeMap<u64, Value> = std::collections::BTreeMap::new();
                    let mut no_seq: Vec<Value> = Vec::new();
                    if let Some(prev_events) = existing_obj.get("events").and_then(|v| v.as_array()) {
                        for ev in prev_events {
                            if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                                by_seq.insert(seq, ev.clone());
                            } else {
                                no_seq.push(ev.clone());
                            }
                        }
                    }
                    for raw_ev in new_events {
                        let mut ev = raw_ev.clone();
                        compact_tool_output_event(&mut ev);
                        if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                            let replace = match by_seq.get(&seq) {
                                Some(prev) => {
                                    let prev_end = prev.get("merged_through_seq").and_then(|v| v.as_u64()).unwrap_or(seq).max(seq);
                                    let next_end = ev.get("merged_through_seq").and_then(|v| v.as_u64()).unwrap_or(seq).max(seq);
                                    next_end >= prev_end
                                }
                                None => true,
                            };
                            if replace {
                                by_seq.insert(seq, ev);
                            }
                        } else {
                            no_seq.push(ev);
                        }
                    }
                    let mut merged: Vec<Value> = by_seq.into_values().collect();
                    merged.extend(no_seq);
                    if merged.len() > MAX_CACHED_EVENTS {
                        let drop_count = merged.len() - MAX_CACHED_EVENTS;
                        merged.drain(0..drop_count);
                        existing_obj.insert("has_more".to_string(), Value::Bool(true));
                        existing_obj.insert("hasMoreEvents".to_string(), Value::Bool(true));
                        if let Some(first_seq) = merged.first().and_then(|e| e.get("seq")).cloned() {
                            existing_obj.insert("nextTimelineBefore".to_string(), first_seq);
                        }
                    }
                    existing_obj.insert("events".to_string(), Value::Array(merged));
                }
            }
            if let Some(qt) = delta_obj.get("queuedTurns").or_else(|| delta_obj.get("queued_turns")) {
                let mut turns = qt.as_array().cloned().unwrap_or_default();
                let mut as_of = delta_obj
                    .get("queuedAsOfSeq")
                    .and_then(|v| v.as_u64())
                    .or_else(|| delta_obj.get("latest_seq").and_then(|v| v.as_u64()))
                    .unwrap_or(after);
                // Fold any already-cached live WS events newer than the delta's queue cursor so
                // a slower background reconcile cannot resurrect a turn already steered/started.
                if let Some(events) = existing_obj.get("events").and_then(|v| v.as_array()) {
                    for ev in events {
                        let end_seq = ev
                            .get("merged_through_seq")
                            .and_then(|v| v.as_u64())
                            .into_iter()
                            .chain(ev.get("seq").and_then(|v| v.as_u64()))
                            .max()
                            .unwrap_or(0);
                        if end_seq > as_of {
                            reduce_cached_queued_turns_event(&mut turns, ev);
                            as_of = as_of.max(end_seq);
                        }
                    }
                }
                existing_obj.insert("queuedTurns".to_string(), Value::Array(turns));
                existing_obj.insert("queuedAsOfSeq".to_string(), json!(as_of));
            } else if let Some(as_of) = delta_obj.get("queuedAsOfSeq") {
                existing_obj.insert("queuedAsOfSeq".to_string(), as_of.clone());
            }
            existing_obj.insert("cachedAt".to_string(), json!(chrono::Utc::now().timestamp_millis()));
            existing.clone()
        };
        self.persist_timeline_to_disk(profile_id, session_id, &persisted);
    }

    /// Prepends a contiguous older history page into `timeline_cache` (bounded by `MAX_CACHED_EVENTS`)
    /// so reopening a chat or switching profiles does not re-trigger `Loading older messages`.
    pub fn prepend_cached_timeline(&self, profile_id: &str, session_id: &str, before: u64, older_page: &Value) {
        const MAX_CACHED_EVENTS: usize = 500;
        let key = (profile_id.to_string(), session_id.to_string());
        if !self.timeline_cache.read().contains_key(&key) {
            let _ = self.get_cached_timeline(profile_id, session_id);
        }
        let persisted = {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            let mut cache = self.timeline_cache.write();
            let Some((slot_tick, existing)) = cache.get_mut(&key) else {
                return;
            };
            let existing_before = existing
                .get("nextTimelineBefore")
                .and_then(|v| v.as_u64())
                .or_else(|| {
                    existing
                        .get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|e| e.get("seq"))
                        .and_then(|v| v.as_u64())
                });
            // load-bearing: only splice when the older page abuts the cached window's leading edge,
            // preventing a silent history hole if a concurrent replace moved the cached tail.
            if existing_before != Some(before) {
                return;
            }
            *slot_tick = tick;
            let Some(existing_obj) = existing.as_object_mut() else {
                return;
            };
            let Some(page_obj) = older_page.as_object() else {
                return;
            };

            let mut by_seq: std::collections::BTreeMap<u64, Value> = std::collections::BTreeMap::new();
            let mut no_seq: Vec<Value> = Vec::new();
            if let Some(older_events) = page_obj.get("events").and_then(|v| v.as_array()) {
                for raw_ev in older_events {
                    let mut ev = raw_ev.clone();
                    compact_tool_output_event(&mut ev);
                    if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                        if seq < before {
                            by_seq.insert(seq, ev);
                        }
                    } else {
                        no_seq.push(ev);
                    }
                }
            }
            if let Some(prev_events) = existing_obj.get("events").and_then(|v| v.as_array()) {
                for ev in prev_events {
                    if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                        let replace = match by_seq.get(&seq) {
                            Some(prev) => {
                                let prev_end = prev.get("merged_through_seq").and_then(|v| v.as_u64()).unwrap_or(seq).max(seq);
                                let next_end = ev.get("merged_through_seq").and_then(|v| v.as_u64()).unwrap_or(seq).max(seq);
                                next_end >= prev_end
                            }
                            None => true,
                        };
                        if replace {
                            by_seq.insert(seq, ev.clone());
                        }
                    } else {
                        no_seq.push(ev.clone());
                    }
                }
            }

            let mut merged: Vec<Value> = by_seq.into_values().collect();
            merged.extend(no_seq);
            let mut has_more = page_obj
                .get("has_more")
                .or_else(|| page_obj.get("hasMoreEvents"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let next_before = if merged.len() > MAX_CACHED_EVENTS {
                let drop_count = merged.len() - MAX_CACHED_EVENTS;
                merged.drain(0..drop_count);
                has_more = true;
                merged
                    .first()
                    .and_then(|e| e.get("seq"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else if has_more {
                page_obj
                    .get("next_semantic_before")
                    .filter(|v| !v.is_null())
                    .or_else(|| page_obj.get("next_before").filter(|v| !v.is_null()))
                    .or_else(|| page_obj.get("before").filter(|v| !v.is_null()))
                    .or_else(|| merged.first().and_then(|e| e.get("seq")))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };

            existing_obj.insert("events".to_string(), Value::Array(merged));
            existing_obj.insert("has_more".to_string(), Value::Bool(has_more));
            existing_obj.insert("hasMoreEvents".to_string(), Value::Bool(has_more));
            existing_obj.insert("nextTimelineBefore".to_string(), next_before);
            existing_obj.insert("cachedAt".to_string(), json!(chrono::Utc::now().timestamp_millis()));
            existing.clone()
        };
        self.persist_timeline_to_disk(profile_id, session_id, &persisted);
    }

    pub fn invalidate_cached_timeline(&self, profile_id: &str, session_id: &str) {
        self.timeline_cache
            .write()
            .remove(&(profile_id.to_string(), session_id.to_string()));
        let scope = self.timeline_cache_scope(profile_id);
        let pref_key = format!("timeline_snap:{session_id}");
        let store = self.local_store.lock();
        let _ = store.delete_pref(&scope, &pref_key);
        if scope != profile_id {
            let _ = store.delete_pref(profile_id, &pref_key);
        }
    }

    pub(crate) fn session_epoch(&self, pid: &str, sid: &str) -> u64 {
        self.session_deletions.read().get(&(pid.to_owned(), sid.to_owned())).copied().unwrap_or(0)
    }

    // Keep deletion mutually exclusive with the synchronous cache + subscription commit.
    // The network wait never holds this guard, and a different chat's deletion cannot cancel the read.
    pub(crate) fn session_read_guard(
        &self, pid: &str, sid: &str, epoch: u64,
    ) -> Result<parking_lot::RwLockReadGuard<'_, HashMap<(String, String), u64>>> {
        let guard = self.session_deletions.read();
        if guard.get(&(pid.to_owned(), sid.to_owned())).copied().unwrap_or(0) != epoch {
            return Err(anyhow!("Session deleted while loading timeline"));
        }
        Ok(guard)
    }

    fn session_revision(&self, pid: &str) -> u64 {
        self.session_revisions.lock().get(pid).copied().unwrap_or(0)
    }

    pub(crate) fn upsert_session_summary(&self, pid: &str, session: &Value) -> bool {
        let Some(sid) = session.get("id").and_then(Value::as_str).filter(|v| !v.is_empty()) else {
            return false;
        };
        let mut revisions = self.session_revisions.lock();
        {
            let mut runtimes = self.runtimes.write();
            let rt = runtimes.entry(pid.to_owned()).or_default();
            let unread = |s: &Value| usize::from(s["unread_count"].as_u64().unwrap_or(0) > 0);
            if let Some(row) = rt.sessions.iter_mut().find(|s| s["id"] == sid) {
                if row == session {
                    return false;
                }
                rt.cached_unread_count = rt.cached_unread_count.saturating_sub(unread(row));
                *row = session.clone();
            } else {
                rt.sessions.insert(0, session.clone());
            }
            rt.cached_unread_count += unread(session);
        }
        *revisions.entry(pid.to_owned()).or_default() += 1;
        if let Ok(parsed) = serde_json::from_value::<Session>(session.clone()) {
            let _ = self.local_store.lock().upsert_session(pid, &parsed);
        }
        true
    }

    pub fn remove_local_session(&self, pid: &str, sid: &str) {
        self.remove_local_sessions(pid, HashSet::from([sid.to_owned()]));
    }

    fn remove_local_sessions(&self, pid: &str, ids: HashSet<String>) {
        let mut revisions = self.session_revisions.lock();
        *revisions.entry(pid.to_owned()).or_default() += 1;
        {
            let mut runtimes = self.runtimes.write();
            let rt = runtimes.entry(pid.to_owned()).or_default();
            rt.sessions.retain(|s| !s["id"].as_str().is_some_and(|id| ids.contains(id)));
            rt.cached_unread_count = rt.sessions.iter().filter(|s| s["unread_count"].as_u64().unwrap_or(0) > 0).count();
        }
        self.persist_session_changes(pid, &[], ids);
    }

    fn persist_session_changes(&self, pid: &str, upserts: &[Session], deleted: HashSet<String>) {
        if !deleted.is_empty() {
            let mut epochs = self.session_deletions.write();
            let active = self.active_profile_id() == pid;
            for port in self.list_ports_for_profile(pid) {
                if deleted.contains(&port.session_id) {
                    self.stop_port_forward(pid, self.profile_generation(), &port.session_id, port.remote_port);
                }
            }
            for sid in &deleted {
                let key = (pid.to_owned(), sid.clone());
                *epochs.entry(key.clone()).or_default() += 1;
                self.warmed_chats.lock().remove(&key);
                self.files_refreshed_at.lock().remove(&key);
                self.disconnect_terminal(pid, sid);
                self.unsubscribe_session_ws_for_profile(pid, sid);
                self.invalidate_cached_timeline(pid, sid);
                if active {
                    self.browser_proxy.dispose_session(sid);
                }
            }
            let prefix = format!("{pid}|");
            self.etag_cache.lock().retain(|k, _| !(k.starts_with(&prefix) && k.contains("/api/sessions")));
        }
        if !upserts.is_empty() || !deleted.is_empty() {
            let ids: Vec<_> = deleted.into_iter().collect();
            if let Err(err) = self.local_store.lock().reconcile_sessions(pid, upserts, &ids) {
                tracing::warn!(%err, "Could not persist session list");
            }
        }
    }

    fn apply_session_list(&self, pid: &str, expected: u64, incoming: Option<Vec<Value>>, lsn: Option<u64>) -> bool {
        // The request may finish after a create/delete or a live summary. The revision check
        // and the SQLite + runtime updates must be serialized with those mutations.
        let mut revisions = self.session_revisions.lock();
        let revision = revisions.entry(pid.to_owned()).or_default();
        if *revision != expected {
            return false;
        }
        let disk = self.local_store.lock().list_sessions(pid).unwrap_or_default();
        let sessions = if let Some(rows) = incoming {
            let mut stale: HashMap<_, _> = disk.into_iter().map(|s| (s.id.clone(), s)).collect();
            let mut upserts = Vec::new();
            let mut live = HashSet::new();
            for row in &rows {
                let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) else { return false };
                live.insert(id);
                let previous = stale.remove(id);
                if let Ok(parsed) = serde_json::from_value::<Session>(row.clone()) {
                    if previous.as_ref() != Some(&parsed) {
                        upserts.push(parsed);
                    }
                }
            }
            let mut deleted: HashSet<_> = stale.into_keys().collect();
            if let Some(rt) = self.runtimes.read().get(pid) {
                deleted.extend(rt.sessions.iter().filter_map(|s| s["id"].as_str())
                    .filter(|sid| !live.contains(sid)).map(str::to_owned));
            }
            self.persist_session_changes(pid, &upserts, deleted);
            rows
        } else {
            disk.into_iter().filter_map(|s| serde_json::to_value(s).ok()).collect()
        };
        let mut runtimes = self.runtimes.write();
        let rt = runtimes.entry(pid.to_owned()).or_default();
        if let Some(lsn) = lsn {
            rt.server_global_lsn = lsn;
        }
        if rt.sessions == sessions {
            return false;
        }
        *revision += 1;
        rt.cached_unread_count = sessions.iter().filter(|s| s["unread_count"].as_u64().unwrap_or(0) > 0).count();
        rt.sessions = sessions;
        true
    }

    pub fn get_cached_canvas(&self, profile_id: &str, session_id: &str, name: &str) -> Option<Value> {
        self.canvas_cache
            .read()
            .get(&(profile_id.to_string(), session_id.to_string(), name.to_string()))
            .cloned()
    }

    pub fn set_cached_canvas(&self, profile_id: &str, session_id: &str, name: &str, val: Value) {
        self.canvas_cache
            .write()
            .insert((profile_id.to_string(), session_id.to_string(), name.to_string()), val);
    }

    pub fn invalidate_cached_canvas(&self, profile_id: &str, session_id: &str, name: &str) {
        self.canvas_cache
            .write()
            .remove(&(profile_id.to_string(), session_id.to_string(), name.to_string()));
    }

    pub fn set_active_hub_deploy_job(&self, job_id: String) {
        self.hub_deploy_cancel.store(false, Ordering::SeqCst);
        *self.active_hub_deploy_job_id.lock() = Some(job_id);
    }

    pub fn clear_active_hub_deploy_job(&self, job_id: &str) {
        let mut guard = self.active_hub_deploy_job_id.lock();
        if guard.as_deref() == Some(job_id) {
            *guard = None;
        }
    }

    pub fn active_hub_deploy_job_id(&self) -> Option<String> {
        self.active_hub_deploy_job_id.lock().clone()
    }

    pub fn request_hub_deploy_cancel(&self) {
        self.hub_deploy_cancel.store(true, Ordering::SeqCst);
    }

    pub fn is_hub_deploy_cancelled(&self) -> bool {
        self.hub_deploy_cancel.load(Ordering::SeqCst)
    }

    /// Resolves the hub root URL & token for cross-server / group-chat operations,
    /// stripping `/api/remote/<id>` from remote profile URLs per `electron/src/main/service.ts:5243-5355`.
    pub fn resolve_cross_server_endpoint(
        &self,
        profile_override: Option<&str>,
    ) -> Result<(String, String, StoredProfile)> {
        let profile = match profile_override {
            Some(pid) if !pid.is_empty() => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            _ => self.active_profile()?,
        };
        let norm = normalize_url(&profile.server_url);
        let stripped = strip_remote_proxy_suffix(&norm);
        if stripped != norm {
            let hub_token = self
                .profile_store
                .read()
                .active_profiles()
                .iter()
                .find(|p| normalize_url(&p.server_url) == stripped && !p.access_token.trim().is_empty())
                .map(|p| p.access_token.clone())
                .or_else(|| {
                    self.hub_profile()
                        .filter(|h| normalize_url(&h.server_url) == stripped && !h.access_token.trim().is_empty())
                        .map(|h| h.access_token)
                })
                .unwrap_or_else(|| profile.access_token.clone());
            Ok((stripped, hub_token, profile))
        } else {
            Ok((norm, profile.access_token.clone(), profile))
        }
    }

    pub async fn cross_server_json(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        let (base_url, token, _) = self.resolve_cross_server_endpoint(profile_override)?;
        let url = format!("{}{}", base_url.trim_end_matches('/'), path);
        let mut req = self.http.request(method, &url);
        if !token.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", token.trim()));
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
        if !status.is_success() {
            return Err(anyhow!("{}", Self::format_hub_error(status.as_u16(), &parsed)));
        }
        Ok(parsed)
    }

    /// Perform an authenticated JSON HTTP request against the active (or specified) Hub profile
    /// with optional extra headers and per-request timeout.
    pub async fn hub_json_with_options(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
        extra_headers: Option<&[(&str, &str)]>,
        timeout: Option<Duration>,
    ) -> Result<(u16, Value)> {
        let profile = match profile_override {
            Some(pid) => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            None => self.active_profile()?,
        };
        self.request_profile_json(&profile, method, path, body, auth_mode, extra_headers, timeout).await
    }

    pub(crate) async fn request_profile_json(
        &self,
        profile: &StoredProfile,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
        extra_headers: Option<&[(&str, &str)]>,
        timeout: Option<Duration>,
    ) -> Result<(u16, Value)> {
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.request(method, &url);
        if let Some(dur) = timeout {
            req = req.timeout(dur);
        }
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
        if let Some(headers) = extra_headers {
            for (k, v) in headers {
                req = req.header(*k, *v);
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

    /// Perform an authenticated JSON HTTP request against the active (or specified) Hub profile.
    pub async fn hub_json_with_status(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
    ) -> Result<(u16, Value)> {
        self.hub_json_with_options(profile_override, method, path, body, auth_mode, None, None)
            .await
    }

    pub async fn hub_json_with_timeout(
        &self,
        profile_override: Option<&str>,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        auth_mode: HubAuthMode,
        timeout: Duration,
    ) -> Result<Value> {
        let (status, parsed) = self
            .hub_json_with_options(profile_override, method, path, body, auth_mode, None, Some(timeout))
            .await?;
        if !(200..300).contains(&status) {
            return Err(anyhow!("{}", Self::format_hub_error(status, &parsed)));
        }
        Ok(parsed)
    }

    pub async fn hub_head_status(
        &self,
        profile_override: Option<&str>,
        path: &str,
        auth_mode: HubAuthMode,
    ) -> Result<u16> {
        let profile = match profile_override {
            Some(pid) => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            None => self.active_profile()?,
        };
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.head(&url);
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
        let resp = req.send().await.with_context(|| format!("HEAD request failed: {url}"))?;
        Ok(resp.status().as_u16())
    }

    pub async fn probe_health_with_token(&self, server_url: &str, token: &str) -> bool {
        let tok = token.trim();
        if tok.is_empty() {
            return false;
        }
        let url = format!("{}/api/health", server_url.trim_end_matches('/'));
        let Ok(resp) = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(5))
            .header("Authorization", format!("Bearer {tok}"))
            .header("X-AgentsDock-Token", tok)
            .send()
            .await
        else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        match resp.json::<Value>().await {
            Ok(v) => v.get("ok").and_then(|b| b.as_bool()) == Some(true),
            Err(_) => false,
        }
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

    /// ETag-revalidated GET returning cached JSON with 0 wire body bytes on HTTP 304
    /// (aligned with mobile `AgentServerClient.getRevalidated`).
    pub async fn hub_json_revalidated(
        &self,
        profile_override: Option<&str>,
        path: &str,
        auth_mode: HubAuthMode,
    ) -> Result<Value> {
        const MAX_ETAG_ENTRIES: usize = 64;
        let profile = match profile_override {
            Some(pid) => self
                .profile_by_id(pid)
                .ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
            None => self.active_profile()?,
        };
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let cache_key = format!("{}|{}", profile.id, url);
        let held_etag = {
            let mut map = self.etag_cache.lock();
            if let Some((etag, _, tick)) = map.get_mut(&cache_key) {
                *tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
                Some(etag.clone())
            } else {
                None
            }
        };

        let send_once = |inm: Option<&str>| {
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
            if let Some(tag) = inm {
                req = req.header("If-None-Match", tag);
            }
            req.send()
        };

        let mut resp = send_once(held_etag.as_deref())
            .await
            .with_context(|| format!("HTTP request failed: {url}"))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            if let Some(cached) = {
                let mut map = self.etag_cache.lock();
                map.get_mut(&cache_key).map(|(_, val, tick)| {
                    *tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
                    val.clone()
                })
            } {
                return Ok(cached);
            }
            // Cache entry was concurrently evicted; retry once unconditionally.
            if held_etag.is_some() {
                self.etag_cache.lock().remove(&cache_key);
                resp = send_once(None)
                    .await
                    .with_context(|| format!("HTTP request failed: {url}"))?;
            }
        }
        let status = resp.status();
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let text = resp.text().await.unwrap_or_default();
        let parsed = if text.trim().is_empty() || status == reqwest::StatusCode::NO_CONTENT {
            Value::Null
        } else {
            serde_json::from_str::<Value>(&text).unwrap_or_else(|_| Value::String(text))
        };
        if !status.is_success() {
            return Err(anyhow!("{}", Self::format_hub_error(status.as_u16(), &parsed)));
        }
        if let Some(tag) = etag {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            let mut map = self.etag_cache.lock();
            if !map.contains_key(&cache_key) && map.len() >= MAX_ETAG_ENTRIES {
                if let Some(oldest) = map.iter().min_by_key(|(_, (_, _, t))| *t).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
            map.insert(cache_key, (tag, parsed.clone(), tick));
        }
        Ok(parsed)
    }

    /// Fetches an on-demand compacted tool-output blob via `GET /api/blobs/:sha256` with
    /// gzip preservation, 512 KiB output cap, and 64-entry LRU cache (mobile parity).
    pub async fn fetch_blob_text(&self, sha256: &str) -> Result<Value> {
        const MAX_BLOB_TEXT_BYTES: usize = 512 * 1024;
        const MAX_BLOB_CACHE_ENTRIES: usize = 64;
        let normalized = sha256.trim().to_ascii_lowercase();
        if !agentsdock_core::sync::is_valid_sha256_hex(&normalized) {
            return Err(anyhow!("Invalid blob digest"));
        }
        let profile = self.active_profile()?;
        let cache_key = (profile.id.clone(), normalized.clone());
        if let Some(cached) = {
            let mut map = self.blob_cache.lock();
            map.get_mut(&cache_key).map(|(val, tick)| {
                *tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
                val.clone()
            })
        } {
            return Ok(cached);
        }
        let url = format!("{}/api/blobs/{normalized}", profile.server_url.trim_end_matches('/'));
        let mut req = self.http.get(&url).header("Accept", "text/plain");
        if !profile.access_token.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
        }
        let resp = req.send().await.with_context(|| format!("Blob fetch failed: {url}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let parsed = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| Value::String(text));
            return Err(anyhow!("{}", Self::format_hub_error(status.as_u16(), &parsed)));
        }
        let content_len = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok());
        if content_len.is_some_and(|len| len > MAX_BLOB_TEXT_BYTES * 4) {
            return Ok(json!({ "text": "", "truncated": true }));
        }
        let raw = resp.text().await.unwrap_or_default();
        let (text, truncated) = if raw.len() > MAX_BLOB_TEXT_BYTES {
            let mut end = MAX_BLOB_TEXT_BYTES;
            while end > 0 && !raw.is_char_boundary(end) {
                end -= 1;
            }
            (raw[..end].to_string(), true)
        } else {
            (raw, false)
        };
        let result = json!({ "text": text, "truncated": truncated });
        {
            let tick = self.cache_tick.fetch_add(1, Ordering::Relaxed);
            let mut map = self.blob_cache.lock();
            if !map.contains_key(&cache_key) && map.len() >= MAX_BLOB_CACHE_ENTRIES {
                if let Some(oldest) = map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
            map.insert(cache_key, (result.clone(), tick));
        }
        Ok(result)
    }

    /// Background ETag-revalidated `/files` hydration triggered when `timeline:open` used `skeleton=true`
    /// (which omits inline `files` from `GET /api/sessions/:id`).
    pub fn spawn_background_files_refresh(
        self: &Arc<Self>,
        profile_id: String,
        profile_gen: u64,
        session_id: String,
    ) {
        const FILES_REFRESH_TTL: Duration = Duration::from_secs(30);
        let key = (profile_id.clone(), session_id.clone());
        {
            let mut map = self.files_refreshed_at.lock();
            if map.get(&key).is_some_and(|t| t.elapsed() < FILES_REFRESH_TTL) {
                return;
            }
            map.insert(key, Instant::now());
        }
        let state = Arc::clone(self);
        tokio::spawn(async move {
            let path = format!("/api/sessions/{}/files?offset=0&limit=60", pct_encode(&session_id));
            let Ok(resp) = state
                .hub_json_revalidated(Some(&profile_id), &path, HubAuthMode::Bearer)
                .await
            else {
                return;
            };
            if state.profile_generation() != profile_gen || state.active_profile_id() != profile_id {
                return;
            }
            let files = resp.get("files").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let total = resp
                .get("total")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(files.len());
            if files.is_empty() && total == 0 {
                return;
            }
            let changed = {
                let mut cache = state.timeline_cache.write();
                if let Some((_, snap)) = cache.get_mut(&(profile_id.clone(), session_id.clone())) {
                    if let Some(obj) = snap.as_object_mut() {
                        let prev = obj.get("files").cloned().unwrap_or(Value::Null);
                        let next_val = Value::Array(files.clone());
                        let diff = prev != next_val || obj.get("filesTotal").and_then(|v| v.as_u64()) != Some(total as u64);
                        obj.insert("files".to_string(), next_val);
                        obj.insert("filesTotal".to_string(), json!(total));
                        diff
                    } else {
                        true
                    }
                } else {
                    true
                }
            };
            if changed {
                let ident = state.profile_by_id(&profile_id).and_then(|p| p.server_identity);
                state.emit(
                    "server:files",
                    json!({
                        "profileId": profile_id,
                        "profileGeneration": profile_gen,
                        "serverIdentity": ident,
                        "sessionId": session_id,
                        "files": files,
                        "total": total,
                    }),
                );
            }
        });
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
        self.hub_raw_media_request(profile_id, reqwest::Method::GET, path, range_header)
            .await
    }

    pub async fn hub_raw_media_request(
        &self,
        profile_id: &str,
        method: reqwest::Method,
        path: &str,
        range_header: Option<&str>,
    ) -> Result<(u16, HeaderMap, Bytes)> {
        let profile = self
            .profile_by_id(profile_id)
            .or_else(|| self.active_profile().ok())
            .ok_or_else(|| anyhow!("No profile for media request"))?;
        self.request_profile_media(&profile, method, path, range_header).await
    }

    pub(crate) async fn session_file_media(
        &self,
        profile_id: &str,
        generation: &str,
        path: &str,
        range: Option<&str>,
    ) -> Result<(u16, HeaderMap, Bytes)> {
        // WebKit reads MP4 atoms in serial 2–8 byte requests. Keep thumbnail probes small;
        // only read a playback-sized window once the player asks for actual frame data.
        const MAX_PROBE_REQUEST: u64 = 4096;
        const PROBE_BYTES: u64 = 64 * 1024;
        const PLAYBACK_BYTES: u64 = 2 * 1024 * 1024;
        const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
        const CACHE_BYTES: u64 = 64 * 1024 * 1024;
        let profile = self.bound_profile(profile_id)?;
        let closed = range.and_then(|r| r.strip_prefix("bytes="))
            .and_then(|spec| spec.split_once('-'))
            .filter(|(a, b)| a.bytes().chain(b.bytes()).all(|c| c.is_ascii_digit()))
            .and_then(|(a, b)| Some((a.parse::<u64>().ok()?, b.parse::<u64>().ok()?)))
            .filter(|&(a, b)| b >= a && b - a < PLAYBACK_BYTES);
        if range.is_some() && closed.is_none() {
            return self.request_profile_media(&profile, reqwest::Method::GET, path, range).await;
        }

        // Mirrored profiles can inherit new Hub credentials without changing generation.
        let source = MediaSource {
            profile_id: profile_id.to_owned(),
            server_url: profile.server_url.clone(),
            server_identity: profile.server_identity.clone(),
            token_hash: Sha256::digest(&profile.access_token).into(),
            generation: generation.to_owned(),
            path: path.to_owned(),
        };
        // Reserve the window before I/O so the thumbnail and dialog share one fetch.
        let window = {
            let mut windows = self.media_windows.lock();
            let hit = windows.iter().position(|w| w.source == source && match (w.range, closed) {
                (None, None) => true,
                (Some((first, last)), Some((start, end))) => first <= start && end <= last,
                _ => false,
            });
            let window = match hit {
                Some(index) => windows.remove(index).unwrap(),
                None => Arc::new(MediaWindow {
                    source,
                    range: closed.map(|(start, end)| {
                        let size = if end - start < MAX_PROBE_REQUEST { PROBE_BYTES } else { PLAYBACK_BYTES };
                        (start, start.saturating_add(size - 1))
                    }),
                    data: tokio::sync::Mutex::new(None),
                }),
            };
            windows.push_front(window.clone());
            // Charge in-flight entries too, retaining at most the previous 32 range windows.
            let mut reserved = 0;
            windows.retain(|w| {
                reserved += if w.range.is_some() { PLAYBACK_BYTES } else { MAX_FILE_BYTES };
                reserved <= CACHE_BYTES
            });
            window
        };
        let mut data = window.data.lock().await;
        let mut cached = data.take().filter(|c| c.expires > std::time::SystemTime::now());
        let mut disk_path = None;
        if cached.is_none() && generation == self.profile_generation().to_string() {
            let validated = self.runtimes.read().get(profile_id)
                .and_then(|rt| rt.health.as_ref())
                .and_then(|h| h["server_identity"].as_str())
                .is_some_and(|id| Some(id) == profile.server_identity.as_deref());
            if validated {
                disk_path = window.cache_path(&self.user_data_dir);
            }
            if let Some(path) = disk_path.clone() {
                cached = tokio::task::spawn_blocking(move || media_cache::Preview::read(&path).ok())
                    .await.unwrap_or_default();
            }
        }
        let (mut headers, bytes, total) = if let Some(hit) = cached {
            if hit.bytes.len() as u64 <= MAX_FILE_BYTES {
                *data = Some(hit.clone());
            }
            (hit.headers, hit.bytes, hit.total)
        } else {
            let expanded = window.range.map(|(first, last)| format!("bytes={first}-{last}"));
            let (status, headers, bytes) = self.request_profile_media(&profile, reqwest::Method::GET, path, expanded.as_deref()).await?;
            let total = match (window.range, status) {
                (None, 200) if !headers.contains_key("content-range") => bytes.len() as u64,
                (Some((first, last)), 206) => {
                    let content_range = headers.get("content-range").context("Missing media range")?.to_str()?;
                    let total = content_range.split_once('/').context("Missing media size")?.1.parse::<u64>()?;
                    let last = last.min(total.saturating_sub(1));
                    if total <= first || content_range != format!("bytes {first}-{last}/{total}")
                        || bytes.len() as u64 != last - first + 1
                    {
                        return Err(anyhow!("Inconsistent media range"));
                    }
                    total
                }
                _ => return Ok((status, headers, bytes)),
            };
            if let Some(expires) = media_cache::expiration(&headers) {
                let entry = media_cache::Preview { headers: headers.clone(), bytes: bytes.clone(), total, expires };
                if bytes.len() as u64 <= MAX_FILE_BYTES {
                    *data = Some(entry.clone());
                }
                if let Some(path) = disk_path.filter(|_| self.endpoint_matches(&profile)) {
                    // Keep the per-window lock until the atomic rename. Even a file too
                    // large for RAM can then satisfy a simultaneous dialog from disk.
                    let _ = tokio::task::spawn_blocking(move || entry.write(&path)).await;
                }
            }
            (headers, bytes, total)
        };
        if !self.endpoint_matches(&profile) {
            return Err(anyhow!("Media server changed"));
        }
        let (Some((start, end)), Some((first, _))) = (closed, window.range) else {
            return Ok((200, headers, bytes));
        };
        if start >= total {
            headers.insert("content-range", format!("bytes */{total}").parse()?);
            headers.insert("content-length", HeaderValue::from_static("0"));
            return Ok((416, headers, Bytes::new()));
        }
        let end = end.min(total - 1);
        let part = bytes.slice((start - first) as usize..=(end - first) as usize);
        headers.insert("content-range", format!("bytes {start}-{end}/{total}").parse()?);
        headers.insert("content-length", part.len().into());
        Ok((206, headers, part))
    }

    async fn request_profile_media(
        &self,
        profile: &StoredProfile,
        method: reqwest::Method,
        path: &str,
        range_header: Option<&str>,
    ) -> Result<(u16, HeaderMap, Bytes)> {
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let is_head = method == reqwest::Method::HEAD;
        let mut req = self.download_http.request(method, &url);
        if !profile.access_token.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
        }
        if let Some(r) = range_header {
            req = req.header("Range", r);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let has_content_encoding = resp.headers().get("content-encoding").is_some();
        let uncompressed_length = resp.headers().get("x-uncompressed-length").cloned();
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
            if key == "content-length" && has_content_encoding {
                continue;
            }
            for v in resp.headers().get_all(key) {
                if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_bytes(v.as_bytes())) {
                    out_headers.append(hn, hv);
                }
            }
        }
        let bytes = if is_head {
            if has_content_encoding {
                if let Some(len) = uncompressed_length {
                    out_headers.insert(HeaderName::from_static("content-length"), len);
                }
            }
            Bytes::new()
        } else {
            let body = resp.bytes().await?;
            if let Ok(len) = HeaderValue::from_str(&body.len().to_string()) {
                out_headers.insert(HeaderName::from_static("content-length"), len);
            }
            body
        };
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
        Ok(assemble_canvas_page(&shell, &vendor, javascript, &state, theme))
    }

    pub(crate) async fn pending_catalog(&self, profile: &StoredProfile, gen: u64) -> Result<Option<Value>> {
        let pending = self.runtimes.read().get(&profile.id)
            .filter(|rt| rt.last_bootstrap_gen == gen)
            .and_then(|rt| rt.pending_catalog.as_ref().map(watch::Sender::subscribe));
        let Some(mut pending) = pending else { return Ok(None) };
        // A refresh may otherwise return a null catalog after the renderer saw server:runtime.
        let _ = pending.changed().await;
        if self.profile_generation() != gen || !self.endpoint_matches(profile) {
            return Err(anyhow!("Server changed during model discovery"));
        }
        let runtimes = self.runtimes.read();
        let rt = runtimes.get(&profile.id).ok_or_else(|| anyhow!("Server removed during model discovery"))?;
        if rt.health.as_ref().and_then(|h| h["server_identity"].as_str()).is_some_and(|id| Some(id) != profile.server_identity.as_deref()) {
            return Err(anyhow!("Server changed during model discovery"));
        }
        Ok(Some(rt.runtime_catalog.clone().unwrap_or(Value::Null)))
    }

    pub(crate) fn accept_runtime_catalog(&self, profile: &StoredProfile, catalog: &Value) {
        let mut runtimes = self.runtimes.write();
        if let Some(rt) = runtimes.get_mut(&profile.id) {
            if rt.pending_catalog.take().is_some() {
                rt.last_bootstrap_at = Some(Instant::now());
            }
            rt.runtime_catalog = Some(catalog.clone());
        }
    }

    fn cached_bootstrap(&self) -> Option<Value> {
        const BOOTSTRAP_COALESCE_WINDOW: Duration = Duration::from_millis(2500);
        let pid = self.active_profile_id();
        let gen = self.profile_generation();
        let (health, sessions, jobs, catalog, order, shared) = {
            let runtimes = self.runtimes.read();
            let rt = runtimes.get(&pid)?;
            if rt.last_bootstrap_gen != gen || (rt.pending_catalog.is_none() && rt.last_bootstrap_at?.elapsed() >= BOOTSTRAP_COALESCE_WINDOW) {
                return None;
            }
            (rt.health.clone()?, rt.sessions.clone(), rt.jobs.clone(), rt.runtime_catalog.clone(),
                rt.folder_order.clone(), rt.shared_folder_order)
        };
        let selected = self.selected_session_id.read().clone();
        Some(json!({
            "storageFull": false,
            "settings": self.public_settings(),
            "mailHints": Value::Null,
            "health": health,
            "sessions": sessions,
            "jobs": jobs,
            "runtimeCatalog": catalog,
            "selectedSessionId": selected,
            "folderOrder": order,
            "sharedFolderOrder": shared,
            "collapsedFolders": self.get_scoped_preference(&pid, "collapsedFolders", json!([])),
            "archivedCollapsed": true,
            "activeProfileId": pid,
            "profiles": self.public_profiles(),
            "profileGeneration": gen,
        }))
    }

    /// Sync the active profile via ADK2 QUIC (falling back to HTTP `/api/sessions?summary=true`)
    /// and populate `ProfileBootstrapPayload` matching `electron/src/shared/types.ts`.
    pub async fn bootstrap_active(self: &Arc<Self>) -> Result<Value> {
        self.bootstrap_active_with_options(false).await
    }

    pub async fn bootstrap_active_with_options(
        self: &Arc<Self>,
        allow_recent_coalesce: bool,
    ) -> Result<Value> {
        if allow_recent_coalesce {
            self.pending_catalog(&self.active_profile()?, self.profile_generation()).await?;
            if let Some(snapshot) = self.cached_bootstrap() {
                return Ok(snapshot);
            }
        }
        self.bootstrap_profile(false).await
    }

    pub(crate) async fn bootstrap_window(self: &Arc<Self>) -> Result<Value> {
        // Two WebViews can start together. A switch to another server must never wait on this lock.
        let started = Instant::now();
        let _startup = self.startup.lock().await;
        let pid = self.active_profile_id();
        let shared = self.runtimes.read().get(&pid).is_some_and(|rt| {
            rt.pending_catalog.is_some() || rt.last_bootstrap_at.is_some_and(|at| at >= started)
        });
        if shared {
            if let Some(snapshot) = self.cached_bootstrap() {
                return Ok(snapshot);
            }
        }
        self.bootstrap_profile(true).await
    }

    pub(crate) async fn bootstrap_profile(self: &Arc<Self>, defer_catalog: bool) -> Result<Value> {
        const REMOTES_RECONCILE_TTL: Duration = Duration::from_secs(15);
        const QUIC_BACKOFF_INITIAL_SECS: u64 = 30;
        const QUIC_BACKOFF_MAX_SECS: u64 = 300;

        let mut profile = self.active_profile()?;
        let pid = profile.id.clone();
        let gen = self.profile_generation();

        let _interactive_guard = self.begin_interactive_op();
        let is_remote_proxy = profile.server_url.contains("/api/remote/");

        let session_revision = self.session_revision(&pid);
        let (prev_sessions, prev_lsn, quic_in_backoff, prev_quic_failures, remotes_reconcile_due) = {
            let rts = self.runtimes.read();
            let rt = rts.get(&pid);
            let prev_sessions = rt.map(|r| r.sessions.clone()).unwrap_or_default();
            let prev_lsn = if prev_sessions.is_empty() {
                0
            } else {
                rt.map(|r| r.server_global_lsn).unwrap_or(0)
            };
            let in_backoff = rt
                .and_then(|r| r.quic_backoff_until)
                .is_some_and(|until| Instant::now() < until);
            let failures = rt.map(|r| r.quic_consecutive_failures).unwrap_or(0);
            let hub_pid = self.hub_profile().map(|h| h.id);
            let last_rem = hub_pid
                .as_deref()
                .and_then(|hid| rts.get(hid))
                .and_then(|r| r.last_remotes_reconciled_at);
            let due = last_rem.is_none_or(|t| t.elapsed() >= REMOTES_RECONCILE_TTL);
            (prev_sessions, prev_lsn, in_backoff, failures, due)
        };

        let mut health: Option<Value>;
        let mut health_err: Option<String>;
        let mut quic_addr: Option<String> = None;
        let mut cert_fp: Option<String> = None;
        let mut server_version: Option<String> = None;
        let mut server_identity = profile.server_identity.clone();
        let mut skeleton_events_supported = false;
        let mut session_prefetch_supported = false;

        let catalog = async {
            let state = Arc::clone(self);
            let id = pid.clone();
            let mut fetch = async move {
                state.hub_json_revalidated(Some(&id), "/api/runtime/catalog", HubAuthMode::Bearer).await.ok()
            }.boxed();
            if defer_catalog {
                // Preserve fast catalogs in the first payload. Slow CLI discovery can finish after first paint.
                return tokio::time::timeout(Duration::from_millis(100), &mut fetch).await.map_err(|_| fetch);
            }
            Ok(fetch.await)
        };
        let (sessions_json, synced_lsn, quic_succeeded, quic_failed, jobs_res, folder_res, catalog_res) =
            if is_remote_proxy {
                // load-bearing: Hub-proxied `/api/remote/*` profiles never do loopback token
                // adoption or QUIC dialing, so fetch `/api/health` in the same concurrent batch
                // as sessions/jobs/folders/catalog to cut remote switch latency from 2 RTTs to 1.
                let remotes_fut = async {
                    if remotes_reconcile_due && self.reconcile_hub_remotes().await.is_ok() {
                        if let Some(hub) = self.hub_profile() {
                            let mut rts = self.runtimes.write();
                            rts.entry(hub.id).or_default().last_remotes_reconciled_at = Some(Instant::now());
                        }
                    }
                };
                let (health_res, sessions_res, jobs_res, folder_res, catalog_res, _) = tokio::join!(
                    self.hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer),
                    self.hub_json_revalidated(Some(&pid), "/api/sessions?summary=true", HubAuthMode::Bearer),
                    self.hub_json_revalidated(Some(&pid), "/api/jobs", HubAuthMode::Bearer),
                    self.hub_json_revalidated(Some(&pid), "/api/folders/order", HubAuthMode::Bearer),
                    catalog,
                    remotes_fut,
                );
                match health_res {
                    Ok(h) => {
                        health = Some(h);
                        health_err = None;
                    }
                    Err(e) => {
                        health = None;
                        health_err = Some(e.to_string());
                    }
                }
                if let Some(ref h) = health {
                    server_version = h
                        .get("server_version")
                        .or_else(|| h.get("version"))
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if let Some(id) = h.get("server_identity").and_then(|v| v.as_str()) {
                        server_identity = Some(id.to_string());
                        let mut store = self.profile_store.write();
                        if let Some(p) = store.active_profiles_mut().iter_mut().find(|p| p.id == pid) {
                            p.server_identity = Some(id.to_string());
                        }
                    }
                    let caps = h.get("capabilities");
                    skeleton_events_supported = caps
                        .and_then(|c| c.get("skeleton_events_v1"))
                        .and_then(|s| s.get("available"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    session_prefetch_supported = caps
                        .and_then(|c| c.get("session_prefetch_v1"))
                        .and_then(|s| s.get("available"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                }
                let sessions_json = sessions_res.ok().and_then(|v| v["sessions"].as_array().cloned());
                (sessions_json, prev_lsn, false, false, jobs_res, folder_res, catalog_res)
            } else {
                // 1. Fetch live /api/health (preserving HTTP 401/403 vs unreachable errors for UI status).
                // For a local loopback Hub (non-mirror, non-remote proxy), if the saved token is rejected
                // with 401/403 (e.g. after switching local port 7851->7850 or local Hub reinstall),
                // automatically probe local Hub env/token files and adopt a working token (Electron parity).
                let (h, herr) = match self
                    .hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer)
                    .await
                {
                    Ok(h) => (Some(h), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                health = h;
                health_err = herr;
                if health.is_none() && self.mirror_hub_url().is_none() {
                    let err_lower = health_err.as_deref().unwrap_or("").to_ascii_lowercase();
                    let auth_failed = err_lower.contains("401")
                        || err_lower.contains("403")
                        || err_lower.contains("unauthorized");
                    let host = extract_host(&profile.server_url).to_ascii_lowercase();
                    let is_local_loopback =
                        matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
                    if auth_failed && is_local_loopback {
                        let mut seen = std::collections::HashSet::new();
                        seen.insert(profile.access_token.trim().to_string());
                        for path_str in self.hub_local_token_files() {
                            if let Some(candidate) = read_token_file(&PathBuf::from(&path_str)) {
                                if !seen.insert(candidate.clone()) {
                                    continue;
                                }
                                if self.probe_health_with_token(&profile.server_url, &candidate).await {
                                    let _ = self.upsert_profile(
                                        Some(&pid),
                                        &json!({ "accessToken": candidate, "serverSetupComplete": true }),
                                        false,
                                    );
                                    self.copy_hub_token_to_remotes(&profile.server_url, &candidate);
                                    if let Ok(refreshed) = self.active_profile() {
                                        profile = refreshed;
                                    }
                                    match self
                                        .hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer)
                                        .await
                                    {
                                        Ok(h) => {
                                            health = Some(h);
                                            health_err = None;
                                        }
                                        Err(e) => {
                                            health_err = Some(e.to_string());
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some(ref h) = health {
                    server_version = h
                        .get("server_version")
                        .or_else(|| h.get("version"))
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    if let Some(id) = h.get("server_identity").and_then(|v| v.as_str()) {
                        server_identity = Some(id.to_string());
                        let mut store = self.profile_store.write();
                        if let Some(p) = store.active_profiles_mut().iter_mut().find(|p| p.id == pid) {
                            p.server_identity = Some(id.to_string());
                        }
                    }
                    let caps = h.get("capabilities");
                    skeleton_events_supported = caps
                        .and_then(|c| c.get("skeleton_events_v1"))
                        .and_then(|s| s.get("available"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    session_prefetch_supported = caps
                        .and_then(|c| c.get("session_prefetch_v1"))
                        .and_then(|s| s.get("available"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(q) = caps.and_then(|c| c.get("adk2_quic_v1")) {
                        let available = q.get("available").and_then(|v| v.as_bool()).unwrap_or(true);
                        let qport = q
                            .get("quic_port")
                            .or_else(|| q.get("port"))
                            .and_then(|v| v.as_u64())
                            .filter(|&p| p > 0 && p <= 65535);
                        let fp = q
                            .get("cert_fingerprint_sha256")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from);
                        if available {
                            if let Some(port) = qport {
                                let host = extract_host(&profile.server_url);
                                let quic_host = if host == "::1" || host == "[::1]" || host == "localhost" {
                                    "127.0.0.1"
                                } else {
                                    host.as_str()
                                };
                                if !quic_host.is_empty() {
                                    quic_addr = Some(format!("{quic_host}:{port}"));
                                }
                            }
                            cert_fp = fp;
                        }
                    }
                }

                let should_reconcile_remotes = health.is_some() && remotes_reconcile_due;

                // 2. Concurrently fetch sessions (ADK2 QUIC delta or ETag-revalidated HTTP summary),
                //    jobs, folder order, runtime catalog, and (when due) hub remote registry.
                let sessions_fut = async {
                    let http = async {
                        self.hub_json_revalidated(Some(&pid), "/api/sessions?summary=true", HubAuthMode::Bearer)
                            .await.ok().and_then(|v| v["sessions"].as_array().cloned())
                    };
                    tokio::pin!(http);
                    let mut http_failed = false;
                    let mut sessions_json: Vec<Value> = Vec::new();
                    let mut synced_lsn = prev_lsn;
                    let mut quic_failed = false;
                    let mut quic_succeeded = false;

                    if !quic_in_backoff {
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
                            // A TCP-only tunnel still advertises the Hub's UDP port. Give fast QUIC
                            // a head start, then let either transport succeed without issuing two GETs.
                            const QUIC_HEAD_START: Duration = Duration::from_millis(250);
                            let quic = self.quic_client.sync_quic_delta_any_addr(&core_profile, qaddr, prev_lsn, Vec::new());
                            tokio::pin!(quic);
                            let result = tokio::select! {
                                biased;
                                result = &mut quic => result,
                                rows = async {
                                    tokio::time::sleep(QUIC_HEAD_START).await;
                                    http.as_mut().await
                                } => {
                                    if rows.is_some() {
                                        return (rows, prev_lsn, false, true);
                                    }
                                    http_failed = true;
                                    quic.await
                                }
                            };
                            match result {
                                Ok((_addr, delta)) => {
                                    quic_succeeded = true;
                                    synced_lsn = delta.server_global_lsn;
                                    let mut by_id: HashMap<String, Value> = if prev_lsn > 0 {
                                        prev_sessions
                                            .iter()
                                            .filter_map(|s| {
                                                s.get("id")
                                                    .and_then(|v| v.as_str())
                                                    .map(|id| (id.to_string(), s.clone()))
                                            })
                                            .collect()
                                    } else {
                                        HashMap::new()
                                    };
                                    for del_id in &delta.session_deletes {
                                        by_id.remove(del_id);
                                    }
                                    for raw in delta.session_upserts_json {
                                        let row = serde_json::from_slice::<Value>(&raw).ok();
                                        let Some(v) = row.filter(|s| s["id"].as_str().is_some_and(|id| !id.is_empty())) else {
                                            // An incomplete snapshot cannot authorize deleting missing rows.
                                            quic_succeeded = false;
                                            quic_failed = true;
                                            synced_lsn = prev_lsn;
                                            break;
                                        };
                                        by_id.insert(v["id"].as_str().unwrap().to_owned(), v);
                                    }
                                    sessions_json.extend(by_id.into_values());
                                    sessions_json.sort_by(|a, b| {
                                        let bu = b.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
                                        let au = a.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
                                        bu.cmp(au)
                                    });
                                }
                                Err(_) => {
                                    quic_failed = true;
                                }
                            }
                        }
                    }
                    let sessions_json = if quic_succeeded {
                        // LSN zero is an authoritative full snapshot with no deletion tombstones.
                        Some(sessions_json)
                    } else if http_failed {
                        None
                    } else {
                        http.await
                    };
                    (sessions_json, synced_lsn, quic_succeeded, quic_failed)
                };

                let remotes_fut = async {
                    if should_reconcile_remotes {
                        let _ = self.reconcile_hub_remotes().await;
                        if let Some(hub) = self.hub_profile() {
                            let mut rts = self.runtimes.write();
                            rts.entry(hub.id).or_default().last_remotes_reconciled_at = Some(Instant::now());
                        }
                    }
                };

                let ((sessions_json, synced_lsn, quic_succeeded, quic_failed), jobs_res, folder_res, catalog_res, _) =
                    tokio::join!(
                        sessions_fut,
                        self.hub_json_revalidated(Some(&pid), "/api/jobs", HubAuthMode::Bearer),
                        self.hub_json_revalidated(Some(&pid), "/api/folders/order", HubAuthMode::Bearer),
                        catalog,
                        remotes_fut,
                    );
                (sessions_json, synced_lsn, quic_succeeded, quic_failed, jobs_res, folder_res, catalog_res)
            };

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
                let saved = self.get_scoped_preference(&pid, "folderOrder", json!([]));
                (serde_json::from_value::<Vec<String>>(saved).unwrap_or_default(), false)
            }
        };
        let (runtime_catalog, pending) = match catalog_res {
            Ok(cat) => (cat, None),
            Err(fetch) if health.is_none() => (fetch.await, None),
            Err(mut fetch) => match fetch.as_mut().now_or_never() {
                Some(cat) => (cat, None),
                None => (None, Some(fetch)),
            },
        };
        if self.profile_generation() != gen || self.active_profile_id() != pid {
            return Err(anyhow!("Server changed during bootstrap"));
        }
        self.apply_session_list(&pid, session_revision, sessions_json, Some(synced_lsn));

        let (catalog_done, catalog_waiter) = watch::channel(());
        let conn_state = if health.is_some() { "online" } else { "cached" }.to_string();
        let last_conn_error = if health.is_some() {
            None
        } else {
            Some(health_err.unwrap_or_else(|| "Server unreachable".to_string()))
        };
        {
            let mut rts = self.runtimes.write();
            let rt = rts.entry(pid.clone()).or_default();
            rt.connection_state = conn_state.clone();
            rt.last_connection_error = last_conn_error.clone();
            rt.server_version = server_version;
            rt.health = health.clone();
            rt.quic_addr = quic_addr;
            rt.cert_fingerprint_sha256 = cert_fp;
            rt.skeleton_events_supported = skeleton_events_supported;
            rt.session_prefetch_supported = session_prefetch_supported;
            if quic_succeeded {
                rt.quic_consecutive_failures = 0;
                rt.quic_backoff_until = None;
            } else if quic_failed {
                let next_failures = prev_quic_failures.saturating_add(1);
                let shift = next_failures.saturating_sub(1).min(4);
                let secs = (QUIC_BACKOFF_INITIAL_SECS << shift).min(QUIC_BACKOFF_MAX_SECS);
                rt.quic_consecutive_failures = next_failures;
                rt.quic_backoff_until = Some(Instant::now() + Duration::from_secs(secs));
            }
            rt.jobs = jobs.clone();
            rt.pending_catalog = pending.as_ref().map(|_| catalog_done);
            rt.runtime_catalog = runtime_catalog.clone();
            rt.folder_order = folder_order.clone();
            rt.shared_folder_order = shared_folder_order;
            rt.last_bootstrap_at = Some(Instant::now());
            rt.last_bootstrap_gen = gen;
        }
        self.persist_profiles();

        // Emit connection & profiles events so the renderer flips straight to live online state.
        let mut conn_payload = json!({
            "profileId": pid,
            "profileGeneration": gen,
            "serverIdentity": server_identity,
            "connected": health.is_some(),
            "connectionState": conn_state,
            "health": health,
        });
        if let Some(ref err) = last_conn_error {
            conn_payload["error"] = Value::String(err.clone());
        }
        self.emit("server:connection", conn_payload);
        self.emit_profiles_snapshot();
        self.spawn_hub_event_stream();
        self.schedule_single_degraded_runtime_recheck(&pid, gen, server_identity.clone(), health.is_some(),
            runtime_catalog.as_ref(), pending.map(|fetch| (fetch, catalog_waiter)));
        if health.is_some() && session_prefetch_supported {
            self.spawn_chat_warmer();
        }

        let collapsed = self.get_scoped_preference(&pid, "collapsedFolders", json!([]));
        let selected = self.selected_session_id.read().clone();
        Ok(json!({
            "storageFull": false,
            "settings": self.public_settings(),
            "mailHints": Value::Null,
            "health": health,
            "sessions": self.get_runtime_sessions(&pid),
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

    pub(crate) async fn refresh_codex_session_catalog(&self, profile: &StoredProfile, gen: u64, sid: &str) -> Result<()> {
        // Summary responses can omit models, and the server default can now be a different endpoint.
        let pid = &profile.id;
        let path = format!("/api/sessions/{}?limit=1", pct_encode(sid));
        let page = self.hub_json(Some(pid), reqwest::Method::GET, &path, None, HubAuthMode::Bearer).await?;
        if self.profile_generation() != gen || self.active_profile_id() != *pid || !self.endpoint_matches(profile) {
            return Err(anyhow!("Server profile changed during model discovery"));
        }
        let detail = &page["session"];
        let catalog = &detail["codex_provider_catalog"];
        if detail["id"] != sid || detail["codex_provider"] != "custom" || !catalog["credential_id"].is_string() {
            return Ok(());
        }
        // Merge only the catalog under the same lock as live updates. Never reinsert a deleted chat.
        let mut revisions = self.session_revisions.lock();
        let updated = {
            let mut runtimes = self.runtimes.write();
            let Some(rt) = runtimes.get_mut(pid) else { return Ok(()) };
            let Some(row) = rt.sessions.iter_mut().find(|s| s["id"] == sid) else { return Ok(()) };
            let current = &row["codex_provider_catalog"];
            if row["codex_provider"] != "custom" || current["credential_id"] != catalog["credential_id"]
                || current["base_url"] != catalog["base_url"] || current == catalog {
                return Ok(());
            }
            row["codex_provider_catalog"] = catalog.clone();
            row.clone()
        };
        *revisions.entry(pid.to_owned()).or_default() += 1;
        if let Ok(session) = serde_json::from_value::<Session>(updated) {
            let _ = self.local_store.lock().upsert_session(pid, &session);
        }
        self.emit("server:sessions", json!({
            "profileId": pid, "profileGeneration": gen, "serverIdentity": profile.server_identity,
            "sessions": self.get_runtime_sessions(pid),
        }));
        Ok(())
    }

    pub(crate) async fn reconcile_summary_list(&self, profile: &StoredProfile, gen: u64, emit: bool) -> Result<()> {
        let pid = &profile.id;
        let revision = self.session_revision(pid);
        let response = self.hub_json_revalidated(Some(pid), "/api/sessions?summary=true", HubAuthMode::Bearer).await?;
        if self.profile_generation() != gen || self.active_profile_id() != *pid || !self.endpoint_matches(profile) {
            return Err(anyhow!("Server profile changed during list reconciliation"));
        }
        let sessions = response["sessions"].as_array().ok_or_else(|| anyhow!("Missing sessions list"))?;
        if self.apply_session_list(pid, revision, Some(sessions.clone()), None) && emit {
            self.sync_runtime_health_from_sessions(pid, gen, sessions, true);
            self.emit("server:sessions", json!({
                "profileId": pid, "profileGeneration": gen, "serverIdentity": profile.server_identity,
                "sessions": self.get_runtime_sessions(pid),
            }));
        }
        Ok(())
    }

    /// Connect live real-time event streams to the active Hub: runs `/api/session-summaries/events`
    /// WebSocket (for folder_order, jobs_changed, group_chat_summary/deleted, session summaries),
    /// activating ADK2 QUIC push only as a failover while the WebSocket is unavailable so normal
    /// operation avoids redundant QUIC connections, duplicate session fetches, and idle wakeups.
    pub fn spawn_hub_event_stream(self: &Arc<Self>) {
        if let Some(old) = self.hub_ws_abort.lock().take() {
            old.abort();
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum WsLinkState {
            Connecting,
            Connected,
            Failed,
        }
        const STABLE_CONN_SECS: u64 = 10;
        const WS_RETRY_INITIAL_MS: u64 = 500;
        const QUIC_RETRY_INITIAL_MS: u64 = 1_000;
        const QUIC_RETRY_MAX_MS: u64 = 30_000;

        let state = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let (ws_state_tx, ws_state_rx) = watch::channel(WsLinkState::Connecting);
            let state_quic = Arc::clone(&state);
            let mut quic_power_rx = state_quic.power_suspended_tx.subscribe();
            let mut quic_ws_rx = ws_state_rx;
            let quic_loop = async move {
                let mut backoff_ms = QUIC_RETRY_INITIAL_MS;
                loop {
                    if *quic_power_rx.borrow() {
                        if quic_power_rx.wait_for(|&s| !s).await.is_err() {
                            break;
                        }
                        backoff_ms = QUIC_RETRY_INITIAL_MS;
                        continue;
                    }
                    if *quic_ws_rx.borrow() != WsLinkState::Failed {
                        tokio::select! {
                            res = quic_ws_rx.wait_for(|&s| s == WsLinkState::Failed) => {
                                if res.is_err() { break; }
                            }
                            res = quic_power_rx.changed() => {
                                if res.is_err() { break; }
                            }
                        }
                        backoff_ms = QUIC_RETRY_INITIAL_MS;
                        continue;
                    }
                    let Ok(profile) = state_quic.active_profile() else {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                                backoff_ms = (backoff_ms * 2).min(QUIC_RETRY_MAX_MS);
                            }
                            res = quic_ws_rx.changed() => {
                                if res.is_err() { break; }
                                backoff_ms = QUIC_RETRY_INITIAL_MS;
                            }
                            res = quic_power_rx.changed() => {
                                if res.is_err() { break; }
                                backoff_ms = QUIC_RETRY_INITIAL_MS;
                            }
                        }
                        continue;
                    };
                    let pid = profile.id.clone();
                    let gen = state_quic.profile_generation();
                    let (qaddr_opt, cert_fp_opt) = state_quic.profile_quic_target(&pid);
                    let Some(qaddr) = qaddr_opt.filter(|s| !s.trim().is_empty()) else {
                        // No QUIC endpoint advertised for this profile: sleep passively until
                        // WS state changes or `spawn_hub_event_stream` restarts on reconnect.
                        tokio::select! {
                            res = quic_ws_rx.changed() => {
                                if res.is_err() { break; }
                            }
                            res = quic_power_rx.changed() => {
                                if res.is_err() { break; }
                            }
                        }
                        continue;
                    };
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
                    let opened_at = Instant::now();
                    let mut was_connected = false;
                    if let Ok((_addr, mut push_stream)) = state_quic
                        .quic_client
                        .open_quic_push_stream_any_addr(&core_profile, &qaddr, Vec::new(), true, 0)
                        .await
                    {
                        was_connected = true;
                        loop {
                            let ev = tokio::select! {
                                _ = quic_ws_rx.wait_for(|&s| s != WsLinkState::Failed) => break,
                                _ = quic_power_rx.wait_for(|&s| s) => break,
                                next = push_stream.recv() => match next {
                                    Ok(Some(ev)) => ev,
                                    _ => break,
                                }
                            };
                            if state_quic.profile_generation() != gen || state_quic.active_profile_id() != pid {
                                break;
                            }
                            match ev.kind.as_str() {
                                "session_summary" | "global_lsn" => {
                                    let _ = state_quic.reconcile_summary_list(&profile, gen, true).await;
                                }
                                // load-bearing: session-scoped timeline events flow through `subscribe_session_ws`
                                // with `activeSession` & `activeRunId`; never emit unscoped `timeline_event` frames here.
                                _ => {}
                            }
                        }
                    }
                    if was_connected && opened_at.elapsed() >= Duration::from_secs(STABLE_CONN_SECS) {
                        backoff_ms = QUIC_RETRY_INITIAL_MS;
                    }
                    if *quic_power_rx.borrow() || *quic_ws_rx.borrow() != WsLinkState::Failed {
                        continue;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                            backoff_ms = (backoff_ms * 2).min(QUIC_RETRY_MAX_MS);
                        }
                        res = quic_ws_rx.changed() => {
                            if res.is_err() { break; }
                            backoff_ms = QUIC_RETRY_INITIAL_MS;
                        }
                        res = quic_power_rx.changed() => {
                            if res.is_err() { break; }
                            backoff_ms = QUIC_RETRY_INITIAL_MS;
                        }
                    }
                }
            };

            let state_ws = Arc::clone(&state);
            let mut ws_power_rx = state_ws.power_suspended_tx.subscribe();
            let ws_loop = async move {
                let mut backoff_ms = WS_RETRY_INITIAL_MS;
                let mut needs_health_reconcile = false;
                loop {
                    if *ws_power_rx.borrow() {
                        needs_health_reconcile = true;
                        let _ = ws_state_tx.send_replace(WsLinkState::Connecting);
                        if ws_power_rx.wait_for(|&s| !s).await.is_err() {
                            break;
                        }
                        backoff_ms = WS_RETRY_INITIAL_MS;
                        continue;
                    }
                    let Ok(mut profile) = state_ws.bound_profile(&state_ws.active_profile_id()) else {
                        let _ = ws_state_tx.send_replace(WsLinkState::Failed);
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                                backoff_ms = (backoff_ms * 2).min(WS_RETRY_MAX_MS);
                            }
                            res = ws_power_rx.changed() => {
                                if res.is_err() { break; }
                                backoff_ms = WS_RETRY_INITIAL_MS;
                            }
                        }
                        continue;
                    };
                    let pid = profile.id.clone();
                    let gen = state_ws.profile_generation();
                    let ws_url = http_to_ws_url(&profile.server_url, "/api/session-summaries/events", &profile.access_token);
                    let mut was_connected = false;
                    let mut opened_at = Instant::now();
                    if let Ok(mut req) = ws_url.into_client_request() {
                        let proto_header = ws_protocol_header(
                            &[
                                "agentsdock-session-summaries-v4",
                                "agentsdock-session-summaries-v3",
                                "agentsdock-session-summaries-v2",
                                "agentsdock-session-summaries-v1",
                            ],
                            &profile.access_token,
                        );
                        if let Ok(hv) = HeaderValue::from_str(&proto_header) {
                            req.headers_mut().insert("Sec-WebSocket-Protocol", hv);
                        }
                        if !profile.access_token.trim().is_empty() {
                            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", profile.access_token.trim())) {
                                req.headers_mut().insert("Authorization", hv);
                            }
                        }
                        let connected = async {
                            let (ws, _) = tokio::time::timeout(WS_HANDSHAKE_TIMEOUT, tokio_tungstenite::connect_async(req))
                                .await.ok()?.ok()?;
                            if needs_health_reconcile {
                                // Never apply a replacement server's list to the previous server's cache.
                                let health = state_ws.hub_json(Some(&pid), reqwest::Method::GET, "/api/health", None, HubAuthMode::Bearer)
                                    .await.ok()?;
                                let identity = health.get("server_identity").and_then(Value::as_str);
                                if state_ws.profile_generation() != gen || state_ws.active_profile_id() != pid
                                    || !state_ws.endpoint_matches(&profile)
                                    || (profile.server_identity.is_some() && profile.server_identity.as_deref() != identity)
                                {
                                    return None;
                                }
                                if profile.server_identity.is_none() {
                                    profile.server_identity = identity.map(String::from);
                                }
                                if state_ws.get_runtime_health(&pid).as_ref() != Some(&health) {
                                    state_ws.set_runtime_health(&pid, health.clone());
                                    state_ws.emit("server:connection", json!({
                                        "profileId": pid, "profileGeneration": gen, "serverIdentity": profile.server_identity,
                                        "connected": true, "connectionState": "online", "health": health,
                                    }));
                                }
                            }
                            // A delete can land between the bootstrap snapshot and subscribing.
                            // Revalidate once after the upgrade, including the initial connection.
                            let bootstrapped = state_ws.runtimes.read().get(&pid)
                                .is_some_and(|rt| rt.health.is_some() && rt.last_bootstrap_at.is_some() && rt.last_bootstrap_gen == gen);
                            if needs_health_reconcile || bootstrapped {
                                state_ws.reconcile_summary_list(&profile, gen, true).await.ok()?;
                            }
                            Some(ws)
                        }.await;
                        if let Some(mut ws) = connected {
                            was_connected = true;
                            opened_at = Instant::now();
                            let _ = ws_state_tx.send_replace(WsLinkState::Connected);
                            const SESSIONS_COALESCE_MS: u64 = 80;
                            let mut sessions_dirty = false;
                            let mut sessions_flush_at: Option<tokio::time::Instant> = None;
                            let mut deleted = HashSet::new();
                            let flush_sessions = |deleted: &mut HashSet<String>| {
                                if !deleted.is_empty() {
                                    state_ws.remove_local_sessions(&pid, std::mem::take(deleted));
                                }
                                let pid = pid.as_str();
                                let ident = state_ws.profile_by_id(pid).and_then(|p| p.server_identity);
                                let snapshot = {
                                    let rts = state_ws.runtimes.read();
                                    rts.get(pid).map(|r| r.sessions.clone()).unwrap_or_default()
                                };
                                state_ws.emit(
                                    "server:sessions",
                                    json!({
                                        "profileId": pid,
                                        "profileGeneration": gen,
                                        "serverIdentity": ident,
                                        "sessions": snapshot,
                                    }),
                                );
                            };
                            loop {
                                let msg_res = tokio::select! {
                                    _ = ws_power_rx.wait_for(|&s| s) => {
                                        if sessions_dirty {
                                            flush_sessions(&mut deleted);
                                        }
                                        break;
                                    }
                                    _ = async {
                                        if let Some(deadline) = sessions_flush_at {
                                            tokio::time::sleep_until(deadline).await;
                                        } else {
                                            std::future::pending::<()>().await;
                                        }
                                    } => {
                                        sessions_flush_at = None;
                                        if sessions_dirty {
                                            sessions_dirty = false;
                                            if state_ws.profile_generation() == gen && state_ws.active_profile_id() == pid {
                                                flush_sessions(&mut deleted);
                                            }
                                        }
                                        continue;
                                    }
                                    next = ws.next() => match next {
                                        Some(m) => m,
                                        None => {
                                            if sessions_dirty && state_ws.profile_generation() == gen && state_ws.active_profile_id() == pid {
                                                flush_sessions(&mut deleted);
                                            }
                                            break;
                                        }
                                    }
                                };
                                if state_ws.profile_generation() != gen || state_ws.active_profile_id() != pid {
                                    break;
                                }
                                let txt = match msg_res {
                                    Ok(WsMessage::Ping(payload)) => {
                                        let _ = ws.send(WsMessage::Pong(payload)).await;
                                        continue;
                                    }
                                    Ok(WsMessage::Pong(_)) | Ok(WsMessage::Binary(_)) => continue,
                                    Ok(WsMessage::Close(_)) | Err(_) => {
                                        if sessions_dirty && state_ws.profile_generation() == gen && state_ws.active_profile_id() == pid {
                                            flush_sessions(&mut deleted);
                                        }
                                        break;
                                    }
                                    Ok(WsMessage::Text(t)) => t,
                                    _ => continue,
                                };
                                let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                                let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                let packet_identity = val.get("server_identity").and_then(Value::as_str);
                                let ident = &profile.server_identity;
                                let wrong_server = match (ident.as_deref(), packet_identity) {
                                    (Some(expected), Some(incoming)) => expected != incoming,
                                    _ => kind == "session_deleted",
                                };
                                if wrong_server || !state_ws.endpoint_matches(&profile) {
                                    // Reconnect through health validation before trusting any new membership.
                                    break;
                                }
                                match kind {
                                    "session_summary" => {
                                        if let Some(sess) = val.get("session") {
                                            if let Some(sid) = sess["id"].as_str() {
                                                deleted.remove(sid);
                                            }
                                            if state_ws.upsert_session_summary(&pid, sess) {
                                                state_ws.sync_runtime_health_from_sessions(&pid, gen, std::slice::from_ref(sess), true);
                                                sessions_dirty = true;
                                            }
                                        }
                                    }
                                    "session_deleted" if val["session_id"].as_str().is_some_and(|s| !s.is_empty()) => {
                                        deleted.insert(val["session_id"].as_str().unwrap().to_owned());
                                        sessions_dirty = true;
                                    }
                                    "session_deleted" | "session_updated" | "session_created" | "sessions_changed" => {
                                        if !deleted.is_empty() {
                                            state_ws.remove_local_sessions(&pid, std::mem::take(&mut deleted));
                                        }
                                        if state_ws.reconcile_summary_list(&profile, gen, true).await.is_err() {
                                            break;
                                        }
                                    }
                                    "group_chat_summary" => {
                                        if let Some(group) = val.get("group").cloned() {
                                            state_ws.emit(
                                                "group-chats:summary",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "group": group,
                                                }),
                                            );
                                        }
                                    }
                                    "group_chat_deleted" => {
                                        if let Some(gid) = val.get("group_id").and_then(|v| v.as_str()) {
                                            state_ws.emit(
                                                "group-chats:deleted",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "groupId": gid,
                                                }),
                                            );
                                        }
                                    }
                                    "jobs_changed" => {
                                        if let Ok(resp) = state_ws
                                            .hub_json_revalidated(Some(&pid), "/api/jobs", HubAuthMode::Bearer)
                                            .await
                                        {
                                            if let Some(arr) = resp.get("jobs").and_then(|v| v.as_array()) {
                                                state_ws.set_runtime_jobs(&pid, arr.clone());
                                                state_ws.emit(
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
                                            let names: Vec<String> = order.iter().filter_map(|x| x.as_str().map(String::from)).collect();
                                            state_ws.set_runtime_folder_order(&pid, names.clone(), true);
                                            state_ws.emit(
                                                "server:folder-order",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": gen,
                                                    "serverIdentity": ident,
                                                    "folderOrder": names,
                                                    "sharedFolderOrder": true,
                                                }),
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                                if sessions_dirty && sessions_flush_at.is_none() {
                                    sessions_flush_at = Some(tokio::time::Instant::now() + Duration::from_millis(SESSIONS_COALESCE_MS));
                                }
                            }
                        }
                    }
                    if was_connected {
                        needs_health_reconcile = true;
                    }
                    if was_connected && opened_at.elapsed() >= Duration::from_secs(STABLE_CONN_SECS) {
                        backoff_ms = WS_RETRY_INITIAL_MS;
                    }
                    if *ws_power_rx.borrow() {
                        let _ = ws_state_tx.send_replace(WsLinkState::Connecting);
                        continue;
                    }
                    let _ = ws_state_tx.send_replace(WsLinkState::Failed);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                            backoff_ms = (backoff_ms * 2).min(WS_RETRY_MAX_MS);
                        }
                        res = ws_power_rx.changed() => {
                            if res.is_err() { break; }
                            backoff_ms = WS_RETRY_INITIAL_MS;
                        }
                    }
                }
            };

            tokio::join!(ws_loop, quic_loop);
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
        pending: Option<(BoxFuture<'static, Option<Value>>, watch::Receiver<()>)>,
    ) {
        if let Some(old) = self.runtime_retry_abort.lock().take() {
            old.abort();
        }
        if !connected {
            return;
        }
        let needs_recheck = |catalog: Option<&Value>| match catalog {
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
        if !needs_recheck(runtime_catalog) {
            return;
        }
        let state = Arc::clone(self);
        let pid = profile_id.to_string();
        let handle = tokio::spawn(async move {
            if let Some((fetch, mut waiter)) = pending {
                // A newer bootstrap, manual recheck or endpoint change drops the sole sender.
                let catalog = tokio::select! {
                    biased;
                    _ = waiter.changed() => return,
                    result = fetch => result,
                };
                {
                    let mut runtimes = state.runtimes.write();
                    let Some(rt) = runtimes.get_mut(&pid) else { return };
                    if waiter.has_changed().is_err() { return; }
                    rt.pending_catalog = None;
                    if state.profile_generation() != profile_gen || rt.health.as_ref()
                        .and_then(|h| h["server_identity"].as_str()).is_some_and(|id| Some(id) != server_identity.as_deref()) { return; }
                    if let Some(cat) = &catalog {
                        rt.runtime_catalog = Some(cat.clone());
                        state.emit("server:runtime", json!({
                            "profileId": pid, "profileGeneration": profile_gen,
                            "serverIdentity": server_identity, "runtimeCatalog": cat,
                        }));
                    }
                    rt.last_bootstrap_at = Some(Instant::now());
                }
                if !needs_recheck(catalog.as_ref()) { return; }
            }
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

    async fn reconcile_timeline_http(
        &self,
        pid: &str,
        sid: &str,
        after: u64,
    ) -> Result<ReconciledTimeline> {
        let _interactive_guard = self.begin_interactive_op();
        let epoch = self.session_epoch(pid, sid);
        let profile = self.bound_profile(pid)?;
        let cached_before = self.get_cached_timeline(pid, sid);
        let cached_history_rev = cached_before
            .as_ref()
            .and_then(|c| c.get("session"))
            .and_then(|s| s.get("history_revision"))
            .and_then(|v| v.as_u64());
        let known_session = self.runtimes.read().get(pid).and_then(|rt| {
            rt.sessions
                .iter()
                .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(sid))
                .cloned()
        });
        let known_latest_seq = known_session
            .as_ref()
            .and_then(|s| s.get("latest_event_seq"))
            .and_then(|v| v.as_u64());
        let known_history_rev = known_session
            .as_ref()
            .and_then(|s| s.get("history_revision"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        let known_rewind =
            known_history_rev > 0 && cached_history_rev.is_some_and(|c| c < known_history_rev);
        let known_overflow = after > 0
            && known_latest_seq.is_some_and(|latest| latest > after && latest - after > TIMELINE_DELTA_LIMIT);

        let skeleton_q = if self.profile_supports_skeleton(pid) {
            "&skeleton=true"
        } else {
            ""
        };

        let mut is_replace = after == 0 || known_rewind || known_overflow;
        let tail_path = format!(
            "/api/sessions/{}?limit={TIMELINE_TAIL_LIMIT}&tail=true&visible=true{skeleton_q}",
            pct_encode(sid)
        );
        let mut snap = if is_replace {
            self.hub_json(Some(pid), reqwest::Method::GET, &tail_path, None, HubAuthMode::Bearer)
                .await?
        } else {
            let delta_path = format!(
                "/api/sessions/{}?after={after}&limit={TIMELINE_DELTA_LIMIT}&tail=false&visible=true{skeleton_q}",
                pct_encode(sid)
            );
            self.hub_json(Some(pid), reqwest::Method::GET, &delta_path, None, HubAuthMode::Bearer)
                .await?
        };

        if !is_replace {
            let omitted_after = snap
                .get("events_omitted_after")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let resp_latest = snap
                .get("latest_seq")
                .and_then(|v| v.as_u64())
                .into_iter()
                .chain(
                    snap.get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| json_events_max_end_seq(a)),
                )
                .max();
            let seq_regressed = resp_latest.is_some_and(|l| l < after);
            let resp_history_rev = snap
                .get("session")
                .and_then(|s| s.get("history_revision"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let history_diverged =
                resp_history_rev > 0 && cached_history_rev.is_some_and(|c| c < resp_history_rev);
            if omitted_after > 0 || seq_regressed || history_diverged {
                snap = self
                    .hub_json(Some(pid), reqwest::Method::GET, &tail_path, None, HubAuthMode::Bearer)
                    .await?;
                is_replace = true;
            }
        }

        let normalized_latest = normalize_timeline_snapshot(&mut snap, cached_before.as_ref(), is_replace);
        let effective_latest_seq = if is_replace {
            normalized_latest
        } else {
            normalized_latest.max(after)
        };
        let _read = self.session_read_guard(pid, sid, epoch)?;
        if !self.endpoint_matches(&profile) {
            return Err(anyhow!("Server changed during timeline reconciliation"));
        }
        if is_replace {
            self.set_cached_timeline(pid, sid, snap.clone());
        } else {
            self.merge_cached_timeline(pid, sid, after, &snap);
            // The merge resolves equal-sequence HTTP/WS races. Publish the same activity to
            // health and the renderer, without cloning the full timeline a second time.
            let cache = self.timeline_cache.read();
            let merged = cache.get(&(pid.to_owned(), sid.to_owned())).and_then(|(_, c)| c.get("session"));
            if let (Some(session), Some(obj)) = (merged, snap.as_object_mut()) {
                obj.insert("session".into(), session.clone());
            }
        }
        let running = snap.get("session")
            .and_then(|s| s.get("running"))
            .and_then(Value::as_bool)
            .or_else(|| snap.get("events").and_then(Value::as_array)
                .and_then(|events| events.iter().rev().find_map(event_turn_activity)));

        Ok(ReconciledTimeline {
            snapshot: snap,
            latest_seq: effective_latest_seq,
            mode: if is_replace { "replace" } else { "merge" },
            authoritative: is_replace,
            running,
        })
    }

    pub(crate) fn known_session_cursor(&self, profile_id: &str, session_id: &str) -> (Option<u64>, u64) {
        self.runtimes
            .read()
            .get(profile_id)
            .and_then(|rt| {
                rt.sessions
                    .iter()
                    .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(session_id))
                    .map(|s| {
                        (
                            s.get("latest_event_seq").and_then(|v| v.as_u64()),
                            s.get("history_revision").and_then(|v| v.as_u64()).unwrap_or(0),
                        )
                    })
            })
            .unwrap_or((None, 0))
    }

    pub fn subscribe_session_ws(self: &Arc<Self>, session_id: String, after: Option<u64>) {
        self.spawn_session_timeline_stream(session_id, after, false, None, None);
    }

    pub(crate) fn subscribe_session_ws_preconnected_scoped(
        self: &Arc<Self>,
        expected_pid: String,
        expected_gen: u64,
        expected_identity: Option<String>,
        session_id: String,
        after: Option<u64>,
        preconnected_ws: Option<SessionWsStream>,
    ) {
        self.spawn_session_timeline_stream(
            session_id,
            after,
            false,
            preconnected_ws,
            Some((expected_pid, expected_gen, expected_identity)),
        );
    }

    pub fn subscribe_session_timeline(self: &Arc<Self>, session_id: String, after: Option<u64>) {
        // Fast path (aligned with mobile `warmTimelineStreams`): if this chat already has a
        // healthy parked live stream on the current profile generation and no rewind/overflow
        // occurred, promote it back to foreground synchronously with zero `Syncing` flash.
        let pid = self.active_profile_id();
        let gen = self.profile_generation();
        let requested_after = after.unwrap_or(0);
        let (known_latest_seq, known_history_rev) = self.known_session_cursor(&pid, &session_id);

        let promoted_seq = {
            let mut streams = self.session_streams.lock();
            if let Some(entry) = streams.get_mut(&session_id) {
                let parked_seq = entry.latest_seq.load(Ordering::SeqCst);
                let parked_rev = entry.history_revision.load(Ordering::SeqCst);
                let can_promote = entry.profile_id == pid
                    && entry.profile_gen == gen
                    && entry.connected.load(Ordering::SeqCst)
                    && !self.is_power_suspended()
                    && (known_history_rev == 0 || known_history_rev <= parked_rev)
                    && parked_seq.saturating_sub(requested_after) <= TIMELINE_DELTA_LIMIT
                    && known_latest_seq.is_none_or(|latest| {
                        latest <= parked_seq || latest.saturating_sub(requested_after) <= PARALLEL_STREAM_MAX_KNOWN_LAG
                    });
                if can_promote {
                    entry.foreground.store(true, Ordering::SeqCst);
                    Some(parked_seq)
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(parked_seq) = promoted_seq {
            let ident = self.profile_by_id(&pid).and_then(|p| p.server_identity);
            // Push any events the parked stream cached after the renderer's cursor so the UI jumps
            // straight to latest with zero `syncing` flash.
            if parked_seq > requested_after {
                if let Some(mut cached) = self.get_cached_timeline(&pid, &session_id) {
                    // A merged row may straddle the renderer cursor. Keep its complete text.
                    if let Some(events) = cached.get_mut("events").and_then(Value::as_array_mut) {
                        events.retain(|event| {
                            event.get("merged_through_seq").and_then(Value::as_u64)
                                .into_iter().chain(event.get("seq").and_then(Value::as_u64))
                                .max().is_none_or(|seq| seq > requested_after)
                        });
                    }
                    if let Some(running) = cached
                        .get("session")
                        .and_then(|s| s.get("running"))
                        .and_then(|v| v.as_bool())
                    {
                        self.sync_runtime_health_activity(&pid, gen, &[(&session_id, running, None)], true);
                    }
                    if let Some(obj) = cached.as_object_mut() {
                        obj.insert("historyVerified".to_string(), Value::Bool(true));
                    }
                    self.emit(
                        "server:timeline",
                        json!({
                            "profileId": pid,
                            "profileGeneration": gen,
                            "serverIdentity": ident,
                            "sessionId": session_id,
                            "snapshot": cached,
                            "source": "server",
                            "mode": "merge",
                            "authoritative": false,
                        }),
                    );
                }
            }
            self.emit(
                "server:sync",
                json!({
                    "profileId": pid,
                    "profileGeneration": gen,
                    "serverIdentity": ident,
                    "sessionId": session_id,
                    "state": "live",
                }),
            );
            // Quietly reconcile queues/history revision in the background without flashing Syncing.
            let state = Arc::clone(self);
            let sid = session_id;
            let sync_after = parked_seq.max(requested_after);
            tokio::spawn(async move {
                if let Ok(reconciled) = state.reconcile_timeline_http(&pid, &sid, sync_after).await {
                    if state.profile_generation() != gen || state.active_profile_id() != pid {
                        return;
                    }
                    let live_advanced_past_http = if !reconciled.authoritative {
                        let resp_rev = reconciled
                            .snapshot
                            .get("session")
                            .and_then(|s| s.get("history_revision"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let streams = state.session_streams.lock();
                        streams.get(&sid).is_some_and(|entry| {
                            entry.profile_id == pid
                                && entry.profile_gen == gen
                                && (resp_rev == 0 || resp_rev <= entry.history_revision.load(Ordering::SeqCst))
                                && entry.latest_seq.load(Ordering::SeqCst) > reconciled.latest_seq
                        })
                    } else {
                        false
                    };
                    if !live_advanced_past_http {
                        if let Some(running) = reconciled.running {
                            state.sync_runtime_health_activity(&pid, gen, &[(&sid, running, None)], true);
                        }
                    }
                    let has_delta_events = reconciled
                        .snapshot
                        .get("events")
                        .and_then(|v| v.as_array())
                        .is_some_and(|a| !a.is_empty());
                    if reconciled.authoritative || has_delta_events {
                        state.emit(
                            "server:timeline",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "sessionId": sid,
                                "snapshot": reconciled.snapshot,
                                "source": "server",
                                "mode": reconciled.mode,
                                "authoritative": reconciled.authoritative,
                            }),
                        );
                    }
                    if reconciled.authoritative {
                        // History diverged or overflowed mid-background; restart stream at reconciled cursor.
                        state.spawn_session_timeline_stream(
                            sid,
                            Some(reconciled.latest_seq),
                            false,
                            None,
                            Some((pid, gen, ident)),
                        );
                    }
                }
            });
            return;
        }

        self.spawn_session_timeline_stream(session_id, after, true, None, None);
    }

    fn spawn_session_timeline_stream(
        self: &Arc<Self>,
        session_id: String,
        after: Option<u64>,
        reconcile_initial: bool,
        initial_ws: Option<SessionWsStream>,
        expected_scope: Option<(String, u64, Option<String>)>,
    ) {
        let Ok(initial_profile) = self.active_profile() else { return };
        let pid = initial_profile.id.clone();
        let gen = self.profile_generation();
        if let Some((ref expected_pid, expected_gen, ref expected_ident)) = expected_scope {
            if pid != *expected_pid
                || gen != expected_gen
                || (expected_ident.is_some() && initial_profile.server_identity != *expected_ident)
            {
                drop(initial_ws);
                return;
            }
        }
        self.unsubscribe_session_ws_for_profile(&pid, &session_id);
        let initial_history_rev = self
            .get_cached_timeline(&pid, &session_id)
            .and_then(|c| c.get("session").and_then(|s| s.get("history_revision")).and_then(|v| v.as_u64()))
            .or_else(|| {
                self.runtimes.read().get(&pid).and_then(|rt| {
                    rt.sessions
                        .iter()
                        .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(session_id.as_str()))
                        .and_then(|s| s.get("history_revision"))
                        .and_then(|v| v.as_u64())
                })
            })
            .unwrap_or(0);

        let foreground = Arc::new(AtomicBool::new(true));
        let connected = Arc::new(AtomicBool::new(false));
        let latest_seq_shared = Arc::new(AtomicU64::new(after.unwrap_or(0)));
        let history_rev_shared = Arc::new(AtomicU64::new(initial_history_rev));

        let fg_task = Arc::clone(&foreground);
        let conn_task = Arc::clone(&connected);
        let seq_task = Arc::clone(&latest_seq_shared);
        let rev_task = Arc::clone(&history_rev_shared);

        let state = Arc::clone(self);
        let sid = session_id.clone();
        let pid_task = pid.clone();
        let handle = tokio::spawn(async move {
            let pid = pid_task;
            let mut last_seq = after.unwrap_or(0);
            let mut active_session = state
                .get_runtime_health(&pid)
                .and_then(|h| {
                    h.get("active")
                        .or_else(|| h.get("active_sessions"))
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().any(|x| x.as_str() == Some(sid.as_str())))
                })
                .unwrap_or(false);
            let mut backoff_ms = 250u64;
            let mut power_rx = state.power_suspended_tx.subscribe();
            let mut needs_http_reconcile = reconcile_initial;
            let mut first_attempt = true;
            let mut pending_disk_events = 0usize;
            let mut initial_preconnected_ws = initial_ws;

            loop {
                if state.profile_generation() != gen || state.active_profile_id() != pid {
                    break;
                }
                if *power_rx.borrow() {
                    conn_task.store(false, Ordering::SeqCst);
                    if !fg_task.load(Ordering::SeqCst) {
                        break;
                    }
                    if power_rx.wait_for(|&s| !s).await.is_err() {
                        break;
                    }
                    backoff_ms = 250;
                    needs_http_reconcile = true;
                    continue;
                }
                let Some(profile) = state.profile_by_id(&pid) else { break };
                let ident = profile.server_identity.clone();
                let use_skeleton = state.profile_supports_skeleton(&pid);

                // Start the live WS handshake at `known_latest_seq` in parallel with the HTTP
                // reconcile so reopen latency is max(HTTP, WS) instead of RTT(HTTP) + RTT(WS),
                // without re-streaming historical lag frames over WS.
                let mut preconnected_ws = if !needs_http_reconcile {
                    initial_preconnected_ws.take()
                } else {
                    initial_preconnected_ws = None;
                    None
                };
                if needs_http_reconcile {
                    if first_attempt && fg_task.load(Ordering::SeqCst) {
                        state.emit(
                            "server:sync",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "sessionId": sid,
                                "state": "syncing",
                            }),
                        );
                    }
                    let (known_latest_seq, known_history_rev) = state.known_session_cursor(&pid, &sid);
                    let cached_rev = rev_task.load(Ordering::SeqCst);
                    let parallel_ws_cursor = if first_attempt
                        && last_seq > 0
                        && (known_history_rev == 0 || known_history_rev <= cached_rev)
                    {
                        known_latest_seq.filter(|&latest| latest >= last_seq && latest > 0)
                    } else {
                        None
                    };

                    let parallel_ws_handle = parallel_ws_cursor.and_then(|ws_cursor| {
                        let ws_req = build_session_ws_req(&profile, &sid, ws_cursor, use_skeleton)?;
                        Some(tokio::spawn(async move {
                            tokio::time::timeout(
                                WS_HANDSHAKE_TIMEOUT,
                                tokio_tungstenite::connect_async(ws_req),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .map(|(ws, _)| ws)
                        }))
                    });
                    let reconciled_res = state.reconcile_timeline_http(&pid, &sid, last_seq).await;
                    if let Some(mut h) = parallel_ws_handle {
                        if reconciled_res.is_ok()
                            && state.profile_generation() == gen
                            && state.active_profile_id() == pid
                        {
                            match tokio::time::timeout(PRECONNECT_WS_GRACE, &mut h).await {
                                Ok(Ok(Some(ws))) => preconnected_ws = Some(ws),
                                _ => h.abort(),
                            }
                        } else {
                            h.abort();
                        }
                    }

                    match reconciled_res {
                        Ok(reconciled) => {
                            if state.profile_generation() != gen || state.active_profile_id() != pid {
                                break;
                            }
                            let resp_rev = reconciled
                                .snapshot
                                .get("session")
                                .and_then(|s| s.get("history_revision"))
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            // load-bearing: keep the speculative parallel WS whenever HTTP reached
                            // at least `ws_cursor` without a history rewind (even on overflow tail
                            // replace); overlapping seqs <= `last_seq` are skipped on read.
                            let ws_invalidated = parallel_ws_cursor.is_some_and(|ws_cursor| {
                                reconciled.latest_seq < ws_cursor
                                    || (resp_rev > 0 && cached_rev > 0 && resp_rev > cached_rev)
                            });
                            if ws_invalidated {
                                preconnected_ws = None;
                            }
                            last_seq = reconciled.latest_seq;
                            seq_task.store(last_seq, Ordering::SeqCst);
                            if resp_rev > 0 {
                                rev_task.store(resp_rev, Ordering::SeqCst);
                            }
                            if let Some(running) = reconciled.running {
                                active_session = running;
                                state.sync_runtime_health_activity(&pid, gen, &[(&sid, running, None)], true);
                            }
                            if fg_task.load(Ordering::SeqCst) {
                                state.emit(
                                    "server:timeline",
                                    json!({
                                        "profileId": pid,
                                        "profileGeneration": gen,
                                        "serverIdentity": ident,
                                        "sessionId": sid,
                                        "snapshot": reconciled.snapshot,
                                        "source": "server",
                                        "mode": reconciled.mode,
                                        "authoritative": reconciled.authoritative,
                                    }),
                                );
                            }
                        }
                        Err(_) => {
                            // load-bearing: if HTTP reconcile failed, never adopt a speculative WS
                            // opened ahead of `last_seq` or we would silently skip `(last_seq, ws_cursor]`.
                            if parallel_ws_cursor.is_some_and(|ws_cursor| ws_cursor > last_seq) {
                                preconnected_ws = None;
                            }
                        }
                    }
                }
                first_attempt = false;

                let ws_connect_res = if let Some(ws) = preconnected_ws.take() {
                    Ok(ws)
                } else {
                    let Some(req) = build_session_ws_req(&profile, &sid, last_seq, use_skeleton) else {
                        break;
                    };
                    match tokio::time::timeout(WS_HANDSHAKE_TIMEOUT, tokio_tungstenite::connect_async(req)).await {
                        Ok(Ok((ws, _))) => Ok(ws),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "WebSocket handshake timed out",
                        ))),
                    }
                };

                match ws_connect_res {
                    Ok(mut ws) => {
                        let opened_at = Instant::now();
                        conn_task.store(true, Ordering::SeqCst);
                        if fg_task.load(Ordering::SeqCst) {
                            state.emit(
                                "server:sync",
                                json!({
                                    "profileId": pid,
                                    "profileGeneration": gen,
                                    "serverIdentity": ident,
                                    "sessionId": sid,
                                    "state": "live",
                                }),
                            );
                        }
                        loop {
                            let msg_res = tokio::select! {
                                _ = power_rx.wait_for(|&s| s) => break,
                                next = ws.next() => match next {
                                    Some(m) => m,
                                    None => break,
                                }
                            };
                            let txt = match msg_res {
                                Ok(WsMessage::Ping(payload)) => {
                                    let _ = ws.send(WsMessage::Pong(payload)).await;
                                    continue;
                                }
                                Ok(WsMessage::Pong(_)) | Ok(WsMessage::Binary(_)) => continue,
                                Ok(WsMessage::Close(_)) | Err(_) => break,
                                Ok(WsMessage::Text(t)) => t,
                                _ => continue,
                            };
                            let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                            let pkt_type = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
                            let is_fg = fg_task.load(Ordering::SeqCst);
                            match pkt_type {
                                "reasoning_summary_stream" => {
                                    if is_fg {
                                        state.emit(
                                            "server:reasoning-stream",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                                "snapshot": val,
                                            }),
                                        );
                                    }
                                }
                                "provider_runtime_changed" => {
                                    if is_fg {
                                        state.emit(
                                            "server:provider-runtime",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "event": val,
                                            }),
                                        );
                                    }
                                }
                                "side_chat_updated" => {
                                    if is_fg {
                                        state.emit(
                                            "side-chat:changed",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                                "revision": val.get("revision").cloned().unwrap_or(json!(0)),
                                            }),
                                        );
                                    }
                                }
                                "provider_usage_changed" => {
                                    if is_fg {
                                        state.emit(
                                            "provider-usage:changed",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                                "backend": val.get("backend").cloned().unwrap_or(Value::Null),
                                            }),
                                        );
                                    }
                                }
                                "canvas_comments_updated" => {
                                    if is_fg {
                                        state.emit(
                                            "canvas-comments:changed",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                            }),
                                        );
                                    }
                                }
                                "timeline_pins_changed" => {
                                    if is_fg {
                                        let pins_resp = state
                                            .hub_json_revalidated(
                                                Some(&pid),
                                                &format!("/api/sessions/{}/pins", pct_encode(&sid)),
                                                HubAuthMode::Bearer,
                                            )
                                            .await
                                            .ok();
                                        let pins = pins_resp
                                            .as_ref()
                                            .and_then(|r| r.get("pins"))
                                            .or_else(|| val.get("pins"))
                                            .cloned()
                                            .unwrap_or_else(|| json!([]));
                                        let rev = pins_resp
                                            .as_ref()
                                            .and_then(|r| r.get("revision"))
                                            .or_else(|| val.get("revision"))
                                            .cloned()
                                            .unwrap_or(json!(0));
                                        state.emit(
                                            "server:pins",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "sessionId": sid,
                                                "pins": pins,
                                                "revision": rev,
                                            }),
                                        );
                                    }
                                }
                                _ if val.get("seq").is_some() || pkt_type == "event" => {
                                    let mut ev = val.get("event").cloned().unwrap_or(val);
                                    compact_tool_output_event(&mut ev);
                                    let ev_end_seq = ev
                                        .get("merged_through_seq")
                                        .and_then(|s| s.as_u64())
                                        .into_iter()
                                        .chain(ev.get("seq").and_then(|s| s.as_u64()))
                                        .max();
                                    if let Some(seq) = ev_end_seq {
                                        if seq <= last_seq {
                                            continue;
                                        }
                                        last_seq = seq;
                                        seq_task.store(last_seq, Ordering::SeqCst);
                                    }
                                    let ev_type = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                                    let mut flush_now = false;
                                    let activity_edge = event_turn_activity(&ev);
                                    if let Some(running) = activity_edge {
                                        active_session = running;
                                        flush_now = true;
                                    }
                                    match ev_type {
                                        "error" => {
                                            flush_now = true;
                                        }
                                        "turn_steered"
                                        | "turn_queued"
                                        | "turn_unqueued"
                                        | "turn_queue_updated"
                                        | "turn_queue_paused"
                                        | "turn_queue_run_now"
                                        | "turn_queue_reordered"
                                        | "turn_queue_delivery_fenced" => {
                                            flush_now = true;
                                        }
                                        "history_rewound" => {
                                            state.invalidate_cached_timeline(&pid, &sid);
                                            if let Some(rev) = ev.get("history_revision").and_then(|v| v.as_u64()) {
                                                rev_task.store(rev, Ordering::SeqCst);
                                            }
                                        }
                                        _ => {}
                                    }
                                    if let Some(running) = activity_edge {
                                        let run_id = running
                                            .then(|| ev.get("run_id").and_then(|v| v.as_str()))
                                            .flatten();
                                        // Foreground events deliver `activeSession` via `server:event` below;
                                        // parked streams do not emit `server:event`, so emit `server:connection`.
                                        state.sync_runtime_health_activity(&pid, gen, &[(&sid, running, run_id)], !is_fg);
                                    }
                                    if ev_type != "history_rewound" {
                                        pending_disk_events += 1;
                                        if pending_disk_events >= 16 {
                                            flush_now = true;
                                        }
                                        state.append_cached_timeline_event(&pid, &sid, &ev, flush_now);
                                        if flush_now {
                                            pending_disk_events = 0;
                                        }
                                    }
                                    if is_fg {
                                        let active_run_id = if active_session {
                                            ev.get("run_id").and_then(|v| v.as_str()).map(String::from)
                                        } else {
                                            None
                                        };
                                        state.emit(
                                            "server:event",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "activeSession": active_session,
                                                "activeRunId": active_run_id,
                                                "event": ev,
                                            }),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                        conn_task.store(false, Ordering::SeqCst);
                        if pending_disk_events > 0 {
                            state.flush_cached_timeline_to_disk(&pid, &sid);
                            pending_disk_events = 0;
                        }
                        // Parked streams exit cleanly on disconnect instead of reconnecting in the background.
                        if !fg_task.load(Ordering::SeqCst) {
                            break;
                        }
                        needs_http_reconcile = true;
                        if opened_at.elapsed() >= Duration::from_secs(10) {
                            backoff_ms = 250;
                        }
                        if state.profile_generation() != gen || state.active_profile_id() != pid {
                            break;
                        }
                        if *power_rx.borrow() {
                            continue;
                        }
                        state.emit(
                            "server:sync",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "sessionId": sid,
                                "state": "reconnecting",
                            }),
                        );
                    }
                    Err(_) => {
                        conn_task.store(false, Ordering::SeqCst);
                        if !fg_task.load(Ordering::SeqCst) {
                            break;
                        }
                        needs_http_reconcile = true;
                        if state.profile_generation() != gen || state.active_profile_id() != pid {
                            break;
                        }
                        if *power_rx.borrow() {
                            continue;
                        }
                        state.emit(
                            "server:sync",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "sessionId": sid,
                                "state": "reconnecting",
                            }),
                        );
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                        backoff_ms = (backoff_ms * 2).min(WS_RETRY_MAX_MS);
                    }
                    res = power_rx.changed() => {
                        if res.is_err() { break; }
                        backoff_ms = 250;
                    }
                }
            }
            // Remove self from registry if this exact task is still registered.
            let mut streams = state.session_streams.lock();
            if streams
                .get(&sid)
                .is_some_and(|e| Arc::ptr_eq(&e.foreground, &fg_task))
            {
                streams.remove(&sid);
            }
        });
        self.session_streams.lock().insert(
            session_id,
            LiveSessionStream {
                profile_id: pid,
                profile_gen: gen,
                abort: handle.abort_handle(),
                foreground,
                connected,
                latest_seq: latest_seq_shared,
                history_revision: history_rev_shared,
                parked_order: 0,
            },
        );
    }

    /// Parks a healthy connected session WS so switching back to this chat is instant with zero
    /// `Syncing` flash (matching mobile `warmTimelineStreams`, capped at 4 parked LRU entries).
    /// Unconnected streams or streams during power suspend are aborted immediately.
    pub fn park_or_unsubscribe_session_ws(&self, session_id: &str) {
        const WARM_TIMELINE_STREAM_LIMIT: usize = 4;
        let pid = self.active_profile_id();
        self.flush_cached_timeline_to_disk(&pid, session_id);
        let mut streams = self.session_streams.lock();
        let should_park = streams
            .get(session_id)
            .is_some_and(|e| e.connected.load(Ordering::SeqCst) && !self.is_power_suspended());
        if !should_park {
            if let Some(old) = streams.remove(session_id) {
                old.abort.abort();
            }
            return;
        }
        let order = self.cache_tick.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = streams.get_mut(session_id) {
            entry.foreground.store(false, Ordering::SeqCst);
            entry.parked_order = order;
        }
        // Evict oldest parked stream(s) if over cap.
        while streams.values().filter(|e| !e.foreground.load(Ordering::SeqCst)).count()
            > WARM_TIMELINE_STREAM_LIMIT
        {
            if let Some(evict_id) = streams
                .iter()
                .filter(|(_, e)| !e.foreground.load(Ordering::SeqCst))
                .min_by_key(|(_, e)| e.parked_order)
                .map(|(k, _)| k.clone())
            {
                if let Some(old) = streams.remove(&evict_id) {
                    old.abort.abort();
                }
            } else {
                break;
            }
        }
    }

    pub fn unsubscribe_session_ws(&self, session_id: &str) {
        if let Some(s) = self.session_streams.lock().remove(session_id) {
            s.abort.abort();
        }
    }

    pub fn unsubscribe_session_ws_for_profile(&self, profile_id: &str, session_id: &str) {
        let mut streams = self.session_streams.lock();
        if streams.get(session_id).is_some_and(|s| s.profile_id == profile_id) {
            if let Some(s) = streams.remove(session_id) {
                s.abort.abort();
            }
        }
    }

    /// Background chat warmer (aligned with mobile `warmChat` / Electron `chat-warming.ts`):
    /// quietly brings up to 30 recent chats into RAM + SQLite cache using `prefetch=true` (and
    /// `skeleton=true` when supported) under an adaptive leaky-bucket byte budget, pausing while
    /// interactive requests are in flight or macOS is asleep.
    pub fn spawn_chat_warmer(self: &Arc<Self>) {
        if let Some(old) = self.chat_warmer_abort.lock().take() {
            old.abort();
        }
        let Ok(profile) = self.active_profile() else { return };
        let pid = profile.id.clone();
        let gen = self.profile_generation();
        if !self.profile_supports_prefetch(&pid) {
            return;
        }
        let host = extract_host(&profile.server_url).to_ascii_lowercase();
        let is_direct_loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
            && !profile.server_url.contains("/api/remote/")
            && self.mirror_hub_url().is_none();
        let (page_limit, base_pause_ms, slow_ms, max_pause_ms, bytes_per_min): (u64, u64, u64, u64, f64) =
            if is_direct_loopback {
                (40, 1_500, 2_000, 60_000, 1_000_000.0)
            } else {
                (20, 5_000, 2_000, 120_000, 128_000.0)
            };

        let state = Arc::clone(self);
        let handle = tokio::spawn(async move {
            const WARM_CHAT_LIMIT: usize = 30;
            const WARM_CHAT_COOLDOWN: Duration = Duration::from_secs(60);
            let mut power_rx = state.power_suspended_tx.subscribe();
            let mut pause_ms = base_pause_ms;
            let mut bucket_level = 0.0f64;
            let mut bucket_at = Instant::now();

            // Let initial open / selection complete before starting background warming.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1_500)) => {}
                res = power_rx.changed() => {
                    if res.is_err() { return; }
                }
            }

            loop {
                if state.profile_generation() != gen || state.active_profile_id() != pid {
                    break;
                }
                if *power_rx.borrow() {
                    if power_rx.wait_for(|&s| !s).await.is_err() {
                        break;
                    }
                    pause_ms = base_pause_ms;
                    continue;
                }
                if state.interactive_ops_in_flight.load(Ordering::SeqCst) > 0 {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
                if !state.profile_supports_prefetch(&pid) {
                    break;
                }

                // Drain leaky byte budget.
                let now = Instant::now();
                let elapsed_ms = now.saturating_duration_since(bucket_at).as_secs_f64() * 1000.0;
                let undrained = (bucket_level - elapsed_ms * bytes_per_min / 60_000.0).max(0.0);
                if undrained > bytes_per_min {
                    let wait_ms = ((undrained - bytes_per_min) * 60_000.0 / bytes_per_min).ceil() as u64;
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(wait_ms.min(60_000))) => {}
                        res = power_rx.changed() => { if res.is_err() { break; } }
                    }
                    continue;
                }

                // Pick top recent non-archived chats not currently open/parked with a live stream.
                let selected_id = state.selected_session_id.read().clone();
                let active_stream_ids: HashSet<String> = state.session_streams.lock().keys().cloned().collect();
                let mut candidates: Vec<(String, u64, String, bool, bool)> = {
                    let rts = state.runtimes.read();
                    rts.get(&pid)
                        .map(|rt| {
                            rt.sessions
                                .iter()
                                .filter_map(|s| {
                                    let sid = s.get("id").and_then(|v| v.as_str())?;
                                    if selected_id.as_deref() == Some(sid) || active_stream_ids.contains(sid) {
                                        return None;
                                    }
                                    if s.get("archived").and_then(|v| v.as_bool()).unwrap_or(false)
                                        || s.get("scheduled_job_run").and_then(|v| v.as_bool()).unwrap_or(false)
                                    {
                                        return None;
                                    }
                                    let latest = s.get("latest_event_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                                    if latest == 0 {
                                        return None;
                                    }
                                    let latest_at = s
                                        .get("latest_event_at")
                                        .or_else(|| s.get("updated_at"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    let pinned = s.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false);
                                    let unread = s.get("unread_count").and_then(|v| v.as_u64()).unwrap_or(0) > 0;
                                    Some((sid.to_string(), latest, latest_at, pinned, unread))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                candidates.sort_by(|a, b| {
                    b.2.cmp(&a.2)
                        .then_with(|| b.3.cmp(&a.3))
                        .then_with(|| b.4.cmp(&a.4))
                });
                candidates.truncate(WARM_CHAT_LIMIT);

                let mut warmed_one = false;
                let mut soonest_cooldown: Option<Duration> = None;
                for (sid, listed_seq, _, _, _) in candidates {
                    if state.profile_generation() != gen
                        || state.active_profile_id() != pid
                        || state.interactive_ops_in_flight.load(Ordering::SeqCst) > 0
                    {
                        break;
                    }
                    let meta = state.warmed_chats.lock().get(&(pid.clone(), sid.clone())).cloned();
                    if meta.as_ref().and_then(|m| m.stalled_at_seq) == Some(listed_seq) {
                        continue;
                    }
                    let cached = state.get_cached_timeline(&pid, &sid);
                    let cached_seq = cached
                        .as_ref()
                        .and_then(|c| {
                            c.get("latest_seq")
                                .and_then(|v| v.as_u64())
                                .into_iter()
                                .chain(
                                    c.get("events")
                                        .and_then(|v| v.as_array())
                                        .and_then(|a| json_events_max_end_seq(a)),
                                )
                                .max()
                        })
                        .unwrap_or(0);
                    if listed_seq <= cached_seq {
                        continue;
                    }
                    if let Some(caught_up) = meta.as_ref().and_then(|m| m.caught_up_at) {
                        if let Some(rem) = WARM_CHAT_COOLDOWN.checked_sub(caught_up.elapsed()) {
                            soonest_cooldown = Some(match soonest_cooldown {
                                Some(prev) => prev.min(rem),
                                None => rem,
                            });
                            continue;
                        }
                    }

                    let skeleton_q = if state.profile_supports_skeleton(&pid) {
                        "&skeleton=true"
                    } else {
                        ""
                    };
                    let is_tail = cached_seq == 0 || listed_seq.saturating_sub(cached_seq) > TIMELINE_DELTA_LIMIT;
                    let path = if is_tail {
                        format!(
                            "/api/sessions/{}?limit={page_limit}&tail=true&visible=true&prefetch=true{skeleton_q}",
                            pct_encode(&sid)
                        )
                    } else {
                        format!(
                            "/api/sessions/{}?after={cached_seq}&limit={page_limit}&tail=false&visible=true&prefetch=true{skeleton_q}",
                            pct_encode(&sid)
                        )
                    };
                    let epoch = state.session_epoch(&pid, &sid);
                    let started = Instant::now();
                    match state
                        .hub_json(Some(&pid), reqwest::Method::GET, &path, None, HubAuthMode::Bearer)
                        .await
                    {
                        Ok(mut page) => {
                            let elapsed = started.elapsed().as_millis() as u64;
                            let bytes = serde_json::to_vec(&page).map(|b| b.len()).unwrap_or(0) as f64;
                            let done = Instant::now();
                            let drain_ms = done.saturating_duration_since(bucket_at).as_secs_f64() * 1000.0;
                            bucket_level = (bucket_level - drain_ms * bytes_per_min / 60_000.0).max(0.0) + bytes;
                            bucket_at = done;
                            pause_ms = if elapsed >= slow_ms {
                                (pause_ms.max(base_pause_ms) * 2).min(max_pause_ms)
                            } else {
                                base_pause_ms
                            };
                            if state.profile_generation() != gen || state.active_profile_id() != pid {
                                break;
                            }
                            let Ok(_read) = state.session_read_guard(&pid, &sid, epoch) else { continue };
                            let reached_seq = normalize_timeline_snapshot(&mut page, cached.as_ref(), is_tail);
                            if is_tail {
                                state.set_cached_timeline(&pid, &sid, page.clone());
                            } else {
                                state.merge_cached_timeline(&pid, &sid, cached_seq, &page);
                            }
                            let ident = state.profile_by_id(&pid).and_then(|p| p.server_identity);
                            state.emit(
                                "server:timeline",
                                json!({
                                    "profileId": pid,
                                    "profileGeneration": gen,
                                    "serverIdentity": ident,
                                    "sessionId": sid,
                                    "snapshot": page,
                                    "source": "server",
                                    "mode": if is_tail { "replace" } else { "merge" },
                                    "authoritative": false,
                                    "warmed": { "after": cached_seq },
                                }),
                            );
                            let mut wmap = state.warmed_chats.lock();
                            let entry = wmap.entry((pid.clone(), sid.clone())).or_default();
                            if reached_seq >= listed_seq {
                                entry.caught_up_at = Some(done);
                                entry.stalled_at_seq = None;
                            } else if reached_seq <= cached_seq {
                                entry.stalled_at_seq = Some(listed_seq);
                            }
                        }
                        Err(_) => {
                            pause_ms = (pause_ms.max(base_pause_ms) * 2).min(max_pause_ms);
                            state
                                .warmed_chats
                                .lock()
                                .entry((pid.clone(), sid.clone()))
                                .or_default()
                                .stalled_at_seq = Some(listed_seq);
                        }
                    }
                    warmed_one = true;
                    break;
                }

                let sleep_dur = if warmed_one {
                    Duration::from_millis(pause_ms)
                } else {
                    soonest_cooldown.unwrap_or(Duration::from_secs(15))
                };
                tokio::select! {
                    _ = tokio::time::sleep(sleep_dur) => {}
                    res = power_rx.changed() => {
                        if res.is_err() { break; }
                    }
                }
            }
        });
        *self.chat_warmer_abort.lock() = Some(handle.abort_handle());
    }

    pub fn subscribe_group_ws(
        self: &Arc<Self>,
        profile_override: Option<String>,
        group_id: String,
        after_seq: Option<u64>,
    ) {
        self.unsubscribe_group_ws(&group_id);
        let state = Arc::clone(self);
        let gid = group_id.clone();
        let handle = tokio::spawn(async move {
            let gen = state.profile_generation();
            let mut last_seq = after_seq.unwrap_or(0);
            let mut has_after = after_seq.is_some();
            let mut backoff_ms = 250u64;
            let mut power_rx = state.power_suspended_tx.subscribe();

            loop {
                if state.profile_generation() != gen {
                    break;
                }
                if *power_rx.borrow() {
                    if power_rx.wait_for(|&s| !s).await.is_err() {
                        break;
                    }
                    backoff_ms = 250;
                    continue;
                }
                let Ok((hub_url, token, profile)) =
                    state.resolve_cross_server_endpoint(profile_override.as_deref())
                else {
                    break;
                };
                let pid = profile.id.clone();
                let ident = profile.server_identity.clone();
                let qs = if has_after || last_seq > 0 {
                    format!("?after={last_seq}")
                } else {
                    String::new()
                };
                let path = format!("/api/group-chats/{}/events{qs}", pct_encode(&gid));
                let ws_url = http_to_ws_url(&hub_url, &path, &token);
                let Ok(mut req) = ws_url.into_client_request() else { break };
                let proto_header = ws_protocol_header(&["agentsdock-events-v1"], &token);
                if let Ok(hv) = HeaderValue::from_str(&proto_header) {
                    req.headers_mut().insert("Sec-WebSocket-Protocol", hv);
                }
                if !token.trim().is_empty() {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", token.trim())) {
                        req.headers_mut().insert("Authorization", hv);
                    }
                }

                if let Ok((mut ws, _)) = tokio_tungstenite::connect_async(req).await {
                    let opened_at = Instant::now();
                    loop {
                        let msg_res = tokio::select! {
                            _ = power_rx.wait_for(|&s| s) => break,
                            next = ws.next() => match next {
                                Some(m) => m,
                                None => break,
                            }
                        };
                        if state.profile_generation() != gen {
                            break;
                        }
                        match msg_res {
                            Ok(WsMessage::Ping(payload)) => {
                                let _ = ws.send(WsMessage::Pong(payload)).await;
                            }
                            Ok(WsMessage::Pong(_)) | Ok(WsMessage::Binary(_)) => {}
                            Ok(WsMessage::Close(_)) | Err(_) => break,
                            Ok(WsMessage::Text(txt)) => {
                                if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                    let pkt_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                    let has_group_obj = val.get("group").is_some_and(|v| v.is_object());
                                    if (pkt_type == "group_event" || pkt_type == "group_state") && has_group_obj {
                                        if let Some(seq) = val.pointer("/event/seq").and_then(|v| v.as_u64()) {
                                            if seq > last_seq {
                                                last_seq = seq;
                                                has_after = true;
                                            }
                                        }
                                        state.emit(
                                            "group-chats:event",
                                            json!({
                                                "profileId": pid,
                                                "profileGeneration": gen,
                                                "serverIdentity": ident,
                                                "packet": val,
                                            }),
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if opened_at.elapsed() >= Duration::from_secs(10) {
                        backoff_ms = 250;
                    }
                }
                if state.profile_generation() != gen {
                    break;
                }
                if *power_rx.borrow() {
                    continue;
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                        backoff_ms = (backoff_ms * 2).min(WS_RETRY_MAX_MS);
                    }
                    res = power_rx.changed() => {
                        if res.is_err() { break; }
                        backoff_ms = 250;
                    }
                }
            }
        });
        self.group_ws_aborts
            .lock()
            .insert(group_id, handle.abort_handle());
    }

    pub fn unsubscribe_group_ws(&self, group_id: &str) {
        if group_id.trim().is_empty() {
            for (_, h) in self.group_ws_aborts.lock().drain() {
                h.abort();
            }
        } else if let Some(h) = self.group_ws_aborts.lock().remove(group_id) {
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
            .and_then(|o| o.get("columns").or_else(|| o.get("cols")).and_then(|v| v.as_u64()))
            .unwrap_or(120);
        let rows = options
            .as_ref()
            .and_then(|o| o.get("rows").and_then(|v| v.as_u64()))
            .unwrap_or(32);
        let cwd = options
            .as_ref()
            .and_then(|o| o.get("cwd").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let standalone = session_id.starts_with("term_");
        let mut qs = format!("columns={cols}&rows={rows}");
        if let Some(c) = cwd {
            qs.push_str(&format!("&cwd={}", pct_encode(c)));
        }
        if standalone {
            qs.push_str("&flow_control=true&passive=true");
        }
        let path = format!(
            "/api/sessions/{}/terminal/ws?{qs}",
            pct_encode(&session_id)
        );
        let ws_url = http_to_ws_url(&profile.server_url, &path, &profile.access_token);
        let mut req = ws_url.into_client_request()?;
        let proto_header = ws_protocol_header(&["agentsdock-terminal-v1"], &profile.access_token);
        req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&proto_header)?,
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
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::SeqCst);
        let state = Arc::clone(self);
        let pid = profile_id.clone();
        let sid = session_id.clone();
        let ident = profile.server_identity.clone();
        let cleanup_key = key.clone();

        struct TerminalCleanupGuard {
            state: Arc<DesktopHostState>,
            key: String,
            conn_id: u64,
        }
        impl Drop for TerminalCleanupGuard {
            fn drop(&mut self) {
                let mut map = self.state.terminals.lock();
                if map.get(&self.key).is_some_and(|t| t.conn_id == self.conn_id) {
                    map.remove(&self.key);
                }
            }
        }

        let task = tokio::spawn(async move {
            let _guard = TerminalCleanupGuard {
                state: Arc::clone(&state),
                key: cleanup_key,
                conn_id,
            };
            let mut utf8 = Utf8StreamDecoder::default();
            let mut term_name: Option<String> = None;
            let mut replay_pending = false;
            let mut terminal_error = false;
            loop {
                tokio::select! {
                    Some(cmd) = rx.recv() => {
                        let res = match cmd {
                            TerminalCmd::Write(data) => sink.send(WsMessage::Binary(data.into_bytes())).await,
                            TerminalCmd::Resize(c, r) => {
                                let msg = json!({ "type": "resize", "columns": c, "rows": r }).to_string();
                                sink.send(WsMessage::Text(msg)).await
                            }
                        };
                        if res.is_err() { break; }
                    }
                    msg = stream.next() => {
                        match msg {
                            Some(Ok(WsMessage::Ping(payload))) => {
                                let _ = sink.send(WsMessage::Pong(payload)).await;
                            }
                            Some(Ok(WsMessage::Binary(bin))) => {
                                let byte_len = bin.len();
                                let text = utf8.push(&bin);
                                if !text.is_empty() {
                                    let is_replay = replay_pending;
                                    replay_pending = false;
                                    let mut payload = json!({
                                        "profileId": pid,
                                        "profileGeneration": profile_gen,
                                        "serverIdentity": ident,
                                        "sessionId": sid,
                                        "data": text,
                                    });
                                    if is_replay {
                                        payload["replay"] = Value::Bool(true);
                                    }
                                    state.emit("terminal:data", payload);
                                }
                                if standalone {
                                    let ack = json!({ "type": "ack", "bytes": byte_len }).to_string();
                                    let _ = sink.send(WsMessage::Text(ack)).await;
                                }
                            }
                            Some(Ok(WsMessage::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                                        "ready" => {
                                            term_name = v.get("name").and_then(|n| n.as_str()).map(String::from);
                                            let raw_replay = v.get("replay_bytes").and_then(|n| n.as_u64());
                                            let replay_bytes = raw_replay.unwrap_or(0);
                                            replay_pending = match raw_replay {
                                                Some(0) => false,
                                                _ => true,
                                            };
                                            state.emit(
                                                "terminal:state",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": profile_gen,
                                                    "serverIdentity": ident,
                                                    "sessionId": sid,
                                                    "state": "connected",
                                                    "name": term_name,
                                                    "replayBytes": replay_bytes,
                                                }),
                                            );
                                        }
                                        "resync" => {
                                            let replay_bytes = v.get("replay_bytes").and_then(|n| n.as_u64()).unwrap_or(0);
                                            replay_pending = replay_bytes > 0;
                                            state.emit(
                                                "terminal:state",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": profile_gen,
                                                    "serverIdentity": ident,
                                                    "sessionId": sid,
                                                    "state": "connected",
                                                    "name": term_name,
                                                    "replayBytes": replay_bytes,
                                                    "resync": true,
                                                }),
                                            );
                                        }
                                        "error" => {
                                            let err_msg = v
                                                .get("message")
                                                .and_then(|m| m.as_str())
                                                .unwrap_or("Terminal connection failed");
                                            terminal_error = true;
                                            state.emit(
                                                "terminal:state",
                                                json!({
                                                    "profileId": pid,
                                                    "profileGeneration": profile_gen,
                                                    "serverIdentity": ident,
                                                    "sessionId": sid,
                                                    "state": "error",
                                                    "error": err_msg,
                                                }),
                                            );
                                            break;
                                        }
                                        "data" => {
                                            if let Some(d) = v.get("data").and_then(|s| s.as_str()) {
                                                let is_replay = replay_pending;
                                                replay_pending = false;
                                                let mut payload = json!({
                                                    "profileId": pid,
                                                    "profileGeneration": profile_gen,
                                                    "serverIdentity": ident,
                                                    "sessionId": sid,
                                                    "data": d,
                                                });
                                                if is_replay {
                                                    payload["replay"] = Value::Bool(true);
                                                }
                                                state.emit("terminal:data", payload);
                                            }
                                        }
                                        _ => {}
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
            let tail = utf8.flush();
            if !tail.is_empty() {
                state.emit(
                    "terminal:data",
                    json!({
                        "profileId": pid,
                        "profileGeneration": profile_gen,
                        "serverIdentity": ident,
                        "sessionId": sid,
                        "data": tail,
                    }),
                );
            }
            if !terminal_error {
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
            }
        });

        self.terminals.lock().insert(
            key,
            ActiveTerminal {
                conn_id,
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

    pub fn list_ports_for_profile(&self, profile_id: &str) -> Vec<ForwardedPortRecord> {
        self.ports
            .lock()
            .values()
            .filter(|p| p.profile_id == profile_id)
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
        let local_url = format!("http://127.0.0.1:{local_port}");
        let record = ForwardedPortRecord {
            session_id: session_id.clone(),
            remote_port,
            local_port,
            local_url: local_url.clone(),
            url: local_url,
            state: "open".to_string(),
            error: None,
        };
        let server_url = profile.server_url.clone();
        let token = profile.access_token.clone();
        let ident = profile.server_identity.clone();
        let sid = session_id.clone();
        let conn_aborts: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let conn_aborts_loop = Arc::clone(&conn_aborts);
        let conn_seq = Arc::new(AtomicU64::new(1));

        struct PortConnCleanup {
            aborts: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
            cid: u64,
        }
        impl Drop for PortConnCleanup {
            fn drop(&mut self) {
                self.aborts.lock().remove(&self.cid);
            }
        }

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else { break };
                let s_url = server_url.clone();
                let tok = token.clone();
                let sid_c = sid.clone();
                let aborts_c = Arc::clone(&conn_aborts_loop);
                let cid = conn_seq.fetch_add(1, Ordering::SeqCst);
                let conn_task = tokio::spawn(async move {
                    let _cleanup = PortConnCleanup {
                        aborts: aborts_c,
                        cid,
                    };
                    let path = format!("/api/sessions/{}/ports/{remote_port}/tunnel/ws", pct_encode(&sid_c));
                    let ws_url = http_to_ws_url(&s_url, &path, &tok);
                    let Ok(mut req) = ws_url.into_client_request() else { return };
                    if !tok.trim().is_empty() {
                        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", tok.trim())) {
                            req.headers_mut().insert("Authorization", hv);
                        }
                    }
                    let proto_header = ws_protocol_header(&["agentsdock-port-tunnel-v1"], &tok);
                    if let Ok(hv) = HeaderValue::from_str(&proto_header) {
                        req.headers_mut().insert("Sec-WebSocket-Protocol", hv);
                    }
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
                conn_aborts_loop.lock().insert(cid, conn_task.abort_handle());
            }
        });

        self.ports.lock().insert(
            key,
            ActivePortTunnel {
                profile_id: profile_id.clone(),
                record: record.clone(),
                abort: task.abort_handle(),
                conn_aborts,
            },
        );
        self.emit(
            "ports:changed",
            json!({
                "profileId": profile_id,
                "profileGeneration": profile_gen,
                "serverIdentity": ident,
                "ports": self.list_ports_for_profile(&profile_id),
            }),
        );
        Ok(record)
    }

    pub fn stop_port_forward(&self, profile_id: &str, profile_gen: u64, session_id: &str, remote_port: u16) {
        let eff_pid = if profile_id.is_empty() {
            self.active_profile_id()
        } else {
            profile_id.to_string()
        };
        let key = format!("{eff_pid}:{session_id}:{remote_port}");
        if let Some(p) = self.ports.lock().remove(&key) {
            p.abort.abort();
            for (_, h) in p.conn_aborts.lock().drain() {
                h.abort();
            }
        }
        let ident = self.profile_by_id(&eff_pid).and_then(|p| p.server_identity);
        self.emit(
            "ports:changed",
            json!({
                "profileId": eff_pid,
                "profileGeneration": profile_gen,
                "serverIdentity": ident,
                "ports": self.list_ports_for_profile(&eff_pid),
            }),
        );
    }

    pub fn server_supports_browser_tunnel_hosts(&self, profile_id: &str) -> bool {
        let rt = self.runtimes.read();
        rt.get(profile_id)
            .and_then(|r| r.health.as_ref())
            .and_then(|h| h.get("capabilities"))
            .and_then(|c| c.get("browser_tunnel_hosts_v1"))
            .and_then(|v| {
                v.as_bool()
                    .or_else(|| v.get("available").and_then(|a| a.as_bool()))
            })
            .unwrap_or(false)
    }

    pub fn profile_quic_target(&self, profile_id: &str) -> (Option<String>, Option<String>) {
        let rt = self.runtimes.read();
        rt.get(profile_id)
            .map(|r| (r.quic_addr.clone(), r.cert_fingerprint_sha256.clone()))
            .unwrap_or((None, None))
    }

    pub fn hub_local_token_files(&self) -> Vec<String> {
        // load-bearing: this Mac's token files are for this Mac's own local server;
        // a mirrored hub on another Mac must never receive them.
        if self.mirror_hub_url().is_some() {
            return Vec::new();
        }
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(cfg_dir) = std::env::var("AGENTS_SERVER_CONFIG_DIR") {
            if !cfg_dir.trim().is_empty() {
                candidates.push(PathBuf::from(cfg_dir.trim()).join("env"));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let hp = PathBuf::from(home);
            candidates.push(hp.join(".config/agents-server/env"));
            let instances_dir = hp.join(".config/agents-server-instances");
            if let Ok(entries) = std::fs::read_dir(&instances_dir) {
                let mut names: Vec<String> = entries
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .collect();
                names.sort();
                for name in names {
                    candidates.push(instances_dir.join(name).join("env"));
                }
            }
            for rel in [
                ".agentsdock-server/env",
                ".config/agentsdock-local/env",
                ".agentsdock/env",
                ".agentsdock/token",
                ".agentsdock/auth.json",
                "Library/Application Support/AgentsDock/env",
            ] {
                candidates.push(hp.join(rel));
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for p in candidates {
            if p.exists() {
                let s = p.to_string_lossy().into_owned();
                if seen.insert(s.clone()) {
                    out.push(s);
                }
            }
        }
        out
    }

    pub fn zed_workspace_folders(&self, input: &Value) -> Vec<String> {
        #[cfg(not(target_os = "macos"))]
        {
            let _ = input;
            Vec::new()
        }
        #[cfg(target_os = "macos")]
        {
            use std::process::Command;
            let zed_running = Command::new("pgrep")
                .args(["-f", "/Zed\\.app/Contents/MacOS/zed"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
                || Command::new("pgrep")
                    .args(["-x", "zed"])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
                || Command::new("pgrep")
                    .args(["-x", "Zed"])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
            if !zed_running {
                return Vec::new();
            }
            let Ok(home) = std::env::var("HOME") else {
                return Vec::new();
            };
            let db_path = PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Zed")
                .join("db")
                .join("0-stable")
                .join("db.sqlite");
            if !db_path.exists() {
                return Vec::new();
            }
            let ssh_host = input
                .get("sshHost")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let host_alias = input
                .get("hostAlias")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let destination: Option<String> = ssh_host.map(|h| {
                host_alias
                    .unwrap_or_else(|| h.strip_prefix("ssh://").unwrap_or(h))
                    .to_string()
            });
            let sql = "select w.paths, r.kind, r.host, r.user, r.port from workspaces w left join remote_connections r on r.id = w.remote_connection_id where w.session_id = (select value from kv_store where key = 'session_id')";
            let Ok(output) = Command::new("/usr/bin/sqlite3")
                .args(["-readonly", "-json"])
                .arg(&db_path)
                .arg(sql)
                .output()
            else {
                return Vec::new();
            };
            if !output.status.success() {
                return Vec::new();
            }
            let Ok(rows) = serde_json::from_slice::<Vec<Value>>(&output.stdout) else {
                return Vec::new();
            };
            let mut folders = Vec::new();
            for row in rows {
                let kind = row.get("kind").and_then(|v| v.as_str());
                let machine: Option<Option<String>> = match kind {
                    None => Some(None),
                    Some("ssh") => {
                        let host = row.get("host").and_then(|v| v.as_str()).unwrap_or("");
                        let user = row.get("user").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                        let port = row.get("port").and_then(|v| v.as_u64());
                        let mut m = String::new();
                        if let Some(u) = user {
                            m.push_str(u);
                            m.push('@');
                        }
                        m.push_str(host);
                        if let Some(p) = port {
                            m.push(':');
                            m.push_str(&p.to_string());
                        }
                        Some(Some(m))
                    }
                    Some(_) => None,
                };
                if machine != Some(destination.clone()) {
                    continue;
                }
                if let Some(paths) = row.get("paths").and_then(|v| v.as_str()) {
                    for line in paths.lines().map(str::trim).filter(|s| !s.is_empty()) {
                        if !folders.iter().any(|f| f == line) {
                            folders.push(line.to_string());
                        }
                    }
                }
            }
            folders
        }
    }

    /// Validates a mirror hub address + token against `/api/health` without mutating any state.
    pub async fn check_mirror_hub(&self, input: &Value) -> Result<CheckedMirrorHub> {
        // load-bearing: replacing an existing mirror set directly would orphan its remotes/tokens.
        if self.mirror_hub_url().is_some() {
            return Err(anyhow!(
                "This Mac already mirrors another Mac. Stop mirroring first."
            ));
        }
        let raw_url = input
            .get("hubUrl")
            .or_else(|| input.get("serverUrl"))
            .or_else(|| input.get("url"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Mirror hub URL is required."))?;
        let norm_url = normalize_url(raw_url);
        let parsed = reqwest::Url::parse(&norm_url)
            .map_err(|_| anyhow!("Enter a valid http:// or https:// mirror hub URL."))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(anyhow!("Mirror hub URL must use http:// or https://."));
        }
        let host = parsed
            .host_str()
            .filter(|h| !h.trim().is_empty())
            .ok_or_else(|| anyhow!("Mirror hub URL must include a hostname."))?
            .to_string();
        let display_host = match parsed.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.clone(),
        };
        if crate::browser_proxy::is_loopback_hostname(&host) {
            return Err(anyhow!("That address is this Mac's own server."));
        }
        if let Some(local_hub) = self.hub_profile() {
            if normalize_url(&local_hub.server_url) == norm_url {
                return Err(anyhow!("That address is this Mac's own server."));
            }
        }
        let token = input
            .get("accessToken")
            .or_else(|| input.get("token"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if token.is_empty() {
            return Err(anyhow!("Enter that Mac's access token."));
        }

        // Probe `/api/health` with the supplied token BEFORE persisting any mirror state.
        let health_url = format!("{}/api/health", norm_url.trim_end_matches('/'));
        let resp = self
            .http
            .get(&health_url)
            .timeout(Duration::from_secs(8))
            .header("Authorization", format!("Bearer {token}"))
            .header("X-AgentsDock-Token", token)
            .send()
            .await
            .map_err(|e| anyhow!("Could not reach {display_host}: {e}"))?;
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(anyhow!("{display_host} did not accept that access token."));
        }
        if !(200..300).contains(&status) {
            return Err(anyhow!("{display_host} returned HTTP {status}."));
        }
        let health: Value = resp
            .json()
            .await
            .map_err(|_| anyhow!("{display_host} is not an AgentsDock server."))?;
        if health.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(anyhow!("{display_host} is not an AgentsDock server."));
        }
        let remote_identity = health
            .get("server_identity")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if let (Some(rem_id), Some(local_id)) = (
            remote_identity.as_deref(),
            self.hub_profile().and_then(|h| h.server_identity),
        ) {
            if rem_id == local_id.trim() {
                return Err(anyhow!("That address is this Mac's own server."));
            }
        }

        Ok(CheckedMirrorHub {
            hub_url: norm_url,
            server_identity: remote_identity,
            access_token: token.to_string(),
            ssh_host: host,
        })
    }

    pub async fn start_mirror(&self, input: &Value) -> Result<Value> {
        let checked = self.check_mirror_hub(input).await?;
        let mirror_profile = StoredProfile {
            id: "mirror-hub".to_string(),
            // Named `local` just as on the mirrored Mac (matching Electron `settings.ts::startMirror`).
            name: "local".to_string(),
            server_url: checked.hub_url.clone(),
            access_token: checked.access_token,
            server_identity: checked.server_identity,
            server_setup_complete: true,
            ssh_host: Some(checked.ssh_host),
            ssh_forward: false,
            hidden: false,
        };
        {
            let mut store = self.profile_store.write();
            store.mirror = Some(PersistedMirrorSet {
                hub_url: checked.hub_url.clone(),
                active_profile_id: mirror_profile.id.clone(),
                profiles: vec![mirror_profile.clone()],
            });
        }
        {
            let mut rts = self.runtimes.write();
            rts.clear();
            rts.insert(
                mirror_profile.id.clone(),
                ProfileRuntime {
                    connection_state: "connecting".to_string(),
                    ..Default::default()
                },
            );
        }
        self.profile_generation.fetch_add(1, Ordering::SeqCst);
        self.abort_profile_scoped_streams();
        self.team_hub.reset_runtime_for_profile_switch();
        self.persist_profiles();
        let _ = self.reconcile_hub_remotes().await;
        self.emit_profiles_snapshot();
        self.emit(
            "app:relaunch-requested",
            json!({ "reason": "mirror-start", "mirrorHubUrl": checked.hub_url }),
        );
        Ok(self.public_profile(&mirror_profile))
    }

    pub fn stop_mirror(self: &Arc<Self>) -> Result<Value> {
        let (removed_profiles, kept_aliases, restored_active_id) = {
            let mut store = self.profile_store.write();
            let removed = store
                .mirror
                .take()
                .map(|m| m.profiles)
                .unwrap_or_default();
            if !store
                .own_profiles
                .iter()
                .any(|p| p.id == store.own_active_profile_id)
            {
                if let Some(first) = store.own_profiles.first() {
                    store.own_active_profile_id = first.id.clone();
                }
            }
            let kept: HashSet<String> = store
                .own_profiles
                .iter()
                .filter_map(|p| managed_ssh_alias(p))
                .collect();
            (removed, kept, store.own_active_profile_id.clone())
        };
        {
            let mut rts = self.runtimes.write();
            for p in &removed_profiles {
                rts.remove(&p.id);
            }
            for p in self.all_profiles() {
                rts.entry(p.id).or_insert_with(|| ProfileRuntime {
                    connection_state: "connecting".to_string(),
                    ..Default::default()
                });
            }
        }
        for p in &removed_profiles {
            self.purge_profile_caches(&p.id, p.server_identity.as_deref());
            if let Some(alias) = managed_ssh_alias(p) {
                if !kept_aliases.contains(&alias) {
                    remove_managed_ssh_host_file(&alias);
                }
            }
        }
        self.profile_generation.fetch_add(1, Ordering::SeqCst);
        self.abort_profile_scoped_streams();
        self.team_hub.reset_runtime_for_profile_switch();
        self.persist_profiles();
        self.emit_profiles_snapshot();
        self.spawn_hub_event_stream();
        self.emit("app:relaunch-requested", json!({ "reason": "mirror-stop" }));
        Ok(json!({
            "activeProfileId": restored_active_id,
            "profiles": self.public_profiles(),
            "profileGeneration": self.profile_generation(),
        }))
    }

    async fn send_download_get(&self, profile: &StoredProfile, path: &str) -> Result<reqwest::Response> {
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.download_http.get(&url);
        if !profile.access_token.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
        }
        req.send().await.with_context(|| format!("Download request failed: {path}"))
    }

    async fn stream_response_to_target(
        &self,
        mut resp: reqwest::Response,
        target: &Path,
        progress: Option<(&str, &str, Option<u64>)>,
    ) -> Result<()> {
        if target.is_dir() {
            return Err(anyhow!("Download destination is a directory: {}", target.display()));
        }
        let parent_dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent_dir).await?;
        let part_path = parent_dir.join(format!(
            ".agentsdock-dl-{}.part",
            uuid::Uuid::new_v4().simple()
        ));

        let total = if let Some((_, _, declared_total)) = progress {
            let has_content_encoding = resp.headers().get("content-encoding").is_some();
            if has_content_encoding {
                resp.headers()
                    .get("x-uncompressed-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .or(declared_total)
            } else {
                resp.headers()
                    .get("content-length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .or(declared_total)
            }
        } else {
            None
        };

        let started_at = Instant::now();
        let mut last_reported_at: Option<Instant> = None;
        let mut written: u64 = 0;

        if let Some((save_id, display_name, _)) = progress {
            self.emit(
                "files:save-progress",
                json!({
                    "saveId": save_id,
                    "name": display_name,
                    "written": 0,
                    "total": total,
                }),
            );
            last_reported_at = Some(started_at);
        }

        let write_result: Result<()> = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part_path)
                .await?;
            while let Some(chunk) = resp.chunk().await? {
                file.write_all(&chunk).await?;
                written = written.saturating_add(chunk.len() as u64);
                if let Some((save_id, display_name, _)) = progress {
                    let now = Instant::now();
                    if last_reported_at
                        .map(|prev| now.duration_since(prev) >= Duration::from_millis(150))
                        .unwrap_or(true)
                    {
                        last_reported_at = Some(now);
                        let elapsed = now.duration_since(started_at).as_secs_f64();
                        let bps = if elapsed > 0.05 && written > 0 {
                            Some((written as f64 / elapsed).round() as u64)
                        } else {
                            None
                        };
                        let mut payload = json!({
                            "saveId": save_id,
                            "name": display_name,
                            "written": written,
                            "total": total,
                        });
                        if let (Some(rate), Some(obj)) = (bps, payload.as_object_mut()) {
                            obj.insert("bytesPerSecond".to_string(), json!(rate));
                        }
                        self.emit("files:save-progress", payload);
                    }
                }
            }
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&part_path, target).await?;
            Ok(())
        }
        .await;

        if write_result.is_err() {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        write_result
    }

    async fn write_bytes_atomically(target: &Path, bytes: &[u8]) -> Result<()> {
        if target.is_dir() {
            return Err(anyhow!("Download destination is a directory: {}", target.display()));
        }
        let parent_dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        tokio::fs::create_dir_all(parent_dir).await?;
        let part_path = parent_dir.join(format!(
            ".agentsdock-dl-{}.part",
            uuid::Uuid::new_v4().simple()
        ));
        let write_result: Result<()> = async {
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&part_path)
                .await?;
            file.write_all(bytes).await?;
            file.flush().await?;
            drop(file);
            tokio::fs::rename(&part_path, target).await?;
            Ok(())
        }
        .await;
        if write_result.is_err() {
            let _ = tokio::fs::remove_file(&part_path).await;
        }
        write_result
    }

    /// Downloads a session attachment or workspace file from the active Hub.
    /// When `dest_path` is supplied (e.g. from `NSSavePanel`), streams directly to that
    /// destination path and emits `files:save-progress`. When `dest_path` is omitted,
    /// writes into `<temp_dir>/AgentsDockFiles/<uuid>/<sanitized_basename>`.
    pub async fn download_session_file_to_path(
        &self,
        session_id: &str,
        file_obj: &Value,
        dest_path: Option<&str>,
    ) -> Result<String> {
        let explicit_dest = dest_path.map(str::trim).filter(|s| !s.is_empty());
        if let Some(d) = explicit_dest {
            if d.contains('\0') {
                return Err(anyhow!("Invalid download destination path"));
            }
            if Path::new(d).is_dir() {
                return Err(anyhow!("Download destination is a directory: {d}"));
            }
        }

        let profile = self.active_profile()?;
        let (default_name, display_name, declared_total, workspace_path, primary_hub_path) =
            if let Some(fid) = file_obj
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let fname = file_obj
                    .get("filename")
                    .or_else(|| file_obj.get("name"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("download.bin")
                    .to_string();
                let title = file_obj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&fname)
                    .to_string();
                let size = file_obj.get("size").and_then(|v| v.as_u64());
                (
                    fname,
                    title,
                    size,
                    None,
                    format!(
                        "/api/sessions/{}/files/{}",
                        pct_encode(session_id),
                        pct_encode(fid)
                    ),
                )
            } else if let Some(rel) = file_obj
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let fname = Path::new(rel)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("file.bin")
                    .to_string();
                let route = if rel.starts_with('/') {
                    "absolute-download"
                } else {
                    "download"
                };
                (
                    fname.clone(),
                    fname,
                    None,
                    Some(rel.to_string()),
                    format!(
                        "/api/sessions/{}/workspace/{}?path={}",
                        pct_encode(session_id),
                        route,
                        pct_encode(rel)
                    ),
                )
            } else {
                return Err(anyhow!("File descriptor missing id and path"));
            };

        let target = if let Some(d) = explicit_dest {
            PathBuf::from(d)
        } else {
            let safe_name = sanitize_download_filename(&default_name);
            std::env::temp_dir()
                .join("AgentsDockFiles")
                .join(uuid::Uuid::new_v4().simple().to_string())
                .join(safe_name)
        };

        let save_id = explicit_dest.map(|_| uuid::Uuid::new_v4().to_string());
        let download_res: Result<()> = async {
            let mut resp = self.send_download_get(&profile, &primary_hub_path).await?;
            let mut status = resp.status().as_u16();

            if let Some(ref ws_path) = workspace_path {
                let is_abs = ws_path.starts_with('/');
                if status == 404 {
                    drop(resp);
                    let preview_route = if is_abs { "absolute-preview" } else { "preview" };
                    let preview_path = format!(
                        "/api/sessions/{}/workspace/{}?path={}",
                        pct_encode(session_id),
                        preview_route,
                        pct_encode(ws_path)
                    );
                    resp = self.send_download_get(&profile, &preview_path).await?;
                    status = resp.status().as_u16();
                }
                if status == 404 || status == 415 {
                    drop(resp);
                    let file_route = if is_abs { "absolute-file" } else { "file" };
                    let file_path = format!(
                        "/api/sessions/{}/workspace/{}?path={}",
                        pct_encode(session_id),
                        file_route,
                        pct_encode(ws_path)
                    );
                    let (file_status, parsed) = self
                        .hub_json_with_status(
                            Some(&profile.id),
                            reqwest::Method::GET,
                            &file_path,
                            None,
                            HubAuthMode::Bearer,
                        )
                        .await?;
                    if !(200..300).contains(&file_status) {
                        return Err(anyhow!(
                            "{}",
                            Self::format_hub_error(file_status, &parsed)
                        ));
                    }
                    let content = parsed
                        .get("content")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow!("Workspace file response missing content"))?;
                    Self::write_bytes_atomically(&target, content.as_bytes()).await?;
                    return Ok(());
                }
            }

            if status >= 400 {
                let body_text = resp.text().await.unwrap_or_default();
                let parsed = serde_json::from_str::<Value>(&body_text)
                    .unwrap_or_else(|_| Value::String(body_text));
                return Err(anyhow!("{}", Self::format_hub_error(status, &parsed)));
            }

            let progress = save_id
                .as_deref()
                .map(|id| (id, display_name.as_str(), declared_total));
            self.stream_response_to_target(resp, &target, progress).await
        }
        .await;

        if let Some(id) = save_id {
            self.emit("files:save-progress", json!({ "saveId": id, "done": true }));
        }
        download_res?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// Downloads a session-linked file via `GET /api/sessions/{sid}/links/file?target=<encoded>`
    /// into `<temp_dir>/AgentsDockFiles/<uuid>/<sanitized_filename>`.
    pub async fn download_linked_file(&self, session_id: &str, target: &str) -> Result<Value> {
        let clean_target = target.trim();
        if session_id.trim().is_empty() || clean_target.is_empty() {
            return Err(anyhow!("sessionId and target are required"));
        }
        let profile = self.active_profile()?;
        let hub_path = format!(
            "/api/sessions/{}/links/file?target={}",
            pct_encode(session_id),
            pct_encode(clean_target)
        );
        let resp = self.send_download_get(&profile, &hub_path).await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(anyhow!("Linked file failed: 404"));
        }
        if status >= 400 {
            return Err(anyhow!("Linked file failed: {status}"));
        }
        let headers = resp.headers();
        let raw_filename = headers
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .and_then(extract_content_disposition_filename)
            .or_else(|| {
                Path::new(clean_target)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "file.bin".to_string());
        let safe_name = sanitize_download_filename(&raw_filename);
        let content_type = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let out_path = std::env::temp_dir()
            .join("AgentsDockFiles")
            .join(uuid::Uuid::new_v4().simple().to_string())
            .join(&safe_name);
        self.stream_response_to_target(resp, &out_path, None).await?;
        Ok(json!({
            "path": out_path.to_string_lossy(),
            "filename": safe_name,
            "content_type": content_type,
        }))
    }

    pub fn shutdown(&self) {
        self.quic_client.close_all_quic();
        self.browser_proxy.dispose_all();
        self.abort_runtime_refresh();
        if let Some(h) = self.hub_ws_abort.lock().take() {
            h.abort();
        }
        if let Some(h) = self.chat_warmer_abort.lock().take() {
            h.abort();
        }
        for (_, s) in self.session_streams.lock().drain() {
            s.abort.abort();
        }
        for (_, h) in self.group_ws_aborts.lock().drain() {
            h.abort();
        }
        for (_, t) in self.terminals.lock().drain() {
            t.abort.abort();
        }
        for (_, p) in self.ports.lock().drain() {
            p.abort.abort();
            for (_, ch) in p.conn_aborts.lock().drain() {
                ch.abort();
            }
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
            if s.trim() != "__KEEP__" {
                target.access_token = s.trim().to_string();
            }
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

fn managed_ssh_alias(profile: &StoredProfile) -> Option<String> {
    if !profile.ssh_forward {
        return None;
    }
    let name = profile.name.trim();
    if name.is_empty()
        || name.len() > 64
        || name == "."
        || name == ".."
        || !name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return None;
    }
    Some(name.to_string())
}

fn remove_managed_ssh_host_file(alias: &str) {
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let path = PathBuf::from(home).join(".agentsdock").join("ssh").join(alias);
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    // load-bearing: remove only files written by AgentsDock Forward SSH, never user or hub files.
    if content.starts_with("# Added by AgentsDock for the server ") {
        let _ = std::fs::remove_file(path);
    }
}

fn load_or_discover_profiles(
    user_data_dir: &Path,
    initial_hub_url: Option<&str>,
    initial_token: Option<&str>,
) -> ProfileStore {
    let profiles_path = user_data_dir.join("profiles.json");
    if let Ok(raw) = std::fs::read_to_string(&profiles_path) {
        if let Ok(file) = serde_json::from_str::<PersistedProfilesFile>(&raw) {
            if !file.profiles.is_empty() || file.mirror.as_ref().is_some_and(|m| !m.profiles.is_empty()) {
                let mut own_profiles = file.profiles;
                let mut own_active = file.active_profile_id;
                let mut mirror = file.mirror;
                // Migrate legacy flat mirror files (`mirror_hub_url` without isolated `mirror` set).
                if mirror.is_none() {
                    if let Some(murl) = file.mirror_hub_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        let norm = normalize_url(murl);
                        let remote_prefix = format!("{norm}/api/remote/");
                        let mut mirrored_profiles = Vec::new();
                        let mut remaining_own = Vec::new();
                        for mut p in own_profiles {
                            let u = normalize_url(&p.server_url);
                            if p.id == "mirror-hub" || u == norm || u.starts_with(&remote_prefix) {
                                if u == norm && p.name == "Mirrored Hub" {
                                    p.name = "local".to_string();
                                }
                                mirrored_profiles.push(p);
                            } else {
                                remaining_own.push(p);
                            }
                        }
                        own_profiles = remaining_own;
                        if !mirrored_profiles.is_empty() {
                            let mirror_active = if mirrored_profiles.iter().any(|p| p.id == own_active) {
                                own_active.clone()
                            } else {
                                mirrored_profiles[0].id.clone()
                            };
                            mirror = Some(PersistedMirrorSet {
                                hub_url: norm,
                                active_profile_id: mirror_active,
                                profiles: mirrored_profiles,
                            });
                            if let Some(origin) = file
                                .mirror_origin_profile_id
                                .filter(|id| own_profiles.iter().any(|p| &p.id == id))
                            {
                                own_active = origin;
                            } else if !own_profiles.iter().any(|p| p.id == own_active) {
                                if let Some(first) = own_profiles.first() {
                                    own_active = first.id.clone();
                                }
                            }
                        }
                    }
                }
                if own_profiles.is_empty() {
                    own_profiles.push(StoredProfile {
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
                    own_active = "local-default".to_string();
                } else if !own_profiles.iter().any(|p| p.id == own_active) {
                    own_active = own_profiles[0].id.clone();
                }
                let mut store = ProfileStore {
                    own_profiles,
                    own_active_profile_id: own_active,
                    mirror,
                };
                if let Some(url) = initial_hub_url.filter(|s| !s.trim().is_empty()) {
                    let norm = normalize_url(url);
                    let active_id = if let Some(p) = store
                        .active_profiles_mut()
                        .iter_mut()
                        .find(|p| normalize_url(&p.server_url) == norm)
                    {
                        if let Some(tok) = initial_token.filter(|t| !t.trim().is_empty()) {
                            p.access_token = tok.trim().to_string();
                        }
                        p.id.clone()
                    } else {
                        let id = "local-override".to_string();
                        store.active_profiles_mut().insert(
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
                        id
                    };
                    store.set_active_id(active_id);
                }
                return store;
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
        return ProfileStore {
            own_profiles: discovered,
            own_active_profile_id: active,
            mirror: None,
        };
    }

    if let Ok(home) = std::env::var("HOME") {
        let home_path = PathBuf::from(home);
        // Auto-discover the standard local Hub on 7850 if a local token/env file exists.
        let tok_7850 = std::env::var("AGENTS_SERVER_CONFIG_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .and_then(|d| read_token_file(&PathBuf::from(d.trim()).join("env")))
            .or_else(|| read_token_file(&home_path.join(".config").join("agents-server").join("env")))
            .or_else(|| read_token_file(&home_path.join(".agentsdock-server").join("env")))
            .or_else(|| read_token_file(&home_path.join(".config").join("agentsdock-local").join("env")))
            .or_else(|| read_token_file(&home_path.join(".agentsdock").join("token")))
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
    ProfileStore {
        own_profiles: discovered,
        own_active_profile_id: active,
        mirror: None,
    }
}

pub fn read_token_file(path: &Path) -> Option<String> {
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
                if matches!(
                    key,
                    "AGENTSDOCK_AGENT_TOKEN"
                        | "AGENT_TOKEN"
                        | "AGENTSDOCK_TOKEN"
                        | "AGENT_ACCESS_TOKEN"
                        | "ACCESS_TOKEN"
                ) {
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

pub fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        }
    }
    out
}

pub fn ws_protocol_header(protocols: &[&str], token: &str) -> String {
    let mut parts: Vec<String> = protocols.iter().map(|s| (*s).to_string()).collect();
    let tok = token.trim();
    if !tok.is_empty() {
        parts.push(format!("agentsdock-token.{}", base64url_encode(tok.as_bytes())));
    }
    // load-bearing: join with "," (no whitespace) because tungstenite matches server-selected
    // subprotocols against `Sec-WebSocket-Protocol` tokens without trimming leading spaces.
    parts.join(",")
}

/// Stateful streaming UTF-8 decoder that carries trailing incomplete multi-byte sequences
/// across WebSocket binary frames instead of corrupting split CJK / emoji codepoints.
#[derive(Debug, Default)]
pub struct Utf8StreamDecoder {
    pending: Vec<u8>,
}

impl Utf8StreamDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        let mut owned: Vec<u8>;
        let buf: &[u8] = if self.pending.is_empty() {
            bytes
        } else {
            owned = std::mem::take(&mut self.pending);
            owned.extend_from_slice(bytes);
            &owned
        };
        let mut out = String::with_capacity(buf.len());
        let mut pos = 0;
        while pos < buf.len() {
            match std::str::from_utf8(&buf[pos..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        if let Ok(valid) = std::str::from_utf8(&buf[pos..pos + valid_len]) {
                            out.push_str(valid);
                        }
                        pos += valid_len;
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            pos += invalid_len;
                        }
                        None => {
                            self.pending.extend_from_slice(&buf[pos..]);
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn flush(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let leftover = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&leftover).into_owned()
    }
}

/// Strips `/api/remote/<id>` from a hub remote proxy URL, returning the hub root URL.
pub fn strip_remote_proxy_suffix(server_url: &str) -> String {
    let norm = normalize_url(server_url);
    if let Some(idx) = norm.rfind("/api/remote/") {
        let rest = &norm[idx + "/api/remote/".len()..];
        if !rest.is_empty() && !rest.contains('/') {
            return norm[..idx].to_string();
        }
    }
    norm
}

fn is_safe_canvas_color(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'#' | b'(' | b')' | b',' | b'.' | b'%' | b' ' | b'-')
        })
}

/// Parses a `CanvasHostTheme` JSON string (or `"light"` / `"dark"` fallback) matching
/// `electron/src/main/canvas-protocol.ts:42-59`.
pub fn parse_canvas_theme(raw: &str) -> Value {
    let dark_default = json!({
        "background": "#282c33",
        "foreground": "#dce0e5",
        "muted": "#a9afbc",
        "border": "#464b57",
        "accent": "#74ade8",
        "kind": "dark"
    });
    let light_default = json!({
        "background": "#ffffff",
        "foreground": "#1f2328",
        "muted": "#656d76",
        "border": "#d0d7de",
        "accent": "#0969da",
        "kind": "light"
    });
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return dark_default;
    }
    if trimmed.eq_ignore_ascii_case("light") {
        return light_default;
    }
    if trimmed.eq_ignore_ascii_case("dark") {
        return dark_default;
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        let is_light = map.get("kind").and_then(|v| v.as_str()) == Some("light");
        let base = if is_light { &light_default } else { &dark_default };
        let color = |key: &str| -> String {
            let fallback = base.get(key).and_then(|v| v.as_str()).unwrap_or("#282c33");
            map.get(key)
                .and_then(|v| v.as_str())
                .filter(|s| is_safe_canvas_color(s))
                .unwrap_or(fallback)
                .to_string()
        };
        return json!({
            "background": color("background"),
            "foreground": color("foreground"),
            "muted": color("muted"),
            "border": color("border"),
            "accent": color("accent"),
            "kind": if is_light { "light" } else { "dark" },
        });
    }
    dark_default
}

/// Exact bridge shim matching `electron/src/main/canvas-protocol.ts:69-338`.
const CANVAS_BRIDGE_SHIM: &str = r#"(() => {
  const PAGE = "agentsdock-canvas";
  const HOST = "agentsdock-canvas-host";
  const post = message => window.parent.postMessage({ source: PAGE, message }, '*');
  window.webkit = { messageHandlers: { zedCanvas: { postMessage(raw) {
    let message = raw;
    if (typeof raw === 'string') { try { message = JSON.parse(raw); } catch {} }
    post(message);
  } } } };

  window.__agentsdockOpensCodeReferences = true;
  document.addEventListener('click', event => {
    if (document.body.classList.contains('zed-selecting')) return;
    const link = event.target instanceof Element ? event.target.closest('a[href]') : null;
    const href = link && link.getAttribute('href');
    if (href && !/^(?:https?:|mailto:|#)/i.test(href)) post({ kind: 'workspace-link', href });
  }, true);

  let ranges = [], at = -1;
  const ready = () => window.CSS && CSS.highlights && document.body;
  const ensureStyle = () => {
    if (!ready() || ensureStyle.done) return;
    try {
      const sheet = new CSSStyleSheet();
      sheet.replaceSync('::highlight(canvas-find){background:rgba(250,204,21,.45);color:inherit}::highlight(canvas-find-active){background:#f97316;color:#14181f}');
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
      ensureStyle.done = true;
    } catch (error) {}
  };
  const clearFind = () => {
    ranges = []; at = -1;
    if (window.CSS && CSS.highlights) { CSS.highlights.delete('canvas-find'); CSS.highlights.delete('canvas-find-active'); }
  };
  const reportFind = () => post({ type: 'find-result', total: ranges.length, active: ranges.length ? at + 1 : 0 });
  const collect = (query, matchCase) => {
    const found = [], needle = matchCase ? query : query.toLowerCase();
    const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT, node =>
      node.nodeValue && node.nodeValue.trim() && !(node.parentElement && node.parentElement.closest('script,style,noscript'))
        ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_REJECT);
    for (let node; (node = walker.nextNode());) {
      const hay = matchCase ? node.nodeValue : node.nodeValue.toLowerCase();
      for (let i = hay.indexOf(needle); i !== -1; i = hay.indexOf(needle, i + needle.length)) {
        const range = document.createRange();
        range.setStart(node, i); range.setEnd(node, i + query.length);
        found.push(range);
      }
    }
    return found;
  };
  const paintActive = () => {
    if (!ready()) return;
    if (at < 0) { CSS.highlights.delete('canvas-find-active'); return; }
    CSS.highlights.set('canvas-find-active', new Highlight(ranges[at]));
    const anchor = ranges[at].startContainer.parentElement;
    if (anchor && anchor.scrollIntoView) anchor.scrollIntoView({ block: 'center', inline: 'nearest' });
  };
  const runFind = (query, options) => {
    options = options || {};
    if (!query || !ready()) { clearFind(); reportFind(); return; }
    if (options.findNext && ranges.length) {
      at = (at + (options.forward === false ? -1 : 1) + ranges.length) % ranges.length;
    } else {
      ensureStyle();
      ranges = collect(query, !!options.matchCase);
      at = ranges.length ? 0 : -1;
      CSS.highlights.set('canvas-find', new Highlight(...ranges));
    }
    paintActive();
    reportFind();
  };

  window.__agentsdockComments = (() => {
    const norm = value => String(value || '').replace(/\s+/g, ' ').trim();
    let pins = [], active = null, layer = null, frame = 0, reported = '';
    const locate = pin => {
      const scope = pin.canvasId ? document.querySelector('[data-canvas-id="' + CSS.escape(pin.canvasId) + '"]') : null;
      const want = norm(pin.text).slice(0, 120);
      if (scope && scope.tagName.toLowerCase() === pin.tag && (!want || norm(scope.textContent).startsWith(want))) return scope;
      const root = scope || document.getElementById('root');
      if (root && want) for (const element of root.querySelectorAll(pin.tag)) if (norm(element.textContent).startsWith(want)) return element;
      return scope;
    };
    const place = () => {
      frame = 0;
      if (!layer) {
        const style = document.createElement('style');
        style.textContent = '#agentsdock-comment-pins{position:absolute;left:0;top:0;z-index:2147483646}'
          + '#agentsdock-comment-pins button{position:absolute;min-width:22px;height:22px;margin:0;padding:0 6px;border:2px solid var(--canvas-background);border-radius:11px 11px 11px 2px;background:var(--canvas-accent);color:var(--canvas-background);font:700 11px/16px -apple-system,sans-serif;cursor:pointer;box-shadow:0 1px 4px rgba(0,0,0,.35)}'
          + '#agentsdock-comment-pins button.active{transform:scale(1.25)}'
          + '[data-agentsdock-comment]{outline:2px dashed var(--canvas-accent)!important;outline-offset:3px}';
        document.head.appendChild(style);
        layer = document.createElement('div');
        layer.id = 'agentsdock-comment-pins';
        document.body.appendChild(layer);
        const root = document.getElementById('root') || document.body;
        new ResizeObserver(schedule).observe(document.body);
        new MutationObserver(schedule).observe(root, { subtree: true, childList: true, characterData: true, attributes: true, attributeFilter: ['class', 'style'] });
        window.addEventListener('resize', schedule);
      }
      for (const element of document.querySelectorAll('[data-agentsdock-comment]')) element.removeAttribute('data-agentsdock-comment');
      layer.replaceChildren();
      const located = [];
      for (const pin of pins) {
        const element = locate(pin);
        if (!element) continue;
        located.push(pin.id);
        const rect = element.getBoundingClientRect();
        const button = document.createElement('button');
        button.type = 'button';
        button.textContent = String(pin.number);
        button.title = pin.label || '';
        if (pin.id === active) { button.className = 'active'; element.setAttribute('data-agentsdock-comment', 'active'); }
        button.style.left = Math.max(0, rect.right + window.scrollX - 12) + 'px';
        button.style.top = Math.max(0, rect.top + window.scrollY - 12) + 'px';
        button.addEventListener('click', event => { event.preventDefault(); event.stopPropagation(); post({ kind: 'comment-open', id: pin.id }); });
        layer.appendChild(button);
      }
      const summary = located.join(',');
      if (summary !== reported) { reported = summary; post({ kind: 'comment-anchors', located }); }
    };
    const schedule = () => { if (!frame) frame = requestAnimationFrame(place); };
    return {
      set(next, nextActive) { pins = Array.isArray(next) ? next : []; active = nextActive || null; reported = null; schedule(); },
      focus(id) {
        active = id;
        const pin = pins.find(candidate => candidate.id === id);
        const element = pin && locate(pin);
        if (element && element.scrollIntoView) element.scrollIntoView({ block: 'center', inline: 'nearest' });
        schedule();
      },
    };
  })();

  window.__agentsdockToc = (() => {
    const norm = value => String(value || '').replace(/\s+/g, ' ').trim();
    const root = document.getElementById('root') || document.body;
    const container = document.createElement('agentsdock-toc');
    const shadow = container.attachShadow({ mode: 'open' });
    shadow.innerHTML = '<style>'
      + 'nav{box-sizing:border-box;position:fixed;z-index:2147483645;top:50%;right:12px;transform:translateY(-50%);max-width:min(240px,45vw);max-height:70vh;overflow:auto;overscroll-behavior:contain;padding:6px 0;border:1px solid var(--canvas-border);border-radius:8px;background:var(--canvas-background);box-shadow:0 4px 16px rgba(0,0,0,.25);font:12px/1.4 -apple-system,BlinkMacSystemFont,sans-serif}'
      + 'button{display:block;width:100%;margin:0;padding:3px 12px;border:0;border-left:2px solid transparent;background:none;color:var(--canvas-muted);font:inherit;text-align:left;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;cursor:pointer}'
      + 'button:hover{color:var(--canvas-foreground)}'
      + 'button.active{color:var(--canvas-accent);border-left-color:var(--canvas-accent)}'
      + '@supports (background:color-mix(in srgb,red,red)){nav{background:color-mix(in srgb,var(--canvas-background) 55%,transparent);-webkit-backdrop-filter:blur(3px);backdrop-filter:blur(3px)}}'
      + '@media (hover:hover) and (pointer:fine){nav{transform:translate(calc(100% + 6px),-50%);transition:transform .18s ease}nav.open,nav:has(:focus-visible){transform:translateY(-50%)}}'
      + '@media (pointer:coarse){button{padding-top:8px;padding-bottom:8px}}</style><nav hidden></nav>';
    const nav = shadow.querySelector('nav');
    const selectingStyle = document.createElement('style');
    selectingStyle.textContent = 'body.zed-selecting>agentsdock-toc{display:none}';
    document.head.appendChild(selectingStyle);
    document.body.appendChild(container);
    let visible = false, headings = [], buttons = [], signature = null, active = -1, frame = 0;
    const spy = () => {
      let next = 0;
      const atEnd = window.scrollY > 0 && window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - 2;
      headings.forEach((heading, index) => {
        const { top, height } = heading.getBoundingClientRect();
        if (height && (atEnd || top <= 48)) next = index;
      });
      if (next === active) return;
      if (buttons[active]) buttons[active].classList.remove('active');
      active = next;
      const button = buttons[active];
      if (!button) return;
      button.classList.add('active');
      if (button.offsetTop < nav.scrollTop || button.offsetTop + button.offsetHeight > nav.scrollTop + nav.clientHeight) nav.scrollTop = button.offsetTop - nav.clientHeight / 2;
    };
    const collect = () => {
      frame = 0;
      headings = [...root.querySelectorAll('h1,h2,h3')].filter(heading => norm(heading.textContent));
      const available = headings.length >= 2;
      const next = headings.map(heading => heading.tagName + norm(heading.textContent)).join('\n');
      if (next !== signature) {
        signature = next;
        const topLevel = Math.min(...headings.map(heading => Number(heading.tagName[1])));
        buttons = headings.map((heading, index) => {
          const button = document.createElement('button');
          button.type = 'button';
          button.textContent = button.title = norm(heading.textContent);
          button.style.paddingLeft = (12 + (Number(heading.tagName[1]) - topLevel) * 12) + 'px';
          button.addEventListener('click', event => {
            if (event.detail) button.blur();
            headings[index].scrollIntoView({ block: 'start', behavior: 'smooth' });
          });
          return button;
        });
        nav.replaceChildren(...buttons);
        active = -1;
        post({ kind: 'toc', available });
      }
      nav.hidden = !visible || !available;
      if (!nav.hidden) spy();
    };
    const schedule = () => { if (!frame) frame = requestAnimationFrame(collect); };
    new MutationObserver(schedule).observe(root, { subtree: true, childList: true, characterData: true });
    window.addEventListener('scroll', () => { if (!nav.hidden) schedule(); }, { passive: true });
    schedule();
    let closing = 0;
    const slideBack = () => {
      if (!closing && nav.classList.contains('open')) closing = setTimeout(() => { closing = 0; nav.classList.remove('open'); }, 300);
    };
    document.addEventListener('mousemove', event => {
      const { left, top, bottom, height } = nav.getBoundingClientRect();
      const start = nav.classList.contains('open') ? nav.offsetLeft : left;
      if (height && event.clientX >= start - 10 && event.clientY >= top && event.clientY <= bottom) { clearTimeout(closing); closing = 0; nav.classList.add('open'); }
      else slideBack();
    }, true);
    document.addEventListener('mouseout', event => { if (!event.relatedTarget) slideBack(); }, true);
    return { show(next) { visible = !!next; schedule(); } };
  })();

  window.addEventListener('message', event => {
    const data = event.data;
    if (!data || data.source !== HOST || typeof data.call !== 'string') return;
    if (data.call === 'find') { runFind(data.args && data.args[0], data.args && data.args[1]); return; }
    if (data.call === 'clear-find') { clearFind(); reportFind(); return; }
    if (data.call === 'set-comments') { window.__agentsdockComments.set(data.args && data.args[0], data.args && data.args[1]); return; }
    if (data.call === 'focus-comment') { window.__agentsdockComments.focus(data.args && data.args[0]); return; }
    if (data.call === 'set-toc') { window.__agentsdockToc.show(data.args && data.args[0]); return; }
    const host = globalThis.__zedCanvasHost;
    if (!host || typeof host[data.call] !== 'function') return;
    try { host[data.call](...(Array.isArray(data.args) ? data.args : [])); }
    catch (error) { post({ kind: 'error', error: String(error) }); }
  });
})();"#;

pub fn assemble_canvas_page(
    shell: &str,
    vendor: &str,
    javascript: &str,
    state: &Value,
    theme: &str,
) -> String {
    let theme_obj = parse_canvas_theme(theme);
    let mount = format!(
        "if (globalThis.__zedCanvasHost && typeof __zedCanvasHost.mount === 'function') {{ __zedCanvasHost.mount({}, {}); }}",
        serde_json::to_string(state).unwrap_or_else(|_| "{}".to_string()),
        serde_json::to_string(&theme_obj).unwrap_or_else(|_| "{}".to_string()),
    );
    let scripts: String = [CANVAS_BRIDGE_SHIM, vendor, javascript, mount.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|src| {
            format!(
                "<script src=\"data:application/javascript;base64,{}\"></script>",
                base64_encode(src.as_bytes())
            )
        })
        .collect();
    if shell.contains("<!--CANVAS_SCRIPTS-->") {
        shell.replace("<!--CANVAS_SCRIPTS-->", &scripts)
    } else {
        format!("{shell}{scripts}")
    }
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let body = input
        .trim()
        .split_once(";base64,")
        .map(|(_, rest)| rest)
        .unwrap_or_else(|| input.trim());
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in body.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let val: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(anyhow!("Invalid base64 byte")),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

fn sanitize_download_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "file.bin".to_string()
    } else {
        trimmed.chars().take(180).collect()
    }
}

fn extract_content_disposition_filename(header_val: &str) -> Option<String> {
    for part in header_val.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("filename*=") {
            let val = trimmed["filename*=".len()..].trim().trim_matches('"');
            let body = val
                .strip_prefix("UTF-8''")
                .or_else(|| val.strip_prefix("utf-8''"))
                .unwrap_or(val);
            let mut bytes = Vec::with_capacity(body.len());
            let raw = body.as_bytes();
            let mut i = 0;
            while i < raw.len() {
                if raw[i] == b'%' && i + 2 < raw.len() {
                    if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&raw[i + 1..i + 3]).unwrap_or(""), 16) {
                        bytes.push(v);
                        i += 3;
                        continue;
                    }
                }
                bytes.push(raw[i]);
                i += 1;
            }
            let decoded = String::from_utf8_lossy(&bytes).trim().to_string();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in header_val.split(';') {
        let trimmed = part.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("filename=") {
            let val = trimmed["filename=".len()..].trim().trim_matches('"').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub(crate) const TIMELINE_TAIL_LIMIT: u64 = 120;
pub(crate) const TIMELINE_DELTA_LIMIT: u64 = 480;
const PARALLEL_STREAM_MAX_KNOWN_LAG: u64 = 20;
const TOOL_OUTPUT_PREVIEW_CHARS: usize = 12_000;

fn has_timeline_change_signal(output: &str) -> bool {
    output.contains("diff --git ")
        || output.contains("*** Begin Patch")
        || output.contains("\n@@ ")
        || output.starts_with("@@ ")
}

/// Compacts oversized raw `tool_finished.output` strings from legacy/non-skeleton servers
/// (matching `electron/src/shared/event-compaction.ts`) so huge outputs never choke WKWebView.
pub(crate) fn compact_tool_output_event(ev: &mut Value) {
    let Some(obj) = ev.as_object_mut() else {
        return;
    };
    if obj.get("type").and_then(|v| v.as_str()) != Some("tool_finished") {
        return;
    }
    if obj.get("output_blob").is_some_and(|v| v.is_object()) {
        return;
    }
    let Some(raw) = obj.get("output").and_then(|v| v.as_str()) else {
        return;
    };
    if raw.len() <= TOOL_OUTPUT_PREVIEW_CHARS || has_timeline_change_signal(raw) {
        return;
    }
    let char_count = raw.chars().count();
    if char_count <= TOOL_OUTPUT_PREVIEW_CHARS {
        return;
    }
    let prefix: String = raw.chars().take(TOOL_OUTPUT_PREVIEW_CHARS).collect();
    if raw[prefix.len()..].starts_with("\n\n[AgentsDock omitted ") {
        return;
    }
    let omitted = char_count - TOOL_OUTPUT_PREVIEW_CHARS;
    obj.insert(
        "output".to_string(),
        Value::String(format!(
            "{prefix}\n\n[AgentsDock omitted {omitted} characters from this tool output]"
        )),
    );
}

pub(crate) fn compact_timeline_events_in_value(val: &mut Value) {
    if let Some(arr) = val.get_mut("events").and_then(|v| v.as_array_mut()) {
        for ev in arr.iter_mut() {
            compact_tool_output_event(ev);
        }
    }
}

struct ReconciledTimeline {
    snapshot: Value,
    latest_seq: u64,
    mode: &'static str,
    authoritative: bool,
    running: Option<bool>,
}

pub(crate) fn json_events_max_end_seq(events: &[Value]) -> Option<u64> {
    events
        .iter()
        .filter_map(|e| {
            e.get("merged_through_seq")
                .and_then(|s| s.as_u64())
                .into_iter()
                .chain(e.get("seq").and_then(|s| s.as_u64()))
                .max()
        })
        .max()
}

pub(crate) fn derive_has_more(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("hasMoreEvents").and_then(|v| v.as_bool()).unwrap_or(false)
        || obj.get("has_more").and_then(|v| v.as_bool()).unwrap_or(false)
        || obj.get("events_omitted_before").and_then(|v| v.as_u64()).unwrap_or(0) > 0
        || obj.get("semantic_omitted_before").and_then(|v| v.as_u64()).unwrap_or(0) > 0
}

pub(crate) fn normalize_timeline_snapshot(
    snap: &mut Value,
    cached_before: Option<&Value>,
    is_replace: bool,
) -> u64 {
    compact_timeline_events_in_value(snap);
    let latest_seq = snap
        .get("latest_seq")
        .and_then(|v| v.as_u64())
        .into_iter()
        .chain(
            snap.get("events")
                .and_then(|v| v.as_array())
                .and_then(|a| json_events_max_end_seq(a)),
        )
        .max()
        .unwrap_or(0);
    if let Some(obj) = snap.as_object_mut() {
        let queued = obj
            .get("queuedTurns")
            .or_else(|| obj.get("queued_turns"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let (files, files_total) = if is_replace {
            let files = obj
                .get("files")
                .filter(|v| v.is_array())
                .cloned()
                .or_else(|| {
                    cached_before
                        .and_then(|c| c.get("files"))
                        .filter(|v| v.is_array())
                        .cloned()
                })
                .unwrap_or_else(|| json!([]));
            let count = files.as_array().map(|a| a.len()).unwrap_or(0);
            (files, count)
        } else {
            let files = obj
                .get("files")
                .filter(|v| v.is_array())
                .cloned()
                .unwrap_or_else(|| json!([]));
            let count = obj
                .get("files")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .or_else(|| {
                    cached_before
                        .and_then(|c| c.get("filesTotal"))
                        .and_then(|v| v.as_u64())
                        .map(|n| n as usize)
                })
                .unwrap_or(0);
            (files, count)
        };
        let has_more = if is_replace {
            derive_has_more(obj)
        } else {
            let prev_has_more = cached_before
                .and_then(|c| c.as_object())
                .map(derive_has_more)
                .unwrap_or(false);
            prev_has_more || derive_has_more(obj)
        };
        let events_total = obj
            .get("eventsTotal")
            .or_else(|| obj.get("event_count"))
            .or_else(|| obj.get("total"))
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| {
                if is_replace {
                    None
                } else {
                    cached_before
                        .and_then(|c| c.get("eventsTotal"))
                        .filter(|v| !v.is_null())
                        .cloned()
                }
            });
        if is_replace {
            let next_before = if has_more {
                obj.get("next_before")
                    .filter(|v| !v.is_null())
                    .or_else(|| obj.get("before").filter(|v| !v.is_null()))
                    .or_else(|| {
                        obj.get("events")
                            .and_then(|v| v.as_array())
                            .and_then(|a| a.first())
                            .and_then(|e| e.get("seq"))
                    })
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            obj.insert("nextTimelineBefore".to_string(), next_before);
        }
        obj.insert("queuedTurns".to_string(), queued);
        obj.insert("files".to_string(), files);
        obj.insert("filesTotal".to_string(), json!(files_total));
        obj.insert("has_more".to_string(), json!(has_more));
        obj.insert("hasMoreEvents".to_string(), json!(has_more));
        obj.insert("historyVerified".to_string(), json!(true));
        obj.insert("queuedAsOfSeq".to_string(), json!(latest_seq));
        obj.insert("cachedAt".to_string(), json!(chrono::Utc::now().timestamp_millis()));
        obj.insert("latest_seq".to_string(), json!(latest_seq));
        if let Some(total) = events_total {
            obj.insert("eventsTotal".to_string(), total);
        }
    }
    latest_seq
}

/// Applies one live or delta timeline event to a cached `queuedTurns` array, matching
/// `electron/src/shared/queue.ts::updateQueuedTurns` so cached snapshots never lie about
/// `queuedAsOfSeq` after a live `turn_steered`/`turn_started`/`turn_unqueued` event.
pub(crate) fn reduce_cached_queued_turns_event(turns: &mut Vec<Value>, ev: &Value) {
    if ev.get("imported") == Some(&Value::Bool(true))
        && ev.get("metadata_only") == Some(&Value::Bool(true))
    {
        return;
    }
    let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let qid = ev
        .get("queued_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());

    let sort_by_position = |list: &mut Vec<Value>| {
        list.sort_by_key(|item| {
            item.get("position")
                .and_then(|v| v.as_u64())
                .unwrap_or(u64::MAX)
        });
    };

    if ev_type == "turn_steered" && ev["native_goal_steer"] == true
        && (ev["native_steer"] != true || ev["provider_user_authored"] != true
            || ev["run_id"].as_str().is_none_or(|id| id.trim().is_empty()))
    {
        return;
    }
    if matches!(ev_type, "turn_unqueued" | "turn_started" | "turn_steered") {
        if let Some(queued_id) = qid {
            turns.retain(|item| item.get("queued_id").and_then(|v| v.as_str()) != Some(queued_id));
        }
        return;
    }

    if matches!(ev_type, "turn_queued" | "turn_queue_delivery_fenced") {
        if let Some(queued_id) = qid {
            let fenced = ev_type == "turn_queue_delivery_fenced";
            let mut next = if let Some(qt) = ev.get("queued_turn").and_then(|v| v.as_object()) {
                qt.clone()
            } else {
                serde_json::Map::new()
            };
            next.insert("queued_id".to_string(), json!(queued_id));
            if let Some(sid) = ev.get("session_id").and_then(|v| v.as_str()) {
                next.entry("session_id".to_string()).or_insert_with(|| json!(sid));
            }
            if let Some(prompt) = ev.get("prompt").and_then(|v| v.as_str()) {
                next.entry("prompt".to_string()).or_insert_with(|| json!(prompt));
                next.entry("display_prompt".to_string()).or_insert_with(|| json!(prompt));
            } else {
                next.entry("prompt".to_string()).or_insert_with(|| json!(""));
            }
            if !next.contains_key("file_ids") {
                next.insert(
                    "file_ids".to_string(),
                    ev.get("file_ids").cloned().unwrap_or_else(|| json!([])),
                );
            }
            for key in [
                "backend",
                "position",
                "purpose",
                "job_id",
                "job_title",
                "job_scheduled_run_at",
                "source_session_id",
                "target_session_id",
                "chat_references",
                "team_references",
                "cross_chat_envelope_id",
                "secure_peer_envelope_id",
                "cross_chat_exchange_id",
                "cross_chat_exchange_leg_id",
                "cross_chat_exchange_status",
                "conversation_mode",
                "source_title",
                "shared_chat_id",
                "shared_chat_request_id",
                "author_label",
                "message_body",
                "message_revision",
                "message_edited_by_user",
            ] {
                if !next.contains_key(key) {
                    if let Some(val) = ev.get(key) {
                        if !val.is_null() {
                            next.insert(key.to_string(), val.clone());
                        }
                    }
                }
            }
            if !next.contains_key("created_at") {
                if let Some(ts) = ev.get("ts") {
                    next.insert("created_at".to_string(), ts.clone());
                }
            }
            next.insert("paused".to_string(), Value::Bool(fenced));
            next.insert(
                "pause_reason".to_string(),
                if fenced { json!("delivery_uncertain") } else { Value::Null },
            );
            next.insert(
                "promoted".to_string(),
                Value::Bool(ev.get("promoted") == Some(&Value::Bool(true))),
            );
            turns.retain(|item| item.get("queued_id").and_then(|v| v.as_str()) != Some(queued_id));
            turns.push(Value::Object(next));
            sort_by_position(turns);
        }
        return;
    }

    if ev_type == "turn_queue_paused" {
        let mut paused_ids: HashSet<&str> = HashSet::new();
        if let Some(arr) = ev.get("queued_ids").and_then(|v| v.as_array()) {
            for id in arr.iter().filter_map(|v| v.as_str()) {
                paused_ids.insert(id);
            }
        } else if let Some(queued_id) = qid {
            paused_ids.insert(queued_id);
        }
        if paused_ids.is_empty() {
            return;
        }
        for item in turns.iter_mut() {
            let Some(obj) = item.as_object_mut() else { continue };
            let matches_id = obj
                .get("queued_id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| paused_ids.contains(id));
            if !matches_id {
                continue;
            }
            let already_fenced = obj.get("paused") == Some(&Value::Bool(true))
                && matches!(
                    obj.get("pause_reason").and_then(|v| v.as_str()),
                    Some("stopped" | "delivery_uncertain")
                );
            if !already_fenced {
                obj.insert("paused".to_string(), Value::Bool(true));
                obj.insert("pause_reason".to_string(), json!("stopped"));
            }
        }
        return;
    }

    if ev_type == "turn_queue_run_now" {
        if let Some(queued_id) = qid {
            let superseded: HashSet<&str> = ev
                .get("superseded_queued_ids")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            if !superseded.is_empty() {
                turns.retain(|item| {
                    !item
                        .get("queued_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|id| superseded.contains(id))
                });
            }
            for item in turns.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    if obj.get("queued_id").and_then(|v| v.as_str()) == Some(queued_id) {
                        obj.insert("promoted".to_string(), Value::Bool(true));
                        obj.insert("paused".to_string(), Value::Bool(false));
                        obj.insert("pause_reason".to_string(), Value::Null);
                    }
                }
            }
        }
        return;
    }

    if ev_type == "turn_queue_updated" {
        if let Some(queued_id) = qid {
            for item in turns.iter_mut() {
                let Some(obj) = item.as_object_mut() else { continue };
                if obj.get("queued_id").and_then(|v| v.as_str()) != Some(queued_id) {
                    continue;
                }
                if let Some(qt) = ev.get("queued_turn").and_then(|v| v.as_object()) {
                    for (k, v) in qt {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                if let Some(prompt) = ev.get("prompt").and_then(|v| v.as_str()) {
                    obj.insert("prompt".to_string(), json!(prompt));
                    obj.insert("display_prompt".to_string(), json!(prompt));
                }
                for key in [
                    "file_ids",
                    "chat_references",
                    "team_references",
                    "conversation_mode",
                    "source_title",
                    "position",
                    "message_body",
                    "message_revision",
                    "message_edited_by_user",
                ] {
                    if let Some(val) = ev.get(key) {
                        if !val.is_null() {
                            obj.insert(key.to_string(), val.clone());
                        }
                    }
                }
            }
            sort_by_position(turns);
        }
        return;
    }

    if let Some(positions) = ev.get("positions").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
        let mut pos_map: HashMap<&str, Value> = HashMap::new();
        for entry in positions {
            if let (Some(id), Some(pos)) = (
                entry.get("queued_id").and_then(|v| v.as_str()),
                entry.get("position"),
            ) {
                pos_map.insert(id, pos.clone());
            }
        }
        for item in turns.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(id) = obj.get("queued_id").and_then(|v| v.as_str()) {
                    if let Some(pos) = pos_map.get(id) {
                        obj.insert("position".to_string(), pos.clone());
                    }
                }
            }
        }
        sort_by_position(turns);
    } else if let Some(queued_ids) = ev.get("queued_ids").and_then(|v| v.as_array()).filter(|a| !a.is_empty()) {
        let mut pos_map: HashMap<&str, usize> = HashMap::new();
        for (idx, entry) in queued_ids.iter().enumerate() {
            if let Some(id) = entry.as_str() {
                pos_map.insert(id, idx);
            }
        }
        for item in turns.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(id) = obj.get("queued_id").and_then(|v| v.as_str()) {
                    if let Some(&pos) = pos_map.get(id) {
                        obj.insert("position".to_string(), json!(pos));
                    }
                }
            }
        }
        sort_by_position(turns);
    }
}

pub fn health_contains_active_session(health: &Value, session_id: &str) -> bool {
    health
        .get("active")
        .or_else(|| health.get("active_sessions"))
        .and_then(|v| v.as_array())
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(session_id)))
        || health
            .get("active_runs")
            .and_then(|v| v.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .any(|row| row.get("session_id").and_then(|v| v.as_str()) == Some(session_id))
            })
}

fn event_turn_activity(ev: &Value) -> Option<bool> {
    if ev.get("metadata_only").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let imported = ev.get("imported").and_then(|v| v.as_bool()) == Some(true);
    let run_id = ev.get("run_id").and_then(|v| v.as_str()).unwrap_or("");
    if imported && run_id.starts_with("import_") {
        return None;
    }
    match ev.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "turn_started" => Some(true),
        "turn_finished" => Some(false),
        "turn_stopped" => {
            let native_steer = ev.get("native_steer").and_then(|v| v.as_bool()) == Some(true)
                || ev
                    .get("superseded_by_run_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty());
            if native_steer { None } else { Some(false) }
        }
        _ => None,
    }
}
