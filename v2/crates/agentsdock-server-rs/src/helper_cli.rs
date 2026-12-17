//! Single-binary Rust agent helper CLI + mode-`0600` Unix Domain Socket server (`R4`).
//!
//! Server side:
//! - [`start_helper_uds_server`] binds `$STATE_DIR/helper.sock` with mode `0600`, verifies
//!   `peer_cred().uid() == geteuid()` on every connection, and forwards HTTP/1.1 requests into
//!   the live `axum::Router` with `ConnectInfo(127.0.0.1:0)` injected.
//!
//! Client side:
//! - [`run_helper_cli`] implements `agentsdock-server-rs helper <chats|jobs|publish|emergency|mail|team> ...`
//!   over the Unix domain socket (zero external deps, sub-millisecond RTT) with automatic TCP
//!   fallback to `server_origin` when the socket is absent.

use crate::agent_authority::PROVIDER_CAPABILITY_HEADER;
use anyhow::{anyhow, Context, Result};
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version};
use axum::Router;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_RESPONSE_BODY_BYTES: usize = 32 * 1024 * 1024;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(30);
const ASK_QUESTION_IO_TIMEOUT: Duration = Duration::from_secs(620);

/// Returns `$STATE_DIR/helper.sock`.
pub fn helper_socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("helper.sock")
}

#[cfg(unix)]
fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: POSIX `geteuid()` takes no arguments, has no side effects, and cannot fail.
    unsafe { geteuid() }
}

/// Starts the mode-`0600` Unix Domain Socket helper server at `$STATE_DIR/helper.sock`.
///
/// The socket is bound and `chmod 0600`'d eagerly before this function returns so callers can
/// connect immediately with no startup race. Dropping/signaling `shutdown_rx` stops the accept
/// loop and removes the socket file.
#[cfg(unix)]
pub async fn start_helper_uds_server(
    state_dir: PathBuf,
    router: Router,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<JoinHandle<()>> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(&state_dir)
        .with_context(|| format!("create state dir {}", state_dir.display()))?;
    let sock_path = helper_socket_path(&state_dir);
    if fs::symlink_metadata(&sock_path).is_ok() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = tokio::net::UnixListener::bind(&sock_path)
        .with_context(|| format!("bind helper UDS at {}", sock_path.display()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", sock_path.display()))?;

    let expected_uid = current_euid();
    let handle = tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let app = router.clone();
                            tokio::spawn(async move {
                                serve_uds_connection(stream, app, expected_uid).await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "helper UDS accept error");
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
        drop(listener);
        let _ = fs::remove_file(&sock_path);
    });
    Ok(handle)
}

#[cfg(not(unix))]
pub async fn start_helper_uds_server(
    _state_dir: PathBuf,
    _router: Router,
    _shutdown_rx: watch::Receiver<bool>,
) -> Result<JoinHandle<()>> {
    Err(anyhow!("helper Unix domain socket server is only supported on Unix"))
}

#[cfg(unix)]
async fn serve_uds_connection(
    mut stream: tokio::net::UnixStream,
    router: Router,
    expected_uid: u32,
) {
    let Ok(cred) = stream.peer_cred() else {
        return;
    };
    if cred.uid() != expected_uid {
        tracing::warn!(
            peer_uid = cred.uid(),
            expected_uid,
            "rejected helper UDS connection from mismatched UID"
        );
        return;
    }

    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    loop {
        let parsed = match read_http1_request(&mut stream, &mut buf).await {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(status) => {
                let _ = write_simple_http_error(&mut stream, status).await;
                break;
            }
        };

        let keep_alive = parsed.keep_alive;
        let resp = call_axum_router(router.clone(), parsed.request).await;

        let status = resp.status();
        let headers = resp.headers().clone();
        let body = match axum::body::to_bytes(resp.into_body(), MAX_HTTP_RESPONSE_BODY_BYTES).await
        {
            Ok(b) => b,
            Err(_) => {
                let _ = write_simple_http_error(&mut stream, StatusCode::BAD_GATEWAY).await;
                break;
            }
        };

        if write_http1_response(&mut stream, status, &headers, &body, keep_alive)
            .await
            .is_err()
        {
            break;
        }
        if !keep_alive {
            break;
        }
    }
}

#[cfg(unix)]
async fn call_axum_router(router: Router, req: Request<Body>) -> axum::response::Response {
    // Load-bearing: `axum::ServiceExt<R>` has `tower_service::Service<R>` as a supertrait, so
    // bounding `S: axum::ServiceExt<...>` exposes `poll_ready`/`call` without adding `tower` to Cargo.toml.
    async fn dispatch<S>(mut svc: S, req: Request<Body>) -> axum::response::Response
    where
        S: axum::ServiceExt<
            Request<Body>,
            Response = axum::response::Response,
            Error = std::convert::Infallible,
        >,
    {
        let _ = std::future::poll_fn(|cx| svc.poll_ready(cx)).await;
        match svc.call(req).await {
            Ok(resp) => resp,
            Err(inf) => match inf {},
        }
    }
    dispatch(router.into_service::<Body>(), req).await
}

#[cfg(unix)]
struct ParsedHttp1Request {
    request: Request<Body>,
    keep_alive: bool,
}

#[cfg(unix)]
async fn read_http1_request(
    stream: &mut tokio::net::UnixStream,
    buf: &mut Vec<u8>,
) -> std::result::Result<Option<ParsedHttp1Request>, StatusCode> {
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(buf) {
            break pos;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE);
        }
        let mut chunk = [0u8; 4096];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(StatusCode::BAD_REQUEST);
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let header_bytes = buf[..header_end].to_vec();
    buf.drain(..header_end + 4);

    let header_str = std::str::from_utf8(&header_bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut lines = header_str.split("\r\n");
    let req_line = lines.next().ok_or(StatusCode::BAD_REQUEST)?;
    let mut parts = req_line.split_whitespace();
    let method_str = parts.next().ok_or(StatusCode::BAD_REQUEST)?;
    let target_str = parts.next().ok_or(StatusCode::BAD_REQUEST)?;
    let version_str = parts.next().ok_or(StatusCode::BAD_REQUEST)?;
    if parts.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }

    let method = Method::from_bytes(method_str.as_bytes()).map_err(|_| StatusCode::BAD_REQUEST)?;
    let uri = Uri::try_from(target_str).map_err(|_| StatusCode::BAD_REQUEST)?;
    let version = match version_str {
        "HTTP/1.1" => Version::HTTP_11,
        "HTTP/1.0" => Version::HTTP_10,
        _ => return Err(StatusCode::HTTP_VERSION_NOT_SUPPORTED),
    };

    let mut req_builder = Request::builder().method(method).uri(uri).version(version);
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut conn_header: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            return Err(StatusCode::BAD_REQUEST);
        };
        let name_trimmed = raw_name.trim();
        let val_trimmed = raw_val.trim();
        let hdr_name = HeaderName::from_bytes(name_trimmed.as_bytes())
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        let hdr_val = HeaderValue::from_str(val_trimmed).map_err(|_| StatusCode::BAD_REQUEST)?;

        if hdr_name == header::CONTENT_LENGTH {
            let parsed = val_trimmed
                .parse::<usize>()
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(StatusCode::BAD_REQUEST);
                }
            }
            content_length = Some(parsed);
        } else if hdr_name == header::TRANSFER_ENCODING {
            if val_trimmed.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        } else if hdr_name == header::CONNECTION {
            conn_header = Some(val_trimmed.to_ascii_lowercase());
        }

        if let Some(headers) = req_builder.headers_mut() {
            headers.append(hdr_name, hdr_val);
        }
    }

    let body_bytes = if is_chunked {
        read_chunked_body_async(stream, buf).await?
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_REQUEST_BODY_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        while buf.len() < len {
            let mut chunk = [0u8; 8192];
            let to_read = (len - buf.len()).min(chunk.len());
            let n = stream
                .read(&mut chunk[..to_read])
                .await
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if n == 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf.drain(..len).collect()
    } else {
        Vec::new()
    };

    let mut request = req_builder
        .body(Body::from(body_bytes))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    // Inject loopback ConnectInfo so agent_authority::ensure_loopback_request validates natively.
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 0))));

    let keep_alive = match (version, conn_header.as_deref()) {
        (Version::HTTP_11, Some(c)) => !c.contains("close"),
        (Version::HTTP_11, None) => true,
        (Version::HTTP_10, Some(c)) => c.contains("keep-alive"),
        _ => false,
    };

    Ok(Some(ParsedHttp1Request {
        request,
        keep_alive,
    }))
}

