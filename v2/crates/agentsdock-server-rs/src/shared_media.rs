//! Signed inode-pinned shared media handles (`video_*`, `shared_file_*`) and bounded
//! `GET`/`HEAD` HTTP 206 Range/If-Range streaming (`E-03`), plus shared HMAC/base64url/origin
//! helpers reused by `chat_shares` and `interactive_shares`.

use crate::auth_middleware::constant_time_eq_str;
use crate::store::ServerStore;
use crate::surfaces_folders::default_state_dir;
use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    routing::get,
    Router,
};
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};
use uuid::Uuid;

pub const GLOBAL_MEDIA_STREAM_CAP: usize = 8;
pub const MEDIA_CHUNK_BYTES: usize = 64 * 1024;
const REAUTH_INTERVAL_SECS: u64 = 1;

// ============================================================================
// Shared Crypto, Base64, Token & Origin Helpers (reused by chat/interactive shares)
// ============================================================================

pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

pub(crate) fn b64_encode_alphabet(data: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(alphabet[((n >> 18) & 63) as usize] as char);
        out.push(alphabet[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[((n >> 6) & 63) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(alphabet[(n & 63) as usize] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn b64_std_encode(data: &[u8]) -> String { b64_encode_alphabet(data, B64_STD, true) }
pub(crate) fn b64url_encode(data: &[u8]) -> String { b64_encode_alphabet(data, B64_URL, false) }

pub(crate) fn b64url_decode(input: &str) -> Option<Vec<u8>> {
    let s = input.trim_end_matches('=');
    if s.is_empty() || s.len() % 4 == 1 { return None; }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let (a, b) = (val(bytes[i])?, val(bytes[i + 1])?);
        out.push((a << 2) | (b >> 4));
        if i + 2 < bytes.len() {
            let c = val(bytes[i + 2])?;
            out.push((b << 4) | (c >> 2));
            if i + 3 < bytes.len() { out.push((c << 6) | val(bytes[i + 3])?); }
        }
        i += 4;
    }
    Some(out)
}

pub(crate) fn random_urlsafe_token_43() -> String {
    let mut raw = [0u8; 32];
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    b64url_encode(&raw)
}

pub(crate) fn random_hex_32() -> String { Uuid::new_v4().simple().to_string() }

pub(crate) fn is_valid_token_43(s: &str) -> bool {
    s.len() == 43 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn canonical_origin(base: &str) -> Result<String, String> {
    let trimmed = base.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.chars().any(char::is_whitespace) {
        return Err("Chat link must use an HTTP or HTTPS origin".into());
    }
    let (scheme, rest) = trimmed.split_once("://").ok_or("Chat link must use an HTTP or HTTPS origin")?;
    let scheme_lc = scheme.to_ascii_lowercase();
    if scheme_lc != "http" && scheme_lc != "https" {
        return Err("Chat link must use an HTTP or HTTPS origin".into());
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') || authority.contains('?') || authority.contains('#') || authority.contains('@') {
        return Err("Chat link must use an HTTP or HTTPS origin".into());
    }
    let (host, port_opt) = if let Some(bracket_end) = authority.rfind(']') {
        if !authority.starts_with('[') { return Err("Invalid chat link hostname".into()); }
        let host_part = &authority[..=bracket_end];
        let tail = &authority[bracket_end + 1..];
        let port = if tail.is_empty() { None } else if let Some(p) = tail.strip_prefix(':') {
            Some(p.parse::<u16>().map_err(|_| "Invalid port")?)
        } else { return Err("Invalid chat link hostname".into()); };
        (host_part.to_ascii_lowercase(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| "Invalid port")?;
        (h.to_ascii_lowercase(), Some(port))
    } else {
        (authority.to_ascii_lowercase(), None)
    };
    if host.is_empty() { return Err("Invalid chat link hostname".into()); }
    let default_port = if scheme_lc == "https" { 443 } else { 80 };
    let suffix = match port_opt { Some(p) if p != default_port => format!(":{p}"), _ => String::new() };
    Ok(format!("{scheme_lc}://{host}{suffix}"))
}

// ============================================================================
// Signed Inode-Pinned Handles (`video_*`, `shared_file_*`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind { Video, SharedFile }

impl MediaKind {
    pub fn prefix(self) -> &'static str { match self { Self::Video => "video_", Self::SharedFile => "shared_file_" } }
    fn domain(self) -> &'static [u8] { match self { Self::Video => b"agentsdock-chat-video-v1", Self::SharedFile => b"agentsdock-chat-file-v1" } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodePin { pub dev: u64, pub ino: u64, pub mtime_ns: i128, pub size: u64 }

impl InodePin {
    pub fn from_metadata(meta: &fs::Metadata) -> Option<Self> {
        if !meta.is_file() { return None; }
        let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i128).unwrap_or(0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self { dev: meta.dev(), ino: meta.ino(), mtime_ns, size: meta.len() })
        }
        #[cfg(not(unix))]
        {
            Some(Self { dev: 0, ino: 0, mtime_ns, size: meta.len() })
        }
    }

    pub fn revision_sha256(&self, filename: &str, content_type: &str) -> String {
        let payload = json!([filename, content_type, self.dev, self.ino, self.size, self.mtime_ns.to_string()]);
        hex::encode(Sha256::digest(serde_json::to_string(&payload).unwrap_or_default().as_bytes()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SignedMediaDescriptor {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct VerifiedMediaHandle {
    pub kind: MediaKind,
    pub session_id: String,
    pub share_scope: String,
    pub file_id: String,
    pub expires_at: Option<i64>,
    pub revision_sha: String,
}

fn derived_key(secret: &str, kind: MediaKind) -> [u8; 32] { hmac_sha256(secret.as_bytes(), kind.domain()) }

pub fn valid_display_filename(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && name != "." && name != ".."
        && !name.chars().any(|c| (c as u32) < 32 || c as u32 == 127 || c == '/' || c == '\\')
}

pub fn valid_video_mime(mime: &str) -> bool {
    matches!(mime, "video/mp4" | "video/webm" | "video/quicktime" | "video/ogg")
}

pub fn open_nofollow_regular(path: &Path) -> Option<(File, InodePin)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc_o_nofollow());
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    let pin = InodePin::from_metadata(&meta)?;
    Some((file, pin))
}

#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    #[cfg(target_os = "macos")]
    { 0x0100 }
    #[cfg(not(target_os = "macos"))]
    { 0x20000 }
}

pub fn issue_handle(
    secret: &str,
    kind: MediaKind,
    session_id: &str,
    share_scope: &str,
    file_id: &str,
    path: &Path,
    filename: &str,
    content_type: &str,
    expires_at: Option<i64>,
) -> Option<SignedMediaDescriptor> {
    if secret.is_empty() || !valid_display_filename(filename) { return None; }
    if kind == MediaKind::Video && !valid_video_mime(content_type) { return None; }
    let (_file, pin) = open_nofollow_regular(path)?;
    if kind == MediaKind::Video && pin.size == 0 { return None; }
    let rev = pin.revision_sha256(filename, content_type);
    let payload = json!([1, session_id, share_scope, file_id, expires_at, rev]);
    let encoded = b64url_encode(serde_json::to_string(&payload).ok()?.as_bytes());
    let sig = hex::encode(hmac_sha256(&derived_key(secret, kind), encoded.as_bytes()));
    let id = format!("{}{encoded}.{sig}", kind.prefix());
    Some(SignedMediaDescriptor { id, filename: filename.to_string(), content_type: content_type.to_string(), size: pin.size })
}

pub fn verify_handle(
    secret: &str,
    handle: &str,
    expected_session_id: Option<&str>,
    expected_share_scope: Option<&str>,
    now_secs: i64,
) -> Option<VerifiedMediaHandle> {
    if secret.is_empty() || handle.len() > 1024 { return None; }
    let (kind, rest) = if let Some(r) = handle.strip_prefix("video_") {
        (MediaKind::Video, r)
    } else if let Some(r) = handle.strip_prefix("shared_file_") {
        (MediaKind::SharedFile, r)
    } else { return None; };
    let (encoded, sig) = rest.split_once('.')?;
    if sig.len() != 64 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    let expected_sig = hex::encode(hmac_sha256(&derived_key(secret, kind), encoded.as_bytes()));
    if !constant_time_eq_str(sig, &expected_sig) { return None; }
    let decoded = b64url_decode(encoded)?;
    let arr: Vec<Value> = serde_json::from_slice(&decoded).ok()?;
    if arr.len() != 6 || arr[0].as_i64() != Some(1) { return None; }
    let session_id = arr[1].as_str()?.to_string();
    let share_scope = arr[2].as_str()?.to_string();
    let file_id = arr[3].as_str()?.to_string();
    let expires_at = arr[4].as_i64();
    let revision_sha = arr[5].as_str()?.to_string();
    if let Some(exp) = expires_at { if now_secs >= exp { return None; } }
    if expected_session_id.is_some_and(|s| s != session_id) { return None; }
    if expected_share_scope.is_some_and(|s| s != share_scope) { return None; }
    Some(VerifiedMediaHandle { kind, session_id, share_scope, file_id, expires_at, revision_sha })
}

// ============================================================================
// Global Concurrency Cap (8) & Bounded HTTP 206 Range / If-Range Streaming
// ============================================================================

pub struct MediaStreamAdmission {
    limit: usize,
    active: AtomicUsize,
}

pub struct AdmissionPermit {
    admission: Arc<MediaStreamAdmission>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) { self.admission.active.fetch_sub(1, Ordering::AcqRel); }
}

impl MediaStreamAdmission {
    pub fn new(limit: usize) -> Arc<Self> { Arc::new(Self { limit: limit.max(1), active: AtomicUsize::new(0) }) }
    pub fn active_count(&self) -> usize { self.active.load(Ordering::Acquire) }
    pub fn try_acquire(self: &Arc<Self>) -> Option<AdmissionPermit> {
        let mut cur = self.active.load(Ordering::Acquire);
        loop {
            if cur >= self.limit { return None; }
            match self.active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(AdmissionPermit { admission: Arc::clone(self) }),
                Err(next) => cur = next,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRangeDecision { Full, Partial { start: u64, len: u64 }, Unsatisfiable }

pub fn parse_byte_range(headers: &HeaderMap, byte_size: u64, etag: &str) -> ByteRangeDecision {
    let ranges: Vec<&HeaderValue> = headers.get_all(header::RANGE).iter().collect();
    if ranges.is_empty() { return ByteRangeDecision::Full; }
    if let Some(if_range) = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok()).map(str::trim) {
        if if_range.starts_with("W/") || if_range != etag { return ByteRangeDecision::Full; }
    }
    if ranges.len() != 1 { return ByteRangeDecision::Unsatisfiable; }
    let Ok(raw) = ranges[0].to_str() else { return ByteRangeDecision::Unsatisfiable; };
    let trimmed = raw.trim();
    if trimmed.len() > 256 || byte_size == 0 { return ByteRangeDecision::Unsatisfiable; }
    let Some(spec) = trimmed.strip_prefix("bytes=").or_else(|| trimmed.strip_prefix("BYTES=")) else {
        return ByteRangeDecision::Unsatisfiable;
    };
    if spec.contains(',') { return ByteRangeDecision::Unsatisfiable; }
    let Some((first, last)) = spec.split_once('-') else { return ByteRangeDecision::Unsatisfiable; };
    if first.is_empty() && last.is_empty() { return ByteRangeDecision::Unsatisfiable; }
    if !first.is_empty() {
        let Ok(start) = first.parse::<u64>() else { return ByteRangeDecision::Unsatisfiable; };
        let end = if last.is_empty() {
            byte_size - 1
        } else {
            let Ok(e) = last.parse::<u64>() else { return ByteRangeDecision::Unsatisfiable; };
            e.min(byte_size - 1)
        };
        if start >= byte_size || end < start { return ByteRangeDecision::Unsatisfiable; }
        ByteRangeDecision::Partial { start, len: end - start + 1 }
    } else {
        let Ok(suffix) = last.parse::<u64>() else { return ByteRangeDecision::Unsatisfiable; };
        if suffix == 0 { return ByteRangeDecision::Unsatisfiable; }
        let start = byte_size.saturating_sub(suffix);
        ByteRangeDecision::Partial { start, len: byte_size - start }
    }
}

fn percent_encode_filename(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn security_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::HeaderName::from_static("x-robots-tag"), HeaderValue::from_static("noindex, nofollow, noarchive"));
    h.insert(header::HeaderName::from_static("cross-origin-resource-policy"), HeaderValue::from_static("same-origin"));
}

fn empty_media_response(status: StatusCode) -> Response {
    let mut resp = Response::builder().status(status).body(Body::empty()).unwrap();
    security_headers(&mut resp);
    resp
}

pub type ReauthorizeFn = Arc<dyn Fn() -> bool + Send + Sync>;

pub fn stream_pinned_file(
    method: &Method,
    headers: &HeaderMap,
    mut file: File,
    pinned: InodePin,
    content_type: &str,
    filename: &str,
    inline: bool,
    revision_sha: &str,
    admission: &Arc<MediaStreamAdmission>,
    reauthorize: Option<ReauthorizeFn>,
) -> Response {
    if *method != Method::GET && *method != Method::HEAD {
        let mut r = empty_media_response(StatusCode::METHOD_NOT_ALLOWED);
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return r;
    }
    let Some(permit) = admission.try_acquire() else {
        let mut r = empty_media_response(StatusCode::SERVICE_UNAVAILABLE);
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return r;
    };
    if let Some(ref auth_fn) = reauthorize {
        if !(auth_fn)() { return empty_media_response(StatusCode::NOT_FOUND); }
    }
    let current_ok = file.metadata().ok().and_then(|m| InodePin::from_metadata(&m)) == Some(pinned);
    if !current_ok || !valid_display_filename(filename) { return empty_media_response(StatusCode::NOT_FOUND); }

    let etag = format!("\"{}\"", &revision_sha[..revision_sha.len().min(32)]);
    let (status, start, len) = match parse_byte_range(headers, pinned.size, &etag) {
        ByteRangeDecision::Full => (StatusCode::OK, 0, pinned.size),
        ByteRangeDecision::Partial { start, len } => (StatusCode::PARTIAL_CONTENT, start, len),
        ByteRangeDecision::Unsatisfiable => {
            let mut r = empty_media_response(StatusCode::RANGE_NOT_SATISFIABLE);
            r.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
            r.headers_mut().insert(header::CONTENT_RANGE, HeaderValue::from_str(&format!("bytes */{}", pinned.size)).unwrap());
            r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            return r;
        }
    };
    let disp = format!("{}; filename*=UTF-8''{}", if inline { "inline" } else { "attachment" }, percent_encode_filename(filename));
    let body = if *method == Method::HEAD || len == 0 {
        drop(permit);
        Body::empty()
    } else {
        if file.seek(SeekFrom::Start(start)).is_err() { return empty_media_response(StatusCode::NOT_FOUND); }
        let state = (file, len, pinned, permit, reauthorize, Instant::now());
        let st = stream::unfold(state, |(mut f, rem, pin, perm, reauth, mut last_auth)| async move {
            if rem == 0 { drop(perm); return None; }
            if let Some(ref check) = reauth {
                if last_auth.elapsed().as_secs() >= REAUTH_INTERVAL_SECS {
                    if !(check)() { return Some((Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "reauth denied")), (f, 0, pin, perm, reauth, last_auth))); }
                    last_auth = Instant::now();
                }
            }
            if f.metadata().ok().and_then(|m| InodePin::from_metadata(&m)) != Some(pin) {
                return Some((Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "file changed")), (f, 0, pin, perm, reauth, last_auth)));
            }
            let to_read = (rem as usize).min(MEDIA_CHUNK_BYTES);
            let mut buf = vec![0u8; to_read];
            match f.read(&mut buf) {
                Ok(0) => { drop(perm); None }
                Ok(n) => { buf.truncate(n); Some((Ok(Bytes::from(buf)), (f, rem - n as u64, pin, perm, reauth, last_auth))) }
                Err(e) => Some((Err(e), (f, 0, pin, perm, reauth, last_auth))),
            }
        });
        Body::from_stream(st)
    };
    let mut resp = Response::builder().status(status).body(body).unwrap();
    security_headers(&mut resp);
    let h = resp.headers_mut();
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    h.insert(header::CONTENT_LENGTH, HeaderValue::from_str(&len.to_string()).unwrap());
    if let Ok(ct) = HeaderValue::from_str(content_type) { h.insert(header::CONTENT_TYPE, ct); }
    if let Ok(cd) = HeaderValue::from_str(&disp) { h.insert(header::CONTENT_DISPOSITION, cd); }
    if status == StatusCode::PARTIAL_CONTENT {
        let cr = format!("bytes {}-{}/{}", start, start + len - 1, pinned.size);
        h.insert(header::CONTENT_RANGE, HeaderValue::from_str(&cr).unwrap());
    }
    resp
}

pub struct RegisteredMedia { pub path: PathBuf, pub filename: String, pub content_type: String }
pub type MediaResolver = Arc<dyn Fn(&str, &str) -> Option<RegisteredMedia> + Send + Sync>;

pub struct SharedMediaService {
    pub store: Arc<ServerStore>,
    pub state_dir: PathBuf,
    pub secret: String,
    pub admission: Arc<MediaStreamAdmission>,
    resolver: Mutex<Option<MediaResolver>>,
    reauth_hook: Mutex<Option<ReauthorizeFn>>,
}

impl SharedMediaService {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf, secret: String, cap: usize) -> Self {
        Self { store, state_dir, secret, admission: MediaStreamAdmission::new(cap), resolver: Mutex::new(None), reauth_hook: Mutex::new(None) }
    }
    pub fn from_store(store: Arc<ServerStore>) -> Self {
        let state_dir = default_state_dir(&store);
        let secret = format!("agentsdock-media-{}", store.server_identity());
        Self::new(store, state_dir, secret, GLOBAL_MEDIA_STREAM_CAP)
    }
    pub fn set_resolver(&self, r: Option<MediaResolver>) { *self.resolver.lock() = r; }
    pub fn set_reauthorize(&self, r: Option<ReauthorizeFn>) { *self.reauth_hook.lock() = r; }

    fn resolve_file(&self, session_id: &str, file_id: &str) -> Option<RegisteredMedia> {
        if let Some(custom) = self.resolver.lock().clone() { return custom(session_id, file_id); }
        let meta_path = self.state_dir.join("files").join(file_id).join("meta.json");
        let meta: Value = serde_json::from_str(&fs::read_to_string(&meta_path).ok()?).ok()?;
        if meta.get("session_id").and_then(Value::as_str).is_some_and(|s| !s.is_empty() && s != session_id) { return None; }
        let filename = meta.get("filename").and_then(Value::as_str)?.to_string();
        if !valid_display_filename(&filename) { return None; }
        let content_type = meta.get("content_type").and_then(Value::as_str).unwrap_or("application/octet-stream").to_string();
        let path = self.state_dir.join("files").join(file_id).join(&filename);
        Some(RegisteredMedia { path, filename, content_type })
    }

    pub fn serve_handle(&self, method: &Method, headers: &HeaderMap, handle: &str, expected_session: Option<&str>, expected_scope: Option<&str>, download: bool) -> Response {
        let now = Utc::now().timestamp();
        let Some(verified) = verify_handle(&self.secret, handle, expected_session, expected_scope, now) else {
            return empty_media_response(StatusCode::NOT_FOUND);
        };
        let Some(reg) = self.resolve_file(&verified.session_id, &verified.file_id) else {
            return empty_media_response(StatusCode::NOT_FOUND);
        };
        let Some((file, pin)) = open_nofollow_regular(&reg.path) else {
            return empty_media_response(StatusCode::NOT_FOUND);
        };
        if !constant_time_eq_str(&pin.revision_sha256(&reg.filename, &reg.content_type), &verified.revision_sha) {
            return empty_media_response(StatusCode::NOT_FOUND);
        }
        let inline = !download && verified.kind == MediaKind::Video;
        stream_pinned_file(method, headers, file, pin, &reg.content_type, &reg.filename, inline, &verified.revision_sha, &self.admission, self.reauth_hook.lock().clone())
    }
}

#[derive(Deserialize)]
struct MediaQuery { share_scope: Option<String>, download: Option<bool> }

pub fn router(store: Arc<ServerStore>) -> Router { router_with_state(Arc::new(SharedMediaService::from_store(store))) }

pub fn router_with_state(state: Arc<SharedMediaService>) -> Router {
    Router::new()
        .route("/api/shared-media/:handle", get(media_handler).head(media_handler))
        .with_state(state)
}

async fn media_handler(
    State(svc): State<Arc<SharedMediaService>>,
    AxumPath(handle): AxumPath<String>,
    Query(q): Query<MediaQuery>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let scope = q.share_scope.or_else(|| headers.get("x-share-scope").and_then(|v| v.to_str().ok()).map(ToString::to_string));
    svc.serve_handle(&method, &headers, &handle, None, scope.as_deref(), q.download.unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    async fn spawn(app: Router) -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(l, app).await; });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn signed_inode_pinned_206_range_if_range_reauth_and_cap_8() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let svc = Arc::new(SharedMediaService::new(store, dir.path().to_path_buf(), "top-secret-key".into(), GLOBAL_MEDIA_STREAM_CAP));

        let fpath = dir.path().join("clip.mp4");
        fs::write(&fpath, b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ").unwrap();
        let fp_clone = fpath.clone();
        svc.set_resolver(Some(Arc::new(move |_, _| Some(RegisteredMedia {
            path: fp_clone.clone(), filename: "clip.mp4".into(), content_type: "video/mp4".into(),
        }))));

        let desc = issue_handle(&svc.secret, MediaKind::Video, "sess1", "share_abc", "file_1234567890abcdef",
            &fpath, "clip.mp4", "video/mp4", Some(Utc::now().timestamp() + 3600)).unwrap();
        assert!(desc.id.starts_with("video_"));
        let base = spawn(router_with_state(svc.clone())).await;
        let client = reqwest::Client::new();

        // HEAD returns explicit Content-Length & nosniff
        let head = client.head(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id)).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers().get("content-length").unwrap(), "36");
        assert_eq!(head.headers().get("x-content-type-options").unwrap(), "nosniff");
        let etag = head.headers().get("etag").unwrap().to_str().unwrap().to_string();

        // Wrong scope -> 404
        assert_eq!(client.get(format!("{base}/api/shared-media/{}?share_scope=wrong", desc.id)).send().await.unwrap().status(), StatusCode::NOT_FOUND);

        // 206 Partial Content + Content-Range + If-Range match/mismatch + 416
        let r206 = client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id))
            .header("range", "bytes=10-19").header("if-range", &etag).send().await.unwrap();
        assert_eq!(r206.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(r206.headers().get("content-range").unwrap(), "bytes 10-19/36");
        assert_eq!(r206.headers().get("content-length").unwrap(), "10");
        assert_eq!(r206.bytes().await.unwrap().as_ref(), b"ABCDEFGHIJ");

        let mismatch = client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id))
            .header("range", "bytes=0-4").header("if-range", "\"stale\"").send().await.unwrap();
        assert_eq!(mismatch.status(), StatusCode::OK);
        assert_eq!(mismatch.bytes().await.unwrap().len(), 36);

        let r416 = client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id))
            .header("range", "bytes=999-1000").send().await.unwrap();
        assert_eq!(r416.status(), StatusCode::RANGE_NOT_SATISFIABLE);

        // Global concurrency cap 8 -> 9th saturates with 503
        let permits: Vec<_> = (0..8).map(|_| svc.admission.try_acquire().unwrap()).collect();
        assert_eq!(client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id)).send().await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(permits);

        // Live reauth denial -> 404
        let allow = Arc::new(AtomicBool::new(false));
        let allow2 = allow.clone();
        svc.set_reauthorize(Some(Arc::new(move || allow2.load(Ordering::Acquire))));
        assert_eq!(client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id)).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        allow.store(true, Ordering::Release);

        // Inode pin invalidation: modifying file fails closed -> 404
        fs::write(&fpath, b"tampered-file-contents").unwrap();
        assert_eq!(client.get(format!("{base}/api/shared-media/{}?share_scope=share_abc", desc.id)).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    }
}
