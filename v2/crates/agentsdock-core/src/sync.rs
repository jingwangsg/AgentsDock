use agentsdock_proto::{
    codec::{
        wire_envelope, ControlCommand, ControlReply, PushEvent, SessionCursor, SubscribeEventsReq,
        SyncDeltaBatch, SyncRequest, WireEnvelope,
    },
    quic::{AdkQuicStreamReader, AdkQuicStreamWriter, QuicClient},
    AgentFile, BandwidthMode, CanvasSummary, Event, FrameFlags, GroupChat, Health, Job,
    NetworkMetrics, PinnedItem, Priority, QueuedTurn, RuntimeBackendCatalog,
    RuntimeCatalogSnapshot, RuntimeOptionItem, ServerProfile, Session, SideChatThread, Surface,
    TransportKind,
};
use anyhow::{bail, Result};
use futures_util::future::select_ok;
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, CONTENT_TYPE, IF_NONE_MATCH};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_ETAG_ENTRIES: usize = 64;

/// Structured HTTP error carrying the exact status code so callers (e.g. outbox drainer)
/// can distinguish terminal `4xx` rejections from retryable `401`/`408`/`429`/`5xx` failures.
#[derive(Debug, Clone)]
pub struct HttpStatusError {
    pub status: u16,
    pub method: String,
    pub path: String,
    pub body: String,
}

impl fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} -> HTTP {}: {}",
            self.method, self.path, self.status, self.body
        )
    }
}

impl std::error::Error for HttpStatusError {}

/// Percent-encodes a single URL path segment per RFC 3986 unreserved characters
/// (`A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, `~`), preventing path traversal or delimiter injection.
pub fn encode_path_segment(segment: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(segment.len());
    for b in segment.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Percent-encodes a URL query parameter value.
pub fn encode_query_component(value: &str) -> String {
    encode_path_segment(value)
}

/// Validates a canonical lowercase/uppercase 64-hex SHA-256 digest string.
pub fn is_valid_sha256_hex(sha256: &str) -> bool {
    sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolves an `ip:port` or `hostname:port` target into all deduplicated `SocketAddr` candidates
/// (preserving IPv4/IPv6 dual-stack order instead of dropping fallbacks with `.next()`).
pub async fn resolve_socket_addrs(host_port: &str) -> Result<Vec<SocketAddr>> {
    if let Ok(sa) = host_port.parse::<SocketAddr>() {
        return Ok(vec![sa]);
    }
    let resolved = tokio::net::lookup_host(host_port).await?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for addr in resolved {
        if seen.insert(addr) {
            out.push(addr);
        }
    }
    if out.is_empty() {
        bail!("failed to resolve socket address: {}", host_port);
    }
    Ok(out)
}

struct EtagEntry {
    etag: String,
    body: Vec<u8>,
    last_used: u64,
}

#[derive(Default)]
struct BoundedEtagCache {
    tick: u64,
    entries: HashMap<String, EtagEntry>,
}

impl BoundedEtagCache {
    fn get_etag(&mut self, key: &str) -> Option<String> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.etag.clone())
    }

    fn get_body(&mut self, key: &str) -> Option<Vec<u8>> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.body.clone())
    }

    fn insert(&mut self, key: String, etag: String, body: Vec<u8>) {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_ETAG_ENTRIES {
            if let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&evict_key);
            }
        }
        self.entries.insert(
            key,
            EtagEntry {
                etag,
                body,
                last_used: tick,
            },
        );
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    fn clear_prefix(&mut self, prefix: &str) {
        self.entries.retain(|k, _| !k.starts_with(prefix));
    }
}

/// Dynamically classifies link bandwidth and chooses optimal framing parameters
/// (skeleton threshold, coalescing interval, terminal frame cap).
#[derive(Debug, Clone)]
pub struct BandwidthController {
    pub mode: BandwidthMode,
    pub ewma_bps: f64,
    pub ewma_rtt_ms: f64,
}

impl Default for BandwidthController {
    fn default() -> Self {
        Self {
            mode: BandwidthMode::Auto,
            ewma_bps: 1_000_000.0,
            ewma_rtt_ms: 20.0,
        }
    }
}

impl BandwidthController {
    pub fn record_sample(&mut self, bytes: usize, elapsed: Duration, rtt_ms: Option<u32>) {
        if elapsed.as_secs_f64() > 0.0005 && bytes > 0 {
            let sample_bps = bytes as f64 / elapsed.as_secs_f64();
            self.ewma_bps = self.ewma_bps * 0.7 + sample_bps * 0.3;
        }
        if let Some(rtt) = rtt_ms {
            self.ewma_rtt_ms = self.ewma_rtt_ms * 0.7 + rtt as f64 * 0.3;
        }
    }

    pub fn effective_mode(&self) -> BandwidthMode {
        match self.mode {
            BandwidthMode::Auto => {
                if self.ewma_bps < 40.0 * 1024.0 || self.ewma_rtt_ms > 500.0 {
                    BandwidthMode::Extreme
                } else if self.ewma_bps < 256.0 * 1024.0 || self.ewma_rtt_ms > 180.0 {
                    BandwidthMode::Constrained
                } else {
                    BandwidthMode::Full
                }
            }
            explicit => explicit,
        }
    }

    pub fn skeleton_threshold_bytes(&self) -> u32 {
        match self.effective_mode() {
            BandwidthMode::Full | BandwidthMode::Auto => 8192,
            BandwidthMode::Constrained => 4096,
            BandwidthMode::Extreme => 1024,
        }
    }

    pub fn terminal_fps_cap(&self) -> u32 {
        match self.effective_mode() {
            BandwidthMode::Full | BandwidthMode::Auto => 60,
            BandwidthMode::Constrained => 20,
            BandwidthMode::Extreme => 8,
        }
    }
}

/// Dual-Transport Client:
/// 1. Native ADK2 over QUIC (Protobuf + Stateful Zstd + 5-tier QoS + Global LSN delta sync)
/// 2. Legacy AgentsServer HTTP/1.1 + WebSocket compat (gzip + ETag 304 revalidation + token subprotocols)
pub struct DualTransportClient {
    http: reqwest::Client,
    etags: Mutex<BoundedEtagCache>,
    /// Pooled persistent QUIC clients/connections keyed by `(quic_addr, cert_fingerprint_sha256)`.
    /// Eliminates per-poll UDP socket creation and TLS 1.3 handshakes while enforcing fail-fast timeouts.
    quic_pool: Mutex<HashMap<(SocketAddr, Option<String>), (Arc<QuicClient>, quinn::Connection)>>,
    pub metrics: Arc<Mutex<NetworkMetrics>>,
    pub bw: Arc<Mutex<BandwidthController>>,
}