#[cfg(unix)]
async fn read_chunked_body_async(
    stream: &mut tokio::net::UnixStream,
    buf: &mut Vec<u8>,
) -> std::result::Result<Vec<u8>, StatusCode> {
    let mut out = Vec::new();
    loop {
        let line_end = loop {
            if let Some(pos) = find_crlf(buf) {
                break pos;
            }
            if buf.len() >= 1024 {
                return Err(StatusCode::BAD_REQUEST);
            }
            let mut tmp = [0u8; 4096];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if n == 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = std::str::from_utf8(&buf[..line_end])
            .map_err(|_| StatusCode::BAD_REQUEST)?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_size =
            usize::from_str_radix(size_line, 16).map_err(|_| StatusCode::BAD_REQUEST)?;
        buf.drain(..line_end + 2);
        if chunk_size == 0 {
            // Drain trailer lines through final CRLF.
            loop {
                if buf.starts_with(b"\r\n") {
                    buf.drain(..2);
                    break;
                }
                if let Some(pos) = find_crlfcrlf(buf) {
                    buf.drain(..pos + 4);
                    break;
                }
                let mut tmp = [0u8; 1024];
                let n = stream
                    .read(&mut tmp)
                    .await
                    .map_err(|_| StatusCode::BAD_REQUEST)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return Ok(out);
        }
        if out.len().saturating_add(chunk_size) > MAX_HTTP_REQUEST_BODY_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let needed = chunk_size + 2;
        while buf.len() < needed {
            let mut tmp = [0u8; 8192];
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|_| StatusCode::BAD_REQUEST)?;
            if n == 0 {
                return Err(StatusCode::BAD_REQUEST);
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        out.extend_from_slice(&buf[..chunk_size]);
        if &buf[chunk_size..needed] != b"\r\n" {
            return Err(StatusCode::BAD_REQUEST);
        }
        buf.drain(..needed);
    }
}

#[cfg(unix)]
async fn write_http1_response(
    stream: &mut tokio::net::UnixStream,
    status: StatusCode,
    headers: &axum::http::HeaderMap,
    body: &[u8],
    keep_alive: bool,
) -> io::Result<()> {
    let reason = status.canonical_reason().unwrap_or("");
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), reason).into_bytes();
    for (name, val) in headers {
        if *name == header::CONTENT_LENGTH
            || *name == header::TRANSFER_ENCODING
            || *name == header::CONNECTION
        {
            continue;
        }
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(val.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(format!("content-length: {}\r\n", body.len()).as_bytes());
    head.extend_from_slice(if keep_alive {
        b"connection: keep-alive\r\n\r\n"
    } else {
        b"connection: close\r\n\r\n"
    });
    stream.write_all(&head).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

#[cfg(unix)]
async fn write_simple_http_error(
    stream: &mut tokio::net::UnixStream,
    status: StatusCode,
) -> io::Result<()> {
    let reason = status.canonical_reason().unwrap_or("Error");
    let raw = format!(
        "HTTP/1.1 {} {}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        status.as_u16(),
        reason
    );
    stream.write_all(raw.as_bytes()).await?;
    stream.flush().await
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

// ============================================================================
// Client-side Helper CLI (`agentsdock-server-rs helper <group> [subargs...]`)
// ============================================================================

#[derive(Debug, Clone)]
struct AuthorityLeaseContext {
    token: String,
    server_origin: String,
    session_id: String,
    run_id: String,
    helper_socket: Option<PathBuf>,
    exchange_id: Option<String>,
    response_route_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HelperCliOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs the built-in Rust agent helper CLI, printing results to stdout and errors to stderr.
///
/// Accepts args either with or without a leading `"helper"` token, e.g.
/// `["helper", "chats", "list"]` or `["chats", "list"]`.
pub fn run_helper_cli(args: &[String]) -> i32 {
    let env: HashMap<String, String> = std::env::vars().collect();
    let out = execute_helper_cli_inner(args, &env, None);
    if !out.stdout.is_empty() {
        let _ = io::stdout().write_all(out.stdout.as_bytes());
        if !out.stdout.ends_with('\n') {
            let _ = io::stdout().write_all(b"\n");
        }
    }
    if !out.stderr.is_empty() {
        let _ = io::stderr().write_all(out.stderr.as_bytes());
        if !out.stderr.ends_with('\n') {
            let _ = io::stderr().write_all(b"\n");
        }
    }
    out.exit_code
}

/// Pure in-process entry point for tests and callers that want captured stdout/stderr without
/// mutating process environment variables.
pub fn execute_helper_cli_with_io(
    args: &[String],
    env: &HashMap<String, String>,
    stdin_bytes: Option<&[u8]>,
) -> HelperCliOutput {
    execute_helper_cli_inner(args, env, stdin_bytes)
}

fn execute_helper_cli_inner(
    raw_args: &[String],
    env: &HashMap<String, String>,
    stdin_override: Option<&[u8]>,
) -> HelperCliOutput {
    let mut args: Vec<String> = raw_args.to_vec();
    if args.first().map(String::as_str) == Some("helper") {
        args.remove(0);
    }

    // Extract optional global --authority-file from anywhere in args.
    let mut explicit_authority: Option<String> = None;
    let mut filtered: Vec<String> = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--authority-file" {
            if i + 1 >= args.len() {
                return err_out(2, "error: --authority-file requires a value");
            }
            explicit_authority = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if let Some(val) = args[i].strip_prefix("--authority-file=") {
            explicit_authority = Some(val.to_string());
            i += 1;
            continue;
        }
        filtered.push(args[i].clone());
        i += 1;
    }

    let Some(group) = filtered.first().map(|s| s.as_str()) else {
        return err_out(
            2,
            "usage: agentsdock-server-rs helper <chats|jobs|publish|emergency|mail|team> [subargs...]",
        );
    };
    let subargs = &filtered[1..];

    let ctx = match load_authority_context(explicit_authority.as_deref(), env) {
        Ok(c) => c,
        Err(e) => return err_out(2, format!("error: {e}")),
    };

    let result = match group {
        "chats" => handle_chats(&ctx, subargs, stdin_override),
        "jobs" => handle_jobs(&ctx, subargs, stdin_override),
        "publish" => handle_publish(&ctx, subargs),
        "emergency" => handle_emergency(&ctx, subargs, stdin_override),
        "mail" => handle_mail(&ctx, subargs, stdin_override),
        "team" => handle_team(&ctx, subargs, stdin_override),
        "ask-question" | "ask_question" => handle_ask_question(&ctx, subargs, stdin_override),
        other => Err(CliErr::usage(format!(
            "unknown helper '{other}' (expected chats, jobs, publish, emergency, mail, or team)"
        ))),
    };

    match result {
        Ok(val) => {
            let stdout = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            HelperCliOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            }
        }
        Err(e) => err_out(e.code, format!("error: {}", e.message)),
    }
}

fn err_out(exit_code: i32, msg: impl Into<String>) -> HelperCliOutput {
    HelperCliOutput {
        exit_code,
        stdout: String::new(),
        stderr: msg.into(),
    }
}

struct CliErr {
    code: i32,
    message: String,
}

impl CliErr {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: msg.into(),
        }
    }

    fn runtime(msg: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: msg.into(),
        }
    }
}

fn load_authority_context(
    explicit_file: Option<&str>,
    env: &HashMap<String, String>,
) -> Result<AuthorityLeaseContext> {
    let env_file = env
        .get("AGENTSDOCK_PROVIDER_AUTHORITY_FILE")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let path_str = match (explicit_file.map(str::trim).filter(|s| !s.is_empty()), env_file) {
        (Some(a), Some(b)) => {
            let pa = fs::canonicalize(a).unwrap_or_else(|_| PathBuf::from(a));
            let pb = fs::canonicalize(b).unwrap_or_else(|_| PathBuf::from(b));
            if pa != pb {
                return Err(anyhow!(
                    "--authority-file conflicts with AGENTSDOCK_PROVIDER_AUTHORITY_FILE"
                ));
            }
            a
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Err(anyhow!(
                "missing AGENTSDOCK_PROVIDER_AUTHORITY_FILE (or --authority-file)"
            ));
        }
    };

    let path = Path::new(path_str);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)
            .with_context(|| format!("stat authority file {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(anyhow!("authority file permissions are unsafe (expected 0600)"));
        }
    }

    let raw = fs::read_to_string(path)
        .with_context(|| format!("read authority file {}", path.display()))?;
    let val: Value =
        serde_json::from_str(&raw).with_context(|| "parse authority file JSON")?;

    let token = val
        .get("provider_capability")
        .or_else(|| val.get("capability"))
        .or_else(|| val.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("authority file missing capability token"))?
        .to_string();

    let session_id = val
        .get("source_session_id")
        .or_else(|| val.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("authority file missing session_id"))?
        .to_string();

    if let Some(env_chat) = env
        .get("AGENTSDOCK_CHAT_ID")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        if env_chat != session_id {
            return Err(anyhow!(
                "AGENTSDOCK_CHAT_ID does not match authority file session_id"
            ));
        }
    }

    let run_id = val
        .get("source_run_id")
        .or_else(|| val.get("run_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let server_origin = val
        .get("provider_server_origin")
        .or_else(|| val.get("server_origin"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env.get("AGENTSDOCK_SERVER_URL")
                .or_else(|| env.get("AGENTSDOCK_PROVIDER_SERVER_ORIGIN"))
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("http://127.0.0.1:7850")
        .trim_end_matches('/')
        .to_string();

    let helper_socket = env
        .get("AGENTSDOCK_HELPER_SOCKET")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            val.get("helper_socket")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        });

    let exchange_id = env
        .get("AGENTSDOCK_CROSS_CHAT_RESPONSE_EXCHANGE_ID")
        .or_else(|| env.get("AGENTSDOCK_EXCHANGE_ID"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            val.get("exchange_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let response_route_id = env
        .get("AGENTSDOCK_CROSS_CHAT_RESPONSE_ROUTE_ID")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            val.get("response_route_id")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    Ok(AuthorityLeaseContext {
        token,
        server_origin,
        session_id,
        run_id,
        helper_socket,
        exchange_id,
        response_route_id,
    })
}

// --- Arg Parsing Utilities ---

#[derive(Default)]
struct ParsedFlags {
    flags: HashMap<String, String>,
    multi_flags: HashMap<String, Vec<String>>,
    bools: HashMap<String, bool>,
    positionals: Vec<String>,
}

fn parse_args(args: &[String], bool_flags: &[&str]) -> std::result::Result<ParsedFlags, CliErr> {
    let mut out = ParsedFlags::default();
    let mut i = 0;
    let mut after_dd = false;
    while i < args.len() {
        let cur = &args[i];
        if !after_dd && cur == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && cur.starts_with("--") {
            let trimmed = &cur[2..];
            if let Some((k, v)) = trimmed.split_once('=') {
                if bool_flags.contains(&k) {
                    out.bools.insert(k.to_string(), parse_bool_val(v)?);
                } else {
                    out.flags.insert(k.to_string(), v.to_string());
                    out.multi_flags.entry(k.to_string()).or_default().push(v.to_string());
                }
                i += 1;
                continue;
            }
            if bool_flags.contains(&trimmed) {
                out.bools.insert(trimmed.to_string(), true);
                i += 1;
                continue;
            }
            if i + 1 >= args.len() {
                return Err(CliErr::usage(format!("option --{trimmed} requires a value")));
            }
            let v = args[i + 1].clone();
            out.flags.insert(trimmed.to_string(), v.clone());
            out.multi_flags.entry(trimmed.to_string()).or_default().push(v);
            i += 2;
            continue;
        }
        out.positionals.push(cur.clone());
        i += 1;
    }
    Ok(out)
}

fn parse_bool_val(raw: &str) -> std::result::Result<bool, CliErr> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(CliErr::usage(format!("invalid boolean value: {raw}"))),
    }
}

fn read_body_text(
    flag_val: Option<&String>,
    stdin_override: Option<&[u8]>,
    label: &str,
) -> std::result::Result<String, CliErr> {
    if let Some(v) = flag_val {
        let trimmed = v.trim().to_string();
        if trimmed.is_empty() {
            return Err(CliErr::usage(format!("{label} must not be empty")));
        }
        return Ok(trimmed);
    }
    let raw = match stdin_override {
        Some(bytes) => bytes.to_vec(),
        None => {
            let mut buf = Vec::new();
            io::stdin()
                .read_to_end(&mut buf)
                .map_err(|e| CliErr::runtime(format!("failed to read stdin: {e}")))?;
            buf
        }
    };
    let text = String::from_utf8(raw)
        .map_err(|_| CliErr::usage(format!("{label} on stdin must be valid UTF-8")))?
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(CliErr::usage(format!(
            "{label} is required via --message or stdin"
        )));
    }
    Ok(text)
}

// --- Helper Group Handlers ---

fn handle_chats(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(CliErr::usage("chats requires a subcommand (list, inbox, read, wait, title, send, ask, new, respond-current, archive, unarchive, mark-read, mark-unread, pin, unpin, move)"));
    };
    let rest = &args[1..];
    match cmd {
        "list" => {
            let p = parse_args(rest, &["json"])?;
            let mut q = Vec::new();
            if let Some(c) = p.flags.get("cursor").map(String::as_str).filter(|s| !s.is_empty()) {
                q.push(format!("cursor={}", pct_encode(c)));
            }
            if let Some(rid) = p
                .flags
                .get("route-id")
                .or_else(|| p.flags.get("route"))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
            {
                q.push(format!("route_id={}", pct_encode(rid)));
            }
            let path = if q.is_empty() {
                "/api/agent/cross-chat/routes".to_string()
            } else {
                format!("/api/agent/cross-chat/routes?{}", q.join("&"))
            };
            api_json(ctx, "GET", &path, None)
        }
        "inbox" => {
            let p = parse_args(rest, &["json"])?;
            let mut q = Vec::new();
            if let Some(c) = p.flags.get("cursor").map(String::as_str).filter(|s| !s.is_empty()) {
                q.push(format!("cursor={}", pct_encode(c)));
            }
            if let Some(lim) = p.flags.get("limit").map(String::as_str).filter(|s| !s.is_empty()) {
                q.push(format!("limit={}", pct_encode(lim)));
            }
            if let Some(rid) = p
                .flags
                .get("route-id")
                .or_else(|| p.flags.get("route"))
                .map(String::as_str)
                .filter(|s| !s.is_empty())
            {
                q.push(format!("route_id={}", pct_encode(rid)));
            }
            let path = if q.is_empty() {
                "/api/agent/cross-chat/inbox".to_string()
            } else {
                format!("/api/agent/cross-chat/inbox?{}", q.join("&"))
            };
            api_json(ctx, "GET", &path, None)
        }
        "read" => {
            let p = parse_args(rest, &["json"])?;
            let sender = p
                .flags
                .get("sender")
                .or_else(|| p.flags.get("source-session-id"))
                .or_else(|| p.positionals.first())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliErr::usage("chats read requires --sender SOURCE_SESSION_ID"))?;
            let request_id = p
                .flags
                .get("request-id")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("read_{}", Uuid::new_v4().simple()));
            let after_seq = match p.flags.get("after-seq").or_else(|| p.flags.get("cursor")) {
                Some(raw) => raw
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| CliErr::usage("invalid --after-seq/--cursor integer"))?,
                None => 0,
            };
            let limit = match p.flags.get("limit") {
                Some(raw) => raw
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| CliErr::usage("invalid --limit integer"))?,
                None => 25,
            };
            api_json(
                ctx,
                "POST",
                "/api/agent/cross-chat/inbox/read",
                Some(json!({
                    "source_session_id": sender,
                    "request_id": request_id,
                    "after_seq": after_seq,
                    "limit": limit,
                })),
            )
        }
        "wait" => {
            let p = parse_args(rest, &["json"])?;
            let exchange = p
                .flags
                .get("exchange")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliErr::usage("chats wait requires --exchange ID"))?;
            let leg = p
                .flags
                .get("inbound-leg")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliErr::usage("chats wait requires --inbound-leg ID"))?;
            let lease = p
                .flags
                .get("lease")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| CliErr::usage("chats wait requires --lease ID"))?;
            let timeout = match p.flags.get("timeout-seconds") {
                Some(raw) => raw
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| CliErr::usage("invalid --timeout-seconds integer"))?,
                None => 20,
            };
            let path = format!(
                "/api/agent/cross-chat/exchanges/{}/legs/{}/live-response?lease_id={}&timeout_seconds={}",
                pct_encode(exchange),
                pct_encode(leg),
                pct_encode(lease),
                timeout
            );
            api_json_with_timeout(ctx, "GET", &path, None, Duration::from_secs(timeout.saturating_add(15)))
        }
        "title" => {
            let p = parse_args(rest, &["json"])?;
            let title = p
                .flags
                .get("title")
                .cloned()
                .unwrap_or_else(|| p.positionals.join(" "))
                .trim()
                .to_string();
            if title.is_empty() {
                return Err(CliErr::usage("chats title requires a TITLE"));
            }
            let mut body = Map::new();
            body.insert("title".into(), json!(title));
            if let Some(rid) = p.flags.get("route").or_else(|| p.flags.get("route-id")) {
                body.insert("route_id".into(), json!(rid));
            }
            api_json(ctx, "POST", "/api/agent/cross-chat/title", Some(Value::Object(body)))
        }
        "send" | "ask" => {
            let p = parse_args(rest, &["async-response", "message-stdin", "wait", "json"])?;
            let msg_flag = if p.bools.get("message-stdin").copied().unwrap_or(false) {
                None
            } else {
                p.flags.get("message")
            };
            let msg = read_body_text(msg_flag, stdin, "message")?;
            let async_response = p.bools.get("async-response").copied().unwrap_or(false);
            let mode = p
                .flags
                .get("mode")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let explicit_wait = p.bools.get("wait").copied().unwrap_or(false);
            let wait_for_response = (cmd == "ask" || explicit_wait)
                && !async_response
                && mode.as_deref() != Some("async_route_v1");
            let action = if cmd == "ask" { "question" } else { "instruction" };

            let mut attachments: Vec<String> = Vec::new();
            let mut att_sig = String::new();
            if let Some(raw_atts) = p.multi_flags.get("attach") {
                for raw in raw_atts {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let path = Path::new(trimmed);
                    let abs = if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        std::env::current_dir()
                            .map_err(|e| CliErr::runtime(format!("resolve cwd: {e}")))?
                            .join(path)
                    };
                    let meta = fs::metadata(&abs).map_err(|_| {
                        CliErr::usage(format!("--attach file not found: {}", abs.display()))
                    })?;
                    if !meta.is_file() {
                        return Err(CliErr::usage(format!(
                            "--attach must reference a regular file: {}",
                            abs.display()
                        )));
                    }
                    let abs_str = abs.to_string_lossy().into_owned();
                    let mtime_ns = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    att_sig.push_str(&format!("\0attach:{}:{}:{}", abs_str, meta.len(), mtime_ns));
                    attachments.push(abs_str);
                }
            }

            let destination = p
                .flags
                .get("route")
                .or_else(|| p.flags.get("route-id"))
                .or_else(|| p.flags.get("target"))
                .cloned()
                .unwrap_or_default();
            let reply_to = p
                .flags
                .get("reply-to")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let idempotency_key = p
                .flags
                .get("idempotency-key")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    use sha2::{Digest, Sha256};
                    let mut h = Sha256::new();
                    h.update(ctx.session_id.as_bytes());
                    h.update(b"\0");
                    h.update(ctx.run_id.as_bytes());
                    h.update(b"\0");
                    h.update(cmd.as_bytes());
                    h.update(b"\0");
                    h.update(destination.as_bytes());
                    h.update(b"\0");
                    h.update(msg.as_bytes());
                    if let Some(ref rt) = reply_to {
                        h.update(b"\0reply:");
                        h.update(rt.as_bytes());
                    }
                    h.update(att_sig.as_bytes());
                    format!("cli_{}", hex::encode(h.finalize()))
                });

            let timeout_secs = match p.flags.get("timeout-seconds") {
                Some(ts) => Some(
                    ts.trim()
                        .parse::<u64>()
                        .map_err(|_| CliErr::usage("invalid --timeout-seconds integer"))?,
                ),
                None => None,
            };

            let mut body = Map::new();
            body.insert("body".into(), json!(msg));
            body.insert("action".into(), json!(action));
            body.insert("wait_for_response".into(), json!(wait_for_response));
            body.insert("idempotency_key".into(), json!(idempotency_key));
            if let Some(ref m) = mode {
                body.insert("mode".into(), json!(m));
            }
            if let Some(ref rt) = reply_to {
                body.insert("reply_to_message_id".into(), json!(rt));
            }
            if !attachments.is_empty() {
                body.insert("attachments".into(), json!(attachments));
            }
            if let Some(secs) = timeout_secs {
                body.insert("response_timeout_seconds".into(), json!(secs));
            }
            let sent = if let Some(rid) = p.flags.get("route").or_else(|| p.flags.get("route-id")) {
                let path = format!("/api/agent/cross-chat/routes/{}/handoffs", pct_encode(rid));
                api_json(ctx, "POST", &path, Some(Value::Object(body)))?
            } else if let Some(target) = p.flags.get("target") {
                body.insert("target_session_id".into(), json!(target));
                api_json(ctx, "POST", "/api/agent/cross-chat/handoffs", Some(Value::Object(body)))?
            } else {
                return Err(CliErr::usage(format!("chats {cmd} requires --route ID")));
            };
            if wait_for_response {
                if let (Some(eid), Some(lid), Some(lease)) = (
                    sent.get("exchange_id").and_then(Value::as_str),
                    sent.get("inbound_leg_id").and_then(Value::as_str),
                    sent.get("wait_lease_id").and_then(Value::as_str),
                ) {
                    let wait_t = timeout_secs.unwrap_or(30).clamp(1, 300);
                    let wait_path = format!(
                        "/api/agent/cross-chat/exchanges/{}/legs/{}/live-response?lease_id={}&timeout_seconds={}",
                        pct_encode(eid),
                        pct_encode(lid),
                        pct_encode(lease),
                        wait_t
                    );
                    if let Ok(mut waited) = api_json_with_timeout(
                        ctx,
                        "GET",
                        &wait_path,
                        None,
                        Duration::from_secs(wait_t.saturating_add(15)),
                    ) {
                        if waited.get("exchange").is_none() {
                            if let Some(ex) = sent.get("exchange") {
                                waited["exchange"] = ex.clone();
                            }
                        }
                        return Ok(waited);
                    }
                }
            }
            Ok(sent)
        }
        "new" => {
            let p = parse_args(rest, &["json"])?;
            let title = p
                .flags
                .get("title")
                .cloned()
                .unwrap_or_else(|| p.positionals.join(" "))
                .trim()
                .to_string();
            if title.is_empty() {
                return Err(CliErr::usage("chats new requires a TITLE"));
            }
            let mut body = Map::new();
            body.insert("title".into(), json!(title));
            for key in ["backend", "model", "effort", "cwd", "folder", "idempotency-key"] {
                if let Some(val) = p.flags.get(key) {
                    let out_key = if key == "idempotency-key" { "idempotency_key" } else { key };
                    body.insert(out_key.into(), json!(val));
                }
            }
            api_json(ctx, "POST", "/api/agent/cross-chat/new-chat", Some(Value::Object(body)))
        }
        "respond-current" => {
            let p = parse_args(rest, &["request-response", "message-stdin", "json"])?;
            let msg_flag = if p.bools.get("message-stdin").copied().unwrap_or(false) {
                None
            } else {
                p.flags.get("message")
            };
            let msg = read_body_text(msg_flag, stdin, "response message")?;
            if let Some(exchange_id) = p
                .flags
                .get("exchange")
                .cloned()
                .or_else(|| ctx.exchange_id.clone())
            {
                let path = format!(
                    "/api/agent/cross-chat/exchanges/{}/responses",
                    pct_encode(&exchange_id)
                );
                return api_json(ctx, "POST", &path, Some(json!({ "body": msg })));
            }
            if let Some(rid) = p
                .flags
                .get("route")
                .or_else(|| p.flags.get("route-id"))
                .cloned()
                .or_else(|| ctx.response_route_id.clone())
            {
                let path = format!("/api/agent/cross-chat/routes/{}/handoffs", pct_encode(&rid));
                return api_json(
                    ctx,
                    "POST",
                    &path,
                    Some(json!({ "body": msg, "action": "instruction", "mode": "async_route_v1" })),
                );
            }
            Err(CliErr::usage("chats respond-current requires --exchange ID, --route ID, or AGENTSDOCK_EXCHANGE_ID"))
        }
        "archive" | "unarchive" | "mark-read" | "mark-unread" | "pin" | "unpin" | "delete" => {
            let p = parse_args(rest, &[])?;
            let mut body = Map::new();
            body.insert("action".into(), json!(cmd));
            if let Some(rid) = p.flags.get("route") {
                body.insert("route_id".into(), json!(rid));
            }
            api_json(ctx, "POST", "/api/agent/cross-chat/chat-action", Some(Value::Object(body)))
        }
        "move" => {
            let p = parse_args(rest, &[])?;
            let folder = p
                .flags
                .get("folder")
                .cloned()
                .or_else(|| {
                    let joined = p.positionals.join(" ").trim().to_string();
                    (!joined.is_empty()).then_some(joined)
                })
                .ok_or_else(|| CliErr::usage("chats move requires a FOLDER"))?;
            let mut body = Map::new();
            body.insert("action".into(), json!("move"));
            body.insert("folder".into(), json!(folder));
            if let Some(rid) = p.flags.get("route") {
                body.insert("route_id".into(), json!(rid));
            }
            api_json(ctx, "POST", "/api/agent/cross-chat/chat-action", Some(Value::Object(body)))
        }
        other => Err(CliErr::usage(format!("unsupported chats subcommand: {other}"))),
    }
}

