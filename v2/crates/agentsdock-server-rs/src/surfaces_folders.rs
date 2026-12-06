use crate::store::ServerStore;
use agentsdock_proto::{Event, Surface};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, put};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub const FOLDER_ORDER_LIMIT: usize = 1000;
pub const SURFACE_LIMIT: usize = 512;
pub const MAX_SURFACE_NAME_CHARS: usize = 512;
pub const MAX_SURFACE_FOLDER_CHARS: usize = 512;
pub const MAX_SURFACE_CWD_CHARS: usize = 4096;
pub const MAX_SURFACE_URL_CHARS: usize = 8192;
pub const MAX_SURFACE_PAGE_TITLE_CHARS: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedFolderOrder {
    order: Option<Vec<String>>,
    revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSurfaces {
    surfaces: Vec<Surface>,
    revision: u64,
}

#[derive(Debug, Clone)]
struct FolderOrderState {
    order: Option<Vec<String>>,
    revision: u64,
}

#[derive(Debug, Clone)]
struct SurfacesState {
    surfaces: Vec<Surface>,
    revision: u64,
}

pub struct SurfacesFoldersStore {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    folder_order: Mutex<FolderOrderState>,
    surfaces: Mutex<SurfacesState>,
}

impl SurfacesFoldersStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        let folder_order = load_folder_order_from_disk(&state_dir);
        let surfaces = load_surfaces_from_disk(&state_dir, &store);
        Self { store, state_dir, folder_order: Mutex::new(folder_order), surfaces: Mutex::new(surfaces) }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self {
        let state_dir = default_state_dir(&store);
        Self::new(store, state_dir)
    }

    pub fn get_folder_order(&self) -> (Option<Vec<String>>, u64) {
        let st = self.folder_order.lock();
        (st.order.clone(), st.revision)
    }

    pub fn folder_order_revision(&self) -> u64 {
        self.folder_order.lock().revision
    }

    pub fn surfaces_revision(&self) -> u64 {
        self.surfaces.lock().revision
    }

    pub fn put_folder_order(&self, raw_order: Vec<String>) -> Result<(Vec<String>, u64), (StatusCode, String)> {
        if raw_order.len() > FOLDER_ORDER_LIMIT {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("order must contain at most {} folders", FOLDER_ORDER_LIMIT)));
        }
        let cleaned = normalize_folder_order(&raw_order);
        let mut st = self.folder_order.lock();
        if st.order.as_ref() == Some(&cleaned) {
            return Ok((cleaned, st.revision));
        }
        let now_epoch = Utc::now().timestamp().max(0) as u64;
        let next_rev = if st.revision == 0 { now_epoch.max(1) } else { st.revision.saturating_add(1).max(now_epoch) };
        persist_folder_order(&self.state_dir, Some(&cleaned), next_rev)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to persist folder order: {}", e)))?;
        let _ = self.store.set_folder_order(&cleaned);
        st.order = Some(cleaned.clone());
        st.revision = next_rev;
        Ok((cleaned, next_rev))
    }

    /// Auto-registers a folder at the end of the shared order when an order is already active.
    pub fn remember_folder(&self, folder: Option<&str>) -> Option<(Vec<String>, u64)> {
        let name = folder.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("General").to_string();
        let mut st = self.folder_order.lock();
        let current = st.order.as_ref()?;
        if current.iter().any(|existing| existing == &name) || current.len() >= FOLDER_ORDER_LIMIT {
            return None;
        }
        let mut next = current.clone();
        next.push(name);
        let now_epoch = Utc::now().timestamp().max(0) as u64;
        let next_rev = st.revision.saturating_add(1).max(now_epoch);
        persist_folder_order(&self.state_dir, Some(&next), next_rev).ok()?;
        let _ = self.store.set_folder_order(&next);
        st.order = Some(next.clone());
        st.revision = next_rev;
        Some((next, next_rev))
    }

    pub fn list_surfaces(&self) -> (Vec<Surface>, u64) {
        let st = self.surfaces.lock();
        (st.surfaces.clone(), st.revision)
    }

    pub fn create_surface(&self, body: Value) -> Result<Surface, (StatusCode, String)> {
        let obj = body.as_object().ok_or((StatusCode::UNPROCESSABLE_ENTITY, "request body must be a JSON object".into()))?;
        let kind = obj.get("kind").and_then(|v| v.as_str()).ok_or((StatusCode::UNPROCESSABLE_ENTITY, "kind must be 'terminal' or 'browser'".into()))?;
        if kind != "terminal" && kind != "browser" {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "kind must be 'terminal' or 'browser'".into()));
        }
        if kind == "terminal" {
            if obj.get("url").is_some_and(|v| !v.is_null()) || obj.get("page_title").is_some_and(|v| !v.is_null()) {
                return Err((StatusCode::UNPROCESSABLE_ENTITY, "Terminal tabs do not accept url or page_title".into()));
            }
        } else if obj.get("cwd").is_some_and(|v| !v.is_null()) {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "Browser tabs do not accept cwd".into()));
        }

        let folder = validate_opt_str_field(obj.get("folder"), "folder", MAX_SURFACE_FOLDER_CHARS)?.unwrap_or_else(|| "General".into());
        let cwd = if kind == "terminal" { validate_opt_str_field(obj.get("cwd"), "cwd", MAX_SURFACE_CWD_CHARS)? } else { None };
        let url = if kind == "browser" { validate_opt_url_field(obj.get("url"))? } else { None };

        let prefix = if kind == "terminal" { "term_" } else { "browser_" };
        let hex16 = &Uuid::new_v4().simple().to_string()[..16];
        let now = Utc::now().to_rfc3339();
        let surface = Surface {
            id: format!("{}{}", prefix, hex16),
            kind: kind.to_string(),
            name: None,
            folder,
            cwd,
            url,
            page_title: None,
            created_at: now.clone(),
            updated_at: now,
        };

        let mut st = self.surfaces.lock();
        if st.surfaces.len() >= SURFACE_LIMIT {
            return Err((StatusCode::BAD_REQUEST, format!("At most {} tabs can be open at once.", SURFACE_LIMIT)));
        }
        let next_rev = st.revision.saturating_add(1);
        let mut next_list = st.surfaces.clone();
        next_list.push(surface.clone());
        persist_surfaces(&self.state_dir, &next_list, next_rev)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to persist surfaces: {}", e)))?;
        let _ = self.store.upsert_surface(&surface);
        st.surfaces = next_list;
        st.revision = next_rev;
        Ok(surface)
    }

    pub fn patch_surface(&self, surface_id: &str, body: Value) -> Result<Surface, (StatusCode, String)> {
        let obj = body.as_object().ok_or((StatusCode::UNPROCESSABLE_ENTITY, "request body must be a JSON object".into()))?;
        if obj.contains_key("cwd") {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "cwd cannot be modified after surface creation".into()));
        }
        if obj.contains_key("kind") || obj.contains_key("id") {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "kind and id are immutable".into()));
        }

        let mut st = self.surfaces.lock();
        let idx = st.surfaces.iter().position(|s| s.id == surface_id).ok_or((StatusCode::NOT_FOUND, "surface not found".into()))?;
        let mut updated = st.surfaces[idx].clone();
        if updated.kind == "terminal" && (obj.get("url").is_some_and(|v| !v.is_null()) || obj.get("page_title").is_some_and(|v| !v.is_null())) {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, "Terminal tabs do not accept url or page_title".into()));
        }
        if let Some(v) = obj.get("folder") {
            updated.folder = validate_opt_str_field(Some(v), "folder", MAX_SURFACE_FOLDER_CHARS)?.unwrap_or_else(|| "General".into());
        }
        if let Some(v) = obj.get("name") {
            updated.name = validate_opt_str_field(Some(v), "name", MAX_SURFACE_NAME_CHARS)?;
        }
        if let Some(v) = obj.get("url") {
            updated.url = validate_opt_url_field(Some(v))?;
        }
        if let Some(v) = obj.get("page_title") {
            updated.page_title = validate_opt_str_field(Some(v), "page_title", MAX_SURFACE_PAGE_TITLE_CHARS)?;
        }
        updated.updated_at = Utc::now().to_rfc3339();

        let next_rev = st.revision.saturating_add(1);
        let mut next_list = st.surfaces.clone();
        next_list[idx] = updated.clone();
        persist_surfaces(&self.state_dir, &next_list, next_rev)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to persist surfaces: {}", e)))?;
        let _ = self.store.upsert_surface(&updated);
        st.surfaces = next_list;
        st.revision = next_rev;
        Ok(updated)
    }

    pub fn delete_surface(&self, surface_id: &str) -> Result<(), (StatusCode, String)> {
        let mut st = self.surfaces.lock();
        let idx = st.surfaces.iter().position(|s| s.id == surface_id).ok_or((StatusCode::NOT_FOUND, "surface not found".into()))?;
        let mut next_list = st.surfaces.clone();
        next_list.remove(idx);
        let next_rev = st.revision.saturating_add(1);
        persist_surfaces(&self.state_dir, &next_list, next_rev)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to persist surfaces: {}", e)))?;
        st.surfaces = next_list;
        st.revision = next_rev;
        drop(st);
        self.store.close_pty(surface_id);
        let _ = self.store.delete_surface(surface_id);
        Ok(())
    }

    pub fn reorder_surfaces(&self, ids: Vec<String>) -> Result<(Vec<Surface>, u64), (StatusCode, String)> {
        if ids.is_empty() || ids.len() > SURFACE_LIMIT {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("ids must contain between 1 and {} surface ids", SURFACE_LIMIT)));
        }
        let mut seen = HashSet::with_capacity(ids.len());
        for id in &ids {
            if !seen.insert(id.as_str()) {
                return Err((StatusCode::BAD_REQUEST, "duplicate surface id".into()));
            }
        }
        let mut st = self.surfaces.lock();
        let by_id: HashMap<&str, Surface> = st.surfaces.iter().map(|s| (s.id.as_str(), s.clone())).collect();
        for id in &ids {
            if !by_id.contains_key(id.as_str()) {
                return Err((StatusCode::NOT_FOUND, "surface not found".into()));
            }
        }
        let mut listed = ids.iter();
        let mut reordered = Vec::with_capacity(st.surfaces.len());
        let mut changed = false;
        for existing in &st.surfaces {
            if seen.contains(existing.id.as_str()) {
                let replacement_id = listed.next().expect("checked equal cardinality");
                if replacement_id != &existing.id {
                    changed = true;
                }
                reordered.push(by_id[replacement_id.as_str()].clone());
            } else {
                reordered.push(existing.clone());
            }
        }
        if changed {
            let next_rev = st.revision.saturating_add(1);
            persist_surfaces(&self.state_dir, &reordered, next_rev)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("failed to persist surfaces: {}", e)))?;
            st.surfaces = reordered;
            st.revision = next_rev;
        }
        Ok((st.surfaces.clone(), st.revision))
    }
}

