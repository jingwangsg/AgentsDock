use agentsdock_core::VirtualTerminal;
use agentsdock_proto::TerminalScreenSnapshot;
use anyhow::Result;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, watch};

const MAX_SCROLLBACK_BYTES: usize = 256 * 1024;

/// Returns true for server/provider secret environment variables that must never leak into
/// spawned shells, tmux daemons, or terminal subprocesses.
pub fn is_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "AGENTSDOCK_TOKEN"
            | "AGENTSDOCK_AGENT_TOKEN"
            | "AGENTSDOCK_GEMINI_INFERENCE_KEY"
            | "AGENTSDOCK_PUBLISH_TOKEN"
            | "AGENTSDOCK_PROVIDER_AUTHORITY_FILE"
            | "AGENTSDOCK_PROVIDER_AUTHORITY_TOKEN"
            | "AGENTSDOCK_ADMIN_TOKEN"
            | "TMUX"
            | "TMUX_PANE"
    ) || upper.starts_with("ZENITH")
        || upper.starts_with("CLAUDECODE")
}

/// Real persistent PTY session paired with a bounded scrollback buffer (for multi-attach
/// replay) and a server-side VT100 state machine so slow clients can consume coalesced
/// Mosh-style dirty-row diffs instead of multi-megabyte raw byte floods.
pub struct PtySession {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    vt: Arc<Mutex<VirtualTerminal>>,
    scrollback: Arc<Mutex<Vec<u8>>>,
    dims: Mutex<(u16, u16)>,
    alive: Arc<AtomicBool>,
    raw_tx: broadcast::Sender<Vec<u8>>,
    exit_tx: watch::Sender<bool>,
}

impl PtySession {
    pub fn spawn(session_id: &str, cols: u16, rows: u16, cwd: Option<&str>) -> Result<Arc<Self>> {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        Self::spawn_command(session_id, &shell, &[], cols, rows, cwd)
    }