fn handle_jobs(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(CliErr::usage(
            "jobs requires a subcommand (list, get, runs, create, update, delete)",
        ));
    };
    let rest = &args[1..];
    let sid = pct_encode(&ctx.session_id);
    match cmd {
        "list" => api_json(ctx, "GET", &format!("/api/agent/sessions/{sid}/jobs"), None),
        "get" => {
            let p = parse_args(rest, &[])?;
            let job_id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("jobs get requires a job ID"))?;
            let res = api_json(ctx, "GET", &format!("/api/agent/sessions/{sid}/jobs"), None)?;
            let found = res
                .get("jobs")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|j| j.get("id").and_then(Value::as_str) == Some(job_id.as_str()))
                })
                .cloned();
            match found {
                Some(job) => Ok(json!({ "job": job })),
                None => Err(CliErr::runtime(format!("job not found: {job_id}"))),
            }
        }
        "runs" => {
            let p = parse_args(rest, &[])?;
            let job_id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("jobs runs requires a job ID"))?;
            let mut q = Vec::new();
            if let Some(lim) = p.flags.get("limit") {
                q.push(format!("limit={}", pct_encode(lim)));
            }
            if let Some(before) = p.flags.get("before-seq") {
                q.push(format!("before_seq={}", pct_encode(before)));
            }
            let suffix = if q.is_empty() {
                String::new()
            } else {
                format!("?{}", q.join("&"))
            };
            let path = format!(
                "/api/agent/sessions/{sid}/jobs/{}/runs{suffix}",
                pct_encode(job_id)
            );
            api_json(ctx, "GET", &path, None)
        }
        "create" => {
            let p = parse_args(rest, &["enabled", "disabled", "loop", "archive-successful-runs"])?;
            let payload = build_job_payload(&p, stdin, true)?;
            api_json(ctx, "POST", &format!("/api/agent/sessions/{sid}/jobs"), Some(payload))
        }
        "update" => {
            let p = parse_args(rest, &["enabled", "disabled", "loop", "unlimited", "archive-successful-runs", "clear-chat-routes"])?;
            let job_id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("jobs update requires a job ID"))?;
            let payload = build_job_payload(&p, stdin, false)?;
            let path = format!("/api/agent/sessions/{sid}/jobs/{}", pct_encode(job_id));
            api_json(ctx, "PATCH", &path, Some(payload))
        }
        "delete" => {
            let p = parse_args(rest, &[])?;
            let job_id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("jobs delete requires a job ID"))?;
            let path = format!("/api/agent/sessions/{sid}/jobs/{}", pct_encode(job_id));
            api_json(ctx, "DELETE", &path, None)
        }
        other => Err(CliErr::usage(format!("unsupported jobs subcommand: {other}"))),
    }
}

