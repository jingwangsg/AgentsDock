//! RFC 6455 WebSocket close-handshake helpers (`A-09`, `A-17`, `B-11`).
//!
//! Server-initiated closes MUST send an explicit `CloseFrame { code, reason }` and wait
//! (up to a bounded timeout) for the peer's Close frame before dropping the TCP connection,
//! preventing Node/Electron WebSocket 1006 truncation of in-flight messages.
//! Auth/not-found/conflict WS rejections MUST upgrade (`accept()`) and close with `44xx`.

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use std::borrow::Cow;
use std::time::Duration;

pub const WS_CLOSE_NORMAL: u16 = 1000;
pub const WS_CLOSE_POLICY_VIOLATION: u16 = 1008;
pub const WS_CLOSE_SERVICE_RESTART: u16 = 1012;
pub const WS_CLOSE_INVALID_REQUEST: u16 = 4400;
pub const WS_CLOSE_UNAUTHORIZED: u16 = 4401;
pub const WS_CLOSE_FORBIDDEN: u16 = 4403;
pub const WS_CLOSE_NOT_FOUND: u16 = 4404;
pub const WS_CLOSE_MISSING_PROTOCOL: u16 = 4406;
pub const WS_CLOSE_CONFLICT: u16 = 4409;
pub const WS_CLOSE_SHELL_EXITED: u16 = 4410;
pub const WS_CLOSE_TOO_MANY_CONNECTIONS: u16 = 4429;
pub const WS_CLOSE_UPSTREAM_FAILED: u16 = 4502;

/// Default maximum wait for the peer's RFC 6455 Close response frame before tearing down TCP.
pub const DEFAULT_WS_CLOSE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// RFC 6455 control frames allow at most 125 bytes total payload: 2-byte status code + 123 UTF-8 bytes.
pub const MAX_WS_CLOSE_REASON_BYTES: usize = 123;

/// Truncate a close reason safely on a UTF-8 character boundary to `<= 123` bytes.
pub fn truncate_ws_close_reason(reason: &str) -> String {
    if reason.len() <= MAX_WS_CLOSE_REASON_BYTES {
        return reason.to_string();
    }
    let mut end = MAX_WS_CLOSE_REASON_BYTES;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_string()
}

/// Send an RFC 6455 Close frame with exact `code` and `reason` and drain `socket.recv()`
/// until the peer responds with `Message::Close(_)`, EOF, or the 10-second handshake timeout.
pub async fn close_ws_with_handshake(socket: WebSocket, code: u16, reason: &str) {
    close_ws_with_handshake_timeout(socket, code, reason, DEFAULT_WS_CLOSE_HANDSHAKE_TIMEOUT).await;
}

/// Variant of [`close_ws_with_handshake`] with an explicit peer-close wait timeout.
pub async fn close_ws_with_handshake_timeout(
    mut socket: WebSocket,
    code: u16,
    reason: &str,
    timeout: Duration,
) {
    let safe_reason = truncate_ws_close_reason(reason);
    let frame = CloseFrame {
        code,
        reason: Cow::Owned(safe_reason),
    };
    if socket.send(Message::Close(Some(frame))).await.is_err() {
        return;
    }
    let _ = tokio::time::timeout(timeout, async {
        while let Some(msg) = socket.recv().await {
            match msg {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            }
        }
    })
    .await;
}

/// Accept the WebSocket upgrade (echoing optional `protocol`) and immediately complete an
/// RFC 6455 close handshake with `code` and `reason` (mandatory `accept()`-then-`44xx` contract
/// so browser/RN/Electron clients see exact application close codes instead of opaque `1006`).
pub fn reject_ws_after_upgrade(
    ws: WebSocketUpgrade,
    code: u16,
    reason: &'static str,
    protocol: Option<&'static str>,
) -> Response {
    let ws = match protocol {
        Some(proto) => ws.protocols([proto]),
        None => ws,
    };
    ws.on_upgrade(move |socket| async move {
        close_ws_with_handshake(socket, code, reason).await;
    })
}

