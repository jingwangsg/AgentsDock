use crate::codec::{AdkFrame, FrameFlags, Priority, FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD};
use crate::compress::{
    StreamZstdDecoder, StreamZstdEncoder, DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES,
};
use anyhow::{anyhow, bail, Result};
use bytes::BytesMut;
use parking_lot::Mutex;
use quinn::{ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::DigitallySignedStruct;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn parse_pin_sha256(raw: &str) -> Result<[u8; 32]> {
    let cleaned = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim()).trim();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid QUIC SHA-256 certificate fingerprint (expected 64 hex chars)");
    }
    let decoded = hex::decode(cleaned)?;
    let arr: [u8; 32] = decoded
        .try_into()
        .map_err(|_| anyhow!("invalid QUIC SHA-256 fingerprint byte length"))?;
    Ok(arr)
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

#[derive(Debug, Clone)]
pub struct QuicServerConfig {
    pub bind_addr: SocketAddr,
    pub server_name: String,
}

pub struct QuicServer {
    endpoint: Endpoint,
    cert_fingerprint_sha256: String,
}

impl QuicServer {
    pub fn bind(cfg: QuicServerConfig) -> Result<Self> {
        ensure_crypto_provider();
        let cert = rcgen::generate_simple_self_signed(vec![
            cfg.server_name.clone(),
            "localhost".into(),
            "127.0.0.1".into(),
            "::1".into(),
        ])?;
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            cert.key_pair.serialize_der(),
        ));
        let fingerprint = hex::encode(Sha256::digest(cert_der.as_ref()));

        let mut server_crypto = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)?;
        server_crypto.alpn_protocols = vec![b"agentsdock-adk2".to_vec()];

        let mut server_config = ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(server_crypto)?,
        ));
        let mut transport = TransportConfig::default();
        // load-bearing: keep_alive_interval stays None so idle RPC-only clients (e.g. mobile delta
        // sync) are never woken by server UDP PINGs and expire cleanly on max_idle_timeout. Active
        // QUIC push streams send an application-level PushEvent heartbeat every 25s (< 60s idle).
        transport.keep_alive_interval(None);
        transport.max_idle_timeout(Some(Duration::from_secs(60).try_into()?));
        transport.max_concurrent_bidi_streams(128u32.into());
        transport.max_concurrent_uni_streams(128u32.into());
        server_config.transport_config(Arc::new(transport));

        let endpoint = Endpoint::server(server_config, cfg.bind_addr)?;
        Ok(Self {
            endpoint,
            cert_fingerprint_sha256: fingerprint,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn cert_fingerprint_sha256(&self) -> &str {
        &self.cert_fingerprint_sha256
    }

    pub async fn accept(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
    }
}

/// Self-hosted certificate verifier: verifies exact SHA-256 leaf cert fingerprint when pinned,
/// matching AgentsDock's TOFU/self-hosted peer trust model.
#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_sha256: Option<[u8; 32]>,
    require_pin: bool,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let digest = Sha256::digest(end_entity.as_ref());
        let mut actual = [0u8; 32];
        actual.copy_from_slice(&digest);
        match self.expected_sha256 {
            Some(ref expected) => {
                if !ct_eq_32(&actual, expected) {
                    return Err(rustls::Error::General(format!(
                        "QUIC cert fingerprint mismatch: expected {} got {}",
                        hex::encode(expected),
                        hex::encode(actual)
                    )));
                }
            }
            None if self.require_pin => {
                return Err(rustls::Error::General(
                    "QUIC TLS pinning required but no certificate fingerprint configured".into(),
                ));
            }
            None => {}
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub struct QuicClient {
    client_config: ClientConfig,
    endpoint_v4: Mutex<Option<Endpoint>>,
    endpoint_v6: Mutex<Option<Endpoint>>,
}

impl QuicClient {
    /// Creates a strictly pinned QUIC client that requires a valid 64-hex SHA-256 cert fingerprint.
    pub fn new_pinned(expected_cert_sha256: impl AsRef<str>) -> Result<Self> {
        let parsed = parse_pin_sha256(expected_cert_sha256.as_ref())?;
        Self::build(Some(parsed), true)
    }

    /// Explicitly opt-in to unpinned TOFU mode (dev/first-connect discovery only).
    pub fn new_unpinned_tofu() -> Result<Self> {
        Self::build(None, false)
    }

    /// Creates a QUIC client. When `expected_cert_sha256` is `Some(fp)`, enforces strict 64-hex
    /// SHA-256 leaf-certificate pinning (rejecting empty or malformed fingerprints).
    pub fn new(expected_cert_sha256: Option<String>) -> Result<Self> {
        match expected_cert_sha256 {
            Some(fp) => {
                let parsed = parse_pin_sha256(&fp)?;
                Self::build(Some(parsed), true)
            }
            None => Self::build(None, false),
        }
    }

    fn build(expected_sha256: Option<[u8; 32]>, require_pin: bool) -> Result<Self> {
        ensure_crypto_provider();
        let mut client_crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedFingerprintVerifier {
                expected_sha256,
                require_pin,
            }))
            .with_no_client_auth();
        client_crypto.alpn_protocols = vec![b"agentsdock-adk2".to_vec()];
        client_crypto.enable_early_data = true;

        let mut client_config = ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
        ));
        let mut transport = TransportConfig::default();
        // load-bearing: disable client-side UDP keepalive pings so pooled RPC connections do not
        // wake mobile radios or macOS CPUs while idle; active push streams stay alive via server
        // 25s heartbeats (< 60s idle timeout) and short-lived RPCs reconnect on demand.
        transport.keep_alive_interval(None);
        transport.max_idle_timeout(Some(Duration::from_secs(60).try_into()?));
        client_config.transport_config(Arc::new(transport));

        Ok(Self {
            client_config,
            endpoint_v4: Mutex::new(None),
            endpoint_v6: Mutex::new(None),
        })
    }

    fn endpoint_for(&self, addr: SocketAddr) -> Result<Endpoint> {
        let (slot, bind_str) = if addr.is_ipv6() {
            (&self.endpoint_v6, "[::]:0")
        } else {
            (&self.endpoint_v4, "0.0.0.0:0")
        };
        let mut guard = slot.lock();
        if let Some(ref ep) = *guard {
            return Ok(ep.clone());
        }
        let mut ep = Endpoint::client(bind_str.parse()?)?;
        ep.set_default_client_config(self.client_config.clone());
        *guard = Some(ep.clone());
        Ok(ep)
    }

    pub async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Connection> {
        let endpoint = self.endpoint_for(addr)?;
        let connecting = endpoint.connect(addr, server_name)?;
        let conn = tokio::time::timeout(Duration::from_millis(1500), connecting)
            .await
            .map_err(|_| anyhow!("QUIC connect timed out after 1500ms to {}", addr))??;
        Ok(conn)
    }

    pub fn close(&self) {
        if let Some(ep) = self.endpoint_v4.lock().take() {
            ep.close(0u32.into(), b"client_close");
        }
        if let Some(ep) = self.endpoint_v6.lock().take() {
            ep.close(0u32.into(), b"client_close");
        }
    }
}

