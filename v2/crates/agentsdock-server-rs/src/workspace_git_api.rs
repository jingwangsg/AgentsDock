use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event};
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

const MAX_OUTPUT: usize = 2 * 1024 * 1024;
const MAX_TEXT: usize = 2 * 1024 * 1024;
const MAX_COMPARE_FILES: usize = 5000;
const POINT_WORKTREE: &str = "WORKTREE";
const POINT_INDEX: &str = "INDEX";
const DEFAULT_SNAPSHOT_TIMEOUT_SECS: f64 = 15.0;
const SNAPSHOT_MAX_PATHS: usize = 20_000;
const SNAPSHOT_MAX_BYTES: u64 = 200 * 1024 * 1024;
const SNAPSHOT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const SNAPSHOT_DISCOVERY_MAX_BYTES: usize = 8 * 1024 * 1024;
const SNAPSHOT_INDEX_MAX_BYTES: u64 = 32 * 1024 * 1024;
const SNAPSHOT_MAX_PATH_BYTES: usize = 4096 * 4;

#[cfg(target_os = "macos")]
const O_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW_FLAG: i32 = 0x10000;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const O_NOFOLLOW_FLAG: i32 = 0x20000;

static REPO_LOCKS: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
fn repo_lock(root: &Path) -> parking_lot::MutexGuard<'static, ()> {
    let locks = REPO_LOCKS.get_or_init(|| (0..64).map(|_| Mutex::new(())).collect());
    let d = Sha256::digest(root.to_string_lossy().as_bytes());
    locks[u16::from_be_bytes([d[0], d[1]]) as usize % locks.len()].lock()
}

pub fn router(store: Arc<ServerStore>) -> Router {
    Router::new()
        .route("/api/sessions/:id/workspace/git", get(git_status_route))
        .route("/api/sessions/:id/workspace/git/status", get(git_status_route))
        .route("/api/sessions/:id/workspace/git/diff", get(git_diff_route))
        .route("/api/sessions/:id/workspace/git/conflict", get(git_conflict_route))
        .route("/api/sessions/:id/workspace/git/refs", get(git_refs_route))
        .route("/api/sessions/:id/workspace/git/compare", get(git_compare_route))
        .route("/api/sessions/:id/workspace/git/compare/diff", get(git_compare_diff_route))
        .route("/api/sessions/:id/workspace/git/action", post(git_action_route))
        .route("/api/sessions/:id/workspace/git/checkpoint/restore", post(git_checkpoint_restore_route))
        .route("/api/sessions/:id/diffs/:run_id", get(get_turn_diff_route).head(get_turn_diff_route))
        .with_state(store)
}

#[derive(Debug)]
pub(crate) struct GitErr {
    pub(crate) status: StatusCode,
    pub(crate) detail: serde_json::Value,
    headers: Vec<(header::HeaderName, String)>,
}
impl GitErr {
    fn fail(status: StatusCode, code: &str, msg: impl Into<String>) -> Self {
        Self { status, detail: serde_json::json!({ "code": code, "message": msg.into() }), headers: Vec::new() }
    }
    fn plain(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, detail: serde_json::Value::String(msg.into()), headers: Vec::new() }
    }
}
impl IntoResponse for GitErr {
    fn into_response(self) -> Response {
        let mut r = (self.status, Json(serde_json::json!({ "detail": self.detail }))).into_response();
        for (k, v) in self.headers { if let Ok(hv) = HeaderValue::from_str(&v) { r.headers_mut().insert(k, hv); } }
        r
    }
}

fn require_native_admin(store: &ServerStore, headers: &HeaderMap, query_has_token: bool) -> Result<(), GitErr> {
    if headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE)
        || headers.keys().any(|k| k.as_str().starts_with("sec-fetch-"))
    {
        return Err(GitErr::plain(StatusCode::FORBIDDEN, "forbidden"));
    }
    if !store.has_auth_token() {
        return Err(GitErr::plain(StatusCode::SERVICE_UNAVAILABLE, "This administrative control requires authenticated AgentsServer mode"));
    }
    if query_has_token || headers.contains_key(header::AUTHORIZATION) || headers.contains_key("sec-websocket-protocol") {
        return Err(GitErr::plain(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let a: Vec<_> = headers.get_all("x-agentsdock-token").iter().collect();
    let z: Vec<_> = headers.get_all("x-zenithdock-token").iter().collect();
    if a.len() + z.len() != 1 { return Err(GitErr::plain(StatusCode::UNAUTHORIZED, "unauthorized")); }
    let tok = a.first().or_else(|| z.first()).and_then(|v| v.to_str().ok());
    if store.authorize_token(tok) { Ok(()) } else { Err(GitErr::plain(StatusCode::UNAUTHORIZED, "unauthorized")) }
}

fn check_diff_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), GitErr> {
    if !store.has_auth_token() { return Ok(()); }
    if headers.contains_key("sec-websocket-protocol") { return Err(GitErr::plain(StatusCode::UNAUTHORIZED, "Unauthorized")); }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|s| s.strip_prefix("Bearer ")));
    if store.authorize_token(tok) { Ok(()) } else { Err(GitErr::plain(StatusCode::UNAUTHORIZED, "Unauthorized")) }
}

