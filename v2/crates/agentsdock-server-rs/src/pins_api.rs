use crate::auth_extractors::{HasServerStore, PlainHttpAuth};
use crate::store::ServerStore;
use crate::surfaces_folders::{
    atomic_write_json, default_state_dir, json_error, sanitize_segment,
};
use agentsdock_proto::{Event, PinnedItem};
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, ETAG, IF_MATCH};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use tokio::sync::broadcast;

pub const MAX_TIMELINE_PINS_PER_SESSION: usize = 100;
pub const MAX_TIMELINE_PIN_REFERENCE_CHARS: usize = 256;
pub const MAX_TIMELINE_PIN_TITLE_CHARS: usize = 1000;
pub const MAX_TIMELINE_PIN_SUBTITLE_CHARS: usize = 2000;
pub const MAX_TIMELINE_PIN_BODY_CHARS: usize = 24_000;
pub const MAX_TIMELINE_PIN_FILENAME_CHARS: usize = 4096;
pub const MAX_TIMELINE_PIN_CONTENT_TYPE_CHARS: usize = 512;

fn serialize_opt_str_as_empty<S: serde::Serializer>(val: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(val.as_deref().unwrap_or(""))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimelinePin {
    pub id: String,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    pub kind: String, // "message" | "file"
    #[serde(rename = "eventId", skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(rename = "fileId", skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(rename = "fileSessionId", skip_serializing_if = "Option::is_none")]
    pub file_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, serialize_with = "serialize_opt_str_as_empty")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelinePinsBroadcast {
    #[serde(rename = "type")]
    pub event_type: String,
    pub session_id: String,
    pub revision: u64,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPinCollection {
    schema_version: u32,
    revision: u64,
    updated_at: Option<String>,
    pins: Vec<TimelinePin>,
}

#[derive(Debug, Clone)]
pub struct PinStateSnapshot {
    pub pins: Vec<TimelinePin>,
    pub revision: u64,
    pub updated_at: Option<String>,
}

pub struct PinsStore {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    broadcast_tx: broadcast::Sender<TimelinePinsBroadcast>,
}

impl HasServerStore for Arc<PinsStore> {
    fn server_store(&self) -> &ServerStore {
        self.store.as_ref()
    }
}

impl PinsStore {
    pub fn new(store: Arc<ServerStore>, state_dir: PathBuf) -> Self {
        let (broadcast_tx, _) = broadcast::channel(256);
        Self { store, state_dir, locks: Mutex::new(HashMap::new()), broadcast_tx }
    }

    pub fn from_store(store: Arc<ServerStore>) -> Self {
        let state_dir = default_state_dir(&store);
        Self::new(store, state_dir)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TimelinePinsBroadcast> {
        self.broadcast_tx.subscribe()
    }

    fn session_lock(&self, session_id: &str) -> Arc<Mutex<()>> {
        self.locks.lock().entry(session_id.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    fn pins_file(&self, session_id: &str) -> PathBuf {
        self.state_dir.join("sessions").join(sanitize_segment(session_id)).join("pins.json")
    }

    fn read_state(&self, session_id: &str) -> PinStateSnapshot {
        if let Ok(text) = std::fs::read_to_string(self.pins_file(session_id)) {
            if let Ok(mut parsed) = serde_json::from_str::<PersistedPinCollection>(&text) {
                sort_pins(&mut parsed.pins);
                return PinStateSnapshot { pins: parsed.pins, revision: parsed.revision, updated_at: parsed.updated_at };
            }
        }
        let mut pins: Vec<TimelinePin> = self.store.list_pins(session_id).unwrap_or_default().into_iter().map(pin_from_legacy).collect();
        sort_pins(&mut pins);
        PinStateSnapshot { revision: 0, updated_at: None, pins }
    }

    fn write_state(&self, session_id: &str, snap: &PinStateSnapshot) -> std::io::Result<()> {
        let mut sorted = snap.pins.clone();
        sort_pins(&mut sorted);
        let payload = PersistedPinCollection {
            schema_version: 1,
            revision: snap.revision,
            updated_at: snap.updated_at.clone(),
            pins: sorted,
        };
        atomic_write_json(&self.pins_file(session_id), &payload)
    }

    fn sync_legacy_pins(&self, session_id: &str, prev: &[TimelinePin], next: &[TimelinePin]) {
        let next_ids: HashSet<&str> = next.iter().map(|p| p.id.as_str()).collect();
        for old in prev {
            if !next_ids.contains(old.id.as_str()) {
                let _ = self.store.delete_pin(session_id, &old.id);
            }
        }
        for pin in next {
            let _ = self.store.upsert_pin(&pin_to_legacy(pin));
        }
    }

    fn emit_changed(&self, session_id: &str, snap: &PinStateSnapshot) {
        if session_id.is_empty() || session_id.len() > 128 {
            return;
        }
        let updated_at = snap.updated_at.as_deref().filter(|s| s.len() <= 80).map(ToString::to_string);
        let _ = self.broadcast_tx.send(TimelinePinsBroadcast {
            event_type: "timeline_pins_changed".into(),
            session_id: session_id.to_string(),
            revision: snap.revision,
            updated_at,
        });
    }

    fn require_session(&self, session_id: &str) -> Result<(), Response> {
        match self.store.get_session(session_id) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(json_error(StatusCode::NOT_FOUND, "session not found")),
            Err(e) => Err(json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        }
    }

    fn validate_pin(&self, session_id: &str, raw: PinInput, expected_id: Option<&str>) -> Result<TimelinePin, Response> {
        let kind = raw.kind.trim().to_ascii_lowercase();
        if kind != "message" && kind != "file" {
            return Err(json_error(StatusCode::UNPROCESSABLE_ENTITY, "pin kind must be 'message' or 'file'"));
        }
        if raw.session_id.as_deref().is_some_and(|s| !s.is_empty() && s != session_id) {
            return Err(mismatch_error("Pin sessionId must match the request session."));
        }
        let (canonical_id, event_id, file_id) = if kind == "message" {
            let ev_id = raw.event_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .or_else(|| raw.id.as_deref().and_then(|id| id.strip_prefix("message:")))
                .ok_or_else(|| json_error(StatusCode::UNPROCESSABLE_ENTITY, "message pin requires eventId"))?
                .to_string();
            validate_ref_token(&ev_id, "eventId")?;
            if !session_has_event(&self.store, session_id, &ev_id) {
                return Err(json_error(StatusCode::NOT_FOUND, "message event not found in session"));
            }
            (format!("message:{}", ev_id), Some(ev_id), None)
        } else {
            let f_id = raw.file_id.as_deref().map(str::trim).filter(|s| !s.is_empty())
                .or_else(|| raw.id.as_deref().and_then(|id| id.strip_prefix("file:")))
                .ok_or_else(|| json_error(StatusCode::UNPROCESSABLE_ENTITY, "file pin requires fileId"))?
                .to_string();
            validate_ref_token(&f_id, "fileId")?;
            if !session_owns_file(&self.store, &self.state_dir, session_id, &f_id) {
                return Err(json_error(StatusCode::NOT_FOUND, "file not found in session"));
            }
            (format!("file:{}", f_id), None, Some(f_id))
        };

        if raw.id.as_deref().is_some_and(|id| !id.is_empty() && id != canonical_id) {
            return Err(mismatch_error("Pin id must match its kind and target reference."));
        }
        if expected_id.is_some_and(|pid| pid != canonical_id) {
            return Err(mismatch_error("Pin identity must match the request chat and item path."));
        }

        let created_at = raw.created_at.unwrap_or_else(|| Utc::now().timestamp_millis());
        Ok(TimelinePin {
            id: canonical_id,
            session_id: session_id.to_string(),
            kind: kind.clone(),
            event_id,
            file_id,
            file_session_id: (kind == "file").then(|| session_id.to_string()),
            filename: truncate_opt(raw.filename, MAX_TIMELINE_PIN_FILENAME_CHARS),
            content_type: truncate_opt(raw.content_type, MAX_TIMELINE_PIN_CONTENT_TYPE_CHARS),
            path: truncate_opt(raw.path, MAX_TIMELINE_PIN_FILENAME_CHARS),
            source_path: truncate_opt(raw.source_path, MAX_TIMELINE_PIN_FILENAME_CHARS),
            title: truncate_opt(raw.title, MAX_TIMELINE_PIN_TITLE_CHARS),
            subtitle: if kind == "file" { None } else { truncate_opt(raw.subtitle, MAX_TIMELINE_PIN_SUBTITLE_CHARS) },
            body: if kind == "file" { None } else { truncate_opt(raw.body, MAX_TIMELINE_PIN_BODY_CHARS) },
            created_at,
        })
    }

    pub fn get_pins(&self, session_id: &str) -> Result<PinStateSnapshot, Response> {
        self.require_session(session_id)?;
        let lock = self.session_lock(session_id);
        let _g = lock.lock();
        Ok(self.read_state(session_id))
    }

    pub fn replace_pins(&self, session_id: &str, inputs: Vec<PinInput>, expected_revision: Option<u64>) -> Result<PinStateSnapshot, Response> {
        self.require_session(session_id)?;
        let expected = expected_revision.ok_or_else(|| revision_required_error("Updating pinned items requires an If-Match revision header."))?;
        if inputs.len() > MAX_TIMELINE_PINS_PER_SESSION {
            return Err(limit_reached_error());
        }
        let lock = self.session_lock(session_id);
        let _g = lock.lock();
        let current = self.read_state(session_id);
        if expected != current.revision {
            return Err(revision_conflict_response(&current));
        }
        let mut dedup: BTreeMap<String, TimelinePin> = BTreeMap::new();
        for inp in inputs {
            let pin = self.validate_pin(session_id, inp, None)?;
            dedup.insert(pin.id.clone(), pin);
        }
        if dedup.len() > MAX_TIMELINE_PINS_PER_SESSION {
            return Err(limit_reached_error());
        }
        let mut next_pins: Vec<TimelinePin> = dedup.into_values().collect();
        sort_pins(&mut next_pins);
        if next_pins == current.pins {
            return Ok(current);
        }
        let next = PinStateSnapshot { pins: next_pins, revision: current.revision.saturating_add(1), updated_at: Some(Utc::now().to_rfc3339()) };
        self.write_state(session_id, &next).map_err(|e| json_error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        self.sync_legacy_pins(session_id, &current.pins, &next.pins);
        self.emit_changed(session_id, &next);
        Ok(next)
    }

    pub fn upsert_single_pin(&self, session_id: &str, item_id: &str, input: PinInput, expected_revision: Option<u64>) -> Result<PinStateSnapshot, Response> {
        self.require_session(session_id)?;
        let pin = self.validate_pin(session_id, input, Some(item_id))?;
        let lock = self.session_lock(session_id);
        let _g = lock.lock();
        let current = self.read_state(session_id);
        if expected_revision.is_some_and(|exp| exp != current.revision) {
            return Err(revision_conflict_response(&current));
        }
        let mut map: BTreeMap<String, TimelinePin> = current.pins.iter().cloned().map(|p| (p.id.clone(), p)).collect();
        if map.get(&pin.id) == Some(&pin) {
            return Ok(current);
        }
        if !map.contains_key(&pin.id) && map.len() >= MAX_TIMELINE_PINS_PER_SESSION {
            return Err(limit_reached_error());
        }
        map.insert(pin.id.clone(), pin);
        let mut next_pins: Vec<TimelinePin> = map.into_values().collect();
        sort_pins(&mut next_pins);
        let next = PinStateSnapshot { pins: next_pins, revision: current.revision.saturating_add(1), updated_at: Some(Utc::now().to_rfc3339()) };
        self.write_state(session_id, &next).map_err(|e| json_error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        self.sync_legacy_pins(session_id, &current.pins, &next.pins);
        self.emit_changed(session_id, &next);
        Ok(next)
    }

    pub fn delete_single_pin(&self, session_id: &str, item_id: &str, expected_revision: Option<u64>) -> Result<PinStateSnapshot, Response> {
        if !is_valid_pin_item_id(item_id) {
            return Err(json_error(StatusCode::NOT_FOUND, "pinned item not found"));
        }
        let expected = expected_revision.ok_or_else(|| revision_required_error("Unpin requires the current pinned-items revision."))?;
        self.require_session(session_id)?;
        let lock = self.session_lock(session_id);
        let _g = lock.lock();
        let current = self.read_state(session_id);
        if expected != current.revision {
            return Err(revision_conflict_response(&current));
        }
        let mut next_pins = current.pins.clone();
        next_pins.retain(|p| p.id != item_id);
        if next_pins.len() == current.pins.len() {
            return Ok(current);
        }
        let next = PinStateSnapshot { pins: next_pins, revision: current.revision.saturating_add(1), updated_at: Some(Utc::now().to_rfc3339()) };
        self.write_state(session_id, &next).map_err(|e| json_error(StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        self.sync_legacy_pins(session_id, &current.pins, &next.pins);
        self.emit_changed(session_id, &next);
        Ok(next)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PinInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, rename = "sessionId", alias = "session_id")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default, rename = "eventId", alias = "event_id")]
    pub event_id: Option<String>,
    #[serde(default, rename = "fileId", alias = "file_id")]
    pub file_id: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default, rename = "createdAt", alias = "created_at")]
    pub created_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ReplacePinsBody {
    pins: Vec<PinInput>,
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let state_dir = default_state_dir(&store);
    router_with_state_dir(store, state_dir)
}

pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router {
    router_with_state(Arc::new(PinsStore::new(store, state_dir)))
}

pub fn router_with_state(state: Arc<PinsStore>) -> Router {
    Router::new()
        .route("/api/sessions/:session_id/pins", get(get_pins).put(put_pins))
        .route("/api/sessions/:session_id/pins/:pin_id", put(put_single_pin).post(put_single_pin).delete(delete_single_pin))
        .with_state(state)
}

async fn get_pins(_auth: PlainHttpAuth, State(st): State<Arc<PinsStore>>, Path(session_id): Path<String>) -> Response {
    match st.get_pins(&session_id) { Ok(snap) => pin_state_response(&snap), Err(resp) => resp }
}

async fn put_pins(
    _auth: PlainHttpAuth,
    State(st): State<Arc<PinsStore>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<ReplacePinsBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let expected = match parse_if_match(&headers) { Ok(v) => v, Err(resp) => return resp };
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.replace_pins(&session_id, body.pins, expected) { Ok(snap) => pin_state_response(&snap), Err(resp) => resp }
}

async fn put_single_pin(
    _auth: PlainHttpAuth,
    State(st): State<Arc<PinsStore>>,
    Path((session_id, pin_id)): Path<(String, String)>,
    headers: HeaderMap,
    payload: Result<Json<PinInput>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let expected = match parse_if_match(&headers) { Ok(v) => v, Err(resp) => return resp };
    let Json(body) = match payload { Ok(p) => p, Err(e) => return json_error(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()) };
    match st.upsert_single_pin(&session_id, &pin_id, body, expected) { Ok(snap) => pin_state_response(&snap), Err(resp) => resp }
}

async fn delete_single_pin(
    _auth: PlainHttpAuth,
    State(st): State<Arc<PinsStore>>,
    Path((session_id, pin_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let expected = match parse_if_match(&headers) { Ok(v) => v, Err(resp) => return resp };
    match st.delete_single_pin(&session_id, &pin_id, expected) { Ok(snap) => pin_state_response(&snap), Err(resp) => resp }
}

fn pin_state_headers(snap: &PinStateSnapshot) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let rev = snap.revision.to_string();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{}\"", rev)) { headers.insert(ETAG, etag); }
    if let Ok(v) = HeaderValue::from_str(&rev) { headers.insert(HeaderName::from_static("x-agentsdock-pins-revision"), v); }
    headers
}

fn pin_state_response(snap: &PinStateSnapshot) -> Response {
    let body = serde_json::json!({ "pins": snap.pins, "revision": snap.revision, "updatedAt": snap.updated_at, "capabilityVersion": 1 });
    (StatusCode::OK, pin_state_headers(snap), Json(body)).into_response()
}

fn revision_conflict_response(snap: &PinStateSnapshot) -> Response {
    let body = serde_json::json!({
        "detail": { "code": "pin_revision_conflict", "pins": snap.pins, "revision": snap.revision, "updatedAt": snap.updated_at, "capabilityVersion": 1 }
    });
    (StatusCode::CONFLICT, pin_state_headers(snap), Json(body)).into_response()
}

fn revision_required_error(msg: &str) -> Response {
    json_error(StatusCode::PRECONDITION_REQUIRED, serde_json::json!({ "code": "pin_revision_required", "message": msg }))
}

fn mismatch_error(msg: &str) -> Response {
    json_error(StatusCode::CONFLICT, serde_json::json!({ "code": "pin_identity_mismatch", "message": msg }))
}

fn limit_reached_error() -> Response {
    json_error(StatusCode::CONFLICT, serde_json::json!({
        "code": "pin_limit_reached",
        "message": format!("A chat can have at most {} pinned items.", MAX_TIMELINE_PINS_PER_SESSION),
    }))
}

pub fn parse_if_match(headers: &HeaderMap) -> Result<Option<u64>, Response> {
    let Some(raw) = headers.get(IF_MATCH) else { return Ok(None); };
    let s = raw.to_str().map_err(|_| json_error(StatusCode::BAD_REQUEST, "If-Match must be valid ASCII"))?.trim();
    if s.starts_with("W/") {
        return Err(json_error(StatusCode::BAD_REQUEST, "If-Match must use a strong pin revision"));
    }
    let clean = s.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(s);
    if clean.is_empty() || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return Err(json_error(StatusCode::BAD_REQUEST, "If-Match must be one pin revision"));
    }
    clean.parse::<u64>().map(Some).map_err(|_| json_error(StatusCode::BAD_REQUEST, "If-Match revision out of range"))
}

fn validate_ref_token(value: &str, field: &str) -> Result<(), Response> {
    if value.is_empty() || value.len() > MAX_TIMELINE_PIN_REFERENCE_CHARS {
        return Err(json_error(StatusCode::UNPROCESSABLE_ENTITY, format!("{} length is invalid", field)));
    }
    let b = value.as_bytes();
    if !b[0].is_ascii_alphanumeric() || !b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-')) {
        return Err(json_error(StatusCode::UNPROCESSABLE_ENTITY, format!("{} contains unsupported characters", field)));
    }
    Ok(())
}

pub fn is_valid_pin_item_id(item_id: &str) -> bool {
    let Some(rest) = item_id.strip_prefix("message:").or_else(|| item_id.strip_prefix("file:")) else { return false; };
    if rest.is_empty() || rest.len() > MAX_TIMELINE_PIN_REFERENCE_CHARS { return false; }
    let b = rest.as_bytes();
    b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

fn session_has_event(store: &ServerStore, session_id: &str, event_id: &str) -> bool {
    let mut before: Option<i64> = None;
    loop {
        let Ok(page) = store.load_events_page(session_id, 0, before, 500) else { return false; };
        if page.is_empty() { return false; }
        if page.iter().any(|ev| ev.id == event_id && (ev.session_id.is_empty() || ev.session_id == session_id)) { return true; }
        let first_seq = page.first().map(|e| e.seq).unwrap_or(0);
        if page.len() < 500 || before == Some(first_seq) { return false; }
        before = Some(first_seq);
    }
}

fn session_owns_file(store: &ServerStore, state_dir: &FsPath, session_id: &str, file_id: &str) -> bool {
    if store.list_files(session_id).unwrap_or_default().iter().any(|f| f.id == file_id && (f.session_id.is_empty() || f.session_id == session_id)) {
        return true;
    }
    if state_dir.join("sessions").join(sanitize_segment(session_id)).join("files").join(sanitize_segment(file_id)).join("meta.json").is_file() {
        return true;
    }
    let mut before: Option<i64> = None;
    loop {
        let Ok(page) = store.load_events_page(session_id, 0, before, 500) else { return false; };
        if page.is_empty() { return false; }
        if page.iter().any(|ev| event_contains_owned_file(ev, session_id, file_id)) { return true; }
        let first_seq = page.first().map(|e| e.seq).unwrap_or(0);
        if page.len() < 500 || before == Some(first_seq) { return false; }
        before = Some(first_seq);
    }
}

fn event_contains_owned_file(ev: &Event, session_id: &str, file_id: &str) -> bool {
    if ev.file_ids.iter().any(|id| id == file_id) { return true; }
    for key in ["file", "artifact"] {
        if let Some(obj) = ev.extra.get(key).and_then(|v| v.as_object()) {
            let id_ok = obj.get("id").and_then(|v| v.as_str()) == Some(file_id);
            let owner_ok = obj.get("session_id").and_then(|v| v.as_str()).map(|s| s.is_empty() || s == session_id).unwrap_or(true);
            if id_ok && owner_ok { return true; }
        }
    }
    false
}

fn sort_pins(pins: &mut [TimelinePin]) {
    pins.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
}

fn truncate_opt(value: Option<String>, max_chars: usize) -> Option<String> {
    value.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.chars().take(max_chars).collect())
    })
}

fn pin_from_legacy(p: PinnedItem) -> TimelinePin {
    let kind = p.kind.unwrap_or_else(|| if p.file_id.is_some() || p.id.starts_with("file:") { "file".into() } else { "message".into() });
    TimelinePin {
        id: p.id, session_id: p.session_id, kind, event_id: p.event_id, file_id: p.file_id, file_session_id: p.file_session_id,
        filename: p.filename, content_type: p.content_type, path: p.path, source_path: p.source_path,
        title: p.title, subtitle: p.subtitle, body: p.body, created_at: p.created_at.parse::<i64>().unwrap_or(0),
    }
}

fn pin_to_legacy(p: &TimelinePin) -> PinnedItem {
    PinnedItem {
        id: p.id.clone(), session_id: p.session_id.clone(), kind: Some(p.kind.clone()), event_id: p.event_id.clone(),
        event_seq: 0, file_id: p.file_id.clone(), file_session_id: p.file_session_id.clone(), filename: p.filename.clone(),
        content_type: p.content_type.clone(), path: p.path.clone(), source_path: p.source_path.clone(), title: p.title.clone(),
        subtitle: p.subtitle.clone(), body: p.body.clone(), label: p.title.clone().unwrap_or_default(),
        created_at: p.created_at.to_string(), extra: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;
    use serde_json::Value;

    async fn setup() -> (Arc<ServerStore>, Arc<PinsStore>, String, String, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pins.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let sess = store.create_session(None, "Chat".into(), Backend::Claude, None, None, None, None).unwrap();
        let ev = store.append_event(&sess.id, Event { event_type: "assistant_text".into(), text: Some("hello".into()), ..Default::default() }, 4096).unwrap();
        let pins = Arc::new(PinsStore::new(store.clone(), dir.path().to_path_buf()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router_with_state(pins.clone());
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        (store, pins, format!("http://{}", addr), sess.id, ev.id, dir)
    }

    #[tokio::test]
    async fn pins_if_match_428_409_ownership_and_broadcast() {
        let (_store, pins, base, sid, ev_id, _dir) = setup().await;
        let client = reqwest::Client::new();
        let mut rx = pins.subscribe();

        let resp = client.get(format!("{}/api/sessions/{}/pins", base, sid)).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers().get("etag").unwrap(), "\"0\"");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["revision"], 0);
        assert_eq!(body["capabilityVersion"], 1);

        let pin_payload = serde_json::json!({
            "pins": [{ "id": format!("message:{}", ev_id), "sessionId": sid, "kind": "message", "eventId": ev_id, "title": "Pinned", "body": "hello", "createdAt": 1700000000000i64 }]
        });
        let resp = client.put(format!("{}/api/sessions/{}/pins", base, sid)).json(&pin_payload).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::PRECONDITION_REQUIRED);

        let resp = client.put(format!("{}/api/sessions/{}/pins", base, sid)).header("if-match", "\"99\"").json(&pin_payload).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(resp.headers().get("etag").unwrap(), "\"0\"");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["detail"]["code"], "pin_revision_conflict");

        let bad = serde_json::json!({ "pins": [{ "id": "message:evt_missing", "sessionId": sid, "kind": "message", "eventId": "evt_missing", "createdAt": 1 }] });
        assert_eq!(client.put(format!("{}/api/sessions/{}/pins", base, sid)).header("if-match", "\"0\"").json(&bad).send().await.unwrap().status(), reqwest::StatusCode::NOT_FOUND);

        let resp = client.put(format!("{}/api/sessions/{}/pins", base, sid)).header("if-match", "\"0\"").json(&pin_payload).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers().get("etag").unwrap(), "\"1\"");
        let bcast = rx.try_recv().unwrap();
        assert_eq!(bcast.event_type, "timeline_pins_changed");
        assert_eq!(bcast.revision, 1);

        let resp = client.delete(format!("{}/api/sessions/{}/pins/message:{}", base, sid, ev_id)).header("if-match", "\"1\"").send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers().get("etag").unwrap(), "\"2\"");
    }
}
