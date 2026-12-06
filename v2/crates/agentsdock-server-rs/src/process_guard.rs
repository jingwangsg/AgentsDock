use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event};
use anyhow::Result;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const DEFAULT_STDERR_TAIL_BYTES: usize = 16 * 1024;
pub const DEFAULT_MAX_STREAM_LINE_BYTES: usize = 16 * 1024 * 1024;
pub const IDLE_WARN_SECONDS: u64 = 1800;
pub const IDLE_KILL_SECONDS: u64 = 21600;
pub const MODEL_CAPACITY_RESEND_PROMPT: &str = "go on";
pub const MODEL_CAPACITY_RESEND_LIMIT: usize = 5;
pub const CODEX_INTERACTIVE_CLIENT_CAPABILITY: &str = "codex_interactive_v1";
pub const CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY: &str = "claude_sdk_interactive_v1";

const SCRUBBED_EXACT_ENV_KEYS: &[&str] = &[
    "AGENTSDOCK_TOKEN", "AGENTSDOCK_AGENT_TOKEN", "AGENTSDOCK_GEMINI_INFERENCE_KEY",
    "AGENTSDOCK_PUBLISH_TOKEN", "AGENTSDOCK_PROVIDER_AUTHORITY_FILE", "AGENTSDOCK_CHAT_ID",
    "AGENTSDOCK_PROVIDER_AUTHORITY_ACTIONS", "AGENTSDOCK_PROVIDER_JOBS_ACCESS",
    "AGENTSDOCK_PROVIDER_SERVER_ORIGIN", "AGENTSDOCK_PROVIDER_FINAL_RESULT_HANDOFF",
    "AGENTSDOCK_PROVIDER_TEAM_MAIL_PREBOUND", "AGENTSDOCK_CROSS_CHAT_MODE",
    "AGENTSDOCK_CROSS_CHAT_RESPONSE_EXCHANGE_ID", "AGENTSDOCK_CROSS_CHAT_RESPONSE_INBOUND_LEG_ID",
    "AGENTSDOCK_CROSS_CHAT_RESPONSE_FOLLOWUP", "AGENTSDOCK_CROSS_CHAT_RESPONSE_ROUTE_ID",
    "AGENTSDOCK_CROSS_CHAT_RESPONSE_MODE",
];
const SCRUBBED_PREFIX_ENV_KEYS: &[&str] = &["ZENITHDOCK_", "ZENITHBOT_", "CLAUDECODE", "TMUX"];

pub fn is_scrubbed_env_key(key: &str) -> bool {
    SCRUBBED_EXACT_ENV_KEYS.contains(&key) || SCRUBBED_PREFIX_ENV_KEYS.iter().any(|p| key.starts_with(p))
}

/// Build a scrubbed subprocess environment stripping server/provider secrets and injecting defaults.
pub fn build_scrubbed_env<I: IntoIterator<Item = (String, String)>>(base: I) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base.into_iter().filter(|(k, _)| !is_scrubbed_env_key(k)).collect();
    let home = env.get("HOME").cloned().filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("HOME").unwrap_or_else(|_| "/".into()));
    let existing_path = env.get("PATH").cloned().unwrap_or_else(|| "/usr/bin:/bin".into());
    let mut path_parts = vec![
        format!("{home}/.local/bin"), format!("{home}/.npm-global/bin"),
        format!("{home}/.cargo/bin"), format!("{home}/.bun/bin"),
        format!("{home}/.opencode/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into(),
    ];
    if let Ok(rd) = std::fs::read_dir(Path::new(&home).join(".nvm/versions/node")) {
        let mut vs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        vs.sort();
        vs.reverse();
        path_parts.extend(vs.into_iter().map(|v| v.join("bin").to_string_lossy().into_owned()));
    }
    for part in existing_path.split(':') {
        if !part.is_empty() && !path_parts.iter().any(|e| e == part) { path_parts.push(part.into()); }
    }
    env.insert("PATH".into(), path_parts.join(":"));

    let mut no_proxy: Vec<String> = env.get("NO_PROXY").or_else(|| env.get("no_proxy"))
        .map(String::as_str).unwrap_or("").split(',').map(str::trim)
        .filter(|s| !s.is_empty()).map(ToString::to_string).collect();
    for host in ["127.0.0.1", "localhost", "::1"] {
        if !no_proxy.iter().any(|h| h.eq_ignore_ascii_case(host)) { no_proxy.push(host.into()); }
    }
    let merged_np = no_proxy.join(",");
    env.insert("NO_PROXY".into(), merged_np.clone());
    env.insert("no_proxy".into(), merged_np);
    env.entry("BASH_MAX_TIMEOUT_MS".into()).or_insert_with(|| "600000".into());
    env.entry("CLAUDE_CODE_ENTRYPOINT".into()).or_insert_with(|| "sdk-py".into());
    env
}

