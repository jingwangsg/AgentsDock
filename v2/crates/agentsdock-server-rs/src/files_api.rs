use crate::auth_extractors::{HasServerStore, PlainHttpAuth};
use crate::auth_middleware::{
    accepts_gzip_encoding, gzip_buffered_response, is_compressible_file_mime,
    OriginalAcceptEncoding, MAX_GZIP_FILE_BYTES,
};
use crate::range_stream::{
    parse_single_byte_range as parse_range_result, serve_range_file, RangeParseResult,
    RangeStreamOptions, DEFAULT_RANGE_CHUNK_BYTES,
};
use crate::store::ServerStore;
use crate::surfaces_folders::{
    atomic_write_json, default_state_dir, json_error, load_all_events_asc, sanitize_segment,
};
use agentsdock_core::timeline::client_safe_event;
use agentsdock_proto::{AgentFile, Event};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Extension, Multipart, Path, Query, State};
use axum::http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_TYPE, ETAG, IF_NONE_MATCH, RANGE, VARY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

pub const DEFAULT_MAX_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;

pub fn max_upload_bytes() -> u64 {
    std::env::var("AGENTSDOCK_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_UPLOAD_BYTES)
}

pub struct FilesStore {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    max_upload_bytes: u64,
    blob_mimes: Mutex<HashMap<String, String>>,
}

impl HasServerStore for Arc<FilesStore> {
    fn server_store(&self) -> &ServerStore {
        self.store.as_ref()
    }
}

impl FilesStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        let mimes = std::fs::read_to_string(state_dir.join("blob_mimes.json"))
            .ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Self { store, state_dir, max_upload_bytes: max_upload_bytes(), blob_mimes: Mutex::new(mimes) }
    }

    pub fn with_max_upload_bytes(mut self, max_bytes: u64) -> Self { self.max_upload_bytes = max_bytes; self }
    pub fn from_store(store: Arc<ServerStore>) -> Self { let sd = default_state_dir(&store); Self::new(store, sd) }
    pub fn put_blob_with_mime(&self, data: &[u8], mime_type: &str) -> anyhow::Result<String> {
        let mime = if mime_type.trim().is_empty() { "application/octet-stream" } else { mime_type.trim() };
        let sha = self.store.put_blob(data, Some(mime))?;
        let mut map = self.blob_mimes.lock();
        map.insert(sha.clone(), mime.to_string());
        let _ = atomic_write_json(&self.state_dir.join("blob_mimes.json"), &*map);
        Ok(sha)
    }
    pub fn get_blob_mime(&self, sha256: &str) -> String {
        self.blob_mimes.lock().get(&sha256.to_ascii_lowercase()).cloned().unwrap_or_else(|| "application/octet-stream".into())
    }
    fn session_files_dir(&self, session_id: &str) -> PathBuf {
        self.state_dir.join("sessions").join(sanitize_segment(session_id)).join("files")
    }
    fn file_dir(&self, session_id: &str, file_id: &str) -> PathBuf {
        self.session_files_dir(session_id).join(sanitize_segment(file_id))
    }

    fn commit_file_record(
        &self,
        session_id: &str,
        dest_dir: &FsPath,
        mut meta: AgentFile,
        kind: &str,
        run_id: Option<String>,
        extra_fields: BTreeMap<String, Value>,
    ) -> Result<(AgentFile, Event), (StatusCode, String)> {
        let (event_type, extra_key) = if kind == "artifact" { ("artifact_created", "artifact") } else { ("file_uploaded", "file") };
        let mut extra = extra_fields;
        extra.insert(extra_key.into(), serde_json::to_value(&meta).unwrap_or(Value::Null));
        let ev = self.store.append_event(
            session_id,
            Event { event_type: event_type.into(), run_id, file_ids: vec![meta.id.clone()], extra, ..Default::default() },
            4096,
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        meta.event_id = Some(ev.id.clone());
        meta.seq = Some(ev.seq);
        meta.event_seq = Some(ev.seq);
        let _ = atomic_write_json(&dest_dir.join("meta.json"), &meta);
        let _ = self.store.upsert_file(&meta);
        Ok((meta, ev))
    }

    pub fn register_file_from_disk(
        &self,
        session_id: &str,
        source_path: &FsPath,
        filename_override: Option<&str>,
        content_type_override: Option<&str>,
        kind: &str,
        title: Option<String>,
        text: Option<String>,
    ) -> Result<(AgentFile, Event), (StatusCode, String)> {
        self.register_file_from_disk_inner(
            session_id,
            None,
            source_path,
            filename_override,
            content_type_override,
            kind,
            title,
            text,
            BTreeMap::new(),
        )
    }

    pub fn register_artifact_for_run(
        &self,
        session_id: &str,
        run_id: Option<String>,
        source_path: &FsPath,
        filename_override: Option<&str>,
        content_type_override: Option<&str>,
        title: Option<String>,
        text: Option<String>,
        extra_fields: BTreeMap<String, Value>,
    ) -> Result<(AgentFile, Event), (StatusCode, String)> {
        self.register_file_from_disk_inner(
            session_id,
            run_id,
            source_path,
            filename_override,
            content_type_override,
            "artifact",
            title,
            text,
            extra_fields,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn register_file_from_disk_inner(
        &self,
        session_id: &str,
        run_id: Option<String>,
        source_path: &FsPath,
        filename_override: Option<&str>,
        content_type_override: Option<&str>,
        kind: &str,
        title: Option<String>,
        text: Option<String>,
        extra_fields: BTreeMap<String, Value>,
    ) -> Result<(AgentFile, Event), (StatusCode, String)> {
        if !source_path.is_file() {
            return Err((StatusCode::NOT_FOUND, format!("source file not found: {}", source_path.display())));
        }
        let raw_name = filename_override.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
            .or_else(|| source_path.file_name().and_then(|n| n.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| "artifact.bin".into());
        let filename = sanitize_filename(&decode_rfc5987_filename(&raw_name));
        let prefix = if kind == "artifact" { "art" } else { "file" };
        let file_id = format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let dest_dir = self.file_dir(session_id, &file_id);
        std::fs::create_dir_all(&dest_dir).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let dest_path = dest_dir.join(&filename);

        let mut src = std::fs::File::open(source_path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut dst = std::fs::File::create(&dest_path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (mut hasher, mut buf, mut size) = (Sha256::new(), [0u8; 64 * 1024], 0u64);
        loop {
            let n = src.read(&mut buf).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if n == 0 { break; }
            size += n as u64;
            if size > self.max_upload_bytes {
                let _ = std::fs::remove_dir_all(&dest_dir);
                return Err((StatusCode::PAYLOAD_TOO_LARGE, format!("file exceeds {} bytes", self.max_upload_bytes)));
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n]).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        let meta = AgentFile {
            id: file_id, session_id: session_id.to_string(), name: filename.clone(), size,
            mime_type: effective_content_type(&filename, content_type_override),
            sha256: Some(hex::encode(hasher.finalize())), thumbnail_blob_sha256: None,
            created_at: Utc::now().to_rfc3339(), path: Some(dest_path.to_string_lossy().to_string()),
            source_path: Some(source_path.to_string_lossy().to_string()), kind: Some(kind.to_string()),
            title, text, source: Some(kind.to_string()), event_id: None, seq: None, event_seq: None, extra: BTreeMap::new(),
        };
        self.commit_file_record(session_id, &dest_dir, meta, kind, run_id, extra_fields)
    }

    /// Copies an attachment file into `session_id`'s private files directory and registers it
    /// in `meta.json` + SQLite (`upsert_file`) without emitting a standalone `file_uploaded` event.
    pub fn store_mailbox_attachment(
        &self,
        session_id: &str,
        source_path: &FsPath,
        filename_override: Option<&str>,
        content_type_override: Option<&str>,
        max_bytes: u64,
    ) -> Result<AgentFile, (StatusCode, String)> {
        if !source_path.is_file() {
            return Err((StatusCode::NOT_FOUND, format!("source file not found: {}", source_path.display())));
        }
        let raw_name = filename_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| source_path.file_name().and_then(|n| n.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| "attachment.bin".into());
        let filename = sanitize_filename(&decode_rfc5987_filename(&raw_name));
        let file_id = format!("file_{}", &Uuid::new_v4().simple().to_string()[..16]);
        let dest_dir = self.file_dir(session_id, &file_id);
        std::fs::create_dir_all(&dest_dir).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let dest_path = dest_dir.join(&filename);
        let mut src = std::fs::File::open(source_path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut dst = std::fs::File::create(&dest_path).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let (mut hasher, mut buf, mut size) = (Sha256::new(), [0u8; 64 * 1024], 0u64);
        loop {
            let n = src.read(&mut buf).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if n == 0 { break; }
            size += n as u64;
            if size > max_bytes {
                let _ = std::fs::remove_dir_all(&dest_dir);
                return Err((StatusCode::PAYLOAD_TOO_LARGE, format!("file exceeds {max_bytes} bytes")));
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n]).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        let meta = AgentFile {
            id: file_id,
            session_id: session_id.to_string(),
            name: filename.clone(),
            size,
            mime_type: effective_content_type(&filename, content_type_override),
            sha256: Some(hex::encode(hasher.finalize())),
            thumbnail_blob_sha256: None,
            created_at: Utc::now().to_rfc3339(),
            path: Some(dest_path.to_string_lossy().to_string()),
            source_path: None,
            kind: Some("chat_attachment".into()),
            title: None,
            text: None,
            source: Some("chat_attachment".into()),
            event_id: None,
            seq: None,
            event_seq: None,
            extra: BTreeMap::new(),
        };
        let _ = atomic_write_json(&dest_dir.join("meta.json"), &meta);
        let _ = self.store.upsert_file(&meta);
        Ok(meta)
    }

    pub fn remove_session_file(&self, session_id: &str, file_id: &str) {
        let dest_dir = self.file_dir(session_id, file_id);
        let _ = std::fs::remove_dir_all(dest_dir);
    }

    pub fn list_session_files(&self, session_id: &str) -> Vec<AgentFile> {
        let mut by_id: HashMap<String, AgentFile> = HashMap::new();
        for f in self.store.list_files(session_id).unwrap_or_default() {
            if !f.id.is_empty() && (f.session_id.is_empty() || f.session_id == session_id) {
                by_id.insert(f.id.clone(), f);
            }
        }
        if let Ok(entries) = std::fs::read_dir(self.session_files_dir(session_id)) {
            for entry in entries.flatten() {
                if let Ok(text) = std::fs::read_to_string(entry.path().join("meta.json")) {
                    if let Ok(mut f) = serde_json::from_str::<AgentFile>(&text) {
                        if f.session_id.is_empty() || f.session_id == session_id {
                            f.mime_type = effective_content_type(&f.name, Some(&f.mime_type));
                            by_id.insert(f.id.clone(), f);
                        }
                    }
                }
            }
        }
        if let Ok(events) = self.store.load_session_events_by_types(session_id, &["file_uploaded", "artifact_created"]) {
            for ev in events {
                for key in ["file", "artifact"] {
                    if let Some(Ok(mut f)) = ev.extra.get(key).map(|v| serde_json::from_value::<AgentFile>(v.clone())) {
                        if !f.id.is_empty() && (f.session_id.is_empty() || f.session_id == session_id) {
                            f.session_id = session_id.to_string();
                            f.event_id = Some(ev.id.clone());
                            f.seq = Some(ev.seq);
                            f.event_seq = Some(ev.seq);
                            f.mime_type = effective_content_type(&f.name, Some(&f.mime_type));
                            by_id.insert(f.id.clone(), f);
                        }
                    }
                }
            }
        }
        let mut list: Vec<AgentFile> = by_id.into_values().collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.name.cmp(&a.name)));
        list
    }

    pub fn resolve_session_file(&self, session_id: &str, file_id: &str) -> Option<AgentFile> {
        if let Ok(Some(f)) = self.store.get_file_by_id(file_id) {
            if f.session_id.is_empty() || f.session_id == session_id {
                return Some(f);
            }
        }
        if let Ok(text) = std::fs::read_to_string(self.file_dir(session_id, file_id).join("meta.json")) {
            if let Ok(f) = serde_json::from_str::<AgentFile>(&text) {
                if f.session_id.is_empty() || f.session_id == session_id { return Some(f); }
            }
        }
        self.list_session_files(session_id).into_iter().find(|f| f.id == file_id)
    }

    pub fn resolve_any_file(&self, file_id: &str) -> Option<AgentFile> {
        if let Ok(Some(f)) = self.store.get_file_by_id(file_id) {
            return Some(f);
        }
        if let Ok(entries) = std::fs::read_dir(self.state_dir.join("sessions")) {
            for entry in entries.flatten() {
                let mp = entry.path().join("files").join(sanitize_segment(file_id)).join("meta.json");
                if let Ok(Ok(f)) = std::fs::read_to_string(&mp).map(|t| serde_json::from_str::<AgentFile>(&t)) {
                    return Some(f);
                }
            }
        }
        self.store.list_sessions().ok()?.into_iter().find_map(|s| self.resolve_session_file(&s.id, file_id))
    }
}

/// Ingests an `AGENTSDOCK_MANIFEST_PATH` JSON or JSONL manifest file into session artifacts.
pub fn ingest_manifest_file(files: &FilesStore, session_id: &str, manifest_path: &FsPath) -> anyhow::Result<usize> {
    if !manifest_path.is_file() { return Ok(0); }
    let text = std::fs::read_to_string(manifest_path)?;
    let trimmed = text.trim();
    if trimmed.is_empty() { return Ok(0); }
    let entries: Vec<ArtifactFileEntry> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)?
    } else if trimmed.starts_with('{') && !trimmed.contains('\n') {
        let val: Value = serde_json::from_str(trimmed)?;
        if let Some(arr) = val.get("files") { serde_json::from_value(arr.clone())? } else { vec![serde_json::from_value(val)?] }
    } else {
        trimmed.lines().filter_map(|l| serde_json::from_str::<ArtifactFileEntry>(l.trim()).ok()).collect()
    };
    let mut count = 0usize;
    for e in entries {
        if files.register_file_from_disk(session_id, FsPath::new(&e.path), e.filename.as_deref(), e.content_type.as_deref(), "artifact", e.title, e.text).is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

/// Spawns a live background poller for an `AGENTSDOCK_MANIFEST_PATH` manifest file.
pub fn spawn_manifest_watcher(files: Arc<FilesStore>, session_id: String, manifest_path: PathBuf, mut shutdown_rx: broadcast::Receiver<()>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (mut last_len, mut interval) = (0u64, tokio::time::interval(std::time::Duration::from_millis(500)));
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                _ = interval.tick() => if let Ok(meta) = std::fs::metadata(&manifest_path) {
                    if meta.len() > last_len { let _ = ingest_manifest_file(&files, &session_id, &manifest_path); last_len = meta.len(); }
                }
            }
        }
    })
}

