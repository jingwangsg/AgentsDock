//! Native in-process multi-window / multi-pane PTY terminal multiplexer (`R4`).
//!
//! Replaces per-request `tmux` subprocess forks with an in-process Rust multiplexer
//! ([`NativeTerminalMux`]) built directly on [`PtySession`] and `VirtualTerminal`.

use crate::pty::PtySession;
use axum::http::StatusCode;
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

const MAX_WINDOWS_PER_SESSION: usize = 32;
const MAX_PANES_PER_WINDOW: usize = 16;

#[derive(Debug, Clone)]
pub enum MuxError {
    NotFound(String),
    Conflict(String),
    BadRequest(String),
    Internal(String),
}

impl MuxError {
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(m) | Self::Conflict(m) | Self::BadRequest(m) | Self::Internal(m) => m,
        }
    }
}

impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for MuxError {}

#[derive(Clone)]
pub struct MuxPane {
    pub pane_id: String,
    pub title: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub pty: Arc<PtySession>,
}

pub struct MuxWindow {
    pub window_index: usize,
    pub window_id: String,
    pub name: String,
    pub active_pane_id: String,
    pub panes: Vec<MuxPane>,
}

pub struct MuxSession {
    pub session_id: String,
    pub windows: Vec<MuxWindow>,
    pub active_window_index: usize,
    pub mouse_enabled: bool,
    pub created_at: String,
    next_window_id: usize,
    next_pane_id: usize,
    change_tx: watch::Sender<u64>,
}

impl MuxSession {
    fn active_window(&self) -> Option<&MuxWindow> {
        self.windows
            .iter()
            .find(|w| w.window_index == self.active_window_index)
            .or_else(|| self.windows.first())
    }

    fn active_window_mut(&mut self) -> Option<&mut MuxWindow> {
        let target = self.active_window_index;
        if let Some(pos) = self.windows.iter().position(|w| w.window_index == target) {
            return self.windows.get_mut(pos);
        }
        self.windows.first_mut()
    }

    fn active_pane(&self) -> Option<(&MuxWindow, &MuxPane)> {
        let win = self.active_window()?;
        let pane = win
            .panes
            .iter()
            .find(|p| p.pane_id == win.active_pane_id)
            .or_else(|| win.panes.first())?;
        Some((win, pane))
    }

    fn has_any_alive_pane(&self) -> bool {
        self.windows
            .iter()
            .any(|w| w.panes.iter().any(|p| p.pty.is_alive()))
    }

    fn notify_change(&self) {
        let next = self.change_tx.borrow().wrapping_add(1);
        let _ = self.change_tx.send(next);
    }

    fn kill_all(&self) {
        for win in &self.windows {
            for pane in &win.panes {
                pane.pty.kill();
            }
        }
        self.notify_change();
    }
}

#[derive(Debug, Clone, Default)]
pub struct MuxActionArgs {
    pub target: Option<String>,
    pub name: Option<String>,
    pub keys: Option<String>,
    pub text: Option<String>,
    pub enter: bool,
    pub cwd: Option<String>,
}

#[derive(Clone)]
pub struct MuxPaneInfo {
    pub session_name: String,
    pub window_index: usize,
    pub window_id: String,
    pub window_name: String,
    pub pane_index: usize,
    pub pane_id: String,
    pub pane_pid: Option<u32>,
    pub title: String,
    pub cwd: String,
    pub cols: u16,
    pub rows: u16,
    pub active: bool,
    pub alive: bool,
}

pub struct NativeTerminalMux {
    sessions: Mutex<HashMap<String, MuxSession>>,
}

impl Default for NativeTerminalMux {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NativeTerminalMux {
    fn drop(&mut self) {
        let sessions = std::mem::take(self.sessions.get_mut());
        for (_, sess) in sessions {
            sess.kill_all();
        }
    }
}

impl NativeTerminalMux {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub fn has_session(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .get(session_id)
            .is_some_and(MuxSession::has_any_alive_pane)
    }