pub fn scrub_subprocess_env(cmd: &mut tokio::process::Command) {
    cmd.env_clear();
    cmd.envs(build_scrubbed_env(std::env::vars()));
}

pub fn scrub_std_subprocess_env(cmd: &mut std::process::Command) {
    cmd.env_clear();
    cmd.envs(build_scrubbed_env(std::env::vars()));
}

pub fn configure_process_group(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(not(unix))]
    let _ = cmd;
}

pub fn configure_std_process_group(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminateReport {
    pub pid: u32, pub sent_sigint: bool, pub sent_sigterm: bool, pub sent_sigkill: bool,
    pub descendants_signaled: usize, pub exited: bool,
}

#[cfg(unix)]
fn pid_is_alive(pid: u32) -> bool {
    pid > 0 && pid <= i32::MAX as u32 && matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    )
}

#[cfg(unix)]
fn collect_descendant_pids(root_pid: u32) -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps").args(["-eo", "pid=,ppid="]).output() else { return Vec::new(); };
    if !out.status.success() { return Vec::new(); }
    let mut map: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = line.split_whitespace();
        if let (Some(Ok(p)), Some(Ok(pp))) = (it.next().map(str::parse::<u32>), it.next().map(str::parse::<u32>)) {
            map.entry(pp).or_default().push(p);
        }
    }
    let (mut desc, mut stack, mut seen) = (Vec::new(), vec![root_pid], HashSet::from([root_pid]));
    while let Some(cur) = stack.pop() {
        if let Some(kids) = map.get(&cur) {
            for &k in kids { if seen.insert(k) { desc.push(k); stack.push(k); } }
        }
    }
    desc
}

#[cfg(unix)]
fn signal_tree(pid: u32, descendants: &[u32], sig: nix::sys::signal::Signal) -> bool {
    use nix::sys::signal::{kill, killpg};
    use nix::unistd::Pid;
    if pid == 0 || pid > i32::MAX as u32 { return false; }
    let mut sent = killpg(Pid::from_raw(pid as i32), sig).is_ok() | kill(Pid::from_raw(pid as i32), sig).is_ok();
    for &d in descendants {
        if d > 0 && d <= i32::MAX as u32 { sent |= kill(Pid::from_raw(d as i32), sig).is_ok(); }
    }
    sent
}