fn build_job_payload(
    p: &ParsedFlags,
    stdin: Option<&[u8]>,
    require_title_prompt: bool,
) -> std::result::Result<Value, CliErr> {
    if let Some(raw_json) = p.flags.get("json") {
        let v: Value = serde_json::from_str(raw_json)
            .map_err(|e| CliErr::usage(format!("invalid --json payload: {e}")))?;
        return Ok(v);
    }
    let mut obj = Map::new();
    if let Some(t) = p.flags.get("title") {
        obj.insert("title".into(), json!(t));
    }
    if let Some(pr) = p.flags.get("prompt") {
        obj.insert("prompt".into(), json!(pr));
    } else if require_title_prompt && obj.is_empty() && stdin.is_some() {
        // Allow piping a full JSON job object on stdin.
        let txt = read_body_text(None, stdin, "job JSON")?;
        if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&txt) {
            return Ok(v);
        }
        obj.insert("prompt".into(), json!(txt));
    }
    if let Some(c) = p.flags.get("cron").or_else(|| p.flags.get("cron-expression")) {
        obj.insert("cron_expression".into(), json!(c));
    }
    if let Some(iv) = p.flags.get("interval").or_else(|| p.flags.get("interval-seconds")) {
        let n = iv
            .parse::<u64>()
            .map_err(|_| CliErr::usage("invalid --interval value"))?;
        obj.insert("interval_seconds".into(), json!(n));
    }
    if let Some(rr) = p.flags.get("rrule") {
        obj.insert("rrule".into(), json!(rr));
    }
    if let Some(tz) = p.flags.get("timezone") {
        obj.insert("timezone".into(), json!(tz));
    }
    if let Some(fr) = p.flags.get("first-run-at") {
        obj.insert("first_run_at".into(), json!(fr));
    }
    if let Some(nr) = p.flags.get("next-run-at") {
        if nr.trim().eq_ignore_ascii_case("null") || nr.trim().is_empty() {
            obj.insert("next_run_at".into(), Value::Null);
        } else {
            obj.insert("next_run_at".into(), json!(nr));
        }
    }
    if let Some(cm) = p.flags.get("context-mode") {
        obj.insert("context_mode".into(), json!(cm));
    }
    if let Some(b) = p.flags.get("backend") {
        obj.insert("backend".into(), json!(b));
    }
    if let Some(m) = p.flags.get("model") {
        obj.insert("model".into(), json!(m));
    }
    if let Some(ef) = p.flags.get("effort") {
        obj.insert("effort".into(), json!(ef));
    }
    if let Some(mr) = p.flags.get("max-runs") {
        let n = mr
            .parse::<u64>()
            .map_err(|_| CliErr::usage("invalid --max-runs value"))?;
        obj.insert("max_runs".into(), json!(n));
    } else if p.bools.get("unlimited") == Some(&true) {
        obj.insert("max_runs".into(), Value::Null);
        if !obj.contains_key("cron_expression") && !obj.contains_key("rrule") {
            obj.insert("loop".into(), json!(true));
        }
    }
    if let Some(&en) = p.bools.get("enabled") {
        obj.insert("enabled".into(), json!(en));
    } else if p.bools.get("disabled") == Some(&true) {
        obj.insert("enabled".into(), json!(false));
    }
    if let Some(&lp) = p.bools.get("loop") {
        obj.insert("loop".into(), json!(lp));
    }
    if let Some(&ar) = p.bools.get("archive-successful-runs") {
        obj.insert("archive_successful_runs".into(), json!(ar));
    }
    if let Some(raw_routes) = p.multi_flags.get("chat-route") {
        let mut parsed_routes = Vec::with_capacity(raw_routes.len());
        for raw in raw_routes {
            let trimmed = raw.trim();
            let (rid, act) = match trimmed.split_once('=') {
                Some((r, a)) => (r.trim(), a.trim()),
                None => (trimmed, "instruction"),
            };
            if !rid.starts_with("route_") || rid.len() < 8 {
                return Err(CliErr::usage("--chat-route must use an opaque route ID returned by the chats helper"));
            }
            if act != "instruction" && act != "request_reply" {
                return Err(CliErr::usage("--chat-route action must be instruction or request_reply"));
            }
            parsed_routes.push(json!({ "route_id": rid, "action": act }));
        }
        obj.insert("chat_routes".into(), Value::Array(parsed_routes));
    } else if p.bools.get("clear-chat-routes") == Some(&true) {
        obj.insert("chat_routes".into(), Value::Array(Vec::new()));
    }
    if require_title_prompt && (!obj.contains_key("title") || !obj.contains_key("prompt")) {
        return Err(CliErr::usage(
            "jobs create requires --title and --prompt (or --json)",
        ));
    }
    Ok(Value::Object(obj))
}