    /// Ensures a native multiplexer session exists for `session_id` with initial window `0` (`@0`)
    /// and pane `%0`. Returns `Ok(true)` if newly spawned (or respawned after exit), `Ok(false)`
    /// if an alive session already existed.
    pub fn ensure_session(
        &self,
        session_id: &str,
        cwd: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<bool, MuxError> {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        let resolved_cwd = resolve_cwd(cwd);

        {
            let guard = self.sessions.lock();
            if let Some(existing) = guard.get(session_id) {
                if existing.has_any_alive_pane() {
                    return Ok(false);
                }
            }
        }

        let pane_id = "%0".to_string();
        let pty = spawn_pane_pty(session_id, &pane_id, cols, rows, &resolved_cwd)?;
        let (change_tx, _) = watch::channel(0u64);
        let pane = MuxPane {
            pane_id: pane_id.clone(),
            title: "shell".into(),
            cwd: resolved_cwd,
            cols,
            rows,
            pty,
        };
        let win = MuxWindow {
            window_index: 0,
            window_id: "@0".into(),
            name: "shell".into(),
            active_pane_id: pane_id,
            panes: vec![pane],
        };
        let new_session = MuxSession {
            session_id: session_id.to_string(),
            windows: vec![win],
            active_window_index: 0,
            mouse_enabled: false,
            created_at: Utc::now().to_rfc3339(),
            next_window_id: 1,
            next_pane_id: 1,
            change_tx,
        };

        let mut guard = self.sessions.lock();
        if let Some(existing) = guard.get(session_id) {
            if existing.has_any_alive_pane() {
                drop(guard);
                new_session.kill_all();
                return Ok(false);
            }
            existing.kill_all();
        }
        guard.insert(session_id.to_string(), new_session);
        Ok(true)
    }

    /// Returns the currently active `Arc<PtySession>` for `session_id` (if alive/present).
    pub fn active_pty(&self, session_id: &str) -> Option<Arc<PtySession>> {
        let guard = self.sessions.lock();
        let sess = guard.get(session_id)?;
        let (_, pane) = sess.active_pane()?;
        Some(pane.pty.clone())
    }

    /// Subscribes to active window/pane switch notifications for WebSocket live re-attachment.
    pub fn subscribe_changes(&self, session_id: &str) -> Option<watch::Receiver<u64>> {
        let guard = self.sessions.lock();
        guard.get(session_id).map(|s| s.change_tx.subscribe())
    }

    /// Writes key/text/enter input to the active pane of `session_id`.
    pub fn write_input(
        &self,
        session_id: &str,
        text: Option<&str>,
        key: Option<&str>,
        enter: bool,
    ) -> Result<(), MuxError> {
        let pty = self
            .active_pty(session_id)
            .filter(|p| p.is_alive())
            .ok_or_else(|| {
                MuxError::Conflict("terminal session ended; reopen it to continue".into())
            })?;
        write_keys_to_pty(&pty, key, text, enter)
    }

    /// Resizes the active pane of `session_id` (and updates its stored dimensions).
    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), MuxError> {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        let pty = {
            let mut guard = self.sessions.lock();
            let sess = guard.get_mut(session_id).ok_or_else(|| {
                MuxError::Conflict("terminal session ended; reopen it to continue".into())
            })?;
            let win = sess.active_window_mut().ok_or_else(|| {
                MuxError::Conflict("terminal session ended; reopen it to continue".into())
            })?;
            let active_id = win.active_pane_id.clone();
            let pos = win
                .panes
                .iter()
                .position(|p| p.pane_id == active_id)
                .unwrap_or(0);
            let pane = win.panes.get_mut(pos).ok_or_else(|| {
                MuxError::Conflict("terminal session ended; reopen it to continue".into())
            })?;
            if !pane.pty.is_alive() {
                return Err(MuxError::Conflict(
                    "terminal session ended; reopen it to continue".into(),
                ));
            }
            pane.cols = cols;
            pane.rows = rows;
            pane.pty.clone()
        };
        pty.resize(cols, rows)
            .map_err(|e| MuxError::Internal(format!("pty resize failed: {e}")))
    }

