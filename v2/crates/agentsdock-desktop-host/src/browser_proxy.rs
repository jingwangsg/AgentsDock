//! Per-surface SOCKS5 + loopback HTTP reverse proxy for Browser surfaces, matching
//! `electron/src/main/browser-proxy.ts` (IPv4/IPv6/FQDN classification, SSRF blocking
//! for unspecified/link-local/IMDS/non-canonical numeric hosts, and Hub WS tunneling).

use agentsdock_proto::QuicClient;
use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

const FEDERATION_STREAM_MAGIC: [u8; 4] = *b"ADKF";
const FEDERATION_PROTO_VERSION: u8 = 1;
const OP_FED_TUNNEL_STREAM: u8 = 0x03;
const MAX_TUNNEL_META_BYTES: usize = 64 * 1024;
const PORT_TUNNEL_PROTOCOL: &str = "agentsdock-port-tunnel-v1";
const TOKEN_SUBPROTOCOL_PREFIX: &str = "agentsdock-token.";

const MAX_SOCKETS_PER_PROXY: usize = 64;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_CONNECTED: [u8; 10] = [5, 0, 0, 1, 127, 0, 0, 1, 0, 0];
const REPLY_NO_AUTH_METHOD: [u8; 2] = [5, 255];
const REPLY_NOT_ALLOWED: [u8; 10] = [5, 2, 0, 1, 0, 0, 0, 0, 0, 0];
const REPLY_UNSUPPORTED: [u8; 10] = [5, 7, 0, 1, 0, 0, 0, 0, 0, 0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpClassification {
    Loopback,
    Unspecified,
    LinkLocal,
    Other,
}

pub fn classify_ipv4(ip: Ipv4Addr) -> IpClassification {
    let o = ip.octets();
    if o[0] == 127 {
        IpClassification::Loopback
    } else if o[0] == 0 {
        IpClassification::Unspecified
    } else if o[0] == 169 && o[1] == 254 {
        IpClassification::LinkLocal
    } else {
        IpClassification::Other
    }
}

pub fn classify_ipv6(ip: Ipv6Addr) -> IpClassification {
    let b = ip.octets();
    if let Some(v4) = ip.to_ipv4_mapped() {
        return classify_ipv4(v4);
    }
    if b.iter().all(|&x| x == 0) {
        return IpClassification::Unspecified;
    }
    if b[..15].iter().all(|&x| x == 0) && b[15] == 1 {
        return IpClassification::Loopback;
    }
    if b[0] == 0xfe && (b[1] & 0xc0) == 0x80 {
        return IpClassification::LinkLocal;
    }
    // AWS IPv6 IMDS (fd00:ec2::254)
    if b[0] == 0xfd
        && b[1] == 0x00
        && b[2] == 0x0e
        && b[3] == 0xc2
        && b[4..14].iter().all(|&x| x == 0)
        && b[14] == 0x02
        && b[15] == 0x54
    {
        return IpClassification::LinkLocal;
    }
    IpClassification::Other
}

pub fn classify_ip(ip: IpAddr) -> IpClassification {
    match ip {
        IpAddr::V4(v4) => classify_ipv4(v4),
        IpAddr::V6(v6) => classify_ipv6(v6),
    }
}

pub fn is_non_canonical_numeric_host(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let all_numeric = labels.iter().all(|lbl| {
        !lbl.is_empty()
            && (lbl.bytes().all(|b| b.is_ascii_digit())
                || ((lbl.starts_with("0x") || lbl.starts_with("0X"))
                    && lbl.len() > 2
                    && lbl[2..].bytes().all(|b| b.is_ascii_hexdigit())))
    });
    if !all_numeric {
        return false;
    }
    // Canonical dotted-decimal IPv4 has exactly 4 segments with no leading zeros.
    if labels.len() != 4 {
        return true;
    }
    !labels.iter().all(|lbl| {
        if lbl.len() > 1 && lbl.starts_with('0') {
            return false;
        }
        lbl.parse::<u8>().is_ok()
    })
}

pub fn is_blocked_direct_dial_ip(ip: IpAddr) -> bool {
    matches!(
        classify_ip(ip),
        IpClassification::Loopback | IpClassification::Unspecified | IpClassification::LinkLocal
    )
}

pub fn is_loopback_hostname(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let unwrapped = h.trim_start_matches('[').trim_end_matches(']');
    if unwrapped == "localhost" || unwrapped.ends_with(".localhost") {
        return true;
    }
    unwrapped
        .parse::<IpAddr>()
        .map(|ip| classify_ip(ip) == IpClassification::Loopback)
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct BrowserProxyTarget {
    pub profile_id: String,
    pub hub_base_url: String,
    pub access_token: String,
    pub surface_id: String,
    pub all_hosts: bool,
    pub quic_addr: Option<String>,
    pub cert_fingerprint_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedBrowserSurface {
    pub surface_id: String,
    pub partition: String,
    pub proxy_url: String,
    pub socks_port: u16,
    pub bridge_proxy_prefix: String,
}

struct RunningBrowserProxy {
    target: BrowserProxyTarget,
    socks_port: u16,
    abort: tokio::task::AbortHandle,
}

struct RunningOriginProxy {
    local_port: u16,
    abort: tokio::task::AbortHandle,
}

type QuicTunnelCache = Mutex<HashMap<(String, String), (Arc<QuicClient>, quinn::Connection)>>;

pub struct BrowserProxyManager {
    proxies: Mutex<HashMap<String, RunningBrowserProxy>>,
    origins: Mutex<HashMap<(String, String, u16), RunningOriginProxy>>,
    quic_conns: Arc<QuicTunnelCache>,
}

impl BrowserProxyManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            proxies: Mutex::new(HashMap::new()),
            origins: Mutex::new(HashMap::new()),
            quic_conns: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn prepare_surface(
        &self,
        surface_id: &str,
        target: BrowserProxyTarget,
    ) -> Result<PreparedBrowserSurface> {
        let key = format!("{}:{surface_id}", target.profile_id);
        if let Some(existing) = self.proxies.lock().get(&key) {
            if existing.target.hub_base_url == target.hub_base_url
                && existing.target.all_hosts == target.all_hosts
                && existing.target.access_token == target.access_token
                && existing.target.quic_addr == target.quic_addr
                && existing.target.cert_fingerprint_sha256 == target.cert_fingerprint_sha256
            {
                return Ok(PreparedBrowserSurface {
                    surface_id: surface_id.to_string(),
                    partition: format!("persist:agentsdock-browser-{}", sanitize_partition(surface_id)),
                    proxy_url: format!("socks5://127.0.0.1:{}", existing.socks_port),
                    socks_port: existing.socks_port,
                    bridge_proxy_prefix: format!("/__bridge/browser-proxy/{surface_id}"),
                });
            }
        }
        if let Some(old) = self.proxies.lock().remove(&key) {
            old.abort.abort();
        }
        // Retire any cached per-origin loopback listeners for this surface when target config changed.
        {
            let mut origins = self.origins.lock();
            origins.retain(|(sid, _, _), running| {
                if sid == surface_id {
                    running.abort.abort();
                    false
                } else {
                    true
                }
            });
        }

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let socks_port = listener.local_addr()?.port();
        let active_sockets = Arc::new(AtomicUsize::new(0));
        let task_target = target.clone();
        let quic_cache = Arc::clone(&self.quic_conns);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                if active_sockets.load(Ordering::Relaxed) >= MAX_SOCKETS_PER_PROXY {
                    drop(socket);
                    continue;
                }
                let counter = Arc::clone(&active_sockets);
                let tgt = task_target.clone();
                let qc = Arc::clone(&quic_cache);
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let _ = handle_socks5_client(socket, &tgt, &qc).await;
                    counter.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });

        self.proxies.lock().insert(
            key,
            RunningBrowserProxy {
                target,
                socks_port,
                abort: handle.abort_handle(),
            },
        );

        Ok(PreparedBrowserSurface {
            surface_id: surface_id.to_string(),
            partition: format!("persist:agentsdock-browser-{}", sanitize_partition(surface_id)),
            proxy_url: format!("socks5://127.0.0.1:{socks_port}"),
            socks_port,
            bridge_proxy_prefix: format!("/__bridge/browser-proxy/{surface_id}"),
        })
    }

    /// Binds (or reuses) a dedicated loopback `127.0.0.1:<local_port>` L4 reverse proxy for
    /// `(surface_id, remote_host, remote_port)` so WebKit `<webview>` iframes load remote apps
    /// same-origin natively with full HTTP methods, Cookies, SSE, WebSocket HMR, and root-relative paths.
    pub async fn resolve_origin_port(
        &self,
        surface_id: &str,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<u16> {
        if remote_port == 0 {
            bail!("remote port must be between 1 and 65535");
        }
        let target = self
            .lookup_target(surface_id)
            .ok_or_else(|| anyhow!("Browser surface not prepared"))?;

        let normalized = remote_host.trim().trim_end_matches('.').to_ascii_lowercase();
        let unwrapped = normalized.trim_start_matches('[').trim_end_matches(']');
        if unwrapped.is_empty() || unwrapped.contains('%') || is_non_canonical_numeric_host(unwrapped) {
            bail!("Blocked non-canonical host");
        }
        let ip_class = unwrapped.parse::<IpAddr>().ok().map(classify_ip);
        if matches!(
            ip_class,
            Some(IpClassification::Unspecified | IpClassification::LinkLocal)
        ) {
            bail!("Blocked destination IP");
        }
        let is_loopback = ip_class == Some(IpClassification::Loopback) || is_loopback_hostname(unwrapped);
        if !is_loopback && !target.all_hosts {
            bail!("Direct host proxying not enabled for this surface");
        }

        let canonical_host = if is_loopback {
            "127.0.0.1".to_string()
        } else {
            unwrapped.to_string()
        };
        let cache_key = (surface_id.to_string(), canonical_host.clone(), remote_port);
        if let Some(existing) = self.origins.lock().get(&cache_key) {
            return Ok(existing.local_port);
        }

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let local_port = listener.local_addr()?.port();
        let active_sockets = Arc::new(AtomicUsize::new(0));
        let ws_host = if is_loopback { None } else { Some(canonical_host) };
        let quic_cache = Arc::clone(&self.quic_conns);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                if active_sockets.load(Ordering::Relaxed) >= MAX_SOCKETS_PER_PROXY {
                    drop(socket);
                    continue;
                }
                let _ = socket.set_nodelay(true);
                let counter = Arc::clone(&active_sockets);
                let tgt = target.clone();
                let host_opt = ws_host.clone();
                let qc = Arc::clone(&quic_cache);
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let _ = bridge_tcp_to_hub(socket, &tgt, remote_port, host_opt.as_deref(), &qc).await;
                    counter.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });

        let mut origins = self.origins.lock();
        if let Some(existing) = origins.get(&cache_key) {
            handle.abort();
            return Ok(existing.local_port);
        }
        origins.insert(
            cache_key,
            RunningOriginProxy {
                local_port,
                abort: handle.abort_handle(),
            },
        );
        Ok(local_port)
    }

    pub fn lookup_target(&self, surface_id: &str) -> Option<BrowserProxyTarget> {
        let guard = self.proxies.lock();
        guard
            .values()
            .find(|p| p.target.surface_id == surface_id)
            .map(|p| p.target.clone())
    }

    pub fn dispose_surface(&self, surface_id: &str) {
        if surface_id.is_empty() {
            return;
        }
        self.proxies.lock().retain(|_, p| {
            if p.target.surface_id == surface_id {
                p.abort.abort();
                false
            } else {
                true
            }
        });
        self.origins.lock().retain(|(sid, _, _), o| {
            if sid == surface_id {
                o.abort.abort();
                false
            } else {
                true
            }
        });
    }

    pub fn dispose_session(&self, session_id: &str) {
        self.dispose_surface(session_id);
    }

    /// Closes cached QUIC tunnel connections (e.g. on macOS sleep) while keeping local proxy
    /// listeners bound so requests reconnect cleanly after wake.
    pub fn suspend_quic(&self) -> usize {
        let entries: Vec<(Arc<QuicClient>, quinn::Connection)> = self
            .quic_conns
            .lock()
            .drain()
            .map(|(_, v)| v)
            .collect();
        let count = entries.len();
        for (client, conn) in entries {
            conn.close(0u32.into(), b"suspend");
            client.close();
        }
        count
    }

    pub fn dispose_all(&self) {
        for (_, p) in self.proxies.lock().drain() {
            p.abort.abort();
        }
        for (_, o) in self.origins.lock().drain() {
            o.abort.abort();
        }
        for (_, (client, conn)) in self.quic_conns.lock().drain() {
            conn.close(0u32.into(), b"dispose");
            client.close();
        }
    }
}