pub fn remember_folder(store: &Arc<ServerStore>, folder: Option<&str>) -> Option<(Vec<String>, u64)> {
    SurfacesFoldersStore::from_store(store.clone()).remember_folder(folder)
}

pub fn normalize_folder_order(values: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in values {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() >= FOLDER_ORDER_LIMIT {
                break;
            }
        }
    }
    out
}

pub fn validate_surface_url(raw: &str) -> Result<Option<String>, (StatusCode, String)> {
    if raw.contains('\0') {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "url cannot contain null bytes".into()));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_SURFACE_URL_CHARS {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("url exceeds {} characters", MAX_SURFACE_URL_CHARS)));
    }
    if trimmed.chars().any(|c| (c as u32) < 0x20 || (c as u32) == 0x7f) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "url contains invalid control characters".into()));
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok(Some("about:blank".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower.strip_prefix("http://").or_else(|| lower.strip_prefix("https://"))
        .ok_or((StatusCode::UNPROCESSABLE_ENTITY, "url must use http://, https://, or about:blank".into()))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, "url must include a valid host".into()));
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_opt_str_field(val: Option<&Value>, field: &str, max_chars: usize) -> Result<Option<String>, (StatusCode, String)> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.contains('\0') {
                return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("{} cannot contain null bytes", field)));
            }
            let trimmed = s.trim();
            if trimmed.chars().count() > max_chars {
                return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("{} exceeds {} characters", field, max_chars)));
            }
            Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
        }
        Some(_) => Err((StatusCode::UNPROCESSABLE_ENTITY, format!("{} must be a string or null", field))),
    }
}