fn handle_publish(
    ctx: &AuthorityLeaseContext,
    args: &[String],
) -> std::result::Result<Value, CliErr> {
    if args.is_empty() {
        return Err(CliErr::usage(
            "publish requires at least one file PATH, --entry-json, or --manifest",
        ));
    }
    let (endpoint_suffix, rest) = match args[0].as_str() {
        "file" => ("publish", &args[1..]),
        "artifact" => ("artifacts", &args[1..]),
        _ => ("artifacts", args),
    };
    let mut positionals: Vec<String> = Vec::new();
    let mut entry_jsons: Vec<String> = Vec::new();
    let mut manifest_path: Option<String> = None;
    let mut chat_id_flag: Option<String> = None;
    let mut pub_id_flag: Option<String> = None;
    let mut title_flag: Option<String> = None;
    let mut text_flag: Option<String> = None;
    let mut i = 0;
    let mut after_dd = false;
    while i < rest.len() {
        let cur = &rest[i];
        if !after_dd && cur == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && cur.starts_with("--") {
            let trimmed = &cur[2..];
            let (key, val) = if let Some((k, v)) = trimmed.split_once('=') {
                i += 1;
                (k, v.to_string())
            } else {
                if i + 1 >= rest.len() {
                    return Err(CliErr::usage(format!("option --{trimmed} requires a value")));
                }
                let v = rest[i + 1].clone();
                i += 2;
                (trimmed, v)
            };
            match key {
                "entry-json" => entry_jsons.push(val),
                "manifest" => manifest_path = Some(val),
                "chat-id" => chat_id_flag = Some(val),
                "publication-id" => pub_id_flag = Some(val),
                "title" => title_flag = Some(val),
                "text" => text_flag = Some(val),
                other => return Err(CliErr::usage(format!("unknown publish option --{other}"))),
            }
            continue;
        }
        positionals.push(cur.clone());
        i += 1;
    }

    if let Some(ref requested_chat) = chat_id_flag {
        let trimmed = requested_chat.trim();
        if !trimmed.is_empty() && trimmed != ctx.session_id {
            return Err(CliErr::usage("--chat-id does not match the authority file"));
        }
    }

    let resolve_abs = |raw: &str| -> std::result::Result<String, CliErr> {
        let p = Path::new(raw);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| CliErr::runtime(format!("resolve cwd: {e}")))?
                .join(p)
        };
        Ok(abs.to_string_lossy().into_owned())
    };

    let mut files: Vec<Value> = Vec::new();
    for raw_path in &positionals {
        let abs = resolve_abs(raw_path)?;
        if title_flag.is_some() || text_flag.is_some() {
            let mut entry = Map::new();
            entry.insert("path".into(), json!(abs));
            if let Some(ref t) = title_flag {
                entry.insert("title".into(), json!(t));
            }
            if let Some(ref msg) = text_flag {
                entry.insert("text".into(), json!(msg));
            }
            files.push(Value::Object(entry));
        } else {
            files.push(json!(abs));
        }
    }
    for raw_entry in &entry_jsons {
        let parsed: Value = serde_json::from_str(raw_entry)
            .map_err(|e| CliErr::usage(format!("invalid --entry-json: {e}")))?;
        let mut obj = parsed
            .as_object()
            .cloned()
            .ok_or_else(|| CliErr::usage("--entry-json must decode to an object"))?;
        if let Some(p) = obj.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let abs = resolve_abs(p)?;
            obj.insert("path".into(), json!(abs));
        } else {
            return Err(CliErr::usage("--entry-json requires a non-empty string 'path'"));
        }
        files.push(Value::Object(obj));
    }
    if let Some(ref mpath) = manifest_path {
        let raw = fs::read_to_string(mpath)
            .map_err(|e| CliErr::usage(format!("could not read manifest '{mpath}': {e}")))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| CliErr::usage(format!("invalid manifest '{mpath}': {e}")))?;
        let arr = parsed
            .as_object()
            .and_then(|o| o.get("files"))
            .and_then(Value::as_array)
            .ok_or_else(|| CliErr::usage("manifest must be a JSON object with a files array"))?;
        for item in arr {
            files.push(item.clone());
        }
    }
    if files.is_empty() {
        return Err(CliErr::usage("provide at least one absolute file path"));
    }

    let pub_id = pub_id_flag
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("pub_{}", Uuid::new_v4().simple()));
    let sid = pct_encode(&ctx.session_id);
    let path = format!("/api/agent/sessions/{sid}/{endpoint_suffix}");
    api_json(
        ctx,
        "POST",
        &path,
        Some(json!({ "publication_id": pub_id, "files": files })),
    )
}

fn handle_emergency(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(CliErr::usage("emergency requires a subcommand (raise, status)"));
    };
    let rest = &args[1..];
    match cmd {
        "raise" | "alert" => {
            let p = parse_args(rest, &[])?;
            let title = p.flags.get("title").map(|s| s.trim()).filter(|s| !s.is_empty());
            let raw_msg = match p.flags.get("message") {
                Some(m) => m.trim().to_string(),
                None => match title {
                    Some(_) if stdin.is_none() => String::new(),
                    _ => read_body_text(None, stdin, "emergency message")?,
                },
            };
            let message = match (title, raw_msg.is_empty()) {
                (Some(t), true) => t.to_string(),
                (Some(t), false) => format!("{t}: {raw_msg}"),
                (None, false) => raw_msg,
                (None, true) => {
                    return Err(CliErr::usage("emergency raise requires --message or --title"));
                }
            };
            let request_id = p
                .flags
                .get("request-id")
                .cloned()
                .unwrap_or_else(|| format!("emg_{}", Uuid::new_v4().simple()));
            let mut body = Map::new();
            body.insert("request_id".into(), json!(request_id));
            body.insert("message".into(), json!(message));
            if let Some(sev) = p.flags.get("severity") {
                body.insert("severity".into(), json!(sev));
            }
            let sid = pct_encode(&ctx.session_id);
            let path = format!("/api/agent/sessions/{sid}/emergency-alerts");
            api_json(ctx, "POST", &path, Some(Value::Object(body)))
        }
        "status" => api_json(ctx, "GET", "/api/health", None),
        other => Err(CliErr::usage(format!("unsupported emergency subcommand: {other}"))),
    }
}

fn handle_mail(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(CliErr::usage("mail requires a subcommand (list, send, read)"));
    };
    let rest = &args[1..];
    match cmd {
        "list" => api_json(ctx, "GET", "/api/agent/team-mail/routes", None),
        "send" => {
            let p = parse_args(rest, &[])?;
            let route = p
                .flags
                .get("to")
                .or_else(|| p.flags.get("route"))
                .ok_or_else(|| CliErr::usage("mail send requires --to TARGET (or --route ID)"))?;
            let raw_msg = read_body_text(p.flags.get("message"), stdin, "mail message")?;
            let message = match p.flags.get("subject").map(|s| s.trim()).filter(|s| !s.is_empty()) {
                Some(subj) => format!("Subject: {subj}\n\n{raw_msg}"),
                None => raw_msg,
            };
            let kind = p.flags.get("kind").map(String::as_str).unwrap_or("message");
            let path = format!("/api/agent/team-mail/routes/{}", pct_encode(route));
            api_json(
                ctx,
                "POST",
                &path,
                Some(json!({ "kind": kind, "message": message })),
            )
        }
        "read" => {
            let p = parse_args(rest, &[])?;
            let id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("mail read requires a message ID"))?;
            let path = format!("/api/agent/team/messages/{}", pct_encode(id));
            api_json(ctx, "GET", &path, None)
        }
        other => Err(CliErr::usage(format!("unsupported mail subcommand: {other}"))),
    }
}

