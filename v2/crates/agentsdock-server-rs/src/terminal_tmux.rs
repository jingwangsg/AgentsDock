use crate::pty::{is_secret_env_key, PtySession};
use crate::store::ServerStore;
use crate::terminal_mux::{MuxActionArgs, MuxError, NativeTerminalMux};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const TERMINAL_PROTOCOL: &str = "agentsdock-terminal-v1";
const TERMINAL_WINDOW_BYTES: usize = 256 * 1024;
const TMUX_CAPTURE_MAX_LINES: usize = 2000;
const SUBMITTER_KEYWORDS: &[&str] = &[
    "submit", "submitter", "sbatch", "slurm", "osmo", "train", "training",
    "render", "rollout", "eval", "launch", "wandb", "ray", "torchrun",
];

#[cfg(target_os = "macos")]
const O_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW_FLAG: i32 = 0x10000;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const O_NOFOLLOW_FLAG: i32 = 0x20000;

#[derive(Clone)]
struct TerminalAppState {
    store: Arc<ServerStore>,
    mux: Arc<NativeTerminalMux>,
}

pub fn router(store: Arc<ServerStore>) -> Router {
    router_with_mux(store, Arc::new(NativeTerminalMux::new()))
}

pub fn router_with_mux(store: Arc<ServerStore>, mux: Arc<NativeTerminalMux>) -> Router {
    let st = TerminalAppState { store, mux };
    Router::new()
        .route("/api/sessions/:id/terminal/ws", get(session_terminal_ws))
        .route("/api/surfaces/:id/terminal/ws", get(surface_terminal_ws))
        .route("/api/sessions/:id/terminal", get(get_terminal).delete(delete_terminal))
        .route("/api/sessions/:id/terminal/open", post(open_terminal))
        .route("/api/sessions/:id/terminal/input", post(input_terminal))
        .route("/api/sessions/:id/terminal/resize", post(resize_terminal))
        .route("/api/sessions/:id/terminal/windows", get(terminal_windows))
        .route("/api/sessions/:id/terminal/action", post(terminal_action))
        .route("/api/sessions/:id/tmux", get(list_tmux_panes))
        .route("/api/sessions/:id/tmux/capture", get(capture_tmux_pane))
        .route("/api/sessions/:id/processes", get(get_session_processes))
        .route("/api/sessions/:id/processes/log", get(tail_process_log))
        .with_state(st)
}

#[derive(Debug)]
struct TermErr(StatusCode, String);
impl IntoResponse for TermErr {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "detail": self.1 }))).into_response()
    }
}

fn mux_err(e: MuxError) -> TermErr {
    TermErr(e.status_code(), e.message().to_string())
}

fn use_legacy_tmux_backend() -> bool {
    std::env::var("AGENTSDOCK_TERMINAL_BACKEND")
        .map(|v| v.trim().eq_ignore_ascii_case("tmux"))
        .unwrap_or(false)
        && tmux_bin().is_some()
}

fn tmux_bin() -> Option<&'static str> {
    static BIN: OnceLock<Option<String>> = OnceLock::new();
    BIN.get_or_init(|| {
        for cand in ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux", "/usr/bin/tmux", "tmux"] {
            if Command::new(cand).arg("-V").output().map(|o| o.status.success()).unwrap_or(false) {
                return Some(cand.to_string());
            }
        }
        None
    })
    .as_deref()
}

fn sanitize_id(sid: &str) -> String {
    let s: String = sid.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() { "session".into() } else { trimmed.chars().take(64).collect() }
}

fn tmux_socket_name(sid: &str) -> String { format!("agentsdock-{}", sanitize_id(sid)) }
fn tmux_session_name(sid: &str) -> String { format!("zd_{}", sanitize_id(sid)) }

fn run_tmux_on(socket: Option<&str>, args: &[&str]) -> Result<(i32, String, String), TermErr> {
    let bin = tmux_bin().ok_or_else(|| TermErr(StatusCode::SERVICE_UNAVAILABLE, "tmux is unavailable".into()))?;
    let mut cmd = Command::new(bin);
    cmd.arg("-u");
    if let Some(s) = socket { cmd.args(["-L", s]); }
    cmd.args(args);
    for (k, _) in std::env::vars() {
        if is_secret_env_key(&k) { cmd.env_remove(&k); }
    }
    let has_utf8 = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
        std::env::var(k).map(|v| v.to_ascii_lowercase().replace("utf8", "utf-8").contains("utf-8")).unwrap_or(false)
    });
    if !has_utf8 {
        #[cfg(target_os = "macos")] cmd.env("LANG", "en_US.UTF-8");
        #[cfg(not(target_os = "macos"))] cmd.env("LANG", "C.UTF-8");
    }
    let out = cmd.output().map_err(|e| TermErr(StatusCode::INTERNAL_SERVER_ERROR, format!("tmux exec failed: {e}")))?;
    Ok((out.status.code().unwrap_or(1), String::from_utf8_lossy(&out.stdout).to_string(), String::from_utf8_lossy(&out.stderr).to_string()))
}

fn tmux_exists(sid: &str) -> bool {
    if tmux_bin().is_none() { return false; }
    let sock = tmux_socket_name(sid);
    let exact = format!("={}", tmux_session_name(sid));
    run_tmux_on(Some(&sock), &["has-session", "-t", &exact]).map(|(c, _, _)| c == 0).unwrap_or(false)
}

fn ensure_tmux_session(sid: &str, cwd: Option<&str>, cols: u16, rows: u16) -> Result<bool, TermErr> {
    if tmux_exists(sid) { return Ok(false); }
    let sock = tmux_socket_name(sid);
    let name = tmux_session_name(sid);
    let workdir = cwd.filter(|d| !d.trim().is_empty() && Path::new(d).is_dir())
        .map(ToString::to_string)
        .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()));
    let c_str = cols.clamp(20, 400).to_string();
    let r_str = rows.clamp(6, 160).to_string();
    let (code, _, err) = run_tmux_on(Some(&sock), &["new-session", "-d", "-s", &name, "-c", &workdir, "-x", &c_str, "-y", &r_str])?;
    if code != 0 { return Err(TermErr(StatusCode::INTERNAL_SERVER_ERROR, format!("tmux new-session failed: {}", err.trim()))); }
    let target = format!("={name}:");
    let _ = run_tmux_on(Some(&sock), &["set-option", "-t", &target, "mouse", "off"]);
    Ok(true)
}

fn decode_b64url(input: &str) -> Option<String> {
    if input.is_empty() || !input.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') { return None; }
    let (mut out, mut buf, mut bits) = (Vec::new(), 0u32, 0u32);
    for b in input.bytes() {
        let v = match b { b'A'..=b'Z' => b - b'A', b'a'..=b'z' => b - b'a' + 26, b'0'..=b'9' => b - b'0' + 52, b'-' => 62, b'_' => 63, _ => return None };
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 { bits -= 8; out.push(((buf >> bits) & 0xff) as u8); }
    }
    String::from_utf8(out).ok()
}

fn requested_protocols(headers: &HeaderMap) -> Vec<String> {
    headers.get_all("sec-websocket-protocol").iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn unauth_browser_origin_blocked(store: &ServerStore, headers: &HeaderMap) -> bool {
    if store.has_auth_token() { return false; }
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()) else { return false; };
    let low = origin.to_ascii_lowercase();
    !(low == "http://agentsdock.invalid" || low == "https://agentsdock.invalid"
        || low.starts_with("http://127.0.0.1") || low.starts_with("http://localhost") || low.starts_with("http://[::1]"))
}

fn check_http_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), TermErr> {
    if unauth_browser_origin_blocked(store, headers) { return Err(TermErr(StatusCode::FORBIDDEN, "forbidden".into())); }
    if !store.has_auth_token() { return Ok(()); }
    if headers.contains_key("sec-websocket-protocol") { return Err(TermErr(StatusCode::UNAUTHORIZED, "Unauthorized".into())); }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer ")));
    if store.authorize_token(tok) { Ok(()) } else { Err(TermErr(StatusCode::UNAUTHORIZED, "Unauthorized".into())) }
}

