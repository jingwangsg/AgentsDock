//! Server runtime config, env loading, legacy aliases, exclusive state-dir locks,
//! persistent server identity, NOFILE raising, log redaction, and graceful shutdown.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use uuid::Uuid;

/// Strict semver release version: `/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-beta\.([1-9]\d*))?$/`.
pub const RELEASE_VERSION: &str = "2.0.0-beta.1";
pub const DEFAULT_NOFILE_LIMIT: u64 = 16_384;
pub const DEFAULT_GRACEFUL_SHUTDOWN_SECONDS: u64 = 20;
pub const MAX_GRACEFUL_SHUTDOWN_SECONDS: u64 = 60;
pub const SHUTDOWN_PHASE_TIMEOUT_SECONDS: u64 = 5;
pub const SERVER_DISPLAY_NAME_MAX_BYTES: usize = 160;

pub fn is_valid_release_version(version: &str) -> bool {
    let (core, beta) = match version.split_once("-beta.") {
        Some((c, b)) => (c, Some(b)),
        None if version.contains('-') => return false,
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let valid_num = |s: &str, allow_zero: bool| {
        !s.is_empty()
            && s.bytes().all(|b| b.is_ascii_digit())
            && ((s == "0" && allow_zero) || !s.starts_with('0'))
    };
    parts.len() == 3
        && parts.iter().all(|p| valid_num(p, true))
        && beta.map_or(true, |b| valid_num(b, false))
}

pub fn config_env_file() -> PathBuf {
    if let Ok(explicit) = std::env::var("AGENTSDOCK_CONFIG_ENV_FILE") {
        if !explicit.trim().is_empty() {
            return expand_tilde(explicit.trim());
        }
    }
    if let Ok(dir) = std::env::var("AGENTS_SERVER_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return expand_tilde(dir.trim()).join("env");
        }
    }
    home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".config/agents-server/env")
}

pub fn parse_config_env_text(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some((raw_name, raw_val)) = line.split_once('=') else { continue };
        let name = raw_name.trim();
        let mut nb = name.bytes();
        let valid = matches!(nb.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
            && nb.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid {
            continue;
        }
        let val = raw_val.trim();
        let decoded = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            serde_json::from_str::<String>(val).unwrap_or_else(|_| val[1..val.len() - 1].into())
        } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
            val[1..val.len() - 1].to_string()
        } else {
            val.to_string()
        };
        out.push((name.to_string(), decoded));
    }
    out
}

/// Auto-load `~/.config/agents-server/env` without clobbering explicit process env vars.
pub fn load_config_env() -> Vec<String> {
    load_config_env_from(&config_env_file())
}

pub fn load_config_env_from(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let mut applied = BTreeSet::new();
    for (name, value) in parse_config_env_text(&text) {
        if std::env::var_os(&name).is_none() {
            std::env::set_var(&name, &value);
            applied.insert(name);
        }
    }
    applied.into_iter().collect()
}

/// Read an AgentsDock setting honoring `AGENTSDOCK_*` + legacy `ZENITHDOCK_*` / `ZENITHBOT_*`.
pub fn agentsdock_setting(name: &str) -> Option<String> {
    agentsdock_setting_with(name, |k| std::env::var(k).ok())
}

pub fn agentsdock_setting_or(name: &str, default: &str) -> String {
    agentsdock_setting(name).unwrap_or_else(|| default.to_string())
}

pub fn agentsdock_setting_with<F: FnMut(&str) -> Option<String>>(
    name: &str,
    mut lookup: F,
) -> Option<String> {
    for key in setting_env_candidates(name) {
        if let Some(val) = lookup(&key) {
            return Some(val);
        }
    }
    None
}