fn handle_team(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(CliErr::usage(
            "team requires a subcommand (mentions, bulletin, inbox, read, routes, send)",
        ));
    };
    let rest = &args[1..];
    match cmd {
        "mentions" => api_json(ctx, "GET", "/api/agent/team/mentions", None),
        "bulletin" | "feed" | "inbox" | "sent" => {
            let p = parse_args(rest, &["unread"])?;
            let box_name = match cmd {
                "bulletin" | "feed" => "feed",
                "sent" => "sent",
                _ => "inbox",
            };
            let mut q = vec![format!("box={box_name}")];
            if let Some(m) = p.flags.get("mention") {
                q.push(format!("mention={}", pct_encode(m)));
            }
            if let Some(t) = p.flags.get("team") {
                q.push(format!("team={}", pct_encode(t)));
            }
            if let Some(lim) = p.flags.get("limit") {
                q.push(format!("limit={}", pct_encode(lim)));
            }
            if let Some(after) = p.flags.get("after").or_else(|| p.flags.get("after-sequence")) {
                q.push(format!("after_sequence={}", pct_encode(after)));
            }
            if p.bools.get("unread").copied().unwrap_or(false) {
                q.push("unread=true".into());
            }
            api_json(ctx, "GET", &format!("/api/agent/team/messages?{}", q.join("&")), None)
        }
        "read" => {
            let p = parse_args(rest, &[])?;
            let id = p
                .positionals
                .first()
                .ok_or_else(|| CliErr::usage("team read requires a message ID"))?;
            let mut path = format!("/api/agent/team/messages/{}", pct_encode(id));
            if let Some(t) = p.flags.get("team") {
                path.push_str(&format!("?team={}", pct_encode(t)));
            }
            api_json(ctx, "GET", &path, None)
        }
        "routes" => api_json(ctx, "GET", "/api/agent/team/routes", None),
        "send" => {
            let p = parse_args(rest, &[])?;
            let route = p
                .flags
                .get("route")
                .ok_or_else(|| CliErr::usage("team send requires --route ID"))?;
            let body_text = read_body_text(p.flags.get("message"), stdin, "team message")?;
            let kind = p.flags.get("kind").map(String::as_str).unwrap_or("message");
            let mut payload = Map::new();
            payload.insert("kind".into(), json!(kind));
            payload.insert("body".into(), json!(body_text));
            if let Some(title) = p.flags.get("title") {
                payload.insert("title".into(), json!(title));
            }
            let path = format!("/api/agent/team/routes/{}", pct_encode(route));
            api_json(ctx, "POST", &path, Some(Value::Object(payload)))
        }
        other => Err(CliErr::usage(format!("unsupported team subcommand: {other}"))),
    }
}

fn handle_ask_question(
    ctx: &AuthorityLeaseContext,
    args: &[String],
    stdin: Option<&[u8]>,
) -> std::result::Result<Value, CliErr> {
    let p = parse_args(args, &[])?;
    let inline = p.flags.get("json").or_else(|| p.positionals.first());
    let raw = read_body_text(inline, stdin, "ask-question JSON")?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliErr::usage(
            "ask-question requires JSON via --json '<json>' or stdin",
        ));
    }
    let payload: Value = serde_json::from_str(trimmed)
        .map_err(|e| CliErr::usage(format!("ask-question JSON must be valid: {e}")))?;
    api_json_with_timeout(
        ctx,
        "POST",
        "/api/agent/ask-question",
        Some(payload),
        ASK_QUESTION_IO_TIMEOUT,
    )
}

// --- Zero-Dep Sync HTTP/1.1 Client (UDS primary, TCP fallback) ---

struct RawHttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn api_json(
    ctx: &AuthorityLeaseContext,
    method: &str,
    path_and_query: &str,
    payload: Option<Value>,
) -> std::result::Result<Value, CliErr> {
    api_json_with_timeout(ctx, method, path_and_query, payload, CLIENT_IO_TIMEOUT)
}

fn api_json_with_timeout(
    ctx: &AuthorityLeaseContext,
    method: &str,
    path_and_query: &str,
    payload: Option<Value>,
    timeout: Duration,
) -> std::result::Result<Value, CliErr> {
    let body_bytes = match payload {
        Some(v) => Some(
            serde_json::to_vec(&v)
                .map_err(|e| CliErr::runtime(format!("serialize JSON body: {e}")))?,
        ),
        None => None,
    };

    let resp = send_request_with_timeout(ctx, method, path_and_query, body_bytes.as_deref(), timeout)
        .map_err(|e| CliErr::runtime(format!("transport error: {e}")))?;

    if (200..300).contains(&resp.status) {
        if resp.body.is_empty() {
            return Ok(json!({ "ok": true }));
        }
        let parsed: Value = serde_json::from_slice(&resp.body)
            .map_err(|e| CliErr::runtime(format!("invalid JSON response from server: {e}")))?;
        Ok(parsed)
    } else {
        let detail = extract_error_detail(&resp.body);
        Err(CliErr::runtime(format!(
            "server rejected request ({}): {}",
            resp.status, detail
        )))
    }
}

fn extract_error_detail(body: &[u8]) -> String {
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        if let Some(d) = v.get("detail").and_then(Value::as_str) {
            return d.to_string();
        }
        if let Some(d) = v.get("detail") {
            return d.to_string();
        }
    }
    let text = String::from_utf8_lossy(body).trim().to_string();
    if text.is_empty() {
        "request failed".into()
    } else {
        text
    }
}

fn send_request_with_timeout(
    ctx: &AuthorityLeaseContext,
    method: &str,
    path_and_query: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<RawHttpResponse> {
    #[cfg(unix)]
    if let Some(sock_path) = ctx.helper_socket.as_deref() {
        if sock_path.exists() {
            if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(sock_path) {
                let _ = stream.set_read_timeout(Some(timeout));
                let _ = stream.set_write_timeout(Some(timeout));
                return exchange_http1(
                    &mut stream,
                    "127.0.0.1",
                    method,
                    path_and_query,
                    &ctx.token,
                    body,
                );
            }
            // Fall through to TCP server_origin when a stale helper.sock cannot be connected.
        }
    }

    let (host_port, host_header) = parse_http_origin(&ctx.server_origin)?;
    let mut stream = TcpStream::connect(&host_port)
        .with_context(|| format!("connect TCP {}", host_port))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    exchange_http1(
        &mut stream,
        &host_header,
        method,
        path_and_query,
        &ctx.token,
        body,
    )
}

fn parse_http_origin(origin: &str) -> Result<(String, String)> {
    let rest = origin
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("server_origin must start with http://: {origin}"))?;
    let authority = rest.split('/').next().unwrap_or("").trim();
    if authority.is_empty() || authority.contains('@') {
        return Err(anyhow!("invalid server_origin authority: {origin}"));
    }
    let host_port = if authority.starts_with('[') {
        if authority.contains("]:") {
            authority.to_string()
        } else {
            format!("{authority}:80")
        }
    } else if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    Ok((host_port, authority.to_string()))
}

fn exchange_http1<S: Read + Write>(
    stream: &mut S,
    host_header: &str,
    method: &str,
    path_and_query: &str,
    token: &str,
    body: Option<&[u8]>,
) -> Result<RawHttpResponse> {
    let mut req = format!(
        "{method} {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\n{}: {token}\r\n",
        PROVIDER_CAPABILITY_HEADER
    );
    if let Some(bytes) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    req.push_str("Connection: close\r\n\r\n");

    stream.write_all(req.as_bytes())?;
    if let Some(bytes) = body {
        if !bytes.is_empty() {
            stream.write_all(bytes)?;
        }
    }
    stream.flush()?;

    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        if let Some(pos) = find_crlfcrlf(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(anyhow!("HTTP response headers too large"));
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(anyhow!("unexpected EOF reading HTTP response headers"));
        }
        raw.extend_from_slice(&tmp[..n]);
    };

    let head_str = std::str::from_utf8(&raw[..header_end])
        .context("HTTP response headers are not UTF-8")?;
    let mut lines = head_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("missing HTTP status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?
        .parse()
        .context("parse HTTP status code")?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k_low = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_low == "content-length" {
                content_length = v_trim.parse::<usize>().ok();
            } else if k_low == "transfer-encoding"
                && v_trim.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let mut rest = raw[header_end + 4..].to_vec();
    let body_out = if chunked {
        while !has_chunked_terminator(&rest) {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
            if rest.len() > MAX_HTTP_RESPONSE_BODY_BYTES {
                return Err(anyhow!("chunked HTTP response body too large"));
            }
        }
        decode_chunked_bytes(&rest)?
    } else if let Some(len) = content_length {
        if len > MAX_HTTP_RESPONSE_BODY_BYTES {
            return Err(anyhow!("HTTP response body exceeds size cap"));
        }
        while rest.len() < len {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
        }
        rest.truncate(len);
        rest
    } else {
        loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&tmp[..n]);
            if rest.len() > MAX_HTTP_RESPONSE_BODY_BYTES {
                return Err(anyhow!("HTTP response body exceeds size cap"));
            }
        }
        rest
    };

    Ok(RawHttpResponse {
        status,
        body: body_out,
    })
}

fn has_chunked_terminator(buf: &[u8]) -> bool {
    buf.windows(5).any(|w| w == b"0\r\n\r\n")
}

fn decode_chunked_bytes(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel) = find_crlf(&input[pos..]) else {
            break;
        };
        let size_str = std::str::from_utf8(&input[pos..pos + rel])?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid chunk size '{size_str}'"))?;
        pos += rel + 2;
        if size == 0 {
            break;
        }
        if pos + size > input.len() {
            return Err(anyhow!("truncated chunked HTTP response"));
        }
        out.extend_from_slice(&input[pos..pos + size]);
        pos += size;
        if input.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

