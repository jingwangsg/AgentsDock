use crate::files_api::rfc5987_content_disposition;
use crate::store::ServerStore;
use crate::surfaces_folders::{check_auth, json_error, load_all_events_asc};
use agentsdock_core::features::{
    export_session_html, export_session_jsonl, export_session_markdown,
};
use agentsdock_core::timeline::{client_safe_event, is_internal_hidden_event};
use agentsdock_proto::{Backend, Event, Session};
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Weak};

const TIMELINE_TITLE_MAX_CHARS: usize = 72;

#[derive(Debug, Clone, Serialize)]
pub struct WireSearchHit {
    pub session_id: String,
    pub event_id: String,
    pub seq: i64,
    pub ts: String,
    pub role: String,
    pub snippet: String,
    pub match_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineLandmark {
    pub key: String,
    pub kind: String,
    pub title: String,
    pub preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<String>,
    pub start_seq: i64,
    pub end_seq: i64,
    pub visible_count: usize,
    pub ts: String,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_timeline_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterpart_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimelineIndexResponse {
    pub session_id: String,
    pub landmarks: Vec<TimelineLandmark>,
    pub latest_seq: i64,
    pub event_count: usize,
    pub generated_at: String,
}

#[derive(Clone)]
struct CachedIndex {
    latest_seq: i64,
    history_revision: i64,
    payload: TimelineIndexResponse,
}

struct GlobalSearch {
    query: String,
    limit: usize,
    lsn: u64,
    hits: Shared<BoxFuture<'static, Result<Vec<WireSearchHit>, String>>>,
}

pub struct SearchExportState {
    store: Arc<ServerStore>,
    index_cache: Mutex<HashMap<String, CachedIndex>>,
    search_lock: Arc<tokio::sync::Mutex<()>>,
    pending: Mutex<Weak<GlobalSearch>>,
}

impl SearchExportState {
    pub fn new(store: Arc<ServerStore>) -> Self {
        Self {
            store,
            index_cache: Mutex::new(HashMap::new()),
            search_lock: Arc::default(),
            pending: Mutex::default(),
        }
    }

    async fn run_search<T: Send + 'static>(
        &self,
        search: impl FnOnce(&ServerStore) -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        // Queue before spawning so overlapping keystrokes don't tie up blocking threads.
        // The SQLite call can outlive its HTTP request, so the worker owns the guard.
        let guard = self.search_lock.clone().lock_owned().await;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            search(&store)
        }).await?
    }

    pub fn build_timeline_index(&self, session: &Session) -> Result<TimelineIndexResponse, anyhow::Error> {
        {
            let cache = self.index_cache.lock();
            if let Some(hit) = cache.get(&session.id) {
                if hit.latest_seq == session.latest_event_seq && hit.history_revision == session.history_revision {
                    return Ok(hit.payload.clone());
                }
            }
        }
        let raw_events = load_all_events_asc(&self.store, &session.id)?;
        let raw_max_seq = raw_events.iter().map(|e| e.seq).max().unwrap_or(0);
        let events = crate::http_compat::sanitize_session_events_for_read(raw_events);
        let mut payload = compute_timeline_index(&session.id, &events);
        payload.latest_seq = payload.latest_seq.max(raw_max_seq);
        {
            let mut cache = self.index_cache.lock();
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(session.id.clone(), CachedIndex {
                latest_seq: session.latest_event_seq,
                history_revision: session.history_revision,
                payload: payload.clone(),
            });
        }
        Ok(payload)
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    let state = Arc::new(SearchExportState::new(store));
    Router::new()
        .route("/api/sessions/search", get(search_all_route))
        .route("/api/search", get(search_all_route))
        .route("/api/sessions/:session_id/search", get(search_session_route))
        .route("/api/chats/search", get(search_chats_route))
        .route("/api/sessions/:session_id/timeline-index", get(timeline_index_route))
        .route("/api/sessions/:session_id/export", get(export_session_route))
        .with_state(state)
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_search_limit")]
    limit: usize,
}

fn default_search_limit() -> usize { 40 }

#[derive(Deserialize)]
struct ChatsSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_chats_limit")]
    limit: usize,
    exclude_session_id: Option<String>,
}

fn default_chats_limit() -> usize { 20 }

#[derive(Deserialize)]
struct ExportQuery {
    #[serde(default = "default_export_format")]
    format: String,
}

fn default_export_format() -> String { "markdown".into() }

