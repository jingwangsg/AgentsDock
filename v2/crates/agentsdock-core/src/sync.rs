use agentsdock_proto::{
    codec::{wire_envelope, ControlCommand, ControlReply, SessionCursor, SyncDeltaBatch, SyncRequest, WireEnvelope},
    quic::{AdkQuicStreamReader, AdkQuicStreamWriter, QuicClient},
    BandwidthMode, Event, FrameFlags, Health, NetworkMetrics, Priority, ServerProfile, Session,
    TransportKind,
};
use anyhow::{anyhow, bail, Result};
use parking_lot::Mutex;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, IF_NONE_MATCH};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    etags: Mutex<HashMap<String, (String, Vec<u8>)>>,
    /// Pooled persistent QUIC clients/connections keyed by `(quic_addr, cert_fingerprint_sha256)`.
    /// Eliminates per-poll UDP socket creation and TLS 1.3 handshakes while enforcing fail-fast timeouts.
    quic_pool: Mutex<HashMap<(SocketAddr, Option<String>), (Arc<QuicClient>, quinn::Connection)>>,
    pub metrics: Arc<Mutex<NetworkMetrics>>,
    pub bw: Arc<Mutex<BandwidthController>>,
}

impl DualTransportClient {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            etags: Mutex::new(HashMap::new()),
            quic_pool: Mutex::new(HashMap::new()),
            metrics: Arc::new(Mutex::new(NetworkMetrics::default())),
            bw: Arc::new(Mutex::new(BandwidthController::default())),
        })
    }

    async fn get_or_connect_quic(
        &self,
        quic_addr: SocketAddr,
        cert_fp: Option<String>,
    ) -> Result<quinn::Connection> {
        let key = (quic_addr, cert_fp.clone());
        if let Some((_client, conn)) = self.quic_pool.lock().get(&key).cloned() {
            if conn.close_reason().is_none() {
                return Ok(conn);
            }
        }
        let client = Arc::new(QuicClient::new(cert_fp)?);
        let conn = client.connect(quic_addr, "agentsdock.local").await?;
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

    /// Probes `/api/health` over HTTP with ETag 304 revalidation and discovers ADK2 QUIC capability.
    pub async fn fetch_health(&self, profile: &ServerProfile) -> Result<Health> {
        let start = Instant::now();
        let body = self.get_revalidated(profile, "/api/health").await?;
        let rtt = start.elapsed().as_millis() as u32;
        self.bw.lock().record_sample(body.len(), start.elapsed(), Some(rtt));
        self.metrics.lock().rtt_ms = rtt;
        Ok(serde_json::from_slice(&body)?)
    }

    /// Revalidated HTTP GET (honors weak/strong ETag -> 304 saves 100% body transfer on unchanged polls).
    pub async fn get_revalidated(&self, profile: &ServerProfile, path: &str) -> Result<Vec<u8>> {
        let base = profile.server_url.trim_end_matches('/');
        let url = format!("{}{}", base, path);
        let cache_key = format!("{}|{}", profile.id, url);

        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        if !profile.access_token.is_empty() {
            headers.insert(
                "X-AgentsDock-Token",
                HeaderValue::from_str(&profile.access_token)?,
            );
            headers.insert(
                "Authorization",
                HeaderValue::from_str(&format!("Bearer {}", profile.access_token))?,
            );
        }
        if let Some((etag, _)) = self.etags.lock().get(&cache_key) {
            if let Ok(hv) = HeaderValue::from_str(etag) {
                headers.insert(IF_NONE_MATCH, hv);
            }
        }

        let resp = self.http.get(&url).headers(headers).send().await?;
        if resp.status().as_u16() == 304 {
            if let Some((_, cached)) = self.etags.lock().get(&cache_key) {
                return Ok(cached.clone());
            }
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let err_text = resp.text().await.unwrap_or_default();
            bail!("HTTP {} for {}: {}", status, path, err_text);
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
            let mut map = self.etags.lock();
            if map.len() > 32 {
                map.clear();
            }
            map.insert(cache_key, (tag, bytes.clone()));
        }
        Ok(bytes)
    }

    pub async fn post_json(
        &self,
        profile: &ServerProfile,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let base = profile.server_url.trim_end_matches('/');
        let url = format!("{}{}", base, path);
        let mut req = self.http.post(&url).json(body);
        if !profile.access_token.is_empty() {
            req = req
                .header("X-AgentsDock-Token", &profile.access_token)
                .header("Authorization", format!("Bearer {}", profile.access_token));
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            bail!("POST {} -> {}: {}", path, st, txt);
        }
        Ok(resp.json().await?)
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
    pub async fn fetch_session_events_legacy(
        &self,
        profile: &ServerProfile,
        session_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let path = format!(
            "/api/sessions/{}?after={}&limit={}&tail=true",
            session_id, after_seq, limit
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

    /// Performs a single-roundtrip incremental LSN sync over pooled native ADK2 QUIC + Protobuf + Stateful Zstd.
    pub async fn sync_quic_delta(
        &self,
        profile: &ServerProfile,
        quic_addr: SocketAddr,
        client_lsn: u64,
        cursors: Vec<(String, i64)>,
    ) -> Result<SyncDeltaBatch> {
        let start = Instant::now();
        let mut conn = self
            .get_or_connect_quic(quic_addr, profile.cert_fingerprint_sha256.clone())
            .await?;
        let (send, recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => {
                self.evict_quic(quic_addr, profile.cert_fingerprint_sha256.clone());
                conn = self
                    .get_or_connect_quic(quic_addr, profile.cert_fingerprint_sha256.clone())
                    .await?;
                conn.open_bi().await?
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
        let (raw_out, wire_out) = writer.write_payload(&req_bytes, FrameFlags::FINAL).await?;
        writer.finish().await?;

        let read_res = tokio::time::timeout(Duration::from_secs(5), reader.read_frame()).await;
        let (frame, raw_in) = match read_res {
            Ok(Ok(Some(pair))) => pair,
            Ok(Ok(None)) => {
                self.evict_quic(quic_addr, profile.cert_fingerprint_sha256.clone());
                bail!("QUIC sync closed without reply");
            }
            Ok(Err(e)) => {
                self.evict_quic(quic_addr, profile.cert_fingerprint_sha256.clone());
                return Err(e);
            }
            Err(_) => {
                self.evict_quic(quic_addr, profile.cert_fingerprint_sha256.clone());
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

    /// Sends a JSON PATCH/DELETE/POST mutation over Legacy HTTP/1.1 compat endpoints.
    pub async fn request_json_method(
        &self,
        profile: &ServerProfile,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}{}", profile.server_url.trim_end_matches('/'), path);
        let mut req = self.http.request(method.clone(), &url);
        if !profile.access_token.is_empty() {
            req = req
                .header("x-agentsdock-token", &profile.access_token)
                .header("Authorization", format!("Bearer {}", profile.access_token));
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            bail!("{} {} -> {}: {}", method, path, st, txt);
        }
        Ok(resp.json().await.unwrap_or(serde_json::json!({ "ok": true })))
    }

    /// Sends a P0 ControlCommand over pooled ADK2 QUIC (always preempts bulk streams).
    pub async fn send_quic_control(
        &self,
        profile: &ServerProfile,
        quic_addr: SocketAddr,
        mut cmd: ControlCommand,
    ) -> Result<ControlReply> {
        if cmd.auth_token.is_empty() {
            cmd.auth_token = profile.access_token.clone();
        }
        let mut conn = self
            .get_or_connect_quic(quic_addr, profile.cert_fingerprint_sha256.clone())
            .await?;
        let (send, recv) = match conn.open_bi().await {
            Ok(pair) => pair,
            Err(_) => {
                self.evict_quic(quic_addr, profile.cert_fingerprint_sha256.clone());
                conn = self
                    .get_or_connect_quic(quic_addr, profile.cert_fingerprint_sha256.clone())
                    .await?;
                conn.open_bi().await?
            }
        };
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P0Control, 2, true)?;
        let mut reader = AdkQuicStreamReader::new(recv)?;

        let env = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(cmd)),
        };
        writer
            .write_payload(&env.to_bytes(), FrameFlags::FINAL)
            .await?;
        writer.finish().await?;

        let (_frame, raw) = tokio::time::timeout(Duration::from_secs(5), reader.read_frame())
            .await
            .map_err(|_| anyhow!("QUIC control timed out waiting for reply"))??
            .ok_or_else(|| anyhow!("QUIC control closed without reply"))?;
        match WireEnvelope::from_bytes(&raw)?.body {
            Some(wire_envelope::Body::ControlReply(reply)) => Ok(reply),
            _ => bail!("unexpected ADK2 reply for ControlCommand"),
        }
    }
}