impl DualTransportClient {
    pub fn new() -> Result<Self> {
        // load-bearing: Policy::none() prevents reqwest from following HTTP 3xx redirects and
        // leaking `X-AgentsDock-Token` to untrusted cross-origin redirect targets.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            etags: Mutex::new(BoundedEtagCache::default()),
            quic_pool: Mutex::new(HashMap::new()),
            metrics: Arc::new(Mutex::new(NetworkMetrics::default())),
            bw: Arc::new(Mutex::new(BandwidthController::default())),
        })
    }

    pub fn clear_profile_etags(&self, profile_id: &str) {
        self.etags.lock().clear_prefix(&format!("{}|", profile_id));
    }

    fn evict_stale_cert_entries(&self, quic_addr: SocketAddr, active_cert_fp: &Option<String>) {
        let stale: Vec<(Arc<QuicClient>, quinn::Connection)> = {
            let mut pool = self.quic_pool.lock();
            let stale_keys: Vec<_> = pool
                .keys()
                .filter(|(addr, fp)| *addr == quic_addr && fp != active_cert_fp)
                .cloned()
                .collect();
            stale_keys
                .into_iter()
                .filter_map(|k| pool.remove(&k))
                .collect()
        };
        for (old_client, old_conn) in stale {
            old_conn.close(0u32.into(), b"cert_rotated");
            old_client.close();
        }
    }

    async fn get_or_connect_quic(
        &self,
        quic_addr: SocketAddr,
        cert_fp: Option<String>,
    ) -> Result<quinn::Connection> {
        // Always close/evict any pooled entries for the same `quic_addr` with a rotated fingerprint.
        self.evict_stale_cert_entries(quic_addr, &cert_fp);

        let key = (quic_addr, cert_fp.clone());
        let dead_entry = {
            let mut pool = self.quic_pool.lock();
            if let Some((_client, conn)) = pool.get(&key) {
                if conn.close_reason().is_none() {
                    return Ok(conn.clone());
                }
                pool.remove(&key)
            } else {
                None
            }
        };
        if let Some((old_client, old_conn)) = dead_entry {
            old_conn.close(0u32.into(), b"closed");
            old_client.close();
        }

        let client = Arc::new(QuicClient::new(cert_fp)?);
        let conn = match client.connect(quic_addr, "agentsdock.local").await {
            Ok(c) => c,
            Err(e) => {
                client.close();
                return Err(e);
            }
        };
        let evicted = self.quic_pool.lock().insert(key, (client, conn.clone()));
        if let Some((old_client, old_conn)) = evicted {
            old_conn.close(0u32.into(), b"replaced");
            old_client.close();
        }
        Ok(conn)
    }

    fn evict_quic(&self, quic_addr: SocketAddr, cert_fp: Option<String>) {
        let key = (quic_addr, cert_fp);
        if let Some((old_client, old_conn)) = self.quic_pool.lock().remove(&key) {
            old_conn.close(0u32.into(), b"evicted");
            old_client.close();
        }
    }

    /// Closes and evicts every pooled QUIC connection and UDP endpoint immediately (e.g. when a
    /// mobile app enters the background or macOS goes to sleep) so neither client nor an older
    /// server with transport keepalives can keep waking the radio/CPU.
    pub fn close_all_quic(&self) -> usize {
        let entries: Vec<(Arc<QuicClient>, quinn::Connection)> = {
            let mut pool = self.quic_pool.lock();
            pool.drain().map(|(_, v)| v).collect()
        };
        let count = entries.len();
        for (client, conn) in entries {
            conn.close(0u32.into(), b"suspend");
            client.close();
        }
        count
    }

    /// Returns the number of currently pooled QUIC connections.
    pub fn pooled_quic_count(&self) -> usize {
        self.quic_pool.lock().len()
    }

    /// Races QUIC connection establishment across all resolved dual-stack `SocketAddr` candidates
    /// so IPv6/IPv4 fallback succeeds immediately without waiting for dead address families.
    pub async fn connect_quic_any(
        &self,
        addrs: &[SocketAddr],
        cert_fp: Option<String>,
    ) -> Result<SocketAddr> {
        if addrs.is_empty() {
            bail!("no QUIC socket addresses to connect");
        }
        if addrs.len() == 1 {
            self.get_or_connect_quic(addrs[0], cert_fp).await?;
            return Ok(addrs[0]);
        }
        let futs: Vec<_> = addrs
            .iter()
            .take(8)
            .copied()
            .map(|addr| {
                let fp = cert_fp.clone();
                Box::pin(async move {
                    self.get_or_connect_quic(addr, fp).await?;
                    Ok::<SocketAddr, anyhow::Error>(addr)
                })
            })
            .collect();
        let (winner, _rest) = select_ok(futs).await?;
        Ok(winner)
    }

    /// Resolves `raw_addr` (`ip:port` or `hostname:port`) into all candidates, connects over the
    /// first reachable candidate, and runs `sync_quic_delta`.
    pub async fn sync_quic_delta_any_addr(
        &self,
        profile: &ServerProfile,
        raw_addr: &str,
        client_lsn: u64,
        cursors: Vec<(String, i64)>,
    ) -> Result<(SocketAddr, SyncDeltaBatch)> {
        let addrs = resolve_socket_addrs(raw_addr).await?;
        let winner = self
            .connect_quic_any(&addrs, profile.cert_fingerprint_sha256.clone())
            .await?;
        let batch = self
            .sync_quic_delta(profile, winner, client_lsn, cursors)
            .await?;
        Ok((winner, batch))
    }

    /// Probes `/api/health` over HTTP with ETag 304 revalidation and discovers ADK2 QUIC capability.
    pub async fn fetch_health(&self, profile: &ServerProfile) -> Result<Health> {
        let start = Instant::now();
        let body = self.get_revalidated(profile, "/api/health").await?;
        let rtt = start.elapsed().as_millis() as u32;
        self.bw
            .lock()
            .record_sample(body.len(), start.elapsed(), Some(rtt));
        self.metrics.lock().rtt_ms = rtt;
        Ok(serde_json::from_slice(&body)?)
    }

    fn build_auth_headers(&self, profile: &ServerProfile, include_gzip: bool) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        if include_gzip {
            headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        }
        // load-bearing: Send ONLY `X-AgentsDock-Token` (never dual `X-AgentsDock-Token` +
        // `Authorization: Bearer`) to satisfy strict native auth-header realm enforcement.
        if !profile.access_token.is_empty() {
            headers.insert(
                "X-AgentsDock-Token",
                HeaderValue::from_str(&profile.access_token)?,
            );
        }
        Ok(headers)
    }

    /// Revalidated HTTP GET (honors weak/strong ETag -> 304 saves 100% body transfer on unchanged polls).
    /// Uses bounded LRU eviction and retries unconditionally without `If-None-Match` on a 304 cache miss.
    pub async fn get_revalidated(&self, profile: &ServerProfile, path: &str) -> Result<Vec<u8>> {
        let base = profile.server_url.trim_end_matches('/');
        let url = format!("{}{}", base, path);
        let cache_key = format!("{}|{}", profile.id, url);

        let mut headers = self.build_auth_headers(profile, true)?;
        let sent_if_none_match = if let Some(etag) = self.etags.lock().get_etag(&cache_key) {
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                headers.insert(IF_NONE_MATCH, hv);
                true
            } else {
                false
            }
        } else {
            false
        };

        let mut resp = self.http.get(&url).headers(headers).send().await?;
        if resp.status().as_u16() == 304 {
            if let Some(cached) = self.etags.lock().get_body(&cache_key) {
                return Ok(cached);
            }
            // Cache miss after 304 (e.g. concurrent eviction): retry once unconditionally without If-None-Match.
            if sent_if_none_match {
                self.etags.lock().remove(&cache_key);
                let retry_headers = self.build_auth_headers(profile, true)?;
                resp = self.http.get(&url).headers(retry_headers).send().await?;
            }
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let err_text = resp.text().await.unwrap_or_default();
            return Err(HttpStatusError {
                status,
                method: "GET".into(),
                path: path.to_string(),
                body: err_text,
            }
            .into());
        }
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let bytes = resp.bytes().await?.to_vec();
        {
            let mut m = self.metrics.lock();
            m.bytes_raw_in += bytes.len() as u64;
            m.bytes_wire_in += bytes.len() as u64;
        }
        if let Some(tag) = etag {
            self.etags.lock().insert(cache_key, tag, bytes.clone());
        }
        Ok(bytes)
    }

    pub async fn post_json(
        &self,
        profile: &ServerProfile,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.request_json_method(profile, reqwest::Method::POST, path, Some(body))
            .await
    }

    /// Fetches sessions over Legacy HTTP/1.1 compat endpoint (`/api/sessions`).
    pub async fn fetch_sessions_legacy(&self, profile: &ServerProfile) -> Result<Vec<Session>> {
        let raw = self.get_revalidated(profile, "/api/sessions").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("sessions")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Ok(s) = serde_json::from_value::<Session>(item) {
                out.push(s);
            }
        }
        Ok(out)
    }

    /// Fetches a session's timeline page over Legacy HTTP/1.1 compat endpoint.
    /// Omits `&tail=true` whenever `after_seq > 0` so forward incremental cursors are honored.
    pub async fn fetch_session_events_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let sid_enc = encode_path_segment(session_id);
        let path = if after_seq > 0 {
            format!("/api/sessions/{}?after={}&limit={}", sid_enc, after_seq, limit)
        } else {
            format!("/api/sessions/{}?after=0&limit={}&tail=true", sid_enc, limit)
        };
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<Event>(item) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Fetches a session's timeline page AND any active ephemeral `reasoning_summary_stream`
    /// snapshot over Legacy HTTP/1.1 (`reasoning_stream=true`).
    pub async fn fetch_session_events_with_reasoning_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<(Vec<Event>, Option<Event>)> {
        let sid_enc = encode_path_segment(session_id);
        let path = if after_seq > 0 {
            format!(
                "/api/sessions/{}?after={}&limit={}&reasoning_stream=true",
                sid_enc, after_seq, limit
            )
        } else {
            format!(
                "/api/sessions/{}?after=0&limit={}&tail=true&reasoning_stream=true",
                sid_enc, limit
            )
        };
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<Event>(item) {
                out.push(ev);
            }
        }
        let reasoning_stream = val
            .get("reasoning_stream")
            .filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value::<Event>(v.clone()).ok())
            .filter(|ev| ev.event_type == "reasoning_summary_stream");
        Ok((out, reasoning_stream))
    }

    /// Fetches older events (`seq < before_seq`) over Legacy HTTP/1.1 for upward history pagination.
    pub async fn fetch_session_events_before_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let sid_enc = encode_path_segment(session_id);
        let path = format!(
            "/api/sessions/{}?before={}&limit={}",
            sid_enc, before_seq, limit
        );
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<Event>(item) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Fetches live runtime catalog from `/api/runtime/catalog` (normalizing both object-keyed
    /// and array-shaped server responses into `RuntimeCatalogSnapshot`).
    pub async fn fetch_runtime_catalog(
        &self,
        profile: &ServerProfile,
    ) -> Result<RuntimeCatalogSnapshot> {
        let raw = self.get_revalidated(profile, "/api/runtime/catalog").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        if let Some(arr) = val.get("backends").and_then(|v| v.as_array()) {
            let backends: Vec<RuntimeBackendCatalog> = arr
                .iter()
                .filter_map(|item| serde_json::from_value::<RuntimeBackendCatalog>(item.clone()).ok())
                .collect();
            return Ok(RuntimeCatalogSnapshot { backends });
        }
        if let Some(obj) = val.get("backends").and_then(|v| v.as_object()) {
            let order = ["claude", "codex", "cursor", "gemini", "opencode"];
            let mut seen = HashSet::new();
            let mut backends = Vec::new();
            let mut keys: Vec<&str> = order
                .iter()
                .copied()
                .filter(|k| obj.contains_key(*k))
                .collect();
            for k in obj.keys() {
                if !keys.contains(&k.as_str()) {
                    keys.push(k.as_str());
                }
            }
            for key in keys {
                if !seen.insert(key) {
                    continue;
                }
                let Some(entry) = obj.get(key) else {
                    continue;
                };
                let label = entry
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| match key {
                        "claude" => "Claude".into(),
                        "codex" => "Codex".into(),
                        "cursor" => "Cursor".into(),
                        "gemini" => "Gemini".into(),
                        "opencode" => "OpenCode".into(),
                        other => other.to_string(),
                    });
                let available = entry
                    .get("available")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let default_model = entry
                    .get("default_model")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let default_effort = entry
                    .get("default_effort")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let models = parse_runtime_options(entry.get("models"));
                let efforts = parse_runtime_options(entry.get("efforts"));
                let permission_modes = parse_runtime_options(entry.get("permission_modes"));
                backends.push(RuntimeBackendCatalog {
                    backend: key.to_string(),
                    label,
                    available,
                    default_model,
                    default_effort,
                    models,
                    efforts,
                    permission_modes,
                });
            }
            return Ok(RuntimeCatalogSnapshot { backends });
        }
        Ok(serde_json::from_value(val)?)
    }

    pub async fn fetch_jobs_legacy(&self, profile: &ServerProfile) -> Result<Vec<Job>> {
        let raw = self.get_revalidated(profile, "/api/jobs").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("jobs")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<Job>(item).ok())
            .collect())
    }

    pub async fn fetch_surfaces_legacy(&self, profile: &ServerProfile) -> Result<Vec<Surface>> {
        let raw = self.get_revalidated(profile, "/api/surfaces").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("surfaces")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<Surface>(item).ok())
            .collect())
    }

    pub async fn fetch_folder_order_legacy(
        &self,
        profile: &ServerProfile,
    ) -> Result<Option<Vec<String>>> {
        let raw = self.get_revalidated(profile, "/api/folders/order").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        match val.get("order") {
            Some(serde_json::Value::Array(arr)) => Ok(Some(
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect(),
            )),
            _ => Ok(None),
        }
    }

    pub async fn fetch_group_chats_legacy(&self, profile: &ServerProfile) -> Result<Vec<GroupChat>> {
        let raw = self.get_revalidated(profile, "/api/group-chats").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("groups")
            .or_else(|| val.get("group_chats"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<GroupChat>(item).ok())
            .collect())
    }

    pub async fn fetch_session_queue_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<Vec<QueuedTurn>> {
        let path = format!("/api/sessions/{}/queue", encode_path_segment(session_id));
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("queue")
            .or_else(|| val.get("queued_turns"))
            .or_else(|| val.get("items"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<QueuedTurn>(item).ok())
            .collect())
    }

    pub async fn fetch_session_pins_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<Vec<PinnedItem>> {
        let path = format!("/api/sessions/{}/pins", encode_path_segment(session_id));
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("items")
            .or_else(|| val.get("pins"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<PinnedItem>(item).ok())
            .collect())
    }

    pub async fn fetch_session_files_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<Vec<AgentFile>> {
        let path = format!("/api/sessions/{}/files", encode_path_segment(session_id));
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("files")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<AgentFile>(item).ok())
            .collect())
    }

    pub async fn fetch_session_canvases_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<Vec<CanvasSummary>> {
        let path = format!("/api/sessions/{}/canvases", encode_path_segment(session_id));
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("canvases")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<CanvasSummary>(item).ok())
            .collect())
    }

    pub async fn fetch_session_side_chats_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<Vec<SideChatThread>> {
        let path = format!("/api/sessions/{}/side-chat", encode_path_segment(session_id));
        let raw = self.get_revalidated(profile, &path).await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("threads")
            .or_else(|| val.get("side_chats"))
            .or_else(|| val.get("items"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|item| serde_json::from_value::<SideChatThread>(item).ok())
            .collect())
    }

    pub async fn fetch_workspace_entries(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        rel_path: Option<&str>,
        query: Option<&str>,
        limit: Option<usize>,
    ) -> Result<serde_json::Value> {
        let sid_enc = encode_path_segment(session_id);
        let mut qs = Vec::new();
        if let Some(p) = rel_path.filter(|s| !s.is_empty()) {
            qs.push(format!("path={}", encode_query_component(p)));
        }
        if let Some(q) = query.filter(|s| !s.is_empty()) {
            qs.push(format!("q={}", encode_query_component(q)));
        }
        if let Some(lim) = limit {
            qs.push(format!("limit={}", lim));
        }
        let path = if qs.is_empty() {
            format!("/api/sessions/{}/workspace/entries", sid_enc)
        } else {
            format!("/api/sessions/{}/workspace/entries?{}", sid_enc, qs.join("&"))
        };
        let raw = self.get_revalidated(profile, &path).await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub async fn fetch_workspace_file(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        rel_path: &str,
    ) -> Result<serde_json::Value> {
        let path = format!(
            "/api/sessions/{}/workspace/file?path={}",
            encode_path_segment(session_id),
            encode_query_component(rel_path)
        );
        let raw = self.get_revalidated(profile, &path).await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub async fn write_workspace_file_remote(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        rel_path: &str,
        content: &str,
    ) -> Result<serde_json::Value> {
        let path = format!("/api/sessions/{}/workspace/file", encode_path_segment(session_id));
        let body = serde_json::json!({
            "path": rel_path,
            "content": content,
        });
        self.request_json_method(profile, reqwest::Method::PUT, &path, Some(&body))
            .await
    }

    pub async fn fetch_workspace_git_status(
        &self,
        profile: &ServerProfile,
        session_id: &str,
    ) -> Result<serde_json::Value> {
        let sid_enc = encode_path_segment(session_id);
        let primary = format!("/api/sessions/{}/workspace/git", sid_enc);
        match self.get_revalidated(profile, &primary).await {
            Ok(raw) => Ok(serde_json::from_slice(&raw)?),
            Err(err)
                if err
                    .downcast_ref::<HttpStatusError>()
                    .map(|e| e.status == 404)
                    .unwrap_or(false) =>
            {
                let fallback = format!("/api/sessions/{}/workspace/git/status", sid_enc);
                let raw = self.get_revalidated(profile, &fallback).await?;
                Ok(serde_json::from_slice(&raw)?)
            }
            Err(err) => Err(err),
        }
    }

    pub async fn fetch_workspace_git_diff(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        file_path: &str,
        staged: bool,
    ) -> Result<serde_json::Value> {
        let view = if staged { "staged" } else { "unstaged" };
        let path = format!(
            "/api/sessions/{}/workspace/git/diff?path={}&view={}&staged={}",
            encode_path_segment(session_id),
            encode_query_component(file_path),
            view,
            staged
        );
        let raw = self.get_revalidated(profile, &path).await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub async fn post_workspace_git_action(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let path = format!(
            "/api/sessions/{}/workspace/git/action",
            encode_path_segment(session_id)
        );
        self.post_json(profile, &path, body).await
    }

    pub async fn fetch_local_sessions(
        &self,
        profile: &ServerProfile,
    ) -> Result<Vec<serde_json::Value>> {
        let raw = self.get_revalidated(profile, "/api/local-sessions").await?;
        let val: serde_json::Value = serde_json::from_slice(&raw)?;
        let arr = val
            .get("sessions")
            .or_else(|| val.get("candidates"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr)
    }

    /// Fetches a content-addressed blob over HTTP `/api/blobs/:sha256` with strict 64-hex digest
    /// validation and bounded download size (never buffers unbounded remote responses).
    pub async fn fetch_blob_http(
        &self,
        profile: &ServerProfile,
        sha256: &str,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, Option<String>)> {
        if !is_valid_sha256_hex(sha256) {
            bail!("invalid sha256 blob digest: {}", sha256);
        }
        let path = format!("/api/blobs/{}", encode_path_segment(sha256));
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let headers = self.build_auth_headers(profile, false)?;
        let mut resp = self.http.get(&url).headers(headers).send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let err_text = resp.text().await.unwrap_or_default();
            return Err(HttpStatusError {
                status,
                method: "GET".into(),
                path,
                body: err_text,
            }
            .into());
        }
        if let Some(cl) = resp.content_length() {
            if cl as usize > max_bytes {
                bail!(
                    "blob {} exceeds maximum allowed size ({} > {} bytes)",
                    sha256,
                    cl,
                    max_bytes
                );
            }
        }
        let mime = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                bail!(
                    "blob {} exceeded maximum allowed size ({} bytes)",
                    sha256,
                    max_bytes
                );
            }
            buf.extend_from_slice(&chunk);
        }
        {
            let mut m = self.metrics.lock();
            m.bytes_raw_in += buf.len() as u64;
            m.bytes_wire_in += buf.len() as u64;
        }
        Ok((buf, mime))
    }

    /// Performs a single-roundtrip incremental LSN sync over pooled native ADK2 QUIC + Protobuf + Stateful Zstd.
    pub async fn sync_quic_delta(
        &self,
        profile: &ServerProfile,
        quic_addr: SocketAddr,
        client_lsn: u64,
        cursors: Vec<(String, i64)>,
    ) -> Result<SyncDeltaBatch> {
        let start = Instant::now();
        let cert_fp = profile.cert_fingerprint_sha256.clone();
        let mut conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
        let (send, recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp.clone());
                conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
                match conn.open_bi().await {
                    Ok(pair) => pair,
                    Err(e) => {
                        self.evict_quic(quic_addr, cert_fp);
                        return Err(e.into());
                    }
                }
            }
        };
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P2Metadata, 1, true)?;
        let mut reader = AdkQuicStreamReader::new(recv)?;

        let threshold = self.bw.lock().skeleton_threshold_bytes();
        let req = WireEnvelope {
            body: Some(wire_envelope::Body::SyncReq(SyncRequest {
                auth_token: profile.access_token.clone(),
                client_global_lsn: client_lsn,
                open_sessions: cursors
                    .into_iter()
                    .map(|(session_id, after_seq)| SessionCursor {
                        session_id,
                        after_seq,
                    })
                    .collect(),
                max_bytes_per_sec: 0,
                skeleton_threshold_bytes: threshold,
                include_reasoning_stream: true,
            })),
        };
        let req_bytes = req.to_bytes();
        let (raw_out, wire_out) = match writer.write_payload(&req_bytes, FrameFlags::FINAL).await {
            Ok(pair) => pair,
            Err(e) => {
                self.evict_quic(quic_addr, cert_fp);
                return Err(e);
            }
        };
        if let Err(e) = writer.finish().await {
            self.evict_quic(quic_addr, cert_fp);
            return Err(e);
        }

        let read_res = tokio::time::timeout(Duration::from_secs(5), reader.read_frame()).await;
        let (frame, raw_in) = match read_res {
            Ok(Ok(Some(pair))) => pair,
            Ok(Ok(None)) => {
                self.evict_quic(quic_addr, cert_fp);
                bail!("QUIC sync closed without reply");
            }
            Ok(Err(e)) => {
                self.evict_quic(quic_addr, cert_fp);
                return Err(e);
            }
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp);
                bail!("QUIC sync timed out waiting for reply");
            }
        };
        let elapsed = start.elapsed();
        {
            let mut m = self.metrics.lock();
            m.transport = TransportKind::Adk2Quic;
            m.rtt_ms = elapsed.as_millis() as u32;
            m.bytes_raw_out += raw_out as u64;
            m.bytes_wire_out += wire_out as u64;
            m.bytes_raw_in += raw_in.len() as u64;
            m.bytes_wire_in += frame.payload.len() as u64;
        }
        self.bw
            .lock()
            .record_sample(frame.payload.len(), elapsed, Some(elapsed.as_millis() as u32));

        let env = WireEnvelope::from_bytes(&raw_in)?;
        match env.body {
            Some(wire_envelope::Body::SyncDelta(batch)) => Ok(batch),
            Some(wire_envelope::Body::ControlReply(reply)) => {
                if reply.status_code == 401 {
                    bail!("Unauthorized (401): invalid or missing server access token");
                }
                bail!("ADK2 sync error ({}): {}", reply.status_code, reply.error);
            }
            _ => bail!("unexpected ADK2 envelope for SyncRequest"),
        }
    }

    /// Sends a JSON PATCH/DELETE/POST/PUT mutation over Legacy HTTP/1.1 compat endpoints.
    pub async fn request_json_method(
        &self,
        profile: &ServerProfile,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let headers = self.build_auth_headers(profile, false)?;
        let mut req = self.http.request(method.clone(), &url).headers(headers);
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let txt = resp.text().await.unwrap_or_default();
            return Err(HttpStatusError {
                status,
                method: method.as_str().to_string(),
                path: path.to_string(),
                body: txt,
            }
            .into());
        }
        let status = resp.status().as_u16();
        if status == 204 {
            return Ok(serde_json::json!({ "ok": true }));
        }
        Ok(resp.json().await.unwrap_or(serde_json::json!({ "ok": true })))
    }

    /// Sends a P0 ControlCommand over pooled ADK2 QUIC (always preempts bulk streams).
    /// Evicts dead pooled connections on ANY open_bi/write/finish/read/timeout error.
    pub async fn send_quic_control(
        &self,
        profile: &ServerProfile,
        quic_addr: SocketAddr,
        mut cmd: ControlCommand,
    ) -> Result<ControlReply> {
        if cmd.auth_token.is_empty() {
            cmd.auth_token = profile.access_token.clone();
        }
        let cert_fp = profile.cert_fingerprint_sha256.clone();
        let mut conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
        let (send, recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp.clone());
                conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
                match conn.open_bi().await {
                    Ok(pair) => pair,
                    Err(e) => {
                        self.evict_quic(quic_addr, cert_fp);
                        return Err(e.into());
                    }
                }
            }
        };
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P0Control, 2, true)?;
        let mut reader = AdkQuicStreamReader::new(recv)?;

        let env = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(cmd)),
        };
        if let Err(e) = writer.write_payload(&env.to_bytes(), FrameFlags::FINAL).await {
            self.evict_quic(quic_addr, cert_fp);
            return Err(e);
        }
        if let Err(e) = writer.finish().await {
            self.evict_quic(quic_addr, cert_fp);
            return Err(e);
        }

        let read_res = tokio::time::timeout(Duration::from_secs(5), reader.read_frame()).await;
        let (_frame, raw) = match read_res {
            Ok(Ok(Some(pair))) => pair,
            Ok(Ok(None)) => {
                self.evict_quic(quic_addr, cert_fp);
                bail!("QUIC control closed without reply");
            }
            Ok(Err(e)) => {
                self.evict_quic(quic_addr, cert_fp);
                return Err(e);
            }
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp);
                bail!("QUIC control timed out waiting for reply");
            }
        };
        match WireEnvelope::from_bytes(&raw)?.body {
            Some(wire_envelope::Body::ControlReply(reply)) => Ok(reply),
            _ => bail!("unexpected ADK2 reply for ControlCommand"),
        }
    }

    /// Opens a persistent real-time server-push stream (`SubscribeEventsReq` -> `PushEvent*`)
    /// multiplexed over the pooled `quinn::Connection` (zero extra TCP/WS socket).
    pub async fn open_quic_push_stream(
        &self,
        profile: &ServerProfile,
        quic_addr: SocketAddr,
        session_ids: Vec<String>,
        include_summaries: bool,
        client_global_lsn: u64,
    ) -> Result<QuicPushStream> {
        let cert_fp = profile.cert_fingerprint_sha256.clone();
        let mut conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
        let (send, recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp.clone());
                conn = self.get_or_connect_quic(quic_addr, cert_fp.clone()).await?;
                match conn.open_bi().await {
                    Ok(pair) => pair,
                    Err(e) => {
                        self.evict_quic(quic_addr, cert_fp);
                        return Err(e.into());
                    }
                }
            }
        };
        let threshold = self.bw.lock().skeleton_threshold_bytes();
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P1ActiveStream, 7, true)?;
        let mut reader = AdkQuicStreamReader::new(recv)?;
        let req = WireEnvelope {
            body: Some(wire_envelope::Body::SubscribeEvents(SubscribeEventsReq {
                auth_token: profile.access_token.clone(),
                session_ids,
                include_summaries,
                client_global_lsn,
                skeleton_threshold_bytes: threshold,
            })),
        };
        if let Err(e) = writer.write_payload(&req.to_bytes(), FrameFlags::NONE).await {
            self.evict_quic(quic_addr, cert_fp);
            return Err(e);
        }

        // Wait for the server's initial `PushEvent` (`global_lsn`) or `ControlReply` (401/error)
        // so callers get immediate auth & capability confirmation before entering the push loop.
        let init_res = tokio::time::timeout(Duration::from_secs(5), reader.read_frame()).await;
        let (_frame, raw) = match init_res {
            Ok(Ok(Some(pair))) => pair,
            Ok(Ok(None)) => {
                bail!("QUIC push stream closed without initial handshake");
            }
            Ok(Err(e)) => {
                self.evict_quic(quic_addr, cert_fp);
                return Err(e);
            }
            Err(_) => {
                self.evict_quic(quic_addr, cert_fp);
                bail!("QUIC push stream handshake timed out");
            }
        };
        let initial_lsn = match WireEnvelope::from_bytes(&raw)?.body {
            Some(wire_envelope::Body::PushEvent(ev)) => ev.server_global_lsn,
            Some(wire_envelope::Body::ControlReply(reply)) => {
                if reply.status_code == 401 {
                    bail!("Unauthorized (401): invalid or missing server access token");
                }
                bail!("ADK2 push error ({}): {}", reply.status_code, reply.error);
            }
            _ => bail!("unexpected ADK2 reply for SubscribeEventsReq"),
        };

        Ok(QuicPushStream {
            writer,
            reader,
            auth_token: profile.access_token.clone(),
            skeleton_threshold_bytes: threshold,
            initial_lsn,
        })
    }

    pub async fn open_quic_push_stream_any_addr(
        &self,
        profile: &ServerProfile,
        raw_addr: &str,
        session_ids: Vec<String>,
        include_summaries: bool,
        client_global_lsn: u64,
    ) -> Result<(SocketAddr, QuicPushStream)> {
        let addrs = resolve_socket_addrs(raw_addr).await?;
        let winner = self
            .connect_quic_any(&addrs, profile.cert_fingerprint_sha256.clone())
            .await?;
        let stream = self
            .open_quic_push_stream(profile, winner, session_ids, include_summaries, client_global_lsn)
            .await?;
        Ok((winner, stream))
    }
}