fn validate_search_query(q: &str) -> Result<String, Response> {
    let trimmed = q.trim();
    let len = trimmed.chars().count();
    if len < 2 || len > 500 {
        return Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "query q must be between 2 and 500 characters",
        ));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn is_session_searchable(s: &Session) -> bool {
    !s.archived
        && !s.extra.get("_fork_initializing").and_then(|v| v.as_bool()).unwrap_or(false)
        && !s.extra.get("_group_chat_internal").and_then(|v| v.as_bool()).unwrap_or(false)
}

pub(crate) fn session_activity_ms(s: &Session) -> i64 {
    for raw in [
        s.latest_event_at.as_deref(),
        s.updated_at.as_deref(),
        s.created_at.as_deref(),
    ] {
        if let Some(ts) = raw.map(str::trim).filter(|v| !v.is_empty()) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
                return dt.timestamp_millis();
            }
        }
    }
    0
}

fn is_search_noise_event(ev: &Event) -> bool {
    is_internal_hidden_event(ev)
        || matches!(
            ev.event_type.as_str(),
            "tool_started" | "tool_finished" | "tool_result" | "raw_event" | "provider_session" | "process_started"
        )
}

fn event_search_role_and_text(ev: &Event) -> Option<(&'static str, String)> {
    if is_search_noise_event(ev) {
        return None;
    }
    match ev.event_type.as_str() {
        "turn_started" | "turn_steered" => {
            let text = ev.prompt.as_deref().unwrap_or("").trim();
            (!text.is_empty()).then(|| ("user", text.to_string()))
        }
        "assistant_text" | "assistant_message" | "result" | "turn_finished" => {
            let text = ev.text.as_deref().or(ev.result_text.as_deref()).unwrap_or("").trim();
            (!text.is_empty()).then(|| ("assistant", text.to_string()))
        }
        "reasoning_summary" | "reasoning_text" => {
            let text = ev.text.as_deref().unwrap_or("").trim();
            (!text.is_empty()).then(|| ("assistant", text.to_string()))
        }
        "error" | "job_error" | "artifact_error" => {
            let text = ev.message.as_deref().or(ev.text.as_deref()).unwrap_or("").trim();
            (!text.is_empty()).then(|| ("system", text.to_string()))
        }
        t if t.starts_with("job_") || t.starts_with("handoff_digest_") => {
            let text = ev.message.as_deref().or(ev.text.as_deref()).or(ev.prompt.as_deref()).unwrap_or("").trim();
            (!text.is_empty()).then(|| ("system", text.to_string()))
        }
        "file_uploaded" | "artifact_created" => {
            let fname = ["file", "artifact"]
                .iter()
                .filter_map(|k| ev.extra.get(*k).and_then(|v| v.get("filename")).and_then(|v| v.as_str()))
                .next()
                .unwrap_or("");
            (!fname.is_empty()).then(|| ("system", fname.to_string()))
        }
        _ => None,
    }
}

fn build_snippet(text: &str, query_lower: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = flat.to_ascii_lowercase();
    if let Some(pos) = lower.find(query_lower) {
        let start = flat.floor_char_boundary(pos.saturating_sub(48));
        let end = flat.ceil_char_boundary((pos + query_lower.len() + 96).min(flat.len()));
        let mut s = String::new();
        if start > 0 { s.push('…'); }
        s.push_str(&flat[start..end]);
        if end < flat.len() { s.push('…'); }
        s
    } else {
        flat.chars().take(160).collect()
    }
}