fn setting_env_candidates(name: &str) -> Vec<String> {
    match name.trim() {
        "AGENTS_SERVER_INSTANCE" => vec![
            "AGENTS_SERVER_INSTANCE".into(),
            "AGENTSDOCK_SERVER_INSTANCE".into(),
            "ZENITHDOCK_SERVER_INSTANCE".into(),
            "ZENITHBOT_SERVER_INSTANCE".into(),
        ],
        "AGENT_TOKEN" | "AGENTSDOCK_AGENT_TOKEN" | "AGENTSDOCK_TOKEN" => vec![
            "AGENTSDOCK_AGENT_TOKEN".into(),
            "AGENTSDOCK_TOKEN".into(),
            "ZENITHDOCK_AGENT_TOKEN".into(),
            "ZENITHDOCK_TOKEN".into(),
            "ZENITHBOT_AGENT_TOKEN".into(),
            "ZENITHBOT_TOKEN".into(),
        ],
        "STATE_DIR" | "AGENTSDOCK_STATE_DIR" => vec![
            "AGENTSDOCK_STATE_DIR".into(),
            "AGENTS_SERVER_STATE_DIR".into(),
            "ZENITHDOCK_STATE_DIR".into(),
            "ZENITHBOT_AGENT_DIR".into(),
            "ZENITHBOT_STATE_DIR".into(),
        ],
        other => {
            let suffix = other
                .strip_prefix("AGENTSDOCK_")
                .or_else(|| other.strip_prefix("ZENITHDOCK_"))
                .or_else(|| other.strip_prefix("ZENITHBOT_"))
                .unwrap_or(other);
            vec![
                format!("AGENTSDOCK_{suffix}"),
                format!("ZENITHDOCK_{suffix}"),
                format!("ZENITHBOT_{suffix}"),
            ]
        }
    }
}

pub fn resolve_state_dir() -> PathBuf {
    if let Some(configured) = agentsdock_setting("AGENTSDOCK_STATE_DIR") {
        if !configured.trim().is_empty() {
            return expand_tilde(configured.trim());
        }
    }
    home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".agentsdock")
}

pub fn canonical_server_display_name(
    configured: Option<&str>,
    fallback: Option<&str>,
) -> Result<String> {
    let raw = configured.unwrap_or("");
    if raw.chars().any(|c| c.is_control()) {
        bail!("AGENTSDOCK_SERVER_NAME must contain no control characters");
    }
    let normalized = if !raw.trim().is_empty() {
        raw.trim().to_string()
    } else {
        let fb = fallback.unwrap_or("AgentsServer");
        if fb.chars().any(|c| c.is_control()) {
            bail!("AGENTSDOCK_SERVER_NAME fallback contains control characters");
        }
        let t = fb.trim();
        if t.is_empty() { "AgentsServer" } else { t }.to_string()
    };
    if normalized.len() > SERVER_DISPLAY_NAME_MAX_BYTES {
        bail!("AGENTSDOCK_SERVER_NAME must be at most 160 UTF-8 bytes");
    }
    Ok(normalized)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

#[cfg(unix)]
mod unix_sys {
    use std::os::unix::io::RawFd;
    pub const LOCK_EX: i32 = 2;
    pub const LOCK_NB: i32 = 4;
    pub const LOCK_UN: i32 = 8;

    #[cfg(target_os = "macos")]
    pub const O_NOFOLLOW: i32 = 0x0100;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    pub const O_NOFOLLOW: i32 = 0o100000;
    #[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
    pub const O_NOFOLLOW: i32 = 0o400000;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub const O_NOFOLLOW: i32 = 0;

    #[cfg(target_os = "macos")]
    pub const O_CLOEXEC: i32 = 0x0100_0000;
    #[cfg(target_os = "linux")]
    pub const O_CLOEXEC: i32 = 0o2000000;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub const O_CLOEXEC: i32 = 0;

    #[cfg(target_os = "macos")]
    pub const RLIMIT_NOFILE: i32 = 8;
    #[cfg(not(target_os = "macos"))]
    pub const RLIMIT_NOFILE: i32 = 7;

    #[cfg(target_os = "macos")]
    pub const RLIM_INFINITY: u64 = 0x7fff_ffff_ffff_ffff;
    #[cfg(not(target_os = "macos"))]
    pub const RLIM_INFINITY: u64 = u64::MAX;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Rlimit {
        pub rlim_cur: u64,
        pub rlim_max: u64,
    }

    extern "C" {
        pub fn flock(fd: RawFd, operation: i32) -> i32;
        pub fn getuid() -> u32;
        pub fn getrlimit(resource: i32, rlp: *mut Rlimit) -> i32;
        pub fn setrlimit(resource: i32, rlp: *const Rlimit) -> i32;
    }
}

/// RAII guard locking BOTH `$STATE_DIR/admin/state-owner.lock` and `$STATE_DIR/.server-process.lock`
/// with strict `0700`/`0600` ownership checks and non-blocking exclusive `flock`.
pub struct StateDirLock {
    state_owner_lock: File,
    process_lock: File,
    state_owner_path: PathBuf,
    process_lock_path: PathBuf,
}
impl StateDirLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        ensure_private_dir(state_dir)?;
        let admin_dir = state_dir.join("admin");
        ensure_private_dir(&admin_dir)?;
        let process_lock_path = state_dir.join(".server-process.lock");
        let state_owner_path = admin_dir.join("state-owner.lock");
        let process_lock = open_and_lock_exclusive(&process_lock_path)?;
        let state_owner_lock = open_and_lock_exclusive(&state_owner_path)?;
        Ok(Self { state_owner_lock, process_lock, state_owner_path, process_lock_path })
    }
    pub fn state_owner_path(&self) -> &Path { &self.state_owner_path }
    pub fn process_lock_path(&self) -> &Path { &self.process_lock_path }
}