fn sanitize_partition(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

async fn handle_socks5_client(
    mut sock: TcpStream,
    target: &BrowserProxyTarget,
    quic_cache: &QuicTunnelCache,
) -> Result<()> {
    let mut header = [0u8; 2];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut header)).await??;
    if header[0] != 5 {
        let _ = sock.write_all(&REPLY_NO_AUTH_METHOD).await;
        return Ok(());
    }
    let n_methods = header[1] as usize;
    let mut methods = vec![0u8; n_methods];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut methods)).await??;
    if !methods.contains(&0u8) {
        let _ = sock.write_all(&REPLY_NO_AUTH_METHOD).await;
        return Ok(());
    }
    sock.write_all(&[5, 0]).await?;

    let mut req = [0u8; 4];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut req)).await??;
    if req[0] != 5 || req[1] != 1 || req[2] != 0 {
        let _ = sock.write_all(&REPLY_UNSUPPORTED).await;
        return Ok(());
    }

    let (host, ip_class) = match req[3] {
        1 => {
            let mut b = [0u8; 4];
            tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut b)).await??;
            let ip = Ipv4Addr::from(b);
            (ip.to_string(), Some(classify_ipv4(ip)))
        }
        4 => {
            let mut b = [0u8; 16];
            tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut b)).await??;
            let ip = Ipv6Addr::from(b);
            (ip.to_string(), Some(classify_ipv6(ip)))
        }
        3 => {
            let mut len_b = [0u8; 1];
            tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut len_b)).await??;
            if len_b[0] == 0 {
                let _ = sock.write_all(&REPLY_UNSUPPORTED).await;
                return Ok(());
            }
            let mut domain = vec![0u8; len_b[0] as usize];
            tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut domain)).await??;
            let h = String::from_utf8_lossy(&domain).into_owned();
            let cls = h.parse::<IpAddr>().ok().map(classify_ip);
            (h, cls)
        }
        _ => {
            let _ = sock.write_all(&REPLY_UNSUPPORTED).await;
            return Ok(());
        }
    };

    let mut port_b = [0u8; 2];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, sock.read_exact(&mut port_b)).await??;
    let port = u16::from_be_bytes(port_b);
    if port == 0 {
        let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
        return Ok(());
    }

    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let unwrapped = normalized.trim_start_matches('[').trim_end_matches(']');
    if unwrapped.is_empty() || unwrapped.contains('%') || is_non_canonical_numeric_host(unwrapped) {
        let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
        return Ok(());
    }
    if ip_class == Some(IpClassification::Unspecified) {
        let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
        return Ok(());
    }

    let is_loopback = ip_class == Some(IpClassification::Loopback) || is_loopback_hostname(unwrapped);
    if is_loopback || target.all_hosts {
        let ws_host = if is_loopback { None } else { Some(unwrapped) };
        match open_hub_tunnel_endpoint(target, port, ws_host, quic_cache).await {
            Ok(endpoint) => {
                sock.write_all(&REPLY_CONNECTED).await?;
                bridge_tcp_and_endpoint(sock, endpoint).await;
                Ok(())
            }
            Err(_) => {
                let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
                Ok(())
            }
        }
    } else {
        // Direct dial with DNS SSRF check (block loopback, unspecified, link-local, IMDS).
        if let Some(cls) = ip_class {
            if matches!(cls, IpClassification::Loopback | IpClassification::Unspecified | IpClassification::LinkLocal) {
                let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
                return Ok(());
            }
        }
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((unwrapped, port))
            .await
            .map(|it| it.collect())
            .unwrap_or_default();
        if addrs.is_empty() || addrs.iter().any(|a| is_blocked_direct_dial_ip(a.ip())) {
            let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
            return Ok(());
        }
        match TcpStream::connect(addrs[0]).await {
            Ok(mut upstream) => {
                sock.write_all(&REPLY_CONNECTED).await?;
                let _ = tokio::io::copy_bidirectional(&mut sock, &mut upstream).await;
                Ok(())
            }
            Err(_) => {
                let _ = sock.write_all(&REPLY_NOT_ALLOWED).await;
                Ok(())
            }
        }
    }
}