async fn search_all_route(
    State(st): State<Arc<SearchExportState>>,
    Query(q): Query<SearchQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let query = match validate_search_query(&q.q) { Ok(v) => v, Err(r) => return r };
    let limit = q.limit.clamp(1, 100);
    // The chat switcher can request the same history through both route aliases.
    // Only the callers retain the scan, so cancelling one never abandons the others.
    let scan = {
        let mut pending = st.pending.lock();
        let lsn = st.store.global_lsn();
        if let Some(scan) = pending.upgrade().filter(|scan| {
            scan.query == query && scan.limit == limit && scan.lsn == lsn && scan.hits.peek().is_none()
        }) {
            scan
        } else {
            let state = st.clone();
            let term = query.clone();
            let hits = async move {
                state.run_search(move |store| search_all(store, &term, limit)).await
                    .map_err(|e| e.to_string())
            }.boxed().shared();
            let scan = Arc::new(GlobalSearch { query, limit, lsn, hits });
            *pending = Arc::downgrade(&scan);
            scan
        }
    };
    match scan.hits.clone().await {
        Ok(hits) => Json(serde_json::json!({ "query": scan.query, "results": hits })).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

fn search_all(store: &ServerStore, query: &str, limit: usize) -> anyhow::Result<Vec<WireSearchHit>> {
    let q_lower = query.to_ascii_lowercase();
    let searchable_ids: std::collections::HashSet<String> = store.list_sessions()?
        .into_iter()
        .filter(is_session_searchable)
        .map(|s| s.id)
        .collect();
    if searchable_ids.is_empty() {
        return Ok(Vec::new());
    }

    // Use SQLite FTS5 (`events_fts`) + `searchable_text` index to fetch only candidate `(session_id, seq)`
    // pairs instead of loading and deserializing every event of every session into RAM.
    let candidate_pairs = store.search_event_seqs(query, None, (limit * 40).clamp(500, 4000))?;
    let mut seqs_by_session: HashMap<String, Vec<i64>> = HashMap::new();
    for (sid, seq) in candidate_pairs {
        if searchable_ids.contains(&sid) {
            seqs_by_session.entry(sid).or_default().push(seq);
        }
    }

    let mut hits: Vec<WireSearchHit> = Vec::new();
    for (sid, seqs) in seqs_by_session {
        let Ok(events) = store.load_events_by_seqs(&sid, &seqs) else { continue };
        let mut best: Option<WireSearchHit> = None;
        let mut count = 0usize;
        for ev in &events {
            let Some((role, text)) = event_search_role_and_text(ev) else { continue };
            if text.to_ascii_lowercase().contains(&q_lower) {
                count += 1;
                best = Some(WireSearchHit {
                    session_id: sid.clone(),
                    event_id: ev.id.clone(),
                    seq: ev.seq,
                    ts: ev.ts.clone(),
                    role: role.to_string(),
                    snippet: build_snippet(&text, &q_lower),
                    match_count: count,
                });
            }
        }
        if let Some(mut hit) = best {
            hit.match_count = count;
            hits.push(hit);
        }
    }
    hits.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.seq.cmp(&a.seq)));
    hits.truncate(limit);
    Ok(hits)
}