impl Drop for StateDirLock {
    fn drop(&mut self) {
        // load-bearing: explicit LOCK_UN releases the open-file-description lock even if a
        // concurrent thread forked a subprocess before exec; lock files are never unlinked.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                unix_sys::flock(self.state_owner_lock.as_raw_fd(), unix_sys::LOCK_UN);
                unix_sys::flock(self.process_lock.as_raw_fd(), unix_sys::LOCK_UN);
            }
        }
    }
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_dir() || meta.uid() != unsafe { unix_sys::getuid() } {
            bail!("state ownership directory {} must be an owned directory", path.display());
        }
        if (meta.mode() & 0o077) != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        if (fs::symlink_metadata(path)?.mode() & 0o022) != 0 {
            bail!("state ownership directory {} must not be writable by other users", path.display());
        }
    }
    Ok(())
}

fn open_and_lock_exclusive(path: &Path) -> Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(unix_sys::O_NOFOLLOW | unix_sys::O_CLOEXEC);
    }
    let file = opts.open(path).with_context(|| format!("failed to open {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::io::AsRawFd;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() || meta.uid() != unsafe { unix_sys::getuid() } || meta.nlink() != 1 {
            bail!("unsafe lock file: {}", path.display());
        }
        if (meta.mode() & 0o077) != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let after = file.metadata()?;
        if (after.mode() & 0o777) != 0o600 {
            bail!("state lock {} must have 0600 permissions", path.display());
        }
        if unsafe { unix_sys::flock(file.as_raw_fd(), unix_sys::LOCK_EX | unix_sys::LOCK_NB) } != 0 {
            bail!("another process owns {}: {}", path.display(), std::io::Error::last_os_error());
        }
        let lstat = fs::symlink_metadata(path)?;
        if lstat.dev() != after.dev() || lstat.ino() != after.ino() {
            bail!("lock file {} changed during acquisition", path.display());
        }
    }
    Ok(file)
}

pub fn read_server_identity(state_dir: &Path) -> Result<Option<String>> {
    let path = state_dir.join("server-identity");
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        bail!("invalid server identity in {}", path.display());
    }
    Ok(Some(trimmed.to_string()))
}

