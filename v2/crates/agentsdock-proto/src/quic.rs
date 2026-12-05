use crate::codec::{AdkFrame, FrameFlags, Priority};
use crate::compress::{StreamZstdDecoder, StreamZstdEncoder};
use anyhow::{anyhow, Result};
use bytes::BytesMut;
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
        transport.keep_alive_interval(Some(Duration::from_secs(5)));
        transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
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
    expected_sha256: Option<String>,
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
        if let Some(ref expected) = self.expected_sha256 {
            let actual = hex::encode(Sha256::digest(end_entity.as_ref()));
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(rustls::Error::General(format!(
                    "QUIC cert fingerprint mismatch: expected {} got {}",
                    expected, actual
                )));
            }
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
    endpoint: Endpoint,
}

impl QuicClient {
    pub fn new(expected_cert_sha256: Option<String>) -> Result<Self> {
        ensure_crypto_provider();
        let mut client_crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedFingerprintVerifier {
                expected_sha256: expected_cert_sha256,
            }))
            .with_no_client_auth();
        client_crypto.alpn_protocols = vec![b"agentsdock-adk2".to_vec()];
        client_crypto.enable_early_data = true;

        let mut client_config = ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(client_crypto)?,
        ));
        let mut transport = TransportConfig::default();
        transport.keep_alive_interval(Some(Duration::from_secs(5)));
        transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
        client_config.transport_config(Arc::new(transport));

        let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
        endpoint.set_default_client_config(client_config);
        Ok(Self { endpoint })
    }

    pub async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Connection> {
        let connecting = self.endpoint.connect(addr, server_name)?;
        let conn = tokio::time::timeout(Duration::from_millis(1500), connecting)
            .await
            .map_err(|_| anyhow!("QUIC connect timed out after 1500ms to {}", addr))??;
        Ok(conn)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"client_close");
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
}

impl AdkQuicStreamReader {
    pub fn new(recv: RecvStream) -> Result<Self> {
        Ok(Self {
            recv,
            decoder: StreamZstdDecoder::new()?,
            buf: BytesMut::with_capacity(64 * 1024),
        })
    }

    pub async fn read_frame(&mut self) -> Result<Option<(AdkFrame, Vec<u8>)>> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(frame) = AdkFrame::decode_from_buf(&mut self.buf)? {
                let raw = if frame.header.flags.has(FrameFlags::ZSTD_STREAM) {
                    self.decoder.decompress_frame(&frame.payload)?
                } else {
                    frame.payload.to_vec()
                };
                return Ok(Some((frame, raw)));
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

        let client = QuicClient::new(Some(fp)).unwrap();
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
        let bad_client = QuicClient::new(Some("00".repeat(32))).unwrap();
        assert!(bad_client.connect(addr, "agentsdock.local").await.is_err());
        server.close();
        let _ = server_task.await;
    }
}