/// Escalate SIGINT -> SIGTERM -> SIGKILL across `-pgid` and discovered descendants.
pub async fn terminate_process_tree(pid: u32, grace_ms: u64) -> TerminateReport {
    #[cfg(unix)]
    {
        use nix::sys::signal::Signal;
        if pid == 0 || !pid_is_alive(pid) {
            return TerminateReport { pid, sent_sigint: false, sent_sigterm: false, sent_sigkill: false, descendants_signaled: 0, exited: true };
        }
        let wait_exited = |ms: u64| async move {
            let deadline = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < deadline {
                if !pid_is_alive(pid) { return true; }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            !pid_is_alive(pid)
        };
        let d1 = collect_descendant_pids(pid);
        let sent_sigint = signal_tree(pid, &d1, Signal::SIGINT);
        if wait_exited((grace_ms / 2).max(20)).await {
            return TerminateReport { pid, sent_sigint, sent_sigterm: false, sent_sigkill: false, descendants_signaled: d1.len(), exited: true };
        }
        let d2 = collect_descendant_pids(pid);
        let sent_sigterm = signal_tree(pid, &d2, Signal::SIGTERM);
        if wait_exited(grace_ms.max(40)).await {
            return TerminateReport { pid, sent_sigint, sent_sigterm, sent_sigkill: false, descendants_signaled: d2.len(), exited: true };
        }
        let d3 = collect_descendant_pids(pid);
        let sent_sigkill = signal_tree(pid, &d3, Signal::SIGKILL);
        TerminateReport { pid, sent_sigint, sent_sigterm, sent_sigkill, descendants_signaled: d3.len(), exited: wait_exited(150).await }
    }
    #[cfg(not(unix))]
    {
        let _ = grace_ms;
        TerminateReport { pid, sent_sigint: false, sent_sigterm: false, sent_sigkill: false, descendants_signaled: 0, exited: false }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderChildEntry {
    pub pid: u32, pub pgid: u32, pub kind: String, pub started_at: String, pub owner_pid: Option<u32>,
    #[serde(default)] pub boot_identity: String, #[serde(default)] pub process_start_identity: String,
    #[serde(default)] pub executable_identity: String, #[serde(default)] pub command_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProviderChildrenFile { #[serde(default)] children: Vec<ProviderChildEntry> }

/// Durable `<state_dir>/admin/provider-children.json` ledger + startup orphan reaper.
pub struct ProviderChildrenLedger { path: PathBuf, lock: Mutex<()> }

impl ProviderChildrenLedger {
    pub fn new(state_dir: &Path) -> Self {
        Self { path: state_dir.join("admin").join("provider-children.json"), lock: Mutex::new(()) }
    }
    pub fn path(&self) -> &Path { &self.path }

    pub fn read_entries(&self) -> Vec<ProviderChildEntry> {
        std::fs::read_to_string(&self.path).ok()
            .and_then(|raw| serde_json::from_str::<ProviderChildrenFile>(&raw).ok())
            .map(|f| f.children.into_iter().filter(|e| e.pid > 0 && e.pgid > 0).collect())
            .unwrap_or_default()
    }

    fn write_entries_locked(&self, entries: &[ProviderChildEntry]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let body = serde_json::to_vec_pretty(&ProviderChildrenFile { children: entries.to_vec() })?;
        let tmp = self.path.with_file_name(format!(".provider-children.{}.{}.tmp", std::process::id(), &Uuid::new_v4().simple().to_string()[..8]));
        write_private_atomic_file(&tmp, &self.path, &body)?;
        Ok(())
    }

    pub fn register(&self, pid: u32, pgid: u32, kind: &str) -> Result<ProviderChildEntry> {
        let _g = self.lock.lock();
        let mut entries: Vec<_> = self.read_entries().into_iter().filter(|e| e.pid != pid).collect();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()
            .map(|raw| String::from_utf8_lossy(&raw.into_iter().map(|b| if b == 0 { b' ' } else { b }).collect::<Vec<_>>()).trim().to_string())
            .unwrap_or_else(|| ps_column(pid, "command"));
        let entry = ProviderChildEntry {
            pid, pgid, kind: kind.chars().take(64).collect(), started_at: Utc::now().to_rfc3339(),
            owner_pid: Some(std::process::id()), boot_identity: host_boot_identity(),
            process_start_identity: process_start_identity(pid),
            executable_identity: process_executable_identity(pid),
            command_fingerprint: hex::encode(Sha256::digest(cmdline.as_bytes()))[..32].to_string(),
        };
        entries.push(entry.clone());
        self.write_entries_locked(&entries)?;
        Ok(entry)
    }

    pub fn unregister(&self, pid: u32) -> Result<()> {
        let _g = self.lock.lock();
        let remaining: Vec<_> = self.read_entries().into_iter().filter(|e| e.pid != pid).collect();
        self.write_entries_locked(&remaining)
    }

    pub fn reap_orphans(&self) -> usize {
        let _g = self.lock.lock();
        let entries = self.read_entries();
        if entries.is_empty() { return 0; }
        let (own_pid, boot) = (std::process::id(), host_boot_identity());
        let (mut surviving, mut reaped) = (Vec::new(), 0usize);
        for entry in entries {
            #[cfg(unix)]
            {
                if !pid_is_alive(entry.pid) { continue; }
                if !boot.is_empty() && !entry.boot_identity.is_empty() && entry.boot_identity != boot { continue; }
                if !entry.process_start_identity.is_empty() {
                    let live = process_start_identity(entry.pid);
                    if !live.is_empty() && live != entry.process_start_identity { continue; }
                }
                if !entry.executable_identity.is_empty() {
                    let live = process_executable_identity(entry.pid);
                    if !live.is_empty() && live != entry.executable_identity { continue; }
                }
                let ppid = proc_stat_field(entry.pid, 1).and_then(|s| s.parse::<u32>().ok())
                    .or_else(|| ps_column(entry.pid, "ppid").parse::<u32>().ok());
                if ppid == Some(own_pid) || entry.owner_pid == Some(own_pid) { surviving.push(entry); continue; }
                let owner_dead = entry.owner_pid.map(|op| op != own_pid && !pid_is_alive(op)).unwrap_or(false);
                if ppid != Some(1) && !owner_dead { surviving.push(entry); continue; }
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(entry.pgid as i32), nix::sys::signal::Signal::SIGKILL);
                let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(entry.pid as i32), nix::sys::signal::Signal::SIGKILL);
                reaped += 1;
            }
            #[cfg(not(unix))]
            { let _ = (own_pid, &boot, &mut reaped); surviving.push(entry); }
        }
        let _ = self.write_entries_locked(&surviving);
        reaped
    }
}

pub fn write_private_atomic_file(tmp: &Path, dst: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    std::fs::write(tmp, data)?;
    if let Err(err) = std::fs::rename(tmp, dst) { let _ = std::fs::remove_file(tmp); return Err(err); }
    Ok(())
}

fn ps_column(pid: u32, col: &str) -> String {
    std::process::Command::new("ps").args(["-o", &format!("{col}="), "-p", &pid.to_string()]).output()
        .ok().filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

fn proc_stat_field(pid: u32, idx: usize) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.rfind(')')?;
    stat[end + 2..].split_whitespace().nth(idx).map(ToString::to_string)
}

fn host_boot_identity() -> String {
    if let Ok(id) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        let t = id.trim();
        if !t.is_empty() { return format!("linux:{}", &t[..t.len().min(200)]); }
    }
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("/usr/sbin/sysctl").args(["-n", "kern.boottime"]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
            if !s.is_empty() { return format!("darwin:{}", &s[..s.len().min(220)]); }
        }
    }
    String::new()
}