pub fn write_server_identity(state_dir: &Path, identity: &str) -> Result<bool> {
    let trimmed = identity.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(|c| c.is_control()) {
        bail!("invalid server identity");
    }
    fs::create_dir_all(state_dir)?;
    let target = state_dir.join("server-identity");
    if target.exists() {
        return Ok(false);
    }
    let tmp = state_dir.join(format!(".server-identity.tmp.{}", Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let res = (|| -> Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(format!("{trimmed}\n").as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match fs::hard_link(&tmp, &target) {
        Ok(()) => { let _ = fs::remove_file(&tmp); Ok(true) }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp);
            Ok(false)
        }
        Err(_) => { fs::rename(&tmp, &target)?; Ok(true) }
    }
}

pub fn load_or_create_server_identity(state_dir: &Path, fallback: Option<&str>) -> Result<String> {
    if let Some(existing) = read_server_identity(state_dir)? {
        return Ok(existing);
    }
    let candidate = fallback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("srv_{}", &Uuid::new_v4().simple().to_string()[..16]));
    if write_server_identity(state_dir, &candidate)? {
        Ok(candidate)
    } else {
        read_server_identity(state_dir)?.ok_or_else(|| anyhow!("server-identity disappeared"))
    }
}

pub fn raise_nofile_limit(target: u64) -> Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let mut rl = unix_sys::Rlimit { rlim_cur: 0, rlim_max: 0 };
        if unsafe { unix_sys::getrlimit(unix_sys::RLIMIT_NOFILE, &mut rl) } != 0 {
            bail!("getrlimit(RLIMIT_NOFILE) failed: {}", std::io::Error::last_os_error());
        }
        let wanted = if rl.rlim_max == unix_sys::RLIM_INFINITY { target } else { rl.rlim_max.min(target) };
        if rl.rlim_cur >= wanted {
            return Ok((rl.rlim_cur, rl.rlim_cur));
        }
        let next = unix_sys::Rlimit { rlim_cur: wanted, rlim_max: rl.rlim_max };
        if unsafe { unix_sys::setrlimit(unix_sys::RLIMIT_NOFILE, &next) } != 0 {
            bail!("setrlimit(RLIMIT_NOFILE) failed: {}", std::io::Error::last_os_error());
        }
        Ok((rl.rlim_cur, wanted))
    }
    #[cfg(not(unix))]
    { let _ = target; Ok((0, 0)) }
}

/// Redact `?token=` / `&token=` (incl. percent-encoded forms), `/share/<tok>`,
/// `Bearer <tok>`, and `agentsdock-token.<b64>` from logs.
pub fn redact_sensitive_log_text(input: &str) -> String {
    let s = redact_query_tokens(input);
    let s = redact_after_marker(&s, "/share/", |b| {
        !matches!(b, b'/' | b'?' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'')
    });
    let s = redact_after_marker(&s, "agentsdock-token.", |b| {
        !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'"' | b'\'')
    });
    redact_after_marker(&s, "Bearer ", |b| {
        !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b';' | b'"' | b'\'')
    })
}