async fn search_session_route(
    State(st): State<Arc<SearchExportState>>,
    Path(session_id): Path<String>,
    Query(q): Query<SearchQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let query = match validate_search_query(&q.q) { Ok(v) => v, Err(r) => return r };
    let limit = q.limit.clamp(1, 100);
    st.run_search(move |store| Ok(search_session(store, session_id, query, limit))).await
        .unwrap_or_else(|e| json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

fn search_session(store: &ServerStore, session_id: String, query: String, limit: usize) -> Response {
    let Some(sess) = store.get_session(&session_id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "session not found");
    };
    if sess.extra.get("_fork_initializing").and_then(|v| v.as_bool()).unwrap_or(false) {
        return json_error(StatusCode::CONFLICT, "session is still initializing");
    }
    let q_lower = query.to_ascii_lowercase();
    let candidate_seqs: Vec<i64> = match store.search_event_seqs(&query, Some(&session_id), (limit * 10).clamp(200, 2000)) {
        Ok(rows) => rows.into_iter().map(|(_, seq)| seq).collect(),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let Ok(events) = store.load_events_by_seqs(&session_id, &candidate_seqs) else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to load events");
    };
    let mut results = Vec::new();
    for ev in events.iter().rev() {
        let Some((role, text)) = event_search_role_and_text(ev) else { continue };
        if text.to_ascii_lowercase().contains(&q_lower) {
            results.push(serde_json::json!({
                "session_id": session_id,
                "event_id": ev.id,
                "seq": ev.seq,
                "ts": ev.ts,
                "role": role,
                "snippet": build_snippet(&text, &q_lower),
            }));
            if results.len() >= limit {
                break;
            }
        }
    }
    Json(serde_json::json!({ "session_id": session_id, "query": query, "results": results })).into_response()
}

async fn search_chats_route(
    State(st): State<Arc<SearchExportState>>,
    Query(q): Query<ChatsSearchQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let limit = q.limit.clamp(1, 500);
    let norm_q: String = q.q.trim().to_ascii_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let sessions = match st.store.list_sessions() {
        Ok(s) => s,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut candidates: Vec<((u8, i64, std::cmp::Reverse<i64>, String), Value)> = Vec::new();
    for s in sessions {
        if !is_session_searchable(&s) || q.exclude_session_id.as_deref() == Some(s.id.as_str()) {
            continue;
        }
        let title = if s.title.trim().is_empty() { "Untitled".to_string() } else { s.title.clone() };
        let folder = s.folder.clone().unwrap_or_default();
        let pid_opt = s.effective_provider_session_id().map(str::to_string);
        let pid = pid_opt.as_deref().unwrap_or("");
        let hay = format!("{}\n{}\n{}\n{}", title, folder, s.id, pid).to_ascii_lowercase();
        if !norm_q.is_empty() && !hay.contains(&norm_q) {
            continue;
        }
        let t_low = title.to_ascii_lowercase();
        let exact_id = !norm_q.is_empty()
            && (s.id.eq_ignore_ascii_case(&norm_q) || (!pid.is_empty() && pid.eq_ignore_ascii_case(&norm_q)));
        let rank = if norm_q.is_empty() || exact_id {
            0
        } else if t_low.starts_with(&norm_q) {
            1
        } else if t_low.contains(&norm_q) {
            2
        } else {
            3
        };
        let handoff_ok = matches!(s.backend, Backend::Claude | Backend::Codex | Backend::Cursor | Backend::Gemini);
        let activity_ms = session_activity_ms(&s);
        candidates.push((
            (rank, -s.sort_order, std::cmp::Reverse(activity_ms), t_low),
            serde_json::json!({
                "id": s.id,
                "title": title,
                "folder": s.folder,
                "cwd": s.cwd,
                "backend": s.backend.as_str(),
                "provider_session_id": pid_opt,
                "cross_chat_handoff_supported": handoff_ok,
                "updated_at": s.updated_at,
            }),
        ));
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    let truncated = candidates.len() > limit;
    let chats: Vec<Value> = candidates.into_iter().take(limit).map(|(_, v)| v).collect();
    Json(serde_json::json!({
        "chats": chats,
        "query": q.q,
        "limit": limit,
        "truncated": truncated,
        "server_identity": st.store.server_identity(),
    })).into_response()
}

async fn timeline_index_route(
    State(st): State<Arc<SearchExportState>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "session not found");
    };
    match st.build_timeline_index(&sess) {
        Ok(idx) => Json(idx).into_response(),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn export_session_route(
    State(st): State<Arc<SearchExportState>>,
    Path(session_id): Path<String>,
    Query(q): Query<ExportQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = check_auth(&st.store, &headers) { return resp; }
    let Some(sess) = st.store.get_session(&session_id).ok().flatten() else {
        return json_error(StatusCode::NOT_FOUND, "session not found");
    };
    if sess.extra.get("_fork_initializing").and_then(|v| v.as_bool()).unwrap_or(false) {
        return json_error(StatusCode::CONFLICT, "session is still initializing");
    }
    let fmt = q.format.trim().to_ascii_lowercase();
    let (ext, media_type) = match fmt.as_str() {
        "markdown" => ("md", "text/markdown; charset=utf-8"),
        "html" => ("html", "text/html; charset=utf-8"),
        "jsonl" => ("jsonl", "application/x-ndjson"),
        _ => return json_error(StatusCode::UNPROCESSABLE_ENTITY, "format must be markdown, html, or jsonl"),
    };
    let raw_events = match load_all_events_asc(&st.store, &session_id) {
        Ok(ev) => ev,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let safe_events: Vec<Event> = crate::http_compat::sanitize_session_events_for_read(
        raw_events
            .into_iter()
            .filter(|e| !is_internal_hidden_event(e))
            .map(|e| client_safe_event(&e))
            .collect(),
    );

    let body = match fmt.as_str() {
        "markdown" => export_session_markdown(&sess, &safe_events),
        "html" => export_session_html(&sess, &safe_events),
        "jsonl" => {
            let mut s = export_session_jsonl(&safe_events);
            if !s.is_empty() && !s.ends_with('\n') { s.push('\n'); }
            s
        }
        _ => unreachable!(),
    };
    let stem = export_filename_stem(&sess.title);
    let filename = format!("{}.{}", stem, ext);
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(CONTENT_TYPE, HeaderValue::from_static(media_type));
    if let Ok(v) = HeaderValue::from_str(&rfc5987_content_disposition("attachment", &filename)) {
        resp_headers.insert(CONTENT_DISPOSITION, v);
    }
    (StatusCode::OK, resp_headers, Body::from(body)).into_response()
}

fn export_filename_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { ' ' } else { c })
        .collect();
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in collapsed.chars() {
        if out.len() + ch.len_utf8() > 200 { break; }
        out.push(ch);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() { "conversation".into() } else { trimmed.to_string() }
}

pub fn compute_timeline_index(session_id: &str, events: &[Event]) -> TimelineIndexResponse {
    struct Acc {
        key: String,
        kind: String,
        title: String,
        preview: String,
        tools: usize,
        thoughts: usize,
        files: usize,
        start_seq: i64,
        end_seq: i64,
        visible_count: usize,
        ts: String,
        run_id: Option<String>,
        job_id: Option<String>,
        job_timeline_group_id: Option<String>,
        counterpart_session_id: Option<String>,
        direction: Option<String>,
    }

    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, Acc> = BTreeMap::new();
    let mut latest_seq = 0i64;
    let mut visible_total = 0usize;
    let mut active_job_group: Option<(String, String)> = None;
    let mut job_segment_counts: HashMap<String, usize> = HashMap::new();

    for ev in events {
        latest_seq = latest_seq.max(ev.seq);
        if is_internal_hidden_event(ev) {
            continue;
        }
        visible_total += 1;
        let t = ev.event_type.as_str();
        let job_id = ev
            .extra
            .get("job_id")
            .and_then(|v| v.as_str())
            .or_else(|| ev.extra.get("job").and_then(|j| j.get("id")).and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let explicit_job_group = ev
            .extra
            .get("job_timeline_group_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let top_level_non_job = matches!(t, "emergency_alert_raised" | "team_message_sent" | "turn_steered")
            || t.starts_with("handoff_digest_")
            || t.starts_with("cross_chat_")
            || t.starts_with("chat_conversation_");
        let (key, kind, job_group) = if !top_level_non_job && job_id.is_some() {
            let jid = job_id.as_ref().unwrap();
            let grp = if let Some(explicit) = explicit_job_group {
                explicit
            } else if active_job_group.as_ref().is_some_and(|(cur_jid, _)| cur_jid == jid) {
                active_job_group.as_ref().unwrap().1.clone()
            } else {
                let seg = job_segment_counts.entry(jid.clone()).or_insert(0);
                let g = if *seg == 0 {
                    format!("job:{}", jid)
                } else {
                    format!("job:{}:segment:{}", jid, ev.seq)
                };
                *seg += 1;
                g
            };
            active_job_group = Some((jid.clone(), grp.clone()));
            (grp.clone(), "job", Some(grp))
        } else {
            active_job_group = None;
            let (k, knd) = if t.starts_with("handoff_digest_") {
                (format!("digest:{}", ev.handoff_id.as_deref().unwrap_or(&ev.id)), "digest")
            } else if t.starts_with("cross_chat_") || t.starts_with("chat_conversation_") {
                let cid = ev.handoff_id.as_deref().or(ev.run_id.as_deref()).unwrap_or(&ev.id);
                (format!("cross_chat:{}", cid), "cross_chat")
            } else if matches!(t, "file_uploaded" | "artifact_created") && ev.run_id.is_none() {
                (format!("media:{}", ev.seq), "media")
            } else if let Some(ref rid) = ev.run_id {
                (format!("turn:{}", rid), "turn")
            } else {
                (format!("trace:{}", ev.seq), "trace")
            };
            (k, knd, explicit_job_group)
        };

        let entry = map.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Acc {
                key,
                kind: kind.to_string(),
                title: String::new(),
                preview: String::new(),
                tools: 0,
                thoughts: 0,
                files: 0,
                start_seq: ev.seq,
                end_seq: ev.seq,
                visible_count: 0,
                ts: ev.ts.clone(),
                run_id: ev.run_id.clone(),
                job_id: job_id.clone(),
                job_timeline_group_id: job_group.clone(),
                counterpart_session_id: {
                    let is_inbound = t == "chat_conversation_message_received"
                        || (ev.target_session_id.as_deref() == Some(session_id)
                            && ev.source_session_id.as_deref() != Some(session_id));
                    if is_inbound {
                        ev.source_session_id.clone()
                    } else if ev.target_session_id.as_deref() != Some(session_id) && ev.target_session_id.is_some() {
                        ev.target_session_id.clone()
                    } else {
                        ev.source_session_id.clone()
                    }
                },
                direction: {
                    let is_inbound = t == "chat_conversation_message_received"
                        || (ev.target_session_id.as_deref() == Some(session_id)
                            && ev.source_session_id.as_deref() != Some(session_id));
                    if is_inbound {
                        Some("inbound".into())
                    } else if ev.target_session_id.is_some() {
                        Some("outbound".into())
                    } else if ev.source_session_id.is_some() {
                        Some("inbound".into())
                    } else {
                        None
                    }
                },
            }
        });
        entry.end_seq = entry.end_seq.max(ev.seq);
        entry.visible_count += 1;
        if entry.job_id.is_none() { entry.job_id = job_id; }
        if entry.job_timeline_group_id.is_none() { entry.job_timeline_group_id = job_group; }
        match t {
            "tool_started" => entry.tools += 1,
            "reasoning_summary" | "reasoning_text" => entry.thoughts += 1,
            "file_uploaded" | "artifact_created" => entry.files += 1,
            _ => {}
        }
        if entry.kind == "job" {
            if let Some(jt) = ev
                .extra
                .get("job_title")
                .and_then(|v| v.as_str())
                .or_else(|| ev.extra.get("job").and_then(|j| j.get("title")).and_then(|v| v.as_str()))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.title = derive_landmark_title(jt);
            }
            if let Some(s) = ev
                .result_text
                .as_deref()
                .or(ev.text.as_deref())
                .or(ev.message.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.preview = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
            }
        } else if entry.title.is_empty() {
            let raw = match t {
                "turn_started" | "turn_steered" => ev.prompt.as_deref(),
                "assistant_text" | "assistant_message" | "result" => ev.text.as_deref().or(ev.result_text.as_deref()),
                "file_uploaded" | "artifact_created" => ["file", "artifact"]
                    .iter()
                    .filter_map(|k| ev.extra.get(*k).and_then(|v| v.get("filename")).and_then(|v| v.as_str()))
                    .next(),
                _ => ev.message.as_deref().or(ev.text.as_deref()).or(ev.prompt.as_deref()),
            };
            if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
                entry.title = derive_landmark_title(s);
                if entry.preview.is_empty() {
                    entry.preview = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
                }
            }
        } else if entry.preview.is_empty() {
            if let Some(s) = ev.text.as_deref().or(ev.result_text.as_deref()).or(ev.message.as_deref()).map(str::trim).filter(|s| !s.is_empty()) {
                entry.preview = s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
            }
        }
    }

    let landmarks = order
        .into_iter()
        .filter_map(|k| map.remove(&k))
        .map(|a| {
            let mut parts = Vec::new();
            if a.tools > 0 { parts.push(format!("{} {}", a.tools, if a.tools == 1 { "tool" } else { "tools" })); }
            if a.thoughts > 0 { parts.push(format!("{} {}", a.thoughts, if a.thoughts == 1 { "thought" } else { "thoughts" })); }
            if a.files > 0 { parts.push(format!("{} {}", a.files, if a.files == 1 { "file" } else { "files" })); }
            let meta = (!parts.is_empty()).then(|| parts.join(" · "));
            let title = if a.title.is_empty() { format!("{} #{}", a.kind, a.start_seq) } else { a.title };
            let preview = if a.preview.is_empty() { title.clone() } else { a.preview };
            let timestamp = a.ts.clone();
            TimelineLandmark {
                key: a.key, kind: a.kind, title, preview, meta, start_seq: a.start_seq, end_seq: a.end_seq,
                visible_count: a.visible_count, ts: a.ts, timestamp, run_id: a.run_id, job_id: a.job_id,
                job_timeline_group_id: a.job_timeline_group_id, counterpart_session_id: a.counterpart_session_id,
                direction: a.direction,
            }
        })
        .collect();

    TimelineIndexResponse {
        session_id: session_id.to_string(),
        landmarks,
        latest_seq,
        event_count: visible_total,
        generated_at: Utc::now().to_rfc3339(),
    }
}

fn derive_landmark_title(raw: &str) -> String {
    let flat: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    let head: String = chars.by_ref().take(TIMELINE_TITLE_MAX_CHARS).collect();
    if chars.next().is_some() {
        let cut: String = head.chars().take(TIMELINE_TITLE_MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_matching_authorized_requests_share_a_pending_global_search() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("search.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "token".into()).unwrap());
        let st = Arc::new(SearchExportState::new(store.clone()));
        let request = |q: &str, limit, authorized| {
            let mut headers = HeaderMap::new();
            if authorized {
                headers.insert("authorization", HeaderValue::from_static("Bearer token"));
            }
            Box::pin(search_all_route(State(st.clone()), Query(SearchQuery { q: q.into(), limit }), headers))
        };
        for (q, limit, change, shared) in [
            ("延迟", 2, false, true),
            ("其他", 2, false, false),
            ("延迟", 1, false, false),
            ("延迟", 2, true, false),
        ] {
            // Park a FIFO waiter between requests. Only a shared scan can return before it.
            let blocked = st.search_lock.lock().await;
            let mut first = request("延迟", 2, true);
            assert!(futures_util::poll!(&mut first).is_pending());
            let mut barrier = Box::pin(st.search_lock.lock());
            assert!(futures_util::poll!(&mut barrier).is_pending());
            if change {
                store.create_session(None, "New chat".into(), Backend::Claude, None, None, None, None).unwrap();
            }
            let mut next = request(q, limit, true);
            assert!(futures_util::poll!(&mut next).is_pending());
            drop(blocked);
            if shared {
                assert_eq!(request(q, limit, false).await.status(), StatusCode::UNAUTHORIZED);
                drop(first);
                let response = tokio::time::timeout(std::time::Duration::from_secs(2), next)
                    .await.expect("cancelling the first caller lost the shared scan");
                assert_eq!(response.status(), StatusCode::OK);
                assert!(futures_util::poll!(request(q, limit, true)).is_pending());
            } else {
                assert_eq!(first.await.status(), StatusCode::OK);
                assert!(futures_util::poll!(&mut next).is_pending());
            }
        }
    }

    #[tokio::test]
    async fn search_timeline_index_and_export_contracts() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("se.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        let s1 = store.create_session(None, "Alpha 项目".into(), Backend::Claude, Some("Work".into()), None, None, None).unwrap();
        let s2 = store.create_session(None, "Archived".into(), Backend::Codex, None, None, None, None).unwrap();
        store.patch_session(&s2.id, &serde_json::json!({"archived": true})).unwrap();

        store.append_event(&s1.id, Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("Investigate quantum latency".into()), ..Default::default() }, 4096).unwrap();
        store.append_event(&s1.id, Event { event_type: "tool_started".into(), run_id: Some("r1".into()), tool_name: Some("bash".into()), ..Default::default() }, 4096).unwrap();
        store.append_event(&s1.id, Event { event_type: "reasoning_summary".into(), run_id: Some("r1".into()), text: Some("checking quantum trace".into()), ..Default::default() }, 4096).unwrap();
        store.append_event(&s1.id, Event { event_type: "assistant_text".into(), run_id: Some("r1".into()), text: Some("Quantum latency fixed (量子延迟已修复).".into()), ..Default::default() }, 4096).unwrap();
        store.append_event(&s2.id, Event { event_type: "assistant_text".into(), run_id: Some("r2".into()), text: Some("Quantum archived noise".into()), ..Default::default() }, 4096).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store);
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let base = format!("http://{}", addr);
        let client = reqwest::Client::new();

        // Search validation (<2 chars -> 422)
        assert_eq!(client.get(format!("{}/api/sessions/search?q=a", base)).send().await.unwrap().status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);

        // Global search excludes archived & deduplicates per chat with match_count
        let body: Value = client.get(format!("{}/api/sessions/search?q=quantum&limit=10", base)).send().await.unwrap().json().await.unwrap();
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["session_id"], s1.id);
        assert_eq!(results[0]["match_count"], 3);

        // Single-session FTS5 search + CJK substring search both return exact matches
        let s_body: Value = client.get(format!("{}/api/sessions/{}/search?q=quantum&limit=10", base, s1.id)).send().await.unwrap().json().await.unwrap();
        assert_eq!(s_body["results"].as_array().unwrap().len(), 3);
        let cjk_sess = client.get(format!("{}/api/sessions/search?q=%E9%87%8F%E5%AD%90%E5%BB%B6%E8%BF%9F&limit=10", base)).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(cjk_sess["results"].as_array().unwrap().len(), 1);
        assert_eq!(cjk_sess["results"][0]["session_id"], s1.id);

        // Timeline index includes turn:r1 with meta "1 tool · 1 thought"
        let idx: Value = client.get(format!("{}/api/sessions/{}/timeline-index", base, s1.id)).send().await.unwrap().json().await.unwrap();
        let lm = &idx["landmarks"][0];
        assert_eq!(lm["key"], "turn:r1");
        assert_eq!(lm["meta"], "1 tool · 1 thought");

        // Export jsonl -> application/x-ndjson + RFC 5987 Content-Disposition
        let resp = client.get(format!("{}/api/sessions/{}/export?format=jsonl", base, s1.id)).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.headers().get("content-type").unwrap(), "application/x-ndjson");
        assert!(resp.headers().get("content-disposition").unwrap().to_str().unwrap().contains("filename*=UTF-8''"));

        // Export markdown & html
        let md = client.get(format!("{}/api/sessions/{}/export?format=markdown", base, s1.id)).send().await.unwrap();
        assert_eq!(md.headers().get("content-type").unwrap(), "text/markdown; charset=utf-8");
        assert!(md.text().await.unwrap().contains("Quantum latency fixed"));
        let html = client.get(format!("{}/api/sessions/{}/export?format=html", base, s1.id)).send().await.unwrap();
        assert_eq!(html.headers().get("content-type").unwrap(), "text/html; charset=utf-8");
    }

    #[tokio::test]
    async fn chats_search_exposes_and_ranks_legacy_extra_provider_session_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("se_chats.sqlite3");
        let target_uuid = "4c841ea8-d82d-4fc3-bff0-4f6f3168602d";

        // Simulate already-migrated v2 DB rows where `provider_session_id` is None and only
        // legacy backend keys exist in `extra` (as produced by earlier legacy imports).
        let legacy_cases = [
            ("sess_00000000000000c1", "Claude worker", Backend::Claude, "claude_session_id", target_uuid),
            ("sess_00000000000000c2", "Codex worker", Backend::Codex, "codex_thread_id", "019a3f2c-7b1e-7c43-9a51-0d6e8f2b4c11"),
            ("sess_00000000000000c3", "Gemini worker", Backend::Gemini, "gemini_session_id", "0b1c2d3e-4f50-4617-8293-a4b5c6d7e8f9"),
            ("sess_00000000000000c4", "Cursor worker", Backend::Cursor, "cursor_session_id", "c0ffee12-3456-4789-abcd-ef0123456789"),
            ("sess_00000000000000c5", "OpenCode worker", Backend::OpenCode, "opencode_session_id", "ses_5f1e2d3c4b5a69788796a5b4c3"),
        ];
        {
            let local = agentsdock_core::storage::LocalStore::open(db.to_str().unwrap()).unwrap();
            for (id, title, backend, key, sid) in legacy_cases {
                let mut extra = std::collections::BTreeMap::new();
                extra.insert(key.into(), serde_json::json!(sid));
                let s = Session {
                    id: id.into(),
                    title: title.into(),
                    folder: Some("Work".into()),
                    backend,
                    provider_session_id: None,
                    extra,
                    ..Default::default()
                };
                local.upsert_session("server", &s).unwrap();
            }
        }
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), String::new()).unwrap());
        // A chat whose title quotes the exact session id must rank below the chat that owns the id.
        let quote = store.create_session(
            Some("sess_00000000000000c9".into()),
            format!("Investigate {target_uuid}"),
            Backend::Claude,
            Some("Work".into()),
            None,
            None,
            None,
        ).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(store);
        tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Unfiltered list (used by hub /api/cross-server/chats) exposes every backend's effective provider_session_id.
        let all: Value = client.get(format!("{base}/api/chats/search?limit=50")).send().await.unwrap().json().await.unwrap();
        let by_id: std::collections::HashMap<String, Option<String>> = all["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["id"].as_str().unwrap().to_string(), c["provider_session_id"].as_str().map(str::to_string)))
            .collect();
        for (id, _, _, _, sid) in legacy_cases {
            assert_eq!(by_id.get(id).and_then(|v| v.as_deref()), Some(sid), "missing provider_session_id for {id}");
        }

        // Exact session id query (case-insensitive) ranks the owning chat ahead of a title quoting it.
        let exact: Value = client.get(format!("{base}/api/chats/search?q={}", target_uuid.to_uppercase())).send().await.unwrap().json().await.unwrap();
        let exact_ids: Vec<&str> = exact["chats"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
        assert_eq!(exact_ids, vec!["sess_00000000000000c1", quote.id.as_str()]);

        // Partial session id query finds the chat too.
        let partial: Value = client.get(format!("{base}/api/chats/search?q=4c841ea8")).send().await.unwrap().json().await.unwrap();
        let partial_ids: Vec<&str> = partial["chats"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
        assert!(partial_ids.contains(&"sess_00000000000000c1"));
    }
}
