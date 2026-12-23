use crate::auth_middleware::{
    agents_server_cors_middleware, check_plain_http_auth, extract_ws_subprotocol_token,
    is_bare_team_hub_mount, json_with_conditional_etag, select_ws_subprotocol,
    should_skip_compression, unauthenticated_surface_or_terminal_browser_forbidden,
    unsafe_mutation_gate_middleware, validate_strict_json_framing, AgentsServerCors, ApiError,
    OriginalAcceptEncoding,
};
use crate::store::{is_hidden_from_session_list, public_session_summary, ServerStore};
use crate::ws_close::{
    close_ws_with_handshake, reject_ws_after_upgrade, WS_CLOSE_CONFLICT, WS_CLOSE_MISSING_PROTOCOL,
    WS_CLOSE_NORMAL, WS_CLOSE_NOT_FOUND, WS_CLOSE_UNAUTHORIZED,
};
use agentsdock_core::storage::EventPageFilter;
use agentsdock_core::timeline::client_safe_event;
use agentsdock_proto::{Backend, Event, Session};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use std::sync::Arc;
use tower_http::compression::CompressionLayer;

/// Unified server service graph constructed ONCE per Hub and shared identically between
/// the HTTP/QUIC router and all background daemons (eliminating split-brain in-memory state).
pub struct ServerServices {
    pub emergency_hub: Arc<crate::emergency_api::EmergencyAlertHub>,
    pub lifecycle_mgr: Arc<crate::server_lifecycle::ServerLifecycleManager>,
    pub remote_mgr: Arc<crate::remote_servers_api::RemoteServerManager>,
    pub group_mgr: Arc<crate::group_chats_api::GroupChatManager>,
    pub queue_coord: Arc<crate::queue_ops::QueueCoordinator>,
    pub side_chat: Arc<crate::side_chat::SideChatService>,
    pub surfaces_store: Arc<crate::surfaces_folders::SurfacesFoldersStore>,
    pub jobs_store: Arc<crate::jobs_daemon::JobsStore>,
    pub mailbox: Arc<crate::mailbox_cross_chat::CrossChatMailbox>,
    pub cross_server_mail: Arc<crate::cross_server_mail::CrossServerMailService>,
    pub mail_hints_broker: Arc<crate::team_mail_hints::RuntimeMailHintsBroker>,
    pub team_hub_mgr: Arc<crate::team_hub_api::TeamHubManager>,
    pub secure_peer_mgr: Arc<crate::secure_peer_api::SecurePeerManager>,
    pub provider_shared: Arc<crate::provider_shared::ProviderSharedState>,
}

impl ServerServices {
    pub fn new(
        store: Arc<ServerStore>,
        emergency_hub: Arc<crate::emergency_api::EmergencyAlertHub>,
    ) -> Arc<Self> {
        let state_dir = store.state_dir().to_path_buf();
        let lifecycle_mgr = crate::server_lifecycle::ServerLifecycleManager::from_store(store.clone());
        let remote_mgr = crate::remote_servers_api::RemoteServerManager::from_store(store.clone());
        let group_mgr = crate::group_chats_api::GroupChatManager::from_store(store.clone())
            .expect("open group_chats.db");
        group_mgr.set_remote_manager(remote_mgr.clone());

        let queue_coord = Arc::new(crate::queue_ops::QueueCoordinator::new(
            store.clone(),
            state_dir.clone(),
        ));
        let side_chat = Arc::new(
            crate::side_chat::SideChatService::from_store(store.clone())
                .expect("open side_chat.db"),
        );
        let surfaces_store = Arc::new(crate::surfaces_folders::SurfacesFoldersStore::new(
            store.clone(),
            state_dir.clone(),
        ));
        let jobs_store = Arc::new(crate::jobs_daemon::JobsStore::new(
            store.clone(),
            state_dir.clone(),
        ));
        jobs_store.set_queue_coordinator(queue_coord.clone());
        store.set_jobs_owner(Arc::downgrade(&jobs_store));

        let mailbox = crate::mailbox_cross_chat::CrossChatMailbox::from_store(store.clone())
            .expect("open cross_chat.sqlite3");
        queue_coord.set_mailbox(mailbox.clone());
        let cross_server_mail =
            crate::cross_server_mail::CrossServerMailService::from_store(store.clone())
                .expect("open cross_server_mail.sqlite3");
        cross_server_mail.set_remote_manager(remote_mgr.clone());
        remote_mgr.set_cross_server_mail(Arc::downgrade(&cross_server_mail));
        cross_server_mail.set_mailbox(mailbox.clone());
        mailbox.set_cross_server_mail(cross_server_mail.clone());
        queue_coord.set_cross_server_mail(cross_server_mail.clone());

        let mail_hints_broker =
            crate::team_mail_hints::RuntimeMailHintsBroker::from_store(store.clone());
        let team_hub_mgr = crate::team_hub_api::TeamHubManager::from_store(store.clone());
        team_hub_mgr.set_mail_hints_broker(mail_hints_broker.clone());
        store.set_team_hub_manager(Arc::downgrade(&team_hub_mgr));

        let secure_peer_mgr = crate::secure_peer_api::SecurePeerManager::from_store(store.clone());
        let provider_shared = Arc::new(crate::provider_shared::ProviderSharedState::default());
        queue_coord.set_provider_shared(provider_shared.clone());

        Arc::new(Self {
            emergency_hub,
            lifecycle_mgr,
            remote_mgr,
            group_mgr,
            queue_coord,
            side_chat,
            surfaces_store,
            jobs_store,
            mailbox,
            cross_server_mail,
            mail_hints_broker,
            team_hub_mgr,
            secure_peer_mgr,
            provider_shared,
        })
    }
}

pub fn build_router(store: Arc<ServerStore>) -> Router {
    let emergency_hub = crate::emergency_api::EmergencyAlertHub::from_store_deferred(store.clone());
    build_router_with_emergency_hub(store, emergency_hub)
}

pub fn build_router_with_emergency_hub(
    store: Arc<ServerStore>,
    emergency_hub: Arc<crate::emergency_api::EmergencyAlertHub>,
) -> Router {
    let services = ServerServices::new(store.clone(), emergency_hub);
    build_router_with_services(store, &services)
}

