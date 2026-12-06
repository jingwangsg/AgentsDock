use crate::store::ServerStore;
use crate::surfaces_folders::{
    atomic_write_json, check_auth, default_state_dir, json_error, load_all_events_asc, sanitize_segment,
};
use agentsdock_core::timeline::client_safe_event;
use agentsdock_proto::{AgentFile, Event};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    ETAG, IF_NONE_MATCH, IF_RANGE, RANGE, VARY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom, Write};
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
    publications: Mutex<HashMap<String, Value>>,
}

impl FilesStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        let mimes = std::fs::read_to_string(state_dir.join("blob_mimes.json"))
            .ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Self { store, state_dir, max_upload_bytes: max_upload_bytes(), blob_mimes: Mutex::new(mimes), publications: Mutex::new(HashMap::new()) }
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
    ) -> Result<(AgentFile, Event), (StatusCode, String)> {
        let (event_type, extra_key) = if kind == "artifact" { ("artifact_created", "artifact") } else { ("file_uploaded", "file") };
        let mut extra = BTreeMap::new();
        extra.insert(extra_key.into(), serde_json::to_value(&meta).unwrap_or(Value::Null));
        let ev = self.store.append_event(
            session_id,
            Event { event_type: event_type.into(), file_ids: vec![meta.id.clone()], extra, ..Default::default() },
            4096,
        ).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        meta.event_id = Some(ev.id.clone());
        meta.seq = Some(ev.seq);
        meta.event_seq = Some(ev.seq);
        let _ = atomic_write_json(&dest_dir.join("meta.json"), &meta);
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
        if !source_path.is_file() {
            return Err((StatusCode::NOT_FOUND, format!("source file not found: {}", source_path.display())));
        }
        let raw_name = filename_override.map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
            .or_else(|| source_path.file_name().and_then(|n| n.to_str()).map(ToString::to_string))
            .unwrap_or_else(|| "artifact.bin".into());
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
        self.commit_file_record(session_id, &dest_dir, meta, kind)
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
        if let Ok(events) = load_all_events_asc(&self.store, session_id) {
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
        if let Ok(text) = std::fs::read_to_string(self.file_dir(session_id, file_id).join("meta.json")) {
            if let Ok(f) = serde_json::from_str::<AgentFile>(&text) {
                if f.session_id.is_empty() || f.session_id == session_id { return Some(f); }
            }
        }
        self.list_session_files(session_id).into_iter().find(|f| f.id == file_id)
    }

    pub fn resolve_any_file(&self, file_id: &str) -> Option<AgentFile> {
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
        .route("/api/agent/sessions/:session_id/artifacts", post(publish_artifacts_route))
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

#[derive(Debug, Deserialize)]
struct PublishArtifactsBody { #[serde(default)] publication_id: Option<String>, files: Vec<ArtifactFileEntry> }

async fn upload_file_route(
    State(st): State<Arc<FilesStore>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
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
    match st.commit_file_record(&session_id, &dest_dir, meta, "upload") {
        Ok((file_meta, _)) => Json(serde_json::json!({ "file": file_meta })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn list_files_route(State(st): State<Arc<FilesStore>>, Path(session_id): Path<String>, Query(q): Query<ListFilesQuery>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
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

async fn serve_session_file(State(st): State<Arc<FilesStore>>, Path((session_id, file_id)): Path<(String, String)>, method: Method, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let Some(meta) = st.resolve_session_file(&session_id, &file_id) else { return json_error(StatusCode::NOT_FOUND, "file not found"); };
    let Some(path) = meta.path.as_deref() else { return json_error(StatusCode::NOT_FOUND, "file path missing"); };
    serve_file_path(FsPath::new(path), &meta.name, &meta.mime_type, &headers, method == Method::HEAD, true)
}

async fn serve_global_file(State(st): State<Arc<FilesStore>>, Path(file_id): Path<String>, Query(q): Query<GlobalFileQuery>, method: Method, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let meta = match q.session_id.as_deref() {
        Some(sid) => {
            if st.store.get_session(sid).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
            st.resolve_session_file(sid, &file_id)
        }
        None => st.resolve_any_file(&file_id),
    };
    let Some(meta) = meta else { return json_error(StatusCode::NOT_FOUND, "file not found"); };
    let Some(path) = meta.path.as_deref() else { return json_error(StatusCode::NOT_FOUND, "file path missing"); };
    serve_file_path(FsPath::new(path), &meta.name, &meta.mime_type, &headers, method == Method::HEAD, false)
}

async fn get_file_event_route(State(st): State<Arc<FilesStore>>, Path((session_id, file_id)): Path<(String, String)>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let Ok(events) = load_all_events_asc(&st.store, &session_id) else { return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to scan session events"); };
    for ev in events {
        let hit = ev.file_ids.iter().any(|id| id == &file_id)
            || ["file", "artifact"].iter().any(|k| ev.extra.get(*k).and_then(|v| v.get("id")).and_then(|v| v.as_str()) == Some(file_id.as_str()));
        if hit { return Json(serde_json::json!({ "event": client_safe_event(&ev) })).into_response(); }
    }
    json_error(StatusCode::NOT_FOUND, "file event not found")
}

async fn serve_linked_file(State(st): State<Arc<FilesStore>>, Path(session_id): Path<String>, Query(q): Query<LinkFileQuery>, method: Method, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else { return json_error(StatusCode::NOT_FOUND, "session not found"); };
    let target = q.target.trim();
    if target.is_empty() || target.contains('\0') { return json_error(StatusCode::BAD_REQUEST, "invalid file target"); }
    let Some(resolved) = resolve_safe_linked_path(&sess.cwd, &st.session_files_dir(&session_id), target) else { return json_error(StatusCode::NOT_FOUND, "linked file not found"); };
    let filename = resolved.file_name().and_then(|n| n.to_str()).unwrap_or("file").to_string();
    let mime = effective_content_type(&filename, None);
    serve_file_path(&resolved, &filename, &mime, &headers, method == Method::HEAD, false)
}

async fn publish_artifacts_route(State(st): State<Arc<FilesStore>>, Path(session_id): Path<String>, headers: HeaderMap, payload: Result<Json<PublishArtifactsBody>, axum::extract::rejection::JsonRejection>) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    if st.store.get_session(&session_id).ok().flatten().is_none() { return json_error(StatusCode::NOT_FOUND, "session not found"); }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    if body.files.is_empty() { return json_error(StatusCode::UNPROCESSABLE_ENTITY, "files must not be empty"); }
    let pub_id = body.publication_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string)
        .unwrap_or_else(|| format!("pub_{}", &Uuid::new_v4().simple().to_string()[..16]));
    let cache_key = format!("{}:{}", session_id, pub_id);
    if let Some(existing) = st.publications.lock().get(&cache_key).cloned() {
        return Json(existing).into_response();
    }
    let (mut out_files, mut out_events) = (Vec::new(), Vec::new());
    for entry in body.files {
        match st.register_file_from_disk(&session_id, FsPath::new(&entry.path), entry.filename.as_deref(), entry.content_type.as_deref(), "artifact", entry.title, entry.text) {
            Ok((f, ev)) => { out_files.push(f); out_events.push(client_safe_event(&ev)); }
            Err((status, msg)) => return json_error(status, msg),
        }
    }
    let response = serde_json::json!({ "ok": true, "publication_id": pub_id, "session_id": session_id, "files": out_files, "events": out_events });
    st.publications.lock().insert(cache_key, response.clone());
    Json(response).into_response()
}

async fn serve_blob_route(State(st): State<Arc<FilesStore>>, Path(sha256): Path<String>, method: Method, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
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

pub fn serve_file_path(path: &FsPath, filename: &str, content_type: &str, req_headers: &HeaderMap, head_only: bool, immutable_cache: bool) -> Response {
    let Ok(meta) = std::fs::metadata(path) else { return json_error(StatusCode::NOT_FOUND, "file not found on disk"); };
    if !meta.is_file() { return json_error(StatusCode::NOT_FOUND, "file not found"); }
    let total = meta.len();
    let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    let etag = format!("\"{:x}-{:x}\"", total, mtime_ns);

    let mut h = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(content_type) { h.insert(CONTENT_TYPE, v); }
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(v) = HeaderValue::from_str(&etag) { h.insert(ETAG, v); }
    if let Ok(v) = HeaderValue::from_str(&rfc5987_content_disposition("inline", filename)) { h.insert(CONTENT_DISPOSITION, v); }
    if immutable_cache { h.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=31536000, immutable")); }
    if req_headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()).map(str::trim) == Some(etag.as_str()) {
        return (StatusCode::NOT_MODIFIED, h).into_response();
    }

    let if_range_ok = req_headers.get(IF_RANGE).and_then(|v| v.to_str().ok()).map(|ir| ir.trim() == etag).unwrap_or(true);
    if if_range_ok {
        if let Some(range_val) = req_headers.get(RANGE).and_then(|v| v.to_str().ok()) {
            let Some((start, end)) = parse_single_byte_range(range_val, total) else {
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", total)) { h.insert(CONTENT_RANGE, v); }
                return (StatusCode::RANGE_NOT_SATISFIABLE, h, Json(serde_json::json!({ "detail": "Requested range not satisfiable" }))).into_response();
            };
            let slice_len = end - start + 1;
            if let Ok(v) = HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, total)) { h.insert(CONTENT_RANGE, v); }
            if let Ok(v) = HeaderValue::from_str(&slice_len.to_string()) { h.insert(CONTENT_LENGTH, v); }
            if head_only { return (StatusCode::PARTIAL_CONTENT, h, Body::empty()).into_response(); }
            let mut f = match std::fs::File::open(path) { Ok(f) => f, Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()) };
            let mut buf = vec![0u8; slice_len as usize];
            if f.seek(SeekFrom::Start(start)).is_err() || f.read_exact(&mut buf).is_err() {
                return json_error(StatusCode::INTERNAL_SERVER_ERROR, "range read failed");
            }
            return (StatusCode::PARTIAL_CONTENT, h, Body::from(buf)).into_response();
        }
    }
    if let Ok(v) = HeaderValue::from_str(&total.to_string()) { h.insert(CONTENT_LENGTH, v); }
    if head_only { return (StatusCode::OK, h, Body::empty()).into_response(); }
    match std::fs::read(path) {
        Ok(bytes) => (StatusCode::OK, h, Body::from(bytes)).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub fn parse_single_byte_range(header: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 { return None; }
    let (a, b) = header.trim().strip_prefix("bytes=")?.split(',').next()?.trim().split_once('-')?;
    if a.is_empty() {
        let suffix: u64 = b.trim().parse().ok()?;
        return (suffix > 0).then(|| (total.saturating_sub(suffix), total - 1));
    }
    let start: u64 = a.trim().parse().ok()?;
    if start >= total { return None; }
    let end = if b.trim().is_empty() { total - 1 } else {
        let p: u64 = b.trim().parse().ok()?;
        if p < start { return None; }
        p.min(total - 1)
    };
    Some((start, end))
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
}