pub fn encode_canonical_b64url(raw: &str) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TBL[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TBL[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

#[derive(Serialize)]
struct QuicPortTunnelMeta<'a> {
    auth_token: &'a str,
    mode: &'static str,
    session_id: &'a str,
    port: u16,
    host: Option<&'a str>,
    priority: u8,
}

#[derive(Deserialize)]
struct QuicTunnelRespMeta {
    ok: bool,
    status: u16,
    #[serde(default)]
    error: Option<String>,
}

enum HubTunnelEndpoint {
    Quic(quinn::SendStream, quinn::RecvStream),
    WebSocket(tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>),
}

async fn get_or_connect_quic_tunnel(
    quic_cache: &QuicTunnelCache,
    quic_addr: &str,
    cert_fp: &str,
) -> Result<quinn::Connection> {
    let key = (quic_addr.to_string(), cert_fp.to_string());
    if let Some((_, conn)) = quic_cache.lock().get(&key) {
        if conn.close_reason().is_none() {
            return Ok(conn.clone());
        }
    }
    let sock_addr: SocketAddr = if let Ok(sa) = quic_addr.parse() {
        sa
    } else {
        tokio::net::lookup_host(quic_addr)
            .await?
            .next()
            .ok_or_else(|| anyhow!("failed to resolve QUIC address {quic_addr}"))?
    };
    let client = Arc::new(QuicClient::new_pinned(cert_fp)?);
    let conn = client.connect(sock_addr, "agentsdock.local").await?;
    let evicted = quic_cache.lock().insert(key, (client, conn.clone()));
    if let Some((old_c, old_conn)) = evicted {
        old_conn.close(0u32.into(), b"replaced");
        old_c.close();
    }
    Ok(conn)
}

async fn open_hub_quic_port_tunnel(
    target: &BrowserProxyTarget,
    port: u16,
    host: Option<&str>,
    quic_cache: &QuicTunnelCache,
) -> Result<(quinn::SendStream, quinn::RecvStream)> {
    let Some(qaddr) = target.quic_addr.as_deref().filter(|s| !s.trim().is_empty()) else {
        bail!("QUIC address unavailable");
    };
    let Some(fp) = target
        .cert_fingerprint_sha256
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        bail!("QUIC certificate fingerprint unavailable");
    };

    let conn = get_or_connect_quic_tunnel(quic_cache, qaddr, fp).await?;
    let (mut send, mut recv) = match conn.open_bi().await {
        Ok(pair) => pair,
        Err(_) => {
            quic_cache.lock().remove(&(qaddr.to_string(), fp.to_string()));
            let fresh = get_or_connect_quic_tunnel(quic_cache, qaddr, fp).await?;
            fresh.open_bi().await?
        }
    };

    let meta = QuicPortTunnelMeta {
        auth_token: &target.access_token,
        mode: "port_tunnel",
        session_id: &target.surface_id,
        port,
        host,
        priority: 2,
    };
    let json = serde_json::to_vec(&meta)?;
    let mut frame = Vec::with_capacity(6 + 4 + json.len());
    frame.extend_from_slice(&FEDERATION_STREAM_MAGIC);
    frame.push(FEDERATION_PROTO_VERSION);
    frame.push(OP_FED_TUNNEL_STREAM);
    frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
    frame.extend_from_slice(&json);
    send.write_all(&frame).await?;

    let mut len_buf = [0u8; 4];
    tokio::time::timeout(HANDSHAKE_TIMEOUT, recv.read_exact(&mut len_buf)).await??;
    let resp_len = u32::from_be_bytes(len_buf) as usize;
    if resp_len > MAX_TUNNEL_META_BYTES {
        bail!("QUIC tunnel response metadata too large");
    }
    let mut resp_buf = vec![0u8; resp_len];
    if resp_len > 0 {
        tokio::time::timeout(HANDSHAKE_TIMEOUT, recv.read_exact(&mut resp_buf)).await??;
    }
    let resp: QuicTunnelRespMeta = serde_json::from_slice(&resp_buf)?;
    if !resp.ok {
        let _ = send.reset(0u32.into());
        bail!(
            "QUIC port tunnel rejected ({}): {}",
            resp.status,
            resp.error.unwrap_or_else(|| "denied".into())
        );
    }
    Ok((send, recv))
}