fn ws_authorized(store: &ServerStore, headers: &HeaderMap, q_token: Option<&str>) -> bool {
    if unauth_browser_origin_blocked(store, headers) { return false; }
    if !store.has_auth_token() { return true; }
    let hdr_tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer ")))
        .or(q_token);
    if store.authorize_token(hdr_tok) { return true; }
    requested_protocols(headers).iter().any(|p| p.strip_prefix("agentsdock-token.").and_then(decode_b64url).map(|t| store.authorize_token(Some(&t))).unwrap_or(false))
}

async fn send_ws_close_and_drain(socket: &mut WebSocket, code: u16, reason: &str, timeout: Duration) {
    let _ = socket.send(Message::Close(Some(CloseFrame { code, reason: Cow::Owned(reason.to_string()) }))).await;
    let _ = tokio::time::timeout(timeout, async {
        while let Some(msg) = socket.recv().await {
            if matches!(msg, Ok(Message::Close(_)) | Err(_)) { break; }
        }
    }).await;
}

// --- Snapshots & Windows ---

fn build_terminal_snapshot(st: &TerminalAppState, sid: &str, lines: usize, created: bool) -> Result<serde_json::Value, TermErr> {
    if st.store.get_session(sid).ok().flatten().is_none() { return Err(TermErr(StatusCode::NOT_FOUND, "session not found".into())); }
    let line_count = lines.clamp(20, TMUX_CAPTURE_MAX_LINES);
    if !use_legacy_tmux_backend() {
        if st.mux.has_session(sid) {
            return Ok(st.mux.snapshot(sid, line_count, created));
        }
        if let Some(pty) = st.store.get_pty(sid).filter(|p| p.is_alive()) {
            let (cols, rows) = pty.dimensions();
            let text = pty.capture_text(line_count);
            return Ok(serde_json::json!({
                "session_id": sid, "name": tmux_session_name(sid), "exists": true, "created": created,
                "backend": "native_mux",
                "cwd": st.store.get_session(sid).ok().flatten().and_then(|s| s.cwd),
                "command": "shell", "pane_pid": pty.child_pid(), "attached": 1,
                "columns": cols, "rows": rows, "lines": line_count, "text": text, "updated_at": Utc::now().to_rfc3339(),
            }));
        }
        return Ok(st.mux.snapshot(sid, line_count, created));
    }
    let name = tmux_session_name(sid);
    if tmux_exists(sid) {
        let sock = tmux_socket_name(sid);
        let target = format!("={name}:");
        let start_arg = format!("-{line_count}");
        let capture = run_tmux_on(Some(&sock), &["capture-pane", "-t", &target, "-p", "-J", "-S", &start_arg]).map(|(_, o, _)| o).unwrap_or_default();
        let meta = run_tmux_on(Some(&sock), &["display-message", "-p", "-t", &target, "#{pane_current_path}\t#{pane_current_command}\t#{pane_pid}\t#{session_attached}\t#{pane_width}\t#{pane_height}"])
            .ok().filter(|(c, _, _)| *c == 0).map(|(_, o, _)| o).unwrap_or_default();
        let p: Vec<&str> = meta.trim_end_matches('\n').split('\t').collect();
        return Ok(serde_json::json!({
            "session_id": sid, "name": name, "exists": true, "created": created,
            "backend": "tmux",
            "cwd": p.first().copied().filter(|s| !s.is_empty()),
            "command": p.get(1).copied().filter(|s| !s.is_empty()),
            "pane_pid": p.get(2).and_then(|s| s.parse::<u32>().ok()),
            "attached": p.get(3).and_then(|s| s.parse::<u32>().ok()),
            "columns": p.get(4).and_then(|s| s.parse::<u16>().ok()),
            "rows": p.get(5).and_then(|s| s.parse::<u16>().ok()),
            "lines": line_count, "text": capture, "updated_at": Utc::now().to_rfc3339(),
        }));
    }
    if let Some(pty) = st.store.get_pty(sid).filter(|p| p.is_alive()) {
        let (cols, rows) = pty.dimensions();
        let sb = String::from_utf8_lossy(&pty.scrollback_snapshot()).to_string();
        return Ok(serde_json::json!({
            "session_id": sid, "name": name, "exists": true, "created": created,
            "cwd": st.store.get_session(sid).ok().flatten().and_then(|s| s.cwd),
            "command": "shell", "pane_pid": pty.child_pid(), "attached": 1,
            "columns": cols, "rows": rows, "lines": line_count, "text": sb, "updated_at": Utc::now().to_rfc3339(),
        }));
    }
    Ok(serde_json::json!({
        "session_id": sid, "name": name, "exists": false, "created": created,
        "cwd": null, "command": null, "pane_pid": null, "attached": null,
        "columns": null, "rows": null, "lines": line_count, "text": "", "updated_at": Utc::now().to_rfc3339(),
    }))
}

fn build_windows_snapshot(st: &TerminalAppState, sid: &str) -> Result<serde_json::Value, TermErr> {
    if st.store.get_session(sid).ok().flatten().is_none() { return Err(TermErr(StatusCode::NOT_FOUND, "session not found".into())); }
    if !use_legacy_tmux_backend() {
        return Ok(st.mux.list_windows(sid));
    }
    let name = tmux_session_name(sid);
    if tmux_exists(sid) {
        let sock = tmux_socket_name(sid);
        let exact = format!("={name}");
        let target = format!("={name}:");
        let (_, out, _) = run_tmux_on(Some(&sock), &["list-windows", "-t", &exact, "-F", "#{window_id}\t#{window_index}\t#{window_name}\t#{window_active}\t#{window_panes}"])?;
        let windows: Vec<serde_json::Value> = out.lines().filter_map(|line| {
            let p: Vec<&str> = line.split('\t').collect();
            if p.len() < 5 { return None; }
            Some(serde_json::json!({
                "id": p[0], "index": p[1].parse::<u32>().unwrap_or(0),
                "name": if p[2].is_empty() { "shell" } else { p[2] },
                "active": p[3] == "1", "panes": p[4].parse::<u32>().unwrap_or(1),
            }))
        }).collect();
        let active_window = windows.iter().find(|w| w["active"] == true).and_then(|w| w["index"].as_u64());
        let mouse = run_tmux_on(Some(&sock), &["show-options", "-qv", "-t", &target, "mouse"]).map(|(_, o, _)| o.trim() == "on").unwrap_or(false);
        return Ok(serde_json::json!({ "session_id": sid, "name": name, "exists": true, "mouse_enabled": mouse, "active_window": active_window, "backend": "tmux", "windows": windows }));
    }
    if st.store.get_pty(sid).map(|p| p.is_alive()).unwrap_or(false) {
        return Ok(serde_json::json!({
            "session_id": sid, "name": name, "exists": true, "mouse_enabled": false, "active_window": 0, "backend": "pty",
            "windows": [{ "id": "@0", "index": 0, "name": "shell", "active": true, "panes": 1 }],
        }));
    }
    Ok(serde_json::json!({ "session_id": sid, "name": name, "exists": false, "mouse_enabled": false, "active_window": null, "backend": "tmux", "windows": [] }))
}

fn require_active_session(store: &ServerStore, sid: &str) -> Result<agentsdock_proto::Session, TermErr> {
    let s = store.get_session(sid).ok().flatten().ok_or_else(|| TermErr(StatusCode::NOT_FOUND, "session not found".into()))?;
    if s.archived { return Err(TermErr(StatusCode::CONFLICT, "archived chats do not have an active terminal".into())); }
    Ok(s)
}

// --- WebSocket Handler ---

#[derive(Deserialize)]
struct WsQuery {
    #[serde(default = "d120")] columns: u16,
    #[serde(default = "d36")] rows: u16,
    #[serde(default)] cwd: Option<String>,
    #[serde(default)] screen_diff: bool,
    #[serde(default)] flow_control: bool,
    #[serde(default)] passive: bool,
    #[serde(default)] token: Option<String>,
}
fn d120() -> u16 { 120 }
fn d36() -> u16 { 36 }