    pub fn spawn_command(
        session_id: &str,
        program: &str,
        args: &[&str],
        cols: u16,
        rows: u16,
        cwd: Option<&str>,
    ) -> Result<Arc<Self>> {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        if let Some(dir) = cwd {
            if std::path::Path::new(dir).is_dir() {
                cmd.cwd(dir);
            }
        }
        for (k, _) in std::env::vars() {
            if is_secret_env_key(&k) {
                cmd.env_remove(&k);
            }
        }
        cmd.env("TERM", "xterm-256color");
        let has_utf8 = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
            std::env::var(k)
                .map(|v| v.to_ascii_lowercase().replace("utf8", "utf-8").contains("utf-8"))
                .unwrap_or(false)
        });
        if !has_utf8 {
            #[cfg(target_os = "macos")]
            cmd.env("LANG", "en_US.UTF-8");
            #[cfg(not(target_os = "macos"))]
            cmd.env("LANG", "C.UTF-8");
        }
        let existing_path = std::env::var("PATH").unwrap_or_default();
        let mut path_parts: Vec<&str> = existing_path.split(':').filter(|s| !s.is_empty()).collect();
        for std_dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            if !path_parts.contains(&std_dir) {
                path_parts.push(std_dir);
            }
        }
        cmd.env("PATH", path_parts.join(":"));
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let vt = Arc::new(Mutex::new(VirtualTerminal::new(session_id, cols, rows)));
        let scrollback = Arc::new(Mutex::new(Vec::with_capacity(16 * 1024)));
        let alive = Arc::new(AtomicBool::new(true));
        let (raw_tx, _) = broadcast::channel(512);
        let (exit_tx, _) = watch::channel(false);

        let vt_bg = vt.clone();
        let sb_bg = scrollback.clone();
        let alive_bg = alive.clone();
        let tx_bg = raw_tx.clone();
        let exit_bg = exit_tx.clone();
        std::thread::Builder::new()
            .name(format!("pty-{}", session_id))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let slice = buf[..n].to_vec();
                    vt_bg.lock().process_bytes(&slice);
                    {
                        let mut sb = sb_bg.lock();
                        sb.extend_from_slice(&slice);
                        if sb.len() > MAX_SCROLLBACK_BYTES {
                            let excess = sb.len() - MAX_SCROLLBACK_BYTES;
                            sb.drain(..excess);
                        }
                    }
                    let _ = tx_bg.send(slice);
                }
                alive_bg.store(false, Ordering::Release);
                let _ = exit_bg.send(true);
            })?;

        Ok(Arc::new(Self {
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            vt,
            scrollback,
            dims: Mutex::new((cols, rows)),
            alive,
            raw_tx,
            exit_tx,
        }))
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.child.lock().process_id()
    }

    pub fn dimensions(&self) -> (u16, u16) {
        *self.dims.lock()
    }

    pub fn current_size(&self) -> (u16, u16) {
        self.dimensions()
    }

    pub fn clear_scrollback(&self) {
        self.scrollback.lock().clear();
    }

    /// Captures up to `lines` clean plain-text lines from the VT100 screen state, prepending
    /// ANSI-stripped scrolled-off lines from the bounded scrollback buffer when `lines` exceeds
    /// the current viewport height.
    pub fn capture_text(&self, lines: usize) -> String {
        let limit = lines.max(1);
        let mut empty_prev = Vec::new();
        let snap = self.vt.lock().take_diff_against(&mut empty_prev, true);
        let mut screen_rows: Vec<String> = vec![String::new(); snap.rows as usize];
        for row in snap.changed_rows {
            if let Some(slot) = screen_rows.get_mut(row.row as usize) {
                *slot = row.text;
            }
        }
        while screen_rows.last().is_some_and(|l| l.is_empty()) {
            screen_rows.pop();
        }

        let combined = if limit > screen_rows.len() {
            let raw = self.scrollback.lock().clone();
            let sb_lines = strip_ansi_to_lines(&raw);
            if sb_lines.len() > screen_rows.len() {
                if let Some((offset, first_non_empty)) =
                    screen_rows.iter().enumerate().find(|(_, l)| !l.is_empty())
                {
                    if let Some(anchor) = sb_lines.iter().rposition(|l| l == first_non_empty) {
                        let mut merged = sb_lines[..anchor].to_vec();
                        merged.extend_from_slice(&screen_rows[offset..]);
                        merged
                    } else {
                        screen_rows
                    }
                } else {
                    sb_lines
                }
            } else {
                screen_rows
            }
        } else {
            screen_rows
        };

        let start = combined.len().saturating_sub(limit);
        combined[start..].join("\n")
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<bool> {
        self.exit_tx.subscribe()
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn scrollback_snapshot(&self) -> Vec<u8> {
        self.scrollback.lock().clone()
    }

    pub fn write_input(&self, bytes: &[u8]) -> Result<()> {
        let mut w = self.writer.lock();
        w.write_all(bytes)?;
        w.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let cols = cols.clamp(20, 400);
        let rows = rows.clamp(6, 160);
        self.master.lock().resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        self.vt.lock().resize(cols, rows);
        *self.dims.lock() = (cols, rows);
        Ok(())
    }

    pub fn kill(&self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.child.lock().kill();
        let _ = self.exit_tx.send(true);
    }

    pub fn take_screen_diff(&self, force_full: bool) -> TerminalScreenSnapshot {
        self.vt.lock().take_diff(force_full)
    }

    pub fn take_screen_diff_for_client(
        &self,
        prev_rows: &mut Vec<String>,
        force_full: bool,
    ) -> TerminalScreenSnapshot {
        self.vt.lock().take_diff_against(prev_rows, force_full)
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<Vec<u8>> {
        self.raw_tx.subscribe()
    }
}

fn strip_ansi_to_lines(raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut chars = text.chars().peekable();
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();

    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                    let _ = chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                while chars.peek() == Some(&'\r') {
                    chars.next();
                }
                if !matches!(chars.peek(), Some('\n') | None) {
                    cur.clear();
                }
            }
            '\n' => {
                lines.push(cur.trim_end().to_string());
                cur.clear();
            }
            '\x08' => {
                cur.pop();
            }
            c if c == '\t' || !c.is_control() => cur.push(c),
            _ => {}
        }
    }
    if !cur.trim_end().is_empty() {
        lines.push(cur.trim_end().to_string());
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn pty_capture_text_reads_vt_and_scrollback_cleanly() {
        let pty = PtySession::spawn_command(
            "pty_cap_test",
            "/bin/sh",
            &["-c", "i=1; while [ $i -le 25 ]; do printf '\\033[32mline_%02d\\033[0m\\r\\n' $i; i=$((i+1)); done; exit 0"],
            80,
            10,
            None,
        )
        .unwrap();
        let mut exit_rx = pty.subscribe_exit();
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while !*exit_rx.borrow() {
                if exit_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        assert_eq!(pty.current_size(), (80, 10));
        assert!(!pty.is_alive());
        let cap_all = pty.capture_text(50);
        assert!(cap_all.contains("line_01"), "missing scrolled-off line_01 in:\n{cap_all}");
        assert!(cap_all.contains("line_25"), "missing viewport line_25 in:\n{cap_all}");
        assert!(!cap_all.contains("\x1b["), "ANSI escape leaked into capture_text");

        let cap_tail = pty.capture_text(5);
        assert!(cap_tail.contains("line_25"));
        assert!(!cap_tail.contains("line_01"));

        pty.clear_scrollback();
        assert!(pty.scrollback_snapshot().is_empty());
    }
}