fn is_hex(s: &str, min_len: usize, max_len: usize) -> bool {
    (min_len..=max_len).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
fn valid_rev(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.contains("..") && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/@{}^~-".contains(&b))
}

struct Repo {
    root: PathBuf,
    gitdir: PathBuf,
    index: PathBuf,
    index_override: Option<PathBuf>,
    gix_shared: Option<gix::ThreadSafeRepository>,
}

#[derive(Clone, Debug)]
struct StatusEntry {
    x: char,
    y: char,
    path: String,
    original_path: Option<String>,
}

fn is_mode_type_change(a: gix::index::entry::Mode, b: gix::index::entry::Mode) -> bool {
    fn cat(m: gix::index::entry::Mode) -> u8 {
        if m == gix::index::entry::Mode::FILE || m == gix::index::entry::Mode::FILE_EXECUTABLE {
            0
        } else if m == gix::index::entry::Mode::SYMLINK {
            1
        } else if m == gix::index::entry::Mode::COMMIT {
            2
        } else {
            3
        }
    }
    cat(a) != cat(b)
}

fn is_tree_mode_type_change(a: gix::objs::tree::EntryMode, b: gix::objs::tree::EntryMode) -> bool {
    fn cat(m: gix::objs::tree::EntryMode) -> u8 {
        match m.kind() {
            gix::objs::tree::EntryKind::Blob | gix::objs::tree::EntryKind::BlobExecutable => 0,
            gix::objs::tree::EntryKind::Link => 1,
            gix::objs::tree::EntryKind::Commit => 2,
            gix::objs::tree::EntryKind::Tree => 3,
        }
    }
    cat(a) != cat(b)
}

fn open_fresh_index(repo: &gix::Repository) -> Option<gix::index::File> {
    let idx_path = repo.index_path();
    if !idx_path.exists() {
        return Some(gix::index::File::from_state(
            gix::index::State::new(repo.object_hash()),
            idx_path,
        ));
    }
    repo.open_index().ok()
}

fn is_binary_bytes(data: &[u8]) -> bool {
    data[..data.len().min(8000)].contains(&0)
}

struct GitUnifiedHunkCollector {
    out: String,
    truncated: bool,
}

impl gix::diff::blob::unified_diff::ConsumeHunk for GitUnifiedHunkCollector {
    type Out = (String, bool);

    fn consume_hunk(
        &mut self,
        header: gix::diff::blob::unified_diff::HunkHeader,
        lines: &[(gix::diff::blob::unified_diff::DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        use std::fmt::Write as _;
        if self.truncated {
            return Ok(());
        }
        let b_start = if header.before_hunk_len == 0 {
            header.before_hunk_start.saturating_sub(1)
        } else {
            header.before_hunk_start
        };
        let a_start = if header.after_hunk_len == 0 {
            header.after_hunk_start.saturating_sub(1)
        } else {
            header.after_hunk_start
        };
        let _ = writeln!(
            self.out,
            "@@ -{},{} +{},{} @@",
            b_start, header.before_hunk_len, a_start, header.after_hunk_len
        );
        for &(kind, bytes) in lines {
            self.out.push(kind.to_prefix());
            let s = String::from_utf8_lossy(bytes);
            self.out.push_str(&s);
            if !bytes.ends_with(b"\n") {
                self.out.push_str("\n\\ No newline at end of file\n");
            }
            if self.out.len() > MAX_OUTPUT {
                let mut e = MAX_OUTPUT;
                while !self.out.is_char_boundary(e) {
                    e -= 1;
                }
                self.out.truncate(e);
                self.truncated = true;
                break;
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {
        (self.out, self.truncated)
    }
}

fn unified_diff_blobs(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> (String, bool, bool) {
    if old == new {
        return (String::new(), false, false);
    }
    let old_bin = old.is_some_and(is_binary_bytes);
    let new_bin = new.is_some_and(is_binary_bytes);
    if old_bin || new_bin {
        let old_lbl = if old.is_some() { format!("a/{path}") } else { "/dev/null".to_string() };
        let new_lbl = if new.is_some() { format!("b/{path}") } else { "/dev/null".to_string() };
        return (
            format!("diff --git a/{path} b/{path}\nBinary files {old_lbl} and {new_lbl} differ\n"),
            true,
            false,
        );
    }
    let old_b = old.unwrap_or(&[]);
    let new_b = new.unwrap_or(&[]);
    let mut header = format!("diff --git a/{path} b/{path}\n");
    if old.is_none() {
        header.push_str("new file mode 100644\n--- /dev/null\n");
        header.push_str(&format!("+++ b/{path}\n"));
    } else if new.is_none() {
        header.push_str("deleted file mode 100644\n");
        header.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
    } else {
        header.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    }
    let input = gix::diff::blob::InternedInput::new(old_b, new_b);
    let diff = gix::diff::blob::diff_with_slider_heuristics(gix::diff::blob::Algorithm::Histogram, &input);
    let collector = GitUnifiedHunkCollector { out: header, truncated: false };
    let (mut text, mut trunc) = gix::diff::blob::UnifiedDiff::new(
        &diff,
        &input,
        collector,
        gix::diff::blob::unified_diff::ContextSize::symmetrical(3),
    )
    .consume()
    .unwrap_or_else(|_| (String::new(), false));
    if text.len() > MAX_OUTPUT {
        let mut e = MAX_OUTPUT;
        while !text.is_char_boundary(e) {
            e -= 1;
        }
        text.truncate(e);
        trunc = true;
    }
    (text, false, trunc)
}

impl Repo {
    fn open(store: &ServerStore, sid: &str, for_write: bool) -> Result<Self, GitErr> {
        let sess = store.get_session(sid).ok().flatten()
            .ok_or_else(|| GitErr::fail(StatusCode::NOT_FOUND, "session_not_found", "Chat not found."))?;
        if for_write && sess.archived {
            return Err(GitErr::fail(StatusCode::CONFLICT, "workspace_read_only", "Archived chats have read-only workspaces."));
        }
        let cwd = sess.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .ok_or_else(|| GitErr::fail(StatusCode::CONFLICT, "workspace_unavailable", "Chat has no working directory."))?;
        let ws = fs::canonicalize(cwd).map_err(|_| GitErr::fail(StatusCode::CONFLICT, "workspace_unavailable", "Working directory unavailable."))?;
        Self::from_path(&ws)
    }

    fn open_gix_at(workspace: &Path) -> Option<gix::ThreadSafeRepository> {
        gix::ThreadSafeRepository::discover_opts(
            workspace,
            Default::default(),
            |opts, _| opts.cli_overrides(["core.fsmonitor=false", "core.untrackedCache=false"]),
        )
        .ok()
    }

    fn gix_repo(&self) -> Option<gix::Repository> {
        if self.index_override.is_some() {
            return None;
        }
        self.gix_shared.as_ref().map(gix::ThreadSafeRepository::to_thread_local)
    }

    fn refresh_gix(&mut self) {
        self.gix_shared = Self::open_gix_at(&self.root);
    }

    fn from_path(workspace: &Path) -> Result<Self, GitErr> {
        let ws = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        if let Some(shared) = Self::open_gix_at(&ws) {
            let repo = shared.to_thread_local();
            let Some(workdir) = repo.workdir() else {
                return Err(GitErr::fail(StatusCode::UNPROCESSABLE_ENTITY, "workspace_not_git", "Working directory is not inside a Git worktree."));
            };
            let root = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
            let gitdir = fs::canonicalize(repo.git_dir()).unwrap_or_else(|_| repo.git_dir().to_path_buf());
            if ws.starts_with(&gitdir) {
                return Err(GitErr::fail(StatusCode::UNPROCESSABLE_ENTITY, "workspace_not_git", "Working directory is not inside a Git worktree."));
            }
            let idx_p = repo.index_path();
            let index = if idx_p.is_absolute() { idx_p } else { root.join(idx_p) };
            if fs::symlink_metadata(&index).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                return Err(GitErr::fail(StatusCode::CONFLICT, "git_unsafe_index", "Git index is a symlink."));
            }
            return Ok(Self { root, gitdir, index, index_override: None, gix_shared: Some(shared) });
        }
        // Only fall back to git CLI if a .git directory actually exists (e.g. exotic extensions).
        if gix::discover::upwards(&ws).is_err() {
            return Err(GitErr::fail(StatusCode::UNPROCESSABLE_ENTITY, "workspace_not_git", "Working directory is not inside a Git worktree."));
        }
        Self::from_path_cli(&ws)
    }

    fn from_path_cli(workspace: &Path) -> Result<Self, GitErr> {
        let mut r = Self { root: workspace.to_path_buf(), gitdir: PathBuf::new(), index: PathBuf::new(), index_override: None, gix_shared: None };
        let (top, code, _) = r.git(&["rev-parse", "--show-toplevel"], false, None, MAX_OUTPUT, false, &[])?;
        let top_s = String::from_utf8_lossy(&top).trim().to_string();
        if code != 0 || top_s.is_empty() {
            return Err(GitErr::fail(StatusCode::UNPROCESSABLE_ENTITY, "workspace_not_git", "Working directory is not inside a Git worktree."));
        }
        r.root = fs::canonicalize(&top_s).unwrap_or_else(|_| PathBuf::from(top_s));
        let (gd, _, _) = r.git(&["rev-parse", "--absolute-git-dir"], true, None, MAX_OUTPUT, false, &[])?;
        let gd_s = String::from_utf8_lossy(&gd).trim().to_string();
        r.gitdir = fs::canonicalize(&gd_s).unwrap_or_else(|_| PathBuf::from(gd_s));
        let (idx, _, _) = r.git(&["rev-parse", "--git-path", "index"], true, None, MAX_OUTPUT, false, &[])?;
        let idx_p = PathBuf::from(String::from_utf8_lossy(&idx).trim());
        r.index = if idx_p.is_absolute() { idx_p } else { r.root.join(idx_p) };
        if fs::symlink_metadata(&r.index).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
            return Err(GitErr::fail(StatusCode::CONFLICT, "git_unsafe_index", "Git index is a symlink."));
        }
        Ok(r)
    }

    fn git(&self, args: &[&str], check: bool, input: Option<&[u8]>, limit: usize, trunc: bool, extra_env: &[(&str, String)]) -> Result<(Vec<u8>, i32, bool), GitErr> {
        self.git_raw(args, check, input, limit, trunc, extra_env, true)
    }

    fn git_raw(&self, args: &[&str], check: bool, input: Option<&[u8]>, limit: usize, trunc: bool, extra_env: &[(&str, String)], no_hooks: bool) -> Result<(Vec<u8>, i32, bool), GitErr> {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root);
        for (k, _) in std::env::vars() {
            if k.starts_with("GIT_") && !matches!(k.as_str(), "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM") { cmd.env_remove(&k); }
        }
        cmd.envs([("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", "true"), ("GIT_SEQUENCE_EDITOR", "true"), ("GIT_OPTIONAL_LOCKS", "0"), ("GIT_NO_LAZY_FETCH", "1"), ("LC_ALL", "C")]);
        if let Some(ref idx) = self.index_override { cmd.env("GIT_INDEX_FILE", idx); }
        for (k, v) in extra_env { cmd.env(k, v); }
        cmd.args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.untrackedCache=false", "-c", "gc.auto=0", "-c", "maintenance.auto=false", "-c", "credential.interactive=false", "-c", "core.pager=cat"]);
        if no_hooks { cmd.args(["-c", "core.hooksPath=/dev/null"]); }
        cmd.args(args).stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { GitErr::fail(StatusCode::NOT_IMPLEMENTED, "git_unavailable", "Git not installed.") } else { GitErr::fail(StatusCode::INTERNAL_SERVER_ERROR, "git_command_failed", e.to_string()) })?;
        if let Some(b) = input { if let Some(mut s) = child.stdin.take() { let _ = s.write_all(b); } }
        let out = child.wait_with_output().map_err(|e| GitErr::fail(StatusCode::INTERNAL_SERVER_ERROR, "git_command_failed", e.to_string()))?;
        let code = out.status.code().unwrap_or(1);
        if check && code != 0 {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(GitErr::fail(StatusCode::CONFLICT, "git_command_failed", if err.is_empty() { "Git operation failed.".into() } else { err }));
        }
        let clipped = out.stdout.len() > limit;
        if clipped && !trunc { return Err(GitErr::fail(StatusCode::PAYLOAD_TOO_LARGE, "git_result_too_large", "Result exceeds limit.")); }
        let mut data = out.stdout;
        if clipped { data.truncate(limit); }
        Ok((data, code, clipped))
    }

    /// Bounded, cancellable `git` execution used by turn snapshot/baseline capture so huge
    /// repositories or slow NFS mounts cannot stall turn startup or ignore user Stop / Clear & stop.
    fn git_bounded(
        &self,
        args: &[&str],
        limit: usize,
        extra_env: &[(&str, String)],
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Option<(Vec<u8>, i32)> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) || Instant::now() >= deadline {
            return None;
        }
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root);
        for (k, _) in std::env::vars() {
            if k.starts_with("GIT_") && !matches!(k.as_str(), "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM") {
                cmd.env_remove(&k);
            }
        }
        cmd.envs([
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GIT_EDITOR", "true"),
            ("GIT_SEQUENCE_EDITOR", "true"),
            ("GIT_OPTIONAL_LOCKS", "0"),
            ("GIT_NO_LAZY_FETCH", "1"),
            ("LC_ALL", "C"),
        ]);
        if let Some(ref idx) = self.index_override {
            cmd.env("GIT_INDEX_FILE", idx);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.args([
            "--literal-pathspecs",
            "-c", "core.fsmonitor=false",
            "-c", "core.untrackedCache=false",
            "-c", "gc.auto=0",
            "-c", "maintenance.auto=false",
            "-c", "credential.interactive=false",
            "-c", "core.pager=cat",
            "-c", "core.hooksPath=/dev/null",
        ]);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        let stdout = child.stdout.take()?;
        let exceeded = Arc::new(AtomicBool::new(false));
        let exceeded_reader = Arc::clone(&exceeded);
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let mut limited = stdout.take((limit + 1) as u64);
            let _ = limited.read_to_end(&mut out);
            if out.len() > limit {
                exceeded_reader.store(true, Ordering::Release);
            }
            out
        });
        let status = loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire))
                || Instant::now() >= deadline
                || exceeded.load(Ordering::Acquire)
            {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
            }
        };
        let out = reader.join().ok()?;
        if exceeded.load(Ordering::Acquire) {
            return None;
        }
        Some((out, status.code().unwrap_or(1)))
    }

    fn validate_path(&self, val: &str) -> Result<String, GitErr> {
        if val.is_empty() || val.len() > 4096 || val.starts_with('/') || val.contains('\\') || val.contains('\0') {
            return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_path", "Invalid repository path."));
        }
        let parts: Vec<&str> = val.split('/').collect();
        if parts.iter().any(|p| p.is_empty() || *p == "." || *p == ".." || p.eq_ignore_ascii_case(".git")) {
            return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_path", "Path outside .git without dot segments required."));
        }
        let mut cur = self.root.clone();
        for p in &parts[..parts.len().saturating_sub(1)] {
            cur.push(p);
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_unsafe_path", "Cannot traverse symlinks.")),
                Err(_) => break,
            }
        }
        Ok(val.to_string())
    }

    fn read_worktree(&self, path: &str) -> Result<Option<Vec<u8>>, GitErr> {
        let full = self.root.join(self.validate_path(path)?);
        let m = match fs::symlink_metadata(&full) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(GitErr::fail(StatusCode::CONFLICT, "git_unsafe_path", e.to_string())),
        };
        if m.file_type().is_symlink() {
            return Ok(Some(fs::read_link(&full).map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_unsafe_path", e.to_string()))?.to_string_lossy().as_bytes().to_vec()));
        }
        if !m.is_file() { return Err(GitErr::fail(StatusCode::UNSUPPORTED_MEDIA_TYPE, "git_not_regular_file", "Not a regular file.")); }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)] opts.custom_flags(O_NOFOLLOW_FLAG);
        let f = opts.open(&full).map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_unsafe_path", e.to_string()))?;
        let mut buf = Vec::new();
        std::io::Read::take(f, (MAX_TEXT + 1) as u64).read_to_end(&mut buf).map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_unsafe_path", e.to_string()))?;
        if buf.len() > MAX_TEXT { return Err(GitErr::fail(StatusCode::PAYLOAD_TOO_LARGE, "git_file_too_large", "File exceeds 2 MiB.")); }
        Ok(Some(buf))
    }

    fn operation(&self) -> Option<&'static str> {
        [("rebase-merge", "rebase"), ("rebase-apply", "rebase"), ("MERGE_HEAD", "merge"), ("CHERRY_PICK_HEAD", "cherry-pick"), ("REVERT_HEAD", "revert")]
            .into_iter().find(|(m, _)| self.gitdir.join(m).exists()).map(|(_, op)| op)
    }

    fn head_info_gix(gix_repo: &gix::Repository) -> Option<(Option<gix::ObjectId>, Option<String>, Option<gix::refs::FullName>)> {
        let head_ref = gix_repo.head().ok()?;
        let branch_full = head_ref.referent_name().map(ToOwned::to_owned);
        let branch_short = branch_full.as_ref().map(|n| n.shorten().to_string());
        let head_oid = if head_ref.is_unborn() {
            None
        } else {
            head_ref.into_peeled_id().ok().map(|id| id.detach())
        };
        Some((head_oid, branch_short, branch_full))
    }

    fn ahead_behind_gix(
        gix_repo: &gix::Repository,
        head_oid: Option<gix::ObjectId>,
        branch_full: Option<&gix::refs::FullName>,
    ) -> (u64, u64) {
        let (Some(head_oid), Some(branch_full)) = (head_oid, branch_full) else {
            return (0, 0);
        };
        let tracking = gix_repo
            .branch_remote_tracking_ref_name(branch_full.as_ref(), gix::remote::Direction::Fetch)
            .and_then(Result::ok)
            .or_else(|| {
                // Local upstream (`branch.<name>.remote = .`): upstream ref lives locally.
                let short = branch_full.as_ref().shorten();
                let is_local = gix_repo
                    .config_snapshot()
                    .string_by("branch", Some(short), "remote")
                    .is_some_and(|v| AsRef::<[u8]>::as_ref(&*v) == b".");
                if is_local {
                    gix_repo
                        .branch_remote_ref_name(branch_full.as_ref(), gix::remote::Direction::Fetch)
                        .and_then(Result::ok)
                } else {
                    None
                }
            });
        let Some(tracking_ref) = tracking else { return (0, 0); };
        let Ok(Some(mut r)) = gix_repo.try_find_reference(tracking_ref.as_ref()) else { return (0, 0); };
        let Ok(upstream_id) = r.peel_to_id() else { return (0, 0); };
        let upstream_oid = upstream_id.detach();
        if upstream_oid == head_oid {
            return (0, 0);
        }
        match gix_repo.ahead_behind_counts(head_oid, upstream_oid) {
            Ok(out) => (out.behind as u64, out.ahead as u64),
            Err(_) => (0, 0),
        }
    }

    fn finalize_status(
        &self,
        entries: Vec<StatusEntry>,
        head: Option<String>,
        branch: Option<String>,
        behind: u64,
        ahead: u64,
        raw_status_bytes: Option<&[u8]>,
    ) -> Result<serde_json::Value, GitErr> {
        let mut files = Vec::with_capacity(entries.len());
        let mut synth_raw = Vec::new();
        for e in &entries {
            let xy = format!("{}{}", e.x, e.y);
            let mut item = serde_json::json!({
                "path": e.path, "index_status": e.x.to_string(), "worktree_status": e.y.to_string(),
                "staged": e.x != ' ' && e.x != '?', "unstaged": e.y != ' ', "untracked": xy == "??",
                "conflicted": matches!(xy.as_str(), "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU"),
            });
            if let Some(ref op) = e.original_path {
                item["original_path"] = serde_json::json!(op);
            }
            if raw_status_bytes.is_none() {
                synth_raw.push(e.x as u8);
                synth_raw.push(e.y as u8);
                synth_raw.push(b' ');
                synth_raw.extend_from_slice(e.path.as_bytes());
                synth_raw.push(0);
                if let Some(ref op) = e.original_path {
                    synth_raw.extend_from_slice(op.as_bytes());
                    synth_raw.push(0);
                }
            }
            files.push(item);
        }

        let mut h = Sha256::new();
        h.update(self.root.to_string_lossy().as_bytes());
        h.update(self.gitdir.to_string_lossy().as_bytes());
        h.update(raw_status_bytes.unwrap_or(&synth_raw));
        if let Some(ref hd) = head {
            h.update(hd.as_bytes());
            h.update(b"\n");
        }
        if let Some(ref br) = branch {
            h.update(br.as_bytes());
            h.update(b"\n");
        }
        match fs::read(&self.index) { Ok(b) => h.update(&b), Err(_) => h.update(b"unborn-index") }
        for f in &files {
            for k in ["path", "original_path"] {
                if let Some(p) = f.get(k).and_then(|v| v.as_str()) {
                    self.validate_path(p)?;
                    match fs::symlink_metadata(self.root.join(p)) {
                        Ok(m) => {
                            #[cfg(unix)] h.update(format!("{}:{}:{}:{}:{}:{}:{}", m.dev(), m.ino(), m.mode(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime_nsec()).as_bytes());
                            #[cfg(not(unix))] h.update(format!("{}", m.len()).as_bytes());
                        }
                        Err(_) => h.update(b"missing"),
                    }
                }
            }
        }
        for mk in ["HEAD", "MERGE_HEAD", "MERGE_MSG", "CHERRY_PICK_HEAD", "REVERT_HEAD", "ORIG_HEAD", "rebase-merge/head-name", "rebase-merge/onto", "rebase-merge/git-rebase-todo", "rebase-merge/done", "rebase-apply/next", "rebase-apply/last", "sequencer/todo"] {
            let p = self.gitdir.join(mk);
            if fs::symlink_metadata(&p).map(|m| m.is_file()).unwrap_or(false) {
                h.update(mk.as_bytes());
                if let Ok(b) = fs::read(&p) { h.update(&b[..b.len().min(MAX_OUTPUT)]); }
            }
        }
        let staged_count = files.iter().filter(|f| f["staged"] == true && f["conflicted"] != true).count();
        let conflict_count = files.iter().filter(|f| f["conflicted"] == true).count();
        Ok(serde_json::json!({
            "is_repo": true, "root": self.root.to_string_lossy(), "branch": branch, "head": head, "head_oid": head,
            "revision": hex::encode(h.finalize()), "operation": self.operation(), "files": files,
            "staged_count": staged_count, "conflict_count": conflict_count, "ahead": ahead, "behind": behind,
        }))
    }

    fn status_gix(&self, gix_repo: &gix::Repository) -> Option<Result<serde_json::Value, GitErr>> {
        let (head_oid, branch, branch_full) = Self::head_info_gix(gix_repo)?;
        let index = open_fresh_index(gix_repo)?;
        let iter = gix_repo
            .status(gix::progress::Discard)
            .ok()?
            .index(gix::worktree::IndexPersistedOrInMemory::InMemory(index))
            .untracked_files(gix::status::UntrackedFiles::Files)
            .dirwalk_options(|opts| opts.emit_empty_directories(false))
            .index_worktree_rewrites(None)
            .index_worktree_submodules(gix::status::Submodule::Given {
                ignore: gix::submodule::config::Ignore::None,
                check_dirty: false,
            })
            .into_iter(Vec::new())
            .ok()?;

        let mut tracked: BTreeMap<String, (char, char, Option<String>, bool)> = BTreeMap::new();
        let mut untracked: BTreeSet<String> = BTreeSet::new();
        for item_res in iter {
            let item = item_res.ok()?;
            match item {
                gix::status::Item::TreeIndex(change) => match change {
                    gix::diff::index::ChangeRef::Addition { location, .. } => {
                        let p = String::from_utf8_lossy(location.as_ref()).into_owned();
                        let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                        if !row.3 {
                            row.0 = 'A';
                        }
                    }
                    gix::diff::index::ChangeRef::Deletion { location, .. } => {
                        let p = String::from_utf8_lossy(location.as_ref()).into_owned();
                        let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                        if !row.3 {
                            row.0 = 'D';
                        }
                    }
                    gix::diff::index::ChangeRef::Modification {
                        location,
                        previous_entry_mode,
                        entry_mode,
                        ..
                    } => {
                        let p = String::from_utf8_lossy(location.as_ref()).into_owned();
                        let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                        if !row.3 {
                            row.0 = if is_mode_type_change(previous_entry_mode, entry_mode) { 'T' } else { 'M' };
                        }
                    }
                    gix::diff::index::ChangeRef::Rewrite {
                        source_location,
                        location,
                        copy,
                        ..
                    } => {
                        let p = String::from_utf8_lossy(location.as_ref()).into_owned();
                        let src = String::from_utf8_lossy(source_location.as_ref()).into_owned();
                        let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                        if !row.3 {
                            row.0 = if copy { 'C' } else { 'R' };
                            row.2 = Some(src);
                        }
                    }
                },
                gix::status::Item::IndexWorktree(iw) => match iw {
                    gix::status::index_worktree::Item::Modification { rela_path, status, .. } => {
                        use gix::status::plumbing::index_as_worktree::{Change as IwChange, Conflict as IwConflict, EntryStatus};
                        let p = String::from_utf8_lossy(rela_path.as_ref()).into_owned();
                        match status {
                            EntryStatus::Conflict { summary, .. } => {
                                let (cx, cy) = match summary {
                                    IwConflict::BothDeleted => ('D', 'D'),
                                    IwConflict::AddedByUs => ('A', 'U'),
                                    IwConflict::DeletedByThem => ('U', 'D'),
                                    IwConflict::AddedByThem => ('U', 'A'),
                                    IwConflict::DeletedByUs => ('D', 'U'),
                                    IwConflict::BothAdded => ('A', 'A'),
                                    IwConflict::BothModified => ('U', 'U'),
                                };
                                tracked.insert(p, (cx, cy, None, true));
                            }
                            EntryStatus::Change(ch) => {
                                let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                                if !row.3 {
                                    row.1 = match ch {
                                        IwChange::Removed => 'D',
                                        IwChange::Type { .. } => 'T',
                                        IwChange::Modification { .. } | IwChange::SubmoduleModification(_) => 'M',
                                    };
                                }
                            }
                            EntryStatus::IntentToAdd => {
                                let row = tracked.entry(p).or_insert((' ', ' ', None, false));
                                if !row.3 {
                                    row.0 = ' ';
                                    row.1 = 'A';
                                }
                            }
                            EntryStatus::NeedsUpdate(_) => {}
                        }
                    }
                    gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                        if entry.status == gix::dir::entry::Status::Untracked
                            && matches!(
                                entry.disk_kind,
                                Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink)
                            )
                        {
                            untracked.insert(String::from_utf8_lossy(entry.rela_path.as_ref()).into_owned());
                        }
                    }
                    gix::status::index_worktree::Item::Rewrite { .. } => {}
                },
            }
        }

        let mut entries = Vec::with_capacity(tracked.len() + untracked.len());
        for (path, (x, y, original_path, _)) in tracked {
            if x == ' ' && y == ' ' {
                continue;
            }
            entries.push(StatusEntry { x, y, path, original_path });
        }
        for path in untracked {
            entries.push(StatusEntry { x: '?', y: '?', path, original_path: None });
        }
        // Match `git status --porcelain=v1` ordering: tracked/conflicted entries sorted by path first,
        // then untracked (`??`) entries sorted by path.
        entries.sort_by(|a, b| (a.x == '?').cmp(&(b.x == '?')).then_with(|| a.path.cmp(&b.path)));

        let (behind, ahead) = Self::ahead_behind_gix(gix_repo, head_oid, branch_full.as_ref());
        let head = head_oid.map(|id| id.to_hex().to_string());
        Some(self.finalize_status(entries, head, branch, behind, ahead, None))
    }

    fn status(&self) -> Result<serde_json::Value, GitErr> {
        if let Some(gix_repo) = self.gix_repo() {
            if let Some(res) = self.status_gix(&gix_repo) {
                return res;
            }
        }
        self.status_cli()
    }

    fn status_cli(&self) -> Result<serde_json::Value, GitErr> {
        let (raw, _, _) = self.git(&["status", "--porcelain=v1", "-z", "--untracked-files=all", "--ignore-submodules=none"], true, None, MAX_OUTPUT, false, &[])?;
        let mut entries = Vec::new();
        let mut it = raw.split(|&b| b == 0);
        while let Some(e) = it.next() {
            if e.len() < 4 { continue; }
            let (x, y) = (e[0] as char, e[1] as char);
            let path = String::from_utf8_lossy(&e[3..]).to_string();
            let orig = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') { it.next().map(|b| String::from_utf8_lossy(b).to_string()) } else { None };
            entries.push(StatusEntry { x, y, path, original_path: orig });
        }
        let (head_raw, hcode, _) = self.git(&["rev-parse", "--verify", "HEAD"], false, None, 256, false, &[])?;
        let (branch_raw, _, _) = self.git(&["symbolic-ref", "--quiet", "--short", "HEAD"], false, None, 512, false, &[])?;
        let head = if hcode == 0 { Some(String::from_utf8_lossy(&head_raw).trim().to_string()) } else { None };
        let bs = String::from_utf8_lossy(&branch_raw).trim().to_string();
        let branch = if bs.is_empty() { None } else { Some(bs) };
        let (ab_raw, ab_code, _) = self.git(&["rev-list", "--left-right", "--count", "@{upstream}...HEAD"], false, None, 128, false, &[])?;
        let (behind, ahead) = if ab_code == 0 {
            let s = String::from_utf8_lossy(&ab_raw);
            let mut p = s.split_whitespace();
            (p.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0), p.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0))
        } else { (0, 0) };
        self.finalize_status(entries, head, branch, behind, ahead, Some(&raw))
    }

    fn checked_status(&self, exp: &str) -> Result<serde_json::Value, GitErr> {
        let cur = self.status()?;
        if !is_hex(exp, 64, 64) || cur["revision"].as_str() != Some(exp) {
            return Err(GitErr::fail(StatusCode::CONFLICT, "git_stale_revision", "Repository changed since review. Refresh and try again."));
        }
        Ok(cur)
    }

    fn decode_text(data: Option<Vec<u8>>) -> (Option<String>, bool) {
        let Some(b) = data else { return (None, false); };
        if b.contains(&0) { return (Some(String::new()), true); }
        match String::from_utf8(b) { Ok(s) => (Some(s), false), Err(_) => (Some(String::new()), true) }
    }

    fn untracked_diff(path: &str, text: &str) -> (String, bool) {
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let mut out = if lines.is_empty() { String::new() } else {
            let mut s = format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n", lines.len());
            for l in &lines { s.push('+'); s.push_str(l); if !l.ends_with('\n') { s.push_str("\n\\ No newline at end of file\n"); } }
            s
        };
        let trunc = out.len() > MAX_OUTPUT;
        if trunc { let mut e = MAX_OUTPUT; while !out.is_char_boundary(e) { e -= 1; } out.truncate(e); }
        (out, trunc)
    }

    fn safe_git_config(&self, action: &str, paths: &[String]) -> Result<(), GitErr> {
        if matches!(action, "stage" | "discard" | "resolve" | "continue" | "abort") && !paths.is_empty() {
            let mut a = vec!["check-attr", "-z", "filter", "merge", "--"];
            for p in paths { a.push(p.as_str()); }
            let (out, _, _) = self.git(&a, true, None, MAX_OUTPUT, false, &[])?;
            let parts: Vec<&[u8]> = out.split(|&b| b == 0).collect();
            for chunk in parts.chunks_exact(3) {
                if chunk[2] == b"unspecified" || chunk[2] == b"unset" { continue; }
                if chunk[1] == b"merge" && (matches!(action, "stage" | "discard" | "resolve") || matches!(chunk[2], b"set" | b"text" | b"binary" | b"union")) { continue; }
                return Err(GitErr::fail(StatusCode::CONFLICT, "git_custom_driver", "Custom Git filter or merge driver blocked."));
            }
        }
        if matches!(action, "commit" | "continue" | "abort") {
            let (hp, _, _) = self.git_raw(&["rev-parse", "--git-path", "hooks"], true, None, 4096, false, &[], false)?;
            let dir = PathBuf::from(String::from_utf8_lossy(&hp).trim());
            let dir = if dir.is_absolute() { dir } else { self.root.join(dir) };
            if let Ok(rd) = fs::read_dir(&dir) {
                for e in rd.flatten() {
                    if e.file_name().to_string_lossy().ends_with(".sample") { continue; }
                    #[cfg(unix)]
                    if fs::metadata(e.path()).map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0).unwrap_or(false) {
                        return Err(GitErr::fail(StatusCode::CONFLICT, "git_hooks_require_terminal", "Executable Git hooks require terminal."));
                    }
                }
            }
        }
        if action == "continue" && self.operation() == Some("rebase") {
            if let Ok(txt) = fs::read_to_string(self.gitdir.join("rebase-merge/git-rebase-todo")) {
                if txt.lines().any(|l| { let t = l.trim_start(); t.starts_with("exec ") || t.starts_with("x ") }) {
                    return Err(GitErr::fail(StatusCode::CONFLICT, "git_rebase_exec", "Rebase has executable todo commands."));
                }
            }
        }
        Ok(())
    }

    fn resolve_point(&self, val: &str) -> Result<(serde_json::Value, Option<String>), GitErr> {
        if val == POINT_WORKTREE || val == POINT_INDEX { return Ok((serde_json::json!({ "ref": val, "resolved": null }), None)); }
        if !valid_rev(val) { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_revision", "Invalid revision.")); }
        if let Some(gix_repo) = self.gix_repo() {
            let spec = format!("{val}^{{commit}}");
            return match gix_repo.rev_parse_single(spec.as_bytes()) {
                Ok(id) => {
                    let oid = id.to_hex().to_string();
                    Ok((serde_json::json!({ "ref": val, "resolved": oid }), Some(oid)))
                }
                Err(_) => Err(GitErr::fail(StatusCode::NOT_FOUND, "git_unknown_revision", format!("{val} not found."))),
            };
        }
        let spec = format!("{val}^{{commit}}");
        let (out, code, _) = self.git(&["rev-parse", "--verify", "--quiet", "--end-of-options", &spec], false, None, 256, false, &[])?;
        let oid = String::from_utf8_lossy(&out).trim().to_string();
        if code != 0 || oid.is_empty() { return Err(GitErr::fail(StatusCode::NOT_FOUND, "git_unknown_revision", format!("{val} not found."))); }
        Ok((serde_json::json!({ "ref": val, "resolved": oid }), Some(oid)))
    }

    fn read_git_blob(&self, gix_repo: &gix::Repository, oid: gix::ObjectId) -> Result<Vec<u8>, GitErr> {
        let obj = gix_repo
            .find_object(oid)
            .map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_command_failed", e.to_string()))?;
        if obj.data.len() > MAX_TEXT {
            return Err(GitErr::fail(StatusCode::PAYLOAD_TOO_LARGE, "git_result_too_large", "Result exceeds limit."));
        }
        Ok(obj.detach().data)
    }

    fn read_tree_blob(&self, gix_repo: &gix::Repository, tree: &gix::Tree<'_>, path: &str) -> Result<Option<(Vec<u8>, gix::objs::tree::EntryKind)>, GitErr> {
        let entry = tree
            .lookup_entry_by_path(path)
            .map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_command_failed", e.to_string()))?;
        let Some(entry) = entry else { return Ok(None); };
        let kind = entry.mode().kind();
        if !matches!(
            kind,
            gix::objs::tree::EntryKind::Blob | gix::objs::tree::EntryKind::BlobExecutable | gix::objs::tree::EntryKind::Link
        ) {
            return Ok(None);
        }
        Ok(Some((self.read_git_blob(gix_repo, entry.oid().to_owned())?, kind)))
    }

    fn read_index_blob(&self, gix_repo: &gix::Repository, path: &str) -> Result<Option<(Vec<u8>, gix::index::entry::Mode)>, GitErr> {
        let Some(index) = open_fresh_index(gix_repo) else { return Ok(None); };
        let Some(entry) = index.entry_by_path(path.as_bytes().into()) else { return Ok(None); };
        if entry.stage_raw() != 0 || entry.mode == gix::index::entry::Mode::COMMIT {
            return Ok(None);
        }
        Ok(Some((self.read_git_blob(gix_repo, entry.id)?, entry.mode)))
    }

    fn read_point_blob(&self, gix_repo: &gix::Repository, point: &str, oid: Option<&str>, path: &str) -> Result<Option<Vec<u8>>, GitErr> {
        if point == POINT_WORKTREE {
            return self.read_worktree(path);
        }
        if point == POINT_INDEX {
            return Ok(self.read_index_blob(gix_repo, path)?.map(|(b, _)| b));
        }
        let Some(oid_hex) = oid else { return Ok(None); };
        let oid = gix::ObjectId::from_hex(oid_hex.as_bytes())
            .map_err(|e| GitErr::fail(StatusCode::NOT_FOUND, "git_unknown_revision", e.to_string()))?;
        let tree = gix_repo
            .find_commit(oid)
            .and_then(|c| c.tree())
            .map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_command_failed", e.to_string()))?;
        Ok(self.read_tree_blob(gix_repo, &tree, path)?.map(|(b, _)| b))
    }

    fn refs_gix(&self, gix_repo: &gix::Repository, limit: usize) -> Option<serde_json::Value> {
        let (head_oid, branch, _) = Self::head_info_gix(gix_repo)?;
        let mut commits = Vec::new();
        if let Some(oid) = head_oid {
            let walk = gix_repo
                .rev_walk([oid])
                .sorting(gix::revision::walk::Sorting::ByCommitTime(
                    gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
                ))
                .all()
                .ok()?;
            for info_res in walk.take(limit) {
                let info = info_res.ok()?;
                let commit = info.object().ok()?;
                let hash = commit.id.to_hex().to_string();
                let short = commit
                    .short_id()
                    .map(|p| p.to_string())
                    .unwrap_or_else(|_| hash[..7.min(hash.len())].to_string());
                let decoded = commit.decode().ok()?;
                let author_sig = decoded.author().ok()?;
                let author = String::from_utf8_lossy(author_sig.name.as_ref()).into_owned();
                let date = author_sig
                    .time()
                    .ok()
                    .and_then(|t| t.format(gix::date::time::format::ISO8601_STRICT).ok())
                    .unwrap_or_default();
                let subject = commit
                    .message()
                    .ok()
                    .map(|m| {
                        let raw = String::from_utf8_lossy(m.title.as_ref());
                        raw.lines().map(str::trim).collect::<Vec<_>>().join(" ")
                    })
                    .unwrap_or_default();
                commits.push(serde_json::json!({
                    "hash": hash, "short": short, "author": author, "date": date, "subject": subject
                }));
            }
        }

        let refs_platform = gix_repo.references().ok()?;
        let mut branch_tag_refs: Vec<(i64, String)> = Vec::new();
        let mut remote_refs: Vec<(i64, String)> = Vec::new();

        let ref_committer_ts = |r: &mut gix::Reference<'_>| -> i64 {
            let Ok(id) = r.follow_to_object() else { return 0; };
            let Ok(obj) = id.object() else { return 0; };
            if obj.kind == gix::object::Kind::Commit {
                return obj.into_commit().time().map(|t| t.seconds).unwrap_or(0);
            }
            if obj.kind == gix::object::Kind::Tag {
                let tag = obj.into_tag();
                if let Ok(t) = tag.decode() {
                    if let Some(Ok(ts)) = t.tagger().ok().flatten().map(|s| s.time()) {
                        return ts.seconds;
                    }
                }
                if let Ok(target) = tag.target_id() {
                    if let Ok(c) = target.object().and_then(|o| o.peel_to_commit()) {
                        return c.time().map(|t| t.seconds).unwrap_or(0);
                    }
                }
            }
            0
        };

        for r_res in refs_platform.local_branches().ok()? {
            if let Ok(mut r) = r_res {
                let full = String::from_utf8_lossy(r.name().as_bstr().as_ref()).into_owned();
                let ts = ref_committer_ts(&mut r);
                branch_tag_refs.push((ts, full));
            }
        }
        for r_res in refs_platform.tags().ok()? {
            if let Ok(mut r) = r_res {
                let full = String::from_utf8_lossy(r.name().as_bstr().as_ref()).into_owned();
                let ts = ref_committer_ts(&mut r);
                branch_tag_refs.push((ts, full));
            }
        }
        for r_res in refs_platform.remote_branches().ok()? {
            if let Ok(mut r) = r_res {
                let full = String::from_utf8_lossy(r.name().as_bstr().as_ref()).into_owned();
                if let Some(rem) = full.strip_prefix("refs/remotes/") {
                    if !rem.ends_with("/HEAD") {
                        let ts = ref_committer_ts(&mut r);
                        remote_refs.push((ts, rem.to_string()));
                    }
                }
            }
        }

        branch_tag_refs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        branch_tag_refs.truncate(400);
        let (mut branches, mut tags) = (Vec::new(), Vec::new());
        for (_, full) in branch_tag_refs {
            if let Some(b) = full.strip_prefix("refs/heads/") {
                branches.push(b.to_string());
            } else if let Some(t) = full.strip_prefix("refs/tags/") {
                tags.push(t.to_string());
            }
        }
        remote_refs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        remote_refs.truncate(400);
        let remote_branches: Vec<String> = remote_refs.into_iter().map(|(_, n)| n).collect();

        Some(serde_json::json!({
            "head": head_oid.map(|id| id.to_hex().to_string()),
            "branch": branch,
            "commits": commits,
            "branches": branches,
            "tags": tags,
            "remote_branches": remote_branches,
        }))
    }

    fn refs_cli(&self, limit: usize) -> Result<serde_json::Value, GitErr> {
        let (head_raw, hc, _) = self.git(&["rev-parse", "--verify", "HEAD"], false, None, 256, false, &[])?;
        let (branch_raw, _, _) = self.git(&["symbolic-ref", "--quiet", "--short", "HEAD"], false, None, 512, false, &[])?;
        let mut commits = Vec::new();
        if hc == 0 {
            let ma = format!("--max-count={limit}");
            let (lr, _, _) = self.git(&["log", &ma, "--format=%H%x1f%h%x1f%an%x1f%aI%x1f%s"], true, None, MAX_OUTPUT, false, &[])?;
            for line in String::from_utf8_lossy(&lr).lines() {
                let p: Vec<&str> = line.split('\x1f').collect();
                if p.len() == 5 { commits.push(serde_json::json!({ "hash": p[0], "short": p[1], "author": p[2], "date": p[3], "subject": p[4] })); }
            }
        }
        let (rr, _, _) = self.git(&["for-each-ref", "--format=%(refname)", "--sort=-committerdate", "--count=400", "refs/heads", "refs/tags"], true, None, MAX_OUTPUT, false, &[])?;
        let (mut branches, mut tags) = (Vec::new(), Vec::new());
        for l in String::from_utf8_lossy(&rr).lines() {
            if let Some(b) = l.strip_prefix("refs/heads/") { branches.push(b.to_string()); }
            else if let Some(t) = l.strip_prefix("refs/tags/") { tags.push(t.to_string()); }
        }
        let (rmr, _, _) = self.git(&["for-each-ref", "--format=%(refname)", "--sort=-committerdate", "--count=400", "refs/remotes"], false, None, MAX_OUTPUT, false, &[])?;
        let remote_branches: Vec<String> = String::from_utf8_lossy(&rmr)
            .lines()
            .filter_map(|l| l.strip_prefix("refs/remotes/"))
            .filter(|r| !r.ends_with("/HEAD"))
            .map(ToString::to_string)
            .collect();
        let head = if hc == 0 { Some(String::from_utf8_lossy(&head_raw).trim().to_string()) } else { None };
        let bs = String::from_utf8_lossy(&branch_raw).trim().to_string();
        Ok(serde_json::json!({
            "head": head, "branch": if bs.is_empty() { None } else { Some(bs) },
            "commits": commits, "branches": branches, "tags": tags, "remote_branches": remote_branches,
        }))
    }

    fn refs(&self, limit: usize) -> Result<serde_json::Value, GitErr> {
        let limit = limit.clamp(1, 500);
        if let Some(gix_repo) = self.gix_repo() {
            if let Some(val) = self.refs_gix(&gix_repo, limit) {
                return Ok(val);
            }
        }
        self.refs_cli(limit)
    }

    fn compare_files_gix(
        &self,
        gix_repo: &gix::Repository,
        base: &str,
        b_oid: Option<&str>,
        target: &str,
        t_oid: Option<&str>,
    ) -> Option<Vec<serde_json::Value>> {
        let mut files: Vec<serde_json::Value> = Vec::new();
        if target == POINT_WORKTREE {
            let index = open_fresh_index(gix_repo)?;
            if base == POINT_INDEX {
                let iter = gix_repo
                    .status(gix::progress::Discard)
                    .ok()?
                    .index(gix::worktree::IndexPersistedOrInMemory::InMemory(index))
                    .untracked_files(gix::status::UntrackedFiles::Files)
                    .dirwalk_options(|opts| opts.emit_empty_directories(false))
                    .index_worktree_rewrites(None)
                    .index_worktree_submodules(gix::status::Submodule::Given {
                        ignore: gix::submodule::config::Ignore::None,
                        check_dirty: false,
                    })
                    .into_index_worktree_iter(Vec::new())
                    .ok()?;
                for item_res in iter {
                    let item = item_res.ok()?;
                    match item {
                        gix::status::index_worktree::Item::Modification { rela_path, status, .. } => {
                            use gix::status::plumbing::index_as_worktree::{Change as IwChange, EntryStatus};
                            let p = String::from_utf8_lossy(rela_path.as_ref()).into_owned();
                            let st = match status {
                                EntryStatus::Change(IwChange::Removed) => "D",
                                EntryStatus::Change(IwChange::Type { .. }) => "T",
                                EntryStatus::Change(IwChange::Modification { .. } | IwChange::SubmoduleModification(_)) => "M",
                                EntryStatus::Conflict { .. } => "U",
                                EntryStatus::IntentToAdd => "A",
                                EntryStatus::NeedsUpdate(_) => continue,
                            };
                            files.push(serde_json::json!({ "path": p, "status": st, "untracked": false }));
                        }
                        gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                            if entry.status == gix::dir::entry::Status::Untracked
                                && matches!(
                                    entry.disk_kind,
                                    Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink)
                                )
                            {
                                files.push(serde_json::json!({
                                    "path": String::from_utf8_lossy(entry.rela_path.as_ref()),
                                    "status": "A", "untracked": true,
                                }));
                            }
                        }
                        gix::status::index_worktree::Item::Rewrite { .. } => {}
                    }
                }
            } else {
                // Commit -> WORKTREE: combine tree(base)->index and index->worktree
                let base_oid = gix::ObjectId::from_hex(b_oid?.as_bytes()).ok()?;
                let base_tree = gix_repo.find_commit(base_oid).ok()?.tree().ok()?;
                let iter = gix_repo
                    .status(gix::progress::Discard)
                    .ok()?
                    .head_tree(base_tree.id)
                    .index(gix::worktree::IndexPersistedOrInMemory::InMemory(index))
                    .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
                    .untracked_files(gix::status::UntrackedFiles::Files)
                    .dirwalk_options(|opts| opts.emit_empty_directories(false))
                    .index_worktree_rewrites(None)
                    .index_worktree_submodules(gix::status::Submodule::Given {
                        ignore: gix::submodule::config::Ignore::None,
                        check_dirty: false,
                    })
                    .into_iter(Vec::new())
                    .ok()?;

                let mut ti_changes: BTreeMap<String, &'static str> = BTreeMap::new();
                let mut iw_changes: BTreeMap<String, &'static str> = BTreeMap::new();
                let mut untracked: BTreeSet<String> = BTreeSet::new();
                for item_res in iter {
                    let item = item_res.ok()?;
                    match item {
                        gix::status::Item::TreeIndex(ch) => match ch {
                            gix::diff::index::ChangeRef::Addition { location, .. } => {
                                ti_changes.insert(String::from_utf8_lossy(location.as_ref()).into_owned(), "A");
                            }
                            gix::diff::index::ChangeRef::Deletion { location, .. } => {
                                ti_changes.insert(String::from_utf8_lossy(location.as_ref()).into_owned(), "D");
                            }
                            gix::diff::index::ChangeRef::Modification { location, previous_entry_mode, entry_mode, .. } => {
                                let st = if is_mode_type_change(previous_entry_mode, entry_mode) { "T" } else { "M" };
                                ti_changes.insert(String::from_utf8_lossy(location.as_ref()).into_owned(), st);
                            }
                            gix::diff::index::ChangeRef::Rewrite { .. } => {}
                        },
                        gix::status::Item::IndexWorktree(iw) => match iw {
                            gix::status::index_worktree::Item::Modification { rela_path, status, .. } => {
                                use gix::status::plumbing::index_as_worktree::{Change as IwChange, EntryStatus};
                                let p = String::from_utf8_lossy(rela_path.as_ref()).into_owned();
                                let st = match status {
                                    EntryStatus::Change(IwChange::Removed) => "D",
                                    EntryStatus::Change(IwChange::Type { .. }) => "T",
                                    EntryStatus::Change(IwChange::Modification { .. } | IwChange::SubmoduleModification(_)) => "M",
                                    EntryStatus::Conflict { .. } => "U",
                                    EntryStatus::IntentToAdd => "A",
                                    EntryStatus::NeedsUpdate(_) => continue,
                                };
                                iw_changes.insert(p, st);
                            }
                            gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
                                if entry.status == gix::dir::entry::Status::Untracked
                                    && matches!(
                                        entry.disk_kind,
                                        Some(gix::dir::entry::Kind::File | gix::dir::entry::Kind::Symlink)
                                    )
                                {
                                    untracked.insert(String::from_utf8_lossy(entry.rela_path.as_ref()).into_owned());
                                }
                            }
                            gix::status::index_worktree::Item::Rewrite { .. } => {}
                        },
                    }
                }
                let all_tracked: BTreeSet<String> = ti_changes.keys().chain(iw_changes.keys()).cloned().collect();
                for p in all_tracked {
                    match (ti_changes.get(&p).copied(), iw_changes.get(&p).copied()) {
                        (Some(st), None) | (None, Some(st)) => {
                            files.push(serde_json::json!({ "path": p, "status": st, "untracked": false }));
                        }
                        (Some(_), Some(iw_st)) => {
                            if iw_st == "U" {
                                files.push(serde_json::json!({ "path": p, "status": "U", "untracked": false }));
                                continue;
                            }
                            // Both tree->index and index->worktree touched `p`: compare base_tree vs worktree directly.
                            let base_entry = base_tree.lookup_entry_by_path(&p).ok().flatten();
                            let wt_bytes = self.read_worktree(&p).ok().flatten();
                            match (base_entry, wt_bytes) {
                                (None, None) => {}
                                (None, Some(_)) => files.push(serde_json::json!({ "path": p, "status": "A", "untracked": false })),
                                (Some(_), None) => files.push(serde_json::json!({ "path": p, "status": "D", "untracked": false })),
                                (Some(be), Some(wb)) => {
                                    let wt_oid = gix::objs::compute_hash(gix_repo.object_hash(), gix::objs::Kind::Blob, &wb).ok();
                                    if wt_oid.as_deref() != Some(be.oid()) {
                                        files.push(serde_json::json!({ "path": p, "status": "M", "untracked": false }));
                                    }
                                }
                            }
                        }
                        (None, None) => {}
                    }
                }
                for p in untracked {
                    files.push(serde_json::json!({ "path": p, "status": "A", "untracked": true }));
                }
            }
        } else if target == POINT_INDEX || base == POINT_INDEX {
            let reverse = base == POINT_INDEX;
            let commit_hex = if reverse { t_oid? } else { b_oid? };
            let commit_oid = gix::ObjectId::from_hex(commit_hex.as_bytes()).ok()?;
            let tree_id = gix_repo.find_commit(commit_oid).ok()?.tree_id().ok()?.detach();
            let index = open_fresh_index(gix_repo)?;
            gix_repo
                .tree_index_status(
                    &tree_id,
                    &index,
                    None,
                    gix::status::tree_index::TrackRenames::Disabled,
                    |ch, _, _| {
                        let (loc, st) = match ch {
                            gix::diff::index::ChangeRef::Addition { location, .. } => {
                                (location, if reverse { "D" } else { "A" })
                            }
                            gix::diff::index::ChangeRef::Deletion { location, .. } => {
                                (location, if reverse { "A" } else { "D" })
                            }
                            gix::diff::index::ChangeRef::Modification { location, previous_entry_mode, entry_mode, .. } => {
                                (location, if is_mode_type_change(previous_entry_mode, entry_mode) { "T" } else { "M" })
                            }
                            gix::diff::index::ChangeRef::Rewrite { location, .. } => (location, "M"),
                        };
                        files.push(serde_json::json!({
                            "path": String::from_utf8_lossy(loc.as_ref()),
                            "status": st, "untracked": false,
                        }));
                        Ok(std::ops::ControlFlow::Continue(()))
                    },
                )
                .ok()?;
        } else {
            // Commit -> Commit via diff_tree_to_tree
            let base_oid = gix::ObjectId::from_hex(b_oid?.as_bytes()).ok()?;
            let target_oid = gix::ObjectId::from_hex(t_oid?.as_bytes()).ok()?;
            let base_tree = gix_repo.find_commit(base_oid).ok()?.tree().ok()?;
            let target_tree = gix_repo.find_commit(target_oid).ok()?.tree().ok()?;
            let opts = gix::diff::Options::default().with_rewrites(None);
            let changes = gix_repo.diff_tree_to_tree(&base_tree, &target_tree, opts).ok()?;
            for ch in changes {
                match ch {
                    gix::diff::tree_with_rewrites::Change::Addition { location, entry_mode, .. } if !entry_mode.is_tree() => {
                        files.push(serde_json::json!({ "path": String::from_utf8_lossy(location.as_ref()), "status": "A", "untracked": false }));
                    }
                    gix::diff::tree_with_rewrites::Change::Deletion { location, entry_mode, .. } if !entry_mode.is_tree() => {
                        files.push(serde_json::json!({ "path": String::from_utf8_lossy(location.as_ref()), "status": "D", "untracked": false }));
                    }
                    gix::diff::tree_with_rewrites::Change::Modification { location, previous_entry_mode, entry_mode, .. } if !entry_mode.is_tree() => {
                        let st = if is_tree_mode_type_change(previous_entry_mode, entry_mode) { "T" } else { "M" };
                        files.push(serde_json::json!({ "path": String::from_utf8_lossy(location.as_ref()), "status": st, "untracked": false }));
                    }
                    _ => {}
                }
            }
        }
        Some(files)
    }

    fn compare_sel(&self, base: &str, target: &str) -> Result<(serde_json::Value, serde_json::Value, Vec<String>, bool), GitErr> {
        let ((bp, b_oid), (tp, t_oid)) = (self.resolve_point(base)?, self.resolve_point(target)?);
        if base == POINT_WORKTREE { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_compare", "WORKTREE must be target.")); }
        if base == target { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_compare", "Points must differ.")); }
        let sel = if target == POINT_WORKTREE { if base == POINT_INDEX { vec![] } else { vec![b_oid.unwrap()] } }
            else if target == POINT_INDEX { vec!["--cached".into(), b_oid.unwrap()] }
            else if base == POINT_INDEX { vec!["--cached".into(), "-R".into(), t_oid.unwrap()] }
            else { vec![b_oid.unwrap(), t_oid.unwrap()] };
        Ok((bp, tp, sel, target == POINT_WORKTREE))
    }
}

// --- Turn code diffs & checkpoints ---

pub struct TurnGitBaseline { pub repo_root: PathBuf, pub tree: String, pub object_dir: PathBuf, pub alternate_object_dir: PathBuf }

fn safe_name(s: &str) -> String { s.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect() }

pub fn code_diffs_dir(store: &ServerStore, sid: &str) -> PathBuf {
    let base = std::env::var("AGENTSDOCK_STATE_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| store.state_dir().to_path_buf());
    base.join("code_diffs").join(safe_name(sid))
}

fn snapshot_timeout() -> Duration {
    let raw = std::env::var("AGENTSDOCK_CODE_DIFF_SNAPSHOT_TIMEOUT_SECONDS")
        .or_else(|_| std::env::var("CODE_DIFF_SNAPSHOT_TIMEOUT_SECONDS"))
        .ok();
    let secs = raw
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_SNAPSHOT_TIMEOUT_SECS)
        .max(0.1);
    Duration::from_secs_f64(secs)
}

fn raw_git_path_to_pathbuf(raw: &[u8]) -> Option<PathBuf> {
    if raw.is_empty() || raw.len() > SNAPSHOT_MAX_PATH_BYTES || raw.contains(&0) {
        return None;
    }
    let decoded = String::from_utf8_lossy(raw);
    if decoded.starts_with('/') || decoded.split(['/', '\\']).any(|part| part == "..") {
        return None;
    }
    #[cfg(unix)]
    {
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(raw)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(decoded.as_ref()))
    }
}