pub fn router(store: Arc<ServerStore>) -> Router { let sd = default_state_dir(&store); router_with_state_dir(store, sd) }
pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router { router_with_state(Arc::new(FilesStore::new(store, state_dir))) }

pub fn router_with_state(state: Arc<FilesStore>) -> Router {
    let upload_limit = (state.max_upload_bytes as usize).saturating_add(1024 * 1024);
    Router::new()
        .route("/api/sessions/:session_id/files", get(list_files_route).post(upload_file_route))
        .route("/api/sessions/:session_id/files/:file_id", get(serve_session_file).head(serve_session_file))
        .route("/api/sessions/:session_id/files/:file_id/event", get(get_file_event_route))
        .route("/api/files/:file_id", get(serve_global_file).head(serve_global_file))
        .route("/api/sessions/:session_id/links/file", get(serve_linked_file).head(serve_linked_file))
        .route("/api/blobs/:sha256", get(serve_blob_route).head(serve_blob_route))
        .layer(DefaultBodyLimit::max(upload_limit))
        .with_state(state)
}

#[derive(Deserialize)]
struct ListFilesQuery { limit: Option<usize>, #[serde(default)] offset: usize, content_prefix: Option<String> }
#[derive(Deserialize)]
struct GlobalFileQuery { session_id: Option<String> }
#[derive(Deserialize)]
struct LinkFileQuery { target: String }

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ArtifactFileEntry {
    pub path: String,
    #[serde(default)] pub filename: Option<String>,
    #[serde(default)] pub content_type: Option<String>,
    #[serde(default)] pub title: Option<String>,
    #[serde(default)] pub text: Option<String>,
}

async fn upload_file_route(
    _auth: PlainHttpAuth,
    State(st): State<Arc<FilesStore>>,
    Path(session_id): Path<String>,
    mut multipart: Multipart,
) -> Response {
    let sess = match st.store.get_session(&session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "session not found"),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if sess.archived { return json_error(StatusCode::CONFLICT, "archived chats cannot accept uploads"); }

    let mut field = match multipart.next_field().await {
        Ok(Some(f)) => f,
        Ok(None) => return json_error(StatusCode::BAD_REQUEST, "multipart upload missing file field"),
        Err(e) => return json_error(StatusCode::BAD_REQUEST, format!("invalid multipart payload: {}", e)),
    };
    let raw_name = field.file_name().map(ToString::to_string).unwrap_or_else(|| "upload.bin".into());
    let filename = sanitize_filename(&decode_rfc5987_filename(&raw_name));
    let header_ct = field.content_type().map(ToString::to_string);

    let file_id = format!("file_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let dest_dir = st.file_dir(&session_id, &file_id);
    if let Err(e) = std::fs::create_dir_all(&dest_dir) { return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()); }
    let dest_path = dest_dir.join(&filename);
    let mut out = match std::fs::File::create(&dest_path) {
        Ok(f) => f,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let (mut hasher, mut size) = (Sha256::new(), 0u64);
    while let Some(chunk) = match field.chunk().await {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dest_dir);
            return json_error(StatusCode::BAD_REQUEST, format!("upload stream error: {}", e));
        }
    } {
        size += chunk.len() as u64;
        if size > st.max_upload_bytes {
            drop(out);
            let _ = std::fs::remove_dir_all(&dest_dir);
            return json_error(StatusCode::PAYLOAD_TOO_LARGE, format!("upload exceeds {} bytes", st.max_upload_bytes));
        }
        hasher.update(&chunk);
        if let Err(e) = out.write_all(&chunk) {
            drop(out);
            let _ = std::fs::remove_dir_all(&dest_dir);
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
    }
    let _ = out.flush();
    let meta = AgentFile {
        id: file_id, session_id: session_id.clone(), name: filename.clone(), size,
        mime_type: effective_content_type(&filename, header_ct.as_deref()),
        sha256: Some(hex::encode(hasher.finalize())), thumbnail_blob_sha256: None,
        created_at: Utc::now().to_rfc3339(), path: Some(dest_path.to_string_lossy().to_string()),
        source_path: None, kind: Some("upload".into()), title: None, text: None,
        source: Some("upload".into()), event_id: None, seq: None, event_seq: None, extra: BTreeMap::new(),
    };
    match st.commit_file_record(&session_id, &dest_dir, meta, "upload", None, BTreeMap::new()) {
        Ok((file_meta, _)) => Json(serde_json::json!({ "file": file_meta })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn list_files_route(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path(session_id): Path<String>, Query(q): Query<ListFilesQuery>, headers: HeaderMap) -> Response {
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let mut records = st.list_session_files(&session_id);
    if let Some(prefix) = q.content_prefix.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = prefix.to_ascii_lowercase();
        records.retain(|f| f.mime_type.to_ascii_lowercase().starts_with(&lower));
    }
    let total = records.len();
    let payload = match q.limit {
        None => serde_json::json!({ "files": records, "total": total, "offset": 0, "limit": total, "has_more": false }),
        Some(lim) => {
            let eff = lim.clamp(1, 200);
            let page: Vec<AgentFile> = records.into_iter().skip(q.offset).take(eff).collect();
            let has_more = q.offset.saturating_add(page.len()) < total;
            serde_json::json!({ "files": page, "total": total, "offset": q.offset, "limit": eff, "has_more": has_more })
        }
    };
    json_with_etag(&headers, &payload)
}

async fn serve_session_file(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path((session_id, file_id)): Path<(String, String)>, method: Method, headers: HeaderMap, orig_ae: Option<Extension<OriginalAcceptEncoding>>) -> Response {
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let Some(meta) = st.resolve_session_file(&session_id, &file_id) else { return json_error(StatusCode::NOT_FOUND, "file not found"); };
    let Some(path) = meta.path.as_deref() else { return json_error(StatusCode::NOT_FOUND, "file path missing"); };
    let ae = orig_ae.and_then(|Extension(v)| v.0).or_else(|| headers.get(ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string));
    serve_file_path_with_encoding(FsPath::new(path), &meta.name, &meta.mime_type, &headers, ae.as_deref(), method == Method::HEAD, true).await
}

async fn serve_global_file(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path(file_id): Path<String>, Query(q): Query<GlobalFileQuery>, method: Method, headers: HeaderMap, orig_ae: Option<Extension<OriginalAcceptEncoding>>) -> Response {
    let meta = match q.session_id.as_deref() {
        Some(sid) => {
            if st.store.get_session(sid).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
            st.resolve_session_file(sid, &file_id)
        }
        None => st.resolve_any_file(&file_id),
    };
    let Some(meta) = meta else { return json_error(StatusCode::NOT_FOUND, "file not found"); };
    let Some(path) = meta.path.as_deref() else { return json_error(StatusCode::NOT_FOUND, "file path missing"); };
    let ae = orig_ae.and_then(|Extension(v)| v.0).or_else(|| headers.get(ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string));
    serve_file_path_with_encoding(FsPath::new(path), &meta.name, &meta.mime_type, &headers, ae.as_deref(), method == Method::HEAD, false).await
}

async fn get_file_event_route(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path((session_id, file_id)): Path<(String, String)>) -> Response {
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let Ok(events) = load_all_events_asc(&st.store, &session_id) else { return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to scan session events"); };
    for ev in events {
        let hit = ev.file_ids.iter().any(|id| id == &file_id)
            || ["file", "artifact"].iter().any(|k| ev.extra.get(*k).and_then(|v| v.get("id")).and_then(|v| v.as_str()) == Some(file_id.as_str()));
        if hit { return Json(serde_json::json!({ "event": client_safe_event(&ev) })).into_response(); }
    }
    json_error(StatusCode::NOT_FOUND, "file event not found")
}

async fn serve_linked_file(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path(session_id): Path<String>, Query(q): Query<LinkFileQuery>, method: Method, headers: HeaderMap, orig_ae: Option<Extension<OriginalAcceptEncoding>>) -> Response {
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    let target = q.target.trim();
    if target.is_empty() || target.contains('\0') { return json_error(StatusCode::BAD_REQUEST, "invalid file target"); }
    let Some(resolved) = resolve_safe_linked_path(&sess.cwd, &st.session_files_dir(&session_id), target) else { return json_error(StatusCode::NOT_FOUND, "linked file not found"); };
    let filename = resolved.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let mime = effective_content_type(&filename, None);
    let ae = orig_ae.and_then(|Extension(v)| v.0).or_else(|| headers.get(ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string));
    serve_file_path_with_encoding(&resolved, &filename, &mime, &headers, ae.as_deref(), method == Method::HEAD, false).await
}

async fn serve_blob_route(_auth: PlainHttpAuth, State(st): State<Arc<FilesStore>>, Path(sha256): Path<String>, method: Method, headers: HeaderMap) -> Response {
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return json_error(StatusCode::BAD_REQUEST, "sha256 must be 64 hexadecimal characters");
    }
    let sha_lower = sha256.to_ascii_lowercase();
    let bytes = match st.store.get_blob(&sha_lower) {
        Ok(Some(b)) => b,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "blob not found"),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let etag = format!("\"{}\"", sha_lower);
    let mut h = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&st.get_blob_mime(&sha_lower)) { h.insert(CONTENT_TYPE, v); }
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(v) = HeaderValue::from_str(&etag) { h.insert(ETAG, v); }
    h.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable"));
    if let Ok(v) = HeaderValue::from_str(&bytes.len().to_string()) { h.insert(CONTENT_LENGTH, v); }
    if headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    if method == Method::HEAD { return (StatusCode::OK, h, Body::empty()).into_response(); }
    (StatusCode::OK, h, Body::from(bytes)).into_response()
}

pub async fn serve_file_path(path: &FsPath, filename: &str, content_type: &str, req_headers: &HeaderMap, head_only: bool, immutable_cache: bool) -> Response {
    let ae = req_headers.get(ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).map(ToString::to_string);
    serve_file_path_with_encoding(path, filename, content_type, req_headers, ae.as_deref(), head_only, immutable_cache).await
}

async fn serve_file_path_with_encoding(
    path: &FsPath,
    filename: &str,
    content_type: &str,
    req_headers: &HeaderMap,
    accept_encoding: Option<&str>,
    head_only: bool,
    immutable_cache: bool,
) -> Response {
    if !head_only
        && !req_headers.contains_key(RANGE)
        && accepts_gzip_encoding(accept_encoding)
        && is_compressible_file_mime(content_type)
    {
        if let Ok(meta) = tokio::fs::metadata(path).await {
            if meta.is_file() && meta.len() >= 128 && meta.len() <= MAX_GZIP_FILE_BYTES {
                let path_owned = path.to_path_buf();
                let ae_owned = accept_encoding.map(ToString::to_string);
                let ct_owned = content_type.to_string();
                let disp = rfc5987_content_disposition("inline", filename);
                if let Ok(Ok(raw)) = tokio::task::spawn_blocking(move || std::fs::read(&path_owned)).await {
                    let mut extra = vec![
                        (ACCEPT_RANGES, HeaderValue::from_static("bytes")),
                        (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
                    ];
                    if let Ok(v) = HeaderValue::from_str(&disp) {
                        extra.push((CONTENT_DISPOSITION, v));
                    }
                    if immutable_cache {
                        extra.push((CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable")));
                    }
                    return tokio::task::spawn_blocking(move || {
                        gzip_buffered_response(ae_owned.as_deref(), &ct_owned, raw, extra)
                    })
                    .await
                    .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "compression failed"));
                }
            }
        }
    }
    serve_range_file(
        path,
        req_headers,
        RangeStreamOptions {
            content_type: content_type.to_string(),
            etag: None,
            content_disposition: Some(rfc5987_content_disposition("inline", filename)),
            cache_control: immutable_cache.then(|| "private, max-age=31536000, immutable".to_string()),
            extra_headers: Vec::new(),
            is_head: head_only,
            chunk_size: DEFAULT_RANGE_CHUNK_BYTES,
            expected_inode: None,
        },
    )
    .await
}

pub fn parse_single_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    match parse_range_result(header, total) {
        RangeParseResult::Valid(start, end) => Some((start, end)),
        _ => None,
    }
}

pub fn rfc5987_content_disposition(disposition: &str, filename: &str) -> String {
    let clean = sanitize_filename(filename);
    let ascii: String = clean.chars().filter(|c| c.is_ascii() && !matches!(c, '"' | '\\' | '\r' | '\n')).collect();
    let fallback = if ascii.trim().is_empty() { "file" } else { ascii.as_str() };
    format!("{}; filename=\"{}\"; filename*=UTF-8''{}", disposition, fallback, percent_encode_utf8(&clean))
}

pub fn decode_rfc5987_filename(raw: &str) -> String {
    let t = raw.trim();
    let body = t.strip_prefix("UTF-8''").or_else(|| t.strip_prefix("utf-8''")).unwrap_or(t);
    let bytes = body.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(v); i += 3; continue;
            }
        }
        out.push(bytes[i]); i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn percent_encode_utf8(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { out.push(*b as char); }
        else { out.push_str(&format!("%{:02X}", b)); }
    }
    out
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base.chars().filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | '\0')).collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() { "file".into() } else { trimmed.chars().take(200).collect() }
}

