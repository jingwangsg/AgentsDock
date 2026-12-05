use agentsdock_core::VirtualTerminal;
use agentsdock_proto::TerminalScreenSnapshot;
use anyhow::Result;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;

const MAX_SCROLLBACK_BYTES: usize = 256 * 1024;

/// Real persistent PTY session paired with a bounded scrollback buffer (for multi-attach
/// replay) and a server-side VT100 state machine so slow clients can consume coalesced
/// Mosh-style dirty-row diffs instead of multi-megabyte raw byte floods.
pub struct PtySession {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    vt: Arc<Mutex<VirtualTerminal>>,
    scrollback: Arc<Mutex<Vec<u8>>>,
    alive: Arc<AtomicBool>,
    raw_tx: broadcast::Sender<Vec<u8>>,
}

impl PtySession {
    pub fn spawn(session_id: &str, cols: u16, rows: u16, cwd: Option<&str>) -> Result<Arc<Self>> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: rows.clamp(6, 160),
            cols: cols.clamp(20, 400),
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut cmd = CommandBuilder::new(shell);
        if let Some(dir) = cwd {
            if std::path::Path::new(dir).is_dir() {
                cmd.cwd(dir);
            }
        }
        cmd.env("TERM", "xterm-256color");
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

        let vt_bg = vt.clone();
        let sb_bg = scrollback.clone();
        let alive_bg = alive.clone();
        let tx_bg = raw_tx.clone();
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
            })?;

        Ok(Arc::new(Self {
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            vt,
            scrollback,
            alive,
            raw_tx,
        }))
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
        Ok(())
    }

    pub fn kill(&self) {
        self.alive.store(false, Ordering::Release);
        let _ = self.child.lock().kill();
    }

    pub fn take_screen_diff(&self, force_full: bool) -> TerminalScreenSnapshot {
        self.vt.lock().take_diff(force_full)
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<Vec<u8>> {
        self.raw_tx.subscribe()
    }
}