async fn open_hub_tunnel_endpoint(
    target: &BrowserProxyTarget,
    port: u16,
    host: Option<&str>,
    quic_cache: &QuicTunnelCache,
) -> Result<HubTunnelEndpoint> {
    if let Ok((send, recv)) = open_hub_quic_port_tunnel(target, port, host, quic_cache).await {
        return Ok(HubTunnelEndpoint::Quic(send, recv));
    }
    let ws = open_hub_browser_tunnel(target, port, host).await?;
    Ok(HubTunnelEndpoint::WebSocket(ws))
}

async fn bridge_tcp_to_hub(
    sock: TcpStream,
    target: &BrowserProxyTarget,
    port: u16,
    host: Option<&str>,
    quic_cache: &QuicTunnelCache,
) -> Result<()> {
    let endpoint = open_hub_tunnel_endpoint(target, port, host, quic_cache).await?;
    bridge_tcp_and_endpoint(sock, endpoint).await;
    Ok(())
}

async fn bridge_tcp_and_endpoint(sock: TcpStream, endpoint: HubTunnelEndpoint) {
    match endpoint {
        HubTunnelEndpoint::Quic(mut q_send, mut q_recv) => {
            let (mut tcp_r, mut tcp_w) = sock.into_split();
            let t1 = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut tcp_r, &mut q_send).await;
                let _ = q_send.finish();
            });
            let t2 = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut q_recv, &mut tcp_w).await;
                let _ = tcp_w.shutdown().await;
            });
            let _ = tokio::join!(t1, t2);
        }
        HubTunnelEndpoint::WebSocket(ws) => {
            bridge_tcp_and_ws(sock, ws).await;
        }
    }
}