fn capture_tree_bounded(
    repo: &Repo,
    obj: &Path,
    alt: &Path,
    tmp_idx: &Path,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Option<String> {
    struct TempCleanup {
        files: Vec<PathBuf>,
    }
    impl Drop for TempCleanup {
        fn drop(&mut self) {
            for p in &self.files {
                let _ = fs::remove_file(p);
            }
        }
    }

    let pathspec_path = tmp_idx.with_extension("paths");
    let lock_path = PathBuf::from(format!("{}.lock", tmp_idx.display()));
    let _cleanup = TempCleanup {
        files: vec![tmp_idx.to_path_buf(), lock_path, pathspec_path.clone()],
    };
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) || Instant::now() >= deadline {
        return None;
    }
    let _ = fs::create_dir_all(obj);
    let r = Repo {
        root: repo.root.clone(),
        gitdir: repo.gitdir.clone(),
        index: repo.index.clone(),
        index_override: Some(tmp_idx.to_path_buf()),
        gix_shared: None,
    };
    let env = [
        ("GIT_OBJECT_DIRECTORY", obj.to_string_lossy().to_string()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", alt.to_string_lossy().to_string()),
    ];

    // 1. Seed tmp_idx from `.git/index` (when small enough) or `read-tree HEAD/--empty` so we
    //    never re-stat and re-hash every unchanged tracked file on every turn.
    let mut seeded = false;
    if let Ok(meta) = fs::symlink_metadata(&repo.index) {
        if meta.is_file() && meta.len() <= SNAPSHOT_INDEX_MAX_BYTES {
            if fs::copy(&repo.index, tmp_idx).is_ok() {
                #[cfg(unix)]
                let _ = fs::set_permissions(tmp_idx, fs::Permissions::from_mode(0o600));
                seeded = true;
            }
        }
    }
    if !seeded {
        let head = repo
            .git_bounded(&["rev-parse", "--verify", "HEAD"], 256, &[], deadline, cancel)
            .and_then(|(out, code)| {
                let s = String::from_utf8_lossy(&out).trim().to_string();
                (code == 0 && !s.is_empty()).then_some(s)
            });
        let read_res = match head.as_deref() {
            Some(h) => r.git_bounded(&["read-tree", h], 256, &env, deadline, cancel),
            None => r.git_bounded(&["read-tree", "--empty"], 256, &env, deadline, cancel),
        };
        if read_res.map(|(_, code)| code != 0).unwrap_or(true) {
            return None;
        }
    }

    // 2. Discover only unstaged tracked changes and untracked non-ignored files, enforcing
    //    Python `server/agent_server.py`'s path, per-file, and aggregate byte limits so huge
    //    untracked ML/sim artifacts on NFS cannot stall turn startup.
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    for args in [
        &["diff", "--no-ext-diff", "--name-only", "-z", "--"][..],
        &["ls-files", "--others", "--exclude-standard", "-z", "--"][..],
    ] {
        let (payload, code) = r.git_bounded(args, SNAPSHOT_DISCOVERY_MAX_BYTES, &env, deadline, cancel)?;
        if code != 0 || (!payload.is_empty() && !payload.ends_with(&[0])) {
            return None;
        }
        for raw in payload.split(|&b| b == 0) {
            if raw.is_empty() {
                continue;
            }
            if seen.insert(raw.to_vec()) {
                paths.push(raw.to_vec());
                if paths.len() > SNAPSHOT_MAX_PATHS {
                    return None;
                }
            }
        }
    }

    let mut aggregate_bytes = 0u64;
    for raw in &paths {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) || Instant::now() >= deadline {
            return None;
        }
        let rel = raw_git_path_to_pathbuf(raw)?;
        match fs::symlink_metadata(repo.root.join(&rel)) {
            Ok(meta) => {
                let size = meta.len();
                if size > SNAPSHOT_MAX_FILE_BYTES {
                    return None;
                }
                aggregate_bytes = aggregate_bytes.saturating_add(size);
                if aggregate_bytes > SNAPSHOT_MAX_BYTES {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Tracked deletion: zero-byte snapshot input.
            }
            Err(_) => return None,
        }
    }

    // 3. Stage only the discovered paths into tmp_idx, then write the tree.
    if !paths.is_empty() {
        let mut buf = Vec::with_capacity(paths.iter().map(|p| p.len() + 1).sum());
        for p in &paths {
            buf.extend_from_slice(p);
            buf.push(0);
        }
        fs::write(&pathspec_path, &buf).ok()?;
        let pathspec_arg = format!("--pathspec-from-file={}", pathspec_path.display());
        let (_, add_code) = r.git_bounded(
            &["add", "-A", &pathspec_arg, "--pathspec-file-nul"],
            1024,
            &env,
            deadline,
            cancel,
        )?;
        if add_code != 0 {
            return None;
        }
    }

    let (out, code) = r.git_bounded(&["write-tree"], 256, &env, deadline, cancel)?;
    let tree = String::from_utf8_lossy(&out).trim().to_string();
    if code == 0 && is_hex(&tree, 40, 64) { Some(tree) } else { None }
}

pub fn capture_turn_git_baseline(store: &ServerStore, sid: &str, run_id: &str, cwd: &Path) -> Option<TurnGitBaseline> {
    capture_turn_git_baseline_cancellable(store, sid, run_id, cwd, None)
}

pub fn capture_turn_git_baseline_cancellable(
    store: &ServerStore,
    sid: &str,
    run_id: &str,
    cwd: &Path,
    cancel: Option<&AtomicBool>,
) -> Option<TurnGitBaseline> {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return None;
    }
    let deadline = Instant::now() + snapshot_timeout();
    let repo = Repo::from_path(cwd).ok()?;
    let root = code_diffs_dir(store, sid);
    let (obj, alt) = (root.join("checkpoints/objects"), repo.gitdir.join("objects"));
    let _ = fs::create_dir_all(&obj);
    let tmp = root.join(format!(".base-{}-{}.idx", safe_name(run_id), uuid::Uuid::new_v4().simple()));
    let tree = capture_tree_bounded(&repo, &obj, &alt, &tmp, deadline, cancel)?;
    Some(TurnGitBaseline { repo_root: repo.root, tree, object_dir: obj, alternate_object_dir: alt })
}

