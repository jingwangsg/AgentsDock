//! Per-surface SOCKS5 + loopback HTTP reverse proxy for Browser surfaces, matching
//! `electron/src/main/browser-proxy.ts` (IPv4/IPv6/FQDN classification, SSRF blocking
//! for unspecified/link-local/IMDS/non-canonical numeric hosts, and Hub WS tunneling).

use anyhow::{anyhow, Result};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as WsMessage;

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
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedBrowserSurface {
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

pub struct BrowserProxyManager {
    proxies: Mutex<HashMap<String, RunningBrowserProxy>>,
}

impl BrowserProxyManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            proxies: Mutex::new(HashMap::new()),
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
            {
                return Ok(PreparedBrowserSurface {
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

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let socks_port = listener.local_addr()?.port();
        let active_sockets = Arc::new(AtomicUsize::new(0));
        let task_target = target.clone();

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
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let _ = handle_socks5_client(socket, &tgt).await;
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
            partition: format!("persist:agentsdock-browser-{}", sanitize_partition(surface_id)),
            proxy_url: format!("socks5://127.0.0.1:{socks_port}"),
            socks_port,
            bridge_proxy_prefix: format!("/__bridge/browser-proxy/{surface_id}"),
        })
    }

    pub fn lookup_target(&self, surface_id: &str) -> Option<BrowserProxyTarget> {
        let guard = self.proxies.lock();
        guard
            .values()
            .find(|p| p.target.surface_id == surface_id)
            .map(|p| p.target.clone())
    }

    pub fn dispose_all(&self) {
        let mut guard = self.proxies.lock();
        for (_, p) in guard.drain() {
            p.abort.abort();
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

async fn handle_socks5_client(mut sock: TcpStream, target: &BrowserProxyTarget) -> Result<()> {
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
        match open_hub_browser_tunnel(target, port, ws_host).await {
            Ok(ws) => {
                sock.write_all(&REPLY_CONNECTED).await?;
                bridge_tcp_and_ws(sock, ws).await;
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
    let mut url = format!(
        "{ws_base}/api/surfaces/{}/browser-tunnel?port={port}",
        crate::state::pct_encode(&target.surface_id)
    );
    if let Some(h) = host {
        url.push_str("&host=");
        url.push_str(&crate::state::pct_encode(h));
    }
    let mut req = url.into_client_request()?;
    if !target.access_token.is_empty() {
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", target.access_token).parse()?,
        );
    }
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", "agentsdock-port-tunnel-v1".parse()?);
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
        let mut buf = vec![0u8; 16384];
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