fn redact_query_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'?' | b'&') {
            if let Some(eq_end) = match_encoded_token_param(input, i + 1) {
                out.push_str(&input[i..eq_end]);
                out.push_str("<redacted>");
                i = eq_end;
                while i < bytes.len()
                    && !matches!(bytes[i], b'&' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'')
                {
                    i += 1;
                }
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_encoded_token_param(s: &str, start: usize) -> Option<usize> {
    let mut pos = start;
    for (lit, pct) in [("t", "%74"), ("o", "%6f"), ("k", "%6b"), ("e", "%65"), ("n", "%6e")] {
        let rest = s.get(pos..)?;
        if rest.len() >= 1 && rest[..1].eq_ignore_ascii_case(lit) {
            pos += 1;
        } else if rest.len() >= 3 && rest[..3].eq_ignore_ascii_case(pct) {
            pos += 3;
        } else {
            return None;
        }
    }
    (s.as_bytes().get(pos) == Some(&b'=')).then_some(pos + 1)
}

fn redact_after_marker(input: &str, marker: &str, keep: impl Fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find(marker) {
        out.push_str(&rest[..idx + marker.len()]);
        let after = &rest[idx + marker.len()..];
        let n = after.bytes().take_while(|&b| keep(b)).count();
        if n > 0 {
            out.push_str("<redacted>");
            rest = &after[n..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Read `AGENTSDOCK_UVICORN_GRACEFUL_SHUTDOWN_SECONDS`, clamped to `20..=60` seconds.
pub fn configured_graceful_shutdown_budget() -> Duration {
    let secs = agentsdock_setting("UVICORN_GRACEFUL_SHUTDOWN_SECONDS")
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(DEFAULT_GRACEFUL_SHUTDOWN_SECONDS as f64, MAX_GRACEFUL_SHUTDOWN_SECONDS as f64))
        .unwrap_or(DEFAULT_GRACEFUL_SHUTDOWN_SECONDS as f64);
    Duration::from_secs_f64(secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhaseOutcome {
    Completed,
    TimedOut,
    BudgetExhausted,
}

pub struct GracefulShutdownCoordinator {
    total_budget: Duration,
    phase_timeout: Duration,
    tx: watch::Sender<bool>,
}

impl GracefulShutdownCoordinator {
    pub fn from_env() -> Arc<Self> {
        Self::new(
            configured_graceful_shutdown_budget(),
            Duration::from_secs(SHUTDOWN_PHASE_TIMEOUT_SECONDS),
        )
    }

    pub fn new(total_budget: Duration, phase_timeout: Duration) -> Arc<Self> {
        let (tx, _) = watch::channel(false);
        Arc::new(Self { total_budget, phase_timeout, tx })
    }

    pub fn total_budget(&self) -> Duration { self.total_budget }
    pub fn phase_timeout(&self) -> Duration { self.phase_timeout }
    pub fn subscribe(&self) -> watch::Receiver<bool> { self.tx.subscribe() }
    pub fn trigger(&self) { let _ = self.tx.send(true); }
    pub fn is_triggered(&self) -> bool { *self.tx.borrow() }
    pub async fn wait_for_os_signal(&self) -> &'static str {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let reason = tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = async {
                    if let Some(ref mut s) = sigterm { s.recv().await; }
                    else { std::future::pending::<()>().await; }
                } => "SIGTERM",
            };
            self.trigger();
            reason
        }
        #[cfg(not(unix))]
        { let _ = tokio::signal::ctrl_c().await; self.trigger(); "SIGINT" }
    }

    pub async fn run_bounded_phase<Fut: Future<Output = ()>>(
        &self,
        name: &str,
        started_at: Instant,
        fut: Fut,
    ) -> PhaseOutcome {
        let elapsed = started_at.elapsed();
        if elapsed >= self.total_budget {
            return PhaseOutcome::BudgetExhausted;
        }
        let deadline = self.phase_timeout.min(self.total_budget - elapsed);
        match tokio::time::timeout(deadline, fut).await {
            Ok(()) => PhaseOutcome::Completed,
            Err(_) => {
                tracing::warn!(phase = name, timeout_ms = deadline.as_millis() as u64, "shutdown phase timed out");
                PhaseOutcome::TimedOut
            }
        }
    }

    pub async fn execute_phases(
        &self,
        phases: Vec<(&'static str, Pin<Box<dyn Future<Output = ()> + Send>>)>,
    ) -> Vec<(&'static str, PhaseOutcome)> {
        self.trigger();
        let started_at = Instant::now();
        let mut results = Vec::with_capacity(phases.len());
        for (name, fut) in phases {
            results.push((name, self.run_bounded_phase(name, started_at, fut).await));
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_version_matches_strict_semver_beta_contract() {
        assert!(is_valid_release_version(RELEASE_VERSION) && is_valid_release_version("2.0.0") && is_valid_release_version("0.1.0-beta.12"));
        assert!(!is_valid_release_version("2.0.0-rust-alpha.1") && !is_valid_release_version("2.0.0-beta.0") && !is_valid_release_version("02.0.0"));
    }

    #[test]
    fn parse_and_load_config_env_preserves_explicit_env() {
        let dir = tempfile::tempdir().unwrap();
        let env_path = dir.path().join("env");
        let existing_key = "AGENTSDOCK_TEST_CFG_EXISTING_KEY";
        let loaded_key = "AGENTSDOCK_TEST_CFG_LOADED_KEY";
        std::env::set_var(existing_key, "from_process");
        std::env::remove_var(loaded_key);
        fs::write(&env_path, format!("# c\nexport {existing_key}=\"file\"\n{loaded_key}='ok val'\n9BAD=1\n")).unwrap();
        assert_eq!(load_config_env_from(&env_path), vec![loaded_key.to_string()]);
        assert_eq!(std::env::var(existing_key).unwrap(), "from_process");
        assert_eq!(std::env::var(loaded_key).unwrap(), "ok val");
        std::env::remove_var(existing_key);
        std::env::remove_var(loaded_key);
    }

    #[test]
    fn agentsdock_setting_honors_canonical_and_legacy_aliases() {
        let lookup = |pairs: &[(&str, &str)]| {
            let owned: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            move |k: &str| owned.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.clone())
        };
        assert_eq!(agentsdock_setting_with("AGENTSDOCK_AGENT_TOKEN", lookup(&[("ZENITHDOCK_AGENT_TOKEN", "z_tok")])), Some("z_tok".into()));
        assert_eq!(agentsdock_setting_with("AGENTSDOCK_STATE_DIR", lookup(&[("ZENITHBOT_AGENT_DIR", "/tmp/old")])), Some("/tmp/old".into()));
        assert_eq!(agentsdock_setting_with("AGENT_PORT", lookup(&[("ZENITHBOT_AGENT_PORT", "7999")])), Some("7999".into()));
        assert_eq!(agentsdock_setting_with("AGENTS_SERVER_INSTANCE", lookup(&[("AGENTS_SERVER_INSTANCE", "dev-1")])), Some("dev-1".into()));
    }

    #[test]
    fn state_dir_lock_enforces_exclusivity_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let lock1 = StateDirLock::acquire(dir.path()).expect("first acquisition must succeed");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(lock1.state_owner_path()).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(fs::metadata(lock1.process_lock_path()).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(StateDirLock::acquire(dir.path()).is_err());
        drop(lock1);
        let _lock2 = StateDirLock::acquire(dir.path()).expect("re-acquisition after drop must succeed");
    }

    #[test]
    fn persistent_server_identity_roundtrip_and_no_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_server_identity(dir.path()).unwrap(), None);
        assert_eq!(load_or_create_server_identity(dir.path(), Some("srv_fixed123")).unwrap(), "srv_fixed123");
        assert!(!write_server_identity(dir.path(), "srv_other").unwrap());
        assert_eq!(load_or_create_server_identity(dir.path(), Some("srv_other")).unwrap(), "srv_fixed123");
    }

    #[test]
    fn redact_sensitive_log_text_scrubs_tokens_and_share_links() {
        let out = redact_sensitive_log_text(
            "GET /api?token=sec123&%74%6f%6b%65%6e=sec456 /share/tok_abc/view Bearer jwt99 agentsdock-token.YWJj",
        );
        for secret in ["sec123", "sec456", "tok_abc", "jwt99", "YWJj"] {
            assert!(!out.contains(secret), "secret {secret} leaked in {out}");
        }
        assert!(out.contains("/share/<redacted>/view"));
    }

    #[test]
    fn raise_nofile_limit_succeeds() {
        let (old_soft, new_soft) = raise_nofile_limit(DEFAULT_NOFILE_LIMIT).unwrap();
        assert!(new_soft >= old_soft);
    }

    #[tokio::test]
    async fn graceful_shutdown_bounds_wedged_phase_and_runs_next_phase() {
        let coord = GracefulShutdownCoordinator::new(Duration::from_millis(250), Duration::from_millis(60));
        let mut rx = coord.subscribe();
        let outcomes = coord
            .execute_phases(vec![
                ("wedged", Box::pin(async { tokio::time::sleep(Duration::from_secs(5)).await })),
                ("fast", Box::pin(async { tokio::time::sleep(Duration::from_millis(5)).await })),
            ])
            .await;
        assert!(coord.is_triggered() && *rx.borrow_and_update());
        assert_eq!(outcomes, vec![("wedged", PhaseOutcome::TimedOut), ("fast", PhaseOutcome::Completed)]);
    }
}