pub fn record_turn_code_diff(store: &ServerStore, sid: &str, run_id: &str, backend: Backend, cwd: &Path, base: &TurnGitBaseline, changed: &[String]) -> Option<(serde_json::Value, Option<serde_json::Value>)> {
    let deadline = Instant::now() + snapshot_timeout();
    let repo = Repo::from_path(cwd).ok()?;
    if repo.root != base.repo_root { return None; }
    let root = code_diffs_dir(store, sid);
    let cp_dir = root.join("checkpoints");
    let _ = fs::create_dir_all(&cp_dir);
    let tmp = root.join(format!(".cur-{}-{}.idx", safe_name(run_id), uuid::Uuid::new_v4().simple()));
    let cur = capture_tree_bounded(&repo, &base.object_dir, &base.alternate_object_dir, &tmp, deadline, None)?;
    if cur == base.tree { return None; }
    let env = [
        ("GIT_OBJECT_DIRECTORY", base.object_dir.to_string_lossy().to_string()),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", base.alternate_object_dir.to_string_lossy().to_string()),
        ("GIT_AUTHOR_NAME", "AgentsDock".into()), ("GIT_AUTHOR_EMAIL", "checkpoint@agentsdock.invalid".into()),
        ("GIT_COMMITTER_NAME", "AgentsDock".into()), ("GIT_COMMITTER_EMAIL", "checkpoint@agentsdock.invalid".into()),
    ];
    let (co, cc) = repo.git_bounded(&["commit-tree", &base.tree, "-m", &format!("AgentsDock checkpoint {run_id}")], 256, &env, deadline, None)?;
    let commit = String::from_utf8_lossy(&co).trim().to_string();
    let (no, nc) = repo.git_bounded(&["diff", "--name-only", "-z", &base.tree, &cur], MAX_OUTPUT, &env, deadline, None)?;
    if cc != 0 || nc != 0 || !is_hex(&commit, 40, 64) { return None; }
    let files: Vec<String> = no.split(|&b| b == 0).filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(b).to_string()).collect();
    let _ = fs::write(cp_dir.join(safe_name(run_id)), format!("{commit}\n"));
    let cp = serde_json::json!({ "run_id": run_id, "checkpoint_commit": commit, "changed_files": files });
    if let Ok(ev) = serde_json::from_value::<Event>(serde_json::json!({ "type": "turn_checkpoint", "run_id": run_id, "backend": backend, "checkpoint_commit": commit, "changed_files": files })) {
        let _ = store.append_event(sid, ev, 0);
    }
    let clean: Vec<String> = changed.iter().filter(|p| repo.validate_path(p).is_ok()).cloned().collect();
    let mut da: Vec<&str> = vec!["diff", "--no-ext-diff", "--no-textconv", "--find-renames", "--unified=3", &base.tree, &cur];
    if !clean.is_empty() { da.push("--"); for p in &clean { da.push(p.as_str()); } }
    let cd = match repo.git_bounded(&da, 16 * 1024 * 1024, &env, deadline, None) {
        Some((pb, 0)) if !pb.is_empty() => {
            let _ = fs::write(root.join(format!("{}.patch", safe_name(run_id))), &pb);
            if let Ok(ev) = serde_json::from_value::<Event>(serde_json::json!({ "type": "code_diff", "run_id": run_id, "backend": backend, "bytes": pb.len() })) {
                let _ = store.append_event(sid, ev, 0);
            }
            Some(serde_json::json!({ "run_id": run_id, "backend": backend, "bytes": pb.len(), "files": if clean.is_empty() { files } else { clean } }))
        }
        _ => None,
    };
    Some((cp, cd))
}