fn validate_opt_url_field(val: Option<&Value>) -> Result<Option<String>, (StatusCode, String)> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => validate_surface_url(s),
        Some(_) => Err((StatusCode::UNPROCESSABLE_ENTITY, "url must be a string or null".into())),
    }
}

fn load_folder_order_from_disk(state_dir: &FsPath) -> FolderOrderState {
    let Ok(text) = std::fs::read_to_string(state_dir.join("folder_order.json")) else {
        return FolderOrderState { order: None, revision: 0 };
    };
    let Ok(parsed) = serde_json::from_str::<PersistedFolderOrder>(&text) else {
        return FolderOrderState { order: None, revision: 0 };
    };
    let Some(order) = parsed.order else {
        return FolderOrderState { order: None, revision: 0 };
    };
    let now_epoch = Utc::now().timestamp().max(0) as u64;
    let revision = now_epoch.max(parsed.revision.saturating_add(1));
    FolderOrderState { order: Some(normalize_folder_order(&order)), revision }
}

fn persist_folder_order(state_dir: &FsPath, order: Option<&[String]>, revision: u64) -> std::io::Result<()> {
    atomic_write_json(&state_dir.join("folder_order.json"), &PersistedFolderOrder { order: order.map(|s| s.to_vec()), revision })
}

