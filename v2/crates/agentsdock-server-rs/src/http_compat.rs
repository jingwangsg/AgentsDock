use crate::pty::PtySession;
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Job, Surface};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tower_http::compression::CompressionLayer;

pub fn build_router(store: Arc<ServerStore>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/:session_id",
            get(get_session).patch(patch_session).delete(delete_session),
        )
        .route("/api/sessions/:session_id/turns", post(create_turn))
        .route("/api/sessions/:session_id/stop", post(stop_session))
        .route("/api/sessions/:session_id/rewind", post(rewind_session))
        .route("/api/sessions/:session_id/fork", post(fork_session))
        .route("/api/sessions/:session_id/events", get(session_events_ws))
        .route(
            "/api/sessions/:session_id/terminal/ws",
            get(session_terminal_ws),
        )
        .route("/api/session-summaries/events", get(session_summaries_ws))
        .route("/api/blobs/:sha256", get(get_blob))
        .route("/api/search", get(search_history))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/surfaces", get(list_surfaces).post(create_surface))
        .route("/api/group-chats", get(list_group_chats))
        .route("/api/sessions/:session_id/pins", get(list_pins))
        .route("/api/sessions/:session_id/queue", get(list_queue))
        .route("/api/sessions/:session_id/queue/:queued_id", delete(noop_ok))
        .layer(CompressionLayer::new().gzip(true).zstd(true))
        .with_state(store)
}

fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) {
        return Some(v.to_string());
    }
    if let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(tok) = v.strip_prefix("Bearer ") {
            return Some(tok.to_string());
        }
    }
    if let Some(protos) = headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
    {
        for p in protos.split(',').map(|s| s.trim()) {
            if let Some(tok) = p.strip_prefix("agentsdock-token.") {
                return Some(tok.to_string());
            }
        }
    }
    None
}

fn check_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), StatusCode> {
    let tok = extract_token(headers);
    if store.authorize_token(tok.as_deref()) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn json_with_etag(headers: &HeaderMap, value: &impl serde::Serialize) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let etag = format!("W/\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    {
        if inm.split(',').any(|t| t.trim() == etag) {
            return (
                StatusCode::NOT_MODIFIED,
                [
                    (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                    (
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-cache"),
                    ),
                ],
            )
                .into_response();
        }
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            ),
        ],
        body,
    )
        .into_response()
}