// --- Route handlers ---

async fn git_status_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<HashMap<String, String>>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.keys().any(|k| k.eq_ignore_ascii_case("token")))?;
    Ok(Json(Repo::open(&store, &id, false)?.status()?))
}

#[derive(Deserialize)]
struct DiffQ { path: String, #[serde(default = "d_unstaged")] view: String, #[serde(default)] token: Option<String> }
fn d_unstaged() -> String { "unstaged".into() }

async fn git_diff_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<DiffQ>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.token.is_some())?;
    let repo = Repo::open(&store, &id, false)?;
    let path = repo.validate_path(&q.path)?;
    if q.view != "staged" && q.view != "unstaged" { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_view", "View must be staged or unstaged.")); }
    let before = repo.status()?;
    let item = before["files"].as_array().and_then(|a| a.iter().find(|f| f["path"] == path))
        .ok_or_else(|| GitErr::fail(StatusCode::NOT_FOUND, "git_file_not_changed", "File has no changes."))?;
    let (diff, bin, trunc) = if item["untracked"] == true && q.view == "unstaged" {
        let (txt, b) = Repo::decode_text(repo.read_worktree(&path)?);
        if b { (String::new(), true, false) } else { let (d, t) = Repo::untracked_diff(&path, txt.as_deref().unwrap_or("")); (d, false, t) }
    } else if item["conflicted"] != true && item.get("original_path").is_none() && repo.gix_repo().is_some() {
        let gix_repo = repo.gix_repo().unwrap();
        let (old_bytes, new_bytes) = if q.view == "staged" {
            let head_blob = match gix_repo.head_tree() {
                Ok(tree) => repo.read_tree_blob(&gix_repo, &tree, &path)?.map(|(b, _)| b),
                Err(_) => None,
            };
            let idx_blob = repo.read_index_blob(&gix_repo, &path)?.map(|(b, _)| b);
            (head_blob, idx_blob)
        } else {
            let idx_blob = repo.read_index_blob(&gix_repo, &path)?.map(|(b, _)| b);
            let wt_blob = repo.read_worktree(&path)?;
            (idx_blob, wt_blob)
        };
        unified_diff_blobs(&path, old_bytes.as_deref(), new_bytes.as_deref())
    } else {
        let mut a = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames"];
        if q.view == "staged" { a.push("--cached"); }
        a.extend(["--", &path]);
        let orig = item.get("original_path").and_then(|v| v.as_str()).map(|s| repo.validate_path(s)).transpose()?;
        if let Some(ref o) = orig { a.push(o.as_str()); }
        let (out, _, tr) = repo.git(&a, true, None, MAX_OUTPUT, true, &[])?;
        let b = out.windows(13).any(|w| w == b"Binary files ") || out.windows(16).any(|w| w == b"GIT binary patch");
        (String::from_utf8_lossy(&out).to_string(), b, tr)
    };
    let rev = before["revision"].as_str().unwrap_or("");
    repo.checked_status(rev)?;
    Ok(Json(serde_json::json!({ "path": path, "view": q.view, "diff": diff, "binary": bin, "truncated": trunc, "revision": rev })))
}

#[derive(Deserialize)]
struct PathTokenQ { path: String, #[serde(default)] token: Option<String> }

async fn git_conflict_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathTokenQ>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.token.is_some())?;
    let repo = Repo::open(&store, &id, false)?;
    let path = repo.validate_path(&q.path)?;
    let before = repo.status()?;
    if !before["files"].as_array().map(|a| a.iter().any(|f| f["path"] == path && f["conflicted"] == true)).unwrap_or(false) {
        return Err(GitErr::fail(StatusCode::CONFLICT, "git_not_conflicted", "File not conflicted."));
    }
    let (mut base, mut ours, mut theirs, mut bin) = (None, None, None, false);
    if let Some((gix_repo, index)) = repo.gix_repo().and_then(|r| open_fresh_index(&r).map(|i| (r, i))) {
        for entry in index.entries() {
            let stage = entry.stage_raw();
            if stage == 0 {
                continue;
            }
            if entry.path(&index) == path.as_bytes() {
                let data = repo.read_git_blob(&gix_repo, entry.id)?;
                let (txt, b) = Repo::decode_text(Some(data));
                bin |= b
                    || (entry.mode != gix::index::entry::Mode::FILE
                        && entry.mode != gix::index::entry::Mode::FILE_EXECUTABLE);
                match stage {
                    1 => base = txt,
                    2 => ours = txt,
                    3 => theirs = txt,
                    _ => {}
                }
            }
        }
    } else {
        let (raw, _, _) = repo.git(&["ls-files", "--unmerged", "-z", "--", &path], true, None, MAX_OUTPUT, false, &[])?;
        for e in raw.split(|&b| b == 0).filter(|b| !b.is_empty()) {
            if let Some(tab) = e.iter().position(|&b| b == b'\t') {
                let p: Vec<&str> = std::str::from_utf8(&e[..tab]).unwrap_or("").split(' ').collect();
                if p.len() == 3 {
                    let (data, _, _) = repo.git(&["cat-file", "blob", p[1]], true, None, MAX_TEXT, false, &[])?;
                    let (txt, b) = Repo::decode_text(Some(data));
                    bin |= b || (p[0] != "100644" && p[0] != "100755");
                    match p[2] { "1" => base = txt, "2" => ours = txt, "3" => theirs = txt, _ => {} }
                }
            }
        }
    }
    let (res, rbin) = Repo::decode_text(repo.read_worktree(&path)?);
    let rev = before["revision"].as_str().unwrap_or("");
    repo.checked_status(rev)?;
    Ok(Json(serde_json::json!({ "path": path, "base": base, "ours": ours, "theirs": theirs, "result": res.unwrap_or_default(), "binary": bin || rbin, "revision": rev })))
}

#[derive(Deserialize)]
struct RefsQ { #[serde(default = "d60")] limit: usize, #[serde(default)] token: Option<String> }
fn d60() -> usize { 60 }

async fn git_refs_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<RefsQ>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.token.is_some())?;
    let repo = Repo::open(&store, &id, false)?;
    Ok(Json(repo.refs(q.limit)?))
}

#[derive(Deserialize)]
struct CompareQ { base: String, target: String, #[serde(default)] token: Option<String> }
#[derive(Deserialize)]
struct CompareDiffQ { base: String, target: String, path: String, #[serde(default)] token: Option<String> }

async fn git_compare_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<CompareQ>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.token.is_some())?;
    let repo = Repo::open(&store, &id, false)?;
    let (bp, tp, sel, wt) = repo.compare_sel(&q.base, &q.target)?;
    let (mut files, clipped) = if let Some(gix_files) = repo.gix_repo().and_then(|gix_repo| {
        repo.compare_files_gix(&gix_repo, &q.base, bp["resolved"].as_str(), &q.target, tp["resolved"].as_str())
    }) {
        (gix_files, false)
    } else {
        let mut a = vec!["diff", "--name-status", "-z", "--no-renames", "--no-ext-diff", "--ignore-submodules=none"];
        for s in &sel { a.push(s.as_str()); }
        a.push("--");
        let (raw, _, clipped) = repo.git(&a, true, None, MAX_OUTPUT, true, &[])?;
        let mut files = Vec::new();
        let mut it = raw.split(|&b| b == 0);
        while let Some(st) = it.next() {
            if st.is_empty() { continue; }
            if let Some(p) = it.next().filter(|b| !b.is_empty()) {
                files.push(serde_json::json!({ "path": String::from_utf8_lossy(p), "status": String::from_utf8_lossy(&st[..1]), "untracked": false }));
            }
        }
        if wt {
            let (o, _, _) = repo.git(&["ls-files", "--others", "--exclude-standard", "-z"], true, None, MAX_OUTPUT, false, &[])?;
            for e in o.split(|&b| b == 0).filter(|b| !b.is_empty()) { files.push(serde_json::json!({ "path": String::from_utf8_lossy(e), "status": "A", "untracked": true })); }
        }
        (files, clipped)
    };
    files.sort_by(|x, y| x["path"].as_str().cmp(&y["path"].as_str()));
    let trunc = clipped || files.len() > MAX_COMPARE_FILES;
    files.truncate(MAX_COMPARE_FILES);
    Ok(Json(serde_json::json!({ "base": bp, "target": tp, "files": files, "truncated": trunc })))
}