fn process_start_identity(pid: u32) -> String {
    if let Some(ticks) = proc_stat_field(pid, 19) { return format!("linux-ticks:{ticks}"); }
    let ls = ps_column(pid, "lstart").split_whitespace().collect::<Vec<_>>().join(" ");
    if ls.is_empty() { String::new() } else { format!("ps-lstart:{ls}") }
}

fn process_executable_identity(pid: u32) -> String {
    if let Ok(t) = std::fs::read_link(format!("/proc/{pid}/exe")) { return format!("proc-exe:{}", t.to_string_lossy()); }
    let comm = ps_column(pid, "comm");
    if comm.is_empty() { String::new() } else { format!("ps-comm:{comm}") }
}

/// Ring buffer retaining only the **tail** (last `capacity` bytes, default 16 KiB) of stderr.
#[derive(Debug, Clone)]
pub struct StderrTailRing { buf: VecDeque<u8>, capacity: usize, total_bytes_seen: u64 }

impl Default for StderrTailRing { fn default() -> Self { Self::new(DEFAULT_STDERR_TAIL_BYTES) } }

impl StderrTailRing {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self { buf: VecDeque::with_capacity(cap.min(64 * 1024)), capacity: cap, total_bytes_seen: 0 }
    }
    pub fn push(&mut self, chunk: &[u8]) {
        self.total_bytes_seen = self.total_bytes_seen.saturating_add(chunk.len() as u64);
        if chunk.len() >= self.capacity {
            self.buf.clear();
            self.buf.extend(&chunk[chunk.len() - self.capacity..]);
            return;
        }
        let overflow = (self.buf.len() + chunk.len()).saturating_sub(self.capacity);
        if overflow > 0 { self.buf.drain(..overflow); }
        self.buf.extend(chunk);
    }
    pub fn len(&self) -> usize { self.buf.len() }
    pub fn is_empty(&self) -> bool { self.buf.is_empty() }
    pub fn truncated(&self) -> bool { self.total_bytes_seen > self.capacity as u64 }
    pub fn total_bytes_seen(&self) -> u64 { self.total_bytes_seen }
    pub fn as_bytes(&self) -> Vec<u8> {
        let (a, b) = self.buf.as_slices();
        let mut out = Vec::with_capacity(a.len() + b.len());
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }
    pub fn to_string_lossy(&self) -> String { String::from_utf8_lossy(&self.as_bytes()).into_owned() }
}