async fn session_terminal_ws(ws: WebSocketUpgrade, State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<WsQuery>) -> Response {
    terminal_ws_inner(ws, st, h, id, q, false)
}

async fn surface_terminal_ws(ws: WebSocketUpgrade, State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<WsQuery>) -> Response {
    terminal_ws_inner(ws, st, h, id, q, true)
}

fn terminal_ws_inner(ws: WebSocketUpgrade, st: TerminalAppState, headers: HeaderMap, id: String, q: WsQuery, force_surface: bool) -> Response {
    let protos = requested_protocols(&headers);
    let has_proto = protos.iter().any(|p| p == TERMINAL_PROTOCOL);
    let authorized = ws_authorized(&st.store, &headers, q.token.as_deref());
    let ws = if has_proto { ws.protocols([TERMINAL_PROTOCOL]) } else { ws };
    ws.on_upgrade(move |mut socket| async move {
        if !authorized {
            send_ws_close_and_drain(&mut socket, 4401, "Unauthorized", Duration::from_secs(2)).await;
            return;
        }
        if !has_proto {
            send_ws_close_and_drain(&mut socket, 4406, "Subprotocol agentsdock-terminal-v1 required", Duration::from_secs(2)).await;
            return;
        }
        let is_standalone = force_surface || id.starts_with("term_");
        let cwd = if is_standalone {
            let surf = st.store.list_surfaces().ok().and_then(|l| l.into_iter().find(|s| s.id == id && s.kind == "terminal"));
            let Some(surf) = surf else {
                send_ws_close_and_drain(&mut socket, 4404, "Terminal surface not found", Duration::from_secs(2)).await;
                return;
            };
            q.cwd.or(surf.cwd)
        } else {
            let Some(sess) = st.store.get_session(&id).ok().flatten() else {
                send_ws_close_and_drain(&mut socket, 4404, "Session not found", Duration::from_secs(2)).await;
                return;
            };
            if sess.archived {
                send_ws_close_and_drain(&mut socket, 4409, "Archived session", Duration::from_secs(2)).await;
                return;
            }
            q.cwd.or(sess.cwd)
        };

        let cols = q.columns.clamp(20, 400);
        let rows = q.rows.clamp(6, 160);
        let use_tmux = !is_standalone && use_legacy_tmux_backend();
        let (pty, mux_attach) = if is_standalone {
            match st.store.get_or_spawn_pty(&id, cols, rows, cwd.as_deref()) {
                Ok(p) => { if !q.passive { let _ = p.resize(cols, rows); } (p, None) }
                Err(e) => {
                    let _ = socket.send(Message::Text(serde_json::json!({"type": "error", "message": e.to_string()}).to_string())).await;
                    send_ws_close_and_drain(&mut socket, 1011, "shell spawn failed", Duration::from_secs(2)).await;
                    return;
                }
            }
        } else if use_tmux {
            if let Err(e) = ensure_tmux_session(&id, cwd.as_deref(), cols, rows) {
                let _ = socket.send(Message::Text(serde_json::json!({"type": "error", "message": e.1}).to_string())).await;
                send_ws_close_and_drain(&mut socket, 1011, "tmux spawn failed", Duration::from_secs(2)).await;
                return;
            }
            let sock = tmux_socket_name(&id);
            let exact = format!("={}", tmux_session_name(&id));
            match PtySession::spawn_command(&id, tmux_bin().unwrap(), &["-u", "-L", &sock, "attach-session", "-t", &exact], cols, rows, cwd.as_deref()) {
                Ok(p) => (p, None),
                Err(e) => {
                    let _ = socket.send(Message::Text(serde_json::json!({"type": "error", "message": e.to_string()}).to_string())).await;
                    send_ws_close_and_drain(&mut socket, 1011, "pty attach failed", Duration::from_secs(2)).await;
                    return;
                }
            }
        } else {
            if let Err(e) = st.mux.ensure_session(&id, cwd.as_deref(), cols, rows) {
                let _ = socket.send(Message::Text(serde_json::json!({"type": "error", "message": e.message()}).to_string())).await;
                send_ws_close_and_drain(&mut socket, 1011, "native mux spawn failed", Duration::from_secs(2)).await;
                return;
            }
            if !q.passive {
                let _ = st.mux.resize(&id, cols, rows);
            }
            match (st.mux.active_pty(&id), st.mux.subscribe_changes(&id)) {
                (Some(p), Some(rx)) => (p, Some((st.mux.clone(), rx))),
                _ => {
                    send_ws_close_and_drain(&mut socket, 1011, "native mux unavailable", Duration::from_secs(2)).await;
                    return;
                }
            }
        };

        run_terminal_ws_loop(socket, pty, mux_attach, id, cols, rows, q.screen_diff, q.flow_control, use_tmux).await;
    })
}