fn load_surfaces_from_disk(state_dir: &FsPath, store: &ServerStore) -> SurfacesState {
    if let Ok(text) = std::fs::read_to_string(state_dir.join("surfaces.json")) {
        if let Ok(parsed) = serde_json::from_str::<PersistedSurfaces>(&text) {
            return SurfacesState { surfaces: parsed.surfaces, revision: parsed.revision };
        }
    }
    let existing = store.list_surfaces().unwrap_or_default();
    SurfacesState { revision: if existing.is_empty() { 0 } else { 1 }, surfaces: existing }
}

fn persist_surfaces(state_dir: &FsPath, surfaces: &[Surface], revision: u64) -> std::io::Result<()> {
    atomic_write_json(&state_dir.join("surfaces.json"), &PersistedSurfaces { surfaces: surfaces.to_vec(), revision })
}

// --- Shared crate-internal HTTP & persistence helpers ---

pub(crate) fn atomic_write_json<T: Serialize>(path: &FsPath, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn sanitize_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

pub fn default_state_dir(store: &ServerStore) -> PathBuf {
    if let Ok(env_dir) = std::env::var("AGENTSDOCK_STATE_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::temp_dir().join("agentsdock-server-state").join(store.server_identity())
}

pub(crate) fn json_error(status: StatusCode, detail: impl Serialize) -> Response {
    (status, Json(serde_json::json!({ "detail": detail }))).into_response()
}

pub(crate) fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(tok) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    for name in ["x-agentsdock-token", "x-zenithdock-token"] {
        if let Some(tok) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub(crate) fn check_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if !store.has_auth_token() {
        return Ok(());
    }
    if store.authorize_token(extract_token(headers).as_deref()) {
        Ok(())
    } else {
        Err(json_error(StatusCode::UNAUTHORIZED, "Unauthorized"))
    }
}

/// Paginates through `ServerStore::load_events_page` with no 2000-event cap and returns all events ascending.
pub(crate) fn load_all_events_asc(store: &ServerStore, session_id: &str) -> anyhow::Result<Vec<Event>> {
    const CHUNK: usize = 1000;
    let mut chunks: Vec<Vec<Event>> = Vec::new();
    let mut before: Option<i64> = None;
    loop {
        let page = store.load_events_page(session_id, 0, before, CHUNK)?;
        if page.is_empty() {
            break;
        }
        let first_seq = page.first().map(|e| e.seq).unwrap_or(0);
        let len = page.len();
        chunks.push(page);
        if len < CHUNK || before == Some(first_seq) {
            break;
        }
        before = Some(first_seq);
    }
    chunks.reverse();
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for chunk in chunks {
        out.extend(chunk);
    }
    Ok(out)
}

#[derive(Deserialize)]
struct FolderOrderBody {
    order: Vec<String>,
}

#[derive(Deserialize)]
struct SurfaceOrderBody {
    ids: Vec<String>,
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let state_dir = default_state_dir(&store);
    router_with_state_dir(store, state_dir)
}

pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router {
    router_with_state(Arc::new(SurfacesFoldersStore::new(store, state_dir)))
}

pub fn router_with_state(state: Arc<SurfacesFoldersStore>) -> Router {
    Router::new()
        .route("/api/folders/order", get(get_folder_order).put(put_folder_order))
        .route("/api/surfaces", get(list_surfaces).post(create_surface))
        .route("/api/surfaces/order", put(reorder_surfaces))
        .route("/api/surfaces/:surface_id", patch(patch_surface).delete(delete_surface))
        .with_state(state)
}

async fn get_folder_order(State(st): State<Arc<SurfacesFoldersStore>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let (order, revision) = st.get_folder_order();
    Json(serde_json::json!({ "order": order, "revision": revision })).into_response()
}

async fn put_folder_order(
    State(st): State<Arc<SurfacesFoldersStore>>,
    headers: HeaderMap,
    payload: Result<Json<FolderOrderBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.put_folder_order(body.order) {
        Ok((order, revision)) => Json(serde_json::json!({ "order": order, "revision": revision })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn list_surfaces(State(st): State<Arc<SurfacesFoldersStore>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let (surfaces, revision) = st.list_surfaces();
    Json(serde_json::json!({ "surfaces": surfaces, "revision": revision })).into_response()
}

async fn create_surface(
    State(st): State<Arc<SurfacesFoldersStore>>,
    headers: HeaderMap,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.create_surface(body) {
        Ok(surface) => Json(serde_json::json!({ "surface": surface })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn patch_surface(
    State(st): State<Arc<SurfacesFoldersStore>>,
    Path(surface_id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.patch_surface(&surface_id, body) {
        Ok(surface) => Json(serde_json::json!({ "surface": surface })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn delete_surface(State(st): State<Arc<SurfacesFoldersStore>>, Path(surface_id): Path<String>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    match st.delete_surface(&surface_id) {
        Ok(()) => Json(serde_json::json!({ "deleted": true })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn reorder_surfaces(
    State(st): State<Arc<SurfacesFoldersStore>>,
    headers: HeaderMap,
    payload: Result<Json<SurfaceOrderBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.reorder_surfaces(body.ids) {
        Ok((surfaces, revision)) => Json(serde_json::json!({ "surfaces": surfaces, "revision": revision })).into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> (Arc<ServerStore>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.sqlite3");
        (Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap()), dir)
    }

    async fn spawn_app(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn folder_order_unset_sentinel_noop_cap_restart_floor_and_remember() {
        let (store, dir) = test_store();
        let st = Arc::new(SurfacesFoldersStore::new(store.clone(), dir.path().to_path_buf()));
        let base = spawn_app(router_with_state(st.clone())).await;
        let client = reqwest::Client::new();

        let body: Value = client.get(format!("{}/api/folders/order", base)).send().await.unwrap().json().await.unwrap();
        assert!(body["order"].is_null());
        assert_eq!(body["revision"], 0);
        assert!(st.remember_folder(Some("Work")).is_none());

        let body: Value = client.put(format!("{}/api/folders/order", base))
            .json(&serde_json::json!({"order": ["  Alpha ", "", "   ", "Beta", "Alpha"]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(body["order"], serde_json::json!(["Alpha", "Beta"]));
        let rev1 = body["revision"].as_u64().unwrap();
        assert!(rev1 > 0);

        let body: Value = client.put(format!("{}/api/folders/order", base))
            .json(&serde_json::json!({"order": ["Alpha", "Beta"]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(body["revision"].as_u64().unwrap(), rev1);

        let huge: Vec<String> = (0..1001).map(|i| format!("f{}", i)).collect();
        let resp = client.put(format!("{}/api/folders/order", base)).json(&serde_json::json!({"order": huge})).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);

        let (order2, rev2) = st.remember_folder(Some("  Gamma ")).unwrap();
        assert_eq!(order2, vec!["Alpha", "Beta", "Gamma"]);
        assert!(rev2 > rev1);
        assert!(st.remember_folder(Some("Gamma")).is_none());

        let restarted = SurfacesFoldersStore::new(store, dir.path().to_path_buf());
        let (loaded_order, loaded_rev) = restarted.get_folder_order();
        assert_eq!(loaded_order, Some(vec!["Alpha".into(), "Beta".into(), "Gamma".into()]));
        assert!(loaded_rev >= rev2 + 1);
    }

    #[tokio::test]
    async fn surfaces_validation_patch_delete_and_slot_preserving_partial_reorder() {
        let (store, dir) = test_store();
        let base = spawn_app(router_with_state_dir(store, dir.path().to_path_buf())).await;
        let client = reqwest::Client::new();

        for bad in [
            serde_json::json!({"kind": "editor"}),
            serde_json::json!({"kind": "terminal", "url": "https://example.com"}),
            serde_json::json!({"kind": "browser", "url": "javascript:alert(1)"}),
        ] {
            let r = client.post(format!("{}/api/surfaces", base)).json(&bad).send().await.unwrap();
            assert_eq!(r.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        }

        let mut ids = Vec::new();
        for payload in [
            serde_json::json!({"kind": "terminal", "folder": "F1", "cwd": "/tmp"}),
            serde_json::json!({"kind": "browser", "folder": "F2", "url": "https://a.example"}),
            serde_json::json!({"kind": "terminal", "folder": "F1"}),
            serde_json::json!({"kind": "browser", "folder": "F2", "url": "https://b.example"}),
        ] {
            let body: Value = client.post(format!("{}/api/surfaces", base)).json(&payload).send().await.unwrap().json().await.unwrap();
            ids.push(body["surface"]["id"].as_str().unwrap().to_string());
        }
        assert!(ids[0].starts_with("term_") && ids[0].len() == 21);
        assert!(ids[1].starts_with("browser_") && ids[1].len() == 24);

        assert_eq!(client.patch(format!("{}/api/surfaces/{}", base, ids[0])).json(&serde_json::json!({"url": "https://nope.example"})).send().await.unwrap().status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(client.patch(format!("{}/api/surfaces/{}", base, ids[0])).json(&serde_json::json!({"cwd": "/var"})).send().await.unwrap().status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = client.patch(format!("{}/api/surfaces/{}", base, ids[0])).json(&serde_json::json!({"folder": "   ", "name": "Shell 1"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(body["surface"]["folder"], "General");
        assert_eq!(body["surface"]["name"], "Shell 1");

        let body: Value = client.put(format!("{}/api/surfaces/order", base)).json(&serde_json::json!({"ids": [&ids[3], &ids[1]]})).send().await.unwrap().json().await.unwrap();
        let got: Vec<String> = body["surfaces"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(got, vec![ids[0].clone(), ids[3].clone(), ids[2].clone(), ids[1].clone()]);

        assert_eq!(client.put(format!("{}/api/surfaces/order", base)).json(&serde_json::json!({"ids": [&ids[0], &ids[0]]})).send().await.unwrap().status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(client.put(format!("{}/api/surfaces/order", base)).json(&serde_json::json!({"ids": ["term_0000000000000000"]})).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);

        let body: Value = client.delete(format!("{}/api/surfaces/{}", base, ids[0])).send().await.unwrap().json().await.unwrap();
        assert_eq!(body["deleted"], true);
        assert_eq!(client.delete(format!("{}/api/surfaces/{}", base, ids[0])).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);
    }
}