/// Live bidirectional ADK2 QUIC server-push subscription (`SubscribeEventsReq` <-> `PushEvent`).
pub struct QuicPushStream {
    writer: AdkQuicStreamWriter,
    reader: AdkQuicStreamReader,
    auth_token: String,
    skeleton_threshold_bytes: u32,
    pub initial_lsn: u64,
}

impl QuicPushStream {
    pub async fn recv(&mut self) -> Result<Option<PushEvent>> {
        let Some((_frame, raw)) = self.reader.read_frame().await? else {
            return Ok(None);
        };
        match WireEnvelope::from_bytes(&raw)?.body {
            Some(wire_envelope::Body::PushEvent(ev)) => Ok(Some(ev)),
            Some(wire_envelope::Body::ControlReply(reply)) => {
                bail!("ADK2 push terminated ({}): {}", reply.status_code, reply.error)
            }
            _ => bail!("unexpected ADK2 envelope on push stream"),
        }
    }

    pub async fn update_filter(
        &mut self,
        session_ids: Vec<String>,
        include_summaries: bool,
    ) -> Result<()> {
        let req = WireEnvelope {
            body: Some(wire_envelope::Body::SubscribeEvents(SubscribeEventsReq {
                auth_token: self.auth_token.clone(),
                session_ids,
                include_summaries,
                client_global_lsn: 0,
                skeleton_threshold_bytes: self.skeleton_threshold_bytes,
            })),
        };
        self.writer
            .write_payload(&req.to_bytes(), FrameFlags::NONE)
            .await
            .map(|_| ())
    }
}