    /// Builds the `/api/sessions/:id/terminal` JSON snapshot from the active native mux pane.
    pub fn snapshot(&self, session_id: &str, lines: usize, created: bool) -> Value {
        let line_count = lines.clamp(20, 2000);
        let name = mux_session_name(session_id);
        let active = {
            let guard = self.sessions.lock();
            guard.get(session_id).and_then(|s| {
                if !s.has_any_alive_pane() {
                    return None;
                }
                let (win, pane) = s.active_pane()?;
                Some((
                    win.window_index,
                    win.name.clone(),
                    pane.pane_id.clone(),
                    pane.cwd.clone(),
                    pane.title.clone(),
                    pane.pty.clone(),
                ))
            })
        };
        if let Some((window_index, window_name, pane_id, cwd, title, pty)) = active {
            let (cols, rows) = pty.current_size();
            let text = pty.capture_text(line_count);
            return json!({
                "session_id": session_id,
                "name": name,
                "exists": true,
                "created": created,
                "backend": "native_mux",
                "cwd": cwd,
                "command": title,
                "pane_id": pane_id,
                "pane_pid": pty.child_pid(),
                "window_index": window_index,
                "window_name": window_name,
                "attached": 1,
                "columns": cols,
                "rows": rows,
                "lines": line_count,
                "text": text,
                "updated_at": Utc::now().to_rfc3339(),
            });
        }
        json!({
            "session_id": session_id,
            "name": name,
            "exists": false,
            "created": created,
            "backend": "native_mux",
            "cwd": Value::Null,
            "command": Value::Null,
            "pane_pid": Value::Null,
            "attached": Value::Null,
            "columns": Value::Null,
            "rows": Value::Null,
            "lines": line_count,
            "text": "",
            "updated_at": Utc::now().to_rfc3339(),
        })
    }

    /// Returns the JSON shape expected by `/api/sessions/:id/terminal/windows`.
    pub fn list_windows(&self, session_id: &str) -> Value {
        let name = mux_session_name(session_id);
        let guard = self.sessions.lock();
        let Some(sess) = guard.get(session_id).filter(|s| s.has_any_alive_pane()) else {
            return json!({
                "session_id": session_id,
                "name": name,
                "exists": false,
                "mouse_enabled": false,
                "active_window": Value::Null,
                "backend": "native_mux",
                "windows": [],
            });
        };
        let active_idx = sess
            .active_window()
            .map(|w| w.window_index)
            .unwrap_or(sess.active_window_index);
        let windows: Vec<Value> = sess
            .windows
            .iter()
            .map(|w| {
                json!({
                    "id": w.window_id,
                    "index": w.window_index,
                    "name": w.name,
                    "active": w.window_index == active_idx,
                    "panes": w.panes.len(),
                    "active_pane_id": w.active_pane_id,
                })
            })
            .collect();
        json!({
            "session_id": session_id,
            "name": name,
            "exists": true,
            "mouse_enabled": sess.mouse_enabled,
            "active_window": active_idx,
            "backend": "native_mux",
            "windows": windows,
        })
    }