fn resolve_safe_linked_path(cwd: &Option<String>, files_dir: &FsPath, target: &str) -> Option<PathBuf> {
    let req = FsPath::new(target);
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(c) = cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(canon) = std::fs::canonicalize(c) { roots.push(canon); }
    }
    if let Ok(canon) = std::fs::canonicalize(files_dir) { roots.push(canon); }
    if req.is_absolute() {
        let canon = std::fs::canonicalize(req).ok()?;
        return (canon.is_file() && roots.iter().any(|r| canon.starts_with(r))).then_some(canon);
    }
    if req.components().any(|c| matches!(c, Component::ParentDir)) { return None; }
    roots.into_iter().find_map(|root| {
        let canon = std::fs::canonicalize(root.join(req)).ok()?;
        (canon.is_file() && canon.starts_with(&root)).then_some(canon)
    })
}

fn effective_content_type(filename: &str, supplied: Option<&str>) -> String {
    if let Some(ct) = supplied.map(str::trim).filter(|s| !s.is_empty() && *s != "application/octet-stream") {
        return ct.to_string();
    }
    match FsPath::new(filename).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "txt" | "log" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        "html" | "htm" => "text/html; charset=utf-8",
        "png" => "image/png", "jpg" | "jpeg" => "image/jpeg", "gif" => "image/gif", "webp" => "image/webp", "svg" => "image/svg+xml",
        "pdf" => "application/pdf", "mp4" => "video/mp4", "mp3" => "audio/mpeg", "wav" => "audio/wav", "csv" => "text/csv; charset=utf-8",
        _ => "application/octet-stream",
    }.to_string()
}