/// Framed compressed QUIC bidirectional stream helper (each stream carries independent
/// stateful Zstd context + native QUIC stream priority -> zero cross-stream HoL blocking).
pub struct AdkQuicStreamWriter {
    send: SendStream,
    encoder: StreamZstdEncoder,
    priority: Priority,
    stream_id: u32,
    next_seq: u64,
    compress: bool,
}

impl AdkQuicStreamWriter {
    pub fn new(send: SendStream, priority: Priority, stream_id: u32, compress: bool) -> Result<Self> {
        let _ = send.set_priority(priority.quic_priority());
        Ok(Self {
            send,
            encoder: StreamZstdEncoder::new(3)?,
            priority,
            stream_id,
            next_seq: 1,
            compress,
        })
    }

    pub async fn write_payload(&mut self, raw: &[u8], extra_flags: u8) -> Result<(usize, usize)> {
        let seq = self.next_seq;
        self.next_seq += 1;

        let (payload, flags) = if self.compress && raw.len() >= 48 {
            let compressed = self.encoder.compress_frame(raw)?;
            (
                bytes::Bytes::from(compressed),
                extra_flags | FrameFlags::ZSTD_STREAM,
            )
        } else {
            (bytes::Bytes::copy_from_slice(raw), extra_flags)
        };

        let wire_len = payload.len();
        let frame = AdkFrame::new(self.priority, flags, self.stream_id, seq, payload);
        let encoded = frame.encode();
        self.send.write_all(&encoded).await?;
        Ok((raw.len(), wire_len))
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.send.finish()?;
        Ok(())
    }
}

pub struct AdkQuicStreamReader {
    recv: RecvStream,
    decoder: StreamZstdDecoder,
    buf: BytesMut,
    max_frame_bytes: usize,
}

impl AdkQuicStreamReader {
    pub fn new(recv: RecvStream) -> Result<Self> {
        Self::with_max_frame_bytes(recv, DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES)
    }

    pub fn with_max_frame_bytes(recv: RecvStream, max_frame_bytes: usize) -> Result<Self> {
        let cap = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
        Ok(Self {
            recv,
            decoder: StreamZstdDecoder::with_max_frame_bytes(cap)?,
            buf: BytesMut::with_capacity(cap.min(64 * 1024)),
            max_frame_bytes: cap,
        })
    }

    pub fn set_max_frame_bytes(&mut self, max_frame_bytes: usize) {
        let cap = max_frame_bytes.min(DEFAULT_MAX_DECOMPRESSED_FRAME_BYTES);
        self.max_frame_bytes = cap;
        self.decoder.set_max_frame_bytes(cap);
    }