async fn health(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.health() {
        Ok(h) => json_with_etag(&headers, &h),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn list_sessions(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.list_sessions() {
        Ok(sessions) => json_with_etag(&headers, &serde_json::json!({ "sessions": sessions })),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    backend: Backend,
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

async fn create_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<CreateSessionBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.create_session(
        None,
        body.title,
        body.backend,
        body.folder,
        body.cwd,
        body.model,
        body.effort,
    ) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s, "id": s.id }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct SessionPageQuery {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default = "default_limit")]
    limit: usize,
}
fn default_limit() -> usize {
    200
}

async fn get_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<SessionPageQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let Ok(Some(session)) = store.get_session(&session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match store.load_events_page(&session_id, q.after, q.before, q.limit) {
        Ok(events) => json_with_etag(
            &headers,
            &serde_json::json!({
                "session": session,
                "events": events,
                "latest_seq": session.latest_event_seq
            }),
        ),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn patch_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.patch_session(&session_id, &body) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

async fn delete_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.delete_session(&session_id) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct TurnBody {
    prompt: String,
    #[serde(default)]
    client_request_id: Option<String>,
}

async fn create_turn(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<TurnBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.admit_turn(&session_id, body.prompt, body.client_request_id.as_deref()) {
        Ok((run_id, deduplicated)) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "run_id": run_id, "deduplicated": deduplicated })),
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn stop_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    let _ = store.append_event(
        &session_id,
        agentsdock_proto::Event {
            event_type: "turn_stopped".into(),
            message: Some("Stopped".into()),
            ..Default::default()
        },
        4096,
    );
    (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response()
}

#[derive(Deserialize)]
struct RewindBody {
    through_seq: i64,
}

async fn rewind_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<RewindBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.rewind_session(&session_id, body.through_seq) {
        Ok(deleted) => (StatusCode::OK, Json(serde_json::json!({ "ok": true, "deleted": deleted }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct ForkBody {
    #[serde(default)]
    through_seq: Option<i64>,
    #[serde(default)]
    title: Option<String>,
}

async fn fork_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<ForkBody>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.fork_session(&session_id, body.through_seq, body.title) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn get_blob(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(sha256): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.get_blob(&sha256) {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=31536000, immutable"),
            )],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
    #[serde(default)]
    session_id: Option<String>,
}

async fn search_history(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<SearchQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.search_fts(&q.q, q.session_id.as_deref(), 50) {
        Ok(hits) => Json(serde_json::json!({ "results": hits })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn list_jobs(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(&headers, &serde_json::json!({ "jobs": store.list_jobs().unwrap_or_default() }))
}

async fn create_job(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(job): Json<Job>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.upsert_job(&job) {
        Ok(()) => Json(serde_json::json!({ "job": job })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn list_surfaces(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(&headers, &serde_json::json!({ "surfaces": store.list_surfaces().unwrap_or_default() }))
}

async fn create_surface(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(surface): Json<Surface>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    match store.upsert_surface(&surface) {
        Ok(()) => Json(serde_json::json!({ "surface": surface })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn list_group_chats(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    json_with_etag(
        &headers,
        &serde_json::json!({ "group_chats": store.list_group_chats().unwrap_or_default() }),
    )
}

async fn list_pins(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "pins": store.list_pins(&session_id).unwrap_or_default() })).into_response()
}

async fn list_queue(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    Json(serde_json::json!({ "queue": store.list_queued(&session_id).unwrap_or_default() })).into_response()
}

async fn noop_ok() -> Response {
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct EventsWsQuery {
    #[serde(default)]
    after: i64,
}

async fn session_events_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<EventsWsQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    ws.protocols(["agentsdock-events-v1"])
        .on_upgrade(move |socket| handle_events_ws(socket, store, session_id, q.after))
}

async fn handle_events_ws(
    mut socket: WebSocket,
    store: Arc<ServerStore>,
    session_id: String,
    after: i64,
) {
    let mut rx = store.subscribe_session(&session_id);
    if let Ok(catchup) = store.load_events_page(&session_id, after, None, 500) {
        for ev in catchup {
            if let Ok(txt) = serde_json::to_string(&ev) {
                if socket.send(Message::Text(txt)).await.is_err() {
                    return;
                }
            }
        }
    }
    while let Ok(ev) = rx.recv().await {
        if let Ok(txt) = serde_json::to_string(&ev) {
            if socket.send(Message::Text(txt)).await.is_err() {
                break;
            }
        }
    }
}

async fn session_summaries_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    ws.protocols([
        "agentsdock-session-summaries-v3",
        "agentsdock-session-summaries-v2",
        "agentsdock-session-summaries-v1",
    ])
    .on_upgrade(move |mut socket| async move {
        let mut rx = store.subscribe_summaries();
        while let Ok(sess) = rx.recv().await {
            let pkt = serde_json::json!({ "type": "session_summary", "session": sess });
            if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                break;
            }
        }
    })
}

#[derive(Deserialize)]
struct TerminalWsQuery {
    #[serde(default = "default_cols")]
    columns: u16,
    #[serde(default = "default_rows")]
    rows: u16,
    #[serde(default)]
    screen_diff: bool,
}
fn default_cols() -> u16 {
    120
}
fn default_rows() -> u16 {
    36
}

async fn session_terminal_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<TerminalWsQuery>,
) -> Response {
    if let Err(code) = check_auth(&store, &headers) {
        return code.into_response();
    }
    ws.protocols(["agentsdock-terminal-v1"])
        .on_upgrade(move |socket| handle_terminal_ws(socket, session_id, q.columns, q.rows, q.screen_diff))
}

async fn handle_terminal_ws(
    mut socket: WebSocket,
    session_id: String,
    cols: u16,
    rows: u16,
    screen_diff: bool,
) {
    let Ok(pty) = PtySession::spawn(&session_id, cols, rows, None) else {
        return;
    };
    let _ = socket
        .send(Message::Text(
            serde_json::json!({
                "type": "ready",
                "session_id": session_id,
                "columns": cols,
                "rows": rows,
                "screen_diff": screen_diff
            })
            .to_string(),
        ))
        .await;

    let mut raw_rx = pty.subscribe_raw();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(50));

    loop {
        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Binary(b))) => {
                        let _ = pty.write_input(&b);
                    }
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                            if v.get("type").and_then(|t| t.as_str()) == Some("resize") {
                                let c = v.get("columns").and_then(|x| x.as_u64()).unwrap_or(cols as u64) as u16;
                                let r = v.get("rows").and_then(|x| x.as_u64()).unwrap_or(rows as u64) as u16;
                                let _ = pty.resize(c, r);
                            }
                        }
                    }
                    _ => break,
                }
            }
            out = raw_rx.recv(), if !screen_diff => {
                if let Ok(bytes) = out {
                    if socket.send(Message::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
            }
            _ = tick.tick(), if screen_diff => {
                let diff = pty.take_screen_diff(false);
                if !diff.changed_rows.is_empty() {
                    if let Ok(txt) = serde_json::to_string(&diff) {
                        if socket.send(Message::Text(txt)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}