fn json_with_etag(headers: &HeaderMap, value: &Value) -> Response {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(&bytes)[..16]));
    let mut h = HeaderMap::new();
    h.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    if let Ok(v) = HeaderValue::from_str(&etag) { h.insert(ETAG, v); }
    if headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    (StatusCode::OK, h, Body::from(bytes)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

    #[tokio::test]
    async fn files_multipart_range_if_range_head_artifacts_and_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("linked.txt"), b"0123456789ABCDEF").unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("f.sqlite3").to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "Files".into(), Backend::Claude, None, Some(work.to_string_lossy().into()), None, None).unwrap();
        let files_store = Arc::new(FilesStore::new(store, dir.path().to_path_buf()));
        let sha = files_store.put_blob_with_mime(b"hello blob", "text/plain; charset=utf-8").unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(files_store);
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let (base, client) = (format!("http://{}", addr), reqwest::Client::new());

        let boundary = "----testbound123";
        let mp_body = format!("--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"UTF-8''hello%20%E4%B8%AD%E6%96%87.txt\"\r\nContent-Type: text/plain\r\n\r\n0123456789abcdef\r\n--{b}--\r\n", b = boundary);
        let uploaded: Value = client.post(format!("{}/api/sessions/{}/files", base, sess.id))
            .header("content-type", format!("multipart/form-data; boundary={}", boundary)).body(mp_body)
            .send().await.unwrap().json().await.unwrap();
        let fid = uploaded["file"]["id"].as_str().unwrap().to_string();
        assert_eq!(uploaded["file"]["filename"], "hello 中文.txt");
        assert_eq!(uploaded["file"]["size"], 16);

        let resp = client.get(format!("{}/api/sessions/{}/files?limit=10", base, sess.id)).send().await.unwrap();
        assert_eq!(resp.headers().get("vary").unwrap(), "Accept-Encoding");
        let etag = resp.headers().get("etag").unwrap().to_str().unwrap().to_string();
        assert_eq!(client.get(format!("{}/api/sessions/{}/files?limit=10", base, sess.id)).header("if-none-match", &etag).send().await.unwrap().status(), reqwest::StatusCode::NOT_MODIFIED);

        let resp = client.get(format!("{}/api/sessions/{}/files/{}", base, sess.id, fid)).header("range", "bytes=2-5").send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get("content-range").unwrap(), "bytes 2-5/16");
        assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(resp.text().await.unwrap(), "2345");

        let resp = client.get(format!("{}/api/sessions/{}/files/{}", base, sess.id, fid)).header("range", "bytes=2-5").header("if-range", "\"wrong\"").send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "0123456789abcdef");

        let resp = client.head(format!("{}/api/sessions/{}/files/{}", base, sess.id, fid)).send().await.unwrap();
        assert_eq!(resp.headers().get("content-length").unwrap(), "16");

        assert_eq!(client.get(format!("{}/api/sessions/{}/links/file?target=linked.txt", base, sess.id)).send().await.unwrap().status(), reqwest::StatusCode::OK);
        assert_eq!(client.get(format!("{}/api/sessions/{}/links/file?target=../etc/passwd", base, sess.id)).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);

        assert_eq!(client.get(format!("{}/api/blobs/not-a-sha", base)).send().await.unwrap().status(), reqwest::StatusCode::BAD_REQUEST);
        let resp = client.get(format!("{}/api/blobs/{}", base, sha)).send().await.unwrap();
        assert_eq!(resp.headers().get("content-type").unwrap(), "text/plain; charset=utf-8");
        assert_eq!(resp.headers().get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(resp.text().await.unwrap(), "hello blob");
        assert_eq!(client.head(format!("{}/api/blobs/{}", base, sha)).send().await.unwrap().status(), reqwest::StatusCode::OK);
    }

    #[tokio::test]
    async fn files_gzip_compressible_text_and_skip_range_head_and_binary() {
        use axum::middleware;
        use flate2::read::GzDecoder;
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("gz.sqlite3").to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "Gzip".into(), Backend::Claude, None, None, None, None).unwrap();
        let files_store = Arc::new(FilesStore::new(store.clone(), dir.path().to_path_buf()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(files_store)
            .layer(middleware::from_fn_with_state(store, crate::http_compat::global_security_and_framing_middleware));
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let base = format!("http://{}", addr);
        let raw_client = reqwest::Client::builder().no_gzip().build().unwrap();

        let html = format!("<!doctype html><html><body>{}</body></html>", "<div class=\"step\">trajectory frame 0.123456</div>\n".repeat(1500));
        let boundary = "----gzbound123";
        let html_mp = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"trajectory.html\"\r\nContent-Type: text/html\r\n\r\n{html}\r\n--{b}--\r\n",
            b = boundary
        );
        let up_html: Value = raw_client.post(format!("{}/api/sessions/{}/files", base, sess.id))
            .header("content-type", format!("multipart/form-data; boundary={}", boundary))
            .body(html_mp).send().await.unwrap().json().await.unwrap();
        let html_id = up_html["file"]["id"].as_str().unwrap().to_string();

        let png_bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".iter().copied().chain((0..4096).map(|i| (i % 251) as u8)).collect();
        let mut png_mp = Vec::new();
        png_mp.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"frame.png\"\r\nContent-Type: image/png\r\n\r\n").as_bytes());
        png_mp.extend_from_slice(&png_bytes);
        png_mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let up_png: Value = raw_client.post(format!("{}/api/sessions/{}/files", base, sess.id))
            .header("content-type", format!("multipart/form-data; boundary={}", boundary))
            .body(png_mp).send().await.unwrap().json().await.unwrap();
        let png_id = up_png["file"]["id"].as_str().unwrap().to_string();

        // 1. Non-Range GET HTML with Accept-Encoding: gzip -> compressed + exact Content-Length + X-Uncompressed-Length
        let resp = raw_client.get(format!("{}/api/sessions/{}/files/{}", base, sess.id, html_id))
            .header("accept-encoding", "gzip, deflate")
            .send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers().get("content-encoding").and_then(|v| v.to_str().ok()), Some("gzip"));
        assert_eq!(resp.headers().get("x-uncompressed-length").and_then(|v| v.to_str().ok()), Some(html.len().to_string().as_str()));
        let wire_cl: usize = resp.headers().get("content-length").unwrap().to_str().unwrap().parse().unwrap();
        let wire_body = resp.bytes().await.unwrap();
        assert_eq!(wire_cl, wire_body.len());
        assert!(wire_body.len() < html.len() / 5, "expected strong gzip compression, got {} vs {}", wire_body.len(), html.len());
        let mut decoded = String::new();
        GzDecoder::new(&wire_body[..]).read_to_string(&mut decoded).unwrap();
        assert_eq!(decoded, html);

        // 2. Range GET HTML -> 206 Partial Content without gzip
        let range_resp = raw_client.get(format!("{}/api/sessions/{}/files/{}", base, sess.id, html_id))
            .header("accept-encoding", "gzip")
            .header("range", "bytes=0-99")
            .send().await.unwrap();
        assert_eq!(range_resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert!(range_resp.headers().get("content-encoding").is_none());
        assert_eq!(range_resp.bytes().await.unwrap().as_ref(), &html.as_bytes()[..100]);

        // 3. HEAD HTML -> 200 with exact uncompressed Content-Length and no Content-Encoding
        let head_resp = raw_client.head(format!("{}/api/sessions/{}/files/{}", base, sess.id, html_id))
            .header("accept-encoding", "gzip")
            .send().await.unwrap();
        assert_eq!(head_resp.status(), reqwest::StatusCode::OK);
        assert!(head_resp.headers().get("content-encoding").is_none());
        assert_eq!(head_resp.headers().get("content-length").and_then(|v| v.to_str().ok()), Some(html.len().to_string().as_str()));

        // 4. Binary PNG -> never gzipped
        let png_resp = raw_client.get(format!("{}/api/sessions/{}/files/{}", base, sess.id, png_id))
            .header("accept-encoding", "gzip")
            .send().await.unwrap();
        assert_eq!(png_resp.status(), reqwest::StatusCode::OK);
        assert!(png_resp.headers().get("content-encoding").is_none());
        assert_eq!(png_resp.bytes().await.unwrap().as_ref(), png_bytes.as_slice());
    }
}