/// Owned-string variant of [`reject_ws_after_upgrade`] for echoing dynamic negotiated subprotocols.
pub fn reject_ws_after_upgrade_owned(
    ws: WebSocketUpgrade,
    code: u16,
    reason: String,
    protocol: Option<String>,
) -> Response {
    let ws = match protocol {
        Some(proto) => ws.protocols([proto]),
        None => ws,
    };
    ws.on_upgrade(move |socket| async move {
        close_ws_with_handshake(socket, code, &reason).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Router};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn truncate_close_reason_respects_123_byte_utf8_boundary() {
        let short = "unauthorized";
        assert_eq!(truncate_ws_close_reason(short), short);

        let ascii_long = "x".repeat(200);
        let t1 = truncate_ws_close_reason(&ascii_long);
        assert_eq!(t1.len(), 123);

        // 4-byte emoji repeated 40 times = 160 bytes; must truncate cleanly to 30 * 4 = 120 bytes.
        let emoji_long = "🚀".repeat(40);
        let t2 = truncate_ws_close_reason(&emoji_long);
        assert!(t2.len() <= 123);
        assert_eq!(t2.len(), 120);
        assert!(std::str::from_utf8(t2.as_bytes()).is_ok());
    }

    async fn read_http_upgrade_headers(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            let n = stream.read(&mut byte).await.unwrap();
            assert!(n > 0, "unexpected EOF reading HTTP upgrade response");
            buf.push(byte[0]);
        }
        String::from_utf8(buf).unwrap()
    }

    async fn read_ws_close_frame(stream: &mut TcpStream) -> (u16, String) {
        let mut hdr = [0u8; 2];
        stream.read_exact(&mut hdr).await.unwrap();
        let opcode = hdr[0] & 0x0f;
        assert_eq!(opcode, 0x8, "expected RFC 6455 Close frame opcode 0x8");
        let masked = (hdr[1] & 0x80) != 0;
        assert!(!masked, "server-to-client WS frames must not be masked");
        let len = (hdr[1] & 0x7f) as usize;
        assert!(len >= 2 && len <= 125);
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.unwrap();
        let code = u16::from_be_bytes([payload[0], payload[1]]);
        let reason = String::from_utf8(payload[2..].to_vec()).unwrap();
        (code, reason)
    }

    #[tokio::test]
    async fn reject_ws_after_upgrade_returns_101_echoes_protocol_and_completes_close_handshake() {
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async move {
                reject_ws_after_upgrade(
                    ws,
                    WS_CLOSE_UNAUTHORIZED,
                    "unauthorized",
                    Some("agentsdock-events-v1"),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Protocol: agentsdock-events-v1\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();

        let headers = read_http_upgrade_headers(&mut client).await;
        assert!(
            headers.starts_with("HTTP/1.1 101"),
            "must upgrade to 101 before closing: {headers}"
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("sec-websocket-protocol: agentsdock-events-v1"),
            "must echo requested subprotocol: {headers}"
        );

        let (code, reason) = read_ws_close_frame(&mut client).await;
        assert_eq!(code, 4401);
        assert_eq!(reason, "unauthorized");

        // Reply with a masked client Close frame (code 1000) so server finishes cleanly.
        let mask = [0x11, 0x22, 0x33, 0x44];
        let payload = [0x03 ^ mask[0], 0xe8 ^ mask[1]];
        client
            .write_all(&[0x88, 0x82, mask[0], mask[1], mask[2], mask[3], payload[0], payload[1]])
            .await
            .unwrap();

        // After client Close, server closes the socket cleanly (EOF).
        let mut eof_buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut eof_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);

        server.abort();
    }

    #[tokio::test]
    async fn close_ws_with_handshake_timeout_bounds_unresponsive_peer() {
        let app = Router::new().route(
            "/ws-timeout",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|socket| async move {
                    close_ws_with_handshake_timeout(
                        socket,
                        WS_CLOSE_NOT_FOUND,
                        "session not found",
                        Duration::from_millis(80),
                    )
                    .await;
                })
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /ws-timeout HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let _ = read_http_upgrade_headers(&mut client).await;
        let (code, reason) = read_ws_close_frame(&mut client).await;
        assert_eq!(code, 4404);
        assert_eq!(reason, "session not found");

        // Intentionally do NOT send client Close; server must close after ~80ms timeout.
        let started = std::time::Instant::now();
        let mut buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(started.elapsed() < Duration::from_secs(1));

        server.abort();
    }
}