pub async fn open_hub_browser_tunnel(
    target: &BrowserProxyTarget,
    port: u16,
    host: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>> {
    let base = target.hub_base_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("ws://{base}")
    };
    // Matches `agentsdock-server-rs/src/port_tunnel.rs` and `server/agent_server.py`:
    // `/api/sessions/:id/ports/:port/tunnel/ws` with subprotocol-only token auth (Authorization header is forbidden).
    let mut url = format!(
        "{ws_base}/api/sessions/{}/ports/{port}/tunnel/ws",
        crate::state::pct_encode(&target.surface_id)
    );
    if let Some(h) = host {
        url.push_str("?host=");
        url.push_str(&crate::state::pct_encode(h));
    }
    let mut req = url.into_client_request()?;
    let protos = if !target.access_token.is_empty() {
        format!(
            "{PORT_TUNNEL_PROTOCOL}, {TOKEN_SUBPROTOCOL_PREFIX}{}",
            encode_canonical_b64url(&target.access_token)
        )
    } else {
        PORT_TUNNEL_PROTOCOL.to_string()
    };
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", protos.parse()?);
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .map_err(|e| anyhow!("browser tunnel connect failed: {e}"))?;
    Ok(ws)
}

async fn bridge_tcp_and_ws(
    sock: TcpStream,
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut r, mut w) = sock.into_split();
    let t1 = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if ws_tx.send(WsMessage::Binary(buf[..n].to_vec())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });
    let t2 = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_rx.next().await {
            match msg {
                WsMessage::Binary(b) => {
                    if w.write_all(&b).await.is_err() {
                        break;
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
        let _ = w.shutdown().await;
    });
    let _ = tokio::join!(t1, t2);
}