pub async fn drain_stderr_tail<R: AsyncRead + Unpin>(mut reader: R, capacity: usize) -> std::io::Result<StderrTailRing> {
    let (mut ring, mut tmp) = (StderrTailRing::new(capacity), [0u8; 4096]);
    loop {
        let n = reader.read(&mut tmp).await?;
        if n == 0 { break; }
        ring.push(&tmp[..n]);
    }
    Ok(ring)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamLineOutcome { Line(Vec<u8>), Oversized { bytes_discarded: usize }, Eof }

/// Read an arbitrary-length NDJSON line up to `max_bytes` (16 MiB+); cleanly drain oversized lines.
pub async fn read_unbounded_line<R: AsyncBufRead + Unpin>(reader: &mut R, max_bytes: usize) -> std::io::Result<StreamLineOutcome> {
    let (limit, mut out, mut oversized, mut discarded) = (max_bytes.max(1), Vec::new(), false, 0usize);
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if oversized { StreamLineOutcome::Oversized { bytes_discarded: discarded } }
                else if out.is_empty() { StreamLineOutcome::Eof } else { StreamLineOutcome::Line(out) });
        }
        let nl_pos = buf.iter().position(|&b| b == b'\n');
        let take = nl_pos.map(|p| p + 1).unwrap_or(buf.len());
        let slice = &buf[..nl_pos.unwrap_or(buf.len())];
        if !oversized {
            if out.len().saturating_add(slice.len()) > limit {
                oversized = true;
                discarded = out.len().saturating_add(slice.len());
                out.clear();
                out.shrink_to_fit();
            } else { out.extend_from_slice(slice); }
        } else { discarded = discarded.saturating_add(slice.len()); }
        reader.consume(take);
        if nl_pos.is_some() {
            if oversized { return Ok(StreamLineOutcome::Oversized { bytes_discarded: discarded }); }
            if out.last() == Some(&b'\r') { out.pop(); }
            return Ok(StreamLineOutcome::Line(out));
        }
    }
}

/// Write prompt payload to child stdin asynchronously concurrently with stdout/stderr readers.
pub fn write_stdin_async<W: AsyncWrite + Unpin + Send + 'static>(mut stdin: W, payload: Vec<u8>) -> JoinHandle<std::io::Result<()>> {
    tokio::spawn(async move {
        if !payload.is_empty() { stdin.write_all(&payload).await?; }
        stdin.shutdown().await
    })
}

/// Resolve session cwd; fall back to `default_cwd` (NEVER silent `/tmp`) and emit `cwd_fallback`.
pub fn resolve_session_cwd(
    store: &ServerStore, session_id: &str, run_id: &str, requested_cwd: Option<&str>, default_cwd: &Path,
) -> Result<(PathBuf, bool)> {
    let requested = requested_cwd.map(str::trim).unwrap_or("");
    if !requested.is_empty() && Path::new(requested).is_dir() { return Ok((PathBuf::from(requested), false)); }
    let fallback = if default_cwd.is_dir() { default_cwd.to_path_buf() }
        else if let Some(p) = std::env::var("AGENTSDOCK_AGENT_CWD").ok().map(|v| PathBuf::from(v.trim())).filter(|p| p.is_dir()) { p }
        else { PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into())) };
    let mut ev = Event { event_type: "cwd_fallback".into(), run_id: Some(run_id.into()), ..Default::default() };
    ev.extra.insert("requested_cwd".into(), serde_json::json!(requested));
    ev.extra.insert("cwd".into(), serde_json::json!(fallback.to_string_lossy().as_ref()));
    store.append_event(session_id, ev, 0)?;
    Ok((fallback, true))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleAction { Active, Warn { idle_seconds: u64 }, Kill { idle_seconds: u64 } }

#[derive(Debug, Clone)]
pub struct IdleWatchdog { last_activity: Instant, warn_after: Duration, kill_after: Duration, warned: bool }