pub fn build_router_with_services(
    store: Arc<ServerStore>,
    services: &ServerServices,
) -> Router {
    let state_dir = store.state_dir().to_path_buf();
    let cors = Arc::new(AgentsServerCors::from_env(store.has_auth_token()));
    let mutation_gate = services.lifecycle_mgr.mutation_gate.clone();
    let proxy = crate::remote_proxy::RemoteProxyState::new(services.remote_mgr.clone());

    store.set_surfaces_revision(services.surfaces_store.surfaces_revision());
    store.set_folder_order_revision(services.surfaces_store.folder_order_revision());
    store.set_group_chats_revision(services.group_mgr.revision());
    store.set_team_hub_manager(Arc::downgrade(&services.team_hub_mgr));

    let core_routes = Router::new()
        .route("/api/health", get(health))
        .route("/api/host/diagnostics", get(host_diagnostics))
        .route("/api/diagnostics/host", get(host_diagnostics))
        .route("/api/runtime/catalog", get(runtime_catalog_route))
        .route("/api/runtime-catalog", get(runtime_catalog_route))
        .route(
            "/api/admin/runtimes/:backend/update",
            post(crate::runtime_update::update),
        )
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/:session_id",
            get(get_session).patch(patch_session).delete(delete_session),
        )
        .route("/api/sessions/:session_id/rewind", post(rewind_session))
        .route("/api/sessions/:session_id/fork", post(fork_session))
        .route("/api/sessions/:session_id/read", post(mark_session_read_route))
        .route("/api/sessions/:session_id/unread", post(mark_session_unread_route))
        .route("/api/sessions/:session_id/interactions", get(get_session_interactions))
        .route(
            "/api/sessions/:session_id/interactions/:interaction_id/resolve",
            post(post_resolve_session_interaction),
        )
        .route("/api/agent/ask-question", post(post_agent_ask_question))
        .route("/api/sessions/:session_id/events", get(session_events_ws))
        .route("/api/session-summaries/events", get(session_summaries_ws))
        .with_state(store.clone());

    core_routes
        .merge(crate::host_monitor::connect_proof_router_with_token(
            store.server_identity().to_string(),
            store.auth_token().to_string(),
        ))
        .merge(crate::workspace_api::router(store.clone()))
        .merge(crate::workspace_git_api::router(store.clone()))
        .merge(crate::terminal_tmux::router(store.clone()))
        .merge(crate::port_tunnel::router(store.clone()))
        .merge(crate::queue_ops::router_with_state(services.queue_coord.clone()))
        .merge(crate::files_api::router_with_state_dir(
            store.clone(),
            state_dir.clone(),
        ))
        .merge(crate::pins_api::router_with_state_dir(
            store.clone(),
            state_dir.clone(),
        ))
        .merge(crate::jobs_daemon::router_with_state(services.jobs_store.clone()))
        .merge(crate::search_export::router(store.clone()))
        .merge(crate::local_sessions::router(store.clone()))
        .merge(crate::surfaces_folders::router_with_state(services.surfaces_store.clone()))
        .merge(crate::claude_runner::router_with_queue(
            store.clone(),
            services.queue_coord.clone(),
        ))
        .merge(crate::cursor_runner::router_with_queue(
            store.clone(),
            services.queue_coord.clone(),
        ))
        .merge(crate::provider_shared::router_with_state(
            store.clone(),
            services.provider_shared.clone(),
        ))
        .merge(crate::codex_routes::router_with_state_dir(
            store.clone(),
            state_dir.clone(),
        ))
        .merge(crate::gemini_history::router_with_queue(
            store.clone(),
            services.queue_coord.clone(),
        ))
        .merge(crate::gemini_skills::router_with_state_dir(
            store.clone(),
            state_dir,
        ))
        // Wave 2 — Domain E: Canvas, Side Chat, Public & Interactive Shares, Shared Media
        .merge(
            crate::canvas_api::router_with_side_chats(services.side_chat.clone())
                .layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .merge(crate::side_chat::router_with_state(services.side_chat.clone()))
        .merge(crate::chat_shares::router(store.clone()))
        .merge(
            crate::interactive_shares::router(store.clone())
                .layer(DefaultBodyLimit::max(256 * 1024 * 1024)),
        )
        .merge(crate::shared_media::router(store.clone()))
        // Wave 2 — Domain F: Emergency Alerts, Agent Authority, Group Chats, Cross-Chat & Team Mail
        .merge(crate::emergency_api::router_with_hub(services.emergency_hub.clone()))
        .merge(crate::agent_authority::router(store.clone()))
        .merge(crate::group_chats_api::router_with_manager(services.group_mgr.clone())
            .route_layer(middleware::from_fn_with_state(proxy.clone(), crate::remote_proxy::delegate_groups)))
        .merge(crate::mailbox_cross_chat::router_with_mailbox(services.mailbox.clone()))
        .merge(
            crate::cross_server_mail::router_with_service(services.cross_server_mail.clone())
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .merge(crate::team_mail_hints::router_with_broker(
            services.mail_hints_broker.clone(),
        ))
        // Wave 2 — Domain G: Remote Servers, Team Hub, Secure Peers, Server Lifecycle
        .merge(crate::remote_servers_api::router_with_manager(
            services.remote_mgr.clone(),
        ))
        .merge(
            crate::team_hub_api::router_with_manager(services.team_hub_mgr.clone())
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .merge(
            crate::secure_peer_api::router_with_manager(services.secure_peer_mgr.clone())
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .merge(crate::server_lifecycle::router_with_manager(
            services.lifecycle_mgr.clone(),
        ))
        .fallback(json_not_found_fallback)
        .layer(CompressionLayer::new().gzip(true).zstd(true))
        // Reverse proxy stays outside CompressionLayer so client Accept-Encoding reaches the remote
        // intact and already-compressed or streaming remote responses pass straight through.
        .merge(
            crate::remote_proxy::router_with_state(proxy)
                .layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .layer(middleware::from_fn_with_state(
            mutation_gate,
            unsafe_mutation_gate_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            store.clone(),
            global_security_and_framing_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            cors,
            agents_server_cors_middleware,
        ))
}

async fn json_not_found_fallback() -> Response {
    ApiError::not_found().into_response()
}

fn is_strict_json_framed_route(method: &Method, path: &str) -> bool {
    if !matches!(*method, Method::POST | Method::PUT | Method::PATCH) {
        return false;
    }
    matches!(
        path,
        "/api/admin/restart"
            | "/api/admin/claude/token"
            | "/api/admin/provider-auth/import"
            | "/api/agent/provider-tools/mcp"
    ) || ((path.starts_with("/api/team-hub-server/") || path.starts_with("/api/team-hub-secure/"))
        && !path.ends_with("/content"))
}

pub(crate) async fn global_security_and_framing_middleware(
    State(store): State<Arc<ServerStore>>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_bare_team_hub_mount(&path) {
        return ApiError::hub_not_found().into_response();
    }
    if unauthenticated_surface_or_terminal_browser_forbidden(
        store.has_auth_token(),
        &path,
        req.headers(),
    ) {
        return ApiError::forbidden().into_response();
    }
    if is_strict_json_framed_route(req.method(), &path) {
        if let Err(err) = validate_strict_json_framing(req.headers(), 1024 * 1024, 2, "API") {
            return err.into_response();
        }
    }
    // Strip Accept-Encoding before CompressionLayer on local Range/connect-proof/media/SSE routes
    // so uncompressed Content-Length, 206 Partial Content, and chunked event streaming stay intact.
    // Preserve the original header in extensions so route handlers (like non-Range text/HTML files)
    // can emit exact-length gzip directly. Never strip on `/api/remote/`, which sits outside
    // CompressionLayer and forwards the client's Accept-Encoding verbatim to the remote server.
    if !path.starts_with("/api/remote/")
        && (should_skip_compression(&path)
            || req.headers().contains_key(header::RANGE)
            || path.starts_with("/api/shared-media/")
            || (path.starts_with("/interactive-chat/") && path.ends_with("/events"))
            || (path.starts_with("/api/admin/cross-server/outbox/") && path.contains("/attachments/")))
    {
        let original = req
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        req.extensions_mut().insert(OriginalAcceptEncoding(original));
        req.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    let mut resp = next.run(req).await;
    resp.headers_mut().remove(header::SERVER);
    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        resp.headers_mut().insert(
            header::HeaderName::from_static("keep-alive"),
            HeaderValue::from_static("timeout=75"),
        );
    }
    resp
}

fn check_http_auth(
    store: &ServerStore,
    headers: &HeaderMap,
    query_token: Option<&str>,
) -> Result<(), Response> {
    let expected = store.has_auth_token().then(|| store.auth_token());
    check_plain_http_auth(expected, headers, query_token).map_err(IntoResponse::into_response)
}

fn check_ws_auth(store: &ServerStore, headers: &HeaderMap, query_token: Option<&str>) -> bool {
    if !store.has_auth_token() {
        return true;
    }
    if check_plain_http_auth(Some(store.auth_token()), headers, query_token).is_ok() {
        return true;
    }
    extract_ws_subprotocol_token(headers)
        .is_some_and(|(_, tok)| store.authorize_token(Some(&tok)))
}

async fn runtime_catalog_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<crate::runtime_catalog::RuntimeCatalogQuery>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    // The CLI catalog is cached process-wide; endpoint settings belong to this store.
    let custom = crate::codex_provider::CustomProvider::current(store.state_dir()).map(|p| p.catalog());
    if std::env::var("AGENTSDOCK_MOCK_PROVIDER").ok().as_deref() == Some("1") {
        let checked_at = chrono::Utc::now().to_rfc3339();
        let diags = crate::providers::runtime_diagnostics_snapshot();
        let mut backends = serde_json::Map::new();
        for name in ["claude", "codex", "cursor", "gemini", "opencode"] {
            let diag = diags
                .get(name)
                .cloned()
                .unwrap_or_else(|| serde_json::json!({ "status": "ready", "available": true }));
            backends.insert(
                name.into(),
                serde_json::json!({
                    "available": true,
                    "models": [],
                    "efforts": [],
                    "model_source": "mock",
                    "effort_source": "none",
                    "default_model": null,
                    "default_effort": null,
                    "diagnostic": diag,
                }),
            );
        }
        if let Some(custom) = custom { backends["codex"]["custom_provider"] = custom; }
        return Json(serde_json::json!({
            "generated_at": checked_at,
            "backends": backends,
        }))
        .into_response();
    }
    let bytes = crate::runtime_catalog::get_runtime_catalog_bytes(q.refresh, q.handoff).await;
    if let Some(custom) = custom {
        if let Ok(mut catalog) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            catalog["backends"]["codex"]["custom_provider"] = custom;
            return Json(catalog).into_response();
        }
    }
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        bytes,
    )
        .into_response()
}

#[derive(Deserialize, Default)]
struct HostDiagnosticsQuery {
    #[serde(default)]
    limit: Option<usize>,
}

async fn host_diagnostics(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<HostDiagnosticsQuery>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let state_dir = store.state_dir().to_path_buf();
    let limit = q.limit;
    let body = match tokio::task::spawn_blocking(move || match limit {
        Some(limit) => crate::host_monitor::host_diagnostics_json_with_limit(&state_dir, limit),
        None => crate::host_monitor::host_diagnostics_json(&state_dir),
    })
    .await
    {
        Ok(v) => v,
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    Json(body).into_response()
}

#[derive(Deserialize, Default)]
struct MarkReadBody {
    #[serde(default)]
    last_read_agent_event_seq: Option<i64>,
}

async fn mark_session_read_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    body: Option<Json<MarkReadBody>>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let req_seq = body.and_then(|Json(b)| b.last_read_agent_event_seq);
    match tokio::task::spawn_blocking(move || store.mark_session_read(&session_id, req_seq)).await {
        Ok(Ok(s)) => Json(serde_json::json!({ "session": s })).into_response(),
        Ok(Err(e)) if e.to_string().contains("initializing") => {
            ApiError::detail(StatusCode::CONFLICT, e.to_string()).into_response()
        }
        Ok(Err(e)) => ApiError::detail(StatusCode::NOT_FOUND, e.to_string()).into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn mark_session_unread_route(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    match tokio::task::spawn_blocking(move || store.mark_session_unread(&session_id)).await {
        Ok(Ok(s)) => Json(serde_json::json!({ "session": s })).into_response(),
        Ok(Err(e)) if e.to_string().contains("initializing") => {
            ApiError::detail(StatusCode::CONFLICT, e.to_string()).into_response()
        }
        Ok(Err(e)) => ApiError::detail(StatusCode::NOT_FOUND, e.to_string()).into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn health(State(store): State<Arc<ServerStore>>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    // Omit ETag on /api/health so live active_runs / memory / revision probes are never 304-cached.
    // Fast-path cache hits stay on the async worker; cache misses offload to spawn_blocking so
    // any fallback filesystem/runtime check cannot starve Tokio's epoll I/O driver.
    let res = if let Some(cached) = store.health_json_bytes_if_cached() {
        Ok(cached)
    } else {
        match tokio::task::spawn_blocking(move || store.health_json_bytes()).await {
            Ok(inner) => inner,
            Err(e) => Err(anyhow::anyhow!(e.to_string())),
        }
    };
    match res {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            bytes,
        )
            .into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn is_valid_session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Deserialize)]
struct ListSessionsQuery {
    #[serde(default)]
    summary: bool,
}

async fn list_sessions(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<ListSessionsQuery>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    if q.summary {
        let summary_res = if let Some(cached) = store.list_sessions_summary_http_if_cached() {
            Ok(cached)
        } else {
            match tokio::task::spawn_blocking(move || store.list_sessions_summary_http_cached_with_gzip()).await {
                Ok(inner) => inner,
                Err(e) => Err(anyhow::anyhow!(e.to_string())),
            }
        };
        match summary_res {
            Ok((body, gzip_body, etag)) => {
                if let Some(inm) = headers
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                {
                    if inm.split(',').any(|t| t.trim() == etag) {
                        return (
                            StatusCode::NOT_MODIFIED,
                            [
                                (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                                (header::VARY, HeaderValue::from_static("Accept-Encoding")),
                                (
                                    header::CACHE_CONTROL,
                                    HeaderValue::from_static("private, no-cache"),
                                ),
                            ],
                        )
                            .into_response();
                    }
                }
                let accepts_gzip = !gzip_body.is_empty()
                    && headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|ae| ae.to_ascii_lowercase().contains("gzip"));
                if accepts_gzip {
                    return (
                        StatusCode::OK,
                        [
                            (
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/json"),
                            ),
                            (header::CONTENT_ENCODING, HeaderValue::from_static("gzip")),
                            (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                            (header::VARY, HeaderValue::from_static("Accept-Encoding")),
                            (
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("private, no-cache"),
                            ),
                        ],
                        gzip_body,
                    )
                        .into_response();
                }
                return (
                    StatusCode::OK,
                    [
                        (
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        ),
                        (header::ETAG, HeaderValue::from_str(&etag).unwrap()),
                        (header::VARY, HeaderValue::from_static("Accept-Encoding")),
                        (
                            header::CACHE_CONTROL,
                            HeaderValue::from_static("private, no-cache"),
                        ),
                    ],
                    body,
                )
                    .into_response();
            }
            Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    }
    match tokio::task::spawn_blocking(move || store.list_sessions()).await {
        Ok(Ok(sessions)) => json_with_conditional_etag(
            "/api/sessions",
            &headers,
            &serde_json::json!({ "sessions": sessions }),
        ),
        Ok(Err(e)) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    id: Option<String>,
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
    #[serde(default)]
    permission_mode: Option<String>,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    subagent_limit: Option<i64>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

async fn create_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Json(body): Json<CreateSessionBody>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    if let Some(ref sid) = body.id {
        if !is_valid_session_id(sid) {
            return ApiError::detail(StatusCode::UNPROCESSABLE_ENTITY, "Invalid session id").into_response();
        }
    }
    if let Some(limit) = body.subagent_limit {
        if let Err((status, msg)) = crate::local_sessions::validate_session_subagent_limit(
            body.backend,
            None,
            Some(limit),
        ) {
            return ApiError::detail(status, msg).into_response();
        }
    }
    if body.extra.get("codex_provider").is_some_and(|p| p == "custom")
        && (body.provider_session_id.is_some() || body.extra.contains_key("codex_thread_id")) {
        return ApiError::detail(StatusCode::CONFLICT, "A custom endpoint requires a new native thread.").into_response();
    }
    let store_bg = store.clone();
    let created = match tokio::task::spawn_blocking(move || -> Result<agentsdock_proto::Session, Response> {
        let resolved_cwd = match body.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                if !std::path::Path::new(raw).is_dir() {
                    return Err(ApiError::detail(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("Working directory does not exist: {raw}"),
                    )
                    .into_response());
                }
                Some(raw.to_string())
            }
            None => Some(store_bg.default_cwd().to_string_lossy().into_owned()),
        };
        match store_bg.create_session_with_provider(
            body.id,
            body.title,
            body.backend,
            body.folder,
            resolved_cwd,
            body.model,
            body.effort,
            body.extra.get("codex_provider"),
        ) {
            Ok(mut s) => {
                let mut patch = serde_json::Map::new();
                if let Some(pm) = body.permission_mode {
                    patch.insert("permission_mode".into(), serde_json::json!(pm));
                }
                if let Some(sp) = body.system_prompt {
                    patch.insert("system_prompt".into(), serde_json::json!(sp));
                }
                if let Some(psid) = body.provider_session_id {
                    patch.insert("provider_session_id".into(), serde_json::json!(psid));
                }
                if let Some(sl) = body.subagent_limit {
                    patch.insert("subagent_limit".into(), serde_json::json!(sl));
                }
                for k in [
                    "claude_permission_mode", "cursor_permission_mode", "gemini_permission_mode",
                    "opencode_permission_mode", "codex_sandbox_mode", "codex_approval_policy",
                    "codex_permission_profile", "auto_title_enabled", "provider_jobs_access",
                ] {
                    if let Some(v) = body.extra.get(k) {
                        patch.insert(k.into(), v.clone());
                    }
                }
                if !patch.is_empty() {
                    if let Ok(updated) = store_bg.patch_session(&s.id, &serde_json::Value::Object(patch)) {
                        s = updated;
                    }
                }
                let _ = crate::surfaces_folders::SurfacesFoldersStore::new(
                    store_bg.clone(),
                    store_bg.state_dir().to_path_buf(),
                )
                .remember_folder(s.folder.as_deref());
                Ok(s)
            }
            Err(e) if e.is::<agentsdock_core::storage::SessionIdConflict>() => {
                Err(ApiError::detail(StatusCode::CONFLICT, e.to_string()).into_response())
            }
            Err(e) => Err(ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()).into_response()),
        }
    })
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(resp)) => return resp,
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    let mut s = created;
    if crate::providers::existing_resume_id(&s).is_some()
        && crate::session_titles::session_accepts_auto_title(&s)
    {
        let _ = crate::session_titles::refresh_native_session_title(
            store.clone(),
            s.id.clone(),
        )
        .await;
        let sid_reload = s.id.clone();
        let store_reload = store.clone();
        if let Ok(Ok(Some(refreshed))) =
            tokio::task::spawn_blocking(move || store_reload.get_session(&sid_reload)).await
        {
            s = refreshed;
        }
    }
    (StatusCode::OK, Json(serde_json::json!({ "session": s, "id": s.id }))).into_response()
}

#[derive(Deserialize)]
struct SessionPageQuery {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default = "default_page_tail")]
    tail: bool,
    #[serde(default)]
    visible: bool,
    #[serde(default)]
    compact: bool,
    #[serde(default)]
    prefetch: bool,
    #[serde(default)]
    page_mode: Option<String>,
    #[serde(default)]
    skeleton: bool,
    #[serde(default)]
    reasoning_stream: bool,
}
fn default_limit() -> usize {
    200
}
fn default_page_tail() -> bool {
    true
}
impl Default for SessionPageQuery {
    fn default() -> Self {
        Self {
            after: 0,
            before: None,
            limit: default_limit(),
            tail: true,
            visible: false,
            compact: false,
            prefetch: false,
            page_mode: None,
            skeleton: false,
            reasoning_stream: false,
        }
    }
}

/// Sanitizes legacy persisted reasoning events (`reasoning_done`, covered or orphan
/// `reasoning_delta`, and legacy `ephemeral: true` rows) and coalesces consecutive
/// `assistant_text` delta chunks sharing `(run_id, item_id)` with a non-empty `item_id`.
pub fn sanitize_session_events_for_read(events: Vec<Event>) -> Vec<Event> {
    let mut completed_reasoning: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    for ev in &events {
        if matches!(ev.event_type.as_str(), "reasoning_summary" | "reasoning_text") {
            let run_id = ev.run_id.as_deref().unwrap_or("").trim();
            let item_id = ev.item_id.as_deref().unwrap_or("").trim();
            if !run_id.is_empty() || !item_id.is_empty() {
                completed_reasoning.insert((run_id.to_string(), item_id.to_string()));
            }
        }
    }

    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    let mut orphan_reasoning_idx: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();

    for mut ev in events {
        if ev.event_type == "reasoning_done" {
            continue;
        }
        if ev.extra.get("ephemeral").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        if ev.event_type == "reasoning_delta" {
            let run_id = ev.run_id.as_deref().unwrap_or("").trim().to_string();
            let item_id = ev.item_id.as_deref().unwrap_or("").trim().to_string();
            let has_key = !run_id.is_empty() || !item_id.is_empty();
            if has_key && completed_reasoning.contains(&(run_id.clone(), item_id.clone())) {
                continue;
            }
            if has_key {
                let key = (run_id, item_id);
                if let Some(&idx) = orphan_reasoning_idx.get(&key) {
                    let prev = &mut out[idx];
                    if let Some(chunk) = ev.text.as_deref() {
                        match prev.text.as_mut() {
                            Some(t) => t.push_str(chunk),
                            None => prev.text = Some(chunk.to_string()),
                        }
                    }
                    if prev.reasoning_after_seq.is_none() {
                        prev.reasoning_after_seq = ev.reasoning_after_seq;
                    }
                    let prev_through = prev
                        .extra
                        .get("merged_through_seq")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(prev.seq);
                    let ev_through = ev
                        .extra
                        .get("merged_through_seq")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(ev.seq)
                        .max(ev.seq);
                    if ev_through > prev_through {
                        prev.extra
                            .insert("merged_through_seq".into(), serde_json::json!(ev_through));
                    }
                    continue;
                }
                ev.event_type = "reasoning_summary".to_string();
                ev.phase = Some("summary".to_string());
                ev.delta = None;
                orphan_reasoning_idx.insert(key, out.len());
                out.push(ev);
                continue;
            }
            if ev.text.as_deref().map(str::trim).is_none_or(str::is_empty) {
                continue;
            }
            ev.event_type = "reasoning_summary".to_string();
            ev.phase = Some("summary".to_string());
            ev.delta = None;
            out.push(ev);
            continue;
        }

        if ev.event_type == "assistant_text"
            && ev.delta == Some(true)
            && ev
                .item_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        {
            let item_id = ev.item_id.as_deref().unwrap().trim();
            let run_id = ev.run_id.as_deref().unwrap_or("").trim();
            let can_merge = out.last().is_some_and(|prev| {
                prev.event_type == "assistant_text"
                    && prev.delta == Some(true)
                    && prev.item_id.as_deref().map(str::trim) == Some(item_id)
                    && prev.run_id.as_deref().unwrap_or("").trim() == run_id
            });
            if can_merge {
                let prev = out.last_mut().unwrap();
                if let Some(chunk) = ev.text.as_deref() {
                    match prev.text.as_mut() {
                        Some(t) => t.push_str(chunk),
                        None => prev.text = Some(chunk.to_string()),
                    }
                }
                let prev_through = prev
                    .extra
                    .get("merged_through_seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(prev.seq);
                let ev_through = ev
                    .extra
                    .get("merged_through_seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(ev.seq)
                    .max(ev.seq);
                prev.extra.insert(
                    "merged_through_seq".into(),
                    serde_json::json!(prev_through.max(ev_through)),
                );
                continue;
            }
        }

        out.push(ev);
    }

    if !orphan_reasoning_idx.is_empty() {
        let orphan_positions: std::collections::HashSet<usize> =
            orphan_reasoning_idx.into_values().collect();
        let mut idx = 0usize;
        out.retain(|ev| {
            let cur = idx;
            idx += 1;
            if orphan_positions.contains(&cur)
                && ev.text.as_deref().map(str::trim).is_none_or(str::is_empty)
            {
                return false;
            }
            true
        });
    }

    out
}

/// Sanitize a paginated or streaming read while preserving the final raw sequence
/// number when the page ends mid-stream or mid-pagination on a coalesced
/// `assistant_text` delta run. Keeping only the last chunk unmerged ensures
/// `events.last().seq == raw_max_seq` even for legacy clients whose `?after=`
/// cursor tracks `event.seq` instead of `merged_through_seq`.
fn sanitize_session_events_for_paged_read(mut raw_events: Vec<Event>) -> Vec<Event> {
    let trailing_delta = if raw_events.len() >= 2 {
        let last = &raw_events[raw_events.len() - 1];
        let prev = &raw_events[raw_events.len() - 2];
        let last_item = last.item_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let same_delta_run = last.event_type == "assistant_text"
            && last.delta == Some(true)
            && prev.event_type == "assistant_text"
            && prev.delta == Some(true)
            && last_item.is_some()
            && prev.item_id.as_deref().map(str::trim) == last_item
            && prev.run_id.as_deref().unwrap_or("").trim()
                == last.run_id.as_deref().unwrap_or("").trim();
        if same_delta_run {
            raw_events.pop()
        } else {
            None
        }
    } else {
        None
    };
    let mut out = sanitize_session_events_for_read(raw_events);
    if let Some(last) = trailing_delta {
        out.push(last);
    }
    out
}

async fn get_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<SessionPageQuery>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    if let Some(ref mode) = q.page_mode {
        let normalized = mode.trim().to_ascii_lowercase();
        if !normalized.is_empty() && normalized != "semantic" {
            return ApiError::detail(StatusCode::BAD_REQUEST, "page_mode must be semantic").into_response();
        }
    }
    match tokio::task::spawn_blocking(move || -> Response {
        let Ok(Some(session)) = store.timeline_session(&session_id) else {
            return ApiError::not_found().into_response();
        };
        // Bound both reads to the committed session cursor. A later append must be delivered
        // by the next delta or live stream, never paired with this snapshot's activity.
        let latest_seq = session.latest_event_seq;
        let before = Some(q.before.unwrap_or(i64::MAX).min(latest_seq.saturating_add(1)));
        let limit = q.limit.clamp(1, 1000);
        let filter = if q.compact {
            EventPageFilter::Compact
        } else if q.visible {
            EventPageFilter::Visible
        } else {
            EventPageFilter::All
        };
        let page_tail = q.tail && q.after <= 0;
        // load-bearing: native DesktopHost `timeline:open` (after=0, !prefetch, !skeleton, !compact)
        // reads `files` from GET /api/sessions/:id. Incremental deltas, prefetch, compact, and
        // skeleton clients use dedicated ETag-revalidated `/files` and `/pins` routes, so skip the
        // extra DB queries and payload bytes for them (pins has no consumer on this route at all).
        let include_files = q.after == 0 && !q.prefetch && !q.skeleton && !q.compact;
        if page_tail {
            match store.load_events_page_raw_json_filtered(&session_id, before, limit, q.skeleton, filter) {
                Ok(raw_events) => {
                    let raw_count = raw_events.len();
                    let window_count = store
                        .count_events_window_filtered(&session_id, 0, before, filter)
                        .unwrap_or(raw_count);
                    let events_omitted_before = window_count.saturating_sub(raw_count);
                    let has_more = events_omitted_before > 0;
                    let needs_sanitize = raw_events.iter().any(|s| {
                        s.contains("\"reasoning_delta\"")
                            || s.contains("\"reasoning_done\"")
                            || s.contains("\"delta\":true")
                            || s.contains("\"delta\": true")
                            || s.contains("\"ephemeral\":true")
                            || s.contains("\"ephemeral\": true")
                    });
                    let raw_events = if needs_sanitize {
                        let parsed: Vec<Event> = raw_events
                            .iter()
                            .filter_map(|s| serde_json::from_str::<Event>(s).ok())
                            .collect();
                        sanitize_session_events_for_paged_read(parsed)
                            .into_iter()
                            .filter_map(|ev| serde_json::to_string(&ev).ok())
                            .collect()
                    } else {
                        raw_events
                    };
                    let total = raw_events.len();
                    let sess_json = serde_json::to_string(&session).unwrap_or_else(|_| "{}".into());
                    let queued_json = serde_json::to_string(&store.list_queued(&session_id).unwrap_or_default())
                        .unwrap_or_else(|_| "[]".into());
                    let files_json = include_files.then(|| {
                        serde_json::to_string(&store.list_files(&session_id).unwrap_or_default())
                            .unwrap_or_else(|_| "[]".into())
                    });
                    let mut out = String::with_capacity(
                        sess_json.len()
                            + raw_events.iter().map(|s| s.len() + 1).sum::<usize>()
                            + files_json.as_ref().map_or(0, String::len)
                            + 256,
                    );
                    out.push_str(r#"{"session":"#);
                    out.push_str(&sess_json);
                    out.push_str(r#","events":["#);
                    for (idx, ev) in raw_events.iter().enumerate() {
                        if idx > 0 {
                            out.push(',');
                        }
                        out.push_str(ev);
                    }
                    out.push_str(r#"],"total":"#);
                    out.push_str(&total.to_string());
                    out.push_str(r#","event_count":"#);
                    out.push_str(&window_count.to_string());
                    out.push_str(r#","events_omitted_before":"#);
                    out.push_str(&events_omitted_before.to_string());
                    out.push_str(r#","events_omitted_after":0,"has_more":"#);
                    out.push_str(if has_more { "true" } else { "false" });
                    out.push_str(r#","queued_turns":"#);
                    out.push_str(&queued_json);
                    if let Some(files_json) = files_json {
                        out.push_str(r#","files":"#);
                        out.push_str(&files_json);
                    }
                    out.push_str(r#","latest_seq":"#);
                    out.push_str(&latest_seq.to_string());
                    if q.reasoning_stream {
                        let rs_json = store
                            .reasoning_stream_snapshot_if_active(&session_id)
                            .and_then(|snap| serde_json::to_string(&snap).ok())
                            .unwrap_or_else(|| "null".into());
                        out.push_str(r#","reasoning_stream":"#);
                        out.push_str(&rs_json);
                    }
                    out.push('}');
                    return (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
                            (header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache")),
                        ],
                        out,
                    )
                        .into_response();
                }
                Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
            }
        }
        match store.load_events_page_filtered(&session_id, q.after, before, limit, false, q.skeleton, filter) {
            Ok(raw_events) => {
                let raw_count = raw_events.len();
                let window_count = store
                    .count_events_window_filtered(&session_id, q.after, before, filter)
                    .unwrap_or(raw_count);
                let events_omitted_after = window_count.saturating_sub(raw_count);
                let has_more = events_omitted_after > 0;
                let events = sanitize_session_events_for_paged_read(raw_events);
                let queued_turns = store.list_queued(&session_id).unwrap_or_default();
                let mut resp = serde_json::json!({
                    "session": session,
                    "events": events,
                    "total": events.len(),
                    "event_count": window_count,
                    "events_omitted_before": 0,
                    "events_omitted_after": events_omitted_after,
                    "has_more": has_more,
                    "queued_turns": queued_turns,
                    "latest_seq": latest_seq
                });
                if include_files {
                    resp.as_object_mut().unwrap().insert(
                        "files".into(),
                        serde_json::to_value(&store.list_files(&session_id).unwrap_or_default())
                            .unwrap_or_else(|_| serde_json::json!([])),
                    );
                }
                if q.reasoning_stream {
                    resp.as_object_mut().unwrap().insert(
                        "reasoning_stream".into(),
                        store
                            .reasoning_stream_snapshot_if_active(&session_id)
                            .and_then(|snap| serde_json::to_value(&snap).ok())
                            .unwrap_or(serde_json::Value::Null),
                    );
                }
                Json(resp).into_response()
            }
            Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        }
    })
    .await
    {
        Ok(resp) => resp,
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn patch_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let store_bg = store.clone();
    let sid_bg = session_id.clone();
    let outcome = match tokio::task::spawn_blocking(move || -> Result<(Session, bool), Response> {
        let Ok(Some(existing)) = store_bg.get_session(&sid_bg) else {
            return Err(ApiError::not_found().into_response());
        };
        let custom = existing.codex_provider.as_deref() == Some("custom") || body["codex_provider"] == "custom";
        if custom && ["provider_session_id", "codex_thread_id", "codex_provider_revision", "codex_provider_catalog"]
            .iter().any(|k| body.get(k).is_some()) {
            return Err(ApiError::detail(StatusCode::CONFLICT, "A custom endpoint's native thread is managed by the server.").into_response());
        }
        if let Some(req_backend) = body.get("backend") {
            if let Ok(b) = serde_json::from_value::<Backend>(req_backend.clone()) {
                if b != existing.backend && (existing.running || existing.backend_locked) {
                    return Err(ApiError::detail(
                        StatusCode::CONFLICT,
                        "Cannot switch backend while session is busy or already started",
                    )
                    .into_response());
                }
            }
        }
        let archiving = body.get("archived").and_then(|v| v.as_bool()) == Some(true) && !existing.archived;
        match store_bg.patch_session(&sid_bg, &body) {
            Ok(s) => {
                if body.get("folder").is_some() {
                    let _ = crate::surfaces_folders::SurfacesFoldersStore::new(
                        store_bg.clone(),
                        store_bg.state_dir().to_path_buf(),
                    )
                    .remember_folder(s.folder.as_deref());
                }
                if archiving {
                    store_bg.close_pty(&sid_bg);
                    if let Some(jobs) = store_bg.jobs_owner() {
                        jobs.pause_for_session(&sid_bg);
                    }
                }
                Ok((s, archiving))
            }
            Err(e) if custom => Err(ApiError::detail(StatusCode::CONFLICT, e.to_string()).into_response()),
            Err(e) if body.get("codex_provider").is_some() => Err(ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()).into_response()),
            Err(e) => Err(ApiError::detail(StatusCode::NOT_FOUND, e.to_string()).into_response()),
        }
    })
    .await
    {
        Ok(res) => res,
        Err(e) => return ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match outcome {
        Ok((s, archiving)) => {
            if archiving {
                let _ = crate::port_tunnel::retire_session_tunnels(&session_id).await;
            }
            (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response()
        }
        Err(resp) => resp,
    }
}

async fn delete_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let sid_bg = session_id.clone();
    let store_bg = store.clone();
    match tokio::task::spawn_blocking(move || store_bg.delete_session_checked(&sid_bg)).await {
        Ok(Ok(true)) => {
            if let Some(jobs) = store.jobs_owner() {
                jobs.delete_for_session(&session_id);
            }
            let _ = crate::port_tunnel::retire_session_tunnels(&session_id).await;
            (StatusCode::OK, Json(serde_json::json!({ "ok": true, "deleted": true }))).into_response()
        }
        Ok(Ok(false)) => ApiError::not_found().into_response(),
        Ok(Err(e)) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct RewindBody {
    #[serde(default)]
    pub(crate) to_run_id: Option<String>,
    #[serde(default)]
    pub(crate) through_seq: Option<i64>,
    #[serde(default)]
    pub(crate) to_seq: Option<i64>,
    #[serde(default)]
    pub(crate) expected_latest_seq: Option<i64>,
    #[serde(default)]
    pub(crate) confirmed: Option<bool>,
    #[serde(default)]
    pub(crate) restore_checkpoint: Option<bool>,
    #[serde(default)]
    pub(crate) expected_git_revision: Option<String>,
}

fn rewind_is_internal_purpose(ev: &agentsdock_proto::Event) -> bool {
    matches!(
        ev.purpose.as_deref(),
        Some(
            "restart_resume"
                | "title_generation"
                | "cross_chat_handoff_delivery"
                | "chat_mailbox_wake"
                | "handoff_digest_delivery"
                | "side_chat"
        )
    )
}

fn rewind_is_completed_turn(ev: &agentsdock_proto::Event) -> bool {
    ev.event_type == "turn_finished" && ev.is_error != Some(true)
}

fn find_claude_transcript_path(claude_session_id: &str) -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
    let projects = home.join(".claude").join("projects");
    if !projects.is_dir() {
        return None;
    }
    let filename = format!("{claude_session_id}.jsonl");
    for entry in std::fs::read_dir(&projects).ok()?.flatten() {
        let candidate = entry.path().join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn claude_user_prompt_text(row: &serde_json::Value) -> String {
    match row.pointer("/message/content") {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn find_prior_claude_uuid(lines: &[&str], before_idx: usize) -> Option<String> {
    for prior in lines[..before_idx].iter().rev() {
        if !prior.contains("\"uuid\"") {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(prior) {
            if let Some(u) = v.get("uuid").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                return Some(u.to_string());
            }
        }
    }
    None
}

fn claude_cutoff_behind_compaction_lines(lines: &[&str], cutoff_uuid: &str) -> bool {
    let mut seen = false;
    for line in lines {
        if !seen {
            if line.contains(cutoff_uuid) {
                if let Ok(row) = serde_json::from_str::<serde_json::Value>(line) {
                    if row.get("uuid").and_then(|v| v.as_str()) == Some(cutoff_uuid) {
                        seen = true;
                    }
                }
            }
        } else if line.contains("\"compact_boundary\"") {
            if let Ok(row) = serde_json::from_str::<serde_json::Value>(line) {
                if row.get("type").and_then(|v| v.as_str()) == Some("system")
                    && row.get("subtype").and_then(|v| v.as_str()) == Some("compact_boundary")
                {
                    return true;
                }
            }
        }
    }
    false
}

const CLAUDE_COMPACTION_REFUSAL_MSG: &str = "Claude compacted this session's context after the point it would resume from, so it cannot resume there. The chat was left unchanged.";

/// Verify a cached `claude_last_uuid` exists in the transcript and is not behind a
/// `compact_boundary`. Returns `Ok(true)` if valid, `Ok(false)` if missing (caller should fall
/// back to full transcript matching), or `Err(...)` if behind compaction.
fn claude_verify_cached_cutoff(
    claude_session_id: &str,
    cutoff_uuid: &str,
) -> Result<bool, &'static str> {
    let Some(path) = find_claude_transcript_path(claude_session_id) else {
        return Ok(false);
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    if !raw.contains(cutoff_uuid) {
        return Ok(false);
    }
    let lines: Vec<&str> = raw.lines().collect();
    let mut found = false;
    for line in &lines {
        if !found {
            if line.contains(cutoff_uuid) {
                if let Ok(row) = serde_json::from_str::<serde_json::Value>(line) {
                    if row.get("uuid").and_then(|v| v.as_str()) == Some(cutoff_uuid) {
                        found = true;
                        if !raw.contains("\"compact_boundary\"") {
                            return Ok(true);
                        }
                    }
                }
            }
        } else if line.contains("\"compact_boundary\"") {
            if let Ok(row) = serde_json::from_str::<serde_json::Value>(line) {
                if row.get("type").and_then(|v| v.as_str()) == Some("system")
                    && row.get("subtype").and_then(|v| v.as_str()) == Some("compact_boundary")
                {
                    return Err(CLAUDE_COMPACTION_REFUSAL_MSG);
                }
            }
        }
    }
    Ok(found)
}

fn claude_rewind_cutoff_uuid(
    claude_session_id: &str,
    target_prompt: Option<&str>,
    prefix_user_turns: usize,
    prefix_completed_turns: usize,
) -> Result<Option<String>, &'static str> {
    let Some(path) = find_claude_transcript_path(claude_session_id) else {
        return Ok(None);
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    let lines: Vec<&str> = raw.lines().collect();
    let trimmed_target = target_prompt.map(str::trim).filter(|s| !s.is_empty());

    // Enumerate real main-chain user prompt rows in transcript order using byte pre-filtering so
    // large assistant/tool_result frames are skipped without JSON deserialization.
    let mut real_users: Vec<(usize, String, Option<String>)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if !line.contains("\"user\"")
            || line.contains("\"isMeta\":true")
            || line.contains("\"isMeta\": true")
            || line.contains("\"isSidechain\":true")
            || line.contains("\"isSidechain\": true")
            || line.contains("\"isCompactSummary\":true")
            || line.contains("\"isCompactSummary\": true")
            || line.contains("\"tool_result\"")
        {
            continue;
        }
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if row.get("type").and_then(|v| v.as_str()) != Some("user")
            || row.get("isSidechain").and_then(|v| v.as_bool()) == Some(true)
            || row.get("isMeta").and_then(|v| v.as_bool()) == Some(true)
            || row.get("isCompactSummary").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        let has_tool_result = row
            .pointer("/message/content")
            .and_then(|c| c.as_array())
            .is_some_and(|arr| {
                arr.iter()
                    .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            });
        if has_tool_result {
            continue;
        }
        let text = claude_user_prompt_text(&row);
        let parent = row
            .get("parentUuid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        real_users.push((idx, text, parent));
    }

    let resolve_parent = |row_idx: usize, parent: Option<&str>| -> Option<String> {
        if let Some(p) = parent {
            return Some(p.to_string());
        }
        find_prior_claude_uuid(&lines, row_idx)
    };

    // 1. Prefer the exact `prefix_user_turns`-th real user prompt (0-based) so repeated prompts
    //    (e.g. "continue" in turns 2 and 3) rewind to the exact selected turn, not the last copy.
    let mut chosen: Option<String> = None;
    if let Some((row_idx, text, parent)) = real_users.get(prefix_user_turns) {
        let prompt_ok = trimmed_target
            .map(|needle| text == needle || text.starts_with(needle))
            .unwrap_or(true);
        if prompt_ok {
            chosen = resolve_parent(*row_idx, parent.as_deref());
        }
    }

    // 2. If transcript turn index diverged (e.g. imported/restarted turns), match prompt text
    //    closest to `prefix_user_turns` rather than blindly taking the final occurrence.
    if chosen.is_none() {
        if let Some(needle) = trimmed_target {
            let exact: Vec<usize> = real_users
                .iter()
                .enumerate()
                .filter(|(_, (_, text, _))| text == needle)
                .map(|(u_idx, _)| u_idx)
                .collect();
            let candidates = if !exact.is_empty() {
                exact
            } else {
                real_users
                    .iter()
                    .enumerate()
                    .filter(|(_, (_, text, _))| text.starts_with(needle))
                    .map(|(u_idx, _)| u_idx)
                    .collect()
            };
            if let Some(&best_u_idx) = candidates
                .iter()
                .min_by_key(|&&u_idx| u_idx.abs_diff(prefix_user_turns))
            {
                let (row_idx, _, parent) = &real_users[best_u_idx];
                chosen = resolve_parent(*row_idx, parent.as_deref());
            }
        }
    }

    // 3. Positional fallback using completed turns before the target.
    if chosen.is_none() && prefix_completed_turns > 0 {
        if let Some((row_idx, _, parent)) = real_users.get(prefix_completed_turns) {
            chosen = resolve_parent(*row_idx, parent.as_deref());
        }
    }

    if let Some(ref cutoff) = chosen {
        if raw.contains("\"compact_boundary\"") && claude_cutoff_behind_compaction_lines(&lines, cutoff) {
            return Err(CLAUDE_COMPACTION_REFUSAL_MSG);
        }
    }

    Ok(chosen)
}

pub(crate) async fn execute_session_rewind(
    store: &Arc<ServerStore>,
    session_id: &str,
    body: RewindBody,
) -> Result<serde_json::Value, ApiError> {
    // load-bearing: serialize rewinds per session and detach execution so client timeout or
    // disconnect during a multi-GB provider copy (e.g. Cursor store.db on NFS) never drops
    // the request before SQLite commits or leaks duplicate orphan copies. Retries see
    // 409 rewind_provider_busy while in flight, then hit history_rewound idempotent replay.
    let Some(rewind_guard) = store.try_begin_session_rewind(session_id) else {
        return Err(ApiError::rewind_provider_busy(
            2,
            "A rewind is already in progress for this chat.",
        ));
    };
    let store = Arc::clone(store);
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        let _guard = rewind_guard;
        execute_session_rewind_inner(&store, &session_id, body).await
    })
    .await
    .map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

async fn execute_session_rewind_inner(
    store: &Arc<ServerStore>,
    session_id: &str,
    body: RewindBody,
) -> Result<serde_json::Value, ApiError> {
    if body.confirmed == Some(false) {
        return Err(ApiError::detail_value(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "rewind_confirmation_required",
                "message": "Rewinding permanently removes chat history and requires explicit confirmed=true.",
            }),
        ));
    }
    let Ok(Some(sess)) = store.get_session(session_id) else {
        return Err(ApiError::not_found());
    };
    if sess.running || store.is_session_running(session_id) {
        return Err(ApiError::rewind_provider_busy(
            2,
            "Wait for the active turn to finish before rewinding or restoring this chat.",
        ));
    }
    if !store.list_queued(session_id).unwrap_or_default().is_empty() {
        return Err(ApiError::rewind_provider_busy(
            2,
            "Remove queued turns before rewinding or restoring this chat.",
        ));
    }
    let durable_latest = sess
        .latest_event_seq
        .max(store.max_event_seq(session_id).unwrap_or(0));
    if let Some(expected) = body.expected_latest_seq {
        if expected != durable_latest {
            return Err(ApiError::stale_latest_seq(expected, durable_latest));
        }
    }

    let events = store
        .load_all_events_asc(session_id)
        .map_err(|e| ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let req_run_id = body
        .to_run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let (target_index, from_seq, resolved_run_id) = if let Some(ref run_id) = req_run_id {
        let found = events.iter().position(|ev| {
            matches!(ev.event_type.as_str(), "turn_started" | "turn_steered")
                && ev.run_id.as_deref() == Some(run_id.as_str())
                && body.to_seq.map_or(true, |s| ev.seq == s)
        });
        match found {
            Some(idx) => {
                if events[idx].event_type == "turn_steered" && sess.backend != Backend::Claude {
                    return Err(ApiError::detail_value(
                        StatusCode::CONFLICT,
                        serde_json::json!({
                            "code": "rewind_steer_unsupported",
                            "message": "This chat cannot rewind to a message sent while the agent worked; edit the message that started that turn.",
                        }),
                    ));
                }
                (idx, events[idx].seq, Some(run_id.clone()))
            }
            None => {
                // Idempotent replay: if a slow retry arrives right after this exact rewind already committed,
                // answer with the recorded rewind range so the edited message can still be sent.
                for ev in events.iter().rev() {
                    if ev.event_type == "turn_started" {
                        break;
                    }
                    if ev.event_type == "history_rewound"
                        && ev.extra.get("to_run_id").and_then(|v| v.as_str()) == Some(run_id.as_str())
                        && body.to_seq.map_or(true, |s| {
                            ev.extra.get("from_seq").and_then(|v| v.as_i64()) == Some(s)
                        })
                    {
                        let f = ev.extra.get("from_seq").and_then(|v| v.as_i64()).unwrap_or(0);
                        let t = ev.extra.get("through_seq").and_then(|v| v.as_i64()).unwrap_or(0);
                        let rem = ev.extra.get("removed_events").and_then(|v| v.as_u64()).unwrap_or(0);
                        let pr = ev.extra.get("provider_rewind").cloned().unwrap_or(serde_json::Value::Null);
                        return Ok(serde_json::json!({
                            "ok": true,
                            "from_seq": f,
                            "through_seq": t,
                            "removed_events": rem,
                            "deleted": rem,
                            "provider_rewind": pr,
                            "history_revision": sess.history_revision,
                            "session": sess,
                            "replayed": true,
                        }));
                    }
                }
                return Err(ApiError::detail_value(
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "code": "rewind_target_not_found",
                        "message": "That turn is no longer in this chat's history.",
                    }),
                ));
            }
        }
    } else if let Some(to_seq) = body.to_seq {
        // `to_seq` is inclusive of the first event to remove (matching `to_run_id` semantics).
        let idx = events
            .iter()
            .position(|ev| ev.seq >= to_seq)
            .unwrap_or(events.len());
        let rid = events.get(idx).and_then(|ev| ev.run_id.clone());
        (idx, to_seq, rid)
    } else if let Some(through_seq) = body.through_seq {
        // Legacy direct-cut contract: keep `seq <= through_seq`, remove `seq > through_seq`.
        let cut_from = through_seq.saturating_add(1);
        let idx = events
            .iter()
            .position(|ev| ev.seq >= cut_from)
            .unwrap_or(events.len());
        let rid = events.get(idx).and_then(|ev| ev.run_id.clone());
        (idx, cut_from, rid)
    } else {
        return Err(ApiError::detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "to_run_id, to_seq, or through_seq is required",
        ));
    };

    let prefix = &events[..target_index.min(events.len())];
    let removed = &events[target_index.min(events.len())..];

    let prefix_completed_turns = prefix.iter().filter(|ev| rewind_is_completed_turn(ev)).count();
    let prefix_user_turns = prefix
        .iter()
        .filter(|ev| ev.event_type == "turn_started" && !rewind_is_internal_purpose(ev))
        .count();

    // Perform native provider rewind BEFORE truncating local SQLite events so any provider
    // refusal leaves the chat completely unchanged (fail-closed).
    let mut created_cursor_copy_dir: Option<std::path::PathBuf> = None;
    let (provider_rewind, provider_update) = match sess.backend {
        Backend::Gemini => {
            let gemini_sid = crate::providers::existing_resume_id(&sess);
            if gemini_sid.is_none() || prefix_user_turns == 0 {
                (
                    Some("gemini_reset".to_string()),
                    crate::store::ProviderRewindUpdate::Clear,
                )
            } else {
                let sid = gemini_sid.unwrap();
                let recorded_prompts = resolved_run_id
                    .as_deref()
                    .and_then(|rid| {
                        removed.iter().find_map(|ev| {
                            if ev.event_type == "process_started" && ev.run_id.as_deref() == Some(rid) {
                                ev.extra
                                    .get("gemini_prompt_count")
                                    .and_then(|v| v.as_u64())
                                    .map(|n| n as usize)
                            } else {
                                None
                            }
                        })
                    });
                let removed_runs_reached = {
                    let mut reached = std::collections::HashSet::<String>::new();
                    for ev in removed {
                        if matches!(
                            ev.event_type.as_str(),
                            "turn_finished" | "turn_stopped" | "assistant_text" | "assistant_message" | "reasoning_summary" | "tool_started"
                        ) {
                            if let Some(rid) = ev.run_id.as_deref().filter(|s| !s.is_empty()) {
                                reached.insert(rid.to_string());
                            }
                        }
                    }
                    removed
                        .iter()
                        .filter(|ev| {
                            ev.event_type == "turn_started"
                                && !rewind_is_internal_purpose(ev)
                                && ev
                                    .run_id
                                    .as_deref()
                                    .is_some_and(|rid| reached.contains(rid))
                        })
                        .count()
                };
                let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
                let sid_clone = sid.clone();
                let copy_outcome = tokio::task::spawn_blocking(move || -> Result<(Option<String>, crate::store::ProviderRewindUpdate), String> {
                    let Some(home) = home else {
                        return Err("HOME is not set; Antigravity conversation store is unavailable.".into());
                    };
                    let available = crate::gemini_history::prompt_count(&home, &sid_clone)
                        .map_err(|_| "The Antigravity conversation from before that turn is no longer available. The chat was left unchanged.".to_string())?;
                    let keep = match recorded_prompts {
                        Some(exact) => {
                            if available < exact {
                                return Err("The Antigravity conversation from before that turn is no longer available. The chat was left unchanged.".into());
                            }
                            exact
                        }
                        None => {
                            if removed_runs_reached == 0 {
                                available
                            } else {
                                available.saturating_sub(removed_runs_reached)
                            }
                        }
                    };
                    if keep == 0 {
                        return Ok((Some("gemini_reset".into()), crate::store::ProviderRewindUpdate::Clear));
                    }
                    if available <= keep {
                        return Ok((None, crate::store::ProviderRewindUpdate::Keep));
                    }
                    let copy_id = crate::gemini_history::copy_conversation(&home, &sid_clone, Some(keep), None)
                        .map_err(|_| "The Antigravity conversation from before that turn is no longer available. The chat was left unchanged.".to_string())?;
                    Ok((Some("gemini_fork".into()), crate::store::ProviderRewindUpdate::Replace(copy_id)))
                })
                .await;
                match copy_outcome {
                    Ok(Ok(pair)) => pair,
                    Ok(Err(msg)) => {
                        return Err(ApiError::detail_value(
                            StatusCode::CONFLICT,
                            serde_json::json!({
                                "code": "rewind_provider_unavailable",
                                "message": msg,
                            }),
                        ));
                    }
                    Err(_) => {
                        return Err(ApiError::detail_value(
                            StatusCode::CONFLICT,
                            serde_json::json!({
                                "code": "rewind_provider_unavailable",
                                "message": "The Antigravity conversation could not be rewound. The chat was left unchanged.",
                            }),
                        ));
                    }
                }
            }
        }
        Backend::Claude => {
            let claude_sid = crate::providers::existing_resume_id(&sess);
            if claude_sid.is_none() || prefix_completed_turns == 0 {
                (
                    Some("claude_reset".to_string()),
                    crate::store::ProviderRewindUpdate::Clear,
                )
            } else {
                let csid = claude_sid.unwrap();
                // O(1) fast path: check cached `claude_last_uuid` persisted on the last kept turn,
                // verifying it exists in the transcript and is not behind a `compact_boundary`.
                let cached_uuid = events[..target_index].iter().rev().find_map(|ev| {
                    ev.extra
                        .get("claude_last_uuid")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                });
                let target_prompt = events
                    .get(target_index)
                    .and_then(|ev| ev.prompt.clone());
                let csid_clone = csid.clone();
                let cutoff_res = tokio::task::spawn_blocking(move || {
                    if let Some(uuid) = cached_uuid {
                        if claude_verify_cached_cutoff(&csid_clone, &uuid)? {
                            return Ok(Some(uuid));
                        }
                    }
                    claude_rewind_cutoff_uuid(
                        &csid_clone,
                        target_prompt.as_deref(),
                        prefix_user_turns,
                        prefix_completed_turns,
                    )
                })
                .await
                .unwrap_or(Ok(None));
                match cutoff_res {
                    Ok(Some(uuid)) => (
                        Some("claude_fork".to_string()),
                        crate::store::ProviderRewindUpdate::ClaudeFork {
                            fork_from: csid,
                            resume_session_at: uuid,
                        },
                    ),
                    Err(msg) => {
                        return Err(ApiError::detail_value(
                            StatusCode::CONFLICT,
                            serde_json::json!({
                                "code": "rewind_provider_unavailable",
                                "message": msg,
                            }),
                        ));
                    }
                    Ok(None) => {
                        return Err(ApiError::detail_value(
                            StatusCode::CONFLICT,
                            serde_json::json!({
                                "code": "rewind_provider_unavailable",
                                "message": "The Claude transcript snapshot before that turn is unavailable. The chat was left unchanged.",
                            }),
                        ));
                    }
                }
            }
        }
        Backend::Codex => {
            let codex_tid = crate::providers::existing_resume_id(&sess);
            let removed_reached = removed
                .iter()
                .filter(|ev| ev.event_type == "turn_started" && !rewind_is_internal_purpose(ev))
                .filter(|ev| {
                    let rid = ev.run_id.as_deref().unwrap_or("");
                    let terminal = removed
                        .iter()
                        .find(|e| e.event_type == "turn_finished" && e.run_id.as_deref() == Some(rid));
                    match terminal {
                        None => true,
                        Some(t) => t.exit_code == Some(0) || t.extra.get("provider_turn_id").is_some() || t.is_error != Some(true),
                    }
                })
                .count();
            if codex_tid.is_none() || prefix_completed_turns == 0 {
                (
                    Some("codex_reset".to_string()),
                    crate::store::ProviderRewindUpdate::Clear,
                )
            } else if removed_reached == 0 {
                (None, crate::store::ProviderRewindUpdate::Keep)
            } else {
                let tid = codex_tid.unwrap();
                let mut last_turn_id = prefix.iter().rev().find_map(|ev| {
                    if !rewind_is_completed_turn(ev) {
                        return None;
                    }
                    ev.extra
                        .get("provider_turn_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                });
                let mut before_turn_id = removed.iter().find_map(|ev| {
                    ev.extra
                        .get("provider_turn_id")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                });
                let mgr_opt = crate::providers::codex_manager(&store, &sess).ok();
                if let Some(mgr) = mgr_opt {
                    let codex_outcome: anyhow::Result<(Option<String>, crate::store::ProviderRewindUpdate)> = async {
                        mgr.attach_store(store.clone());
                        mgr.set_interactive(true);
                        mgr.start().await?;
                        let policy = crate::codex_app_server::resolve_codex_policy(&sess, crate::codex_app_server::CODEX_DEFAULT_SANDBOX_MODE);
                        let mut resume_overrides = serde_json::json!({
                            "approvalPolicy": policy.approval_policy,
                            "sandbox": policy.sandbox_mode,
                            "approvalsReviewer": policy.approvals_reviewer,
                        });
                        if let Some(ref cwd) = sess.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            resume_overrides["cwd"] = serde_json::json!(cwd);
                        }
                        let already_loaded = mgr.is_thread_loaded(&tid);
                        if !already_loaded {
                            let _ = mgr.resume_thread(&tid, resume_overrides.clone()).await;
                        }
                        if last_turn_id.is_none() || before_turn_id.is_none() {
                            let turns_res = match mgr.list_thread_turns(&tid).await {
                                Ok(t) => Ok(t),
                                Err(_) if already_loaded => {
                                    let _ = mgr.resume_thread(&tid, resume_overrides.clone()).await;
                                    mgr.list_thread_turns(&tid).await
                                }
                                Err(e) => Err(e),
                            };
                            if let Ok(turns) = turns_res {
                                if turns.len() > removed_reached {
                                    let keep_count = turns.len() - removed_reached;
                                    if last_turn_id.is_none() && keep_count > 0 {
                                        last_turn_id = Some(turns[keep_count - 1].clone());
                                    }
                                    if before_turn_id.is_none() {
                                        before_turn_id = Some(turns[keep_count].clone());
                                    }
                                }
                            }
                        }
                        // Prefer native `thread/fork` at `lastTurnId` (`excludeTurns: true`),
                        // matching Python server parity on codex-cli >= 0.174 where `thread/rollback`
                        // is absent. Fall back to `thread/revert` (`beforeTurnId`), then legacy `thread/rollback`.
                        let mut last_err: Option<anyhow::Error> = None;
                        if let Some(ref cutoff) = last_turn_id {
                            let mut fork_params = resume_overrides.clone();
                            if let Some(obj) = fork_params.as_object_mut() {
                                obj.insert("lastTurnId".into(), serde_json::json!(cutoff));
                                obj.insert("excludeTurns".into(), serde_json::json!(true));
                            }
                            let fork_res = match mgr.fork_thread(&tid, fork_params.clone()).await {
                                Ok(v) => Ok(v),
                                Err(_) if already_loaded => {
                                    let _ = mgr.resume_thread(&tid, resume_overrides.clone()).await;
                                    mgr.fork_thread(&tid, fork_params).await
                                }
                                Err(e) => Err(e),
                            };
                            match fork_res {
                                Ok(forked_tid) if !forked_tid.is_empty() && forked_tid != tid => {
                                    let _ = mgr.unsubscribe_thread(&tid).await;
                                    return Ok((
                                        Some("codex_fork".to_string()),
                                        crate::store::ProviderRewindUpdate::Replace(forked_tid),
                                    ));
                                }
                                Ok(_) => {
                                    last_err = Some(anyhow::anyhow!("thread/fork returned source thread id"));
                                }
                                Err(err) => {
                                    last_err = Some(err);
                                }
                            }
                        }
                        if let Some(ref before_tid) = before_turn_id {
                            match mgr.revert_thread(&tid, before_tid).await {
                                Ok(_) => {
                                    return Ok((
                                        Some("codex_revert".to_string()),
                                        crate::store::ProviderRewindUpdate::Keep,
                                    ));
                                }
                                Err(err) => {
                                    last_err = Some(err);
                                }
                            }
                        }
                        match mgr.rollback_thread(&tid, removed_reached as u32).await {
                            Ok(_) => Ok((
                                Some("codex_rollback".to_string()),
                                crate::store::ProviderRewindUpdate::Keep,
                            )),
                            Err(err) => Err(last_err.unwrap_or(err)),
                        }
                    }
                    .await;
                    match codex_outcome {
                        Ok(pair) => pair,
                        Err(err) => {
                            tracing::warn!(session = %session_id, thread = %tid, error = %err, "codex rewind failed");
                            return Err(ApiError::detail_value(
                                StatusCode::CONFLICT,
                                serde_json::json!({
                                    "code": "rewind_provider_unavailable",
                                    "message": "Codex could not rewind the thread to before that turn. The chat was left unchanged.",
                                }),
                            ));
                        }
                    }
                } else {
                    return Err(ApiError::detail_value(
                        StatusCode::CONFLICT,
                        serde_json::json!({
                            "code": "rewind_provider_unavailable",
                            "message": "Codex is not available to rewind this thread. The chat was left unchanged.",
                        }),
                    ));
                }
            }
        }
        Backend::Cursor => {
            let cursor_sid = crate::providers::existing_resume_id(&sess);
            let is_imported = |ev: &agentsdock_proto::Event| -> bool {
                ev.extra.get("imported").and_then(|v| v.as_bool()) == Some(true)
                    || ev.extra.get("source").and_then(|v| v.as_str()) == Some("imported_history")
            };
            if events
                .get(target_index)
                .and_then(|ev| ev.extra.get("forked"))
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                if cursor_sid.is_some() {
                    (
                        Some("cursor_reset".to_string()),
                        crate::store::ProviderRewindUpdate::Clear,
                    )
                } else {
                    (None, crate::store::ProviderRewindUpdate::Keep)
                }
            } else {
                // Match `server/agent_server.py::cursor_rewind_root`: find the first removed event
                // of a turn that actually reached Cursor's conversation (a non-standalone Cursor
                // `process_started` or an imported `turn_started`). Turns stopped/errored before
                // spawning `cursor-agent` never mutated Cursor's store, so leave it untouched.
                let standalone_runs: std::collections::HashSet<&str> = events
                    .iter()
                    .filter(|ev| {
                        ev.event_type == "turn_started"
                            && ev
                                .extra
                                .get("provider_context_mode")
                                .and_then(|v| v.as_str())
                                == Some("standalone")
                    })
                    .filter_map(|ev| ev.run_id.as_deref().filter(|s| !s.is_empty()))
                    .collect();
                let reached = removed.iter().find(|ev| {
                    (ev.event_type == "process_started"
                        && ev.backend.map(|b| b == Backend::Cursor).unwrap_or(true)
                        && !ev
                            .run_id
                            .as_deref()
                            .is_some_and(|rid| standalone_runs.contains(rid)))
                        || (ev.event_type == "turn_started" && is_imported(ev))
                });
                match reached {
                    None => {
                        // Nothing removed reached Cursor; keep the existing Cursor conversation intact.
                        (None, crate::store::ProviderRewindUpdate::Keep)
                    }
                    Some(reached) => {
                    let recorded = reached
                        .extra
                        .get("cursor_root_blob_id")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    if recorded.as_deref() == Some("") {
                        (
                            Some("cursor_reset".to_string()),
                            crate::store::ProviderRewindUpdate::Clear,
                        )
                    } else if recorded.is_none() && cursor_sid.is_none() {
                        (None, crate::store::ProviderRewindUpdate::Keep)
                    } else if cursor_sid.is_none() || prefix_completed_turns == 0 {
                        (
                            Some("cursor_reset".to_string()),
                            crate::store::ProviderRewindUpdate::Clear,
                        )
                    } else {
                        let cur_sid = cursor_sid.unwrap();
                        let Some(config_root) = crate::cursor_runner::cursor_config_root() else {
                            return Err(ApiError::detail_value(
                                StatusCode::CONFLICT,
                                serde_json::json!({
                                    "code": "rewind_provider_unavailable",
                                    "message": "The Cursor conversation from before that turn is no longer available. The chat was left unchanged.",
                                }),
                            ));
                        };
                        let cwd = sess
                            .cwd
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| store.default_cwd().to_string_lossy().into_owned());
                        let source_cwd = sess
                            .extra
                            .get("cursor_session_cwd")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);

                        let resolved_root_blob: String = match recorded {
                            Some(rb) => rb,
                            None => {
                                // Unrecorded root blob (e.g. older server or imported turn):
                                // fall back to uniquely matching the turn's prompt in store.db.
                                let run_id = reached.run_id.as_deref().unwrap_or("");
                                let turn_rows: Vec<usize> = events
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, ev)| ev.event_type == "turn_started")
                                    .map(|(idx, _)| idx)
                                    .collect();
                                let turn_pos = turn_rows.iter().position(|&idx| {
                                    !run_id.is_empty()
                                        && events[idx].run_id.as_deref() == Some(run_id)
                                        && !is_imported(&events[idx])
                                });
                                let prompt = turn_pos
                                    .and_then(|pos| events[turn_rows[pos]].prompt.as_deref())
                                    .unwrap_or("")
                                    .to_string();
                                let same_prompt_turns = turn_rows
                                    .iter()
                                    .filter(|&&idx| {
                                        events[idx].prompt.as_deref().unwrap_or("") == prompt
                                    })
                                    .count();
                                let stored = if !prompt.is_empty() && same_prompt_turns == 1 {
                                    let cfg_for_scan = config_root.clone();
                                    let cwd_for_scan = cwd.clone();
                                    let sid_for_scan = cur_sid.clone();
                                    let src_for_scan = source_cwd.clone();
                                    match tokio::task::spawn_blocking(move || {
                                        crate::cursor_runner::cursor_prompt_roots(
                                            &cfg_for_scan,
                                            &cwd_for_scan,
                                            &sid_for_scan,
                                            src_for_scan.as_deref(),
                                        )
                                    })
                                    .await
                                    {
                                        Ok(Ok(entries)) => entries
                                            .into_iter()
                                            .filter(|(text, _)| {
                                                let s = text.trim();
                                                s != "go on"
                                                    && s != "Continue from where output reached the stream ceiling without repeating prior work."
                                                    && !s.contains("\n\n[AgentsDock interrupted sub-agents]\nThe previous Cursor CLI process in this turn was ended")
                                            })
                                            .collect::<Vec<_>>(),
                                        Ok(Err(err)) => {
                                            tracing::warn!(
                                                session = %session_id,
                                                cursor_session = %cur_sid,
                                                error = %err,
                                                "cursor rewind store scan failed"
                                            );
                                            return Err(ApiError::detail_value(
                                                StatusCode::CONFLICT,
                                                serde_json::json!({
                                                    "code": "rewind_provider_unavailable",
                                                    "message": "The Cursor conversation from before that turn is no longer available. The chat was left unchanged.",
                                                }),
                                            ));
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                session = %session_id,
                                                cursor_session = %cur_sid,
                                                error = %err,
                                                "cursor rewind store scan task failed"
                                            );
                                            return Err(ApiError::detail_value(
                                                StatusCode::CONFLICT,
                                                serde_json::json!({
                                                    "code": "rewind_provider_unavailable",
                                                    "message": "The Cursor conversation from before that turn is no longer available. The chat was left unchanged.",
                                                }),
                                            ));
                                        }
                                    }
                                } else {
                                    Vec::new()
                                };
                                let envelope = format!("[Current user prompt]\n{prompt}");
                                let suf = format!("\n\n{envelope}");
                                let clean_cursor_stored = |raw: &str| -> String {
                                    let without_routes = crate::gemini_history::strip_chat_route_blocks(raw);
                                    let mut text = without_routes.as_str();
                                    for (start_m, end_m) in [
                                        ("[AgentsDock provider instructions]", "[End AgentsDock provider instructions]"),
                                        ("[AgentsDock context]", "[End AgentsDock context]"),
                                    ] {
                                        if let Some(rest) = text.strip_prefix(start_m) {
                                            if let Some(idx) = rest.find(end_m) {
                                                text = rest[idx + end_m.len()..].trim_start();
                                            }
                                        }
                                    }
                                    text.trim().to_string()
                                };
                                let matches: Vec<usize> = stored
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, (text, _))| {
                                        if text == &envelope || text.ends_with(&suf) || text == &prompt {
                                            return true;
                                        }
                                        let cleaned = clean_cursor_stored(text);
                                        cleaned == envelope || cleaned.ends_with(&suf) || cleaned == prompt.trim()
                                    })
                                    .map(|(pos, _)| pos)
                                    .collect();
                                let matched_root = if matches.len() == 1 {
                                    let pos = matches[0];
                                    let in_bounds = turn_pos.is_some_and(|t| {
                                        pos <= t && (stored.len() - pos) <= (turn_rows.len() - t)
                                    });
                                    if in_bounds {
                                        stored[pos].1.clone()
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                let Some(rb) = matched_root else {
                                    return Err(ApiError::detail_value(
                                        StatusCode::CONFLICT,
                                        serde_json::json!({
                                            "code": "rewind_boundary_ambiguous",
                                            "message": "That turn's place in the Cursor conversation was not recorded, and it could not be matched to exactly one message there. The chat was left unchanged.",
                                        }),
                                    ));
                                };
                                rb
                            }
                        };

                        if resolved_root_blob.is_empty() {
                            (
                                Some("cursor_reset".to_string()),
                                crate::store::ProviderRewindUpdate::Clear,
                            )
                        } else {
                            let copy_id = uuid::Uuid::new_v4().hyphenated().to_string();
                            let rb_owned = resolved_root_blob;
                            let cur_sid_clone = cur_sid.clone();
                            let copy_id_clone = copy_id.clone();
                            let copy_res = tokio::task::spawn_blocking(move || {
                                crate::cursor_runner::copy_cursor_session(
                                    &config_root,
                                    &cur_sid_clone,
                                    &copy_id_clone,
                                    &cwd,
                                    source_cwd.as_deref(),
                                    Some(&rb_owned),
                                )
                            })
                            .await;
                            match copy_res {
                                Ok(Ok(copy_dir)) => {
                                    created_cursor_copy_dir = Some(copy_dir);
                                    (
                                        Some("cursor_fork".to_string()),
                                        crate::store::ProviderRewindUpdate::Replace(copy_id),
                                    )
                                }
                                Ok(Err(err)) => {
                                    tracing::warn!(
                                        session = %session_id,
                                        cursor_session = %cur_sid,
                                        error = %err,
                                        "cursor rewind copy failed"
                                    );
                                    return Err(ApiError::detail_value(
                                        StatusCode::CONFLICT,
                                        serde_json::json!({
                                            "code": "rewind_provider_unavailable",
                                            "message": "The Cursor conversation from before that turn is no longer available. The chat was left unchanged.",
                                        }),
                                    ));
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        session = %session_id,
                                        cursor_session = %cur_sid,
                                        error = %err,
                                        "cursor rewind copy task failed"
                                    );
                                    return Err(ApiError::detail_value(
                                        StatusCode::CONFLICT,
                                        serde_json::json!({
                                            "code": "rewind_provider_unavailable",
                                            "message": "The Cursor conversation from before that turn is no longer available. The chat was left unchanged.",
                                        }),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        }
        Backend::OpenCode => {
            if prefix_completed_turns == 0 || crate::providers::existing_resume_id(&sess).is_none() {
                (
                    Some("opencode_reset".to_string()),
                    crate::store::ProviderRewindUpdate::Clear,
                )
            } else {
                return Err(ApiError::detail_value(
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "code": "rewind_unsupported_backend",
                        "message": "This backend cannot rewind its provider conversation; the chat was left unchanged.",
                    }),
                ));
            }
        }
    };

    let cleanup_created_copy = |copy_dir: &mut Option<std::path::PathBuf>| {
        if let Some(dir) = copy_dir.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    };

    // Optional combined atomic workspace checkpoint restore (1 RTT instead of 3 serial RTTs).
    let restored_git_status = if body.restore_checkpoint == Some(true) {
        let Some(ref cp_run_id) = resolved_run_id else {
            cleanup_created_copy(&mut created_cursor_copy_dir);
            return Err(ApiError::detail_value(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "code": "git_checkpoint_not_found",
                    "message": "to_run_id is required when restore_checkpoint=true.",
                }),
            ));
        };
        let st_clone = store.clone();
        let sid_clone = session_id.to_string();
        let rid_clone = cp_run_id.clone();
        let exp_rev = body.expected_git_revision.clone();
        match tokio::task::spawn_blocking(move || {
            crate::workspace_git_api::restore_checkpoint_inner(
                &st_clone,
                &sid_clone,
                &rid_clone,
                exp_rev.as_deref(),
            )
        })
        .await
        {
            Ok(Ok((git_status, _commit))) => Some(git_status),
            Ok(Err(git_err)) => {
                cleanup_created_copy(&mut created_cursor_copy_dir);
                return Err(ApiError::detail_value(git_err.status, git_err.detail));
            }
            Err(e) => {
                cleanup_created_copy(&mut created_cursor_copy_dir);
                return Err(ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
        }
    } else {
        None
    };

    let st_rewind = store.clone();
    let sid_rewind = session_id.to_string();
    let rid_rewind = resolved_run_id.clone();
    let pr_rewind = provider_rewind.clone();
    let rewind_res = tokio::task::spawn_blocking(move || {
        st_rewind.rewind_session_detailed(
            &sid_rewind,
            from_seq,
            rid_rewind.as_deref(),
            pr_rewind.as_deref(),
            provider_update,
            true,
        )
    })
    .await;

    match rewind_res {
        Ok(Ok(outcome)) => {
            let mut resp_json = serde_json::json!({
                "ok": true,
                "from_seq": outcome.from_seq,
                "through_seq": outcome.through_seq,
                "removed_events": outcome.removed_events,
                "deleted": outcome.removed_events,
                "provider_rewind": outcome.provider_rewind,
                "history_revision": outcome.history_revision,
                "session": outcome.session,
            });
            if let Some(git_st) = restored_git_status {
                resp_json["git_status"] = git_st;
            }
            Ok(resp_json)
        }
        Ok(Err(e)) => {
            cleanup_created_copy(&mut created_cursor_copy_dir);
            Err(ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()))
        }
        Err(e) => {
            cleanup_created_copy(&mut created_cursor_copy_dir);
            Err(ApiError::detail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
    }
}

async fn rewind_session(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Json(body): Json<RewindBody>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    match execute_session_rewind(&store, &session_id, body).await {
        Ok(payload) => (StatusCode::OK, Json(payload)).into_response(),
        Err(err) => err.into_response(),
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
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    match store.fork_session(&session_id, body.through_seq, body.title) {
        Ok(s) => (StatusCode::OK, Json(serde_json::json!({ "session": s }))).into_response(),
        Err(e) if e.to_string().contains("not found") => ApiError::not_found().into_response(),
        Err(e) => ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    }
}

async fn get_session_interactions(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let Some(sess) = store.get_session(&session_id).ok().flatten() else {
        return ApiError::not_found().into_response();
    };
    let mut pending = store.provider_interactions.list_for_session(&session_id);
    if sess.backend == Backend::Codex {
        if let Some(mgr) = crate::codex_app_server::active_codex_manager_for(&store, &sess) {
            pending.extend(mgr.interactions.list_for_session(&session_id));
        }
    }
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(serde_json::json!({ "pending_interactions": pending })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ResolveSessionInteractionBody {
    response: serde_json::Value,
}

async fn post_resolve_session_interaction(
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path((session_id, interaction_id)): Path<(String, String)>,
    Json(body): Json<ResolveSessionInteractionBody>,
) -> Response {
    if let Err(resp) = check_http_auth(&store, &headers, None) {
        return resp;
    }
    let Some(sess) = store.get_session(&session_id).ok().flatten() else {
        return ApiError::not_found().into_response();
    };
    match store.provider_interactions.resolve(&session_id, &interaction_id, &body.response) {
        Ok(interaction) => {
            store.emit_provider_interaction_resolved(
                &session_id,
                sess.backend,
                &interaction.interaction_id,
                interaction.turn_id.clone(),
                "answered",
            );
            return (StatusCode::OK, Json(serde_json::json!({ "interaction": interaction }))).into_response();
        }
        Err(e) if e.to_string().contains("already resolved") => {
            return ApiError::detail(StatusCode::CONFLICT, "Interaction is already resolved").into_response();
        }
        Err(e) if !e.to_string().contains("not found") => {
            return ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()).into_response();
        }
        Err(_) => {}
    }
    if sess.backend == Backend::Codex {
        if let Some(mgr) = crate::codex_app_server::active_codex_manager_for(&store, &sess) {
            match mgr.interactions.resolve(&session_id, &interaction_id, &body.response) {
                Ok(interaction) => {
                    let remaining = mgr.interactions.pending_count_for_session(&session_id);
                    let _ = store.set_pending_interactions(&session_id, Backend::Codex, remaining);
                    let mut ev = Event {
                        event_type: "codex_interaction_resolved".into(),
                        backend: Some(Backend::Codex),
                        ..Default::default()
                    };
                    ev.extra.insert("interaction_id".into(), serde_json::json!(interaction.interaction_id));
                    ev.extra.insert("resolution".into(), serde_json::json!("answered"));
                    let _ = store.append_event(&session_id, ev, 4096);
                    return (StatusCode::OK, Json(serde_json::json!({ "interaction": interaction }))).into_response();
                }
                Err(e) if e.to_string().contains("already resolved") => {
                    return ApiError::detail(StatusCode::CONFLICT, "Interaction is already resolved").into_response();
                }
                Err(e) if !e.to_string().contains("not found") => {
                    return ApiError::detail(StatusCode::BAD_REQUEST, e.to_string()).into_response();
                }
                Err(_) => {}
            }
        }
    }
    ApiError::detail(StatusCode::NOT_FOUND, "Pending interaction not found").into_response()
}

pub(crate) fn normalize_agent_ask_questions(raw_questions: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for (idx, item) in raw_questions.iter().enumerate() {
        let Some(obj) = item.as_object() else { continue };
        let qtext = obj
            .get("question")
            .or_else(|| obj.get("prompt"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(qtext) = qtext else { continue };
        let id = obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("question_{}", idx + 1));
        let header = obj
            .get("header")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let multi_select = obj
            .get("multiSelect")
            .or_else(|| obj.get("multi_select"))
            .or_else(|| obj.get("is_multi_select"))
            .or_else(|| obj.get("allowMultiple"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let is_other = obj
            .get("isOther")
            .or_else(|| obj.get("is_other"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let is_secret = obj
            .get("isSecret")
            .or_else(|| obj.get("is_secret"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut options = Vec::new();
        if let Some(raw_opts) = obj.get("options").and_then(|v| v.as_array()) {
            for opt in raw_opts {
                match opt {
                    serde_json::Value::String(s) => {
                        let t = s.trim();
                        if !t.is_empty() {
                            options.push(serde_json::json!({ "label": t }));
                        }
                    }
                    serde_json::Value::Object(o) => {
                        if let Some(lbl) = o
                            .get("label")
                            .or_else(|| o.get("text"))
                            .or_else(|| o.get("title"))
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let mut opt_obj = serde_json::Map::new();
                            opt_obj.insert("label".into(), serde_json::json!(lbl));
                            if let Some(desc) = o
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                opt_obj.insert("description".into(), serde_json::json!(desc));
                            }
                            options.push(serde_json::Value::Object(opt_obj));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut q = serde_json::Map::new();
        q.insert("id".into(), serde_json::json!(id));
        q.insert("question".into(), serde_json::json!(qtext));
        q.insert("multiSelect".into(), serde_json::json!(multi_select));
        q.insert("isOther".into(), serde_json::json!(is_other));
        if is_secret {
            q.insert("isSecret".into(), serde_json::json!(true));
        }
        if let Some(h) = header {
            q.insert("header".into(), serde_json::json!(h));
        }
        q.insert("options".into(), serde_json::Value::Array(options));
        out.push(serde_json::Value::Object(q));
    }
    out
}

async fn post_agent_ask_question(
    State(store): State<Arc<ServerStore>>,
    req: Request,
) -> Response {
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0);
    let headers = req.headers().clone();
    let reg = crate::agent_authority::registry_for_store(&store);
    let cap = match reg.authorize(peer, &headers, crate::agent_authority::AgentScope::Chats, None) {
        Ok(c) => c,
        Err(err) => return err.into_response(),
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 256 * 1024).await {
        Ok(b) => b,
        Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "Invalid request body").into_response(),
    };
    let parsed: serde_json::Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => return ApiError::detail(StatusCode::BAD_REQUEST, "Request body must be valid JSON").into_response(),
    };
    let raw_questions: Vec<serde_json::Value> = if let Some(arr) = parsed.get("questions").and_then(|v| v.as_array()) {
        arr.clone()
    } else if let Some(arr) = parsed.as_array() {
        arr.clone()
    } else if parsed.get("question").is_some() || parsed.get("prompt").is_some() {
        vec![parsed.clone()]
    } else {
        Vec::new()
    };
    let questions = normalize_agent_ask_questions(&raw_questions);
    if questions.is_empty() {
        return ApiError::detail(StatusCode::BAD_REQUEST, "At least one question is required").into_response();
    }
    let Some(sess) = store.get_session(&cap.session_id).ok().flatten() else {
        return ApiError::not_found().into_response();
    };
    let params = serde_json::json!({ "questions": questions });
    let prefix = format!("{}req", sess.backend.as_str());
    let (public, rx) = store.provider_interactions.register_with_prefix(
        &prefix,
        cap.session_id.clone(),
        sess.provider_session_id.clone(),
        Some(cap.run_id.clone()),
        None,
        Some(600_000),
        "item/tool/requestUserInput".into(),
        params.clone(),
    );
    let iid = public.interaction_id.clone();
    store.emit_provider_interaction_requested(&cap.session_id, sess.backend, &public);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(600), rx).await;
    match outcome {
        Ok(Ok(resp)) => {
            if resp.get("decision").and_then(|v| v.as_str()) == Some("cancel") {
                return (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "cancelled": true,
                        "skipped": false,
                        "answers": {},
                        "answers_by_question": {},
                    })),
                )
                    .into_response();
            }
            let raw_answers = resp.get("answers").and_then(|v| v.as_object());
            let mut answers_map = serde_json::Map::new();
            let mut by_question = serde_json::Map::new();
            if let Some(ans_obj) = raw_answers {
                for q in &questions {
                    let qid = q.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let qtext = q.get("question").and_then(|v| v.as_str()).unwrap_or(qid);
                    let multi = q.get("multiSelect").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(raw_val) = ans_obj.get(qid) {
                        let vals: Vec<String> = raw_val
                            .get("answers")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if !vals.is_empty() {
                            answers_map.insert(
                                qid.to_string(),
                                serde_json::json!({ "question": qtext, "answers": vals }),
                            );
                            let summary_val = if multi {
                                serde_json::json!(vals)
                            } else {
                                serde_json::json!(vals[0])
                            };
                            by_question.insert(qtext.to_string(), summary_val);
                        }
                    }
                }
            }
            let skipped = answers_map.is_empty();
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "cancelled": false,
                    "skipped": skipped,
                    "answers": serde_json::Value::Object(answers_map),
                    "answers_by_question": serde_json::Value::Object(by_question),
                })),
            )
                .into_response()
        }
        _ => {
            if store.provider_interactions.mark_expired(&cap.session_id, &iid) {
                store.emit_provider_interaction_resolved(
                    &cap.session_id,
                    sess.backend,
                    &iid,
                    Some(cap.run_id.clone()),
                    "dismissed",
                );
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "cancelled": false,
                    "skipped": true,
                    "timed_out": true,
                    "answers": {},
                    "answers_by_question": {},
                })),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize, Default)]
struct EventsWsQuery {
    #[serde(default)]
    after: i64,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    skeleton: bool,
    #[serde(default)]
    visible: bool,
}

async fn session_events_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    Query(q): Query<EventsWsQuery>,
) -> Response {
    let expected_tok = store.has_auth_token().then(|| store.auth_token());
    let selected_proto = select_ws_subprotocol(&headers, Some("agentsdock-events-v1"), expected_tok);
    let reject_proto = selected_proto.as_deref().map(|_| "agentsdock-events-v1");

    if !check_ws_auth(&store, &headers, q.token.as_deref()) {
        return reject_ws_after_upgrade(ws, WS_CLOSE_UNAUTHORIZED, "Unauthorized", reject_proto);
    }
    let Some(sess) = store.get_session(&session_id).ok().flatten() else {
        return reject_ws_after_upgrade(ws, WS_CLOSE_NOT_FOUND, "Session not found", reject_proto);
    };
    if sess.extra.get("_fork_initializing").and_then(|v| v.as_bool()) == Some(true) {
        return reject_ws_after_upgrade(ws, WS_CLOSE_CONFLICT, "Session is initializing", reject_proto);
    }
    let upgrade = match selected_proto {
        Some(proto) => ws.protocols([proto]),
        None => ws.protocols(["agentsdock-events-v1"]),
    };
    upgrade.on_upgrade(move |socket| handle_events_ws(socket, store, session_id, q.after, q.skeleton, q.visible))
}

fn is_ephemeral_ws_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "reasoning_summary_stream"
            | "provider_runtime_changed"
            | "provider_usage_changed"
            | "timeline_pins_changed"
            | "side_chat_updated"
            | "canvas_comments_updated"
    )
}

async fn handle_events_ws(
    mut socket: WebSocket,
    store: Arc<ServerStore>,
    session_id: String,
    after: i64,
    skeleton: bool,
    visible: bool,
) {
    // Subscribe BEFORE reading catchup so zero live events are missed across the boundary.
    // Skeleton viewers subscribe to the unified zero-copy `Arc<SafeWireEvent>` EventBus so N
    // live viewers share one pre-sanitized, pre-serialized `Bytes` buffer with zero per-viewer
    // JSON serialization; full non-skeleton viewers subscribe to the session channel for blob
    // rehydration.
    let filter = if visible {
        EventPageFilter::Visible
    } else {
        EventPageFilter::All
    };
    let mut wire_rx = skeleton.then(|| store.subscribe_wire_events());
    let mut rx = (!skeleton).then(|| store.subscribe_session(&session_id));
    let mut last_sent_seq = after.max(0);

    // Full catchup pagination beyond 500 events.
    loop {
        let Ok(raw_page) = store.load_events_page_filtered(&session_id, last_sent_seq, None, 500, false, skeleton, filter) else {
            break;
        };
        if raw_page.is_empty() {
            break;
        }
        let page_len = raw_page.len();
        let raw_max_seq = raw_page.last().map(|e| e.seq).unwrap_or(last_sent_seq);
        let page = sanitize_session_events_for_paged_read(raw_page);
        for ev in page {
            let ev_end_seq = ev
                .extra
                .get("merged_through_seq")
                .and_then(|v| v.as_i64())
                .unwrap_or(ev.seq)
                .max(ev.seq);
            if ev_end_seq <= last_sent_seq {
                continue;
            }
            last_sent_seq = ev_end_seq;
            if let Ok(txt) = serde_json::to_string(&ev) {
                if socket.send(Message::Text(txt)).await.is_err() {
                    return;
                }
            }
        }
        last_sent_seq = last_sent_seq.max(raw_max_seq);
        if page_len < 500 {
            break;
        }
    }
    if let Some(snap) = store.reasoning_stream_snapshot_if_active(&session_id) {
        if let Ok(txt) = serde_json::to_string(&snap) {
            if socket.send(Message::Text(txt)).await.is_err() {
                return;
            }
        }
    }

    loop {
        tokio::select! {
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
            ev_res = async {
                match rx.as_mut() {
                    Some(ch) => ch.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match ev_res {
                    Ok(ev) => {
                        if ev.server_internal || ev.event_type == "_event_sequence_checkpoint" {
                            continue;
                        }
                        if !is_ephemeral_ws_event(&ev.event_type) && ev.seq > 0 {
                            if ev.seq <= last_sent_seq {
                                continue;
                            }
                            last_sent_seq = ev.seq;
                        }
                        if visible && ev.event_type == "raw_event" {
                            continue;
                        }
                        let mut safe = client_safe_event(&ev);
                        store.rehydrate_event_output(&mut safe);
                        if let Ok(txt) = serde_json::to_string(&safe) {
                            if socket.send(Message::Text(txt)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Resync missed events from SQLite instead of disconnecting the viewer.
                        loop {
                            let Ok(missed) = store.load_events_page_filtered(&session_id, last_sent_seq, None, 500, false, skeleton, filter) else {
                                break;
                            };
                            if missed.is_empty() {
                                break;
                            }
                            let len = missed.len();
                            for ev in missed {
                                if ev.seq <= last_sent_seq {
                                    continue;
                                }
                                last_sent_seq = ev.seq;
                                if let Ok(txt) = serde_json::to_string(&ev) {
                                    if socket.send(Message::Text(txt)).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            if len < 500 {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            wire_res = async {
                match wire_rx.as_mut() {
                    Some(ch) => ch.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match wire_res {
                    Ok(wire) => {
                        if wire.session_id != session_id || wire.hidden_from_client || wire.event_type == "_event_sequence_checkpoint" {
                            continue;
                        }
                        let ev_seq = wire.seq as i64;
                        if !is_ephemeral_ws_event(&wire.event_type) && ev_seq > 0 {
                            if ev_seq <= last_sent_seq {
                                continue;
                            }
                            last_sent_seq = ev_seq;
                        }
                        if visible && wire.event_type == "raw_event" {
                            continue;
                        }
                        if let Some(txt) = wire.safe_str() {
                            if socket.send(Message::Text(txt.to_string())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        loop {
                            let Ok(missed) = store.load_events_page_filtered(&session_id, last_sent_seq, None, 500, false, true, filter) else {
                                break;
                            };
                            if missed.is_empty() {
                                break;
                            }
                            let len = missed.len();
                            for ev in missed {
                                if ev.seq <= last_sent_seq {
                                    continue;
                                }
                                last_sent_seq = ev.seq;
                                if let Ok(txt) = serde_json::to_string(&ev) {
                                    if socket.send(Message::Text(txt)).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            if len < 500 {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    close_ws_with_handshake(socket, WS_CLOSE_NORMAL, "").await;
}

#[derive(Deserialize, Default)]
struct SummariesWsQuery {
    #[serde(default)]
    token: Option<String>,
}

async fn session_summaries_ws(
    ws: WebSocketUpgrade,
    State(store): State<Arc<ServerStore>>,
    headers: HeaderMap,
    Query(q): Query<SummariesWsQuery>,
) -> Response {
    let offered: Vec<String> = headers
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let expected_tok = store.has_auth_token().then(|| store.auth_token());
    let supported = [
        "agentsdock-session-summaries-v4",
        "agentsdock-session-summaries-v3",
        "agentsdock-session-summaries-v2",
        "agentsdock-session-summaries-v1",
    ];
    let matched_version = supported
        .iter()
        .copied()
        .find(|p| offered.iter().any(|o| o == p));
    let non_token_offered = offered
        .iter()
        .any(|p| !p.starts_with("agentsdock-token."));

    if !check_ws_auth(&store, &headers, q.token.as_deref()) {
        return reject_ws_after_upgrade(ws, WS_CLOSE_UNAUTHORIZED, "Unauthorized", matched_version);
    }
    if non_token_offered && matched_version.is_none() {
        return reject_ws_after_upgrade(ws, WS_CLOSE_MISSING_PROTOCOL, "Unsupported summary protocol", None);
    }
    let selected = matched_version
        .map(ToString::to_string)
        .or_else(|| select_ws_subprotocol(&headers, None, expected_tok));
    let send_folder_order = matches!(
        matched_version,
        Some(
            "agentsdock-session-summaries-v2"
                | "agentsdock-session-summaries-v3"
                | "agentsdock-session-summaries-v4"
        )
    );
    // load-bearing: v1/v2/v3 clients close(1008) on unknown frame types; only v4+ clients
    // explicitly negotiate `session_deleted` frames.
    let send_session_deleted = matches!(
        matched_version,
        Some("agentsdock-session-summaries-v4")
    );
    let upgrade = match selected {
        Some(proto) => ws.protocols([proto]),
        None => ws.protocols(supported),
    };
    upgrade.on_upgrade(move |mut socket| async move {
        let server_identity = store.server_identity().to_string();
        let mut changes_rx = store.subscribe_session_changes();
        let mut folder_watch = store.event_bus().state().subscribe_folder_order();
        if send_folder_order {
            let sf = crate::surfaces_folders::SurfacesFoldersStore::new(
                store.clone(),
                store.state_dir().to_path_buf(),
            );
            let (order, rev) = sf.get_folder_order();
            let frame = serde_json::json!({
                "type": "folder_order",
                "server_identity": server_identity,
                "order": order,
                "revision": rev,
            });
            if socket.send(Message::Text(frame.to_string())).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                ws_msg = socket.recv() => {
                    match ws_msg {
                        Some(Ok(Message::Ping(p))) => {
                            if socket.send(Message::Pong(p)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) => {}
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    }
                }
                changed = folder_watch.changed(), if send_folder_order => {
                    if changed.is_err() {
                        break;
                    }
                    let sf = crate::surfaces_folders::SurfacesFoldersStore::new(
                        store.clone(),
                        store.state_dir().to_path_buf(),
                    );
                    let (order, rev) = sf.get_folder_order();
                    let frame = serde_json::json!({
                        "type": "folder_order",
                        "server_identity": server_identity,
                        "order": order,
                        "revision": rev,
                    });
                    if socket.send(Message::Text(frame.to_string())).await.is_err() {
                        break;
                    }
                }
                res = changes_rx.recv() => {
                    match res {
                        Ok(crate::store::SessionChangeEvent::Summary(sess)) => {
                            if is_hidden_from_session_list(&sess) || store.is_session_deleted_tombstone(&sess.id) {
                                continue;
                            }
                            let summary = public_session_summary(&sess);
                            let pkt = serde_json::json!({
                                "type": "session_summary",
                                "server_identity": server_identity,
                                "session": summary
                            });
                            if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                                break;
                            }
                        }
                        Ok(crate::store::SessionChangeEvent::Deleted(session_id)) => {
                            if !send_session_deleted {
                                continue;
                            }
                            let pkt = serde_json::json!({
                                "type": "session_deleted",
                                "server_identity": server_identity,
                                "session_id": session_id,
                            });
                            if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                                break;
                            }
                        }
                        Ok(crate::store::SessionChangeEvent::Reordered(_))
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            // The id-less v4 packet requests a full reconcile. Older clients
                            // only understand individual summaries.
                            if send_session_deleted {
                                let pkt = serde_json::json!({
                                    "type": "session_deleted",
                                    "server_identity": server_identity,
                                });
                                if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                            let since = match res {
                                Ok(crate::store::SessionChangeEvent::Reordered(lsn)) => lsn,
                                _ => 0,
                            };
                            let source = store.clone();
                            let Ok(Ok(all)) = tokio::task::spawn_blocking(move || source.list_sessions_summary()).await else { break };
                            for summary in all {
                                if summary.global_lsn < since || store.is_session_deleted_tombstone(&summary.id) {
                                    continue;
                                }
                                let pkt = serde_json::json!({
                                    "type": "session_summary",
                                    "server_identity": server_identity,
                                    "session": summary
                                });
                                if socket.send(Message::Text(pkt.to_string())).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        close_ws_with_handshake(socket, WS_CLOSE_NORMAL, "").await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn get_session_reflects_terminal_event_before_provider_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open_isolated(
            dir.path().join("s.db").to_str().unwrap(), "test".into(), "tok".into(),
        ).unwrap());
        let sess = store.create_session(None, "activity".into(), Backend::Codex, None, None, None, None).unwrap();
        let (cancel, _rx) = tokio::sync::oneshot::channel();
        store.register_active_run(&sess.id, "run", cancel);
        for kind in ["turn_started", "turn_finished"] {
            store.append_event(&sess.id, Event {
                event_type: kind.into(), run_id: Some("run".into()), ..Default::default()
            }, 4096).unwrap();
        }
        for after in [0, 1] {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
            let response = get_session(
                State(store.clone()), headers, Path(sess.id.clone()),
                Query(SessionPageQuery { after, limit: 10, ..Default::default() }),
            ).await;
            let body: serde_json::Value = serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
            assert_eq!(body["events"].as_array().unwrap().last().unwrap()["type"], "turn_finished");
            assert_eq!(body["session"]["running"], false);
            assert_eq!(body["latest_seq"], 2);
        }
        assert!(store.is_session_running(&sess.id));
        assert!(!store.list_sessions_summary().unwrap()[0].running);
        let delta = store.list_sessions_summary_json_since_lsn(1).unwrap();
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&delta[0]).unwrap()["running"], false);
        store.finish_active_run(&sess.id, "run");
        assert!(!store.list_sessions().unwrap()[0].running);
    }

    #[tokio::test]
    async fn session_id_cannot_overwrite_a_chat_or_reuse_a_persisted_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("s.db");
        let open = || Arc::new(ServerStore::open_isolated(db.to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        let store = open();
        let create = |store| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
            create_session(State(store), headers, Json(serde_json::from_value(serde_json::json!({
                "id":"sess_reserved","title":"existing","backend":"codex","cwd":dir.path()
            })).unwrap()))
        };
        assert!(create(store.clone()).await.status().is_success());
        let before = store.global_lsn();
        assert_eq!(create(store.clone()).await.status(), StatusCode::CONFLICT);
        assert_eq!(store.global_lsn(), before);
        store.delete_session("sess_reserved").unwrap();
        assert_eq!(create(store.clone()).await.status(), StatusCode::CONFLICT);
        drop(store);
        let reopened = open();
        assert_eq!(create(reopened.clone()).await.status(), StatusCode::CONFLICT);
        assert!(reopened.list_sessions_since_lsn(before).unwrap().is_empty());
        assert_eq!(reopened.deleted_sessions_since_lsn(before), ["sess_reserved"]);
    }

    #[tokio::test]
    async fn get_session_reports_exact_omitted_counts_for_tail_and_delta_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.sqlite3");
        let store = Arc::new(
            ServerStore::open(
                db_path.to_str().unwrap(),
                "test-hub".into(),
                "tok-test".into(),
            )
            .unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Pagination Test".into(),
                agentsdock_proto::Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        for i in 1..=10 {
            let ev: agentsdock_proto::Event = serde_json::from_value(serde_json::json!({
                "type": "assistant_text",
                "text": format!("msg {i}"),
            }))
            .unwrap();
            store.append_event(&sess.id, ev, 0).unwrap();
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-test"));

        // 1. Tail page (after=0, limit=4): returns seq 7..=10, 6 omitted before, 0 after.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery { limit: 4, ..Default::default() }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 4);
        assert_eq!(body["events_omitted_before"], 6);
        assert_eq!(body["events_omitted_after"], 0);
        assert_eq!(body["event_count"], 10);
        assert_eq!(body["has_more"], true);
        assert_eq!(body["latest_seq"], 10);

        // 2. Delta overflow (after=2, limit=3): returns seq 3..=5, 0 omitted before, 5 omitted after.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery { after: 2, limit: 3, ..Default::default() }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 3);
        assert_eq!(body["events_omitted_before"], 0);
        assert_eq!(body["events_omitted_after"], 5);
        assert_eq!(body["event_count"], 8);
        assert_eq!(body["has_more"], true);
        assert_eq!(body["latest_seq"], 10);

        // 3. Delta complete (after=7, limit=10): returns seq 8..=10, 0 omitted after.
        let resp = get_session(
            State(store.clone()),
            headers,
            Path(sess.id.clone()),
            Query(SessionPageQuery { after: 7, limit: 10, ..Default::default() }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["events"].as_array().unwrap().len(), 3);
        assert_eq!(body["events_omitted_before"], 0);
        assert_eq!(body["events_omitted_after"], 0);
        assert_eq!(body["event_count"], 3);
        assert_eq!(body["has_more"], false);
    }

    #[tokio::test]
    async fn build_router_mounts_all_wave1_routers_without_collision_and_enforces_middleware() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("full_router.sqlite3");
        let tok = "wire-secret-token";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "Wire Hub".into(), tok.into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Router Probe".into(),
                Backend::Claude,
                Some("General".into()),
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
            )
            .unwrap();

        // Building the full merged router MUST NOT panic on route collisions.
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let auth_hdr = format!("Bearer {tok}");

        // 1. /api/health — honest version, no ETag, CORS header present
        let h_resp = client
            .get(format!("{base}/api/health"))
            .header("Authorization", &auth_hdr)
            .header("Origin", "https://app.agentsdock.local")
            .send()
            .await
            .unwrap();
        assert_eq!(h_resp.status(), StatusCode::OK);
        assert!(h_resp.headers().get(header::ETAG).is_none());
        assert!(h_resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_some());
        let h_json: serde_json::Value = h_resp.json().await.unwrap();
        assert_eq!(h_json["version"], crate::config::RELEASE_VERSION);

        // 2. Plain HTTP MUST reject Sec-WebSocket-Protocol token auth
        let bad_proto = client
            .get(format!("{base}/api/health"))
            .header("Sec-WebSocket-Protocol", "agentsdock-token.d2lyZS1zZWNyZXQtdG9rZW4")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_proto.status(), StatusCode::UNAUTHORIZED);

        // 3. /api/connect-proof uncompressed Content-Length <= 1024
        let nonce = "a".repeat(64);
        let cp = client
            .get(format!("{base}/api/connect-proof?nonce={nonce}"))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(cp.status(), StatusCode::OK);
        assert!(cp.headers().get(header::CONTENT_ENCODING).is_none());
        let cp_json: serde_json::Value = cp.json().await.unwrap();
        assert_eq!(cp_json["proof"], crate::host_monitor::compute_connect_proof(tok, store.server_identity(), &nonce));

        // 4. Bare Team Hub mount -> 404 JSON hub envelope; unknown route -> 404 JSON detail envelope
        let bare = client.get(format!("{base}/api/team-hub")).send().await.unwrap();
        assert_eq!(bare.status(), StatusCode::NOT_FOUND);
        let bare_json: serde_json::Value = bare.json().await.unwrap();
        assert_eq!(bare_json["error"]["code"], "not_found");

        let miss = client.get(format!("{base}/api/nonexistent-route")).send().await.unwrap();
        assert_eq!(miss.status(), StatusCode::NOT_FOUND);
        let miss_json: serde_json::Value = miss.json().await.unwrap();
        assert_eq!(miss_json["detail"], "Not Found");

        // 5. ETag + Vary: Accept-Encoding + 304 on /api/sessions
        let s_resp = client
            .get(format!("{base}/api/sessions?summary=true"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(s_resp.status(), StatusCode::OK);
        let etag = s_resp.headers().get(header::ETAG).unwrap().to_str().unwrap().to_string();
        assert_eq!(s_resp.headers().get(header::VARY).unwrap(), "Accept-Encoding");
        let s_304 = client
            .get(format!("{base}/api/sessions?summary=true"))
            .header("Authorization", &auth_hdr)
            .header("If-None-Match", &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(s_304.status(), StatusCode::NOT_MODIFIED);

        // 6. Probe routes from EVERY mounted Wave 1 domain (proving all 20 routers are live!)
        let gem_sess = store
            .create_session(
                None,
                "Gemini Probe".into(),
                Backend::Gemini,
                Some("General".into()),
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
            )
            .unwrap();
        let sid = &sess.id;
        let gsid = &gem_sess.id;
        for path in [
            "/api/host/diagnostics".to_string(),
            "/api/diagnostics/host".to_string(),
            "/api/jobs".to_string(),
            "/api/sessions/search?q=router".to_string(),
            "/api/local-sessions?limit=5&backend=cursor".to_string(),
            "/api/folders/order".to_string(),
            "/api/surfaces".to_string(),
            "/api/working-directories/complete?prefix=/tmp".to_string(),
            format!("/api/sessions/{sid}/workspace"),
            format!("/api/sessions/{sid}/terminal/windows"),
            format!("/api/sessions/{sid}/queue"),
            format!("/api/sessions/{sid}/files"),
            format!("/api/sessions/{sid}/pins"),
            format!("/api/sessions/{sid}/timeline-index"),
            format!("/api/sessions/{sid}/claude/runtime"),
            format!("/api/sessions/{sid}/cursor/runtime"),
            format!("/api/sessions/{sid}/provider-commands"),
            format!("/api/sessions/{sid}/codex/runtime"),
            format!("/api/sessions/{gsid}/gemini/goal"),
        ] {
            let r = client
                .get(format!("{base}{path}"))
                .header("Authorization", &auth_hdr)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK, "expected 200 OK for mounted Wave 1 route {path}, got {}", r.status());
        }

        // Native admin control realm routes (X-AgentsDock-Token)
        for admin_path in [
            format!("/api/sessions/{sid}/workspace/git"),
            "/api/admin/antigravity-skills/status".to_string(),
        ] {
            let r = client
                .get(format!("{base}{admin_path}"))
                .header("X-AgentsDock-Token", tok)
                .send()
                .await
                .unwrap();
            assert_ne!(r.status(), StatusCode::NOT_FOUND, "mounted admin route {admin_path} must not 404");
        }

        // 6b. Hardened WebSockets: accept-then-close 4401 (unauth) and 4404 (missing session)
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            async fn ws_close_code(addr: std::net::SocketAddr, path: &str, extra_hdr: &str) -> u16 {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let req = format!(
                    "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra_hdr}\r\n"
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut hdr_buf = Vec::new();
                let mut byte = [0u8; 1];
                while !hdr_buf.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).await.unwrap();
                    hdr_buf.push(byte[0]);
                }
                let hdr_str = String::from_utf8_lossy(&hdr_buf);
                assert!(hdr_str.starts_with("HTTP/1.1 101"), "WS must accept-then-close: {hdr_str}");
                let mut fh = [0u8; 2];
                stream.read_exact(&mut fh).await.unwrap();
                assert_eq!(fh[0] & 0x0f, 0x08, "expected WS close frame");
                let len = (fh[1] & 0x7f) as usize;
                let mut payload = vec![0u8; len];
                stream.read_exact(&mut payload).await.unwrap();
                u16::from_be_bytes([payload[0], payload[1]])
            }
            assert_eq!(
                ws_close_code(addr, &format!("/api/sessions/{sid}/events"), "Sec-WebSocket-Protocol: agentsdock-events-v1\r\n").await,
                4401
            );
            assert_eq!(
                ws_close_code(addr, "/api/sessions/nonexistent_sess/events", &format!("Authorization: Bearer {tok}\r\nSec-WebSocket-Protocol: agentsdock-events-v1\r\n")).await,
                4404
            );
            assert_eq!(
                ws_close_code(addr, "/api/session-summaries/events", "Sec-WebSocket-Protocol: agentsdock-session-summaries-v2\r\n").await,
                4401
            );
        }

        // 7. DELETE /api/sessions/:id broadcasts `session_deleted` ONLY to v4 clients (preserving v2/v3 compat),
        // never emits a stale pre-delete summary after deletion, and returns 200 then 404 JSON.
        let mut del_rx = store.subscribe_deletions();
        let ws_url_v4 = format!("ws://{addr}/api/session-summaries/events?token={tok}");
        let mut ws_req_v4 = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(ws_url_v4).unwrap();
        ws_req_v4.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            axum::http::HeaderValue::from_static("agentsdock-session-summaries-v4"),
        );
        let (mut sum_ws, _) = tokio_tungstenite::connect_async(ws_req_v4).await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), futures_util::StreamExt::next(&mut sum_ws)).await;

        let ws_url_v3 = format!("ws://{addr}/api/session-summaries/events?token={tok}");
        let mut ws_req_v3 = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(ws_url_v3).unwrap();
        ws_req_v3.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            axum::http::HeaderValue::from_static("agentsdock-session-summaries-v3"),
        );
        let (mut sum_ws_v3, _) = tokio_tungstenite::connect_async(ws_req_v3).await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), futures_util::StreamExt::next(&mut sum_ws_v3)).await;

        // Enqueue a title update immediately followed by DELETE so both enter the stream before reading.
        let renamed = client.patch(format!("{base}/api/sessions/{sid}")).header("Authorization", &auth_hdr)
            .json(&serde_json::json!({"title": "About To Delete"})).send().await.unwrap();
        assert_eq!(renamed.status(), StatusCode::OK);
        assert_eq!(renamed.json::<serde_json::Value>().await.unwrap()["session"]["title"], "About To Delete");
        let del1 = client.delete(format!("{base}/api/sessions/{sid}")).header("Authorization", &auth_hdr).send().await.unwrap();
        assert_eq!(del1.status(), StatusCode::OK);
        assert_eq!(del_rx.try_recv().unwrap(), sid.as_str());
        let ws_pkt = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) = futures_util::StreamExt::next(&mut sum_ws).await {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                    if v.get("type").and_then(|t| t.as_str()) == Some("session_deleted") {
                        return v;
                    }
                }
            }
            panic!("session_deleted frame not received");
        })
        .await
        .unwrap();
        assert_eq!(ws_pkt["session_id"], sid.as_str());
        // No stale summary for the deleted session may follow `session_deleted`.
        let post_del_v4 = tokio::time::timeout(
            std::time::Duration::from_millis(120),
            futures_util::StreamExt::next(&mut sum_ws),
        )
        .await;
        assert!(post_del_v4.is_err(), "stale summary must never follow session_deleted");
        // v3 client must NOT receive `session_deleted`.
        let post_del_v3 = tokio::time::timeout(std::time::Duration::from_millis(120), async {
            while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt))) = futures_util::StreamExt::next(&mut sum_ws_v3).await {
                let packet: serde_json::Value = serde_json::from_str(&txt).unwrap();
                assert_ne!(packet["type"], "session_deleted");
            }
        }).await;
        assert!(post_del_v3.is_err(), "v3 stream must remain open");

        let del2 = client.delete(format!("{base}/api/sessions/{sid}")).header("Authorization", &auth_hdr).send().await.unwrap();
        assert_eq!(del2.status(), StatusCode::NOT_FOUND);
        assert!(del_rx.try_recv().is_err(), "404 retry must not re-broadcast session_deleted");

        srv_handle.abort();
    }

    #[tokio::test]
    async fn build_router_mounts_all_wave1_and_wave2_routers_without_collision() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("wave2_full.sqlite3");
        let tok = "w2-wire-token";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "Wave2 Hub".into(), tok.into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Wave2 Session".into(),
                Backend::Claude,
                Some("General".into()),
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
            )
            .unwrap();
        let sid = sess.id.clone();

        // Session creation auto-provisions canvas directory with authoring SDK files.
        let canvas_dir = crate::canvas_api::canvas_dir_for_session(store.state_dir(), &sid).unwrap();
        assert!(canvas_dir.join("AUTHORING.md").is_file());

        // Building full merged router (Wave 1 + all 16 Wave 2 modules) MUST NOT panic on route collisions.
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        store.set_http_port(addr.port());
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await;
        });

        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let auth_hdr = format!("Bearer {tok}");

        // 1. /api/health advertises Wave 1 + all 16 Wave 2 capabilities and exact RELEASE_VERSION
        let h_json: serde_json::Value = client
            .get(format!("{base}/api/health"))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(h_json["version"], "2.0.0-beta.1");
        assert_eq!(crate::config::RELEASE_VERSION, "2.0.0-beta.1");
        assert_eq!(h_json["unacknowledged_emergency_count"], 0);
        let caps = h_json["capabilities"].as_object().unwrap();
        for key in [
            "canvas_v1", "side_questions", "public_chat_shares_v1", "interactive_chat_shares_v1",
            "agent_emergency_alerts_v1", "group_chats_v1", "cross_chat_handoff_v1",
            "cross_server_mail_v1", "team_mail_hints_v1", "team_mail_hints_v2",
            "agent_team_mail_v1", "agent_team_v2", "remote_servers_v1", "team_hub_v1",
            "secure_peers_v1", "server_restart", "server_updates", "execution_split_v1",
        ] {
            assert!(caps.contains_key(key), "missing Wave 2 capability in /api/health: {key}");
        }
        assert!(caps["canvas_v1"].get("runtime_version").is_some());
        assert_eq!(caps["server_updates"]["version"], 11);

        // 2. Domain E: canvases, side-chat, public chat-shares (201 + unauthenticated view), interactive shares, shared-media
        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/canvases")).header("Authorization", &auth_hdr).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/side-chat")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);

        let share_resp = client
            .post(format!("{base}/api/admin/chat-shares"))
            .header("X-AgentsDock-Token", tok)
            .json(&serde_json::json!({
                "session_id": sid,
                "confirmed_public": true,
                "title": "Public Snapshot",
                "messages": [{ "role": "user", "text": "hello world" }]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(share_resp.status(), StatusCode::CREATED);
        let share_json: serde_json::Value = share_resp.json().await.unwrap();
        let share_id = share_json["share_id"].as_str().unwrap();
        // Public share route MUST NOT be blocked by blanket auth!
        let pub_view = client.get(format!("{base}/shared-chat/{share_id}")).send().await.unwrap();
        assert_eq!(pub_view.status(), StatusCode::OK);

        assert_eq!(client.get(format!("{base}/api/admin/interactive-chat-shares")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/shared-media/not-a-valid-handle")).send().await.unwrap().status(), StatusCode::NOT_FOUND);

        // 3. Domain F: emergency alerts (live count in /api/health + ack), agent artifacts dedup, group-chats, mailbox, cross-server, team-mail-hints
        let reg = crate::agent_authority::registry_for_store(&store);
        let (minted, lease) = reg
            .mint_leased(crate::agent_authority::MintCapabilityRequest::new(
                &sid,
                "run_w2_e2e",
                [crate::agent_authority::AgentScope::Emergency, crate::agent_authority::AgentScope::Publish],
            ))
            .unwrap();
        let em_raise = client
            .post(format!("{base}/api/agent/sessions/{sid}/emergency-alerts"))
            .header(crate::agent_authority::PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&serde_json::json!({ "request_id": "req_e2e_01", "message": "Disk full" }))
            .send()
            .await
            .unwrap();
        assert_eq!(em_raise.status(), StatusCode::OK);
        let em_body: serde_json::Value = em_raise.json().await.unwrap();
        let alert_id = em_body["alert"]["id"].as_str().unwrap().to_string();

        let h_after_raise: serde_json::Value = client
            .get(format!("{base}/api/health"))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(h_after_raise["unacknowledged_emergency_count"], 1);
        assert_eq!(h_after_raise["capabilities"]["agent_emergency_alerts_v1"]["unacknowledged_emergency_count"], 1);

        let em_ack = client
            .post(format!("{base}/api/sessions/{sid}/emergency/acknowledge"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "expected_alert_id": alert_id }))
            .send()
            .await
            .unwrap();
        assert_eq!(em_ack.status(), StatusCode::OK);
        let h_after_ack: serde_json::Value = client
            .get(format!("{base}/api/health"))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(h_after_ack["unacknowledged_emergency_count"], 0);

        // Deduplicated /api/agent/sessions/:id/artifacts enforces loopback capability auth (403 without token, 200 with capability)
        let art_file = dir.path().join("summary.txt");
        std::fs::write(&art_file, b"artifact body").unwrap();
        let art_unauth = client
            .post(format!("{base}/api/agent/sessions/{sid}/artifacts"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "publication_id": "pub_w2", "files": [art_file.to_str().unwrap()] }))
            .send().await.unwrap();
        assert_eq!(art_unauth.status(), StatusCode::FORBIDDEN);
        let art_ok = client
            .post(format!("{base}/api/agent/sessions/{sid}/artifacts"))
            .header(crate::agent_authority::PROVIDER_CAPABILITY_HEADER, &minted.token)
            .json(&serde_json::json!({ "publication_id": "pub_w2", "files": [art_file.to_str().unwrap()] }))
            .send().await.unwrap();
        assert_eq!(art_ok.status(), StatusCode::OK);
        drop(lease);

        // Deduplicated /skip-cross-chat-delivery runs canonical queue_ops XOR validator (422 on empty body)
        let skip_422 = client
            .post(format!("{base}/api/sessions/{sid}/queue/q_none/skip-cross-chat-delivery"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({}))
            .send().await.unwrap();
        assert_eq!(skip_422.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let gc_json: serde_json::Value = client
            .get(format!("{base}/api/group-chats"))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap().json().await.unwrap();
        assert!(gc_json.get("groups").and_then(|v| v.as_array()).is_some());
        assert_eq!(gc_json["server_identity"], store.server_identity());
        assert!(gc_json["revision"].as_u64().unwrap_or(0) >= 1);

        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/inbox")).header("Authorization", &auth_hdr).send().await.unwrap().status(), StatusCode::OK);
        let cs_pairs = client
            .get(format!("{base}/api/cross-server/pairs?server_identity={}&session_id={sid}", store.server_identity()))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap();
        assert_eq!(cs_pairs.status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/sessions/{sid}/agent-team-mail-routes")).header("Authorization", &auth_hdr).send().await.unwrap().status(), StatusCode::OK);

        // 4. Domain G: remote-servers, team-hub (host + bare 404 + bootstrap-proof Bearer exception), secure-peers, restart/update/execution
        assert_eq!(client.get(format!("{base}/api/admin/remote-servers")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/admin/team-hub/host")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/team-hub")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(client.get(format!("{base}/api/team-hub-server")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        let bp_payload = serde_json::json!({
            "request_id": "bp_1", "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": "inst", "expected_hub_id": "hub", "expected_hub_url": "http://127.0.0.1",
            "recipient_email": "a@example.com", "display_name": "A", "device_label": "mac"
        });
        assert_eq!(
            client.post(format!("{base}/api/admin/team-hub/bootstrap-proof")).header("X-AgentsDock-Token", tok).json(&bp_payload).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "bootstrap-proof MUST reject X-AgentsDock-Token"
        );
        let bp_bearer = client.post(format!("{base}/api/admin/team-hub/bootstrap-proof")).header("Authorization", &auth_hdr).json(&bp_payload).send().await.unwrap();
        assert_ne!(bp_bearer.status(), StatusCode::UNAUTHORIZED, "bootstrap-proof MUST accept Authorization: Bearer");

        assert_eq!(client.get(format!("{base}/api/admin/secure-peers/v1/status")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);
        let restart_resp = client.get(format!("{base}/api/admin/restart")).header("Authorization", &auth_hdr).send().await.unwrap();
        assert_eq!(restart_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(client.get(format!("{base}/api/admin/update")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);
        assert_eq!(client.get(format!("{base}/api/admin/execution/status")).header("X-AgentsDock-Token", tok).send().await.unwrap().status(), StatusCode::OK);

        // 5. Canvas snapshot + rewind restore hook in ServerStore
        let cfile = canvas_dir.join("demo.canvas.tsx");
        std::fs::write(&cfile, b"export default () => <div>v1</div>;").unwrap();
        let ev1 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("run_c1".into()), ..Default::default() }, 4096).unwrap();
        crate::canvas_api::snapshot_session_canvases(store.state_dir(), &sid, "run_c1").unwrap();
        std::fs::write(&cfile, b"export default () => <div>v2</div>;").unwrap();
        let _ev2 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("run_c2".into()), ..Default::default() }, 4096).unwrap();
        crate::canvas_api::snapshot_session_canvases(store.state_dir(), &sid, "run_c2").unwrap();
        store.rewind_session(&sid, ev1.seq).unwrap();
        assert_eq!(std::fs::read_to_string(&cfile).unwrap(), "export default () => <div>v1</div>;");

        srv.abort();
    }

    #[tokio::test]
    async fn rewind_http_removes_target_turn_rewinds_provider_and_emits_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.sqlite3");
        let tok = "rewind_e2e_secret_tok";
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "rewind-srv".into(), tok.into()).unwrap());
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let auth_hdr = format!("Bearer {tok}");

        // 1. Rewind a multi-turn Gemini/Antigravity session with a real local SQLite conversation DB.
        let fake_home = dir.path().join("home");
        let conv_id = "11111111-2222-4333-8444-555555555555";
        let conv_dir = fake_home.join(".gemini/antigravity-cli/conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        let conv_db = conv_dir.join(format!("{conv_id}.db"));
        {
            let conn = rusqlite::Connection::open(&conv_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);
                 CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER);
                 CREATE TABLE executor_metadata (idx INTEGER PRIMARY KEY);
                 INSERT INTO trajectory_meta VALUES ('traj-1', '11111111-2222-4333-8444-555555555555');
                 INSERT INTO steps VALUES (0, 14), (1, 15), (2, 14), (3, 15);
                 INSERT INTO executor_metadata VALUES (0), (1);",
            ).unwrap();
        }
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &fake_home);

        let sess = store
            .create_session(None, "Rewind Gemini".into(), Backend::Gemini, None, Some(dir.path().to_string_lossy().into()), None, None)
            .unwrap();
        let sid = sess.id.clone();
        store.record_provider_session_id(&sid, Backend::Gemini, conv_id).unwrap();

        let e1 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("run-1".into()), prompt: Some("first".into()), ..Default::default() }, 4096).unwrap();
        let _e2 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("run-1".into()), result_text: Some("reply 1".into()), ..Default::default() }, 4096).unwrap();
        let e3 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("run-2".into()), prompt: Some("wrong second".into()), ..Default::default() }, 4096).unwrap();
        let mut ps2 = agentsdock_proto::Event { event_type: "process_started".into(), run_id: Some("run-2".into()), ..Default::default() };
        ps2.extra.insert("gemini_prompt_count".into(), serde_json::json!(1));
        let _e4 = store.append_event(&sid, ps2, 4096).unwrap();
        let e5 = store.append_event(&sid, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("run-2".into()), result_text: Some("reply 2".into()), ..Default::default() }, 4096).unwrap();

        // Stale expected_latest_seq must return 409 with latest_seq.
        let stale = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "to_run_id": "run-2", "to_seq": e3.seq, "expected_latest_seq": e1.seq, "confirmed": true }))
            .send().await.unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let stale_body: serde_json::Value = stale.json().await.unwrap();
        assert_eq!(stale_body["detail"]["code"], "stale_latest_seq");
        assert_eq!(stale_body["detail"]["latest_seq"], e5.seq);

        // Subscribe to session broadcast channel to confirm live history_rewound tombstone delivery.
        let mut rx = store.subscribe_session(&sid);

        // Rewind to run-2 (seq e3): MUST delete e3..=e5 (inclusive of turn_started!), fork Gemini DB to 1 prompt, and emit history_rewound.
        let ok_resp = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "to_run_id": "run-2", "to_seq": e3.seq, "expected_latest_seq": e5.seq, "confirmed": true }))
            .send().await.unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let body: serde_json::Value = ok_resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["from_seq"], e3.seq);
        assert_eq!(body["through_seq"], e5.seq);
        assert_eq!(body["removed_events"], 3);
        assert_eq!(body["provider_rewind"], "gemini_fork");
        let forked_id = body["session"]["provider_session_id"].as_str().unwrap().to_string();
        assert_ne!(forked_id, conv_id);
        assert_eq!(crate::gemini_history::prompt_count(&fake_home, &forked_id).unwrap(), 1);

        let live_ev = rx.recv().await.unwrap();
        assert_eq!(live_ev.event_type, "history_rewound");
        assert_eq!(live_ev.seq, e5.seq + 1);
        assert_eq!(live_ev.extra.get("from_seq").and_then(|v| v.as_i64()), Some(e3.seq));
        assert_eq!(live_ev.extra.get("through_seq").and_then(|v| v.as_i64()), Some(e5.seq));

        // Page GET must NOT contain removed run-2 events (no off-by-one turn_started left behind!).
        let page: serde_json::Value = client
            .get(format!("{base}/api/sessions/{sid}?limit=100"))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap().json().await.unwrap();
        let types: Vec<&str> = page["events"].as_array().unwrap().iter().filter_map(|e| e["type"].as_str()).collect();
        assert_eq!(types, vec!["turn_started", "turn_finished", "history_rewound"]);

        // Idempotent replay of the exact same rewind succeeds with replayed=true.
        let latest_after = page["latest_seq"].as_i64().unwrap();
        let replay: serde_json::Value = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "to_run_id": "run-2", "to_seq": e3.seq, "expected_latest_seq": latest_after, "confirmed": true }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(replay["ok"], true);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["from_seq"], e3.seq);

        // Rewinding to the first turn (run-1) resets Gemini session ID cleanly.
        let reset_resp = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({ "to_run_id": "run-1", "expected_latest_seq": latest_after, "confirmed": true }))
            .send().await.unwrap();
        assert_eq!(reset_resp.status(), StatusCode::OK);
        let reset_body: serde_json::Value = reset_resp.json().await.unwrap();
        assert_eq!(reset_body["provider_rewind"], "gemini_reset");
        assert!(reset_body["session"]["provider_session_id"].is_null());

        if let Some(prev) = prev_home { std::env::set_var("HOME", prev); } else { std::env::remove_var("HOME"); }

        // 2. `/api/health` advertises `steer_backends == ["claude"]`.
        let health: serde_json::Value = client
            .get(format!("{base}/api/health"))
            .header("Authorization", &auth_hdr)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(
            health["capabilities"]["session_rewind_v1"]["steer_backends"],
            serde_json::json!(["claude"])
        );

        // 3. Codex rewind on codex-cli >= 0.174 (NO `thread/rollback`): prefers `thread/fork`
        //    with `lastTurnId` + `excludeTurns: true`, and falls back to `thread/revert` (`beforeTurnId`).
        {
            use std::os::unix::fs::PermissionsExt;
            let mock_log = dir.path().join("codex_rpc.jsonl");
            let fail_fork_flag = dir.path().join("fail_fork.flag");
            let mock_codex = dir.path().join("mock_codex_rewind.py");
            std::fs::write(&mock_codex, format!(r#"#!/usr/bin/env python3
import json, os, sys
log_path = {log:?}
flag_path = {flag:?}
def record(entry):
    with open(log_path, "a") as f:
        f.write(json.dumps(entry) + "\n")
for raw in sys.stdin:
    if not raw.strip():
        continue
    msg = json.loads(raw)
    rid, m, p = msg.get("id"), msg.get("method"), msg.get("params") or {{}}
    if not m:
        continue
    record({{"method": m, "params": p}})
    if m == "initialize":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"serverInfo":{{"version":"0.174.0"}}}}}}), flush=True)
    elif m == "initialized":
        continue
    elif m == "thread/resume":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":p.get("threadId","")}}}}}}), flush=True)
    elif m == "thread/turns/list":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"data":[{{"id":"turn_1"}},{{"id":"turn_2"}}],"nextCursor":None}}}}), flush=True)
    elif m == "thread/fork":
        if os.path.exists(flag_path):
            print(json.dumps({{"jsonrpc":"2.0","id":rid,"error":{{"code":-32603,"message":"fork disabled"}}}}), flush=True)
        else:
            print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":"thr_forked_1"}}}}}}), flush=True)
    elif m == "thread/revert":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{"thread":{{"id":p.get("threadId","")}}}}}}), flush=True)
    elif m == "thread/rollback":
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"error":{{"code":-32601,"message":"Method not found: thread/rollback"}}}}), flush=True)
    elif rid is not None:
        print(json.dumps({{"jsonrpc":"2.0","id":rid,"result":{{}}}}), flush=True)