    pub async fn read_frame(&mut self) -> Result<Option<(AdkFrame, Vec<u8>)>> {
        let mut chunk = [0u8; 16 * 1024];
        let wire_cap = self.max_frame_bytes.min(MAX_FRAME_PAYLOAD);
        loop {
            if let Some(frame) = AdkFrame::decode_from_buf_with_limit(&mut self.buf, wire_cap)? {
                let raw = if frame.header.flags.has(FrameFlags::ZSTD_STREAM) {
                    self.decoder
                        .decompress_frame_with_limit(&frame.payload, self.max_frame_bytes)?
                } else {
                    if frame.payload.len() > self.max_frame_bytes {
                        bail!(
                            "ADK2 uncompressed frame exceeds {} byte limit: {}",
                            self.max_frame_bytes,
                            frame.payload.len()
                        );
                    }
                    frame.payload.to_vec()
                };
                return Ok(Some((frame, raw)));
            }
            if self.buf.len() > FRAME_HEADER_LEN + wire_cap {
                bail!("ADK2 stream buffer exceeded frame limit");
            }
            match self.recv.read(&mut chunk).await? {
                Some(n) if n > 0 => self.buf.extend_from_slice(&chunk[..n]),
                Some(_) => continue,
                None => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    return Err(anyhow!("truncated ADK2 frame at QUIC stream EOF"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{wire_envelope, ControlCommand, WireEnvelope};

    #[tokio::test]
    async fn quic_pinned_fingerprint_and_multi_stream_priority() {
        let server = Arc::new(
            QuicServer::bind(QuicServerConfig {
                bind_addr: "127.0.0.1:0".parse().unwrap(),
                server_name: "agentsdock.local".into(),
            })
            .unwrap(),
        );
        let addr = server.local_addr().unwrap();
        let fp = server.cert_fingerprint_sha256().to_string();

        let srv_bg = server.clone();
        let server_task = tokio::spawn(async move {
            let incoming = srv_bg.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let (send, recv) = conn.accept_bi().await.unwrap();
            let mut reader = AdkQuicStreamReader::new(recv).unwrap();
            let mut writer = AdkQuicStreamWriter::new(send, Priority::P0Control, 1, true).unwrap();
            let (frame, raw) = reader.read_frame().await.unwrap().unwrap();
            assert_eq!(frame.header.priority, Priority::P0Control);
            writer.write_payload(&raw, FrameFlags::FINAL).await.unwrap();
            writer.finish().await.unwrap();
            let _ = writer.send.stopped().await;
            // Accept second (rejected) connection so TLS verification runs against live server
            if let Some(inc2) = srv_bg.accept().await {
                let _ = inc2.await;
            }
        });

        // Malformed/empty pin must be rejected immediately
        assert!(QuicClient::new_pinned("").is_err());
        assert!(QuicClient::new(Some("not-hex".into())).is_err());

        let client = QuicClient::new_pinned(&fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        let mut writer = AdkQuicStreamWriter::new(send, Priority::P0Control, 1, true).unwrap();
        let mut reader = AdkQuicStreamReader::new(recv).unwrap();

        let env = WireEnvelope {
            body: Some(wire_envelope::Body::ControlCmd(ControlCommand {
                client_request_id: "c1".into(),
                action: "ping".into(),
                session_id: "sess_1".into(),
                body_json: br#"{"msg":"hello over quic with stateful zstd compression payload padding"}"#.to_vec(),
                auth_token: "test-tok".into(),
            })),
        };
        let encoded = env.to_bytes();
        writer.write_payload(&encoded, FrameFlags::FINAL).await.unwrap();
        writer.finish().await.unwrap();

        let (_frame, echoed) = reader.read_frame().await.unwrap().unwrap();
        assert_eq!(echoed, encoded.as_ref());
        conn.close(0u32.into(), b"done");

        // Wrong fingerprint must be rejected!
        let bad_client = QuicClient::new_pinned("00".repeat(32)).unwrap();
        assert!(bad_client.connect(addr, "agentsdock.local").await.is_err());
        server.close();
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn quic_connects_over_ipv6_loopback() {
        let Ok(server) = QuicServer::bind(QuicServerConfig {
            bind_addr: "[::1]:0".parse().unwrap(),
            server_name: "agentsdock.local".into(),
        }) else {
            // Skip cleanly only on hosts without IPv6 loopback enabled.
            return;
        };
        let server = Arc::new(server);
        let addr = server.local_addr().unwrap();
        let fp = server.cert_fingerprint_sha256().to_string();

        let srv_bg = server.clone();
        let srv_task = tokio::spawn(async move {
            if let Some(inc) = srv_bg.accept().await {
                if let Ok(conn) = inc.await {
                    let _ = conn.closed().await;
                }
            }
        });

        let client = QuicClient::new_pinned(fp).unwrap();
        let conn = client.connect(addr, "agentsdock.local").await.unwrap();
        conn.close(0u32.into(), b"ok");
        client.close();
        server.close();
        let _ = srv_task.await;
    }
}