async fn git_compare_diff_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<CompareDiffQ>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.token.is_some())?;
    let repo = Repo::open(&store, &id, false)?;
    let path = repo.validate_path(&q.path)?;
    let (bp, tp, sel, wt) = repo.compare_sel(&q.base, &q.target)?;
    if let Some(gix_repo) = repo.gix_repo() {
        let old_b = repo.read_point_blob(&gix_repo, &q.base, bp["resolved"].as_str(), &path)?;
        let new_b = repo.read_point_blob(&gix_repo, &q.target, tp["resolved"].as_str(), &path)?;
        let (diff, bin, trunc) = if old_b.is_none() && wt {
            let (txt, is_b) = Repo::decode_text(new_b);
            if let Some(t) = txt {
                if is_b { (String::new(), true, false) }
                else { let (d, tr) = Repo::untracked_diff(&path, &t); (d, false, tr) }
            } else {
                (String::new(), false, false)
            }
        } else {
            unified_diff_blobs(&path, old_b.as_deref(), new_b.as_deref())
        };
        return Ok(Json(serde_json::json!({ "path": path, "base": q.base, "target": q.target, "diff": diff, "binary": bin, "truncated": trunc })));
    }
    let mut a = vec!["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--no-renames"];
    for s in &sel { a.push(s.as_str()); }
    a.extend(["--", &path]);
    let (out, _, mut trunc) = repo.git(&a, true, None, MAX_OUTPUT, true, &[])?;
    let mut diff = String::from_utf8_lossy(&out).to_string();
    let mut bin = out.windows(13).any(|w| w == b"Binary files ") || out.windows(16).any(|w| w == b"GIT binary patch");
    if out.is_empty() && wt && repo.git(&["ls-files", "--error-unmatch", "--", &path], false, None, 256, false, &[])?.1 != 0 {
        let (txt, is_b) = Repo::decode_text(repo.read_worktree(&path)?);
        if let Some(t) = txt { bin = is_b; if !bin { let (d, tr) = Repo::untracked_diff(&path, &t); diff = d; trunc = tr; } }
    }
    Ok(Json(serde_json::json!({ "path": path, "base": q.base, "target": q.target, "diff": diff, "binary": bin, "truncated": trunc })))
}

#[derive(Deserialize)]
struct GitActionBody {
    action: String, expected_revision: String, #[serde(default)] paths: Option<Vec<String>>,
    #[serde(default)] message: Option<String>, #[serde(default)] path: Option<String>, #[serde(default)] content: Option<String>,
    #[serde(default)] confirmed: bool, #[serde(default)] target: Option<String>, #[serde(default)] branch: Option<String>, #[serde(default)] mode: Option<String>,
}