async fn run_terminal_ws_loop(
    mut socket: WebSocket,
    mut pty: Arc<PtySession>,
    mut mux_attach: Option<(Arc<NativeTerminalMux>, tokio::sync::watch::Receiver<u64>)>,
    id: String,
    cols: u16,
    rows: u16,
    screen_diff: bool,
    flow_control: bool,
    use_tmux: bool,
) {
    let mut raw_rx = pty.subscribe_raw();
    let mut exit_rx = pty.subscribe_exit();
    let replay = pty.scrollback_snapshot();
    let name = if use_tmux || mux_attach.is_some() { tmux_session_name(&id) } else { id.clone() };
    let backend = if use_tmux { "tmux" } else if mux_attach.is_some() { "native_mux" } else { "pty" };
    let ready = serde_json::json!({
        "type": "ready", "session_id": id, "name": name, "backend": backend, "columns": cols, "rows": rows,
        "replay_bytes": if screen_diff { 0 } else { replay.len() }, "screen_diff": screen_diff,
    });
    if socket.send(Message::Text(ready.to_string())).await.is_err() { return; }
    if !screen_diff && !replay.is_empty() && socket.send(Message::Binary(replay)).await.is_err() { return; }

    let mut prev_rows: Vec<String> = Vec::new();
    if screen_diff {
        let init = pty.take_screen_diff_for_client(&mut prev_rows, true);
        if let Ok(txt) = serde_json::to_string(&init) {
            if socket.send(Message::Text(txt)).await.is_err() { return; }
        }
    }
    let mut unacked: usize = 0;
    let mut lagging = false;
    let mut tick = tokio::time::interval(Duration::from_millis(40));

    loop {
        if !pty.is_alive() {
            if let Some((ref mux, _)) = mux_attach {
                if let Some(next_pty) = mux.active_pty(&id).filter(|p| p.is_alive()) {
                    pty = next_pty;
                    raw_rx = pty.subscribe_raw();
                    exit_rx = pty.subscribe_exit();
                    prev_rows.clear();
                    if screen_diff {
                        let init = pty.take_screen_diff_for_client(&mut prev_rows, true);
                        if let Ok(txt) = serde_json::to_string(&init) {
                            if socket.send(Message::Text(txt)).await.is_err() { return; }
                        }
                    } else {
                        let snap = pty.scrollback_snapshot();
                        let _ = socket.send(Message::Text(serde_json::json!({"type": "resync", "replay_bytes": snap.len()}).to_string())).await;
                        if !snap.is_empty() && socket.send(Message::Binary(snap)).await.is_err() { return; }
                    }
                    continue;
                }
            }
            send_ws_close_and_drain(&mut socket, 4410, "Terminal shell exited", Duration::from_secs(2)).await;
            return;
        }
        let paused = flow_control && unacked >= TERMINAL_WINDOW_BYTES;
        tokio::select! {
            changed = async {
                match mux_attach.as_mut() {
                    Some((_, rx)) => rx.changed().await,
                    None => std::future::pending().await,
                }
            } => {
                if changed.is_err() {
                    send_ws_close_and_drain(&mut socket, 4410, "Terminal shell exited", Duration::from_secs(2)).await;
                    return;
                }
                if let Some((ref mux, _)) = mux_attach {
                    match mux.active_pty(&id) {
                        Some(next_pty) if !Arc::ptr_eq(&next_pty, &pty) => {
                            pty = next_pty;
                            raw_rx = pty.subscribe_raw();
                            exit_rx = pty.subscribe_exit();
                            prev_rows.clear();
                            if screen_diff {
                                let init = pty.take_screen_diff_for_client(&mut prev_rows, true);
                                if let Ok(txt) = serde_json::to_string(&init) {
                                    if socket.send(Message::Text(txt)).await.is_err() { return; }
                                }
                            } else {
                                let snap = pty.scrollback_snapshot();
                                let _ = socket.send(Message::Text(serde_json::json!({"type": "resync", "replay_bytes": snap.len()}).to_string())).await;
                                if !snap.is_empty() && socket.send(Message::Binary(snap)).await.is_err() { return; }
                            }
                        }
                        None => {
                            send_ws_close_and_drain(&mut socket, 4410, "Terminal shell exited", Duration::from_secs(2)).await;
                            return;
                        }
                        _ => {}
                    }
                }
            }
            _ = exit_rx.changed() => {
                if *exit_rx.borrow() {
                    if let Some((ref mux, _)) = mux_attach {
                        if let Some(next_pty) = mux.active_pty(&id).filter(|p| p.is_alive()) {
                            pty = next_pty;
                            raw_rx = pty.subscribe_raw();
                            exit_rx = pty.subscribe_exit();
                            prev_rows.clear();
                            continue;
                        }
                    }
                    send_ws_close_and_drain(&mut socket, 4410, "Terminal shell exited", Duration::from_secs(2)).await;
                    return;
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => { let _ = pty.write_input(&b); }
                    Some(Ok(Message::Ping(p))) => { if socket.send(Message::Pong(p)).await.is_err() { break; } }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            match v.get("type").and_then(|t| t.as_str()) {
                                Some("resize") => {
                                    let c = v.get("columns").and_then(|x| x.as_u64()).unwrap_or(cols as u64) as u16;
                                    let r = v.get("rows").and_then(|x| x.as_u64()).unwrap_or(rows as u64) as u16;
                                    if let Some((ref mux, _)) = mux_attach {
                                        let _ = mux.resize(&id, c, r);
                                    } else {
                                        let _ = pty.resize(c, r);
                                    }
                                }
                                Some("input") => { if let Some(d) = v.get("data").and_then(|x| x.as_str()) { let _ = pty.write_input(d.as_bytes()); } }
                                Some("ack") => {
                                    if let Some(n) = v.get("bytes").and_then(|x| x.as_u64()).map(|x| x as usize) {
                                        if n > 0 && n <= unacked {
                                            unacked -= n;
                                            if lagging && unacked == 0 {
                                                lagging = false;
                                                let snap = pty.scrollback_snapshot();
                                                let _ = socket.send(Message::Text(serde_json::json!({"type": "resync", "replay_bytes": snap.len()}).to_string())).await;
                                                if !snap.is_empty() { let _ = socket.send(Message::Binary(snap)).await; }
                                            }
                                        }
                                    }
                                }
                                Some("scroll") if use_tmux => {
                                    let delta = v.get("delta").and_then(|x| x.as_i64()).unwrap_or(0);
                                    if delta != 0 {
                                        let sock = tmux_socket_name(&id);
                                        let tgt = format!("={}:", tmux_session_name(&id));
                                        let amt = delta.unsigned_abs().clamp(1, 80).to_string();
                                        if delta < 0 {
                                            let _ = run_tmux_on(Some(&sock), &["copy-mode", "-e", "-t", &tgt]);
                                            let _ = run_tmux_on(Some(&sock), &["send-keys", "-X", "-N", &amt, "-t", &tgt, "scroll-up"]);
                                        } else {
                                            let _ = run_tmux_on(Some(&sock), &["send-keys", "-X", "-N", &amt, "-t", &tgt, "scroll-down"]);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
            out = raw_rx.recv(), if !screen_diff && !paused => {
                match out {
                    Ok(bytes) => {
                        if flow_control { unacked += bytes.len(); }
                        if socket.send(Message::Binary(bytes)).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if flow_control { lagging = true; continue; }
                        let snap = pty.scrollback_snapshot();
                        let _ = socket.send(Message::Text(serde_json::json!({"type": "resync", "replay_bytes": snap.len()}).to_string())).await;
                        if !snap.is_empty() && socket.send(Message::Binary(snap)).await.is_err() { break; }
                    }
                    Err(_) => {
                        send_ws_close_and_drain(&mut socket, 4410, "Terminal shell exited", Duration::from_secs(2)).await;
                        return;
                    }
                }
            }
            _ = tick.tick(), if screen_diff => {
                let diff = pty.take_screen_diff_for_client(&mut prev_rows, false);
                if !diff.changed_rows.is_empty() {
                    if let Ok(txt) = serde_json::to_string(&diff) {
                        if socket.send(Message::Text(txt)).await.is_err() { break; }
                    }
                }
            }
        }
    }
}

// --- REST Terminal Handlers ---

#[derive(Deserialize)] struct LinesQ { #[serde(default = "d240")] lines: usize }
fn d240() -> usize { 240 }
#[derive(Deserialize)] struct OpenBody { #[serde(default)] cwd: Option<String> }
#[derive(Deserialize)] struct InputBody { #[serde(default)] text: Option<String>, #[serde(default = "dtrue")] enter: bool, #[serde(default)] key: Option<String> }
fn dtrue() -> bool { true }
#[derive(Deserialize)] struct ResizeBody { columns: u16, rows: u16 }
#[derive(Deserialize)]
struct ActionBody {
    action: String,
    #[serde(default)] target: Option<String>,
    #[serde(default)] name: Option<String>,
    #[serde(default)] keys: Option<String>,
    #[serde(default)] text: Option<String>,
    #[serde(default)] enter: Option<bool>,
}

async fn get_terminal(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<LinesQ>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    Ok(Json(build_terminal_snapshot(&st, &id, q.lines, false)?))
}

async fn open_terminal(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Json(b): Json<OpenBody>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    let sess = require_active_session(&st.store, &id)?;
    let cwd = b.cwd.or(sess.cwd);
    let created = if use_legacy_tmux_backend() {
        ensure_tmux_session(&id, cwd.as_deref(), 120, 36)?
    } else {
        st.mux.ensure_session(&id, cwd.as_deref(), 120, 36).map_err(mux_err)?
    };
    Ok(Json(build_terminal_snapshot(&st, &id, 240, created)?))
}

async fn input_terminal(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Json(b): Json<InputBody>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    require_active_session(&st.store, &id)?;
    if use_legacy_tmux_backend() && tmux_exists(&id) {
        let sock = tmux_socket_name(&id);
        let tgt = format!("={}:", tmux_session_name(&id));
        if let Some(k) = b.key.as_deref().filter(|k| !k.is_empty()) { let _ = run_tmux_on(Some(&sock), &["send-keys", "-t", &tgt, "--", k])?; }
        if let Some(t) = b.text.as_deref().filter(|t| !t.is_empty()) { let _ = run_tmux_on(Some(&sock), &["send-keys", "-t", &tgt, "-l", "--", t])?; }
        if b.enter { let _ = run_tmux_on(Some(&sock), &["send-keys", "-t", &tgt, "Enter"])?; }
    } else if !use_legacy_tmux_backend() && st.mux.has_session(&id) {
        st.mux.write_input(&id, b.text.as_deref(), b.key.as_deref(), b.enter).map_err(mux_err)?;
    } else if let Some(pty) = st.store.get_pty(&id).filter(|p| p.is_alive()) {
        if let Some(t) = b.text.as_deref() { let _ = pty.write_input(t.as_bytes()); }
        if b.enter { let _ = pty.write_input(b"\r"); }
    } else {
        return Err(TermErr(StatusCode::CONFLICT, "terminal session ended; reopen it to continue".into()));
    }
    Ok(Json(build_terminal_snapshot(&st, &id, 240, false)?))
}

async fn resize_terminal(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Json(b): Json<ResizeBody>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    require_active_session(&st.store, &id)?;
    let (cols, rows) = (b.columns.clamp(20, 400), b.rows.clamp(6, 160));
    if use_legacy_tmux_backend() && tmux_exists(&id) {
        let sock = tmux_socket_name(&id);
        let tgt = format!("={}:", tmux_session_name(&id));
        let (cs, rs) = (cols.to_string(), rows.to_string());
        let _ = run_tmux_on(Some(&sock), &["resize-window", "-t", &tgt, "-x", &cs, "-y", &rs]);
    } else if !use_legacy_tmux_backend() && st.mux.has_session(&id) {
        st.mux.resize(&id, cols, rows).map_err(mux_err)?;
    } else if let Some(pty) = st.store.get_pty(&id).filter(|p| p.is_alive()) {
        let _ = pty.resize(cols, rows);
    } else {
        return Err(TermErr(StatusCode::CONFLICT, "terminal session ended; reopen it to continue".into()));
    }
    Ok(Json(build_terminal_snapshot(&st, &id, rows as usize, false)?))
}

async fn delete_terminal(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    if st.store.get_session(&id).ok().flatten().is_none() { return Err(TermErr(StatusCode::NOT_FOUND, "session not found".into())); }
    let name = tmux_session_name(&id);
    let mut killed = false;
    if st.mux.kill_session(&id) {
        killed = true;
    }
    if use_legacy_tmux_backend() && tmux_exists(&id) {
        let sock = tmux_socket_name(&id);
        let _ = run_tmux_on(Some(&sock), &["kill-server"]);
        killed = true;
    }
    if st.store.get_pty(&id).is_some() { st.store.close_pty(&id); killed = true; }
    Ok(Json(serde_json::json!({ "session_id": id, "name": name, "exists": false, "killed": killed, "text": "", "updated_at": Utc::now().to_rfc3339() })))
}

async fn terminal_windows(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    Ok(Json(build_windows_snapshot(&st, &id)?))
}

async fn terminal_action(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Json(b): Json<ActionBody>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    let sess = require_active_session(&st.store, &id)?;
    if !use_legacy_tmux_backend() {
        let res = st
            .mux
            .action(
                &id,
                &b.action,
                MuxActionArgs {
                    target: b.target,
                    name: b.name,
                    keys: b.keys,
                    text: b.text,
                    enter: b.enter.unwrap_or(false),
                    cwd: sess.cwd,
                },
            )
            .map_err(mux_err)?;
        return Ok(Json(res));
    }
    if !tmux_exists(&id) { return Err(TermErr(StatusCode::CONFLICT, "terminal session ended; reopen it to continue".into())); }
    let sock = tmux_socket_name(&id);
    let name = tmux_session_name(&id);
    let tgt = format!("={name}:");
    let cwd = run_tmux_on(Some(&sock), &["display-message", "-p", "-t", &tgt, "#{pane_current_path}"])
        .ok().map(|(_, o, _)| o.trim().to_string()).filter(|p| !p.is_empty() && Path::new(p).is_dir())
        .or(sess.cwd).filter(|p| Path::new(p).is_dir()).unwrap_or_else(|| "/tmp".into());
    let act = b.action.trim().to_ascii_lowercase().replace('_', "-");
    let raw_target = b.target.as_deref().map(str::trim).unwrap_or("");
    let win_tgt = |t: &str| -> Result<String, TermErr> {
        if t.is_empty() || (!t.chars().all(|c| c.is_ascii_digit()) && !(t.starts_with('@') && t[1..].chars().all(|c| c.is_ascii_digit()))) {
            return Err(TermErr(StatusCode::BAD_REQUEST, "invalid tmux window".into()));
        }
        Ok(if t.starts_with('@') { t.to_string() } else { format!("={name}:{t}") })
    };
    match act.as_str() {
        "new-window" => { let _ = run_tmux_on(Some(&sock), &["new-window", "-t", &tgt, "-c", &cwd])?; }
        "split-right" | "split-horizontal" => { let _ = run_tmux_on(Some(&sock), &["split-window", "-h", "-t", &tgt, "-c", &cwd])?; }
        "split-down" | "split-vertical" => { let _ = run_tmux_on(Some(&sock), &["split-window", "-v", "-t", &tgt, "-c", &cwd])?; }
        "next-window" => { let _ = run_tmux_on(Some(&sock), &["next-window", "-t", &tgt])?; }
        "previous-window" | "prev-window" => { let _ = run_tmux_on(Some(&sock), &["previous-window", "-t", &tgt])?; }
        "select-window" => { let wt = win_tgt(raw_target)?; let _ = run_tmux_on(Some(&sock), &["select-window", "-t", &wt])?; }
        "rename-window" => {
            let new_name = b.name.as_deref().or(b.target.as_deref()).map(str::trim).filter(|n| !n.is_empty() && n.len() <= 64 && !n.contains('\0'))
                .ok_or_else(|| TermErr(StatusCode::BAD_REQUEST, "window name is required".into()))?;
            let _ = run_tmux_on(Some(&sock), &["rename-window", "-t", &tgt, "--", new_name])?;
        }
        "kill-window" | "close-window" => {
            let snap = build_windows_snapshot(&st, &id)?;
            let wins = snap["windows"].as_array().cloned().unwrap_or_default();
            if wins.len() <= 1 { return Err(TermErr(StatusCode::CONFLICT, "This is the final window. Kill the terminal session instead.".into())); }
            let wt = if raw_target.is_empty() { tgt.clone() } else { win_tgt(raw_target)? };
            let _ = run_tmux_on(Some(&sock), &["kill-window", "-t", &wt])?;
        }
        "select-pane" => {
            if !(raw_target.starts_with('%') && raw_target.len() > 1 && raw_target[1..].chars().all(|c| c.is_ascii_digit())) {
                return Err(TermErr(StatusCode::BAD_REQUEST, "invalid tmux pane".into()));
            }
            let _ = run_tmux_on(Some(&sock), &["select-pane", "-t", raw_target])?;
        }
        "kill-pane" | "close-pane" => {
            let (_, out, _) = run_tmux_on(Some(&sock), &["list-panes", "-t", &tgt, "-F", "#{pane_id}"])?;
            if out.lines().count() <= 1 { return Err(TermErr(StatusCode::CONFLICT, "This is the last pane. Kill the terminal session instead.".into())); }
            let _ = run_tmux_on(Some(&sock), &["kill-pane", "-t", &tgt])?;
        }
        "toggle-mouse" => {
            let cur = run_tmux_on(Some(&sock), &["show-options", "-qv", "-t", &tgt, "mouse"]).map(|(_, o, _)| o.trim() == "on").unwrap_or(false);
            let _ = run_tmux_on(Some(&sock), &["set-option", "-t", &tgt, "mouse", if cur { "off" } else { "on" }])?;
        }
        _ => return Err(TermErr(StatusCode::BAD_REQUEST, "unsupported terminal action".into())),
    }
    Ok(Json(build_windows_snapshot(&st, &id)?))
}

// --- Tmux Pane Discovery & Processes ---

#[derive(Clone)]
struct PsRow { pid: u32, ppid: u32, pgid: u32, cpu: f64, comm: String, args: String }

fn ps_rows() -> Vec<PsRow> {
    let Ok(out) = Command::new("ps").args(["-eo", "pid=,ppid=,pgid=,pcpu=,comm=,args="]).output() else { return Vec::new(); };
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| {
        let mut it = line.split_whitespace();
        let pid = it.next()?.parse().ok()?;
        let ppid = it.next()?.parse().ok()?;
        let pgid = it.next()?.parse().ok()?;
        let cpu = it.next()?.parse().unwrap_or(0.0);
        let comm = it.next()?.to_string();
        let args = it.collect::<Vec<_>>().join(" ");
        Some(PsRow { pid, ppid, pgid, cpu, comm, args })
    }).collect()
}

fn log_hints_from_args(args: &str, cwd: Option<&str>) -> Vec<serde_json::Value> {
    let mut hints = Vec::new();
    let mut seen = HashSet::new();
    for tok in args.split_whitespace() {
        let clean = tok.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
        if !(clean.ends_with(".log") || clean.ends_with(".out") || clean.ends_with(".err") || clean.ends_with(".jsonl")) { continue; }
        let p = if Path::new(clean).is_absolute() { PathBuf::from(clean) }
            else if let Some(base) = cwd { Path::new(base).join(clean) } else { continue };
        if let Ok(canon) = fs::canonicalize(&p) {
            if canon.is_file() && seen.insert(canon.clone()) {
                hints.push(serde_json::json!({ "path": canon.to_string_lossy(), "source": "command" }));
            }
        }
    }
    hints
}

fn descendant_procs(root_pid: u32, rows: &[PsRow], cwd: Option<&str>) -> Vec<serde_json::Value> {
    let by_pid: HashMap<u32, &PsRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let mut sel = HashSet::new();
    if by_pid.contains_key(&root_pid) { sel.insert(root_pid); }
    let mut changed = true;
    while changed {
        changed = false;
        for r in rows {
            if !sel.contains(&r.pid) && sel.contains(&r.ppid) { sel.insert(r.pid); changed = true; }
        }
    }
    let mut pids: Vec<u32> = sel.into_iter().collect();
    pids.sort_unstable();
    pids.into_iter().take(12).filter_map(|pid| by_pid.get(&pid)).map(|r| {
        serde_json::json!({
            "pid": r.pid, "ppid": r.ppid, "pgid": r.pgid, "cpu_percent": r.cpu,
            "command": r.comm, "args": r.args, "cwd": cwd, "depth": if r.pid == root_pid { 0 } else { 1 },
            "log_hints": log_hints_from_args(&r.args, cwd),
        })
    }).collect()
}

fn collect_tmux_panes(st: &TerminalAppState, sid: &str, include_all: bool) -> Result<serde_json::Value, TermErr> {
    let sess = st.store.get_session(sid).ok().flatten().ok_or_else(|| TermErr(StatusCode::NOT_FOUND, "session not found".into()))?;
    let owned = tmux_session_name(sid);
    let sock = tmux_socket_name(sid);
    let rows = ps_rows();
    let chat_cwd = sess.cwd.as_deref().map(str::trim).filter(|s| s.len() > 4);
    let mut panes = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1. Native in-process mux panes come FIRST (source: "native_mux").
    let native_panes = st.mux.list_panes(sid);
    let native_count = native_panes.len();
    for np in native_panes {
        let key = format!("native:{}:{}", np.session_name, np.pane_id);
        if !seen_ids.insert(key) { continue; }
        let pane_cwd = (!np.cwd.is_empty()).then_some(np.cwd.as_str());
        let procs = np.pane_pid.map(|pid| descendant_procs(pid, &rows, pane_cwd)).unwrap_or_default();
        let search = format!("{}\n{}\n{}\n{}", np.session_name, np.window_name, np.title, np.cwd).to_lowercase();
        let mut matches = vec!["native_mux", "chat tmux"];
        if let (Some(cc), Some(pc)) = (chat_cwd, pane_cwd) {
            if pc == cc || pc.starts_with(&format!("{cc}/")) { matches.push("chat cwd"); }
        }
        if SUBMITTER_KEYWORDS.iter().any(|kw| search.contains(kw)) { matches.push("submitter"); }
        if procs.iter().any(|pr| pr["cpu_percent"].as_f64().unwrap_or(0.0) > 2.0) { matches.push("active"); }
        panes.push(serde_json::json!({
            "session_name": np.session_name, "window_index": np.window_index, "window_name": np.window_name,
            "pane_index": np.pane_index, "pane_id": np.pane_id, "pane_pid": np.pane_pid,
            "command": np.title, "cwd": pane_cwd, "active": np.active,
            "attached": 1, "title": np.title, "columns": np.cols, "rows": np.rows, "alive": np.alive,
            "source": "native_mux",
            "matches": matches, "display": if np.title.is_empty() { np.session_name } else { np.title }, "processes": procs,
        }));
    }

    // 2. Merge external tmux panes cleanly if tmux binary is installed on the host.
    let fmt = "#{session_name}\t#{window_index}\t#{window_name}\t#{pane_index}\t#{pane_id}\t#{pane_pid}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_active}\t#{session_attached}\t#{pane_title}";
    let mut raw_lines = Vec::new();
    if tmux_bin().is_some() {
        for s in [Some(sock.as_str()), None] {
            if let Ok((0, out, _)) = run_tmux_on(s, &["list-panes", "-a", "-F", fmt]) {
                for l in out.lines().filter(|l| !l.trim().is_empty()) { raw_lines.push((s.is_some(), l.to_string())); }
            }
        }
    }
    let total_panes = native_count + raw_lines.len();
    for (is_isolated, line) in raw_lines {
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 10 { continue; }
        let key = format!("tmux:{}:{}", p[0], p[4]);
        if !seen_ids.insert(key) { continue; }
        let pane_pid = p[5].parse::<u32>().ok();
        let pane_cwd = if p[7].is_empty() { None } else { Some(p[7]) };
        let procs = pane_pid.map(|pid| descendant_procs(pid, &rows, pane_cwd)).unwrap_or_default();
        let search = format!("{}\n{}\n{}\n{}", p[0], p[2], p[6], p[7]).to_lowercase();
        let mut matches = Vec::new();
        if is_isolated || p[0] == owned { matches.push("chat tmux"); }
        if let (Some(cc), Some(pc)) = (chat_cwd, pane_cwd) { if pc == cc || pc.starts_with(&format!("{cc}/")) { matches.push("chat cwd"); } }
        if SUBMITTER_KEYWORDS.iter().any(|kw| search.contains(kw)) { matches.push("submitter"); }
        if procs.iter().any(|pr| pr["cpu_percent"].as_f64().unwrap_or(0.0) > 2.0) { matches.push("active"); }
        if !include_all && !matches.contains(&"chat tmux") && !matches.contains(&"chat cwd") { continue; }
        panes.push(serde_json::json!({
            "session_name": p[0], "window_index": p[1].parse::<u32>().ok(), "window_name": p[2],
            "pane_index": p[3].parse::<u32>().ok(), "pane_id": p[4], "pane_pid": pane_pid,
            "command": p[6], "cwd": pane_cwd, "active": p[8] == "1",
            "attached": p[9].parse::<u32>().ok(), "title": p.get(10).copied().unwrap_or(""),
            "source": "tmux",
            "matches": matches, "display": if p[6].is_empty() { p[0] } else { p[6] }, "processes": procs,
        }));
    }
    Ok(serde_json::json!({ "session_id": sid, "panes": panes, "total_panes": total_panes, "filtered": !include_all, "generated_at": Utc::now().to_rfc3339() }))
}

#[derive(Deserialize)] struct TmuxQ { #[serde(default)] include_all: bool }
#[derive(Deserialize)] struct CaptureQ { pane_id: String, #[serde(default = "d500")] lines: usize }
fn d500() -> usize { 500 }

async fn list_tmux_panes(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<TmuxQ>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    Ok(Json(collect_tmux_panes(&st, &id, q.include_all)?))
}

fn is_valid_pane_id(pane_id: &str) -> bool {
    pane_id.starts_with('%') && pane_id.len() > 1 && pane_id[1..].bytes().all(|b| b.is_ascii_digit())
}

async fn capture_tmux_pane(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<CaptureQ>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    if st.store.get_session(&id).ok().flatten().is_none() { return Err(TermErr(StatusCode::NOT_FOUND, "session not found".into())); }
    let clean = q.pane_id.trim();
    if !is_valid_pane_id(clean) { return Err(TermErr(StatusCode::BAD_REQUEST, "pane_id must match ^%\\d+$".into())); }
    let lines = q.lines.clamp(20, TMUX_CAPTURE_MAX_LINES);
    if let Ok(native_cap) = st.mux.capture_pane(&id, clean, lines) {
        return Ok(Json(native_cap));
    }
    if tmux_bin().is_some() {
        let sock = tmux_socket_name(&id);
        let start_arg = format!("-{lines}");
        for target_sock in [Some(sock.as_str()), None] {
            if let Ok((0, ids, _)) = run_tmux_on(target_sock, &["list-panes", "-a", "-F", "#{pane_id}"]) {
                if ids.lines().any(|l| l.trim() == clean) {
                    let (code, text, err) = run_tmux_on(target_sock, &["capture-pane", "-t", clean, "-p", "-J", "-S", &start_arg])?;
                    if code != 0 { return Err(TermErr(StatusCode::INTERNAL_SERVER_ERROR, err.trim().to_string())); }
                    return Ok(Json(serde_json::json!({ "session_id": id, "pane_id": clean, "source": "tmux", "lines": lines, "text": text, "output": text, "generated_at": Utc::now().to_rfc3339() })));
                }
            }
        }
    }
    Err(TermErr(StatusCode::NOT_FOUND, "tmux pane not found".into()))
}

fn collect_session_processes(st: &TerminalAppState, sid: &str) -> Result<serde_json::Value, TermErr> {
    let sess = st.store.get_session(sid).ok().flatten().ok_or_else(|| TermErr(StatusCode::NOT_FOUND, "session not found".into()))?;
    let rows = ps_rows();
    let mut root_pids = st.mux.all_pane_pids(sid);
    if let Some(pid) = st.store.get_pty(sid).and_then(|p| p.child_pid()) { root_pids.push(pid); }
    if use_legacy_tmux_backend() && tmux_exists(sid) {
        let sock = tmux_socket_name(sid);
        let exact = format!("={}", tmux_session_name(sid));
        if let Ok((0, out, _)) = run_tmux_on(Some(&sock), &["list-panes", "-s", "-t", &exact, "-F", "#{pane_pid}"]) {
            for l in out.lines() { if let Ok(p) = l.trim().parse::<u32>() { root_pids.push(p); } }
        }
    }
    let cwd = sess.cwd.as_deref();
    let mut procs = Vec::new();
    let mut seen = HashSet::new();
    for rpid in root_pids {
        for p in descendant_procs(rpid, &rows, cwd) {
            if let Some(pid) = p["pid"].as_u64() { if seen.insert(pid) { procs.push(p); } }
        }
    }
    Ok(serde_json::json!({ "session_id": sid, "active": !procs.is_empty(), "processes": procs, "generated_at": Utc::now().to_rfc3339() }))
}

async fn get_session_processes(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    Ok(Json(collect_session_processes(&st, &id)?))
}

#[derive(Deserialize)] struct LogQ { path: String, #[serde(default = "d200")] lines: usize }
fn d200() -> usize { 200 }

async fn tail_process_log(State(st): State<TerminalAppState>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<LogQ>) -> Result<Json<serde_json::Value>, TermErr> {
    check_http_auth(&st.store, &h)?;
    let snap = collect_session_processes(&st, &id)?;
    let mut allowed = HashSet::new();
    for proc in snap["processes"].as_array().into_iter().flatten() {
        for hint in proc["log_hints"].as_array().into_iter().flatten() {
            if let Some(p) = hint["path"].as_str() { if let Ok(c) = fs::canonicalize(p) { allowed.insert(c); } }
        }
    }
    let target = fs::canonicalize(q.path.trim()).map_err(|_| TermErr(StatusCode::FORBIDDEN, "log path is not attached to the live process".into()))?;
    if !allowed.contains(&target) { return Err(TermErr(StatusCode::FORBIDDEN, "log path is not attached to the live process".into())); }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)] opts.custom_flags(O_NOFOLLOW_FLAG);
    let mut f = opts.open(&target).map_err(|_| TermErr(StatusCode::NOT_FOUND, "log file not found".into()))?;
    let size = f.metadata().map_err(|_| TermErr(StatusCode::NOT_FOUND, "log file not found".into()))?.len();
    let max_bytes: u64 = 512 * 1024;
    if size > max_bytes { let _ = f.seek(SeekFrom::Start(size - max_bytes)); }
    let mut buf = Vec::new();
    let _ = std::io::Read::take(f, max_bytes).read_to_end(&mut buf);
    let line_count = q.lines.clamp(1, 1000);
    let text_all = String::from_utf8_lossy(&buf);
    let all_lines: Vec<&str> = text_all.lines().collect();
    let start = all_lines.len().saturating_sub(line_count);
    let text = all_lines[start..].join("\n");
    Ok(Json(serde_json::json!({ "path": target.to_string_lossy(), "size": size, "truncated": size > max_bytes, "lines": line_count, "text": text, "generated_at": Utc::now().to_rfc3339() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_id_validation_and_secret_scrubbing() {
        assert!(is_valid_pane_id("%0"));
        assert!(is_valid_pane_id("%42"));
        assert!(!is_valid_pane_id("-t"));
        assert!(!is_valid_pane_id("%1;rm"));
        assert!(!is_valid_pane_id("0"));
        assert!(is_secret_env_key("AGENTSDOCK_TOKEN"));
        assert!(is_secret_env_key("ZENITHDOCK_SECRET"));
        assert!(is_secret_env_key("CLAUDECODE_SESSION"));
        assert!(!is_secret_env_key("PATH"));
    }

    #[tokio::test]
    async fn terminal_rest_tmux_windows_actions_capture_and_processes() {
        let state = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "tok-term".into()).unwrap());
        let sess = store.create_session(None, "Term".into(), agentsdock_proto::Backend::Claude, None, Some(ws.path().to_string_lossy().into()), None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, cli, auth) = (format!("http://{addr}"), reqwest::Client::new(), ("X-AgentsDock-Token", "tok-term"));
        let sid = &sess.id;

        // Unknown session -> 404 on resize/delete/tmux/processes
        assert_eq!(cli.post(format!("{base}/api/sessions/nope/terminal/resize")).header(auth.0, auth.1).json(&serde_json::json!({"columns": 80, "rows": 24})).send().await.unwrap().status(), 404);
        assert_eq!(cli.delete(format!("{base}/api/sessions/nope/terminal")).header(auth.0, auth.1).send().await.unwrap().status(), 404);
        assert_eq!(cli.get(format!("{base}/api/sessions/{sid}/tmux/capture?pane_id=-bad")).header(auth.0, auth.1).send().await.unwrap().status(), 400);

        // Open terminal, query live windows, run native mux actions (new_window, toggle_mouse, rename_window, close_window), resize, delete
        let opened: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/open")).header(auth.0, auth.1).json(&serde_json::json!({})).send().await.unwrap().json().await.unwrap();
        assert_eq!(opened["exists"], true);
        assert_eq!(opened["backend"], "native_mux");
        let resized: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/resize")).header(auth.0, auth.1).json(&serde_json::json!({"columns": 100, "rows": 30})).send().await.unwrap().json().await.unwrap();
        assert_eq!(resized["session_id"], sid.as_str());
        assert_eq!(resized["exists"], true);

        let w1: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/action")).header(auth.0, auth.1).json(&serde_json::json!({"action": "new_window"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(w1["backend"], "native_mux");
        assert_eq!(w1["windows"].as_array().unwrap().len(), 2);
        let w2: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/action")).header(auth.0, auth.1).json(&serde_json::json!({"action": "toggle_mouse"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(w2["mouse_enabled"], true);
        let w3: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/action")).header(auth.0, auth.1).json(&serde_json::json!({"action": "rename_window", "name": "work"})).send().await.unwrap().json().await.unwrap();
        assert!(w3["windows"].as_array().unwrap().iter().any(|w| w["name"] == "work"));
        let w4: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/terminal/action")).header(auth.0, auth.1).json(&serde_json::json!({"action": "close_window"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(w4["windows"].as_array().unwrap().len(), 1);
        let panes: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/tmux")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(panes["panes"][0]["source"], "native_mux");
        let pid = panes["panes"][0]["pane_id"].as_str().unwrap();
        let cap: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/tmux/capture?pane_id={pid}&lines=50")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(cap["pane_id"], pid);
        assert_eq!(cap["source"], "native_mux");

        let procs: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/processes")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(procs["session_id"], sid.as_str());
        assert_eq!(cli.get(format!("{base}/api/sessions/{sid}/processes/log?path=/etc/hosts")).header(auth.0, auth.1).send().await.unwrap().status(), 403);

        let del: serde_json::Value = cli.delete(format!("{base}/api/sessions/{sid}/terminal")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(del["exists"], false);
        assert_eq!(del["killed"], true);
    }

    #[tokio::test]
    async fn pty_multi_attach_screen_diff_and_exit_notification() {
        let pty = PtySession::spawn_command("test_exit", "/bin/sh", &["-c", "printf 'hello_pty\\r\\n'; exit 0"], 80, 10, None).unwrap();
        let mut exit_rx = pty.subscribe_exit();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while !*exit_rx.borrow() { if exit_rx.changed().await.is_err() { break; } }
        }).await;
        assert!(!pty.is_alive());
        let mut a = Vec::new();
        let mut b = Vec::new();
        let da = pty.take_screen_diff_for_client(&mut a, false);
        let db = pty.take_screen_diff_for_client(&mut b, false);
        assert!(da.changed_rows.iter().any(|r| r.text.contains("hello_pty")));
        assert!(db.changed_rows.iter().any(|r| r.text.contains("hello_pty")));
        assert!(pty.take_screen_diff_for_client(&mut a, false).changed_rows.is_empty());
    }

    #[tokio::test]
    async fn terminal_ws_close_codes_ping_pong_and_4410_shell_exit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let state = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "tok-ws".into()).unwrap());
        let arch = store.create_session(None, "Arch".into(), agentsdock_proto::Backend::Claude, None, None, None, None).unwrap();
        store.patch_session(&arch.id, &serde_json::json!({"archived": true})).unwrap();
        let surf = agentsdock_proto::Surface {
            id: "term_test1234".into(), kind: "terminal".into(), name: Some("Shell".into()),
            folder: "General".into(), cwd: Some("/tmp".into()), url: None, page_title: None,
            created_at: Utc::now().to_rfc3339(), updated_at: Utc::now().to_rfc3339(),
        };
        store.upsert_surface(&surf).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

        async fn ws_open(addr: std::net::SocketAddr, path: &str, proto: Option<&str>) -> tokio::net::TcpStream {
            let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n");
            if let Some(p) = proto { req.push_str(&format!("Sec-WebSocket-Protocol: {p}\r\n")); }
            req.push_str("\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let (mut hdr, mut b) = (Vec::new(), [0u8; 1]);
            while !hdr.ends_with(b"\r\n\r\n") { s.read_exact(&mut b).await.unwrap(); hdr.push(b[0]); }
            s
        }
        async fn read_f(s: &mut tokio::net::TcpStream) -> (u8, Vec<u8>) {
            let mut h = [0u8; 2];
            s.read_exact(&mut h).await.unwrap();
            let op = h[0] & 0x0f;
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 { let mut b = [0u8; 2]; s.read_exact(&mut b).await.unwrap(); len = u16::from_be_bytes(b) as usize; }
            let mut pl = vec![0u8; len];
            s.read_exact(&mut pl).await.unwrap();
            (op, pl)
        }
        async fn send_f(s: &mut tokio::net::TcpStream, op: u8, data: &[u8]) {
            let mask = [1u8, 2, 3, 4];
            let mut out = vec![0x80 | op, 0x80 | (data.len() as u8)];
            out.extend_from_slice(&mask);
            for (i, &b) in data.iter().enumerate() { out.push(b ^ mask[i % 4]); }
            s.write_all(&out).await.unwrap();
        }

        // 4401 unauthorized, 4406 missing subprotocol, 4404 unknown, 4409 archived
        for (path, proto, code) in [
            (format!("/api/sessions/{}/terminal/ws", arch.id), Some(TERMINAL_PROTOCOL), 4401u16),
            (format!("/api/sessions/{}/terminal/ws?token=tok-ws", arch.id), None, 4406),
            ("/api/sessions/nope/terminal/ws?token=tok-ws".into(), Some(TERMINAL_PROTOCOL), 4404),
            (format!("/api/sessions/{}/terminal/ws?token=tok-ws", arch.id), Some(TERMINAL_PROTOCOL), 4409),
        ] {
            let mut s = ws_open(addr, &path, proto).await;
            let (op, pl) = read_f(&mut s).await;
            assert_eq!(op, 0x8);
            assert_eq!(u16::from_be_bytes([pl[0], pl[1]]), code);
        }

        // Standalone surface: Ping stays connected (receives Pong), shell exit closes with 4410!
        let mut s = ws_open(addr, "/api/surfaces/term_test1234/terminal/ws?token=tok-ws", Some(TERMINAL_PROTOCOL)).await;
        let (op, pl) = read_f(&mut s).await;
        assert_eq!(op, 0x1);
        assert!(String::from_utf8_lossy(&pl).contains("\"type\":\"ready\""));
        send_f(&mut s, 0x9, b"hi").await; // Ping must not disconnect
        let mut saw_pong = false;
        let store_for_kill = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(pty) = store_for_kill.get_pty("term_test1234") { pty.kill(); }
        });
        let close_code = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (op, pl) = read_f(&mut s).await;
                if op == 0xA && pl == b"hi" { saw_pong = true; }
                if op == 0x8 { return u16::from_be_bytes([pl[0], pl[1]]); }
            }
        }).await.unwrap();
        assert!(saw_pong, "expected Pong response to Ping without disconnecting");
        assert_eq!(close_code, 4410);
    }

    #[tokio::test]
    async fn native_mux_ws_attaches_with_screen_diff_and_follows_window_switch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let state = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "tok-mux-ws".into()).unwrap());
        let sess = store.create_session(None, "MuxWS".into(), agentsdock_proto::Backend::Claude, None, Some(ws.path().to_string_lossy().into()), None, None).unwrap();
        let mux = Arc::new(NativeTerminalMux::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_mux(store.clone(), mux.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let path = format!("/api/sessions/{}/terminal/ws?token=tok-mux-ws&screen_diff=true", sess.id);
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {TERMINAL_PROTOCOL}\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let (mut hdr, mut b) = (Vec::new(), [0u8; 1]);
        while !hdr.ends_with(b"\r\n\r\n") { s.read_exact(&mut b).await.unwrap(); hdr.push(b[0]); }

        async fn read_frame(s: &mut tokio::net::TcpStream) -> (u8, Vec<u8>) {
            let mut h = [0u8; 2];
            s.read_exact(&mut h).await.unwrap();
            let op = h[0] & 0x0f;
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 { let mut b = [0u8; 2]; s.read_exact(&mut b).await.unwrap(); len = u16::from_be_bytes(b) as usize; }
            let mut pl = vec![0u8; len];
            s.read_exact(&mut pl).await.unwrap();
            (op, pl)
        }

        let (op1, ready_pl) = read_frame(&mut s).await;
        assert_eq!(op1, 0x1);
        let ready: serde_json::Value = serde_json::from_slice(&ready_pl).unwrap();
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["backend"], "native_mux");
        assert_eq!(ready["screen_diff"], true);

        // Initial full VT100 screen diff frame arrives right after ready
        let (op2, diff_pl) = read_frame(&mut s).await;
        assert_eq!(op2, 0x1);
        let diff: serde_json::Value = serde_json::from_slice(&diff_pl).unwrap();
        assert_eq!(diff["full_refresh"], true);

        // Open 2nd window via native mux -> live WS switches seamlessly & emits a full refresh!
        mux.action(&sess.id, "new_window", MuxActionArgs::default()).unwrap();
        let switched_full = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (op, pl) = read_frame(&mut s).await;
                if op == 0x1 {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&pl) {
                        if v.get("full_refresh") == Some(&serde_json::Value::Bool(true)) {
                            return true;
                        }
                    }
                }
            }
        }).await.unwrap();
        assert!(switched_full);

        mux.kill_session(&sess.id);
    }
}
