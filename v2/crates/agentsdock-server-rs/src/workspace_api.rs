use crate::auth_extractors::PlainHttpAuth;
use crate::range_stream::{serve_open_range_file, RangeStreamOptions, DEFAULT_RANGE_CHUNK_BYTES};
use crate::store::ServerStore;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

const MAX_PATH_CHARS: usize = 4096;
const DEFAULT_MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;
const MAX_PREVIEW_BYTES: usize = 100 * 1024 * 1024;
const MAX_SEARCH_SCAN: usize = 20_000;
const MAX_CONTENT_SCAN_FILES: usize = 256;
const MAX_CONTENT_FILE_BYTES: u64 = 256 * 1024;

#[cfg(target_os = "macos")]
const O_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(target_os = "macos")]
const O_NONBLOCK_FLAG: i32 = 0x0004;
#[cfg(target_os = "macos")]
const ELOOP_ERRNO: i32 = 62;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const O_NOFOLLOW_FLAG: i32 = 0x10000;
#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
const O_NOFOLLOW_FLAG: i32 = 0x20000;
#[cfg(target_os = "linux")]
const O_NONBLOCK_FLAG: i32 = 0x0800;
#[cfg(target_os = "linux")]
const ELOOP_ERRNO: i32 = 40;

const PREVIEW_TYPES: &[(&str, &str)] = &[
    ("avif", "image/avif"), ("bmp", "image/bmp"), ("gif", "image/gif"), ("ico", "image/x-icon"),
    ("jpeg", "image/jpeg"), ("jpg", "image/jpeg"), ("pdf", "application/pdf"), ("png", "image/png"),
    ("tif", "image/tiff"), ("tiff", "image/tiff"), ("webp", "image/webp"),
];
const IGNORED_DIRS: &[&str] = &[
    ".git", ".hg", ".svn", ".cache", ".next", ".turbo", ".venv", "__pycache__",
    "DerivedData", "build", "dist", "node_modules", "target", "venv",
];

static WRITE_LOCKS: OnceLock<Vec<Mutex<()>>> = OnceLock::new();
fn write_locks() -> &'static [Mutex<()>] { WRITE_LOCKS.get_or_init(|| (0..128).map(|_| Mutex::new(())).collect()) }
fn lock_idx(path: &Path) -> usize {
    let d = Sha256::digest(path.to_string_lossy().as_bytes());
    u16::from_be_bytes([d[0], d[1]]) as usize % write_locks().len()
}

pub fn router(store: Arc<ServerStore>) -> Router {
    Router::new()
        .route("/api/sessions/:id/workspace", get(get_workspace_info))
        .route("/api/sessions/:id/workspace/entries", get(get_workspace_entries))
        .route("/api/sessions/:id/workspace/file", get(get_workspace_file).put(put_workspace_file))
        .route("/api/sessions/:id/workspace/entry", post(create_entry).patch(rename_entry).delete(delete_entry))
        .route("/api/sessions/:id/workspace/search", get(search_workspace))
        .route("/api/sessions/:id/workspace/preview", get(preview_ws).head(preview_ws))
        .route("/api/sessions/:id/workspace/download", get(download_ws).head(download_ws))
        .route("/api/sessions/:id/workspace/absolute-file", get(get_abs_file).put(put_abs_file))
        .route("/api/sessions/:id/workspace/absolute-preview", get(preview_abs).head(preview_abs))
        .route("/api/sessions/:id/workspace/absolute-download", get(download_abs).head(download_abs))
        .route("/api/working-directories/complete", get(complete_working_directory))
        .with_state(store)
}

#[derive(Debug)]
struct ApiError { status: StatusCode, detail: serde_json::Value, headers: Vec<(header::HeaderName, String)> }
impl ApiError {
    fn coded(status: StatusCode, code: &str, msg: impl Into<String>) -> Self {
        Self { status, detail: serde_json::json!({ "code": code, "message": msg.into() }), headers: Vec::new() }
    }
    fn plain(status: StatusCode, msg: impl Into<String>) -> Self {
        Self { status, detail: serde_json::Value::String(msg.into()), headers: Vec::new() }
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut r = (self.status, Json(serde_json::json!({ "detail": self.detail }))).into_response();
        for (k, v) in self.headers { if let Ok(hv) = HeaderValue::from_str(&v) { r.headers_mut().insert(k, hv); } }
        r
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool { a.len() == b.len() && a.iter().zip(b).fold(0u8, |x, (&l, &r)| x | (l ^ r)) == 0 }
fn is_hex64(s: &str) -> bool { s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) }
fn max_text_bytes() -> usize { std::env::var("AGENTSDOCK_WORKSPACE_TEXT_MAX_BYTES").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_MAX_TEXT_BYTES) }

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" || raw.starts_with("~/") {
        if let Ok(home) = std::env::var("HOME") { return PathBuf::from(home).join(raw.strip_prefix("~/").unwrap_or("")); }
    }
    PathBuf::from(raw)
}