    /// Executes a native multiplexer action completely in-process (zero `tmux` forks).
    pub fn action(
        &self,
        session_id: &str,
        action: &str,
        args: MuxActionArgs,
    ) -> Result<Value, MuxError> {
        let norm = action.trim().to_ascii_lowercase().replace('-', "_");
        let raw_target = args.target.as_deref().map(str::trim).unwrap_or("");

        match norm.as_str() {
            "new_window" => {
                let (cwd, cols, rows, pane_id_num, win_id_num) = {
                    let guard = self.sessions.lock();
                    let sess = guard.get(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    if sess.windows.len() >= MAX_WINDOWS_PER_SESSION {
                        return Err(MuxError::Conflict("maximum terminal windows reached".into()));
                    }
                    let (cwd, cols, rows) = sess
                        .active_pane()
                        .map(|(_, p)| (p.cwd.clone(), p.cols, p.rows))
                        .unwrap_or_else(|| (resolve_cwd(args.cwd.as_deref()), 120, 36));
                    let cwd = args
                        .cwd
                        .as_deref()
                        .filter(|d| !d.trim().is_empty() && Path::new(d).is_dir())
                        .map(ToString::to_string)
                        .unwrap_or(cwd);
                    (cwd, cols, rows, sess.next_pane_id, sess.next_window_id)
                };
                let pane_id = format!("%{pane_id_num}");
                let pty = spawn_pane_pty(session_id, &pane_id, cols, rows, &cwd)?;
                let mut guard = self.sessions.lock();
                let Some(sess) = guard.get_mut(session_id) else {
                    pty.kill();
                    return Err(MuxError::Conflict("terminal session ended; reopen it to continue".into()));
                };
                let win_index = sess.next_window_id;
                sess.next_window_id += 1;
                let final_pane_id = format!("%{}", sess.next_pane_id);
                sess.next_pane_id += 1;
                let win_name = args
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty() && n.len() <= 64 && !n.contains('\0'))
                    .unwrap_or("shell")
                    .to_string();
                let pane = MuxPane {
                    pane_id: final_pane_id.clone(),
                    title: win_name.clone(),
                    cwd,
                    cols,
                    rows,
                    pty,
                };
                let win = MuxWindow {
                    window_index: win_index,
                    window_id: format!("@{win_id_num}"),
                    name: win_name,
                    active_pane_id: final_pane_id,
                    panes: vec![pane],
                };
                sess.windows.push(win);
                sess.active_window_index = win_index;
                sess.notify_change();
            }

            "select_window" => {
                if raw_target.is_empty() {
                    return Err(MuxError::BadRequest("invalid window target".into()));
                }
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                let matched = find_window_pos(sess, raw_target)
                    .ok_or_else(|| MuxError::BadRequest(format!("window not found: {raw_target}")))?;
                sess.active_window_index = sess.windows[matched].window_index;
                sess.notify_change();
            }

            "next_window" => {
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                if sess.windows.len() > 1 {
                    let cur = sess
                        .windows
                        .iter()
                        .position(|w| w.window_index == sess.active_window_index)
                        .unwrap_or(0);
                    let next = (cur + 1) % sess.windows.len();
                    sess.active_window_index = sess.windows[next].window_index;
                    sess.notify_change();
                }
            }

            "prev_window" | "previous_window" => {
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                if sess.windows.len() > 1 {
                    let cur = sess
                        .windows
                        .iter()
                        .position(|w| w.window_index == sess.active_window_index)
                        .unwrap_or(0);
                    let prev = (cur + sess.windows.len() - 1) % sess.windows.len();
                    sess.active_window_index = sess.windows[prev].window_index;
                    sess.notify_change();
                }
            }

            "rename_window" => {
                let new_name = args
                    .name
                    .as_deref()
                    .or(args.target.as_deref())
                    .map(str::trim)
                    .filter(|n| !n.is_empty() && n.len() <= 64 && !n.contains('\0'))
                    .ok_or_else(|| MuxError::BadRequest("window name is required".into()))?
                    .to_string();
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                let pos = if args.name.is_some() && !raw_target.is_empty() {
                    find_window_pos(sess, raw_target)
                        .ok_or_else(|| MuxError::BadRequest(format!("window not found: {raw_target}")))?
                } else {
                    sess.windows
                        .iter()
                        .position(|w| w.window_index == sess.active_window_index)
                        .unwrap_or(0)
                };
                if let Some(win) = sess.windows.get_mut(pos) {
                    win.name = new_name;
                }
            }

            "close_window" | "kill_window" => {
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                if sess.windows.len() <= 1 {
                    return Err(MuxError::Conflict(
                        "This is the final window. Kill the terminal session instead.".into(),
                    ));
                }
                let pos = if raw_target.is_empty() {
                    sess.windows
                        .iter()
                        .position(|w| w.window_index == sess.active_window_index)
                        .unwrap_or(0)
                } else {
                    find_window_pos(sess, raw_target)
                        .ok_or_else(|| MuxError::BadRequest(format!("window not found: {raw_target}")))?
                };
                let removed = sess.windows.remove(pos);
                for pane in &removed.panes {
                    pane.pty.kill();
                }
                if removed.window_index == sess.active_window_index {
                    let fallback = pos.saturating_sub(1).min(sess.windows.len() - 1);
                    sess.active_window_index = sess.windows[fallback].window_index;
                }
                sess.notify_change();
            }

            "split_horizontal" | "split_right" | "split_vertical" | "split_down" => {
                let (cwd, cols, rows, next_pid) = {
                    let guard = self.sessions.lock();
                    let sess = guard.get(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    let win = sess.active_window().ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    if win.panes.len() >= MAX_PANES_PER_WINDOW {
                        return Err(MuxError::Conflict("maximum panes per window reached".into()));
                    }
                    let (cwd, cols, rows) = sess
                        .active_pane()
                        .map(|(_, p)| (p.cwd.clone(), p.cols, p.rows))
                        .unwrap_or_else(|| (resolve_cwd(args.cwd.as_deref()), 120, 36));
                    let cwd = args
                        .cwd
                        .as_deref()
                        .filter(|d| !d.trim().is_empty() && Path::new(d).is_dir())
                        .map(ToString::to_string)
                        .unwrap_or(cwd);
                    (cwd, cols, rows, sess.next_pane_id)
                };
                let pane_id = format!("%{next_pid}");
                let pty = spawn_pane_pty(session_id, &pane_id, cols, rows, &cwd)?;
                let mut guard = self.sessions.lock();
                let Some(sess) = guard.get_mut(session_id) else {
                    pty.kill();
                    return Err(MuxError::Conflict("terminal session ended; reopen it to continue".into()));
                };
                let final_pane_id = format!("%{}", sess.next_pane_id);
                sess.next_pane_id += 1;
                if let Some(win) = sess.active_window_mut() {
                    win.panes.push(MuxPane {
                        pane_id: final_pane_id.clone(),
                        title: "shell".into(),
                        cwd,
                        cols,
                        rows,
                        pty,
                    });
                    win.active_pane_id = final_pane_id;
                }
                sess.notify_change();
            }

            "select_pane" => {
                if !is_valid_pane_id(raw_target) {
                    return Err(MuxError::BadRequest("invalid pane target".into()));
                }
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                let mut found_win_idx = None;
                for win in &mut sess.windows {
                    if win.panes.iter().any(|p| p.pane_id == raw_target) {
                        win.active_pane_id = raw_target.to_string();
                        found_win_idx = Some(win.window_index);
                        break;
                    }
                }
                let Some(widx) = found_win_idx else {
                    return Err(MuxError::NotFound(format!("pane not found: {raw_target}")));
                };
                sess.active_window_index = widx;
                sess.notify_change();
            }

            "close_pane" | "kill_pane" => {
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                let win = sess.active_window_mut().ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                if win.panes.len() <= 1 {
                    return Err(MuxError::Conflict(
                        "This is the last pane. Kill the terminal session instead.".into(),
                    ));
                }
                let target_id = if raw_target.is_empty() {
                    win.active_pane_id.clone()
                } else {
                    raw_target.to_string()
                };
                let pos = win
                    .panes
                    .iter()
                    .position(|p| p.pane_id == target_id)
                    .ok_or_else(|| MuxError::NotFound(format!("pane not found: {target_id}")))?;
                let removed = win.panes.remove(pos);
                removed.pty.kill();
                if win.active_pane_id == removed.pane_id {
                    let fallback = pos.saturating_sub(1).min(win.panes.len() - 1);
                    win.active_pane_id = win.panes[fallback].pane_id.clone();
                }
                sess.notify_change();
            }

            "send_keys" => {
                let pty = {
                    let guard = self.sessions.lock();
                    let sess = guard.get(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    if is_valid_pane_id(raw_target) {
                        sess.windows
                            .iter()
                            .flat_map(|w| w.panes.iter())
                            .find(|p| p.pane_id == raw_target)
                            .map(|p| p.pty.clone())
                            .ok_or_else(|| MuxError::NotFound(format!("pane not found: {raw_target}")))?
                    } else {
                        sess.active_pane()
                            .map(|(_, p)| p.pty.clone())
                            .ok_or_else(|| {
                                MuxError::Conflict("terminal session ended; reopen it to continue".into())
                            })?
                    }
                };
                let effective_text = args.text.as_deref().or_else(|| {
                    if args.keys.is_none() && !raw_target.is_empty() && !is_valid_pane_id(raw_target) {
                        Some(raw_target)
                    } else {
                        None
                    }
                });
                write_keys_to_pty(&pty, args.keys.as_deref(), effective_text, args.enter)?;
            }

            "clear" => {
                let pty = self
                    .active_pty(session_id)
                    .filter(|p| p.is_alive())
                    .ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                pty.clear_scrollback();
                pty.write_input(b"\x0c")
                    .map_err(|e| MuxError::Internal(format!("pty clear failed: {e}")))?;
            }

            "restart" => {
                let (pane_id, cwd, cols, rows) = {
                    let guard = self.sessions.lock();
                    let sess = guard.get(session_id).ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    let (_, pane) = sess.active_pane().ok_or_else(|| {
                        MuxError::Conflict("terminal session ended; reopen it to continue".into())
                    })?;
                    (pane.pane_id.clone(), pane.cwd.clone(), pane.cols, pane.rows)
                };
                let new_pty = spawn_pane_pty(session_id, &pane_id, cols, rows, &cwd)?;
                let mut guard = self.sessions.lock();
                if let Some(sess) = guard.get_mut(session_id) {
                    if let Some(win) = sess.active_window_mut() {
                        if let Some(pane) = win.panes.iter_mut().find(|p| p.pane_id == pane_id) {
                            pane.pty.kill();
                            pane.pty = new_pty;
                            sess.notify_change();
                        } else {
                            new_pty.kill();
                        }
                    } else {
                        new_pty.kill();
                    }
                } else {
                    new_pty.kill();
                }
            }

            "toggle_mouse" => {
                let mut guard = self.sessions.lock();
                let sess = guard.get_mut(session_id).filter(|s| s.has_any_alive_pane()).ok_or_else(|| {
                    MuxError::Conflict("terminal session ended; reopen it to continue".into())
                })?;
                sess.mouse_enabled = !sess.mouse_enabled;
            }

            _ => return Err(MuxError::BadRequest("unsupported terminal action".into())),
        }

        Ok(self.list_windows(session_id))
    }

    /// Lists all native mux panes belonging to `session_id`.
    pub fn list_panes(&self, session_id: &str) -> Vec<MuxPaneInfo> {
        let guard = self.sessions.lock();
        let Some(sess) = guard.get(session_id) else {
            return Vec::new();
        };
        let sname = mux_session_name(session_id);
        let active_widx = sess
            .active_window()
            .map(|w| w.window_index)
            .unwrap_or(sess.active_window_index);
        let mut out = Vec::new();
        for win in &sess.windows {
            for (pane_idx, pane) in win.panes.iter().enumerate() {
                let (cols, rows) = pane.pty.current_size();
                out.push(MuxPaneInfo {
                    session_name: sname.clone(),
                    window_index: win.window_index,
                    window_id: win.window_id.clone(),
                    window_name: win.name.clone(),
                    pane_index: pane_idx,
                    pane_id: pane.pane_id.clone(),
                    pane_pid: pane.pty.child_pid(),
                    title: pane.title.clone(),
                    cwd: pane.cwd.clone(),
                    cols,
                    rows,
                    active: win.window_index == active_widx && pane.pane_id == win.active_pane_id,
                    alive: pane.pty.is_alive(),
                });
            }
        }
        out
    }

    /// Returns all child shell PIDs owned by `session_id` in the native mux.
    pub fn all_pane_pids(&self, session_id: &str) -> Vec<u32> {
        let guard = self.sessions.lock();
        let Some(sess) = guard.get(session_id) else {
            return Vec::new();
        };
        sess.windows
            .iter()
            .flat_map(|w| w.panes.iter())
            .filter_map(|p| p.pty.child_pid())
            .collect()
    }

    /// Captures rendered VT100 + scrollback screen text for `pane_id` in `session_id`.
    pub fn capture_pane(
        &self,
        session_id: &str,
        pane_id: &str,
        lines: usize,
    ) -> Result<Value, MuxError> {
        let clean = pane_id.trim();
        if !is_valid_pane_id(clean) {
            return Err(MuxError::BadRequest("pane_id must match ^%\\d+$".into()));
        }
        let line_count = lines.clamp(20, 2000);
        let pty = {
            let guard = self.sessions.lock();
            let sess = guard
                .get(session_id)
                .ok_or_else(|| MuxError::NotFound("native mux pane not found".into()))?;
            sess.windows
                .iter()
                .flat_map(|w| w.panes.iter())
                .find(|p| p.pane_id == clean)
                .map(|p| p.pty.clone())
                .ok_or_else(|| MuxError::NotFound("native mux pane not found".into()))?
        };
        let text = pty.capture_text(line_count);
        Ok(json!({
            "session_id": session_id,
            "pane_id": clean,
            "source": "native_mux",
            "lines": line_count,
            "text": text,
            "output": text,
            "generated_at": Utc::now().to_rfc3339(),
        }))
    }

    /// Kills every PTY child in `session_id` and removes the session. Returns true if one existed.
    pub fn kill_session(&self, session_id: &str) -> bool {
        let removed = self.sessions.lock().remove(session_id);
        if let Some(sess) = removed {
            sess.kill_all();
            true
        } else {
            false
        }
    }
}

pub fn mux_session_name(sid: &str) -> String {
    let s: String = sid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('_');
    let safe: String = if trimmed.is_empty() {
        "session".into()
    } else {
        trimmed.chars().take(64).collect()
    };
    format!("zd_{safe}")
}

pub fn is_valid_pane_id(pane_id: &str) -> bool {
    pane_id.starts_with('%')
        && pane_id.len() > 1
        && pane_id[1..].bytes().all(|b| b.is_ascii_digit())
}

fn find_window_pos(sess: &MuxSession, raw_target: &str) -> Option<usize> {
    if raw_target.starts_with('@') {
        sess.windows.iter().position(|w| w.window_id == raw_target)
    } else if let Ok(idx) = raw_target.parse::<usize>() {
        sess.windows
            .iter()
            .position(|w| w.window_index == idx)
            .or_else(|| (idx < sess.windows.len()).then_some(idx))
    } else {
        None
    }
}

fn resolve_cwd(cwd: Option<&str>) -> String {
    cwd.filter(|d| !d.trim().is_empty() && Path::new(d).is_dir())
        .map(ToString::to_string)
        .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()))
}

fn spawn_pane_pty(
    session_id: &str,
    pane_id: &str,
    cols: u16,
    rows: u16,
    cwd: &str,
) -> Result<Arc<PtySession>, MuxError> {
    let label = format!("{session_id}:{pane_id}");
    PtySession::spawn(&label, cols, rows, Some(cwd))
        .map_err(|e| MuxError::Internal(format!("pty spawn failed: {e}")))
}

fn write_keys_to_pty(
    pty: &PtySession,
    key: Option<&str>,
    text: Option<&str>,
    enter: bool,
) -> Result<(), MuxError> {
    if let Some(k) = key.filter(|s| !s.is_empty()) {
        let translated = translate_key_name(k);
        pty.write_input(&translated)
            .map_err(|e| MuxError::Internal(format!("pty write key failed: {e}")))?;
    }
    if let Some(t) = text.filter(|s| !s.is_empty()) {
        pty.write_input(t.as_bytes())
            .map_err(|e| MuxError::Internal(format!("pty write text failed: {e}")))?;
    }
    if enter {
        pty.write_input(b"\r")
            .map_err(|e| MuxError::Internal(format!("pty write enter failed: {e}")))?;
    }
    Ok(())
}

pub fn translate_key_name(key: &str) -> Vec<u8> {
    let trimmed = key.trim();
    match trimmed {
        "Enter" | "Return" | "CR" | "C-m" | "Ctrl-m" => return b"\r".to_vec(),
        "Tab" | "C-i" => return b"\t".to_vec(),
        "Escape" | "Esc" => return b"\x1b".to_vec(),
        "BSpace" | "Backspace" => return b"\x7f".to_vec(),
        "Space" => return b" ".to_vec(),
        "Up" => return b"\x1b[A".to_vec(),
        "Down" => return b"\x1b[B".to_vec(),
        "Right" => return b"\x1b[C".to_vec(),
        "Left" => return b"\x1b[D".to_vec(),
        "Home" => return b"\x1b[H".to_vec(),
        "End" => return b"\x1b[F".to_vec(),
        "PPage" | "PageUp" => return b"\x1b[5~".to_vec(),
        "NPage" | "PageDown" => return b"\x1b[6~".to_vec(),
        "DC" | "Delete" => return b"\x1b[3~".to_vec(),
        _ => {}
    }
    if let Some(rest) = trimmed
        .strip_prefix("C-")
        .or_else(|| trimmed.strip_prefix("c-"))
        .or_else(|| trimmed.strip_prefix("Ctrl-"))
        .or_else(|| trimmed.strip_prefix("ctrl-"))
    {
        if rest.len() == 1 {
            let b = rest.as_bytes()[0].to_ascii_lowercase();
            if b.is_ascii_lowercase() {
                return vec![b - b'a' + 1];
            }
        }
    }
    trimmed.as_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    async fn wait_for_capture_contains(
        mux: &NativeTerminalMux,
        sid: &str,
        pane_id: &str,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(cap) = mux.capture_pane(sid, pane_id, 120) {
                let text = cap["text"].as_str().unwrap_or("").to_string();
                if text.contains(needle) {
                    return text;
                }
            }
            if Instant::now() >= deadline {
                return mux
                    .capture_pane(sid, pane_id, 120)
                    .ok()
                    .and_then(|v| v["text"].as_str().map(ToString::to_string))
                    .unwrap_or_default();
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    #[tokio::test]
    async fn native_mux_full_lifecycle_windows_panes_capture_resize_and_kill() {
        let ws = tempfile::tempdir().unwrap();
        let mux = NativeTerminalMux::new();
        let sid = "sess_native_mux_1";

        // 1. Open session -> window 0 (@0) + pane %0
        assert!(mux
            .ensure_session(sid, Some(ws.path().to_str().unwrap()), 100, 30)
            .unwrap());
        assert!(!mux
            .ensure_session(sid, Some(ws.path().to_str().unwrap()), 100, 30)
            .unwrap());
        let w0 = mux.list_windows(sid);
        assert_eq!(w0["exists"], true);
        assert_eq!(w0["backend"], "native_mux");
        assert_eq!(w0["active_window"], 0);
        assert_eq!(w0["windows"].as_array().unwrap().len(), 1);
        assert_eq!(w0["windows"][0]["id"], "@0");
        assert_eq!(w0["windows"][0]["active_pane_id"], "%0");

        // 2. Create 2nd window -> window 1 (@1) becomes active
        let w1 = mux
            .action(sid, "new_window", MuxActionArgs::default())
            .unwrap();
        assert_eq!(w1["windows"].as_array().unwrap().len(), 2);
        assert_eq!(w1["active_window"], 1);
        let active_pane_w1 = w1["windows"][1]["active_pane_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(active_pane_w1, "%1");

        // 3. Switch window to 0 then back to 1 via next_window / select_window
        let w_sel = mux
            .action(
                sid,
                "select_window",
                MuxActionArgs {
                    target: Some("0".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(w_sel["active_window"], 0);
        let w_next = mux
            .action(sid, "next_window", MuxActionArgs::default())
            .unwrap();
        assert_eq!(w_next["active_window"], 1);

        // 4. Rename window 1 -> "build-logs"
        let w_ren = mux
            .action(
                sid,
                "rename_window",
                MuxActionArgs {
                    name: Some("build-logs".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(w_ren["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["name"] == "build-logs" && w["active"] == true));

        // 5. Send shell command (`echo HELLO_NATIVE_MUX`) & capture pane output
        mux.action(
            sid,
            "send_keys",
            MuxActionArgs {
                text: Some("echo HELLO_NATIVE_MUX".into()),
                enter: true,
                ..Default::default()
            },
        )
        .unwrap();
        let captured =
            wait_for_capture_contains(&mux, sid, "%1", "HELLO_NATIVE_MUX", Duration::from_secs(5))
                .await;
        assert!(
            captured.contains("HELLO_NATIVE_MUX"),
            "expected HELLO_NATIVE_MUX in captured pane %1 output, got:\n{captured}"
        );

        // 6. Resize active pane and verify new dimensions
        mux.resize(sid, 132, 42).unwrap();
        let pty_active = mux.active_pty(sid).unwrap();
        assert_eq!(pty_active.current_size(), (132, 42));

        // 7. Split pane horizontally -> 2 panes in window 1, then select & close split pane
        let w_split = mux
            .action(sid, "split_horizontal", MuxActionArgs::default())
            .unwrap();
        assert_eq!(w_split["windows"][1]["panes"], 2);
        let panes = mux.list_panes(sid);
        assert_eq!(panes.len(), 3); // %0 in win 0, %1 & %2 in win 1
        assert!(panes.iter().any(|p| p.pane_id == "%2" && p.active));

        let w_close_pane = mux
            .action(sid, "close_pane", MuxActionArgs::default())
            .unwrap();
        assert_eq!(w_close_pane["windows"][1]["panes"], 1);

        // 8. Close window 1 -> back to 1 window (@0)
        let w_close_win = mux
            .action(sid, "close_window", MuxActionArgs::default())
            .unwrap();
        assert_eq!(w_close_win["windows"].as_array().unwrap().len(), 1);
        assert_eq!(w_close_win["active_window"], 0);

        // Closing the final window must fail with Conflict
        let final_err = mux
            .action(sid, "close_window", MuxActionArgs::default())
            .unwrap_err();
        assert_eq!(final_err.status_code(), StatusCode::CONFLICT);

        // 9. Restart & clear work on window 0
        mux.action(sid, "clear", MuxActionArgs::default()).unwrap();
        mux.action(sid, "restart", MuxActionArgs::default()).unwrap();
        assert!(mux.active_pty(sid).unwrap().is_alive());

        // 10. Kill session cleanly removes session and terminates children
        assert!(mux.kill_session(sid));
        assert!(!mux.has_session(sid));
        assert!(mux.active_pty(sid).is_none());
        assert_eq!(mux.list_windows(sid)["exists"], false);
    }

    #[test]
    fn key_translation_covers_control_and_navigation_keys() {
        assert_eq!(translate_key_name("Enter"), b"\r");
        assert_eq!(translate_key_name("C-c"), b"\x03");
        assert_eq!(translate_key_name("Ctrl-L"), b"\x0c");
        assert_eq!(translate_key_name("Escape"), b"\x1b");
        assert_eq!(translate_key_name("Up"), b"\x1b[A");
        assert_eq!(translate_key_name("hello"), b"hello");
    }
}