fn pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_authority::{
        router_with_registry, AgentAuthorityRegistry, AgentScope, MintCapabilityRequest,
    };
    use crate::emergency_api::{router_with_hub, EmergencyAlertHub};
    use crate::jobs_daemon::{router_with_state_dir as jobs_router};
    use crate::mailbox_cross_chat::{router_with_mailbox, CrossChatMailbox};
    use crate::store::ServerStore;
    use crate::team_mail_hints::{router_with_broker, RuntimeMailHintsBroker};
    use agentsdock_proto::Backend;
    use axum::routing::get;
    use std::sync::Arc;
    use std::time::Instant;

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn long_running_goal_can_send_after_the_original_helper_token_expires() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open_isolated(tmp.path().join("db").to_str().unwrap(), "goal".into(), "".into()).unwrap());
        let source = store.create_session(None, "Main".into(), Backend::Codex, None, None, None, None).unwrap();
        let peer = store.create_session(None, "Peer".into(), Backend::Codex, None, None, None, None).unwrap();
        let registry = Arc::new(AgentAuthorityRegistry::new(store.server_identity(), tmp.path()));
        let mailbox = CrossChatMailbox::open(store.clone(), registry.clone(), tmp.path().to_owned()).unwrap();
        let (shutdown, rx) = watch::channel(false);
        let handle = start_helper_uds_server(tmp.path().to_owned(), router_with_mailbox(mailbox.clone()), rx).await.unwrap();
        let (cancel, _rx) = tokio::sync::oneshot::channel();
        let run = "codexgoal_long";
        let _running = store.register_active_run_with_completion(&source.id, run, cancel);
        let mut req = MintCapabilityRequest::new(&source.id, run, [AgentScope::Chats]);
        req.ttl_secs = Some(2);
        let (minted, lease) = registry.mint_for_run(&store, req).unwrap();
        let env = HashMap::from([("AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_owned(), minted.authority_file.to_string_lossy().into_owned())]);
        let headers = |token: &str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(crate::agent_authority::PROVIDER_CAPABILITY_HEADER, token.parse().unwrap());
            headers
        };
        let old = headers(&minted.token);
        registry.increment_new_chats(&old, 1).unwrap();
        tokio::time::sleep(Duration::from_millis(2300)).await;

        let route = mailbox.create_route(&source.id, &peer.id, "helper", vec!["instruction".into()], false).unwrap();
        let args = ["chats", "send", "--route", route["route_id"].as_str().unwrap()].map(str::to_string);
        let out = execute_helper_cli_with_io(&args, &env, Some(b"check work"));
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(serde_json::from_str::<Value>(&out.stdout).unwrap()["accepted"], true);
        let current: Value = serde_json::from_slice(&fs::read(&minted.authority_file).unwrap()).unwrap();
        let fresh = headers(current["provider_capability"].as_str().unwrap());
        let peer_addr = Some("127.0.0.1:40000".parse().unwrap());
        let allowed = |h, scope| registry.authorize(peer_addr, h, scope, Some(&source.id)).is_ok();
        assert!(!allowed(&old, AgentScope::Chats));
        assert!(allowed(&fresh, AgentScope::Chats));
        assert!(!allowed(&fresh, AgentScope::Jobs));
        assert!(registry.increment_new_chats(&fresh, 1).is_err());
        store.stop_active_run(&source.id);
        assert!(!allowed(&fresh, AgentScope::Chats));
        drop(lease);
        assert!(!minted.authority_file.exists());
        let _ = shutdown.send(true);
        let _ = handle.await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uds_server_mode_0600_end_to_end_cli_latency_and_auth_rejection() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let store = Arc::new(
            ServerStore::open(
                state_dir.join("srv.sqlite3").to_str().unwrap(),
                "UdsTest".into(),
                "".into(),
            )
            .unwrap(),
        );
        let sess = store
            .create_session(
                Some("sess_uds_1".into()),
                "Main Chat".into(),
                Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let peer_sess = store
            .create_session(
                Some("sess_uds_2".into()),
                "Worker Chat".into(),
                Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let registry = Arc::new(AgentAuthorityRegistry::new(
            store.server_identity(),
            &state_dir,
        ));
        let emergency_hub = EmergencyAlertHub::new(store.clone(), registry.clone());
        let mailbox = CrossChatMailbox::open(store.clone(), registry.clone(), state_dir.clone())
            .unwrap();
        let mail_broker = RuntimeMailHintsBroker::new(
            store.clone(),
            registry.clone(),
            state_dir.clone(),
        );
        let mail_grant = mail_broker
            .create_grant(&sess.id, "team_alpha", "peer_alice", "Alice", Some("agent"))
            .unwrap();
        let route = mailbox
            .create_route(&sess.id, &peer_sess.id, "worker", vec!["instruction".into()], false)
            .unwrap();
        let route_id = route["route_id"].as_str().unwrap().to_string();

        let app = Router::new()
            .route(
                "/api/health",
                get(|| async { axum::Json(json!({ "ok": true, "status": "healthy" })) }),
            )
            .merge(router_with_registry(store.clone(), registry.clone()))
            .merge(router_with_hub(emergency_hub))
            .merge(router_with_mailbox(mailbox))
            .merge(jobs_router(store.clone(), state_dir.clone()))
            .merge(router_with_broker(mail_broker));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = start_helper_uds_server(state_dir.clone(), app, shutdown_rx)
            .await
            .unwrap();

        let sock_path = helper_socket_path(&state_dir);
        assert!(sock_path.exists(), "helper.sock must exist after bind");
        let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "helper.sock must be chmod 0600");

        let (minted, _lease) = registry
            .mint_leased(MintCapabilityRequest::new(
                &sess.id,
                "run_uds_1",
                [
                    AgentScope::Chats,
                    AgentScope::Publish,
                    AgentScope::Emergency,
                    AgentScope::Jobs,
                    AgentScope::Mail,
                    AgentScope::Team,
                ],
            ))
            .unwrap();

        let artifact = state_dir.join("result.txt");
        fs::write(&artifact, b"native rust helper artifact").unwrap();

        let env = HashMap::from([
            (
                "AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_string(),
                minted.authority_file.to_string_lossy().to_string(),
            ),
            (
                "AGENTSDOCK_HELPER_SOCKET".to_string(),
                sock_path.to_string_lossy().to_string(),
            ),
            ("AGENTSDOCK_CHAT_ID".to_string(), sess.id.clone()),
        ]);

        // 1. Publish file over mode-0600 UDS and verify receipt
        let pub_args: Vec<String> = vec![
            "helper".into(),
            "publish".into(),
            "file".into(),
            artifact.to_string_lossy().to_string(),
            "--title".into(),
            "Bench Report".into(),
        ];
        let pub_out = execute_helper_cli_with_io(&pub_args, &env, None);
        assert_eq!(pub_out.exit_code, 0, "publish stderr: {}", pub_out.stderr);
        let pub_json: Value = serde_json::from_str(&pub_out.stdout).unwrap();
        assert_eq!(pub_json["ok"], true);
        assert_eq!(pub_json["receipts"].as_array().unwrap().len(), 1);

        // Measure pure warm UDS round-trip latency (5 calls; median must be < 10ms)
        let mut samples = Vec::with_capacity(5);
        for _ in 0..5 {
            let t = Instant::now();
            let out = execute_helper_cli_with_io(&["chats".into(), "list".into()], &env, None);
            let elapsed = t.elapsed();
            assert_eq!(out.exit_code, 0, "chats list stderr: {}", out.stderr);
            let list_json: Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(list_json["routes"].as_array().unwrap().len(), 1);
            samples.push(elapsed);
        }
        samples.sort_unstable();
        let median_rtt = samples[samples.len() / 2];
        let min_rtt = samples[0];
        eprintln!(
            "UDS RTT (5 warm calls): min={:.3}ms median={:.3}ms",
            min_rtt.as_secs_f64() * 1000.0,
            median_rtt.as_secs_f64() * 1000.0
        );
        assert!(
            median_rtt < Duration::from_millis(10),
            "expected warm UDS median RTT < 10ms, got median={:?} samples={:?}",
            median_rtt,
            samples
        );

        // 2. chats send (stdin), ask, title, pin/move, new, respond-current
        let send_out = execute_helper_cli_with_io(
            &["chats".into(), "send".into(), "--route".into(), route_id.clone()],
            &env,
            Some(b"hello over mode-0600 UDS stdin"),
        );
        assert_eq!(send_out.exit_code, 0, "chats send stderr: {}", send_out.stderr);
        let send_json: Value = serde_json::from_str(&send_out.stdout).unwrap();
        assert_eq!(send_json["accepted"], true);

        let ask_out = execute_helper_cli_with_io(
            &[
                "chats".into(),
                "ask".into(),
                "--route".into(),
                route_id.clone(),
                "--timeout-seconds".into(),
                "1".into(),
                "--message".into(),
                "status check?".into(),
            ],
            &env,
            None,
        );
        assert_eq!(ask_out.exit_code, 0, "chats ask stderr: {}", ask_out.stderr);
        let ask_json: Value = serde_json::from_str(&ask_out.stdout).unwrap();
        let exchange_id = ask_json["exchange"]["exchange_id"].as_str().unwrap().to_string();

        // Requester cannot respond to its own exchange (403 ownership check).
        let spoof_resp = execute_helper_cli_with_io(
            &[
                "chats".into(),
                "respond-current".into(),
                "--exchange".into(),
                exchange_id.clone(),
                "--message".into(),
                "spoofed".into(),
            ],
            &env,
            None,
        );
        assert_ne!(spoof_resp.exit_code, 0, "requester must not be allowed to answer its own exchange");

        // Peer session responds with its own capability lease.
        let (peer_minted, _peer_lease) = registry
            .mint_leased(MintCapabilityRequest::new(
                &peer_sess.id,
                "run_uds_peer_1",
                [AgentScope::Chats],
            ))
            .unwrap();
        let peer_env = HashMap::from([
            (
                "AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_string(),
                peer_minted.authority_file.to_string_lossy().to_string(),
            ),
            (
                "AGENTSDOCK_HELPER_SOCKET".to_string(),
                sock_path.to_string_lossy().to_string(),
            ),
            ("AGENTSDOCK_CHAT_ID".to_string(), peer_sess.id.clone()),
        ]);
        let resp_out = execute_helper_cli_with_io(
            &[
                "chats".into(),
                "respond-current".into(),
                "--exchange".into(),
                exchange_id,
                "--message".into(),
                "all green".into(),
            ],
            &peer_env,
            None,
        );
        assert_eq!(resp_out.exit_code, 0, "respond-current stderr: {}", resp_out.stderr);

        let title_out = execute_helper_cli_with_io(
            &["chats".into(), "title".into(), "Renamed".into(), "Main".into()],
            &env,
            None,
        );
        assert_eq!(title_out.exit_code, 0, "chats title stderr: {}", title_out.stderr);

        let pin_out = execute_helper_cli_with_io(&["chats".into(), "pin".into()], &env, None);
        assert_eq!(pin_out.exit_code, 0, "chats pin stderr: {}", pin_out.stderr);

        let move_out = execute_helper_cli_with_io(
            &["chats".into(), "move".into(), "Ops".into()],
            &env,
            None,
        );
        assert_eq!(move_out.exit_code, 0, "chats move stderr: {}", move_out.stderr);

        let new_out = execute_helper_cli_with_io(
            &[
                "chats".into(),
                "new".into(),
                "Subworker".into(),
                "--backend".into(),
                "claude".into(),
                "--folder".into(),
                "Ops".into(),
            ],
            &env,
            None,
        );
        assert_eq!(new_out.exit_code, 0, "chats new stderr: {}", new_out.stderr);

        // 3. jobs create / list / get / runs / update / delete over UDS
        let job_create = execute_helper_cli_with_io(
            &[
                "jobs".into(),
                "create".into(),
                "--title".into(),
                "Nightly Watch".into(),
                "--prompt".into(),
                "check status".into(),
                "--interval".into(),
                "300".into(),
            ],
            &env,
            None,
        );
        assert_eq!(job_create.exit_code, 0, "jobs create stderr: {}", job_create.stderr);
        let job_id = serde_json::from_str::<Value>(&job_create.stdout).unwrap()["job"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let job_get = execute_helper_cli_with_io(
            &["jobs".into(), "get".into(), job_id.clone()],
            &env,
            None,
        );
        assert_eq!(job_get.exit_code, 0, "jobs get stderr: {}", job_get.stderr);

        let job_runs = execute_helper_cli_with_io(
            &["jobs".into(), "runs".into(), job_id.clone()],
            &env,
            None,
        );
        assert_eq!(job_runs.exit_code, 0, "jobs runs stderr: {}", job_runs.stderr);

        let job_upd = execute_helper_cli_with_io(
            &[
                "jobs".into(),
                "update".into(),
                job_id.clone(),
                "--title".into(),
                "Nightly Watch v2".into(),
            ],
            &env,
            None,
        );
        assert_eq!(job_upd.exit_code, 0, "jobs update stderr: {}", job_upd.stderr);

        let job_del = execute_helper_cli_with_io(
            &["jobs".into(), "delete".into(), job_id],
            &env,
            None,
        );
        assert_eq!(job_del.exit_code, 0, "jobs delete stderr: {}", job_del.stderr);

        // 4. mail list / send / read & team mentions / bulletin / inbox / read over UDS
        let mail_list = execute_helper_cli_with_io(&["mail".into(), "list".into()], &env, None);
        assert_eq!(mail_list.exit_code, 0, "mail list stderr: {}", mail_list.stderr);

        let mail_send = execute_helper_cli_with_io(
            &[
                "mail".into(),
                "send".into(),
                "--to".into(),
                mail_grant.route_id.clone(),
                "--subject".into(),
                "Sync".into(),
                "--message".into(),
                "build passed".into(),
            ],
            &env,
            None,
        );
        assert_eq!(mail_send.exit_code, 0, "mail send stderr: {}", mail_send.stderr);
        let mail_mid = serde_json::from_str::<Value>(&mail_send.stdout).unwrap()["message_id"]
            .as_str()
            .unwrap()
            .to_string();

        let mail_read = execute_helper_cli_with_io(
            &["mail".into(), "read".into(), mail_mid.clone()],
            &env,
            None,
        );
        assert_eq!(mail_read.exit_code, 0, "mail read stderr: {}", mail_read.stderr);

        let team_mentions =
            execute_helper_cli_with_io(&["team".into(), "mentions".into()], &env, None);
        assert_eq!(team_mentions.exit_code, 0, "team mentions stderr: {}", team_mentions.stderr);

        let team_bulletin = execute_helper_cli_with_io(
            &["team".into(), "bulletin".into(), "--mention".into(), "1".into()],
            &env,
            None,
        );
        assert_eq!(team_bulletin.exit_code, 0, "team bulletin stderr: {}", team_bulletin.stderr);

        let team_inbox = execute_helper_cli_with_io(
            &["team".into(), "inbox".into(), "--mention".into(), "1".into()],
            &env,
            None,
        );
        assert_eq!(team_inbox.exit_code, 0, "team inbox stderr: {}", team_inbox.stderr);

        let team_read = execute_helper_cli_with_io(
            &[
                "team".into(),
                "read".into(),
                mail_mid,
                "--team".into(),
                "team_alpha".into(),
            ],
            &env,
            None,
        );
        assert_eq!(team_read.exit_code, 0, "team read stderr: {}", team_read.stderr);

        // 5. Auto-discover `helper_socket` directly from mode-0600 authority JSON (no AGENTSDOCK_HELPER_SOCKET env var)
        let json_only_env = HashMap::from([(
            "AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_string(),
            minted.authority_file.to_string_lossy().to_string(),
        )]);
        let auto_sock_out = execute_helper_cli_with_io(
            &["helper".into(), "chats".into(), "list".into()],
            &json_only_env,
            None,
        );
        assert_eq!(
            auto_sock_out.exit_code, 0,
            "auto helper_socket discovery failed: {}",
            auto_sock_out.stderr
        );
        // Verify public `run_helper_cli` entrypoint returns non-zero on invalid usage.
        assert_eq!(run_helper_cli(&["helper".into(), "no-such-group".into()]), 2);

        // 6. emergency raise + emergency status over UDS
        let emg_out = execute_helper_cli_with_io(
            &[
                "emergency".into(),
                "raise".into(),
                "--title".into(),
                "GPU OOM".into(),
                "--message".into(),
                "Training node halted".into(),
            ],
            &env,
            None,
        );
        assert_eq!(emg_out.exit_code, 0, "emergency stderr: {}", emg_out.stderr);
        let emg_json: Value = serde_json::from_str(&emg_out.stdout).unwrap();
        assert_eq!(emg_json["ok"], true);
        assert_eq!(emg_json["unacknowledged_emergency_count"], 1);

        let status_out = execute_helper_cli_with_io(
            &["emergency".into(), "status".into()],
            &env,
            None,
        );
        assert_eq!(status_out.exit_code, 0, "status stderr: {}", status_out.stderr);
        let status_json: Value = serde_json::from_str(&status_out.stdout).unwrap();
        assert_eq!(status_json["ok"], true);

        // 4. Forged/invalid token over UDS MUST be rejected with HTTP 403
        let bad_auth_path = state_dir.join("forged_auth.json");
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&bad_auth_path)
                .unwrap();
            let forged = json!({
                "provider_capability": "cap_forged_invalid_token",
                "source_session_id": sess.id,
                "source_run_id": "run_bad",
                "helper_socket": sock_path.to_string_lossy(),
            });
            f.write_all(&serde_json::to_vec(&forged).unwrap()).unwrap();
        }
        let bad_env = HashMap::from([
            (
                "AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_string(),
                bad_auth_path.to_string_lossy().to_string(),
            ),
            (
                "AGENTSDOCK_HELPER_SOCKET".to_string(),
                sock_path.to_string_lossy().to_string(),
            ),
        ]);
        let bad_out = execute_helper_cli_with_io(
            &["chats".into(), "list".into()],
            &bad_env,
            None,
        );
        assert_ne!(bad_out.exit_code, 0);
        assert!(
            bad_out.stderr.contains("403"),
            "expected 403 rejection, got stderr: {}",
            bad_out.stderr
        );

        // 5. Missing capability header directly over raw UDS MUST also be rejected with 403
        {
            let mut raw = std::os::unix::net::UnixStream::connect(&sock_path).unwrap();
            raw.write_all(
                b"GET /api/agent/cross-chat/routes HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
            let mut resp_str = String::new();
            raw.read_to_string(&mut resp_str).unwrap();
            assert!(
                resp_str.starts_with("HTTP/1.1 403 "),
                "expected HTTP 403 for missing capability header, got: {resp_str}"
            );
        }

        // 6. Graceful shutdown removes helper.sock cleanly
        let _ = shutdown_tx.send(true);
        handle.await.unwrap();
        assert!(!sock_path.exists(), "helper.sock must be removed on shutdown");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tcp_fallback_works_when_helper_socket_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let store = Arc::new(
            ServerStore::open(
                state_dir.join("srv.sqlite3").to_str().unwrap(),
                "TcpFallback".into(),
                "".into(),
            )
            .unwrap(),
        );
        let sess = store
            .create_session(
                Some("sess_tcp_1".into()),
                "TCP Chat".into(),
                Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let registry = Arc::new(AgentAuthorityRegistry::new(
            store.server_identity(),
            &state_dir,
        ));
        let app = router_with_registry(store.clone(), registry.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let mut req =
            MintCapabilityRequest::new(&sess.id, "run_tcp_1", [AgentScope::Publish]);
        req.server_origin = Some(format!("http://{addr}"));
        let (minted, _lease) = registry.mint_leased(req).unwrap();

        let f = state_dir.join("note.txt");
        fs::write(&f, b"tcp fallback ok").unwrap();
        // helper.sock does NOT exist -> client falls back to TCP server_origin automatically.
        let env = HashMap::from([(
            "AGENTSDOCK_PROVIDER_AUTHORITY_FILE".to_string(),
            minted.authority_file.to_string_lossy().to_string(),
        )]);
        let out = execute_helper_cli_with_io(
            &[
                "publish".into(),
                "artifact".into(),
                f.to_string_lossy().to_string(),
            ],
            &env,
            None,
        );
        assert_eq!(out.exit_code, 0, "tcp fallback stderr: {}", out.stderr);
        let v: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(v["ok"], true);
        srv.abort();
    }
}