"#, log = mock_log.to_string_lossy(), flag = fail_fork_flag.to_string_lossy())).unwrap();
            std::fs::set_permissions(&mock_codex, std::fs::Permissions::from_mode(0o755)).unwrap();

            let sup = crate::codex_app_server::CodexAppServerSupervisor::new(
                mock_codex.to_string_lossy().to_string(),
                vec!["app-server".into()],
                dir.path().to_path_buf(),
                4,
            );
            crate::codex_app_server::set_active_codex_manager(sup.clone());

            // 3a. Fork path (`thread/fork` with `lastTurnId` + `excludeTurns: true`)
            let cs1 = store
                .create_session(None, "Rewind Codex Fork".into(), Backend::Codex, None, Some(dir.path().to_string_lossy().into()), None, None)
                .unwrap();
            store.record_provider_session_id(&cs1.id, Backend::Codex, "thr_orig_1").unwrap();
            let _ = store.append_event(&cs1.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("crun-1".into()), prompt: Some("one".into()), ..Default::default() }, 4096).unwrap();
            let mut cf1 = agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("crun-1".into()), exit_code: Some(0), ..Default::default() };
            cf1.extra.insert("provider_turn_id".into(), serde_json::json!("turn_1"));
            let _ = store.append_event(&cs1.id, cf1, 4096).unwrap();
            let ce3 = store.append_event(&cs1.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("crun-2".into()), prompt: Some("two".into()), ..Default::default() }, 4096).unwrap();
            let mut cf2 = agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("crun-2".into()), exit_code: Some(0), ..Default::default() };
            cf2.extra.insert("provider_turn_id".into(), serde_json::json!("turn_2"));
            let ce4 = store.append_event(&cs1.id, cf2, 4096).unwrap();

            let r_fork = client
                .post(format!("{base}/api/sessions/{}/rewind", cs1.id))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "to_run_id": "crun-2", "to_seq": ce3.seq, "expected_latest_seq": ce4.seq, "confirmed": true }))
                .send().await.unwrap();
            assert_eq!(r_fork.status(), StatusCode::OK);
            let fork_body: serde_json::Value = r_fork.json().await.unwrap();
            assert_eq!(fork_body["provider_rewind"], "codex_fork");
            assert_eq!(fork_body["session"]["provider_session_id"], "thr_forked_1");

            // 3b. Fallback path (`thread/revert` with `beforeTurnId` when `thread/fork` fails, resolving turn IDs via `thread/turns/list`)
            std::fs::write(&fail_fork_flag, b"1").unwrap();
            let cs2 = store
                .create_session(None, "Rewind Codex Revert".into(), Backend::Codex, None, Some(dir.path().to_string_lossy().into()), None, None)
                .unwrap();
            store.record_provider_session_id(&cs2.id, Backend::Codex, "thr_orig_2").unwrap();
            let _ = store.append_event(&cs2.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("crun-a".into()), prompt: Some("a".into()), ..Default::default() }, 4096).unwrap();
            let _ = store.append_event(&cs2.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("crun-a".into()), exit_code: Some(0), ..Default::default() }, 4096).unwrap();
            let cr3 = store.append_event(&cs2.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("crun-b".into()), prompt: Some("b".into()), ..Default::default() }, 4096).unwrap();
            let cr4 = store.append_event(&cs2.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("crun-b".into()), exit_code: Some(0), ..Default::default() }, 4096).unwrap();

            let r_rev = client
                .post(format!("{base}/api/sessions/{}/rewind", cs2.id))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "to_run_id": "crun-b", "to_seq": cr3.seq, "expected_latest_seq": cr4.seq, "confirmed": true }))
                .send().await.unwrap();
            assert_eq!(r_rev.status(), StatusCode::OK);
            let rev_body: serde_json::Value = r_rev.json().await.unwrap();
            assert_eq!(rev_body["provider_rewind"], "codex_revert");

            let rpc_lines: Vec<serde_json::Value> = std::fs::read_to_string(&mock_log)
                .unwrap()
                .lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            assert!(
                rpc_lines.iter().any(|e| e["method"] == "thread/fork"
                    && e["params"]["lastTurnId"] == "turn_1"
                    && e["params"]["excludeTurns"] == true),
                "expected thread/fork with lastTurnId=turn_1 & excludeTurns=true: {rpc_lines:?}"
            );
            assert!(
                rpc_lines.iter().any(|e| e["method"] == "thread/revert"
                    && e["params"]["beforeTurnId"] == "turn_2"),
                "expected thread/revert with beforeTurnId=turn_2: {rpc_lines:?}"
            );
            assert!(
                !rpc_lines.iter().any(|e| e["method"] == "thread/rollback"),
                "should not call removed thread/rollback when fork/revert succeed"
            );
            sup.close().await;
        }

        // 4. Claude rewind: duplicate prompts resolve exact turn index (not last copy), bogus cached
        //    result UUID falls back cleanly, and compaction boundary after cutoff returns 409.
        {
            let claude_home = dir.path().join("claude_home");
            let proj_dir = claude_home.join(".claude/projects/test-proj");
            std::fs::create_dir_all(&proj_dir).unwrap();
            let csid = "22222222-3333-4444-8555-666666666666";
            let transcript = proj_dir.join(format!("{csid}.jsonl"));
            std::fs::write(
                &transcript,
                [
                    r#"{"type":"user","uuid":"u-1","parentUuid":null,"message":{"role":"user","content":"start"}}"#,
                    r#"{"type":"assistant","uuid":"asst-1","parentUuid":"u-1","message":{"role":"assistant","content":[{"type":"text","text":"r1"}]}}"#,
                    r#"{"type":"user","uuid":"u-2","parentUuid":"asst-1","message":{"role":"user","content":"continue"}}"#,
                    r#"{"type":"assistant","uuid":"asst-2","parentUuid":"u-2","message":{"role":"assistant","content":[{"type":"text","text":"r2"}]}}"#,
                    r#"{"type":"user","uuid":"u-3","parentUuid":"asst-2","message":{"role":"user","content":"continue"}}"#,
                    r#"{"type":"assistant","uuid":"asst-3","parentUuid":"u-3","message":{"role":"assistant","content":[{"type":"text","text":"r3"}]}}"#,
                ]
                .join("\n"),
            )
            .unwrap();
            let prev_home2 = std::env::var_os("HOME");
            std::env::set_var("HOME", &claude_home);

            let cl_sess = store
                .create_session(None, "Rewind Claude Dup".into(), Backend::Claude, None, Some(dir.path().to_string_lossy().into()), None, None)
                .unwrap();
            store.record_provider_session_id(&cl_sess.id, Backend::Claude, csid).unwrap();
            let _ = store.append_event(&cl_sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("cl-1".into()), prompt: Some("start".into()), ..Default::default() }, 4096).unwrap();
            let mut cl_f1 = agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("cl-1".into()), exit_code: Some(0), ..Default::default() };
            // Seed a bogus non-transcript cached UUID to prove verification falls back cleanly.
            cl_f1.extra.insert("claude_last_uuid".into(), serde_json::json!("bogus-result-uuid-not-in-jsonl"));
            let _ = store.append_event(&cl_sess.id, cl_f1, 4096).unwrap();
            let cl_s2 = store.append_event(&cl_sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("cl-2".into()), prompt: Some("continue".into()), ..Default::default() }, 4096).unwrap();
            let _ = store.append_event(&cl_sess.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("cl-2".into()), exit_code: Some(0), ..Default::default() }, 4096).unwrap();
            let _ = store.append_event(&cl_sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("cl-3".into()), prompt: Some("continue".into()), ..Default::default() }, 4096).unwrap();
            let cl_f3 = store.append_event(&cl_sess.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("cl-3".into()), exit_code: Some(0), ..Default::default() }, 4096).unwrap();

            // Rewind to turn 2 ("continue"): MUST pick parentUuid "asst-1", NOT turn 3's "asst-2"!
            let r_cl = client
                .post(format!("{base}/api/sessions/{}/rewind", cl_sess.id))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "to_run_id": "cl-2", "to_seq": cl_s2.seq, "expected_latest_seq": cl_f3.seq, "confirmed": true }))
                .send().await.unwrap();
            assert_eq!(r_cl.status(), StatusCode::OK);
            let cl_body: serde_json::Value = r_cl.json().await.unwrap();
            assert_eq!(cl_body["provider_rewind"], "claude_fork");
            assert_eq!(cl_body["session"]["fork_resume_session_at"], "asst-1");

            // Compaction boundary after cutoff MUST refuse with 409 and leave chat unchanged.
            let csid_comp = "33333333-4444-4555-8666-777777777777";
            std::fs::write(
                proj_dir.join(format!("{csid_comp}.jsonl")),
                [
                    r#"{"type":"user","uuid":"cu-1","parentUuid":null,"message":{"role":"user","content":"start"}}"#,
                    r#"{"type":"assistant","uuid":"casst-1","parentUuid":"cu-1","message":{"role":"assistant","content":[{"type":"text","text":"r1"}]}}"#,
                    r#"{"type":"system","subtype":"compact_boundary","uuid":"cb-1","parentUuid":null}"#,
                    r#"{"type":"user","uuid":"cu-2","parentUuid":"cb-1","message":{"role":"user","content":"after compact"}}"#,
                    r#"{"type":"assistant","uuid":"casst-2","parentUuid":"cu-2","message":{"role":"assistant","content":[{"type":"text","text":"r2"}]}}"#,
                ]
                .join("\n"),
            )
            .unwrap();
            let comp_sess = store
                .create_session(None, "Rewind Claude Compact".into(), Backend::Claude, None, Some(dir.path().to_string_lossy().into()), None, None)
                .unwrap();
            store.record_provider_session_id(&comp_sess.id, Backend::Claude, csid_comp).unwrap();
            let _ = store.append_event(&comp_sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("cp-1".into()), prompt: Some("start".into()), ..Default::default() }, 4096).unwrap();
            let mut cp_f1 = agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("cp-1".into()), exit_code: Some(0), ..Default::default() };
            cp_f1.extra.insert("claude_last_uuid".into(), serde_json::json!("casst-1"));
            let _ = store.append_event(&comp_sess.id, cp_f1, 4096).unwrap();
            let cp_s2 = store.append_event(&comp_sess.id, agentsdock_proto::Event { event_type: "turn_started".into(), run_id: Some("cp-2".into()), prompt: Some("after compact".into()), ..Default::default() }, 4096).unwrap();
            let cp_f2 = store.append_event(&comp_sess.id, agentsdock_proto::Event { event_type: "turn_finished".into(), run_id: Some("cp-2".into()), exit_code: Some(0), ..Default::default() }, 4096).unwrap();

            let r_comp = client
                .post(format!("{base}/api/sessions/{}/rewind", comp_sess.id))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "to_run_id": "cp-2", "to_seq": cp_s2.seq, "expected_latest_seq": cp_f2.seq, "confirmed": true }))
                .send().await.unwrap();
            assert_eq!(r_comp.status(), StatusCode::CONFLICT);
            let comp_err: serde_json::Value = r_comp.json().await.unwrap();
            assert_eq!(comp_err["detail"]["code"], "rewind_provider_unavailable");
            assert_eq!(store.load_all_events_asc(&comp_sess.id).unwrap().len(), 4);

            if let Some(prev) = prev_home2 { std::env::set_var("HOME", prev); } else { std::env::remove_var("HOME"); }
        }
        srv.abort();
    }

    #[test]
    fn health_stays_responsive_while_sqlite_write_blocks_single_worker_runtime() {
        // Reproduces Tokio epoll I/O driver starvation on a 1-worker runtime: when an HTTP handler
        // blocks inside SQLite/disk I/O without spawn_blocking, /api/health cannot be served until
        // the blocking call returns.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("stall_repro.sqlite3");
            let tok = "stall-test-tok";
            let store = Arc::new(
                ServerStore::open(db_path.to_str().unwrap(), "Stall Test".into(), tok.into())
                    .unwrap(),
            );
            let sess = store
                .create_session(None, "Before".into(), Backend::Claude, None, None, None, None)
                .unwrap();
            // Warm summary cache so summary requests also stay non-blocking while SQLite is locked.
            let _ = store.list_sessions_summary_http_cached_with_gzip().unwrap();

            let app = build_router(store.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            let base = format!("http://{addr}");
            let client = reqwest::Client::new();
            let auth_hdr = format!("Bearer {tok}");

            // Hold a real SQLite IMMEDIATE write transaction from a second connection so
            // PATCH /api/sessions/:id blocks inside SQLite busy_timeout until we release it.
            let blocker = rusqlite::Connection::open(&db_path).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

            let patch_client = client.clone();
            let patch_url = format!("{base}/api/sessions/{}", sess.id);
            let patch_auth = auth_hdr.clone();
            let patch_task = tokio::spawn(async move {
                patch_client
                    .patch(patch_url)
                    .header("Authorization", patch_auth)
                    .json(&serde_json::json!({ "title": "After" }))
                    .send()
                    .await
                    .unwrap()
            });

            // Give PATCH a moment to enter SQLite and block on the write lock.
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            assert!(!patch_task.is_finished(), "PATCH should still be waiting on SQLite write lock");

            // Invalidate health cache so /api/health takes the cold cache-miss build path while
            // SQLite is write-locked on this 1-worker runtime.
            store.invalidate_health_cache();
            let t0 = std::time::Instant::now();
            let health_resp = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client
                    .get(format!("{base}/api/health"))
                    .header("Authorization", &auth_hdr)
                    .send(),
            )
            .await
            .expect("/api/health must not stall while SQLite write is blocked")
            .unwrap();
            assert_eq!(health_resp.status(), StatusCode::OK);
            assert!(
                t0.elapsed() < std::time::Duration::from_millis(500),
                "/api/health took too long under blocked SQLite: {:?}",
                t0.elapsed()
            );

            let sum_resp = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client
                    .get(format!("{base}/api/sessions?summary=true"))
                    .header("Authorization", &auth_hdr)
                    .send(),
            )
            .await
            .expect("cached summary list must stay responsive while SQLite write is blocked")
            .unwrap();
            assert_eq!(sum_resp.status(), StatusCode::OK);

            // Release the SQLite write lock and verify the in-flight PATCH completes cleanly.
            blocker.execute_batch("ROLLBACK;").unwrap();
            drop(blocker);
            let patch_resp = tokio::time::timeout(std::time::Duration::from_secs(5), patch_task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(patch_resp.status(), StatusCode::OK);
            assert_eq!(
                store.get_session(&sess.id).unwrap().unwrap().title,
                "After"
            );
            srv.abort();
        });
    }

    static CURSOR_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_serializes_per_session_cleans_up_failed_cursor_copy_and_commits_past_disconnect() {
        let _cursor_env_lock = CURSOR_ENV_LOCK.lock().await;
        struct EnvRestore {
            key: &'static str,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                if let Some(ref v) = self.prev {
                    std::env::set_var(self.key, v);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rewind_cursor_guard.sqlite3");
        let cursor_cfg = dir.path().join("cursor-cfg");
        let work_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&work_dir).unwrap();
        let work_cwd = std::fs::canonicalize(&work_dir).unwrap().to_string_lossy().to_string();

        let _env_guard = EnvRestore {
            key: "CURSOR_CONFIG_DIR",
            prev: std::env::var_os("CURSOR_CONFIG_DIR"),
        };
        std::env::set_var("CURSOR_CONFIG_DIR", &cursor_cfg);

        // Seed a real WAL-mode Cursor store.db with an active WAL sidecar.
        let orig_cursor_id = "11111111-2222-4333-8444-555555555555";
        let src_dir = crate::cursor_runner::cursor_session_dir(&cursor_cfg, &work_cwd, orig_cursor_id);
        std::fs::create_dir_all(&src_dir).unwrap();
        let src_db = src_dir.join("store.db");
        {
            let conn = rusqlite::Connection::open(&src_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
            let meta_hex = hex::encode(
                serde_json::to_vec(&serde_json::json!({
                    "agentId": orig_cursor_id,
                    "latestRootBlobId": "blob_after_turn2"
                }))
                .unwrap(),
            );
            conn.execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [meta_hex]).unwrap();
            conn.execute(
                "INSERT INTO blobs (id, data) VALUES ('blob_before_turn2', X'0102'), ('blob_after_turn2', X'0304')",
                [],
            )
            .unwrap();
        }
        std::fs::write(src_dir.join("meta.json"), serde_json::json!({"cwd": &work_cwd}).to_string()).unwrap();

        let tok = "rewind-guard-token";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "hub".into(), tok.into()).unwrap(),
        );
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let auth_hdr = format!("Bearer {tok}");

        let sess = store
            .create_session(None, "Cursor Rewind".into(), Backend::Cursor, None, Some(work_cwd.clone()), None, None)
            .unwrap();
        let sid = sess.id.clone();
        store.record_provider_session_id(&sid, Backend::Cursor, orig_cursor_id).unwrap();
        let _e1 = store.append_event(&sid, Event { event_type: "turn_started".into(), run_id: Some("run-1".into()), prompt: Some("first".into()), ..Default::default() }, 4096).unwrap();
        let _e2 = store.append_event(&sid, Event { event_type: "turn_finished".into(), run_id: Some("run-1".into()), result_text: Some("ok".into()), ..Default::default() }, 4096).unwrap();
        let e3 = store.append_event(&sid, Event { event_type: "turn_started".into(), run_id: Some("run-2".into()), prompt: Some("go on".into()), ..Default::default() }, 4096).unwrap();
        let mut ps2 = Event { event_type: "process_started".into(), run_id: Some("run-2".into()), ..Default::default() };
        ps2.extra.insert("cursor_root_blob_id".into(), serde_json::json!("blob_before_turn2"));
        let _e4 = store.append_event(&sid, ps2, 4096).unwrap();
        let e5 = store.append_event(&sid, Event { event_type: "turn_stopped".into(), run_id: Some("run-2".into()), ..Default::default() }, 4096).unwrap();

        let bucket_dir = src_dir.parent().unwrap().to_path_buf();
        let count_bucket_dirs = || -> usize {
            std::fs::read_dir(&bucket_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .count()
        };
        assert_eq!(count_bucket_dirs(), 1);

        // 1. Per-session rewind lock rejects concurrent rewind and concurrent turn submission.
        {
            let _in_flight = store.try_begin_session_rewind(&sid).expect("acquire rewind guard");
            assert!(store.is_session_rewinding(&sid));

            let busy_rewind = client
                .post(format!("{base}/api/sessions/{sid}/rewind"))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "to_run_id": "run-2", "to_seq": e3.seq, "expected_latest_seq": e5.seq, "confirmed": true }))
                .send()
                .await
                .unwrap();
            assert_eq!(busy_rewind.status(), StatusCode::CONFLICT);
            let busy_body: serde_json::Value = busy_rewind.json().await.unwrap();
            assert_eq!(busy_body["detail"]["code"], "rewind_provider_busy");

            let busy_turn = client
                .post(format!("{base}/api/sessions/{sid}/turns"))
                .header("Authorization", &auth_hdr)
                .json(&serde_json::json!({ "prompt": "concurrent message" }))
                .send()
                .await
                .unwrap();
            assert_eq!(busy_turn.status(), StatusCode::CONFLICT);
            let turn_body: serde_json::Value = busy_turn.json().await.unwrap();
            assert_eq!(turn_body["detail"]["code"], "rewind_provider_busy");
        }
        assert!(!store.is_session_rewinding(&sid));

        // 2. If post-copy work fails (restore_checkpoint=true with no git checkpoint), the newly
        //    created Cursor copy directory MUST be cleaned up instead of leaking on disk.
        let fail_cp = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "run-2",
                "to_seq": e3.seq,
                "expected_latest_seq": e5.seq,
                "confirmed": true,
                "restore_checkpoint": true
            }))
            .send()
            .await
            .unwrap();
        let fail_status = fail_cp.status();
        let fail_body: serde_json::Value = fail_cp.json().await.unwrap();
        assert_ne!(fail_status, StatusCode::OK);
        assert_ne!(
            fail_body["detail"]["code"], "rewind_provider_busy",
            "Part 2 must reach post-copy restore_checkpoint failure, not busy guard: {fail_body}"
        );
        assert_eq!(count_bucket_dirs(), 1, "failed post-copy step must clean up its Cursor copy directory");
        assert_eq!(
            store.get_session(&sid).unwrap().unwrap().provider_session_id.as_deref(),
            Some(orig_cursor_id)
        );

        // 3. Client disconnect/timeout while rewind is blocked on SQLite must NOT abort commit or
        //    orphan the Cursor copy: the detached task finishes committing, and retry hits replay.
        let blocker = rusqlite::Connection::open(&db_path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let short_client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(120))
            .build()
            .unwrap();
        let req_res = short_client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "run-2",
                "to_seq": e3.seq,
                "expected_latest_seq": e5.seq,
                "confirmed": true
            }))
            .send()
            .await;
        if let Ok(resp) = req_res {
            let status = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            panic!("short client timeout should disconnect before SQLite unlocks, got {status}: {txt}");
        }
        assert!(store.is_session_rewinding(&sid), "detached rewind task should still own the per-session guard");

        // Release SQLite lock so the detached rewind task commits cleanly.
        blocker.execute_batch("ROLLBACK;").unwrap();
        drop(blocker);

        let mut committed = false;
        for _ in 0..40 {
            if !store.is_session_rewinding(&sid) {
                committed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(committed, "detached rewind task should finish once SQLite unlocks");

        let updated = store.get_session(&sid).unwrap().unwrap();
        let new_cursor_id = updated.provider_session_id.as_deref().expect("new cursor id");
        assert_ne!(new_cursor_id, orig_cursor_id);
        assert_eq!(updated.history_revision, 1);
        assert_eq!(count_bucket_dirs(), 2, "only the committed Cursor copy should exist alongside the original");
        let new_db = crate::cursor_runner::cursor_session_dir(&cursor_cfg, &work_cwd, new_cursor_id).join("store.db");
        {
            let c = rusqlite::Connection::open_with_flags(&new_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let hex_meta: String = c.query_row("SELECT value FROM meta WHERE key = '0'", [], |r| r.get(0)).unwrap();
            let meta: serde_json::Value = serde_json::from_slice(&hex::decode(hex_meta).unwrap()).unwrap();
            assert_eq!(meta["latestRootBlobId"].as_str(), Some("blob_before_turn2"));
        }

        // Client retry with the new latest_event_seq must hit idempotent replay without creating another copy.
        let replay = client
            .post(format!("{base}/api/sessions/{sid}/rewind"))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "run-2",
                "to_seq": e3.seq,
                "expected_latest_seq": updated.latest_event_seq,
                "confirmed": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay_body: serde_json::Value = replay.json().await.unwrap();
        assert_eq!(replay_body["replayed"], true);
        assert_eq!(count_bucket_dirs(), 2, "idempotent replay must not create a second Cursor copy");

        srv.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cursor_rewind_handles_pre_spawn_stopped_turns_subsequent_runs_and_prompt_fallback() {
        let _cursor_env_lock = CURSOR_ENV_LOCK.lock().await;
        struct EnvRestore {
            key: &'static str,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                if let Some(ref v) = self.prev {
                    std::env::set_var(self.key, v);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("rewind_cursor_prespawn.sqlite3");
        let cursor_cfg = dir.path().join("cursor-cfg");
        let work_dir = dir.path().join("workspace");
        std::fs::create_dir_all(&work_dir).unwrap();
        let work_cwd = std::fs::canonicalize(&work_dir).unwrap().to_string_lossy().to_string();

        let _env_guard = EnvRestore {
            key: "CURSOR_CONFIG_DIR",
            prev: std::env::var_os("CURSOR_CONFIG_DIR"),
        };
        std::env::set_var("CURSOR_CONFIG_DIR", &cursor_cfg);

        let orig_cursor_id = "33333333-4444-4555-8666-777777777777";
        let src_dir = crate::cursor_runner::cursor_session_dir(&cursor_cfg, &work_cwd, orig_cursor_id);
        std::fs::create_dir_all(&src_dir).unwrap();
        let root_before_t2 = "cc".repeat(32);
        let root_after_t2 = "dd".repeat(32);
        {
            let conn = rusqlite::Connection::open(src_dir.join("store.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
            let mk_id = |b: u8| -> ([u8; 32], String) { ([b; 32], hex::encode([b; 32])) };
            let (sys_b, sys_h) = mk_id(0x11);
            let (ctx_b, ctx_h) = mk_id(0x12);
            let (u1_b, u1_h) = mk_id(0x13);
            let (a1_b, a1_h) = mk_id(0x14);
            let (u2_b, u2_h) = mk_id(0x15);
            let (a2_b, a2_h) = mk_id(0x16);
            let pack_root = |entries: &[[u8; 32]]| -> Vec<u8> {
                let mut out = Vec::with_capacity(entries.len() * 34);
                for e in entries {
                    out.push(0x0a);
                    out.push(0x20);
                    out.extend_from_slice(e);
                }
                out
            };
            let meta_hex = hex::encode(
                serde_json::to_vec(&serde_json::json!({
                    "agentId": orig_cursor_id,
                    "latestRootBlobId": &root_after_t2
                }))
                .unwrap(),
            );
            conn.execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [&meta_hex]).unwrap();
            for (id, payload) in [
                (sys_h, serde_json::json!({"role":"system","content":"sys"}).to_string().into_bytes()),
                (ctx_h, serde_json::json!({"role":"user","content":[{"type":"text","text":"ctx"}]}).to_string().into_bytes()),
                (u1_h, serde_json::json!({"role":"user","content":[{"type":"text","text":"<user_query>\n[Current user prompt]\nfirst\n</user_query>"}]}).to_string().into_bytes()),
                (a1_h, serde_json::json!({"role":"assistant","content":[{"type":"text","text":"ok"}]}).to_string().into_bytes()),
                (u2_h, serde_json::json!({"role":"user","content":[{"type":"text","text":"<user_query>\n[Current user prompt]\nlegacy unrecorded turn\n</user_query>"}]}).to_string().into_bytes()),
                (a2_h, serde_json::json!({"role":"assistant","content":[{"type":"text","text":"done"}]}).to_string().into_bytes()),
                (root_before_t2.clone(), pack_root(&[sys_b, ctx_b, u1_b, a1_b])),
                (root_after_t2.clone(), pack_root(&[sys_b, ctx_b, u1_b, a1_b, u2_b, a2_b])),
            ] {
                conn.execute("INSERT INTO blobs (id, data) VALUES (?1, ?2)", rusqlite::params![id, payload]).unwrap();
            }
        }
        std::fs::write(src_dir.join("meta.json"), serde_json::json!({"cwd": &work_cwd}).to_string()).unwrap();

        let tok = "rewind-cursor-prespawn-token";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "hub".into(), tok.into()).unwrap(),
        );
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();
        let auth_hdr = format!("Bearer {tok}");

        // Case 1: Exact bug repro — user sent "yes" and stopped it BEFORE `cursor-agent` spawned
        // (`turn_started` -> `turn_stopped`, zero `process_started`). Rewind must succeed and Keep
        // the existing Cursor conversation intact without copying or returning 409.
        let s1 = store
            .create_session(None, "Pre-spawn stop".into(), Backend::Cursor, None, Some(work_cwd.clone()), None, None)
            .unwrap();
        store.record_provider_session_id(&s1.id, Backend::Cursor, orig_cursor_id).unwrap();
        let _ = store.append_event(&s1.id, Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("first".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s1.id, Event { event_type: "turn_finished".into(), run_id: Some("r1".into()), result_text: Some("ok".into()), ..Default::default() }, 4096).unwrap();
        let e_yes = store.append_event(&s1.id, Event { event_type: "turn_started".into(), run_id: Some("r2".into()), prompt: Some("yes".into()), ..Default::default() }, 4096).unwrap();
        let e_stop = store.append_event(&s1.id, Event { event_type: "turn_stopped".into(), run_id: Some("r2".into()), ..Default::default() }, 4096).unwrap();

        let resp1 = client
            .post(format!("{base}/api/sessions/{}/rewind", s1.id))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "r2",
                "to_seq": e_yes.seq,
                "expected_latest_seq": e_stop.seq,
                "confirmed": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK, "pre-spawn stopped Cursor turn must rewind cleanly");
        let body1: serde_json::Value = resp1.json().await.unwrap();
        assert!(body1["provider_rewind"].is_null());
        let s1_after = store.get_session(&s1.id).unwrap().unwrap();
        assert_eq!(s1_after.provider_session_id.as_deref(), Some(orig_cursor_id));

        // Case 2: Pre-spawn stopped turn ("yes") followed by a LATER turn that DID reach Cursor
        // with `cursor_root_blob_id` — rewinding to the stopped turn must find the later run's
        // root blob and fork cleanly.
        let s2 = store
            .create_session(None, "Pre-spawn then later run".into(), Backend::Cursor, None, Some(work_cwd.clone()), None, None)
            .unwrap();
        store.record_provider_session_id(&s2.id, Backend::Cursor, orig_cursor_id).unwrap();
        let _ = store.append_event(&s2.id, Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("first".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s2.id, Event { event_type: "turn_finished".into(), run_id: Some("r1".into()), result_text: Some("ok".into()), ..Default::default() }, 4096).unwrap();
        let e2_yes = store.append_event(&s2.id, Event { event_type: "turn_started".into(), run_id: Some("r2".into()), prompt: Some("yes".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s2.id, Event { event_type: "turn_stopped".into(), run_id: Some("r2".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s2.id, Event { event_type: "turn_started".into(), run_id: Some("r3".into()), prompt: Some("follow-up".into()), ..Default::default() }, 4096).unwrap();
        let mut ps3 = Event { event_type: "process_started".into(), run_id: Some("r3".into()), backend: Some(Backend::Cursor), ..Default::default() };
        ps3.extra.insert("cursor_root_blob_id".into(), serde_json::json!(&root_before_t2));
        let _ = store.append_event(&s2.id, ps3, 4096).unwrap();
        let e2_end = store.append_event(&s2.id, Event { event_type: "turn_finished".into(), run_id: Some("r3".into()), result_text: Some("done".into()), ..Default::default() }, 4096).unwrap();

        let resp2 = client
            .post(format!("{base}/api/sessions/{}/rewind", s2.id))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "r2",
                "to_seq": e2_yes.seq,
                "expected_latest_seq": e2_end.seq,
                "confirmed": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK, "rewinding past stopped turn into later reached run must fork from later run's root");
        let body2: serde_json::Value = resp2.json().await.unwrap();
        assert_eq!(body2["provider_rewind"], "cursor_fork");
        let s2_after = store.get_session(&s2.id).unwrap().unwrap();
        let forked_id = s2_after.provider_session_id.as_deref().unwrap();
        assert_ne!(forked_id, orig_cursor_id);

        // Case 3: Legacy/unrecorded `process_started` without `cursor_root_blob_id` falls back
        // to `cursor_prompt_roots` and forks from `root_before_t2`.
        let s3 = store
            .create_session(None, "Legacy fallback".into(), Backend::Cursor, None, Some(work_cwd.clone()), None, None)
            .unwrap();
        store.record_provider_session_id(&s3.id, Backend::Cursor, orig_cursor_id).unwrap();
        let _ = store.append_event(&s3.id, Event { event_type: "turn_started".into(), run_id: Some("r1".into()), prompt: Some("first".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s3.id, Event { event_type: "turn_finished".into(), run_id: Some("r1".into()), result_text: Some("ok".into()), ..Default::default() }, 4096).unwrap();
        let e3_t2 = store.append_event(&s3.id, Event { event_type: "turn_started".into(), run_id: Some("r2".into()), prompt: Some("legacy unrecorded turn".into()), ..Default::default() }, 4096).unwrap();
        let _ = store.append_event(&s3.id, Event { event_type: "process_started".into(), run_id: Some("r2".into()), backend: Some(Backend::Cursor), ..Default::default() }, 4096).unwrap();
        let e3_end = store.append_event(&s3.id, Event { event_type: "turn_finished".into(), run_id: Some("r2".into()), result_text: Some("done".into()), ..Default::default() }, 4096).unwrap();

        let resp3 = client
            .post(format!("{base}/api/sessions/{}/rewind", s3.id))
            .header("Authorization", &auth_hdr)
            .json(&serde_json::json!({
                "to_run_id": "r2",
                "to_seq": e3_t2.seq,
                "expected_latest_seq": e3_end.seq,
                "confirmed": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp3.status(), StatusCode::OK, "unrecorded Cursor turn must fall back to cursor_prompt_roots");
        let body3: serde_json::Value = resp3.json().await.unwrap();
        assert_eq!(body3["provider_rewind"], "cursor_fork");

        srv.abort();
    }

    #[tokio::test]
    async fn remote_proxy_preserves_gzip_for_json_and_skips_for_range_media() {
        // End-to-end: mount full Hub router (with CompressionLayer + global_security_and_framing_middleware + remote_proxy)
        // proxying to a real upstream server that honors Accept-Encoding: gzip on JSON and Range on media.
        let up_tok = "upstream-secret-token-0123456789abcdef";
        let up_dir = tempfile::tempdir().unwrap();
        let up_store = Arc::new(
            ServerStore::open(
                up_dir.path().join("up.sqlite3").to_str().unwrap(),
                "up-srv".into(),
                up_tok.into(),
            )
            .unwrap(),
        );
        let up_sess = up_store
            .create_session(None, "Gzipped Timeline".into(), Backend::Claude, None, None, None, None)
            .unwrap();
        // Append enough content so gzip compression is exercised cleanly.
        let big_text = "x".repeat(4096);
        let _ = up_store
            .append_event(
                &up_sess.id,
                agentsdock_proto::Event {
                    event_type: "assistant_text".into(),
                    text: Some(big_text),
                    ..Default::default()
                },
                0,
            )
            .unwrap();
        let up_app = build_router(up_store.clone());
        let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_srv = tokio::spawn(async move {
            let _ = axum::serve(up_listener, up_app).await;
        });

        let hub_tok = "hub-secret-token-0123456789abcdef";
        let hub_dir = tempfile::tempdir().unwrap();
        let hub_store = Arc::new(
            ServerStore::open(
                hub_dir.path().join("hub.sqlite3").to_str().unwrap(),
                "hub-srv".into(),
                hub_tok.into(),
            )
            .unwrap(),
        );
        let hub_app = build_router(hub_store.clone());
        let hub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hub_addr = hub_listener.local_addr().unwrap();
        let hub_srv = tokio::spawn(async move {
            let _ = axum::serve(hub_listener, hub_app).await;
        });

        // Use a raw client with no_gzip() so we inspect the exact wire Content-Encoding header.
        let raw_client = reqwest::Client::builder().no_gzip().build().unwrap();
        let reg: serde_json::Value = raw_client
            .post(format!("http://{hub_addr}/api/admin/remote-servers"))
            .header("X-AgentsDock-Token", hub_tok)
            .json(&serde_json::json!({
                "name": "Remote Gzip",
                "ssh_host": format!("http://{up_addr}"),
                "install_dir": "~/.agentsdock-server",
                "remote_port": up_addr.port(),
                "token": up_tok,
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let remote_id = reg["id"].as_str().unwrap();

        let resp = raw_client
            .get(format!("http://{hub_addr}/api/remote/{remote_id}/api/sessions/{}?limit=240&tail=true&visible=true", up_sess.id))
            .header("Authorization", format!("Bearer {hub_tok}"))
            .header("Accept-Encoding", "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "remote proxied session timeline must preserve gzip compression end-to-end"
        );
        let wire_bytes = resp.bytes().await.unwrap();
        let mut decoder = flate2::read::GzDecoder::new(&wire_bytes[..]);
        let mut decoded = String::new();
        std::io::Read::read_to_string(&mut decoder, &mut decoded).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&decoded).unwrap();
        assert_eq!(parsed["session"]["title"], "Gzipped Timeline");
        assert!(wire_bytes.len() < decoded.len() / 2, "gzipped payload must be substantially smaller than raw JSON");

        hub_srv.abort();
        up_srv.abort();
    }

    #[tokio::test]
    async fn get_session_honors_visible_compact_tail_skeleton_and_omits_bloat() {
        use axum::body::to_bytes;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("low_bw_page.sqlite3");
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "LowBW".into(), "tok-lowbw".into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "LowBW Chat".into(),
                agentsdock_proto::Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let big_output = "L".repeat(8_000);
        let fixtures = vec![
            serde_json::json!({ "type": "turn_started", "prompt": "hello", "run_id": "r1" }),
            serde_json::json!({ "type": "raw_event", "text": "noisy provider packet", "run_id": "r1" }),
            serde_json::json!({ "type": "reasoning_summary", "text": "thinking", "run_id": "r1" }),
            serde_json::json!({ "type": "tool_started", "tool": { "id": "t1", "name": "bash" }, "run_id": "r1" }),
            serde_json::json!({ "type": "tool_finished", "tool_id": "t1", "output": big_output, "run_id": "r1" }),
            serde_json::json!({ "type": "assistant_text", "text": "done", "run_id": "r1" }),
            serde_json::json!({ "type": "turn_finished", "result_text": "done", "run_id": "r1" }),
            serde_json::json!({ "type": "raw_event", "text": "trailing raw packet", "run_id": "r1" }),
        ];
        for v in fixtures {
            let ev: Event = serde_json::from_value(v).unwrap();
            store.append_event(&sess.id, ev, 4096).unwrap();
        }
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok-lowbw"));

        // 1. visible=true + skeleton=true omits raw_event, keeps output_blob (no full output rehydration),
        //    omits files & pins, and emits sparse JSON without `"prompt":null` / `"output_blob":null` padding.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                visible: true,
                skeleton: true,
                limit: 20,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let raw_bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let raw_str = String::from_utf8(raw_bytes.to_vec()).unwrap();
        assert!(!raw_str.contains("\"prompt\":null"), "sparse Event serialization must omit null fields");
        assert!(!raw_str.contains("\"output_blob\":null"), "sparse Event serialization must omit null output_blob");
        let body: serde_json::Value = serde_json::from_str(&raw_str).unwrap();
        let evs = body["events"].as_array().unwrap();
        assert_eq!(evs.len(), 6, "2 raw_events must be excluded when visible=true");
        assert_eq!(body["event_count"], 6);
        assert!(evs.iter().all(|e| e["type"] != "raw_event"));
        assert!(body.get("files").is_none(), "skeleton page must omit files");
        assert!(body.get("pins").is_none(), "get_session must omit pins");
        let tool_ev = evs.iter().find(|e| e["type"] == "tool_finished").unwrap();
        assert!(tool_ev.get("output").is_none(), "skeleton=true must not rehydrate oversized output");
        assert_eq!(tool_ev["output_blob"]["byte_size"], 8_000);

        // 2. compact=true excludes trace/tool/reasoning/raw_event rows and counts only compact rows.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                visible: true,
                compact: true,
                limit: 20,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        let types: Vec<&str> = body["events"].as_array().unwrap().iter().filter_map(|e| e["type"].as_str()).collect();
        assert_eq!(types, vec!["turn_started", "assistant_text", "turn_finished"]);
        assert_eq!(body["event_count"], 3);
        assert!(body.get("files").is_none());

        // 3. after=0 & tail=false returns ascending oldest rows with events_omitted_after.
        let resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                after: 0,
                tail: false,
                visible: true,
                limit: 2,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        let seqs: Vec<i64> = body["events"].as_array().unwrap().iter().filter_map(|e| e["seq"].as_i64()).collect();
        assert_eq!(seqs, vec![1, 3], "tail=false with visible=true must skip seq 2 raw_event and return ascending");
        assert_eq!(body["events_omitted_before"], 0);
        assert_eq!(body["events_omitted_after"], 4);
        assert_eq!(body["has_more"], true);

        // 4. after > 0 delta omits files & pins; default desktop-host open (after=0, !prefetch, !skeleton, !compact) retains files.
        let delta_resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                after: 1,
                visible: true,
                limit: 20,
                ..Default::default()
            }),
        )
        .await;
        let delta_body: serde_json::Value = serde_json::from_slice(&to_bytes(delta_resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        assert!(delta_body.get("files").is_none());
        assert!(delta_body.get("pins").is_none());

        let desktop_resp = get_session(
            State(store.clone()),
            headers.clone(),
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                visible: true,
                limit: 20,
                ..Default::default()
            }),
        )
        .await;
        let desktop_body: serde_json::Value = serde_json::from_slice(&to_bytes(desktop_resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
        assert!(desktop_body.get("files").is_some(), "desktop-host default open keeps files for compatibility");
        assert!(desktop_body.get("pins").is_none());
        let rehyd_tool = desktop_body["events"].as_array().unwrap().iter().find(|e| e["type"] == "tool_finished").unwrap();
        assert_eq!(rehyd_tool["output"].as_str().map(str::len), Some(8_000));

        // 5. Invalid page_mode returns 400 Bad Request matching Python contract.
        let bad = get_session(
            State(store.clone()),
            headers,
            Path(sess.id.clone()),
            Query(SessionPageQuery {
                page_mode: Some("bogus".into()),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn session_events_ws_honors_visible_and_skeleton_on_catchup_and_live() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ws_lowbw.sqlite3");
        let tok = "ws-lowbw-token";
        let store = Arc::new(
            ServerStore::open(db_path.to_str().unwrap(), "WSLowBW".into(), tok.into()).unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "WS Chat".into(),
                agentsdock_proto::Backend::Claude,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        // Catchup events: raw_event + oversized tool_finished
        let raw_ev: Event = serde_json::from_value(serde_json::json!({ "type": "raw_event", "text": "hidden1" })).unwrap();
        store.append_event(&sess.id, raw_ev, 4096).unwrap();
        let big_ev: Event = serde_json::from_value(serde_json::json!({
            "type": "tool_finished",
            "tool_id": "t_catchup",
            "output": "C".repeat(6_000),
        })).unwrap();
        store.append_event(&sess.id, big_ev, 4096).unwrap();

        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

        let mut req = format!("ws://{addr}/api/sessions/{}/events?after=0&visible=true&skeleton=true", sess.id)
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            HeaderValue::from_str(&format!("agentsdock-events-v1, agentsdock-token.{}", crate::remote_proxy::b64url_nopad(tok.as_bytes()))).unwrap(),
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        // Catchup must skip raw_event (seq 1) and deliver compacted tool_finished (seq 2) with output_blob.
        let first = tokio::time::timeout(std::time::Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        let first_json: serde_json::Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(first_json["type"], "tool_finished");
        assert_eq!(first_json["seq"], 2);
        assert!(first_json.get("output").is_none());
        assert_eq!(first_json["output_blob"]["byte_size"], 6_000);

        // Live broadcast: emit raw_event (seq 3, must be skipped) then assistant_text (seq 4, delivered).
        let live_raw: Event = serde_json::from_value(serde_json::json!({ "type": "raw_event", "text": "hidden2" })).unwrap();
        store.append_event(&sess.id, live_raw, 4096).unwrap();
        let live_msg: Event = serde_json::from_value(serde_json::json!({ "type": "assistant_text", "text": "live ok" })).unwrap();
        store.append_event(&sess.id, live_msg, 4096).unwrap();

        let second = tokio::time::timeout(std::time::Duration::from_secs(3), ws.next()).await.unwrap().unwrap().unwrap();
        let second_json: serde_json::Value = serde_json::from_str(second.to_text().unwrap()).unwrap();
        assert_eq!(second_json["type"], "assistant_text");
        assert_eq!(second_json["seq"], 4);
        assert_eq!(second_json["text"], "live ok");

        srv.abort();
    }

    #[tokio::test]
    async fn session_interactions_and_agent_ask_question_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            ServerStore::open(dir.path().join("askq.sqlite3").to_str().unwrap(), "AskQ".into(), "tok".into()).unwrap(),
        );
        let sess = store
            .create_session(None, "Cursor Chat".into(), agentsdock_proto::Backend::Cursor, None, None, None, None)
            .unwrap();
        let (cancel_tx, _cancel_rx) = tokio::sync::oneshot::channel();
        store.register_active_run(&sess.id, "run_ask_1", cancel_tx);

        let reg = crate::agent_authority::registry_for_store(&store);
        let app = build_router(store.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await;
        });
        let origin = format!("http://{addr}");

        // Health advertises unified session interactions and Claude interactive capability.
        let cli = reqwest::Client::new();
        let health: serde_json::Value = cli
            .get(format!("{origin}/api/health"))
            .header("X-AgentsDock-Token", "tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["capabilities"]["claude_controls"]["interactive_client_capability"], "claude_sdk_interactive_v1");
        assert_eq!(health["capabilities"]["session_interactions_v1"]["available"], true);
        assert_eq!(health["capabilities"]["cursor_controls"]["features"]["questions"], true);
        assert_eq!(health["capabilities"]["gemini_backend"]["questions"], true);

        let mut mreq = crate::agent_authority::MintCapabilityRequest::new(
            &sess.id,
            "run_ask_1",
            [crate::agent_authority::AgentScope::Chats],
        );
        mreq.server_origin = Some(origin.clone());
        let (minted, _lease) = reg.mint_leased(mreq).unwrap();

        let origin_bg = origin.clone();
        let cap_tok = minted.token.clone();
        let ask_task = tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("{origin_bg}/api/agent/ask-question"))
                .header(crate::agent_authority::PROVIDER_CAPABILITY_HEADER, cap_tok)
                .json(&serde_json::json!({
                    "questions": [{
                        "question": "Pick frameworks",
                        "is_multi_select": true,
                        "options": ["React", "Vue"]
                    }]
                }))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        });

        let (pending_id, qid) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let body: serde_json::Value = cli
                    .get(format!("{origin}/api/sessions/{}/interactions", sess.id))
                    .header("X-AgentsDock-Token", "tok")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if let Some(arr) = body["pending_interactions"].as_array().filter(|a| !a.is_empty()) {
                    assert_eq!(arr[0]["method"], "item/tool/requestUserInput");
                    assert_eq!(arr[0]["params"]["questions"][0]["multiSelect"], true);
                    assert_eq!(arr[0]["params"]["questions"][0]["options"][0]["label"], "React");
                    return (
                        arr[0]["id"].as_str().unwrap().to_string(),
                        arr[0]["params"]["questions"][0]["id"].as_str().unwrap().to_string(),
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timed out waiting for pending ask-question interaction");

        let mid = store.get_session(&sess.id).unwrap().unwrap();
        assert!(mid.needs_user_action);
        assert_eq!(mid.pending_interaction_count, 1);

        let resolve_res = cli
            .post(format!("{origin}/api/sessions/{}/interactions/{pending_id}/resolve", sess.id))
            .header("X-AgentsDock-Token", "tok")
            .json(&serde_json::json!({ "response": { "answers": { &qid: { "answers": ["React", "Vue"] } } } }))
            .send()
            .await
            .unwrap();
        assert_eq!(resolve_res.status(), StatusCode::OK);

        let ask_out = tokio::time::timeout(std::time::Duration::from_secs(5), ask_task).await.unwrap().unwrap();
        assert_eq!(ask_out["ok"], true);
        assert_eq!(ask_out["cancelled"], false);
        assert_eq!(ask_out["answers"][&qid]["answers"], serde_json::json!(["React", "Vue"]));
        assert_eq!(ask_out["answers_by_question"]["Pick frameworks"], serde_json::json!(["React", "Vue"]));

        let after = store.get_session(&sess.id).unwrap().unwrap();
        assert!(!after.needs_user_action);
        assert_eq!(after.pending_interaction_count, 0);
        store.finish_active_run(&sess.id, "run_ask_1");
        srv.abort();
    }
}