impl IdleWatchdog {
    pub fn new(warn_seconds: u64, kill_seconds: u64) -> Self { Self::at(Instant::now(), warn_seconds, kill_seconds) }
    pub fn at(now: Instant, warn_seconds: u64, kill_seconds: u64) -> Self {
        Self { last_activity: now, warn_after: Duration::from_secs(warn_seconds), kill_after: Duration::from_secs(kill_seconds.max(warn_seconds)), warned: false }
    }
    pub fn record_activity(&mut self, now: Instant) { self.last_activity = now; self.warned = false; }
    pub fn poll(&mut self, now: Instant) -> IdleAction {
        let idle = now.saturating_duration_since(self.last_activity);
        if idle >= self.kill_after { return IdleAction::Kill { idle_seconds: idle.as_secs() }; }
        if !self.warned && idle >= self.warn_after { self.warned = true; return IdleAction::Warn { idle_seconds: idle.as_secs() }; }
        IdleAction::Active
    }
    pub fn emit_idle_warning(store: &ServerStore, session_id: &str, run_id: &str, backend: Backend, idle_seconds: u64) -> Result<Event> {
        let mut ev = Event {
            event_type: "idle_warning".into(), run_id: Some(run_id.into()), backend: Some(backend),
            message: Some(format!("No provider activity for {idle_seconds}s")), ..Default::default()
        };
        ev.extra.insert("idle_seconds".into(), serde_json::json!(idle_seconds));
        store.append_event(session_id, ev, 0)
    }
}

pub fn is_model_capacity_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("at capacity") || lower.contains("overloaded")
}

#[derive(Debug, Clone)]
pub struct ModelCapacityResendContext {
    pub shutting_down: bool, pub has_purpose: bool, pub session_busy: bool,
    pub has_queued_turns: bool, pub has_run_now: bool, pub stopped: bool,
    pub exit_code: Option<i32>, pub backend: Backend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCapacityResendDecision { pub prompt: String, pub attempt: usize, pub client_capabilities: Vec<String> }

#[derive(Default)]
pub struct ModelCapacityResendTracker { state: Mutex<(HashSet<String>, HashMap<String, usize>)> }

impl ModelCapacityResendTracker {
    pub fn new() -> Self { Self::default() }
    pub fn note_error_message(&self, run_id: &str, message: &str) -> bool {
        if !run_id.is_empty() && is_model_capacity_error(message) { self.state.lock().0.insert(run_id.into()); true } else { false }
    }
    pub fn reset_session(&self, session_id: &str) { self.state.lock().1.remove(session_id); }
    pub fn attempts(&self, session_id: &str) -> usize { self.state.lock().1.get(session_id).copied().unwrap_or(0) }
    pub fn evaluate_turn_finished(&self, session_id: &str, run_id: &str, ctx: &ModelCapacityResendContext) -> Option<ModelCapacityResendDecision> {
        let mut guard = self.state.lock();
        let (runs, attempts) = &mut *guard;
        if !runs.remove(run_id) || ctx.stopped || ctx.exit_code == Some(0) { attempts.remove(session_id); return None; }
        if ctx.shutting_down || ctx.has_purpose || ctx.session_busy || ctx.has_queued_turns || ctx.has_run_now { return None; }
        let cur = attempts.get(session_id).copied().unwrap_or(0);
        if cur >= MODEL_CAPACITY_RESEND_LIMIT { return None; }
        attempts.insert(session_id.into(), cur + 1);
        let client_capabilities = match ctx.backend {
            Backend::Codex => vec![CODEX_INTERACTIVE_CLIENT_CAPABILITY.into()],
            Backend::Claude => vec![CLAUDE_SDK_INTERACTIVE_CLIENT_CAPABILITY.into()],
            _ => Vec::new(),
        };
        Some(ModelCapacityResendDecision { prompt: MODEL_CAPACITY_RESEND_PROMPT.into(), attempt: cur + 1, client_capabilities })
    }
}

pub fn json_error(status: StatusCode, detail: impl Into<serde_json::Value>) -> Response {
    (status, Json(serde_json::json!({ "detail": detail.into() }))).into_response()
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn require_native_admin_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if !store.has_auth_token() { return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "Server authentication token is not configured.")); }
    if headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE)
        || headers.contains_key(header::AUTHORIZATION) || headers.keys().any(|k| k.as_str().starts_with("sec-fetch-"))
    {
        return Err(json_error(StatusCode::FORBIDDEN, "Native admin control rejects browser/cookie/bearer headers."));
    }
    let ad: Vec<_> = headers.get_all("x-agentsdock-token").iter().filter_map(|v| v.to_str().ok()).collect();
    let zd: Vec<_> = headers.get_all("x-zenithdock-token").iter().filter_map(|v| v.to_str().ok()).collect();
    if ad.len() + zd.len() != 1 || !store.authorize_token(ad.first().or_else(|| zd.first()).copied()) {
        return Err(json_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    }
    Ok(())
}