fn session_ws_root(store: &ServerStore, sid: &str, for_write: bool) -> Result<(bool, PathBuf), ApiError> {
    let sess = store.get_session(sid).ok().flatten()
        .ok_or_else(|| ApiError::coded(StatusCode::NOT_FOUND, "session_not_found", "Chat not found."))?;
    if for_write && sess.archived {
        return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_read_only", "Archived chats have read-only workspaces."));
    }
    let cwd = sess.cwd.as_deref().map(str::trim).unwrap_or("");
    if cwd.is_empty() { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_unavailable", "Chat has no working directory.")); }
    let root = fs::canonicalize(expand_tilde(cwd)).map_err(|_| ApiError::coded(StatusCode::CONFLICT, "workspace_unavailable", format!("Working directory unavailable: {cwd}")))?;
    if !root.is_dir() { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_unavailable", "Working directory is not a directory.")); }
    Ok((sess.archived, root))
}

fn normalize_rel(raw: &str, allow_root: bool) -> Result<String, ApiError> {
    if raw.contains('\0') || raw.len() > MAX_PATH_CHARS || raw.starts_with('/')
        || (raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':')
    {
        return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Workspace paths must be relative and valid."));
    }
    let mut parts = Vec::new();
    for p in raw.split('/') {
        if p.is_empty() || p == "." { continue; }
        if p == ".." { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Path cannot leave workspace.")); }
        parts.push(p);
    }
    let out = parts.join("/");
    if out.is_empty() && !allow_root { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Path required.")); }
    Ok(out)
}

fn normalize_abs(raw: &str) -> Result<(PathBuf, String), ApiError> {
    if raw.contains('\0') || raw.len() > MAX_PATH_CHARS {
        return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_absolute_file_path", "Invalid absolute path."));
    }
    let exp = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").map_err(|_| ApiError::coded(StatusCode::INTERNAL_SERVER_ERROR, "workspace_home_unavailable", "Home unavailable."))?;
        format!("{}/{}", home.trim_end_matches('/'), rest)
    } else { raw.to_string() };
    if !exp.starts_with('/') || exp.starts_with("//") || exp == "/" || exp.ends_with('/')
        || exp[1..].split('/').any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_absolute_file_path", "Canonical absolute file path required."));
    }
    #[cfg(target_os = "macos")]
    let target = match exp[1..].split('/').next().unwrap_or("") {
        "tmp" | "var" | "etc" => PathBuf::from(format!("/private{exp}")),
        _ => PathBuf::from(&exp),
    };
    #[cfg(not(target_os = "macos"))]
    let target = PathBuf::from(&exp);
    Ok((target, exp))
}

fn map_io(err: std::io::Error, path: &str, dir: bool) -> ApiError {
    if err.raw_os_error() == Some(ELOOP_ERRNO) {
        return ApiError::coded(StatusCode::FORBIDDEN, "workspace_symlink_blocked", "Workspace symlinks cannot be opened.");
    }
    match err.kind() {
        std::io::ErrorKind::NotFound => ApiError::coded(StatusCode::NOT_FOUND, if dir { "workspace_directory_not_found" } else { "workspace_file_not_found" }, format!("Not found: {path}")),
        std::io::ErrorKind::PermissionDenied => ApiError::coded(StatusCode::FORBIDDEN, "workspace_permission_denied", format!("Permission denied: {path}")),
        std::io::ErrorKind::AlreadyExists => ApiError::coded(StatusCode::CONFLICT, "workspace_entry_exists", format!("Already exists: {path}")),
        _ => ApiError::coded(StatusCode::INTERNAL_SERVER_ERROR, "workspace_io_error", format!("I/O error: {path}")),
    }
}

fn walk_no_symlinks(root: &Path, rel: &str, check_leaf: bool) -> Result<PathBuf, ApiError> {
    let mut cur = root.to_path_buf();
    let parts: Vec<&str> = if rel.is_empty() { vec![] } else { rel.split('/').collect() };
    let limit = if check_leaf { parts.len() } else { parts.len().saturating_sub(1) };
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        if i < limit {
            let m = fs::symlink_metadata(&cur).map_err(|e| map_io(e, rel, i + 1 < parts.len()))?;
            if m.file_type().is_symlink() { return Err(ApiError::coded(StatusCode::FORBIDDEN, "workspace_symlink_blocked", "Workspace symlinks cannot be opened.")); }
            if i + 1 < parts.len() && !m.is_dir() { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Parent is not a directory.")); }
        }
    }
    Ok(cur)
}

fn walk_abs_no_symlinks(path: &Path) -> Result<(), ApiError> {
    let mut cur = PathBuf::from("/");
    let comps: Vec<_> = path.components().skip(1).collect();
    for (i, c) in comps.iter().enumerate() {
        cur.push(c.as_os_str());
        let m = fs::symlink_metadata(&cur).map_err(|e| map_io(e, &path.to_string_lossy(), i + 1 < comps.len()))?;
        if m.file_type().is_symlink() { return Err(ApiError::coded(StatusCode::FORBIDDEN, "workspace_symlink_blocked", "Workspace symlinks cannot be opened.")); }
        if i + 1 < comps.len() && !m.is_dir() { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_absolute_file_path", "Parent is not a directory.")); }
    }
    Ok(())
}

fn open_nofollow(path: &Path, display: &str) -> Result<File, ApiError> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NOFOLLOW_FLAG | O_NONBLOCK_FLAG);
    opts.open(path).map_err(|e| map_io(e, display, false))
}

#[cfg(unix)]
fn snapshot_digest(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(unix)]
fn hugging_face_snapshot(path: &Path) -> Option<(&str, &str, &str)> {
    let (repo, snapshot) = path.to_str()?.rsplit_once("/snapshots/")?;
    let (kind, id) = repo.rsplit('/').next()?.split_once("--")?;
    let (parent, name) = snapshot.rsplit_once('/')?;
    if !matches!(kind, "models" | "datasets" | "spaces") || id.is_empty() || !snapshot_digest(parent.split('/').next()?) {
        return None;
    }
    Some((repo, parent, name))
}

fn open_for_read(path: &Path, display: &str, absolute: bool) -> Result<(File, bool), ApiError> {
    if !absolute {
        return Ok((open_nofollow(path, display)?, false));
    }
    #[cfg(unix)]
    if let Some((repo, parent, name)) = hugging_face_snapshot(path) {
        use rustix::fs::{openat, readlinkat, Mode, OFlags};
        use rustix::io::Errno;

        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let blocked = || map_io(Errno::LOOP.into(), display, false);
        let directory = |dir: &File, part: &str| {
            openat(dir, part, flags | OFlags::DIRECTORY, Mode::empty()).map(File::from).map_err(|e| {
                // Linux reports ENOTDIR for directory symlinks with O_NOFOLLOW.
                if e == Errno::NOTDIR { blocked() } else { map_io(e.into(), display, true) }
            })
        };
        // Both walks start at the same pinned repository, never at a path supplied by a symlink.
        let mut cache = File::open("/").map_err(|e| map_io(e, display, true))?;
        for part in repo.split('/').skip(1) {
            cache = directory(&cache, part)?;
        }
        let mut dir = directory(&cache, "snapshots")?;
        for part in parent.split('/') {
            dir = directory(&dir, part)?;
        }
        match openat(&dir, name, flags, Mode::empty()) {
            Ok(fd) => return Ok((fd.into(), false)),
            Err(Errno::LOOP) => {}
            Err(e) => return Err(map_io(e.into(), display, false)),
        }
        let link = readlinkat(&dir, name, Vec::new()).map_err(|_| blocked())?;
        let link = link.to_str().map_err(|_| blocked())?;
        let blob = link.rsplit('/').next().unwrap_or_default();
        let up = "../".repeat(1 + parent.split('/').count());
        if !snapshot_digest(blob) || (link != format!("{up}blobs/{blob}") && link != format!("{repo}/blobs/{blob}")) {
            return Err(blocked());
        }
        let blobs = directory(&cache, "blobs")?;
        let fd = openat(&blobs, blob, flags, Mode::empty()).map_err(|e| map_io(e.into(), display, false))?;
        return Ok((fd.into(), true));
    }
    walk_abs_no_symlinks(path)?;
    Ok((open_nofollow(path, display)?, false))
}

fn mtime_ns(m: &Metadata) -> i64 {
    #[cfg(unix)] { m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()) }
    #[cfg(not(unix))] { 0 }
}
fn is_writable(m: &Metadata) -> bool {
    #[cfg(unix)] { (m.permissions().mode() & 0o222) != 0 }
    #[cfg(not(unix))] { !m.permissions().readonly() }
}
fn entry_rev(m: &Metadata) -> String {
    #[cfg(unix)]
    let id = format!("{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}", m.dev(), m.ino(), m.mode(), m.nlink(), m.uid(), m.gid(), m.size(), mtime_ns(m), m.ctime().saturating_mul(1_000_000_000).saturating_add(m.ctime_nsec()));
    #[cfg(not(unix))]
    let id = format!("{}", m.len());
    hex::encode(Sha256::digest(id.as_bytes()))
}
fn content_rev(b: &[u8]) -> String { hex::encode(Sha256::digest(b)) }

fn entry_json(parent: &str, name: &str, m: &Metadata, archived: bool) -> Option<serde_json::Value> {
    let ft = m.file_type();
    let (kind, size, sym) = if ft.is_dir() { ("directory", None, false) }
        else if ft.is_file() { ("file", Some(m.len()), false) }
        else if ft.is_symlink() { ("symlink", None, true) }
        else { return None; };
    let path = if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") };
    Some(serde_json::json!({
        "name": name, "path": path, "kind": kind, "size": size, "mtime_ns": mtime_ns(m),
        "hidden": name.starts_with('.'), "writable": !archived && kind == "file" && is_writable(m),
        "revision": entry_rev(m), "symlink": sym,
    }))
}

fn read_text(mut f: File, display: &str, pfx: &str) -> Result<(String, String, usize, Metadata), ApiError> {
    let m = f.metadata().map_err(|e| map_io(e, display, false))?;
    if m.is_dir() {
        return Err(ApiError::coded(StatusCode::BAD_REQUEST, if pfx == "absolute" { "absolute_path_is_directory" } else { "workspace_not_regular_file" }, format!("{display} is a directory.")));
    }
    if !m.is_file() { return Err(ApiError::coded(StatusCode::BAD_REQUEST, &format!("{pfx}_not_regular_file"), "Not a regular file.")); }
    let limit = max_text_bytes();
    if limit > 0 && m.len() as usize > limit { return Err(ApiError::coded(StatusCode::PAYLOAD_TOO_LARGE, &format!("{pfx}_file_too_large"), "File exceeds text limit.")); }
    let mut bytes = Vec::with_capacity(m.len().min(65536) as usize);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| map_io(e, display, false))?;
        if n == 0 { break; }
        bytes.extend_from_slice(&buf[..n]);
        if limit > 0 && bytes.len() > limit { return Err(ApiError::coded(StatusCode::PAYLOAD_TOO_LARGE, &format!("{pfx}_file_too_large"), "File exceeds text limit.")); }
    }
    if bytes.contains(&0) { return Err(ApiError::coded(StatusCode::UNSUPPORTED_MEDIA_TYPE, &format!("{pfx}_binary_file"), "Binary file cannot open in text editor.")); }
    let content = String::from_utf8(bytes).map_err(|_| ApiError::coded(StatusCode::UNSUPPORTED_MEDIA_TYPE, &format!("{pfx}_encoding_unsupported"), "File is not UTF-8."))?;
    let rev = content_rev(content.as_bytes());
    let len = content.len();
    Ok((content, rev, len, m))
}