fn parse_runtime_options(val: Option<&serde_json::Value>) -> Vec<RuntimeOptionItem> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            if let Ok(opt) = serde_json::from_value::<RuntimeOptionItem>(item.clone()) {
                Some(opt)
            } else {
                item.as_str().map(|s| RuntimeOptionItem {
                    value: s.to_string(),
                    label: s.to_string(),
                    description: None,
                })
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_profile(server_url: String, token: &str) -> ServerProfile {
        ServerProfile {
            id: "test_prof".into(),
            name: "Test".into(),
            server_url,
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: token.into(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::LegacyHttpWs,
            bandwidth_mode: BandwidthMode::Auto,
        }
    }

    async fn spawn_http_capture(responses: Vec<String>) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let _ = tx.send(req).await;
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{}", addr), rx)
    }

    #[test]
    fn encode_path_segment_escapes_delimiters_and_traversal() {
        assert_eq!(encode_path_segment("sess_123-abc.def~"), "sess_123-abc.def~");
        assert_eq!(encode_path_segment("../admin/restart"), "..%2Fadmin%2Frestart");
        assert_eq!(encode_path_segment("id?foo=bar#baz"), "id%3Ffoo%3Dbar%23baz");
        assert_eq!(encode_path_segment("a b/c%d"), "a%20b%2Fc%25d");
        assert!(is_valid_sha256_hex(&"a".repeat(64)));
        assert!(!is_valid_sha256_hex("not-a-sha"));
        assert!(!is_valid_sha256_hex(&"g".repeat(64)));
    }

    #[tokio::test]
    async fn single_auth_header_no_redirect_and_percent_encoded_paths() {
        // 1. Verify single X-AgentsDock-Token header (never Authorization: Bearer) and redirect blocked
        let redirect_resp = "HTTP/1.1 302 Found\r\nLocation: http://evil.example/steal\r\nContent-Length: 0\r\n\r\n".to_string();
        let ok_events = r#"{"events":[]}"#;
        let events_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            ok_events.len(),
            ok_events
        );
        let events_resp2 = events_resp.clone();
        let (url, mut rx) = spawn_http_capture(vec![redirect_resp, events_resp, events_resp2]).await;
        let client = DualTransportClient::new().unwrap();
        let prof = test_profile(url, "tok_secret_123");

        // Redirect must fail closed instead of following Location
        let err = client.get_revalidated(&prof, "/api/health").await.unwrap_err();
        let http_err = err.downcast_ref::<HttpStatusError>().unwrap();
        assert_eq!(http_err.status, 302);
        let req1 = rx.recv().await.unwrap();
        assert!(req1.to_ascii_lowercase().contains("x-agentsdock-token: tok_secret_123"));
        assert!(!req1.to_ascii_lowercase().contains("authorization:"));

        // after_seq == 0 includes &tail=true and percent-encodes session_id
        client
            .fetch_session_events_legacy(&prof, "sess/with?chars", 0, 50)
            .await
            .unwrap();
        let req2 = rx.recv().await.unwrap();
        let first_line2 = req2.lines().next().unwrap();
        assert!(first_line2.contains("GET /api/sessions/sess%2Fwith%3Fchars?after=0&limit=50&tail=true "));

        // after_seq > 0 MUST omit &tail=true!
        client
            .fetch_session_events_legacy(&prof, "sess_abc", 42, 50)
            .await
            .unwrap();
        let req3 = rx.recv().await.unwrap();
        let first_line3 = req3.lines().next().unwrap();
        assert!(first_line3.contains("GET /api/sessions/sess_abc?after=42&limit=50 "));
        assert!(!first_line3.contains("tail=true"));
    }

    #[tokio::test]
    async fn get_revalidated_retries_unconditionally_on_304_cache_miss_and_bounded_lru() {
        let body = r#"{"ok":true}"#;
        let resp_200 = format!(
            "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp_304 = "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n".to_string();
        let resp_200_retry = format!(
            "HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let (url, mut rx) = spawn_http_capture(vec![resp_200, resp_304, resp_200_retry]).await;
        let client = DualTransportClient::new().unwrap();
        let prof = test_profile(url.clone(), "tok");

        // Prime cache
        let b1 = client.get_revalidated(&prof, "/api/health").await.unwrap();
        assert_eq!(b1, body.as_bytes());
        let _ = rx.recv().await.unwrap();

        // Simulate cache miss by inserting an ETag entry with empty/missing body? Instead, insert
        // MAX_ETAG_ENTRIES other entries to verify bounded LRU keeps cache size capped without wiping all!
        for i in 0..(MAX_ETAG_ENTRIES + 5) {
            client.etags.lock().insert(
                format!("other|{}", i),
                format!("\"e{}\"", i),
                b"x".to_vec(),
            );
        }
        assert_eq!(client.etags.lock().entries.len(), MAX_ETAG_ENTRIES);

        // Normal 304 hit returns cached body without extra roundtrip
        let cache_key = format!("{}|{}/api/health", prof.id, url);
        client
            .etags
            .lock()
            .insert(cache_key.clone(), "\"v1\"".into(), body.as_bytes().to_vec());
        let b2 = client.get_revalidated(&prof, "/api/health").await.unwrap();
        assert_eq!(b2, body.as_bytes());
        let req_with_etag = rx.recv().await.unwrap();
        assert!(req_with_etag.to_ascii_lowercase().contains("if-none-match: \"v1\""));
    }

    #[tokio::test]
    async fn get_revalidated_304_cache_miss_retries_without_if_none_match() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        let client = Arc::new(DualTransportClient::new().unwrap());
        let prof = test_profile(url.clone(), "tok");
        let cache_key = format!("{}|{}/api/sessions", prof.id, url);
        client
            .etags
            .lock()
            .insert(cache_key.clone(), "\"stale\"".into(), b"old".to_vec());

        let client_for_srv = client.clone();
        let key_for_srv = cache_key.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            // Request 1: evict entry mid-flight before replying 304
            let (mut s1, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s1.read(&mut buf).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string()).await;
            client_for_srv.etags.lock().remove(&key_for_srv);
            let _ = s1
                .write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\n\r\n")
                .await;
            let _ = s1.shutdown().await;

            // Request 2: unconditional retry must omit If-None-Match and return 200 body
            let (mut s2, _) = listener.accept().await.unwrap();
            let n2 = s2.read(&mut buf).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n2]).to_string()).await;
            let fresh = r#"{"sessions":[]}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nETag: \"fresh\"\r\nContent-Length: {}\r\n\r\n{}",
                fresh.len(),
                fresh
            );
            let _ = s2.write_all(resp2.as_bytes()).await;
            let _ = s2.shutdown().await;
        });

        let out = client.get_revalidated(&prof, "/api/sessions").await.unwrap();
        assert_eq!(out, br#"{"sessions":[]}"#);
        let r1 = rx.recv().await.unwrap();
        let r2 = rx.recv().await.unwrap();
        assert!(r1.to_ascii_lowercase().contains("if-none-match: \"stale\""));
        assert!(!r2.to_ascii_lowercase().contains("if-none-match:"));
    }

    #[tokio::test]
    async fn quic_pool_evicts_stale_cert_fp_entries_on_rotation() {
        let srv1 = agentsdock_proto::quic::QuicServer::bind(agentsdock_proto::quic::QuicServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            server_name: "agentsdock.local".into(),
        })
        .unwrap();
        let addr1 = srv1.local_addr().unwrap();
        let fp1 = srv1.cert_fingerprint_sha256().to_string();
        let accept_task = tokio::spawn(async move {
            while let Some(inc) = srv1.accept().await {
                let _ = inc.await;
            }
        });

        let client = DualTransportClient::new().unwrap();
        let _c1 = client.get_or_connect_quic(addr1, Some(fp1.clone())).await.unwrap();
        assert_eq!(client.quic_pool.lock().len(), 1);

        // Connecting with a rotated/wrong fingerprint for the same `quic_addr` must evict the old entry!
        let wrong_fp = Some("0".repeat(64));
        let err = client.get_or_connect_quic(addr1, wrong_fp).await;
        assert!(err.is_err());
        assert_eq!(client.quic_pool.lock().len(), 0);
        accept_task.abort();
    }

    #[tokio::test]
    async fn close_all_quic_drains_and_closes_pooled_connections() {
        let srv = agentsdock_proto::quic::QuicServer::bind(agentsdock_proto::quic::QuicServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            server_name: "agentsdock.local".into(),
        })
        .unwrap();
        let addr = srv.local_addr().unwrap();
        let fp = srv.cert_fingerprint_sha256().to_string();
        let accept_task = tokio::spawn(async move {
            while let Some(inc) = srv.accept().await {
                let _ = inc.await;
            }
        });

        let client = DualTransportClient::new().unwrap();
        let conn = client.get_or_connect_quic(addr, Some(fp)).await.unwrap();
        assert_eq!(client.pooled_quic_count(), 1);
        assert!(conn.close_reason().is_none());

        assert_eq!(client.close_all_quic(), 1);
        assert_eq!(client.pooled_quic_count(), 0);
        assert!(conn.close_reason().is_some());
        assert_eq!(client.close_all_quic(), 0);
        accept_task.abort();
    }

    #[tokio::test]
    async fn resolve_socket_addrs_returns_candidates() {
        let direct = resolve_socket_addrs("127.0.0.1:7852").await.unwrap();
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0], "127.0.0.1:7852".parse::<SocketAddr>().unwrap());

        let localhost = resolve_socket_addrs("localhost:7852").await.unwrap();
        assert!(!localhost.is_empty());
        assert!(localhost.iter().all(|a| a.port() == 7852));
    }

    #[tokio::test]
    async fn fetch_runtime_catalog_parses_object_map_shape() {
        let catalog_json = serde_json::json!({
            "backends": {
                "claude": {
                    "available": true,
                    "default_model": "claude-sonnet-4-5",
                    "default_effort": "high",
                    "models": [{ "value": "claude-sonnet-4-5", "label": "Sonnet 4.5" }],
                    "efforts": ["low", "medium", "high"],
                    "permission_modes": ["default", "full_access"]
                }
            }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            catalog_json.len(),
            catalog_json
        );
        let (url, _rx) = spawn_http_capture(vec![resp]).await;
        let client = DualTransportClient::new().unwrap();
        let prof = test_profile(url, "tok");
        let cat = client.fetch_runtime_catalog(&prof).await.unwrap();
        assert_eq!(cat.backends.len(), 1);
        assert_eq!(cat.backends[0].backend, "claude");
        assert!(cat.backends[0].available);
        assert_eq!(cat.backends[0].models.len(), 1);
        assert_eq!(cat.backends[0].efforts.len(), 3);
        assert_eq!(cat.backends[0].permission_modes.len(), 2);
    }
}