pub fn require_session_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token"))
        .and_then(|v| v.to_str().ok()).map(ToString::to_string)
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer ")).map(ToString::to_string));
    if store.authorize_token(tok.as_deref()) { Ok(()) } else { Err(json_error(StatusCode::UNAUTHORIZED, "Unauthorized")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[test]
    fn scrub_env_and_stderr_tail_ring() {
        let scrubbed = build_scrubbed_env(vec![
            ("HOME".into(), "/Users/t".into()), ("PATH".into(), "/usr/bin".into()),
            ("AGENTSDOCK_TOKEN".into(), "s1".into()), ("AGENTSDOCK_AGENT_TOKEN".into(), "s2".into()),
            ("ZENITHDOCK_AGENT_TOKEN".into(), "s3".into()), ("ZENITHBOT_X".into(), "s4".into()),
            ("AGENTSDOCK_GEMINI_INFERENCE_KEY".into(), "s5".into()), ("AGENTSDOCK_PUBLISH_TOKEN".into(), "s6".into()),
            ("AGENTSDOCK_PROVIDER_AUTHORITY_FILE".into(), "/a".into()), ("CLAUDECODE".into(), "1".into()),
            ("CLAUDECODE_X".into(), "2".into()), ("TMUX".into(), "/t".into()), ("TMUX_PANE".into(), "%1".into()),
            ("SAFE".into(), "ok".into()),
        ]);
        for k in ["AGENTSDOCK_TOKEN", "AGENTSDOCK_AGENT_TOKEN", "ZENITHDOCK_AGENT_TOKEN", "ZENITHBOT_X",
                  "AGENTSDOCK_GEMINI_INFERENCE_KEY", "AGENTSDOCK_PUBLISH_TOKEN", "AGENTSDOCK_PROVIDER_AUTHORITY_FILE",
                  "CLAUDECODE", "CLAUDECODE_X", "TMUX", "TMUX_PANE"] {
            assert!(!scrubbed.contains_key(k), "{k} leaked");
        }
        assert_eq!((scrubbed["SAFE"].as_str(), scrubbed["BASH_MAX_TIMEOUT_MS"].as_str(), scrubbed["CLAUDE_CODE_ENTRYPOINT"].as_str()), ("ok", "600000", "sdk-py"));
        assert!(scrubbed["PATH"].contains("/Users/t/.local/bin") && scrubbed["NO_PROXY"].contains("127.0.0.1"));
        let mut ring = StderrTailRing::default();
        ring.push(&vec![b'A'; 20_000]);
        ring.push(&vec![b'Z'; 4_096]);
        assert!(ring.truncated() && ring.len() == DEFAULT_STDERR_TAIL_BYTES);
        assert!(ring.as_bytes()[DEFAULT_STDERR_TAIL_BYTES - 4096..].iter().all(|&c| c == b'Z'));
    }

    #[tokio::test]
    async fn unbounded_line_stdin_async_and_process_tree_ledger() {
        let stream = [format!("{}\n", "x".repeat(256 * 1024)).into_bytes(), format!("{}\n", "y".repeat(600 * 1024)).into_bytes(), b"ok\n".to_vec()].concat();
        let mut r = BufReader::new(&stream[..]);
        assert_eq!(read_unbounded_line(&mut r, 512 * 1024).await.unwrap(), StreamLineOutcome::Line(vec![b'x'; 256 * 1024]));
        assert!(matches!(read_unbounded_line(&mut r, 512 * 1024).await.unwrap(), StreamLineOutcome::Oversized { bytes_discarded: 614400 }));
        assert_eq!(read_unbounded_line(&mut r, 512 * 1024).await.unwrap(), StreamLineOutcome::Line(b"ok".to_vec()));
        assert_eq!(read_unbounded_line(&mut r, 512 * 1024).await.unwrap(), StreamLineOutcome::Eof);

        let payload = vec![b'p'; 192 * 1024];
        let (mut dr, dw) = tokio::io::duplex(4096);
        let h = write_stdin_async(dw, payload.clone());
        let mut got = Vec::new();
        dr.read_to_end(&mut got).await.unwrap();
        h.await.unwrap().unwrap();
        assert_eq!(got.len(), payload.len());

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let ledger = ProviderChildrenLedger::new(dir.path());
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.args(["-c", "sleep 30 & wait"]);
            scrub_subprocess_env(&mut cmd);
            configure_process_group(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            let pid = child.id().unwrap();
            ledger.register(pid, pid, "test-child").unwrap();
            assert_eq!(ledger.read_entries().len(), 1);
            let rep = terminate_process_tree(pid, 80).await;
            let _ = child.wait().await;
            assert!(rep.sent_sigint && (rep.exited || !pid_is_alive(pid)));
            ledger.unregister(pid).unwrap();
            assert!(ledger.read_entries().is_empty());
        }
    }

    #[test]
    fn cwd_fallback_idle_watchdog_and_model_capacity_resend() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let store = ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "hub".into(), "tok".into()).unwrap();
        let sess = store.create_session(None, "CWD".into(), Backend::Claude, None, None, None, None).unwrap();
        assert_eq!(resolve_session_cwd(&store, &sess.id, "r1", Some(dir.path().join("missing").to_str().unwrap()), &ws).unwrap(), (ws, true));

        let now = Instant::now();
        let mut wd = IdleWatchdog::at(now, IDLE_WARN_SECONDS, IDLE_KILL_SECONDS);
        assert_eq!(wd.poll(now + Duration::from_secs(IDLE_WARN_SECONDS)), IdleAction::Warn { idle_seconds: IDLE_WARN_SECONDS });
        IdleWatchdog::emit_idle_warning(&store, &sess.id, "r1", Backend::Claude, IDLE_WARN_SECONDS).unwrap();
        assert_eq!(wd.poll(now + Duration::from_secs(IDLE_KILL_SECONDS)), IdleAction::Kill { idle_seconds: IDLE_KILL_SECONDS });
        let evs = store.load_events_page(&sess.id, 0, None, 10).unwrap();
        assert_eq!((evs[0].event_type.as_str(), evs[1].event_type.as_str()), ("cwd_fallback", "idle_warning"));

        let tr = ModelCapacityResendTracker::new();
        assert!(is_model_capacity_error("AT CAPACITY") && is_model_capacity_error("overloaded") && !is_model_capacity_error("529"));
        let ctx = ModelCapacityResendContext {
            shutting_down: false, has_purpose: false, session_busy: false, has_queued_turns: false,
            has_run_now: false, stopped: false, exit_code: Some(1), backend: Backend::Codex,
        };
        tr.note_error_message("rg", "overloaded");
        assert!(tr.evaluate_turn_finished("s1", "rg", &ModelCapacityResendContext { has_purpose: true, ..ctx.clone() }).is_none());
        for i in 1..=MODEL_CAPACITY_RESEND_LIMIT {
            let rid = format!("r{i}");
            tr.note_error_message(&rid, "at capacity");
            let d = tr.evaluate_turn_finished("s1", &rid, &ctx).unwrap();
            assert_eq!((d.prompt.as_str(), d.attempt, d.client_capabilities[0].as_str()), ("go on", i, "codex_interactive_v1"));
        }
        tr.note_error_message("r6", "overloaded");
        assert!(tr.evaluate_turn_finished("s1", "r6", &ctx).is_none());
        assert!(tr.evaluate_turn_finished("s1", "rclean", &ModelCapacityResendContext { exit_code: Some(0), ..ctx.clone() }).is_none());
        tr.note_error_message("rc", "overloaded");
        assert_eq!(tr.evaluate_turn_finished("s1", "rc", &ModelCapacityResendContext { backend: Backend::Claude, ..ctx }).unwrap().client_capabilities, vec!["claude_sdk_interactive_v1"]);
    }
}