async fn git_action_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<HashMap<String, String>>, Json(req): Json<GitActionBody>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.keys().any(|k| k.eq_ignore_ascii_case("token")))?;
    let mut repo = Repo::open(&store, &id, true)?;
    let _lock = repo_lock(&repo.root);
    let before = repo.checked_status(&req.expected_revision)?;
    let avail: HashMap<String, &serde_json::Value> = before["files"].as_array().into_iter().flatten().filter_map(|f| f["path"].as_str().map(|p| (p.to_string(), f))).collect();
    let mut paths = Vec::new();
    for p in req.paths.as_deref().unwrap_or(&[]) { paths.push(repo.validate_path(p)?); }
    let dpaths = if req.action == "resolve" { vec![repo.validate_path(req.path.as_deref().unwrap_or(""))?] }
        else if matches!(req.action.as_str(), "continue" | "abort") {
            repo.git(&["ls-files", "-z"], true, None, MAX_OUTPUT, false, &[])?.0.split(|&b| b == 0).filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(b).to_string()).collect()
        } else { paths.clone() };
    repo.safe_git_config(&req.action, &dpaths)?;

    match req.action.as_str() {
        "stage" | "unstage" => {
            if paths.is_empty() || paths.iter().any(|p| !avail.contains_key(p)) { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_selection", "Select files from current changes.")); }
            if paths.iter().any(|p| avail[p]["conflicted"] == true) { return Err(GitErr::fail(StatusCode::CONFLICT, "git_unresolved_conflict", "Resolve conflicts first.")); }
            let mut full = Vec::new();
            for p in &paths {
                if !full.contains(p) { full.push(p.clone()); }
                if let Some(op) = avail[p].get("original_path").and_then(|v| v.as_str()) { let vp = repo.validate_path(op)?; if !full.contains(&vp) { full.push(vp); } }
            }
            let mut a: Vec<&str> = if req.action == "stage" { vec!["add", "--"] } else if before["head"].is_string() { vec!["reset", "--quiet", "HEAD", "--"] } else { vec!["update-index", "--force-remove", "--"] };
            for p in &full { a.push(p.as_str()); }
            repo.git(&a, true, None, MAX_OUTPUT, false, &[])?;
        }
        "discard" | "restore" => {
            if !req.confirmed { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_discard_confirmation_required", "Confirm discard.")); }
            if paths.is_empty() || paths.iter().any(|p| !avail.contains_key(p) || avail[p]["unstaged"] != true || avail[p]["conflicted"] == true) {
                return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_selection", "Select unstaged/untracked files."));
            }
            let tr: Vec<&str> = paths.iter().filter(|p| avail[*p]["untracked"] != true).map(String::as_str).collect();
            let ut: Vec<&str> = paths.iter().filter(|p| avail[*p]["untracked"] == true).map(String::as_str).collect();
            if !tr.is_empty() { let mut a = vec!["checkout-index", "--force", "--"]; a.extend(tr); repo.git(&a, true, None, MAX_OUTPUT, false, &[])?; }
            if !ut.is_empty() { let mut a = vec!["clean", "--force", "--quiet", "--"]; a.extend(ut); repo.git(&a, true, None, MAX_OUTPUT, false, &[])?; }
        }
        "commit" => {
            let msg = req.message.as_deref().unwrap_or("");
            if msg.trim().is_empty() { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_commit_message_required", "Commit message required.")); }
            if before["conflict_count"].as_u64().unwrap_or(0) > 0 { return Err(GitErr::fail(StatusCode::CONFLICT, "git_unresolved_conflict", "Resolve conflicts first.")); }
            if !before["operation"].is_null() { return Err(GitErr::fail(StatusCode::CONFLICT, "git_operation_in_progress", "Finish current operation first.")); }
            if before["staged_count"].as_u64().unwrap_or(0) == 0 { return Err(GitErr::fail(StatusCode::CONFLICT, "git_nothing_staged", "Stage files before committing.")); }
            repo.git(&["commit", "--file=-"], true, Some(msg.as_bytes()), MAX_OUTPUT, false, &[])?;
        }
        "resolve" => {
            let path = repo.validate_path(req.path.as_deref().unwrap_or(""))?;
            if !avail.get(&path).map(|f| f["conflicted"] == true).unwrap_or(false) { return Err(GitErr::fail(StatusCode::CONFLICT, "git_not_conflicted", "Not conflicted.")); }
            let content = req.content.as_deref().ok_or_else(|| GitErr::fail(StatusCode::BAD_REQUEST, "git_resolution_required", "Content required."))?;
            if content.as_bytes().contains(&0) || content.len() > MAX_TEXT { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_resolution", "Invalid content.")); }
            if content.lines().any(|l| l.starts_with("<<<<<<<") || l.starts_with("=======") || l.starts_with(">>>>>>>") || l.starts_with("|||||||")) {
                return Err(GitErr::fail(StatusCode::CONFLICT, "git_conflict_markers", "Remove conflict markers first."));
            }
            fs::write(repo.root.join(&path), content.as_bytes()).map_err(|e| GitErr::fail(StatusCode::CONFLICT, "git_unsafe_resolution", e.to_string()))?;
            repo.git(&["add", "--", &path], true, None, MAX_OUTPUT, false, &[])?;
        }
        "continue" | "abort" => {
            let op = before["operation"].as_str().ok_or_else(|| GitErr::fail(StatusCode::CONFLICT, "git_no_operation", "No operation in progress."))?;
            if req.action == "abort" && !req.confirmed { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_abort_confirmation_required", "Confirm abort.")); }
            if req.action == "continue" && before["conflict_count"].as_u64().unwrap_or(0) > 0 { return Err(GitErr::fail(StatusCode::CONFLICT, "git_unresolved_conflict", "Resolve conflicts first.")); }
            let _ = repo.git(&[op, &format!("--{}", req.action)], false, None, MAX_OUTPUT, false, &[])?;
        }
        "stash" => {
            let sub = req.mode.as_deref().unwrap_or("push");
            if !matches!(sub, "push" | "pop" | "apply" | "drop") { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_action", "Invalid stash mode.")); }
            repo.git(&["stash", sub], true, None, MAX_OUTPUT, false, &[])?;
        }
        "checkout" => {
            let t = req.target.as_deref().or(req.branch.as_deref()).unwrap_or("");
            if !valid_rev(t) { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_revision", "Invalid target.")); }
            repo.git(&["checkout", t], true, None, MAX_OUTPUT, false, &[])?;
        }
        "branch" => {
            let b = req.branch.as_deref().or(req.target.as_deref()).unwrap_or("");
            if !valid_rev(b) { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_revision", "Invalid branch.")); }
            let args: &[&str] = if req.mode.as_deref() == Some("delete") { &["branch", "-d", b] } else { &["branch", b] };
            repo.git(args, true, None, MAX_OUTPUT, false, &[])?;
        }
        "pull" => { repo.git(&["pull", "--ff-only"], true, None, MAX_OUTPUT, false, &[])?; }
        "push" => { repo.git(&["push"], true, None, MAX_OUTPUT, false, &[])?; }
        "reset" => {
            let t = req.target.as_deref().unwrap_or("HEAD");
            if !valid_rev(t) { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_revision", "Invalid reset target.")); }
            let mode = match req.mode.as_deref().unwrap_or("mixed") {
                "soft" => "--soft", "mixed" => "--mixed", "hard" if req.confirmed => "--hard",
                "hard" => return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_discard_confirmation_required", "Confirm hard reset.")),
                _ => return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_action", "Invalid reset mode.")),
            };
            repo.git(&["reset", mode, t], true, None, MAX_OUTPUT, false, &[])?;
        }
        _ => return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_action", "Unsupported Git action.")),
    }
    repo.refresh_gix();
    Ok(Json(repo.status()?))
}

#[derive(Deserialize)]
struct CheckpointRestoreBody { run_id: String, expected_revision: String, #[serde(default)] confirmed: bool }

fn prune_empty_parent_dirs(root: &Path, path: &Path) {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// Incrementally restores the workspace working tree to `run_id`'s checkpoint commit:
/// - Computes `candidates = dirty/untracked(before) ∪ diff-tree(HEAD, checkpoint)` in O(changed files),
/// - Deletes only paths in `candidates \ checkpoint`,
/// - Runs `checkout-index --force --stdin -z` ONLY on `candidates ∩ checkpoint` (leaving all
///   unchanged tracked files untouched on disk with original mtimes/inodes preserved!).
/// - Falls back cleanly to full checkout only on unborn repos (no `HEAD` commit yet).
pub(crate) fn restore_checkpoint_inner(
    store: &Arc<ServerStore>,
    session_id: &str,
    run_id: &str,
    expected_revision: Option<&str>,
) -> Result<(serde_json::Value, String), GitErr> {
    let cp_dir = code_diffs_dir(store, session_id).join("checkpoints");
    let commit = fs::read_to_string(cp_dir.join(safe_name(run_id)))
        .map_err(|_| GitErr::fail(StatusCode::NOT_FOUND, "git_checkpoint_not_found", "Checkpoint not found."))?
        .trim()
        .to_string();
    if !is_hex(&commit, 40, 64) {
        return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_invalid_checkpoint", "Invalid checkpoint commit."));
    }
    let mut repo = Repo::open(store, session_id, true)?;
    let _lock = repo_lock(&repo.root);
    let before = match expected_revision.filter(|s| !s.trim().is_empty()) {
        Some(rev) => repo.checked_status(rev)?,
        None => repo.status()?,
    };
    if !before["operation"].is_null() {
        return Err(GitErr::fail(
            StatusCode::CONFLICT,
            "git_operation_in_progress",
            "Finish current Git operation first.",
        ));
    }

    let alt = [(
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        cp_dir.join("objects").to_string_lossy().to_string(),
    )];
    let head_sha = before["head"].as_str().filter(|s| is_hex(s, 40, 64));

    if let Some(head) = head_sha {
        // 1. Collect exact candidate set: current dirty/untracked paths ∪ tree diff(HEAD, checkpoint).
        let mut candidates: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if let Some(files) = before["files"].as_array() {
            for f in files {
                if let Some(p) = f["path"].as_str().filter(|s| !s.is_empty()) {
                    candidates.insert(p.to_string());
                }
                if let Some(op) = f["original_path"].as_str().filter(|s| !s.is_empty()) {
                    candidates.insert(op.to_string());
                }
            }
        }
        let (diff_raw, _, _) = repo.git(
            &["diff-tree", "-r", "--no-commit-id", "--name-only", "-z", head, &commit],
            true,
            None,
            MAX_OUTPUT,
            false,
            &alt,
        )?;
        for entry in diff_raw.split(|&b| b == 0).filter(|b| !b.is_empty()) {
            candidates.insert(String::from_utf8_lossy(entry).to_string());
        }

        if candidates.is_empty() {
            return Ok((before, commit));
        }

        // 2. Partition `candidates` into `to_checkout` (exists in checkpoint) vs `to_delete`.
        let mut in_commit: HashSet<String> = HashSet::new();
        let cand_vec: Vec<String> = candidates.iter().cloned().collect();
        if cand_vec.len() <= 512 {
            let mut args = vec!["ls-tree", "-r", "--name-only", "-z", &commit, "--"];
            for p in &cand_vec {
                args.push(p.as_str());
            }
            let (tree_raw, _, _) = repo.git(&args, true, None, MAX_OUTPUT, false, &alt)?;
            for entry in tree_raw.split(|&b| b == 0).filter(|b| !b.is_empty()) {
                in_commit.insert(String::from_utf8_lossy(entry).to_string());
            }
        } else {
            let (tree_raw, _, _) = repo.git(
                &["ls-tree", "-r", "--name-only", "-z", &commit],
                true,
                None,
                MAX_OUTPUT,
                false,
                &alt,
            )?;
            for entry in tree_raw.split(|&b| b == 0).filter(|b| !b.is_empty()) {
                let s = String::from_utf8_lossy(entry).to_string();
                if candidates.contains(&s) {
                    in_commit.insert(s);
                }
            }
        }

        let mut to_checkout: Vec<String> = Vec::new();
        for p in &cand_vec {
            if in_commit.contains(p) {
                to_checkout.push(p.clone());
            } else if repo.validate_path(p).is_ok() {
                let target = repo.root.join(p);
                if fs::symlink_metadata(&target).map(|m| !m.is_dir()).unwrap_or(false) {
                    let _ = fs::remove_file(&target);
                    prune_empty_parent_dirs(&repo.root, &target);
                }
            }
        }

        // 3. Checkout ONLY the changed/missing paths via `--stdin -z` (never `--all`).
        if !to_checkout.is_empty() {
            let mut stdin_bytes = Vec::new();
            for p in &to_checkout {
                stdin_bytes.extend_from_slice(p.as_bytes());
                stdin_bytes.push(0);
            }
            let scratch = repo
                .index
                .with_file_name(format!("agentsdock-cp-{}.idx", uuid::Uuid::new_v4().simple()));
            repo.index_override = Some(scratch.clone());
            let cp_res = (|| -> Result<(), GitErr> {
                repo.git(&["read-tree", &commit], true, None, MAX_OUTPUT, false, &alt)?;
                repo.git(
                    &["checkout-index", "--force", "--stdin", "-z"],
                    true,
                    Some(&stdin_bytes),
                    MAX_OUTPUT,
                    false,
                    &alt,
                )?;
                Ok(())
            })();
            repo.index_override = None;
            let _ = fs::remove_file(&scratch);
            cp_res?;
        }

        repo.refresh_gix();
        return Ok((repo.status()?, commit));
    }

    // Unborn repository fallback (0 commits in HEAD).
    let (tracked, _, _) = repo.git(&["ls-files", "-z"], true, None, MAX_OUTPUT, false, &[])?;
    let (others, _, _) = repo.git(&["ls-files", "--others", "--exclude-standard", "-z"], true, None, MAX_OUTPUT, false, &[])?;
    let scratch = repo.index.with_file_name(format!("agentsdock-cp-{}.idx", uuid::Uuid::new_v4().simple()));
    repo.index_override = Some(scratch.clone());
    let cp_res = (|| -> Result<Vec<u8>, GitErr> {
        repo.git(&["read-tree", &commit], true, None, MAX_OUTPUT, false, &alt)?;
        repo.git(&["checkout-index", "--all", "--force"], true, None, MAX_OUTPUT, false, &alt)?;
        Ok(repo.git(&["ls-files", "-z"], true, None, MAX_OUTPUT, false, &alt)?.0)
    })();
    repo.index_override = None;
    let _ = fs::remove_file(&scratch);
    let cp_set: HashSet<String> = cp_res?.split(|&b| b == 0).filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(b).to_string()).collect();
    for raw in [tracked, others] {
        for p in raw.split(|&b| b == 0).filter(|b| !b.is_empty()).map(|b| String::from_utf8_lossy(b).to_string()) {
            if !cp_set.contains(&p) && repo.validate_path(&p).is_ok() {
                let target = repo.root.join(&p);
                if fs::symlink_metadata(&target).map(|m| !m.is_dir()).unwrap_or(false) { let _ = fs::remove_file(&target); }
            }
        }
    }
    repo.refresh_gix();
    Ok((repo.status()?, commit))
}

async fn git_checkpoint_restore_route(State(store): State<Arc<ServerStore>>, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<HashMap<String, String>>, Json(req): Json<CheckpointRestoreBody>) -> Result<Json<serde_json::Value>, GitErr> {
    require_native_admin(&store, &h, q.keys().any(|k| k.eq_ignore_ascii_case("token")))?;
    if !req.confirmed { return Err(GitErr::fail(StatusCode::BAD_REQUEST, "git_checkpoint_confirmation_required", "Confirm checkpoint restore.")); }
    let st_clone = store.clone();
    let id_clone = id.clone();
    let run_id_clone = req.run_id.clone();
    let exp_rev = req.expected_revision.clone();
    let (status, commit) = tokio::task::spawn_blocking(move || {
        restore_checkpoint_inner(&st_clone, &id_clone, &run_id_clone, Some(&exp_rev))
    })
    .await
    .map_err(|e| GitErr::plain(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;
    if let Ok(ev) = serde_json::from_value::<Event>(serde_json::json!({
        "type": "workspace_checkpoint_restored",
        "run_id": req.run_id,
        "checkpoint_commit": commit,
    })) {
        let _ = store.append_event(&id, ev, 0);
    }
    Ok(Json(status))
}

async fn get_turn_diff_route(State(store): State<Arc<ServerStore>>, method: Method, headers: HeaderMap, AxumPath((id, run_id)): AxumPath<(String, String)>) -> Result<Response, GitErr> {
    check_diff_auth(&store, &headers)?;
    if store.get_session(&id).ok().flatten().is_none() { return Err(GitErr::plain(StatusCode::NOT_FOUND, "session not found")); }
    if run_id.is_empty() || !run_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(GitErr::plain(StatusCode::NOT_FOUND, "code diff not found"));
    }
    let mut file = fs::File::open(code_diffs_dir(&store, &id).join(format!("{run_id}.patch"))).map_err(|_| GitErr::plain(StatusCode::NOT_FOUND, "code diff not found"))?;
    let size = file.metadata().map_err(|_| GitErr::plain(StatusCode::NOT_FOUND, "code diff not found"))?.len();
    let etag = format!("\"{}\"", hex::encode(Sha256::digest(format!("{size}:{run_id}").as_bytes())));
    let if_range_ok = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok()).map(|v| v.trim() == etag).unwrap_or(true);
    let range = if let Some(raw) = if_range_ok.then(|| headers.get(header::RANGE).and_then(|v| v.to_str().ok())).flatten().map(str::trim).filter(|s| !s.is_empty()) {
        let bad = || GitErr { status: StatusCode::RANGE_NOT_SATISFIABLE, detail: serde_json::json!("Range Not Satisfiable"), headers: vec![(header::CONTENT_RANGE, format!("bytes */{size}")), (header::ACCEPT_RANGES, "bytes".into())] };
        if size == 0 { return Err(bad()); }
        let (s, e) = raw.strip_prefix("bytes=").or_else(|| raw.strip_prefix("BYTES=")).and_then(|v| v.split_once('-')).ok_or_else(bad)?;
        let (st, en) = if s.is_empty() { let suf: u64 = e.parse().map_err(|_| bad())?; if suf == 0 { return Err(bad()); } (size.saturating_sub(suf), size - 1) }
            else { let st: u64 = s.parse().map_err(|_| bad())?; if st >= size { return Err(bad()); } let en = if e.is_empty() { size - 1 } else { let v: u64 = e.parse().map_err(|_| bad())?; if v < st { return Err(bad()); } v.min(size - 1) }; (st, en) };
        Some((st, en))
    } else { None };
    let (start, end, status) = match range { Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT), None => (0, size.saturating_sub(1), StatusCode::OK) };
    let len = if size == 0 { 0 } else { end - start + 1 };
    let body = if method == Method::HEAD || len == 0 { Body::empty() } else {
        file.seek(SeekFrom::Start(start)).map_err(|e| GitErr::plain(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut buf = vec![0u8; len as usize];
        file.read_exact(&mut buf).map_err(|e| GitErr::plain(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Body::from(buf)
    };
    let mut b = Response::builder().status(status).header(header::CONTENT_TYPE, "text/x-diff; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, format!("inline; filename=\"{run_id}.patch\""))
        .header(header::ACCEPT_RANGES, "bytes").header(header::CONTENT_LENGTH, len.to_string())
        .header(header::ETAG, etag).header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if range.is_some() { b = b.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}")); }
    b.body(body).map_err(|_| GitErr::plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
        for args in [&["init", "-b", "main"][..], &["config", "user.name", "T"], &["config", "user.email", "t@e.com"]] {
            assert!(Command::new("git").current_dir(dir).args(args).status().unwrap().success());
        }
        fs::write(dir.join("a.txt"), "hello\n").unwrap();
        assert!(Command::new("git").current_dir(dir).args(["add", "a.txt"]).status().unwrap().success());
        assert!(Command::new("git").current_dir(dir).args(["commit", "-m", "init"]).status().unwrap().success());
    }

    #[tokio::test]
    async fn git_full_lifecycle_stale_fence_checkpoint_and_range_diff() {
        let (state, repo_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        init_repo(repo_dir.path());
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "tok-git".into()).unwrap());
        let sess = store.create_session(None, "Git".into(), Backend::Claude, None, Some(repo_dir.path().to_string_lossy().into()), None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, cli, auth) = (format!("http://{addr}"), reqwest::Client::new(), ("X-AgentsDock-Token", "tok-git"));
        let sid = &sess.id;

        assert_eq!(cli.get(format!("{base}/api/sessions/{sid}/workspace/git")).header("Authorization", "Bearer tok-git").send().await.unwrap().status(), 401);
        assert_eq!(cli.get(format!("{base}/api/sessions/{sid}/workspace/git")).header(auth.0, auth.1).header("Origin", "https://evil.test").send().await.unwrap().status(), 403);

        let baseline = capture_turn_git_baseline(&store, sid, "run_1", repo_dir.path()).unwrap();
        fs::write(repo_dir.path().join("a.txt"), "hello\nworld\n").unwrap();
        fs::write(repo_dir.path().join("new.txt"), "untracked line\n").unwrap();
        let (cp, cd) = record_turn_code_diff(&store, sid, "run_1", Backend::Claude, repo_dir.path(), &baseline, &["a.txt".into()]).unwrap();
        assert!(cp["checkpoint_commit"].is_string() && cd.is_some());

        let dr = cli.get(format!("{base}/api/sessions/{sid}/diffs/run_1")).header(auth.0, auth.1).header("Range", "bytes=0-15").send().await.unwrap();
        assert_eq!(dr.status(), 206);
        assert!(dr.headers().get("content-range").unwrap().to_str().unwrap().starts_with("bytes 0-15/"));
        assert_eq!(dr.bytes().await.unwrap().len(), 16);

        let st: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/git")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let rev = st["revision"].as_str().unwrap().to_string();
        assert_eq!(rev.len(), 64);
        assert_eq!(st["branch"], "main");
        let ud: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/git/diff?path=new.txt&view=unstaged")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(ud["diff"].as_str().unwrap().contains("+untracked line"));
        let refs: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/git/refs")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(refs["commits"].as_array().unwrap().len(), 1);
        let cmp: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/git/compare?base=HEAD&target=WORKTREE")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(cmp["files"].as_array().unwrap().len() >= 2);

        let stale = cli.post(format!("{base}/api/sessions/{sid}/workspace/git/action")).header(auth.0, auth.1)
            .json(&serde_json::json!({"action": "stage", "expected_revision": "0".repeat(64), "paths": ["a.txt"]})).send().await.unwrap();
        assert_eq!(stale.status(), 409);
        assert_eq!(stale.json::<serde_json::Value>().await.unwrap()["detail"]["code"], "git_stale_revision");

        let st2: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/workspace/git/action")).header(auth.0, auth.1)
            .json(&serde_json::json!({"action": "stage", "expected_revision": rev, "paths": ["a.txt"]})).send().await.unwrap().json().await.unwrap();
        assert_eq!(st2["staged_count"], 1);
        let st3: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/workspace/git/action")).header(auth.0, auth.1)
            .json(&serde_json::json!({"action": "commit", "expected_revision": st2["revision"], "message": "edit a"})).send().await.unwrap().json().await.unwrap();
        let restored: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/workspace/git/checkpoint/restore")).header(auth.0, auth.1)
            .json(&serde_json::json!({"run_id": "run_1", "expected_revision": st3["revision"], "confirmed": true})).send().await.unwrap().json().await.unwrap();
        assert!(restored["revision"].is_string());
        assert_eq!(fs::read_to_string(repo_dir.path().join("a.txt")).unwrap(), "hello\n");
        assert!(!repo_dir.path().join("new.txt").exists());
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn gix_status_refs_diff_compare_conflict_parity_with_git_cli() {
        // 1. Non-git directory -> workspace_not_git with 0 subprocess forks
        let non_git = tempfile::tempdir().unwrap();
        let err = Repo::from_path(non_git.path()).err().expect("non-git should fail");
        assert_eq!(err.detail["code"], "workspace_not_git");

        // 2. Unborn repo (no commits yet): staged file + untracked file + ignored file
        let unborn = tempfile::tempdir().unwrap();
        git_ok(unborn.path(), &["init", "-b", "main"]);
        git_ok(unborn.path(), &["config", "user.name", "Tester"]);
        git_ok(unborn.path(), &["config", "user.email", "t@example.com"]);
        fs::write(unborn.path().join(".gitignore"), "*.log\nbuild/\n").unwrap();
        fs::write(unborn.path().join("staged_new.txt"), "staged\n").unwrap();
        fs::write(unborn.path().join("ignored.log"), "secret\n").unwrap();
        fs::create_dir_all(unborn.path().join("nested/deep")).unwrap();
        fs::write(unborn.path().join("nested/deep/untracked.txt"), "deep\n").unwrap();
        git_ok(unborn.path(), &["add", "staged_new.txt"]);

        let unborn_repo = Repo::from_path(unborn.path()).unwrap();
        assert!(unborn_repo.gix_shared.is_some());
        let gix_unborn = unborn_repo.status().unwrap();
        let cli_unborn = unborn_repo.status_cli().unwrap();
        assert_eq!(gix_unborn["head"], cli_unborn["head"]);
        assert_eq!(gix_unborn["branch"], cli_unborn["branch"]);
        assert_eq!(gix_unborn["files"], cli_unborn["files"]);
        assert_eq!(gix_unborn["staged_count"], cli_unborn["staged_count"]);
        assert_eq!(gix_unborn["conflict_count"], cli_unborn["conflict_count"]);
        assert!(
            !gix_unborn["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "ignored.log"),
            "gitignored file must be excluded"
        );
        assert!(
            gix_unborn["files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["path"] == "nested/deep/untracked.txt" && f["untracked"] == true),
            "nested untracked file must be listed individually"
        );

        // 3. Full repo with committed, staged add, unstaged mod, staged+unstaged mod,
        //    staged delete, unstaged delete, untracked, nested untracked, ignored,
        //    branches, remote tracking ref, tags, and ahead/behind counts.
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-b", "main"]);
        git_ok(dir.path(), &["config", "user.name", "Tester"]);
        git_ok(dir.path(), &["config", "user.email", "t@example.com"]);
        fs::write(dir.path().join(".gitignore"), "*.tmp\nignored_dir/\n").unwrap();
        fs::write(dir.path().join("keep.txt"), "v1\n").unwrap();
        fs::write(dir.path().join("mod_unstaged.txt"), "line1\nline2\n").unwrap();
        fs::write(dir.path().join("mod_both.txt"), "orig\n").unwrap();
        fs::write(dir.path().join("del_staged.txt"), "gone\n").unwrap();
        fs::write(dir.path().join("del_unstaged.txt"), "gone2\n").unwrap();
        git_ok(dir.path(), &["add", "."]);
        git_ok(dir.path(), &["commit", "-m", "initial commit"]);
        git_ok(dir.path(), &["tag", "v0.1.0"]);
        git_ok(dir.path(), &["branch", "feature/demo"]);

        // Create a second commit + remote ref + upstream tracking to exercise ahead/behind & refs
        let first_oid = String::from_utf8_lossy(
            &Command::new("git").current_dir(dir.path()).args(["rev-parse", "HEAD"]).output().unwrap().stdout,
        )
        .trim()
        .to_string();
        git_ok(dir.path(), &["update-ref", "refs/remotes/origin/main", &first_oid]);
        git_ok(dir.path(), &["config", "remote.origin.url", "https://example.invalid/repo.git"]);
        git_ok(dir.path(), &["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
        git_ok(dir.path(), &["config", "branch.main.remote", "origin"]);
        git_ok(dir.path(), &["config", "branch.main.merge", "refs/heads/main"]);

        fs::write(dir.path().join("keep.txt"), "v2\n").unwrap();
        git_ok(dir.path(), &["add", "keep.txt"]);
        git_ok(dir.path(), &["commit", "-m", "second commit"]);
        git_ok(dir.path(), &["tag", "-a", "v0.2.0", "-m", "release 0.2.0"]);

        // Apply every working-tree/index status combination
        fs::write(dir.path().join("added_staged.txt"), "added\n").unwrap();
        git_ok(dir.path(), &["add", "added_staged.txt"]);
        fs::write(dir.path().join("mod_unstaged.txt"), "line1\nline2 changed\n").unwrap();
        fs::write(dir.path().join("mod_both.txt"), "staged edit\n").unwrap();
        git_ok(dir.path(), &["add", "mod_both.txt"]);
        fs::write(dir.path().join("mod_both.txt"), "staged + unstaged edit\n").unwrap();
        git_ok(dir.path(), &["rm", "del_staged.txt"]);
        fs::remove_file(dir.path().join("del_unstaged.txt")).unwrap();
        fs::write(dir.path().join("loose.txt"), "untracked\n").unwrap();
        fs::create_dir_all(dir.path().join("dir_a/dir_b")).unwrap();
        fs::write(dir.path().join("dir_a/dir_b/leaf.txt"), "nested untracked\n").unwrap();
        fs::write(dir.path().join("skip.tmp"), "ignored\n").unwrap();
        fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
        fs::write(dir.path().join("ignored_dir/file.txt"), "ignored\n").unwrap();

        let repo = Repo::from_path(dir.path()).unwrap();
        assert!(repo.gix_shared.is_some());
        let gix_st = repo.status().unwrap();
        let cli_st = repo.status_cli().unwrap();

        assert_eq!(gix_st["head"], cli_st["head"]);
        assert_eq!(gix_st["branch"], cli_st["branch"]);
        assert_eq!(gix_st["ahead"], cli_st["ahead"]);
        assert_eq!(gix_st["behind"], cli_st["behind"]);
        assert_eq!(gix_st["ahead"], 1);
        assert_eq!(gix_st["behind"], 0);
        assert_eq!(gix_st["staged_count"], cli_st["staged_count"]);
        assert_eq!(gix_st["conflict_count"], cli_st["conflict_count"]);
        assert_eq!(gix_st["files"], cli_st["files"], "gix status files must match git CLI exactly");

        // Verify refs parity (commits, branches, tags, remote_branches)
        let gix_refs = repo.refs(60).unwrap();
        let cli_refs = repo.refs_cli(60).unwrap();
        assert_eq!(gix_refs["head"], cli_refs["head"]);
        assert_eq!(gix_refs["branch"], cli_refs["branch"]);
        assert_eq!(gix_refs["commits"], cli_refs["commits"]);
        let mut gix_br: Vec<&str> = gix_refs["branches"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        let mut cli_br: Vec<&str> = cli_refs["branches"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        gix_br.sort();
        cli_br.sort();
        assert_eq!(gix_br, cli_br);
        let mut gix_tags: Vec<&str> = gix_refs["tags"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        let mut cli_tags: Vec<&str> = cli_refs["tags"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        gix_tags.sort();
        cli_tags.sort();
        assert_eq!(gix_tags, cli_tags);
        assert_eq!(gix_refs["remote_branches"], serde_json::json!(["origin/main"]));

        // Verify gix rev-parse + blob read + unified diff + compare
        let (bp, b_oid) = repo.resolve_point("HEAD~1").unwrap();
        assert_eq!(bp["resolved"].as_str(), Some(first_oid.as_str()));
        let gix_repo = repo.gix_repo().unwrap();
        let old_keep = repo.read_point_blob(&gix_repo, "HEAD~1", b_oid.as_deref(), "keep.txt").unwrap().unwrap();
        assert_eq!(old_keep, b"v1\n");
        let new_keep = repo.read_point_blob(&gix_repo, "HEAD", gix_st["head"].as_str(), "keep.txt").unwrap().unwrap();
        assert_eq!(new_keep, b"v2\n");
        let (udiff, is_bin, is_trunc) = unified_diff_blobs("keep.txt", Some(&old_keep), Some(&new_keep));
        assert!(!is_bin && !is_trunc);
        assert!(udiff.contains("-v1\n") && udiff.contains("+v2\n"));
        let cmp_c2c = repo.compare_files_gix(&gix_repo, "HEAD~1", b_oid.as_deref(), "HEAD", gix_st["head"].as_str()).unwrap();
        assert_eq!(cmp_c2c, vec![serde_json::json!({ "path": "keep.txt", "status": "M", "untracked": false })]);

        // 4. Merge conflict parity (UU)
        let cdir = tempfile::tempdir().unwrap();
        git_ok(cdir.path(), &["init", "-b", "main"]);
        git_ok(cdir.path(), &["config", "user.name", "Tester"]);
        git_ok(cdir.path(), &["config", "user.email", "t@example.com"]);
        fs::write(cdir.path().join("conflict.txt"), "base\n").unwrap();
        git_ok(cdir.path(), &["add", "conflict.txt"]);
        git_ok(cdir.path(), &["commit", "-m", "base"]);
        git_ok(cdir.path(), &["checkout", "-b", "theirs"]);
        fs::write(cdir.path().join("conflict.txt"), "theirs\n").unwrap();
        git_ok(cdir.path(), &["commit", "-am", "theirs"]);
        git_ok(cdir.path(), &["checkout", "main"]);
        fs::write(cdir.path().join("conflict.txt"), "ours\n").unwrap();
        git_ok(cdir.path(), &["commit", "-am", "ours"]);
        let merge_out = Command::new("git").current_dir(cdir.path()).args(["merge", "theirs"]).output().unwrap();
        assert!(!merge_out.status.success(), "merge should conflict");

        let crepo = Repo::from_path(cdir.path()).unwrap();
        let gix_conf = crepo.status().unwrap();
        let cli_conf = crepo.status_cli().unwrap();
        assert_eq!(gix_conf["operation"], "merge");
        assert_eq!(gix_conf["conflict_count"], 1);
        assert_eq!(gix_conf["files"], cli_conf["files"]);
        assert_eq!(gix_conf["files"][0]["conflicted"], true);
        assert_eq!(gix_conf["files"][0]["index_status"], "U");
        assert_eq!(gix_conf["files"][0]["worktree_status"], "U");

        // Verify gix unmerged index stage 1/2/3 blob reading (used by git_conflict_route)
        let cgix = crepo.gix_repo().unwrap();
        let cidx = open_fresh_index(&cgix).unwrap();
        let mut stages: HashMap<u32, String> = HashMap::new();
        for e in cidx.entries() {
            if e.stage_raw() != 0 && e.path(&cidx) == b"conflict.txt" {
                let data = crepo.read_git_blob(&cgix, e.id).unwrap();
                stages.insert(e.stage_raw(), String::from_utf8(data).unwrap());
            }
        }
        assert_eq!(stages.get(&1).map(String::as_str), Some("base\n"));
        assert_eq!(stages.get(&2).map(String::as_str), Some("ours\n"));
        assert_eq!(stages.get(&3).map(String::as_str), Some("theirs\n"));

        // 5. Symlinked index safety check via gix from_path
        #[cfg(unix)]
        {
            let sdir = tempfile::tempdir().unwrap();
            init_repo(sdir.path());
            let idx = sdir.path().join(".git/index");
            let alt = sdir.path().join(".git/index.real");
            fs::rename(&idx, &alt).unwrap();
            std::os::unix::fs::symlink(&alt, &idx).unwrap();
            let serr = Repo::from_path(sdir.path()).err().expect("symlink index must fail");
            assert_eq!(serr.detail["code"], "git_unsafe_index");
        }
    }

    #[test]
    fn bench_gix_vs_git_cli_status_and_refs() {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-b", "main"]);
        git_ok(dir.path(), &["config", "user.name", "Bench"]);
        git_ok(dir.path(), &["config", "user.email", "bench@example.com"]);
        fs::create_dir_all(dir.path().join("src")).unwrap();
        for i in 0..40 {
            fs::write(dir.path().join(format!("src/file_{i}.rs")), format!("pub fn f{i}() -> usize {{ {i} }}\n")).unwrap();
        }
        git_ok(dir.path(), &["add", "."]);
        git_ok(dir.path(), &["commit", "-m", "initial 40 files"]);
        for c in 1..=10 {
            fs::write(dir.path().join("src/file_0.rs"), format!("pub fn f0() -> usize {{ {c} }}\n")).unwrap();
            git_ok(dir.path(), &["commit", "-am", &format!("commit {c}")]);
        }
        git_ok(dir.path(), &["branch", "dev"]);
        git_ok(dir.path(), &["tag", "v1.0.0"]);
        fs::write(dir.path().join("src/file_1.rs"), "pub fn f1() -> usize { 999 }\n").unwrap();
        fs::write(dir.path().join("src/new_staged.rs"), "pub fn s() {}\n").unwrap();
        git_ok(dir.path(), &["add", "src/new_staged.rs"]);
        fs::write(dir.path().join("src/untracked.rs"), "pub fn u() {}\n").unwrap();

        let iters = 20;
        // Warm up once
        let r0 = Repo::from_path(dir.path()).unwrap();
        let _ = r0.status().unwrap();
        let _ = r0.refs(60).unwrap();

        let t_gix = std::time::Instant::now();
        for _ in 0..iters {
            let r = Repo::from_path(dir.path()).unwrap();
            let st = r.status().unwrap();
            let rf = r.refs(60).unwrap();
            assert_eq!(st["branch"], "main");
            assert_eq!(rf["commits"].as_array().unwrap().len(), 11);
        }
        let gix_elapsed = t_gix.elapsed();

        let t_cli = std::time::Instant::now();
        for _ in 0..iters {
            let r = Repo::from_path_cli(dir.path()).unwrap();
            let st = r.status_cli().unwrap();
            let rf = r.refs_cli(60).unwrap();
            assert_eq!(st["branch"], "main");
            assert_eq!(rf["commits"].as_array().unwrap().len(), 11);
        }
        let cli_elapsed = t_cli.elapsed();

        let speedup = cli_elapsed.as_secs_f64() / gix_elapsed.as_secs_f64().max(1e-9);
        println!(
            "[BENCH workspace_git_api] {iters} iters (from_path + status + refs): gix={:.2}ms ({:.2}ms/iter) vs git_cli={:.2}ms ({:.2}ms/iter) => {:.2}x speedup",
            gix_elapsed.as_secs_f64() * 1000.0,
            gix_elapsed.as_secs_f64() * 1000.0 / iters as f64,
            cli_elapsed.as_secs_f64() * 1000.0,
            cli_elapsed.as_secs_f64() * 1000.0 / iters as f64,
            speedup
        );
        assert!(gix_elapsed < cli_elapsed, "gix ({gix_elapsed:?}) should be faster than git CLI ({cli_elapsed:?})");
    }

    #[tokio::test]
    async fn incremental_checkpoint_restore_preserves_unchanged_inodes_and_atomic_rewind_works() {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git_ok = |args: &[&str]| {
            let out = Command::new("git").current_dir(&repo_dir).args(args).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        git_ok(&["init", "-b", "main"]);
        git_ok(&["config", "user.name", "Test"]);
        git_ok(&["config", "user.email", "test@example.com"]);
        fs::write(repo_dir.join("untouched.txt"), "keep-me-untouched\n").unwrap();
        fs::write(repo_dir.join("changed.txt"), "v1\n").unwrap();
        fs::write(repo_dir.join("deleted_later.txt"), "will-delete\n").unwrap();
        git_ok(&["add", "."]);
        git_ok(&["commit", "-m", "base"]);

        let store = Arc::new(
            ServerStore::open(dir.path().join("db.sqlite3").to_str().unwrap(), "cp".into(), "tok-cp".into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Incremental Restore".into(),
                agentsdock_proto::Backend::Claude,
                None,
                Some(repo_dir.to_string_lossy().to_string()),
                None,
                None,
            )
            .unwrap();

        // Record untouched.txt's exact mtime (and inode on unix) before the turn.
        let meta_before = fs::metadata(repo_dir.join("untouched.txt")).unwrap();
        let mtime_before = meta_before.modified().unwrap();
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            meta_before.ino()
        };

        // Capture turn baseline before edits, then mutate files during the turn.
        let snap = capture_turn_git_baseline(&store, &sess.id, "run_inc_1", &repo_dir).unwrap();
        let _ = store.append_event(&sess.id, agentsdock_proto::Event {
            event_type: "turn_started".into(),
            run_id: Some("run_inc_1".into()),
            prompt: Some("edit files".into()),
            ..Default::default()
        }, 4096).unwrap();

        // Mutate changed.txt, delete deleted_later.txt, add nested untracked file!
        fs::write(repo_dir.join("changed.txt"), "v2-dirty\n").unwrap();
        fs::remove_file(repo_dir.join("deleted_later.txt")).unwrap();
        fs::create_dir_all(repo_dir.join("tmp_dir")).unwrap();
        fs::write(repo_dir.join("tmp_dir/extra.txt"), "untracked\n").unwrap();

        let cp = record_turn_code_diff(&store, &sess.id, "run_inc_1", Backend::Claude, &repo_dir, &snap, &[]).unwrap();
        assert!(cp.0["checkpoint_commit"].is_string());
        let _ = store.append_event(&sess.id, agentsdock_proto::Event {
            event_type: "turn_finished".into(),
            run_id: Some("run_inc_1".into()),
            ..Default::default()
        }, 4096).unwrap();

        // Execute atomic rewind + incremental checkpoint restore in 1 HTTP call!
        let app = crate::http_compat::build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let latest = store.get_session(&sess.id).unwrap().unwrap().latest_event_seq;
        let resp: serde_json::Value = reqwest::Client::new()
            .post(format!("http://{addr}/api/sessions/{}/rewind", sess.id))
            .header("X-AgentsDock-Token", "tok-cp")
            .json(&serde_json::json!({
                "to_run_id": "run_inc_1",
                "expected_latest_seq": latest,
                "confirmed": true,
                "restore_checkpoint": true,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(resp["ok"], true, "atomic rewind failed: {resp}");
        assert!(resp["git_status"].is_object(), "expected git_status in atomic rewind response");

        // Verify working tree restored accurately AND untouched.txt was NEVER rewritten on disk!
        assert_eq!(fs::read_to_string(repo_dir.join("changed.txt")).unwrap(), "v1\n");
        assert_eq!(fs::read_to_string(repo_dir.join("deleted_later.txt")).unwrap(), "will-delete\n");
        assert!(!repo_dir.join("tmp_dir/extra.txt").exists());
        assert!(!repo_dir.join("tmp_dir").exists(), "empty parent dir should be pruned");

        let meta_after = fs::metadata(repo_dir.join("untouched.txt")).unwrap();
        assert_eq!(meta_after.modified().unwrap(), mtime_before, "untouched file mtime must not change");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(meta_after.ino(), ino_before, "untouched file inode must not change");
        }
        srv.abort();
    }

    #[test]
    fn git_baseline_honors_cancellation_and_skips_oversized_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo_dir = dir.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new("git").current_dir(&repo_dir).args(args).status().unwrap();
            assert!(st.success(), "git {:?} failed", args);
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        fs::write(repo_dir.join("tracked.txt"), "hello\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "init"]);

        let store = Arc::new(ServerStore::open(dir.path().join("s.sqlite3").to_str().unwrap(), "t".into(), "".into()).unwrap());
        let sess = store.create_session(None, "git-bound".into(), Backend::Gemini, Some(repo_dir.to_string_lossy().into()), None, None, None).unwrap();

        // 1. Pre-cancelled baseline returns None immediately without touching the repo.
        let cancelled = AtomicBool::new(true);
        assert!(capture_turn_git_baseline_cancellable(&store, &sess.id, "run_cancel", &repo_dir, Some(&cancelled)).is_none());

        // 2. Normal repo baseline succeeds quickly.
        assert!(capture_turn_git_baseline(&store, &sess.id, "run_ok", &repo_dir).is_some());

        // 3. Untracked file larger than SNAPSHOT_MAX_FILE_BYTES (64 MiB) is skipped cleanly
        //    via lstat instead of hashing gigabytes over NFS. Use a sparse file for instant I/O.
        let big = repo_dir.join("huge_checkpoint.bin");
        let f = fs::File::create(&big).unwrap();
        f.set_len(SNAPSHOT_MAX_FILE_BYTES + 1024).unwrap();
        drop(f);
        let t0 = Instant::now();
        assert!(capture_turn_git_baseline(&store, &sess.id, "run_big", &repo_dir).is_none());
        assert!(t0.elapsed() < Duration::from_secs(5), "oversized untracked file check took {:?}", t0.elapsed());
    }
}