fn atomic_write(target: &Path, display: &str, content: &str, expected: &str) -> Result<(String, usize, Metadata), ApiError> {
    if !is_hex64(expected) { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_revision", "Valid 64-hex revision required.")); }
    let data = content.as_bytes();
    if data.contains(&0) { return Err(ApiError::coded(StatusCode::UNSUPPORTED_MEDIA_TYPE, "workspace_binary_file", "Content cannot contain NUL.")); }
    let limit = max_text_bytes();
    if limit > 0 && data.len() > limit { return Err(ApiError::coded(StatusCode::PAYLOAD_TOO_LARGE, "workspace_file_too_large", "Content exceeds text limit.")); }
    let _g = write_locks()[lock_idx(target)].lock();
    let mut cur = open_nofollow(target, display)?;
    let cm = cur.metadata().map_err(|e| map_io(e, display, false))?;
    if !cm.is_file() { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "workspace_not_regular_file", "Not a regular file.")); }
    #[cfg(unix)]
    if cm.nlink() > 1 { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_hard_link_blocked", "File has multiple hard links.")); }
    if !is_writable(&cm) { return Err(ApiError::coded(StatusCode::FORBIDDEN, "workspace_permission_denied", format!("Read-only file: {display}"))); }
    let mut existing = Vec::new();
    cur.read_to_end(&mut existing).map_err(|e| map_io(e, display, false))?;
    let actual = content_rev(&existing);
    if !ct_eq(actual.as_bytes(), expected.to_ascii_lowercase().as_bytes()) {
        return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_file_conflict", format!("{display} changed on disk.")));
    }
    drop(cur);
    let parent = target.parent().ok_or_else(|| ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Missing parent."))?;
    let tmp = parent.join(format!(".agentsdock-{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(cm.permissions().mode() & 0o7777).custom_flags(O_NOFOLLOW_FLAG);
    let mut tf = opts.open(&tmp).map_err(|e| map_io(e, display, false))?;
    let res = (|| -> Result<Metadata, ApiError> {
        tf.write_all(data).map_err(|e| map_io(e, display, false))?;
        #[cfg(unix)]
        let _ = tf.set_permissions(fs::Permissions::from_mode(cm.permissions().mode() & 0o7777));
        tf.sync_all().map_err(|e| map_io(e, display, false))?;
        drop(tf);
        let mut chk = open_nofollow(target, display)?;
        let mut lb = Vec::new();
        chk.read_to_end(&mut lb).map_err(|e| map_io(e, display, false))?;
        if !ct_eq(content_rev(&lb).as_bytes(), actual.as_bytes()) {
            return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_file_conflict", "File changed while saving."));
        }
        drop(chk);
        fs::rename(&tmp, target).map_err(|e| map_io(e, display, false))?;
        fs::symlink_metadata(target).map_err(|e| map_io(e, display, false))
    })();
    if res.is_err() { let _ = fs::remove_file(&tmp); }
    Ok((content_rev(data), data.len(), res?))
}

fn rfc5987(name: &str) -> String {
    name.bytes().map(|b| if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

async fn stream_file_resp(method: &Method, headers: &HeaderMap, f: File, m: &Metadata, mt: &str, disp: String) -> Result<Response, ApiError> {
    let size = m.len();
    let rev = entry_rev(m);
    let etag = format!("\"{rev}\"");
    #[cfg(unix)]
    let expected_inode = Some((m.dev(), m.ino()));
    #[cfg(not(unix))]
    let expected_inode = None;
    let mut extra_headers = Vec::new();
    if let Ok(hv) = HeaderValue::from_str(&rev) {
        extra_headers.push((header::HeaderName::from_static("x-agentsdock-revision"), hv));
    }
    let resp = serve_open_range_file(
        tokio::fs::File::from_std(f),
        headers,
        RangeStreamOptions {
            content_type: mt.to_string(),
            etag: Some(etag),
            content_disposition: Some(disp),
            cache_control: Some("no-store".into()),
            extra_headers,
            is_head: *method == Method::HEAD,
            chunk_size: DEFAULT_RANGE_CHUNK_BYTES,
            expected_inode,
        },
    )
    .await;
    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        return Err(ApiError {
            status: StatusCode::RANGE_NOT_SATISFIABLE,
            detail: serde_json::json!({ "code": "workspace_preview_range_unsatisfiable", "message": "Range not satisfiable." }),
            headers: vec![
                (header::ACCEPT_RANGES, "bytes".into()), (header::CONTENT_RANGE, format!("bytes */{size}")),
                (header::CACHE_CONTROL, "no-store".into()), (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            ],
        });
    }
    Ok(resp)
}

// --- Handlers ---

async fn get_workspace_info(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>) -> Result<Json<serde_json::Value>, ApiError> {
    let (archived, root) = session_ws_root(&store, &id, false)?;
    let name = root.file_name().and_then(|s| s.to_str()).unwrap_or("/").to_string();
    let mut media: Vec<&str> = PREVIEW_TYPES.iter().map(|(_, m)| *m).collect();
    media.sort_unstable();
    media.dedup();
    Ok(Json(serde_json::json!({
        "root": root.to_string_lossy(), "name": name, "read_only": archived, "capability_version": 6,
        "max_text_file_bytes": max_text_bytes(), "max_preview_bytes": MAX_PREVIEW_BYTES,
        "max_preview_file_bytes": MAX_PREVIEW_BYTES, "preview_media_types": media, "absolute_file_transfers": true,
    })))
}

#[derive(Deserialize)]
struct EntriesQ { #[serde(default)] path: String, #[serde(default)] offset: usize, #[serde(default = "d500")] limit: usize, #[serde(default = "dtrue")] include_hidden: bool }
fn d500() -> usize { 500 }
fn dtrue() -> bool { true }

async fn get_workspace_entries(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Query(q): Query<EntriesQ>) -> Result<Json<serde_json::Value>, ApiError> {
    let (archived, root) = session_ws_root(&store, &id, false)?;
    let rel = normalize_rel(&q.path, true)?;
    let limit = q.limit.clamp(1, 1000);
    let dir = walk_no_symlinks(&root, &rel, true)?;
    if !fs::symlink_metadata(&dir).map_err(|e| map_io(e, &rel, true))?.is_dir() {
        return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_path", "Not a directory."));
    }
    let mut recs = Vec::new();
    for e in fs::read_dir(&dir).map_err(|e| map_io(e, &rel, true))?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !q.include_hidden && name.starts_with('.') { continue; }
        if let Ok(m) = fs::symlink_metadata(e.path()) { if let Some(r) = entry_json(&rel, &name, &m, archived) { recs.push(r); } }
    }
    recs.sort_by(|a, b| {
        let (an, bn) = (a["name"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
        (a["kind"] != "directory", an.to_lowercase(), an).cmp(&(b["kind"] != "directory", bn.to_lowercase(), bn))
    });
    let total = recs.len();
    let page: Vec<_> = recs.into_iter().skip(q.offset).take(limit).collect();
    Ok(Json(serde_json::json!({
        "root": root.to_string_lossy(), "path": rel, "has_more": q.offset + page.len() < total,
        "entries": page, "total": total, "offset": q.offset, "limit": limit,
    })))
}

#[derive(Deserialize)]
struct PathQ { path: String }
#[derive(Deserialize)]
struct WriteBody { path: String, content: String, expected_revision: String }

async fn read_file_inner(store: Arc<ServerStore>, id: String, path: String, abs: bool) -> Result<Json<serde_json::Value>, ApiError> {
    let (archived, root_str, target, disp) = if abs {
        let s = store.get_session(&id).ok().flatten().ok_or_else(|| ApiError::coded(StatusCode::NOT_FOUND, "session_not_found", "Chat not found."))?;
        let (t, d) = normalize_abs(&path)?;
        (s.archived, "/".to_string(), t, d)
    } else {
        let (a, root) = session_ws_root(&store, &id, false)?;
        let rel = normalize_rel(&path, false)?;
        let t = walk_no_symlinks(&root, &rel, true)?;
        (a, root.to_string_lossy().to_string(), t, rel)
    };
    let (file, snapshot_link) = open_for_read(&target, &disp, abs)?;
    let (content, rev, size, m) = read_text(file, &disp, if abs { "absolute" } else { "workspace" })?;
    let name = target.file_name().and_then(|s| s.to_str()).unwrap_or(&disp);
    #[cfg(unix)]
    let single_link = !abs || m.nlink() == 1;
    #[cfg(not(unix))]
    let single_link = true;
    let mut out = serde_json::json!({
        "root": root_str, "path": disp, "name": name, "content": content, "revision": rev,
        "size": size, "mtime_ns": mtime_ns(&m), "writable": !archived && !snapshot_link && is_writable(&m) && single_link,
    });
    if abs { out["scope"] = serde_json::json!("absolute"); }
    Ok(Json(out))
}

async fn write_file_inner(store: Arc<ServerStore>, id: String, body: WriteBody, abs: bool) -> Result<Json<serde_json::Value>, ApiError> {
    let (root_str, target, disp) = if abs {
        let s = store.get_session(&id).ok().flatten().ok_or_else(|| ApiError::coded(StatusCode::NOT_FOUND, "session_not_found", "Chat not found."))?;
        if s.archived { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_read_only", "Archived chats cannot edit files.")); }
        let (t, d) = normalize_abs(&body.path)?;
        walk_abs_no_symlinks(&t)?;
        ("/".to_string(), t, d)
    } else {
        let (_, root) = session_ws_root(&store, &id, true)?;
        let rel = normalize_rel(&body.path, false)?;
        (root.to_string_lossy().to_string(), walk_no_symlinks(&root, &rel, true)?, rel)
    };
    let (rev, size, m) = atomic_write(&target, &disp, &body.content, &body.expected_revision)?;
    let name = target.file_name().and_then(|s| s.to_str()).unwrap_or(&disp);
    let mut out = serde_json::json!({
        "root": root_str, "path": disp, "name": name, "content": body.content, "revision": rev,
        "size": size, "mtime_ns": mtime_ns(&m), "writable": is_writable(&m),
    });
    if abs { out["scope"] = serde_json::json!("absolute"); }
    Ok(Json(out))
}

async fn stream_inner(store: Arc<ServerStore>, method: Method, headers: HeaderMap, id: String, q: PathQ, abs: bool, dl: bool) -> Result<Response, ApiError> {
    let (target, disp) = if abs {
        let _ = store.get_session(&id).ok().flatten().ok_or_else(|| ApiError::coded(StatusCode::NOT_FOUND, "session_not_found", "Chat not found."))?;
        normalize_abs(&q.path)?
    } else {
        let (_, root) = session_ws_root(&store, &id, false)?;
        let rel = normalize_rel(&q.path, false)?;
        (walk_no_symlinks(&root, &rel, true)?, rel)
    };
    let (f, _) = open_for_read(&target, &disp, abs)?;
    let m = f.metadata().map_err(|e| map_io(e, &disp, false))?;
    if !m.is_file() { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "workspace_not_regular_file", "Not a regular file.")); }
    if dl {
        let fname = target.file_name().and_then(|s| s.to_str()).unwrap_or("download");
        stream_file_resp(&method, &headers, f, &m, "application/octet-stream", format!("attachment; filename*=UTF-8''{}", rfc5987(fname))).await
    } else {
        if m.len() as usize > MAX_PREVIEW_BYTES { return Err(ApiError::coded(StatusCode::PAYLOAD_TOO_LARGE, "workspace_preview_too_large", "Preview size limit exceeded.")); }
        let ext = Path::new(&disp).extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        let mt = PREVIEW_TYPES.iter().find(|(e, _)| *e == ext).map(|(_, v)| *v)
            .ok_or_else(|| ApiError::coded(StatusCode::UNSUPPORTED_MEDIA_TYPE, "workspace_preview_unsupported", "Unsupported preview type."))?;
        stream_file_resp(&method, &headers, f, &m, mt, "inline".into()).await
    }
}

async fn get_workspace_file(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> {
    let Json(val) = read_file_inner(s, id, q.path, false).await?;
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    let raw = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
    Ok(tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), "application/json", raw, Vec::new()))
        .await
        .unwrap_or_else(|_| Json(val).into_response()))
}
async fn get_abs_file(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> {
    let Json(val) = read_file_inner(s, id, q.path, true).await?;
    let ae = headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    let raw = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
    Ok(tokio::task::spawn_blocking(move || crate::auth_middleware::gzip_buffered_response(ae.as_deref(), "application/json", raw, Vec::new()))
        .await
        .unwrap_or_else(|_| Json(val).into_response()))
}
async fn put_workspace_file(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Json(b): Json<WriteBody>) -> Result<Json<serde_json::Value>, ApiError> { write_file_inner(s, id, b, false).await }
async fn put_abs_file(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Json(b): Json<WriteBody>) -> Result<Json<serde_json::Value>, ApiError> { write_file_inner(s, id, b, true).await }
async fn preview_ws(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, m: Method, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> { stream_inner(s, m, h, id, q, false, false).await }
async fn download_ws(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, m: Method, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> { stream_inner(s, m, h, id, q, false, true).await }
async fn preview_abs(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, m: Method, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> { stream_inner(s, m, h, id, q, true, false).await }
async fn download_abs(_auth: PlainHttpAuth, State(s): State<Arc<ServerStore>>, m: Method, h: HeaderMap, AxumPath(id): AxumPath<String>, Query(q): Query<PathQ>) -> Result<Response, ApiError> { stream_inner(s, m, h, id, q, true, true).await }

#[derive(Deserialize)]
struct CreateBody { path: String, kind: String }

async fn create_entry(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Json(body): Json<CreateBody>) -> Result<Json<serde_json::Value>, ApiError> {
    let (_, root) = session_ws_root(&store, &id, true)?;
    let rel = normalize_rel(&body.path, false)?;
    if body.kind != "file" && body.kind != "directory" { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_entry_kind", "Kind must be file or directory.")); }
    let target = walk_no_symlinks(&root, &rel, false)?;
    let _g = write_locks()[lock_idx(&target)].lock();
    if fs::symlink_metadata(&target).is_ok() { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_entry_exists", format!("Already exists: {rel}"))); }
    if body.kind == "file" {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)] opts.custom_flags(O_NOFOLLOW_FLAG);
        let f = opts.open(&target).map_err(|e| map_io(e, &rel, false))?;
        let _ = f.sync_all();
    } else {
        fs::create_dir(&target).map_err(|e| map_io(e, &rel, true))?;
    }
    let m = fs::symlink_metadata(&target).map_err(|e| map_io(e, &rel, body.kind == "directory"))?;
    let (parent, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
    let entry = entry_json(parent, name, &m, false).ok_or_else(|| ApiError::coded(StatusCode::BAD_REQUEST, "workspace_entry_type_unsupported", "Unsupported type."))?;
    let mut out = serde_json::json!({ "root": root.to_string_lossy(), "entry": entry });
    if body.kind == "file" {
        out["file"] = serde_json::json!({ "root": root.to_string_lossy(), "path": rel, "name": name, "content": "", "revision": content_rev(b""), "size": 0, "mtime_ns": mtime_ns(&m), "writable": is_writable(&m) });
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
struct RenameBody { path: String, #[serde(default)] new_name: Option<String>, #[serde(default)] new_path: Option<String>, expected_revision: String }

async fn rename_entry(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Json(b): Json<RenameBody>) -> Result<Json<serde_json::Value>, ApiError> {
    let (_, root) = session_ws_root(&store, &id, true)?;
    let src_rel = normalize_rel(&b.path, false)?;
    let dst_rel = if let Some(np) = b.new_path.as_deref().filter(|s| !s.is_empty()) {
        normalize_rel(np, false)?
    } else if let Some(nn) = b.new_name.as_deref() {
        if nn.is_empty() || nn == "." || nn == ".." || nn.contains('/') || nn.contains('\0') {
            return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_name", "Single entry name required."));
        }
        let parent = src_rel.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if parent.is_empty() { nn.to_string() } else { format!("{parent}/{nn}") }
    } else { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_name", "new_name or new_path required.")); };
    if dst_rel == src_rel { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "workspace_entry_unchanged", "Path unchanged.")); }
    let (src, dst) = (walk_no_symlinks(&root, &src_rel, false)?, walk_no_symlinks(&root, &dst_rel, false)?);
    let (i1, i2) = (lock_idx(&src), lock_idx(&dst));
    let _g1 = write_locks()[i1.min(i2)].lock();
    let _g2 = if i1 != i2 { Some(write_locks()[i1.max(i2)].lock()) } else { None };
    let sm = fs::symlink_metadata(&src).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { ApiError::coded(StatusCode::NOT_FOUND, "workspace_entry_not_found", "Entry not found.") } else { map_io(e, &src_rel, false) })?;
    if !is_hex64(&b.expected_revision) { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_entry_revision", "Valid revision required.")); }
    if !ct_eq(entry_rev(&sm).as_bytes(), b.expected_revision.to_ascii_lowercase().as_bytes()) {
        return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_entry_conflict", "Entry changed on disk."));
    }
    if fs::symlink_metadata(&dst).is_ok() { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_entry_exists", "Destination exists.")); }
    fs::rename(&src, &dst).map_err(|e| map_io(e, &src_rel, false))?;
    let um = fs::symlink_metadata(&dst).map_err(|e| map_io(e, &dst_rel, false))?;
    let (parent, name) = dst_rel.rsplit_once('/').unwrap_or(("", &dst_rel));
    Ok(Json(serde_json::json!({ "root": root.to_string_lossy(), "previous_path": src_rel, "entry": entry_json(parent, name, &um, false).unwrap_or_default() })))
}

#[derive(Deserialize)]
struct DeleteQ { path: String, #[serde(default)] expected_revision: Option<String>, #[serde(default)] recursive: bool }

fn rm_recursive_safe(dir: &Path, root_dev: u64, rel: &str) -> Result<(), ApiError> {
    for e in fs::read_dir(dir).map_err(|e| map_io(e, rel, true))?.flatten() {
        let p = e.path();
        let m = fs::symlink_metadata(&p).map_err(|e| map_io(e, rel, false))?;
        #[cfg(unix)]
        if m.dev() != root_dev { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_cross_device_delete", "Cross-device delete blocked.")); }
        if m.file_type().is_dir() { rm_recursive_safe(&p, root_dev, rel)?; fs::remove_dir(&p).map_err(|e| map_io(e, rel, true))?; }
        else { fs::remove_file(&p).map_err(|e| map_io(e, rel, false))?; }
    }
    Ok(())
}

async fn delete_entry(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Query(q): Query<DeleteQ>) -> Result<Json<serde_json::Value>, ApiError> {
    let (_, root) = session_ws_root(&store, &id, true)?;
    let rel = normalize_rel(&q.path, false)?;
    let target = walk_no_symlinks(&root, &rel, false)?;
    let _g = write_locks()[lock_idx(&target)].lock();
    let m = fs::symlink_metadata(&target).map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { ApiError::coded(StatusCode::NOT_FOUND, "workspace_entry_not_found", "Entry not found.") } else { map_io(e, &rel, false) })?;
    if let Some(exp) = q.expected_revision.as_deref() {
        if !is_hex64(exp) { return Err(ApiError::coded(StatusCode::BAD_REQUEST, "invalid_workspace_entry_revision", "Valid revision required.")); }
        if !ct_eq(entry_rev(&m).as_bytes(), exp.to_ascii_lowercase().as_bytes()) { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_entry_conflict", "Entry changed on disk.")); }
    }
    #[cfg(unix)] let root_dev = fs::symlink_metadata(&root).map(|rm| rm.dev()).unwrap_or(0);
    #[cfg(not(unix))] let root_dev = 0u64;
    #[cfg(unix)] if m.dev() != root_dev { return Err(ApiError::coded(StatusCode::CONFLICT, "workspace_cross_device_delete", "Cross-device delete blocked.")); }
    let kind = if m.file_type().is_dir() {
        if q.recursive { rm_recursive_safe(&target, root_dev, &rel)?; }
        fs::remove_dir(&target).map_err(|e| if e.kind() == std::io::ErrorKind::DirectoryNotEmpty { ApiError::coded(StatusCode::CONFLICT, "workspace_directory_not_empty", "Directory not empty.") } else { map_io(e, &rel, true) })?;
        "directory"
    } else {
        fs::remove_file(&target).map_err(|e| map_io(e, &rel, false))?;
        if m.file_type().is_symlink() { "symlink" } else { "file" }
    };
    Ok(Json(serde_json::json!({ "root": root.to_string_lossy(), "path": rel, "kind": kind, "removed": true })))
}

#[derive(Deserialize)]
struct SearchQ { #[serde(default)] q: String, #[serde(default = "d100")] limit: usize, #[serde(default)] content: bool }
fn d100() -> usize { 100 }

async fn search_workspace(_auth: PlainHttpAuth, State(store): State<Arc<ServerStore>>, AxumPath(id): AxumPath<String>, Query(q): Query<SearchQ>) -> Result<Json<serde_json::Value>, ApiError> {
    let (archived, root) = session_ws_root(&store, &id, false)?;
    let limit = q.limit.clamp(1, 200);
    let clean = q.q.trim().to_lowercase();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut queue = VecDeque::from([String::new()]);
    let (mut name_hits, mut content_hits, mut scanned, mut c_scanned, mut truncated) = (Vec::new(), Vec::new(), 0usize, 0usize, false);
    while let Some(dir_rel) = queue.pop_front() {
        if Instant::now() >= deadline { truncated = true; break; }
        let Ok(rd) = fs::read_dir(if dir_rel.is_empty() { root.clone() } else { root.join(&dir_rel) }) else { continue };
        let mut items: Vec<_> = rd.flatten().collect();
        items.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());
        for item in items {
            let name = item.file_name().to_string_lossy().to_string();
            let Ok(m) = fs::symlink_metadata(item.path()) else { continue };
            scanned += 1;
            if scanned > MAX_SEARCH_SCAN || (scanned % 128 == 0 && Instant::now() >= deadline) { truncated = true; queue.clear(); break; }
            let rel = if dir_rel.is_empty() { name.clone() } else { format!("{dir_rel}/{name}") };
            if m.file_type().is_dir() { if !IGNORED_DIRS.contains(&name.as_str()) { queue.push_back(rel); } continue; }
            if !m.file_type().is_file() { continue; }
            let (lr, ln) = (rel.to_lowercase(), name.to_lowercase());
            if clean.is_empty() || lr.contains(&clean) {
                let sc = if clean.is_empty() || ln == clean { 0 } else if ln.starts_with(&clean) { 1 } else if lr.contains(&format!("/{clean}")) { 2 } else if ln.contains(&clean) { 3 } else { 4 };
                if let Some(rec) = entry_json(&dir_rel, &name, &m, archived) { name_hits.push((sc, rel, rec)); }
            } else if (q.content || name_hits.len() < limit) && c_scanned < MAX_CONTENT_SCAN_FILES && m.len() <= MAX_CONTENT_FILE_BYTES {
                c_scanned += 1;
                if let Ok(mut f) = open_nofollow(&item.path(), &rel) {
                    let mut buf = Vec::new();
                    if f.read_to_end(&mut buf).is_ok() && !buf.contains(&0) {
                        if let Ok(t) = std::str::from_utf8(&buf) {
                            if let Some((i, line)) = t.lines().enumerate().find(|(_, l)| l.to_lowercase().contains(&clean)) {
                                if let Some(mut rec) = entry_json(&dir_rel, &name, &m, archived) {
                                    rec["match_type"] = serde_json::json!("content");
                                    rec["line"] = serde_json::json!(i + 1);
                                    rec["snippet"] = serde_json::json!(line.chars().take(200).collect::<String>());
                                    content_hits.push(rec);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    name_hits.sort_by(|a, b| (a.0, a.1.len(), &a.1).cmp(&(b.0, b.1.len(), &b.1)));
    let mut entries: Vec<_> = name_hits.into_iter().map(|(_, _, v)| v).collect();
    entries.extend(content_hits);
    let over = entries.len() > limit;
    entries.truncate(limit);
    Ok(Json(serde_json::json!({ "root": root.to_string_lossy(), "query": q.q, "entries": entries, "scanned": scanned.min(MAX_SEARCH_SCAN), "truncated": truncated || over, "limit": limit })))
}

#[derive(Deserialize)]
struct CompleteWdQ { #[serde(default)] path: String, #[serde(default)] prefix: String, #[serde(default = "d24")] limit: usize }
fn d24() -> usize { 24 }

async fn complete_working_directory(_auth: PlainHttpAuth, Query(q): Query<CompleteWdQ>) -> Result<Json<serde_json::Value>, ApiError> {
    let raw = if !q.path.trim().is_empty() { q.path.trim() } else { q.prefix.trim() };
    if raw.contains('\0') || raw.len() > MAX_PATH_CHARS { return Err(ApiError::plain(StatusCode::BAD_REQUEST, "invalid working directory path")); }
    let limit = q.limit.clamp(1, 50);
    let def_cwd = std::env::var("AGENTSDOCK_AGENT_CWD").ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    let expanded = if raw.is_empty() { def_cwd.clone() } else { let p = expand_tilde(raw); if p.is_absolute() { p } else { def_cwd.join(p) } };
    let exact = expanded.is_dir();
    let (scan_dir, prefix) = if exact { (expanded.clone(), String::new()) } else {
        (expanded.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")), expanded.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string())
    };
    let (mut suggestions, mut truncated, mut scan_error) = (Vec::new(), false, None);
    match fs::read_dir(&scan_dir) {
        Ok(rd) => {
            let mut cands = Vec::new();
            for (scanned, e) in rd.enumerate() {
                if scanned >= 5000 { truncated = true; break; }
                let Ok(e) = e else { continue };
                let name = e.file_name().to_string_lossy().to_string();
                if !prefix.starts_with('.') && name.starts_with('.') { continue; }
                if !prefix.is_empty() && !name.to_lowercase().starts_with(&prefix.to_lowercase()) { continue; }
                let p = e.path();
                if !p.is_dir() { continue; }
                let sym = fs::symlink_metadata(&p).map(|m| m.file_type().is_symlink()).unwrap_or(false);
                cands.push((name, sym));
            }
            cands.sort_by(|a, b| (a.0.to_lowercase(), &a.0).cmp(&(b.0.to_lowercase(), &b.0)));
            if cands.len() > limit { truncated = true; }
            for (name, sym) in cands.into_iter().take(limit) {
                let mut completed = scan_dir.join(&name).to_string_lossy().to_string();
                if !completed.ends_with('/') { completed.push('/'); }
                suggestions.push(serde_json::json!({ "name": name, "path": completed, "symlink": sym }));
            }
        }
        Err(e) => scan_error = Some(match e.kind() {
            std::io::ErrorKind::NotFound => "Parent directory not found.",
            std::io::ErrorKind::PermissionDenied => "Permission denied while reading this directory.",
            _ => "This directory could not be read.",
        }),
    }
    Ok(Json(serde_json::json!({
        "input": raw, "resolved_path": expanded.to_string_lossy(), "exists": exact,
        "base_path": scan_dir.to_string_lossy(), "suggestions": suggestions, "truncated": truncated, "message": scan_error,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn hugging_face_snapshot_is_read_only_and_bound_to_its_own_blobs() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let repo = root.join("models--demo--example");
        let snap = repo.join("snapshots").join("a".repeat(40));
        fs::create_dir_all(snap.join("docs")).unwrap();
        fs::create_dir(repo.join("blobs")).unwrap();
        let source = repo.join("blobs").join("b".repeat(40));
        fs::write(&source, b"model = True\n").unwrap();
        let model = snap.join("model.py");
        symlink(format!("../../blobs/{}", "b".repeat(40)), &model).unwrap();
        let image = snap.join("docs/diagram.png");
        fs::write(repo.join("blobs").join("c".repeat(64)), b"\x89PNG\r\n\x1a\n").unwrap();
        symlink(format!("../../../blobs/{}", "c".repeat(64)), &image).unwrap();

        let store = Arc::new(ServerStore::open(root.join("db.sqlite3").to_str().unwrap(), "test".into(), "test-token".into()).unwrap());
        let session = store.create_session(None, "Snapshot".into(), agentsdock_proto::Backend::Cursor, None, Some(snap.to_string_lossy().into()), None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api/sessions/{}/workspace", listener.local_addr().unwrap(), session.id);
        tokio::spawn(async move { let _ = axum::serve(listener, router(store)).await; });
        let client = reqwest::Client::new();
        let get = |route: &str, path: &Path| client.get(format!("{base}/{route}"))
            .header("X-AgentsDock-Token", "test-token").query(&[("path", path)]);
        let response = get("absolute-file", &model).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let opened = response.json::<serde_json::Value>().await.unwrap();
        assert_eq!(opened["path"], model.to_str().unwrap());
        assert_eq!(opened["name"], "model.py");
        assert_eq!(opened["content"], "model = True\n");
        assert_eq!(opened["revision"], content_rev(b"model = True\n"));
        assert_eq!(opened["writable"], false);
        let write = client.put(format!("{base}/absolute-file")).header("X-AgentsDock-Token", "test-token")
            .json(&serde_json::json!({"path": model, "content": "change", "expected_revision": opened["revision"]}))
            .send().await.unwrap();
        assert_eq!(write.status(), 403);
        assert!(model.is_symlink());
        assert_eq!(fs::read(&source).unwrap(), b"model = True\n");
        assert_eq!(get("file", Path::new("model.py")).send().await.unwrap().status(), 403);
        let preview = get("absolute-preview", &image).header("Range", "bytes=1-3").send().await.unwrap();
        assert_eq!(preview.status(), 206);
        assert_eq!(preview.headers()["content-type"], "image/png");
        assert_eq!(preview.bytes().await.unwrap().as_ref(), b"PNG");
        let download = get("absolute-download", &model).send().await.unwrap();
        assert!(download.headers()["content-disposition"].to_str().unwrap().contains("model.py"));
        assert_eq!(download.bytes().await.unwrap().as_ref(), b"model = True\n");

        let other = root.join("models--other/blobs").join("d".repeat(40));
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "other").unwrap();
        symlink(&other, repo.join("blobs").join("d".repeat(40))).unwrap();
        for (name, target) in [
            ("cross.py", other.clone()),
            ("indirect.py", PathBuf::from("../../blobs").join("d".repeat(40))),
            ("extra.py", PathBuf::from("../../blobs/../blobs").join("b".repeat(40))),
            ("nonhash.py", PathBuf::from("../../blobs/notes")),
        ] {
            symlink(target, snap.join(name)).unwrap();
            assert_eq!(get("absolute-file", &snap.join(name)).send().await.unwrap().status(), 403, "{name}");
        }
        symlink(format!("../../blobs/{}", "e".repeat(40)), snap.join("missing.py")).unwrap();
        assert_eq!(get("absolute-file", &snap.join("missing.py")).send().await.unwrap().status(), 404);
        fs::rename(repo.join("blobs"), repo.join("old-blobs")).unwrap();
        symlink(other.parent().unwrap(), repo.join("blobs")).unwrap();
        assert_eq!(get("absolute-file", &snap.join("indirect.py")).send().await.unwrap().status(), 403);
    }

    #[tokio::test]
    async fn workspace_crud_conflict_permission_symlink_range_and_completion() {
        let state = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(state.path().join("db.sqlite3").to_str().unwrap(), "test".into(), "secret-tok".into()).unwrap());
        let sess = store.create_session(None, "WS".into(), agentsdock_proto::Backend::Claude, None, Some(ws.path().to_string_lossy().into()), None, None).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store);
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, cli, auth) = (format!("http://{addr}"), reqwest::Client::new(), ("X-AgentsDock-Token", "secret-tok"));
        let sid = &sess.id;

        // Unauthorized rejected by compile-time PlainHttpAuth extractor
        let unauth = cli.get(format!("{base}/api/sessions/{sid}/workspace")).send().await.unwrap();
        assert_eq!(unauth.status(), 401);
        assert_eq!(unauth.json::<serde_json::Value>().await.unwrap()["detail"], "unauthorized");

        assert_eq!(cli.get(format!("{base}/api/sessions/nope/workspace")).header(auth.0, auth.1).send().await.unwrap().status(), 404);
        let info: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(info["capability_version"], 6);
        assert_eq!(info["absolute_file_transfers"], true);

        // Create dir + file, write + conflict 409 + read-only 403
        assert_eq!(cli.post(format!("{base}/api/sessions/{sid}/workspace/entry")).header(auth.0, auth.1).json(&serde_json::json!({"path": "sub", "kind": "directory"})).send().await.unwrap().status(), 200);
        let cf: serde_json::Value = cli.post(format!("{base}/api/sessions/{sid}/workspace/entry")).header(auth.0, auth.1).json(&serde_json::json!({"path": "sub/hello.txt", "kind": "file"})).send().await.unwrap().json().await.unwrap();
        let rev0 = cf["file"]["revision"].as_str().unwrap().to_string();
        let p1: serde_json::Value = cli.put(format!("{base}/api/sessions/{sid}/workspace/file")).header(auth.0, auth.1).json(&serde_json::json!({"path": "sub/hello.txt", "content": "needle_content_42", "expected_revision": rev0})).send().await.unwrap().json().await.unwrap();
        let rev1 = p1["revision"].as_str().unwrap().to_string();
        let c409 = cli.put(format!("{base}/api/sessions/{sid}/workspace/file")).header(auth.0, auth.1).json(&serde_json::json!({"path": "sub/hello.txt", "content": "stale", "expected_revision": rev0})).send().await.unwrap();
        assert_eq!(c409.status(), 409);
        assert_eq!(c409.json::<serde_json::Value>().await.unwrap()["detail"]["code"], "workspace_file_conflict");

        #[cfg(unix)]
        {
            fs::write(ws.path().join("ro.txt"), "fixed").unwrap();
            fs::set_permissions(ws.path().join("ro.txt"), fs::Permissions::from_mode(0o444)).unwrap();
            let ro_rev = content_rev(b"fixed");
            let r403 = cli.put(format!("{base}/api/sessions/{sid}/workspace/file")).header(auth.0, auth.1).json(&serde_json::json!({"path": "ro.txt", "content": "x", "expected_revision": ro_rev})).send().await.unwrap();
            assert_eq!(r403.status(), 403);
            assert_eq!(r403.json::<serde_json::Value>().await.unwrap()["detail"]["code"], "workspace_permission_denied");
            std::os::unix::fs::symlink("/etc/hosts", ws.path().join("escape")).unwrap();
            assert_eq!(cli.get(format!("{base}/api/sessions/{sid}/workspace/file?path=escape")).header(auth.0, auth.1).send().await.unwrap().status(), 403);
        }

        let srch: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/search?q=needle_content_42&content=true")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(srch["entries"][0]["path"], "sub/hello.txt");

        // Preview Range 206 + HEAD + Download + Absolute file/preview/download
        fs::write(ws.path().join("img.png"), b"0123456789abcdef").unwrap();
        let pr = cli.get(format!("{base}/api/sessions/{sid}/workspace/preview?path=img.png")).header(auth.0, auth.1).header("Range", "bytes=2-5").send().await.unwrap();
        assert_eq!(pr.status(), 206);
        assert_eq!(pr.headers().get("content-range").unwrap(), "bytes 2-5/16");
        assert_eq!(pr.headers().get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(pr.bytes().await.unwrap().as_ref(), b"2345");
        // Query ?token= works on preview and unsatisfiable range returns workspace_preview_range_unsatisfiable
        let pr_q = cli.get(format!("{base}/api/sessions/{sid}/workspace/preview?path=img.png&token=secret-tok")).send().await.unwrap();
        assert_eq!(pr_q.status(), 200);
        let r416 = cli.get(format!("{base}/api/sessions/{sid}/workspace/preview?path=img.png")).header(auth.0, auth.1).header("Range", "bytes=999-1000").send().await.unwrap();
        assert_eq!(r416.status(), 416);
        assert_eq!(r416.headers().get("content-range").unwrap(), "bytes */16");
        assert_eq!(r416.json::<serde_json::Value>().await.unwrap()["detail"]["code"], "workspace_preview_range_unsatisfiable");
        assert_eq!(cli.head(format!("{base}/api/sessions/{sid}/workspace/preview?path=img.png")).header(auth.0, auth.1).send().await.unwrap().status(), 200);
        let dl = cli.get(format!("{base}/api/sessions/{sid}/workspace/download?path=img.png")).header(auth.0, auth.1).send().await.unwrap();
        assert!(dl.headers().get("content-disposition").unwrap().to_str().unwrap().contains("filename*=UTF-8''img.png"));

        let abs_p = fs::canonicalize(ws.path().join("sub/hello.txt")).unwrap();
        let af: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/absolute-file")).query(&[("path", abs_p.to_str().unwrap())]).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(af["scope"], "absolute");
        assert_eq!(af["revision"], rev1);

        // Rename, delete, working-dir completion
        let ents: serde_json::Value = cli.get(format!("{base}/api/sessions/{sid}/workspace/entries?path=sub")).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let erev = ents["entries"][0]["revision"].as_str().unwrap().to_string();
        let ren: serde_json::Value = cli.patch(format!("{base}/api/sessions/{sid}/workspace/entry")).header(auth.0, auth.1).json(&serde_json::json!({"path": "sub/hello.txt", "new_name": "renamed.txt", "expected_revision": erev})).send().await.unwrap().json().await.unwrap();
        let rrev = ren["entry"]["revision"].as_str().unwrap().to_string();
        assert_eq!(cli.delete(format!("{base}/api/sessions/{sid}/workspace/entry?path=sub/renamed.txt&expected_revision={rrev}")).header(auth.0, auth.1).send().await.unwrap().status(), 200);
        let wd: serde_json::Value = cli.get(format!("{base}/api/working-directories/complete")).query(&[("prefix", ws.path().to_str().unwrap()), ("limit", "10")]).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(wd["exists"], true);
        assert!(wd["suggestions"].as_array().unwrap().iter().any(|s| s["name"] == "sub"));
    }
}
