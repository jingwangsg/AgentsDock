//! Codex session control routes, admin settings/auth/custom-provider routes,
//! and Streamable-HTTP MCP endpoint (`/api/agent/provider-tools/mcp`), returning
//! FastAPI JSON `{"detail": ...}` on errors (`D-02`).

use crate::codex_app_server::{active_codex_manager, CodexAppServerSupervisor, PendingInteractionRegistry};
use crate::codex_provider::{self, valid_model, validate_provider_url, CustomProvider};
use crate::gemini_history::build_fork_memory;
use crate::store::ServerStore;
use agentsdock_proto::{Backend, Event, GoalState, Session};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const CODEX_SETTINGS_REL: &str = "admin/codex-settings.json";
const CODEX_GOAL_STATUSES: &[&str] = &["active", "paused", "blocked", "usageLimited", "budgetLimited", "complete"];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct CodexAdminSettings { #[serde(default)] goals_enabled: bool, #[serde(default)] max_concurrent_threads_per_session: Option<u32>, #[serde(default)] updated_at: Option<String> }

#[derive(Clone)]
struct CodexRouteState {
    store: Arc<ServerStore>, state_dir: PathBuf, supervisor: Option<Arc<CodexAppServerSupervisor>>,
    use_global_supervisor: bool, interactions: Arc<PendingInteractionRegistry>, http_client: reqwest::Client,
    provider_updates: Arc<parking_lot::Mutex<()>>,
}

impl CodexRouteState {
    fn supervisor(&self) -> Option<Arc<CodexAppServerSupervisor>> {
        self.supervisor.clone().or_else(|| self.use_global_supervisor.then(active_codex_manager).flatten())
    }
    fn session_supervisor(&self, session: &Session) -> Option<Arc<CodexAppServerSupervisor>> {
        if session.codex_provider.as_deref() == Some("custom") {
            return crate::codex_app_server::active_codex_manager_for(&self.store, session);
        }
        self.supervisor()
    }
    fn settings_path(&self) -> PathBuf { self.state_dir.join(CODEX_SETTINGS_REL) }
    fn provider_path(&self) -> PathBuf { self.state_dir.join(codex_provider::DIR).join("config.json") }

    fn read_settings(&self) -> CodexAdminSettings {
        std::fs::read_to_string(self.settings_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn write_settings(&self, s: &CodexAdminSettings) -> Result<(), String> {
        let p = self.settings_path();
        if let Some(parent) = p.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        write_private_atomic(&p, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?.as_bytes()).map_err(|e| e.to_string())
    }

    fn read_provider(&self, id: Option<&str>) -> Option<CustomProvider> {
        match id {
            Some(id) => CustomProvider::for_session(&self.state_dir, &self.store.get_session(id).ok()??).ok()?,
            None => CustomProvider::current(&self.state_dir),
        }
    }

    fn update_provider_models(&self, session_id: Option<&str>, revision: &str, update: impl FnOnce(&mut CustomProvider))
        -> Result<serde_json::Value, Response>
    {
        // Discovery and compatibility probes overlap. Merge their results into the latest revision
        // after the network call, without resurrecting a reset endpoint or overwriting a new one.
        let _guard = self.provider_updates.lock();
        let mut provider = self.read_provider(session_id).filter(|p| p.credential_id == revision)
            .ok_or_else(|| json_err(StatusCode::CONFLICT, "The saved endpoint changed. Refresh before checking this model."))?;
        update(&mut provider);
        let catalog = provider.catalog();
        provider.save_revision(&self.state_dir)
            .and_then(|_| self.store.refresh_codex_catalog(revision, &catalog))
            .map_err(|_| json_err(StatusCode::SERVICE_UNAVAILABLE, "Could not save the model catalog."))?;
        Ok(catalog)
    }

    fn public_provider_status(&self) -> serde_json::Value {
        match self.read_provider(None) {
            Some(p) => serde_json::json!({
                "available": true, "configured": true, "wire_api": "responses",
                "credential_id": p.credential_id, "base_url": p.base_url,
                "model": p.model, "has_api_key": !p.api_key.is_empty(), "models": p.discovered_models,
                "compatibility": p.compatibility, "updated_at": p.updated_at,
            }),
            None => serde_json::json!({
                "available": true, "configured": false, "wire_api": "responses",
                "credential_id": null, "base_url": null,
                "model": null, "has_api_key": false, "models": [], "compatibility": {},
            }),
        }
    }
}

pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_file_name(format!(".{}.tmp", Uuid::new_v4().simple()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    std::io::Write::write_all(&mut f, bytes)?;
    drop(f);
    std::fs::rename(&tmp, path)
}

fn default_state_dir() -> PathBuf {
    for key in ["AGENTSDOCK_STATE_DIR", "ZENITHDOCK_STATE_DIR"] {
        if let Ok(v) = std::env::var(key) { if !v.trim().is_empty() { return PathBuf::from(v.trim()); } }
    }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp")).join(".agentsdock")
}

fn json_err(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json")), (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
     serde_json::json!({ "detail": detail.into() }).to_string()).into_response()
}

fn check_session_auth(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if !store.has_auth_token() { return Ok(()); }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok())
        .or_else(|| headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")));
    if store.authorize_token(tok) { Ok(()) } else { Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized")) }
}

fn require_native_admin(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE) || headers.keys().any(|k| k.as_str().starts_with("sec-fetch-")) {
        return Err(json_err(StatusCode::FORBIDDEN, "forbidden"));
    }
    if !store.has_auth_token() { return Err(json_err(StatusCode::SERVICE_UNAVAILABLE, "This administrative control requires authenticated AgentsServer mode")); }
    let n = headers.get_all("x-agentsdock-token").iter().count() + headers.get_all("x-zenithdock-token").iter().count();
    if n != 1 || headers.contains_key(header::AUTHORIZATION) { return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized")); }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok());
    if !store.authorize_token(tok) { return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized")); }
    Ok(())
}

fn require_codex_session(store: &ServerStore, session_id: &str) -> Result<Session, Response> {
    let sess = store.get_session(session_id).map_err(|e| json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| json_err(StatusCode::NOT_FOUND, "session not found"))?;
    if sess.backend != Backend::Codex { return Err(json_err(StatusCode::CONFLICT, "Codex controls require a Codex chat")); }
    Ok(sess)
}

fn session_goal(sess: &Session) -> Option<serde_json::Value> {
    // Earlier Rust servers wrote only the generic goal, even when no Codex turn was started.
    // Keep the objective recoverable, but never replay a saved goal just because the server booted.
    let mut goal = sess.codex_goal.clone().or_else(|| {
        let g = sess.goal.as_ref().filter(|g| g.backend == Backend::Codex)?;
        Some(serde_json::json!({
            "objective": g.objective, "status": g.status, "tokenBudget": g.token_budget,
            "tokensUsed": g.tokens_used, "timeUsedSeconds": g.time_used_seconds,
        }))
    })?;
    if goal["status"] == "active" && (!sess.running || goal.get("threadId").is_none()) {
        goal["status"] = "paused".into();
    }
    Some(goal)
}

pub(crate) fn save_codex_goal(
    store: &ServerStore, id: &str, goal: Option<&serde_json::Value>, budget: Option<u64>, exhausted: bool,
) -> anyhow::Result<()> {
    let sess = store.get_session(id)?.ok_or_else(|| anyhow::anyhow!("session not found"))?;
    if sess.codex_goal.as_ref() == goal && sess.codex_goal_time_budget_seconds == budget
        && sess.codex_goal_time_budget_exhausted == exhausted && (goal.is_some() || sess.goal.is_none()) {
        return Ok(());
    }
    let iterations = sess.goal.as_ref().filter(|g| goal.is_some_and(|v| v["objective"] == g.objective))
        .map_or(0, |g| g.iterations);
    let summary = goal.map(|g| GoalState {
        backend: Backend::Codex, objective: g["objective"].as_str().unwrap_or_default().to_string(),
        status: g["status"].as_str().unwrap_or("paused").into(),
        token_budget: g["tokenBudget"].as_u64(), tokens_used: g["tokensUsed"].as_u64().unwrap_or(0),
        time_budget_seconds: budget, time_used_seconds: g["timeUsedSeconds"].as_u64().unwrap_or(0),
        iterations, updated_at: Some(Utc::now().to_rfc3339()),
    });
    store.patch_session(id, &serde_json::json!({
        "goal": summary, "codex_goal": goal, "codex_goal_time_budget_seconds": budget,
        "codex_goal_time_budget_exhausted": exhausted,
    }))?;
    let mut event = Event {
        event_type: if goal.is_some() { "codex_goal_updated" } else { "codex_goal_cleared" }.into(),
        backend: Some(Backend::Codex), run_id: store.active_run_id(id), ..Default::default()
    };
    event.extra.insert("goal".into(), serde_json::json!(goal));
    event.extra.insert("time_budget_seconds".into(), serde_json::json!(budget));
    store.append_event(id, event, 4096)?;
    Ok(())
}

pub(crate) async fn set_native_goal(
    mgr: &Arc<CodexAppServerSupervisor>, tid: &str, mut params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    params["threadId"] = tid.into();
    let result = mgr.request("thread/goal/set", params).await?;
    let goal = &result["goal"];
    anyhow::ensure!(goal["threadId"] == tid && goal["objective"].is_string()
        && goal["status"].as_str().is_some_and(|s| CODEX_GOAL_STATUSES.contains(&s)),
        "Codex did not confirm the goal for this thread");
    Ok(goal.clone())
}

fn build_runtime_snapshot(st: &CodexRouteState, sess: &Session) -> serde_json::Value {
    let settings = st.read_settings();
    let mgr = st.session_supervisor(sess);
    let thread_id = sess.provider_session_id.clone().unwrap_or_default();
    let loaded = !thread_id.is_empty() && mgr.as_ref().map(|m| m.is_thread_loaded(&thread_id)).unwrap_or(false);
    let mut pending = st.interactions.list_for_session(&sess.id);
    if let Some(ref m) = mgr { pending.extend(m.interactions.list_for_session(&sess.id)); }
    let status = if !pending.is_empty() {
        let mut active_flags: Vec<&str> = Vec::new();
        if pending.iter().any(|p| p.method == "item/tool/requestUserInput") {
            active_flags.push("waitingOnUserInput");
        }
        if pending.iter().any(|p| p.method != "item/tool/requestUserInput") {
            active_flags.push("waitingOnApproval");
        }
        serde_json::json!({ "type": "active", "activeFlags": active_flags })
    }
        else if sess.running { serde_json::json!({ "type": "active", "activeFlags": [] }) }
        else if loaded { serde_json::json!({ "type": "idle" }) }
        else { serde_json::json!({ "type": "notLoaded" }) };
    let policy = crate::codex_app_server::resolve_codex_policy(sess, crate::codex_app_server::CODEX_DEFAULT_SANDBOX_MODE);
    serde_json::json!({
        "available": sess.backend == Backend::Codex, "transport": "app_server",
        "interactive_capability": crate::codex_app_server::CODEX_INTERACTIVE_CLIENT_CAPABILITY,
        "goals_enabled": settings.goals_enabled,
        "persisted_thread": !thread_id.is_empty(), "thread_loaded": loaded, "status": status, "compacting": false,
        "goal": session_goal(sess),
        "time_budget_seconds": sess.codex_goal_time_budget_seconds,
        "time_budget_exhausted": sess.codex_goal_time_budget_exhausted,
        "pending_interactions": pending, "permission_profiles": [], "background_terminals_supported": true,
        "policy": {
            "approval_policy": policy.approval_policy,
            "sandbox_mode": policy.sandbox_mode,
            "permission_profile": policy.permission_profile.as_deref().unwrap_or("default"),
            "approvals_reviewer": policy.approvals_reviewer,
        },
    })
}

async fn get_runtime(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    match st.store.get_session(&id) {
        Ok(Some(s)) => (StatusCode::OK, Json(build_runtime_snapshot(&st, &s))).into_response(),
        Ok(None) => json_err(StatusCode::NOT_FOUND, "session not found"),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn post_load(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if sess.running { return json_err(StatusCode::CONFLICT, "wait for the active Codex turn to finish"); }
    if let (Some(tid), Some(mgr)) = (sess.provider_session_id.as_deref().filter(|s| !s.is_empty()), st.session_supervisor(&sess)) {
        mgr.attach_store(st.store.clone());
        mgr.set_interactive(true);
        let policy = crate::codex_app_server::resolve_codex_policy(&sess, crate::codex_app_server::CODEX_DEFAULT_SANDBOX_MODE);
        let mut overrides = serde_json::json!({
            "approvalPolicy": policy.approval_policy,
            "sandbox": policy.sandbox_mode,
            "approvalsReviewer": policy.approvals_reviewer,
        });
        if let Some(ref cwd) = sess.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            overrides["cwd"] = serde_json::json!(cwd);
        }
        if let Err(e) = mgr.resume_thread(tid, overrides).await { return json_err(StatusCode::BAD_GATEWAY, e.to_string()); }
        mgr.bind_thread_session(tid, &id);
    }
    (StatusCode::OK, Json(build_runtime_snapshot(&st, &sess))).into_response()
}

async fn post_compact(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    let Some(tid) = sess.provider_session_id.as_deref().filter(|s| !s.is_empty()) else { return json_err(StatusCode::CONFLICT, "Codex thread has not been started yet"); };
    if let Some(mgr) = st.session_supervisor(&sess) { if let Err(e) = mgr.compact_thread(tid).await { return json_err(StatusCode::BAD_GATEWAY, e.to_string()); } }
    let op_id = format!("codexop_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let mut ev = Event { event_type: "codex_compaction_started".into(), run_id: Some(op_id.clone()), backend: Some(Backend::Codex), message: Some("Codex started compacting this thread's context.".into()), ..Default::default() };
    ev.extra.insert("operation_id".into(), serde_json::json!(op_id));
    ev.extra.insert("thread_id".into(), serde_json::json!(tid));
    let _ = st.store.append_event(&id, ev, 4096);
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "operation_id": op_id }))).into_response()
}

#[derive(Deserialize)]
struct RollbackReq { #[serde(default)] confirmed: bool, #[serde(default = "default_one")] num_turns: u32 }
fn default_one() -> u32 { 1 }

async fn post_rollback(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<RollbackReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if !req.confirmed { return json_err(StatusCode::BAD_REQUEST, "thread/rollback permanently removes provider context and requires explicit confirmed=true"); }
    let Some(tid) = sess.provider_session_id.as_deref().filter(|s| !s.is_empty()) else { return json_err(StatusCode::CONFLICT, "Codex thread has not been started yet"); };
    let thread = if let Some(mgr) = st.session_supervisor(&sess) {
        match mgr.rollback_thread(tid, req.num_turns).await { Ok(v) => v, Err(e) => return json_err(StatusCode::BAD_GATEWAY, e.to_string()) }
    } else { serde_json::json!({ "id": tid }) };
    let mut ev = Event { event_type: "codex_rollback".into(), backend: Some(Backend::Codex), message: Some(format!("Codex provider context rolled back {} turn(s).", req.num_turns)), ..Default::default() };
    ev.extra.insert("num_turns".into(), serde_json::json!(req.num_turns));
    let _ = st.store.append_event(&id, ev, 4096);
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "thread": thread }))).into_response()
}

#[derive(Deserialize, Default)]
struct RotateReq { #[serde(default = "default_true")] summary: bool, #[serde(default)] reason: Option<String> }
fn default_true() -> bool { true }

async fn post_rotate(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, body: Option<Json<RotateReq>>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if sess.running { return json_err(StatusCode::CONFLICT, "wait for the active Codex turn to finish before starting a fresh thread"); }
    let req = body.map(|b| b.0).unwrap_or_default();
    let Some(old_tid) = sess.provider_session_id.clone().filter(|s| !s.is_empty()) else {
        let mut snap = build_runtime_snapshot(&st, &sess);
        snap["rotated"] = serde_json::json!(false);
        snap["rotated_thread_id"] = serde_json::Value::Null;
        return (StatusCode::OK, Json(snap)).into_response();
    };
    if let Some(mgr) = st.session_supervisor(&sess) { let _ = mgr.unsubscribe_thread(&old_tid).await; }
    let summary = if req.summary { st.store.load_events_page(&id, 0, None, 1000).ok().map(|e| build_fork_memory(&sess, &e, req.reason.as_deref(), None)).unwrap_or_default() } else { String::new() };
    let mut ev = Event { event_type: "codex_thread_rotated".into(), backend: Some(Backend::Codex), message: Some(if summary.is_empty() { "Rotated Codex thread." } else { "Rotated Codex thread with handoff summary." }.into()), ..Default::default() };
    ev.extra.insert("rotated_thread_id".into(), serde_json::json!(old_tid));
    let _ = st.store.append_event(&id, ev, 4096);
    let mut snap = build_runtime_snapshot(&st, &sess);
    snap["rotated"] = serde_json::json!(true);
    snap["rotated_thread_id"] = serde_json::json!(old_tid);
    (StatusCode::OK, Json(snap)).into_response()
}

#[derive(Deserialize)]
struct ReviewReq { #[serde(default = "default_inline")] delivery: String, #[serde(default)] target: serde_json::Value }
fn default_inline() -> String { "inline".into() }

async fn post_review(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<ReviewReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if req.delivery != "inline" { return json_err(StatusCode::NOT_IMPLEMENTED, "Detached review requires a mapped child chat; use inline review for now"); }
    let Some(tid) = sess.provider_session_id.as_deref().filter(|s| !s.is_empty()) else { return json_err(StatusCode::CONFLICT, "Codex thread has not been started yet"); };
    let turn_id = if let Some(mgr) = st.session_supervisor(&sess) {
        match mgr.request("thread/review/start", serde_json::json!({ "threadId": tid, "target": req.target, "delivery": req.delivery })).await {
            Ok(v) => v.pointer("/turn/id").and_then(|x| x.as_str()).map(ToString::to_string),
            Err(e) => return json_err(StatusCode::BAD_GATEWAY, e.to_string()),
        }
    } else { None };
    let op_id = format!("codexop_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let mut ev = Event { event_type: "codex_review_started".into(), backend: Some(Backend::Codex), message: Some("Codex started an inline code review.".into()), ..Default::default() };
    ev.extra.insert("operation_id".into(), serde_json::json!(op_id));
    let _ = st.store.append_event(&id, ev, 4096);
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "operation_id": op_id, "turn_id": turn_id }))).into_response()
}

#[derive(Deserialize)]
struct ShellReq { #[serde(default)] confirmed: bool, command: String }

async fn post_shell(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<ShellReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if !req.confirmed { return json_err(StatusCode::BAD_REQUEST, "thread/shellCommand is unsandboxed and requires explicit confirmed=true"); }
    let Some(tid) = sess.provider_session_id.as_deref().filter(|s| !s.is_empty()) else { return json_err(StatusCode::CONFLICT, "Codex thread has not been started yet"); };
    if let Some(mgr) = st.session_supervisor(&sess) {
        if let Err(e) = mgr.request("thread/shellCommand", serde_json::json!({ "threadId": tid, "command": req.command })).await { return json_err(StatusCode::BAD_GATEWAY, e.to_string()); }
    }
    let op_id = format!("codexop_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let mut ev = Event { event_type: "codex_shell_started".into(), backend: Some(Backend::Codex), message: Some("Codex started the confirmed unsandboxed shell command.".into()), ..Default::default() };
    ev.extra.insert("operation_id".into(), serde_json::json!(op_id));
    ev.extra.insert("command".into(), serde_json::json!(req.command));
    let _ = st.store.append_event(&id, ev, 4096);
    (StatusCode::OK, Json(serde_json::json!({ "accepted": true, "operation_id": op_id }))).into_response()
}

async fn post_kill_writers(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    let tid = sess.provider_session_id.clone().filter(|s| !s.is_empty());
    let released = match (&tid, st.session_supervisor(&sess)) {
        (Some(t), Some(mgr)) if mgr.is_thread_loaded(t) => mgr.unsubscribe_thread(t).await.is_ok(),
        _ => false,
    };
    (StatusCode::OK, Json(serde_json::json!({ "released_thread": released, "killed": Vec::<u32>::new(), "restarted_app_server": false, "busy_sessions": Vec::<String>::new(), "other_holders": Vec::<serde_json::Value>::new(), "thread_id": tid }))).into_response()
}

async fn get_bg_terminals(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if let (Some(tid), Some(mgr)) = (sess.provider_session_id.as_deref().filter(|s| !s.is_empty()), st.session_supervisor(&sess)) {
        return match mgr.request("thread/backgroundTerminals/list", serde_json::json!({ "threadId": tid })).await {
            Ok(v) => (StatusCode::OK, Json(serde_json::json!({ "supported": true, "terminals": v.get("terminals").cloned().unwrap_or_else(|| serde_json::json!([])) }))).into_response(),
            Err(e) if e.code == -32600 || e.code == -32601 => (StatusCode::OK, Json(serde_json::json!({ "supported": false, "terminals": [] }))).into_response(),
            Err(e) => json_err(StatusCode::BAD_GATEWAY, e.to_string()),
        };
    }
    (StatusCode::OK, Json(serde_json::json!({ "supported": true, "terminals": [] }))).into_response()
}

#[derive(Deserialize)]
struct BgTerminateReq { #[serde(default)] confirmed: bool, process_id: String }
#[derive(Deserialize, Default)]
struct BgCleanReq { #[serde(default)] confirmed: bool }

async fn post_bg_terminate(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<BgTerminateReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if !req.confirmed { return json_err(StatusCode::BAD_REQUEST, "thread/backgroundTerminals/terminate stops a running process and requires explicit confirmed=true"); }
    let tid = sess.provider_session_id.as_deref().unwrap_or("");
    let terminated = match st.session_supervisor(&sess) {
        Some(mgr) => mgr.request("thread/backgroundTerminals/terminate", serde_json::json!({ "threadId": tid, "processId": req.process_id })).await.map(|v| v.get("terminated").and_then(|x| x.as_bool()).unwrap_or(true)).unwrap_or(false),
        None => false,
    };
    (StatusCode::OK, Json(serde_json::json!({ "terminated": terminated }))).into_response()
}

async fn post_bg_clean(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<BgCleanReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if !req.confirmed { return json_err(StatusCode::BAD_REQUEST, "thread/backgroundTerminals/clean stops every running background terminal and requires explicit confirmed=true"); }
    if let (Some(tid), Some(mgr)) = (sess.provider_session_id.as_deref().filter(|s| !s.is_empty()), st.session_supervisor(&sess)) {
        if let Err(e) = mgr.request("thread/backgroundTerminals/clean", serde_json::json!({ "threadId": tid })).await { return json_err(StatusCode::BAD_GATEWAY, e.to_string()); }
    }
    (StatusCode::OK, Json(serde_json::json!({ "cleaned": true }))).into_response()
}

async fn delete_bg_one(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath((id, process_id)): AxumPath<(String, String)>) -> Response {
    post_bg_terminate(State(st), headers, AxumPath(id), Json(BgTerminateReq { confirmed: true, process_id })).await
}
async fn delete_bg_all(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    post_bg_clean(State(st), headers, AxumPath(id), Json(BgCleanReq { confirmed: true })).await
}

async fn get_permission_profiles(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    if let Some(mgr) = st.session_supervisor(&sess) {
        if let Ok(v) = mgr.request("permissionProfiles/list", serde_json::json!({ "cwd": sess.cwd.unwrap_or_else(|| "/tmp".into()) })).await {
            return (StatusCode::OK, Json(serde_json::json!({ "profiles": v.get("profiles").cloned().unwrap_or_else(|| serde_json::json!([])) }))).into_response();
        }
    }
    (StatusCode::OK, Json(serde_json::json!({ "profiles": [] }))).into_response()
}

fn goal_snapshot(sess: &Session, enabled: bool) -> Response {
    Json(serde_json::json!({
        "enabled": enabled, "goal": session_goal(sess),
        "time_budget_seconds": sess.codex_goal_time_budget_seconds,
        "time_budget_exhausted": sess.codex_goal_time_budget_exhausted,
        "codex_goal_time_budget_exhausted": sess.codex_goal_time_budget_exhausted,
    })).into_response()
}

async fn get_codex_goal(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    match require_codex_session(&st.store, &id) {
        Ok(sess) => goal_snapshot(&sess, st.read_settings().goals_enabled),
        Err(r) => r,
    }
}

// Missing keeps a budget, explicit null removes it.
fn goal_budget<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<u64>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct CodexGoalReq {
    objective: Option<String>,
    status: Option<String>,
    #[serde(default, deserialize_with = "goal_budget")]
    token_budget: Option<Option<u64>>,
    #[serde(default, deserialize_with = "goal_budget")]
    time_budget_seconds: Option<Option<u64>>,
    time_budget_exhausted: Option<bool>,
}

async fn put_codex_goal(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>, Json(req): Json<CodexGoalReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    mutate_goal(st, id, Some(req)).await.unwrap_or_else(|r| r)
}

async fn delete_codex_goal(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    mutate_goal(st, id, None).await.unwrap_or_else(|r| r)
}

async fn mutate_goal(st: CodexRouteState, id: String, req: Option<CodexGoalReq>) -> Result<Response, Response> {
    use serde_json::json;
    let conflict = |s: &str| json_err(StatusCode::CONFLICT, s);
    let failure = |e: anyhow::Error| json_err(StatusCode::BAD_GATEWAY, e.to_string());
    let queue = st.store.queue_owner.read().upgrade();
    let lock = queue.as_ref().map(|q| q.admission_lock(&id)).transpose()
        .map_err(|(code, msg)| json_err(code, msg.to_string()))?;
    let _guard = match lock { Some(lock) => Some(lock.lock_owned().await), None => None };
    let sess = require_codex_session(&st.store, &id)?;
    if !st.read_settings().goals_enabled {
        return Err(conflict("Persistent Codex goals are disabled for this server."));
    }
    let previous = session_goal(&sess);
    let native_tid = previous.as_ref().and_then(|g| g["threadId"].as_str());
    let tid = crate::providers::existing_resume_id(&sess);
    if native_tid.is_some() && native_tid != tid.as_deref() {
        return Err(conflict("The Codex thread changed. Reopen this chat before editing the goal."));
    }
    let manager = || match st.session_supervisor(&sess) {
        Some(mgr) => Ok(mgr),
        None if st.use_global_supervisor => crate::providers::codex_manager(&st.store, &sess).map_err(failure),
        None => Err(conflict("No Codex app-server available.")),
    };
    let Some(req) = req else {
        if let Some(tid) = native_tid {
            let mgr = manager()?;
            let result = mgr.request("thread/goal/clear", json!({"threadId": tid, "origin":"user"})).await
                .map_err(|e| failure(e.into()))?;
            if result["cleared"] != true {
                let state = mgr.request("thread/goal/get", json!({"threadId":tid})).await.map_err(|e| failure(e.into()))?;
                if state.get("goal") != Some(&serde_json::Value::Null) {
                    return Err(conflict("Codex did not confirm clearing the goal."));
                }
            }
        }
        save_codex_goal(&st.store, &id, None, None, false).map_err(failure)?;
        return Ok(goal_snapshot(&require_codex_session(&st.store, &id)?, true));
    };
    let prev = previous.as_ref().unwrap_or(&serde_json::Value::Null);
    let status = req.status.as_deref().or_else(|| prev["status"].as_str()).unwrap_or("active");
    let objective = req.objective.as_deref().or_else(|| prev["objective"].as_str()).unwrap_or_default().trim();
    if !CODEX_GOAL_STATUSES.contains(&status) || objective.is_empty() || objective.chars().count() > 4000
        || req.token_budget == Some(Some(0)) || req.time_budget_seconds == Some(Some(0)) {
        return Err(json_err(StatusCode::BAD_REQUEST, "Invalid Codex goal objective, status or budget."));
    }
    let same = prev["objective"] == objective;
    let budget = req.time_budget_seconds.unwrap_or(sess.codex_goal_time_budget_seconds);
    let used = if same { prev["timeUsedSeconds"].as_u64().unwrap_or(0) } else { 0 };
    let exhausted = req.time_budget_exhausted.unwrap_or(false) || budget.is_some_and(|b| used >= b
        || (same && sess.codex_goal_time_budget_exhausted && Some(b) <= sess.codex_goal_time_budget_seconds));
    if status == "active" && exhausted {
        return Err(conflict("The goal's time budget is exhausted. Increase or clear the time limit before resuming."));
    }
    let mut params = json!({"status":status, "origin":"user"});
    if !same || native_tid.is_none() { params["objective"] = objective.into(); }
    if let Some(tokens) = req.token_budget { params["tokenBudget"] = json!(tokens); }
    else if native_tid.is_none() && same { params["tokenBudget"] = prev["tokenBudget"].clone(); }

    if status == "active" {
        if let Some(q) = &queue {
            q.validate_session_admissible(&sess).map_err(|(code, msg)| json_err(code, msg.to_string()))?;
        }
    }
    if status == "active" && !sess.running {
        if sess.archived || st.store.is_session_rewinding(&id) || queue.as_ref().is_some_and(|q| q.has_any_queued_turn_or_fence(&id)) {
            return Err(conflict("Cannot resume a goal while this chat is archived, rewinding, stopping or has queued work."));
        }
        if !crate::providers::codex_app_server_enabled() || crate::providers::use_mock_provider() {
            return Err(conflict("Codex goals require the native app-server."));
        }
        let mgr = manager()?;
        crate::providers::start_codex_goal(st.store.clone(), sess, mgr, params, budget).await.map_err(failure)?;
    } else {
        let goal = if native_tid.is_some() || sess.running {
            let tid = tid.as_deref().ok_or_else(|| conflict("Codex is starting. Retry the goal when the thread is ready."))?;
            let mgr = manager()?;
            if sess.running && !mgr.is_thread_loaded(tid) {
                return Err(conflict("The running Codex thread is not available for goal changes."));
            }
            set_native_goal(&mgr, tid, params).await.map_err(failure)?
        } else {
            // A paused draft before the first message needs no provider process.
            json!({"objective":objective, "status":status, "tokenBudget":params["tokenBudget"],
                "tokensUsed":0, "timeUsedSeconds":used})
        };
        save_codex_goal(&st.store, &id, Some(&goal), budget, exhausted).map_err(failure)?;
    }
    Ok(goal_snapshot(&require_codex_session(&st.store, &id)?, true))
}

#[derive(Deserialize)]
struct InteractionResolveReq { response: serde_json::Value }

async fn post_resolve_interaction(State(st): State<CodexRouteState>, headers: HeaderMap, AxumPath((id, iid)): AxumPath<(String, String)>, Json(req): Json<InteractionResolveReq>) -> Response {
    if let Err(r) = check_session_auth(&st.store, &headers) { return r; }
    let sess = match require_codex_session(&st.store, &id) { Ok(s) => s, Err(r) => return r };
    let manager = st.session_supervisor(&sess);
    let resolved = st.interactions.resolve(&id, &iid, &req.response)
        .or_else(|_| match &manager { Some(m) => m.interactions.resolve(&id, &iid, &req.response), None => Err(anyhow::anyhow!("interaction not found")) });
    match resolved {
        Ok(interaction) => {
            let remaining = st.interactions.pending_count_for_session(&id)
                + manager.map(|m| m.interactions.pending_count_for_session(&id)).unwrap_or(0);
            let _ = st.store.set_codex_pending_interactions(&id, remaining);
            let mut ev = Event { event_type: "codex_interaction_resolved".into(), backend: Some(Backend::Codex), ..Default::default() };
            ev.extra.insert("interaction_id".into(), serde_json::json!(interaction.interaction_id));
            ev.extra.insert("resolution".into(), serde_json::json!("answered"));
            let _ = st.store.append_event(&id, ev, 4096);
            (StatusCode::OK, Json(serde_json::json!({ "interaction": interaction }))).into_response()
        }
        Err(e) => json_err(if e.to_string().contains("not found") { StatusCode::NOT_FOUND } else { StatusCode::BAD_REQUEST }, e.to_string()),
    }
}

async fn get_admin_goals(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let s = st.read_settings();
    (StatusCode::OK, Json(serde_json::json!({ "enabled": s.goals_enabled, "updated_at": s.updated_at }))).into_response()
}

#[derive(Deserialize)]
struct AdminGoalsReq { enabled: bool }

async fn put_admin_goals(State(st): State<CodexRouteState>, headers: HeaderMap, Json(req): Json<AdminGoalsReq>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let mut s = st.read_settings();
    s.goals_enabled = req.enabled;
    s.updated_at = Some(Utc::now().to_rfc3339());
    if let Err(e) = st.write_settings(&s) { return json_err(StatusCode::SERVICE_UNAVAILABLE, e); }
    (StatusCode::OK, Json(serde_json::json!({ "enabled": s.goals_enabled, "paused_goal_count": 0, "fenced_goal_count": 0, "updated_at": s.updated_at }))).into_response()
}

async fn get_admin_subagents(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let s = st.read_settings();
    (StatusCode::OK, Json(serde_json::json!({
        "max_concurrent_threads_per_session": s.max_concurrent_threads_per_session, "configurable": true, "reason": null,
        "scope": "server", "provider_config_key": "agents.max_concurrent_threads_per_session", "applies_to": "new_or_reloaded_threads",
    }))).into_response()
}

#[derive(Deserialize)]
struct AdminSubagentsReq { max_concurrent_threads_per_session: Option<u32> }

async fn put_admin_subagents(State(st): State<CodexRouteState>, headers: HeaderMap, Json(req): Json<AdminSubagentsReq>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    if let Some(n) = req.max_concurrent_threads_per_session {
        if n == 0 || n > 128 { return json_err(StatusCode::BAD_REQUEST, "max_concurrent_threads_per_session must be between 1 and 128"); }
    }
    let mut s = st.read_settings();
    s.max_concurrent_threads_per_session = req.max_concurrent_threads_per_session;
    s.updated_at = Some(Utc::now().to_rfc3339());
    if let Err(e) = st.write_settings(&s) { return json_err(StatusCode::SERVICE_UNAVAILABLE, e); }
    get_admin_subagents(State(st), headers).await
}

async fn get_admin_auth(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let Some(mgr) = st.supervisor() else {
        return (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(serde_json::json!({
            "available": false, "auth_mode": "none", "email": null, "plan_type": null,
            "requires_openai_auth": true, "message": "Codex authentication controls require the app-server transport.",
        }))).into_response();
    };
    match mgr.request("account/read", serde_json::json!({ "refreshToken": false })).await {
        Ok(res) => {
            let requires = res.get("requiresOpenaiAuth").and_then(|v| v.as_bool()).unwrap_or(true);
            let acct = res.get("account").and_then(|v| v.as_object());
            let raw_mode = acct.and_then(|a| a.get("type")).and_then(|v| v.as_str()).unwrap_or("none");
            let mode = if matches!(raw_mode, "none" | "apiKey" | "chatgpt") { raw_mode } else { "other" };
            let email = (mode == "chatgpt").then(|| acct.and_then(|a| a.get("email")).and_then(|v| v.as_str()).filter(|e| e.len() <= 254 && e.contains('@'))).flatten();
            let plan = (mode == "chatgpt").then(|| acct.and_then(|a| a.get("planType")).and_then(|v| v.as_str())).flatten();
            (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(serde_json::json!({
                "available": true, "auth_mode": mode, "email": email, "plan_type": plan, "requires_openai_auth": requires,
            }))).into_response()
        }
        Err(_) => json_err(StatusCode::SERVICE_UNAVAILABLE, "Codex authentication status is unavailable. Check Codex on this server and refresh."),
    }
}

async fn post_admin_auth_api_key(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    json_err(StatusCode::CONFLICT, "API key sign-in is disabled because it changes the shared Codex CLI login. Configure Custom endpoint instead.")
}

#[derive(Deserialize)]
struct ProviderPutReq { base_url: String, api_key: String, #[serde(default)] model: Option<String> }

async fn get_admin_provider(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(st.public_provider_status())).into_response()
}

async fn put_admin_provider(State(st): State<CodexRouteState>, headers: HeaderMap, Json(req): Json<ProviderPutReq>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let base_url = match validate_provider_url(&req.base_url) { Ok(u) => u, Err(m) => return json_err(StatusCode::BAD_REQUEST, m) };
    let key = req.api_key.trim();
    if key.is_empty() || key.len() > 4096 || key.bytes().any(|b| !(0x21..=0x7e).contains(&b)) {
        return json_err(StatusCode::BAD_REQUEST, "API key must contain 1 to 4096 printable characters without whitespace.");
    }
    let model = req.model.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
    if model.as_deref().is_some_and(|m| !valid_model(m)) { return json_err(StatusCode::BAD_REQUEST, "Invalid model ID."); }
    let saved = CustomProvider {
        credential_id: Uuid::new_v4().simple().to_string(), base_url, model,
        api_key: key.to_string(), updated_at: Utc::now().to_rfc3339(), ..Default::default()
    };
    let pointer = serde_json::json!({"credential_id":saved.credential_id});
    if saved.save_revision(&st.state_dir).is_err() || write_private_atomic(&st.provider_path(), pointer.to_string().as_bytes()).is_err() {
        return json_err(StatusCode::SERVICE_UNAVAILABLE, "Could not save the custom endpoint.");
    }
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(st.public_provider_status())).into_response()
}

async fn delete_admin_provider(State(st): State<CodexRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    if let Err(e) = std::fs::remove_file(st.provider_path()) {
        if e.kind() != std::io::ErrorKind::NotFound { return json_err(StatusCode::SERVICE_UNAVAILABLE, "Could not reset the custom endpoint."); }
    }
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(st.public_provider_status())).into_response()
}

async fn fetch_endpoint_models(client: &reqwest::Client, base_url: &str, api_key: &str) -> Result<Vec<serde_json::Value>, serde_json::Value> {
    let failure = |status: &str| serde_json::json!({ "ok": false, "status": status, "models": [], "efforts": [],
        "model_efforts": {}, "default_model": null, "default_effort": null });
    match client.get(format!("{}/models", base_url.trim_end_matches('/'))).header(header::AUTHORIZATION, format!("Bearer {api_key}")).timeout(Duration::from_secs(10)).send().await {
        Ok(r) if r.status().is_success() => {
            #[derive(Deserialize)]
            struct ModelList { data: Vec<serde_json::Value> }
            r.json::<ModelList>().await.map(|list| list.data).map_err(|_| failure("failed"))
        }
        Ok(r) => {
            let mut error = failure(if matches!(r.status().as_u16(), 401 | 403) { "authentication_failed" } else { "failed" });
            error["http_status"] = serde_json::json!(r.status().as_u16());
            Err(error)
        }
        Err(_) => Err(failure("connection_failed")),
    }
}

async fn discover_endpoint_models(client: &reqwest::Client, base_url: &str, api_key: &str) -> serde_json::Value {
    let rows = match fetch_endpoint_models(client, base_url, api_key).await {
        Ok(rows) => rows,
        Err(error) => return error,
    };
    let mut draft = CustomProvider::default();
    codex_provider::set_discovered_models(&mut draft, &rows);
    let mut result = draft.catalog();
    result.as_object_mut().unwrap().retain(|key, _| matches!(key.as_str(),
        "models" | "model_capabilities" | "model_efforts" | "default_model" | "efforts" | "default_effort"));
    result["ok"] = serde_json::json!(true);
    result
}

async fn get_admin_provider_models(State(st): State<CodexRouteState>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let session_id = q.get("session_id").map(String::as_str);
    let Some(saved) = st.read_provider(session_id) else { return json_err(StatusCode::CONFLICT, "Save a custom endpoint before refreshing its models."); };
    let res = match fetch_endpoint_models(&st.http_client, &saved.base_url, &saved.api_key).await {
        Ok(rows) => match st.update_provider_models(session_id, &saved.credential_id, |p| codex_provider::set_discovered_models(p, &rows)) {
            Ok(mut catalog) => { catalog["ok"] = serde_json::json!(true); catalog }
            Err(r) => return r,
        },
        Err(error) => error,
    };
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(res)).into_response()
}

async fn post_admin_provider_models(State(st): State<CodexRouteState>, headers: HeaderMap, Json(req): Json<ProviderPutReq>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let base_url = match validate_provider_url(&req.base_url) { Ok(u) => u, Err(m) => return json_err(StatusCode::BAD_REQUEST, m) };
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(discover_endpoint_models(&st.http_client, &base_url, req.api_key.trim()).await)).into_response()
}

#[derive(Deserialize)]
struct ProviderTestReq { base_url: Option<String>, api_key: Option<String>, model: Option<String>, credential_id: Option<String>, session_id: Option<String> }

async fn post_admin_provider_test(State(st): State<CodexRouteState>, headers: HeaderMap, Json(req): Json<ProviderTestReq>) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let mut selection = None;
    let (base_url, api_key, model) = match (req.base_url, req.api_key) {
        (Some(u), Some(k)) => match validate_provider_url(&u) { Ok(bu) => (bu, k.trim().to_string(), req.model), Err(m) => return json_err(StatusCode::BAD_REQUEST, m) },
        (None, None) => {
            let Some(saved) = st.read_provider(req.session_id.as_deref()) else { return json_err(StatusCode::CONFLICT, "Save a custom endpoint before checking a model."); };
            if req.credential_id.as_deref().map(|cid| cid != saved.credential_id).unwrap_or(false) {
                return json_err(StatusCode::CONFLICT, "The saved endpoint changed. Refresh before checking this model.");
            }
            selection = Some(saved.credential_id);
            (saved.base_url, saved.api_key, req.model.or(saved.model))
        }
        _ => return json_err(StatusCode::BAD_REQUEST, "Provide the endpoint and a fresh provider API key."),
    };
    let Some(model_id) = model.filter(|m| !m.trim().is_empty()) else {
        let mut discovered = discover_endpoint_models(&st.http_client, &base_url, &api_key).await;
        let ok = discovered.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        if let Some(obj) = discovered.as_object_mut() {
            obj.insert("status".into(), serde_json::json!(if ok { "ready" } else { obj.get("status").and_then(|v| v.as_str()).unwrap_or("failed") }));
        }
        return (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(discovered)).into_response();
    };
    if !valid_model(&model_id) { return json_err(StatusCode::BAD_REQUEST, "Invalid model ID."); }
    let resp = st.http_client.post(format!("{}/responses", base_url.trim_end_matches('/')))
        .header(header::AUTHORIZATION, format!("Bearer {api_key}")).timeout(Duration::from_secs(15))
        .json(&serde_json::json!({ "model": model_id, "input": "ping", "max_output_tokens": 16 })).send().await;
    let (ok, status_str, compat) = match resp {
        Ok(r) if r.status().is_success() => (true, "ready", "verified"),
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => (false, "authentication_failed", "unverified"),
        Ok(r) if r.status().as_u16() == 404 => (false, "model_unavailable", "unsupported"),
        Ok(r) if matches!(r.status().as_u16(), 400 | 422) => (false, "unsupported", "unsupported"),
        Ok(_) => (false, "failed", "unverified"),
        Err(_) => (false, "connection_failed", "unverified"),
    };
    if let Some(revision) = selection {
        if let Err(r) = st.update_provider_models(req.session_id.as_deref(), &revision, |p| {
            p.compatibility.insert(model_id.clone(), compat.to_string());
        }) { return r; }
    }
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(serde_json::json!({ "ok": ok, "status": status_str, "model": model_id, "compatibility": compat }))).into_response()
}

fn mcp_err(id: serde_json::Value, code: i64, msg: &str) -> Response {
    (StatusCode::OK, Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }))).into_response()
}

async fn post_provider_tools_mcp(State(st): State<CodexRouteState>, headers: HeaderMap, Json(msg): Json<serde_json::Value>) -> Response {
    // Reject forwarded proxy headers on the loopback-only provider MCP endpoint.
    if headers.contains_key("x-forwarded-for")
        || headers.contains_key("forwarded")
        || headers.contains_key("x-real-ip")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "detail": "Provider MCP endpoint is loopback-only." })),
        )
            .into_response();
    }
    let mcp_header_ok = headers
        .get(crate::provider_mcp::CODEX_PROVIDER_MCP_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|tok| {
            crate::auth_middleware::constant_time_eq_str(
                tok,
                crate::provider_mcp::codex_provider_mcp_header_secret(),
            )
        });
    if !mcp_header_ok {
        if let Err(r) = check_session_auth(&st.store, &headers) {
            return r;
        }
    }
    let Some(obj) = msg.as_object() else { return mcp_err(serde_json::Value::Null, -32600, "Invalid Request"); };
    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") { return mcp_err(serde_json::Value::Null, -32600, "Invalid Request"); }
    let req_id = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = obj.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
    if !params.is_object() { return mcp_err(req_id, -32602, "Invalid params"); }
    match method {
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "initialize" => (StatusCode::OK, Json(serde_json::json!({
            "jsonrpc": "2.0", "id": req_id,
            "result": { "protocolVersion": params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("2025-06-18"), "capabilities": { "tools": { "listChanged": false } }, "serverInfo": { "name": "AgentsDock", "version": "2.0.0" } }
        }))).into_response(),
        "ping" => (StatusCode::OK, Json(serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }))).into_response(),
        "tools/list" => (StatusCode::OK, Json(serde_json::json!({
            "jsonrpc": "2.0", "id": req_id,
            "result": { "tools": [crate::provider_mcp::provider_tool_definition()] }
        }))).into_response(),
        "tools/call" => {
            if params.get("name").and_then(|v| v.as_str()) != Some("run") || !params.get("arguments").map(|v| v.is_object()).unwrap_or(false) { return mcp_err(req_id, -32602, "Invalid params"); }
            let Some(meta) = params.get("_meta").and_then(|v| v.as_object()) else { return mcp_err(req_id, -32602, "Missing turn metadata"); };
            let Some(tm) = meta.get("x-codex-turn-metadata").and_then(|v| v.as_object()) else { return mcp_err(req_id, -32602, "Missing turn metadata"); };
            if ["parent_thread_id", "parent_turn_id", "root_turn_id", "subagent_kind"].iter().any(|k| tm.get(*k).map(|v| !v.is_null()).unwrap_or(false)) {
                return mcp_err(req_id, -32602, "Subagent tool calls are forbidden");
            }
            let (tid, turn_id, call_id) = (tm.get("thread_id").and_then(|v| v.as_str()).unwrap_or(""), tm.get("turn_id").and_then(|v| v.as_str()).unwrap_or(""), meta.get("callId").and_then(|v| v.as_str()).unwrap_or(""));
            let cm = tm.get("responsesapi_client_metadata").or_else(|| tm.get("responsesapiClientMetadata")).and_then(|v| v.as_object()).unwrap_or(tm);
            let (run_id, proof) = (cm.get("agentsdock_run_id").and_then(|v| v.as_str()).unwrap_or(""), cm.get("agentsdock_run_proof").and_then(|v| v.as_str()).unwrap_or(""));
            // Codex creates goal turns without turn/start client metadata. Only the authenticated
            // provider and the exact native turn bound to this live run can use its helper lease.
            let native = if mcp_header_ok && run_id.is_empty() && proof.is_empty() {
                st.supervisor().and_then(|m| m.active_goal_turn(&st.store, tid))
                    .or_else(|| crate::codex_app_server::custom_goal_turn(&st.store, tid))
                    .filter(|(_, _, current)| current == turn_id)
                    .map(|(sid, run, _)| {
                        let proof = crate::provider_mcp::codex_provider_mcp_run_proof(&sid, tid, &run);
                        (run, proof)
                    })
            } else { None };
            let (run_id, proof) = native.as_ref().map(|(r, p)| (r.as_str(), p.as_str())).unwrap_or((run_id, proof));
            if tid.is_empty() || turn_id.is_empty() || call_id.is_empty() || run_id.is_empty() || proof.len() != 64 || !proof.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return mcp_err(req_id, -32602, "Incomplete turn metadata");
            }
            let args = params.get("arguments").unwrap_or(&serde_json::Value::Null);
            let (text, is_error) = match crate::provider_mcp::execute_codex_mcp_call(
                &st.store, tid, run_id, proof, call_id, args,
            )
            .await
            {
                Ok((t, err)) => (t, err),
                Err(msg) => (msg.to_string(), true),
            };
            (StatusCode::OK, Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "content": [{ "type": "text", "text": text }], "isError": is_error }
            }))).into_response()
        }
        _ => mcp_err(req_id, -32601, "Method not found"),
    }
}

pub fn router(store: Arc<ServerStore>) -> Router { build_router_inner(store, default_state_dir(), None, true) }

pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router {
    build_router_inner(store, state_dir, None, true)
}

pub fn router_with_config(store: Arc<ServerStore>, state_dir: PathBuf, supervisor: Option<Arc<CodexAppServerSupervisor>>) -> Router {
    build_router_inner(store, state_dir, supervisor, false)
}

fn build_router_inner(store: Arc<ServerStore>, state_dir: PathBuf, supervisor: Option<Arc<CodexAppServerSupervisor>>, use_global_supervisor: bool) -> Router {
    let state = CodexRouteState {
        store, state_dir, supervisor, use_global_supervisor,
        provider_updates: Arc::default(),
        interactions: Arc::new(PendingInteractionRegistry::default()),
        http_client: reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap_or_default(),
    };
    Router::new()
        .route("/api/sessions/:id/codex/runtime", get(get_runtime))
        .route("/api/sessions/:id/codex/load", post(post_load))
        .route("/api/sessions/:id/codex/compact", post(post_compact))
        .route("/api/sessions/:id/codex/rollback", post(post_rollback))
        .route("/api/sessions/:id/codex/rotate", post(post_rotate))
        .route("/api/sessions/:id/codex/review", post(post_review))
        .route("/api/sessions/:id/codex/shell", post(post_shell))
        .route("/api/sessions/:id/codex/kill-writers", post(post_kill_writers))
        .route("/api/sessions/:id/codex/background-terminals", get(get_bg_terminals).delete(delete_bg_all))
        .route("/api/sessions/:id/codex/background-terminals/:process_id", delete(delete_bg_one))
        .route("/api/sessions/:id/codex/background-terminals/terminate", post(post_bg_terminate))
        .route("/api/sessions/:id/codex/background-terminals/clean", post(post_bg_clean))
        .route("/api/sessions/:id/codex/permission-profiles", get(get_permission_profiles))
        .route("/api/sessions/:id/codex/goal", get(get_codex_goal).put(put_codex_goal).delete(delete_codex_goal))
        .route("/api/sessions/:id/codex/interactions/:interaction_id/resolve", post(post_resolve_interaction))
        .route("/api/admin/codex/goals", get(get_admin_goals).put(put_admin_goals))
        .route("/api/admin/codex/subagents", get(get_admin_subagents).put(put_admin_subagents))
        .route("/api/admin/codex/auth", get(get_admin_auth))
        .route("/api/admin/codex/auth/api-key", post(post_admin_auth_api_key))
        .route("/api/admin/codex/provider", get(get_admin_provider).put(put_admin_provider).delete(delete_admin_provider))
        .route("/api/admin/codex/provider/models", get(get_admin_provider_models).post(post_admin_provider_models))
        .route("/api/admin/codex/provider/test", post(post_admin_provider_test))
        .route("/api/agent/provider-tools/mcp", post(post_provider_tools_mcp))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_goal_runs_native_turns_without_sending_a_user_message() {
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cli = root.join("codex");
        std::fs::write(&cli, r#"#!/usr/bin/env python3
import json, sys
if '--version' in sys.argv:
    print('codex-cli 0.177.4')
    sys.exit()
def send(**msg):
    print(json.dumps(msg),flush=True)
def event(method, **fields):
    send(method=method, params=dict(threadId='original', **fields))
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    i,m,p = req['id'], req['method'], req.get('params',{})
    with open('methods', 'a') as out: print(m,file=out)
    if m == 'thread/resume':
        assert p['threadId'] == 'original'
        send(id=i,result={'thread':{'id':'original'}})
    elif m == 'thread/goal/set':
        if p.get('objective') == 'reject':
            send(id=i,error={'code':-32000,'message':'goal rejected'})
            continue
        assert p['threadId']=='original' and p['origin']=='user' and p['tokenBudget']==500
        goal=dict(threadId='original',objective=p['objective'],status='active',tokensUsed=0,timeUsedSeconds=0,tokenBudget=500,createdAt=10,updatedAt=10)
        # A cold thread/resume can publish its previous snapshot while goal/set is in flight.
        event('thread/goal/updated',goal=dict(goal,status='paused',objective='old',updatedAt=1))
        event('thread/goal/updated',goal=goal)
        event('turn/started',turn=dict(id='one',status='inProgress'))
        send(id=i,result={'goal':goal})
        for n,turn in enumerate(['one','two'],1):
            if n>1: event('turn/started',turn=dict(id=turn,status='inProgress'))
            event('item/completed',turnId=turn,item=dict(type='agentMessage',id=turn,phase='final_answer',text=turn))
            goal.update(status='complete' if n==2 else 'active',tokensUsed=10*n,timeUsedSeconds=n,updatedAt=10+n)
            event('thread/goal/updated',goal=goal)
            event('turn/completed',turn=dict(id=turn,status='completed'))
    elif m == 'thread/goal/clear':
        send(id=i,result={'cleared':True})
    elif m == 'thread/goal/get': send(id=i,result={'goal':goal})
    else: send(id=i,result={})
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mgr = CodexAppServerSupervisor::new_with_hub_auth(cli.to_string_lossy().into(), vec![], root.into(), 4, None);
        let store = Arc::new(ServerStore::open(root.join("db").to_str().unwrap(), "test".into(), "adm".into()).unwrap());
        store.create_session(Some("s".into()), "Test".into(), Backend::Codex, None, Some(root.to_string_lossy().into()), None, None).unwrap();
        store.record_provider_session_id("s", Backend::Codex, "original").unwrap();
        let router = router_with_config(store.clone(), root.into(), Some(mgr.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api",listener.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(listener,router).await.unwrap() });
        let client = reqwest::Client::new();
        let put = |url: &str| client.put(url).header("x-agentsdock-token","adm");
        let url = format!("{base}/sessions/s/codex/goal");
        put(&format!("{base}/admin/codex/goals")).json(&json!({"enabled":true})).send().await.unwrap().error_for_status().unwrap();
        let res = put(&url).json(&json!({"objective":"iterate","status":"active","token_budget":500})).send().await.unwrap();
        assert_eq!(res.status(),200,"{}",res.text().await.unwrap());
        let wait = || async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while store.is_session_running("s") { tokio::time::sleep(Duration::from_millis(10)).await; }
            }).await.unwrap();
        };
        wait().await;
        let saved = store.get_session("s").unwrap().unwrap();
        assert_eq!(saved.goal.as_ref().map(|g| g.iterations), Some(2));
        let goal = saved.codex_goal.expect("missing native goal");
        assert_eq!((goal["status"].as_str(),goal["tokensUsed"].as_u64()),(Some("complete"),Some(20)));
        let events = store.load_events_page("s",0,None,100).unwrap();
        assert!(!events.iter().any(|e| e.extra.get("goal").is_some_and(|g| g["objective"] == "old")));
        assert_eq!(events.iter().filter(|e| e.event_type=="turn_started" && e.prompt.is_none()).count(),1);
        assert_eq!(events.iter().filter(|e| e.event_type=="turn_finished").count(),1);
        assert_eq!(events.iter().filter(|e| e.event_type=="assistant_text").filter_map(|e|e.text.as_deref()).collect::<Vec<_>>(),["one","two"]);
        let rejected = put(&url).json(&json!({"objective":"reject","status":"active"})).send().await.unwrap();
        assert_eq!(rejected.status(),502);
        wait().await;
        assert_eq!(store.get_session("s").unwrap().unwrap().codex_goal,Some(goal));
        client.delete(&url).header("x-agentsdock-token","adm").send().await.unwrap().error_for_status().unwrap();
        assert!(store.get_session("s").unwrap().unwrap().codex_goal.is_none());
        let methods = std::fs::read_to_string(root.join("methods")).unwrap();
        assert!(!methods.contains("turn/start") && !methods.contains("thread/start"));
        assert!(methods.contains("thread/goal/clear"));
        mgr.close().await;
        srv.abort();
    }

    #[tokio::test]
    async fn codex_session_admin_provider_and_mcp_routes_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("c.sqlite3").to_str().unwrap(), "test".into(), "adm".into()).unwrap());
        store.create_session(Some("s_cx".into()), "Codex".into(), Backend::Codex, None, Some(dir.path().to_string_lossy().to_string()), None, None).unwrap();
        store.record_provider_session_id("s_cx", Backend::Codex, "thr_99").unwrap();

        let mock_p = Router::new()
            .route("/models", get(|| async { Json(serde_json::json!({ "data": [{ "id": "custom-gpt-5" }] })) }))
            .route("/responses", post(|| async { Json(serde_json::json!({ "id": "resp_1", "output": [] })) }));
        let pl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p_port = pl.local_addr().unwrap().port();
        tokio::spawn(async move { let _ = axum::serve(pl, mock_p).await; });

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let dir_path = dir.path().to_path_buf();
        tokio::spawn(async move { let _ = axum::serve(l, router_with_config(store, dir_path, None)).await; });

        let cli = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");

        let rt: serde_json::Value = cli.get(format!("{base}/api/sessions/s_cx/codex/runtime")).header("x-agentsdock-token", "adm").send().await.unwrap().json().await.unwrap();
        assert_eq!(rt["available"], true);
        let rb = cli.post(format!("{base}/api/sessions/s_cx/codex/rollback")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "confirmed": false, "num_turns": 1 })).send().await.unwrap();
        assert_eq!(rb.status(), 400);
        assert!(rb.json::<serde_json::Value>().await.unwrap()["detail"].is_string());

        assert_eq!(cli.put(format!("{base}/api/admin/codex/goals")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "enabled": true })).send().await.unwrap().status(), 200);
        assert_eq!(cli.put(format!("{base}/api/sessions/s_cx/codex/goal")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "objective": "Ship D02", "status": "paused", "time_budget_seconds": 60, "time_budget_exhausted": true })).send().await.unwrap().status(), 200);
        assert_eq!(cli.put(format!("{base}/api/sessions/s_cx/codex/goal")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "objective": "Ship D02", "status": "active" })).send().await.unwrap().status(), 409);
        assert_eq!(cli.delete(format!("{base}/api/sessions/s_cx/codex/goal")).header("x-agentsdock-token", "adm").send().await.unwrap().status(), 200);

        assert_eq!(cli.put(format!("{base}/api/admin/codex/subagents")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "max_concurrent_threads_per_session": 6 })).send().await.unwrap().status(), 200);
        assert_eq!(cli.post(format!("{base}/api/admin/codex/auth/api-key")).header("x-agentsdock-token", "adm").send().await.unwrap().status(), 409);

        let put_p: serde_json::Value = cli.put(format!("{base}/api/admin/codex/provider")).header("x-agentsdock-token", "adm")
            .json(&serde_json::json!({ "base_url": format!("http://127.0.0.1:{p_port}"), "api_key": "sk-test-123", "model": "custom-gpt-5" })).send().await.unwrap().json().await.unwrap();
        assert!(put_p["configured"] == true && put_p.get("api_key").is_none());
        let models: serde_json::Value = cli.get(format!("{base}/api/admin/codex/provider/models")).header("x-agentsdock-token", "adm").send().await.unwrap().json().await.unwrap();
        assert_eq!(models["ok"], true);
        let probe: serde_json::Value = cli.post(format!("{base}/api/admin/codex/provider/test")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "model": "custom-gpt-5" })).send().await.unwrap().json().await.unwrap();
        assert_eq!(probe["compatibility"], "verified");
        assert_eq!(cli.delete(format!("{base}/api/admin/codex/provider")).header("x-agentsdock-token", "adm").send().await.unwrap().status(), 200);

        let init: serde_json::Value = cli.post(format!("{base}/api/agent/provider-tools/mcp")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).send().await.unwrap().json().await.unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "AgentsDock");
        let sub_rej: serde_json::Value = cli.post(format!("{base}/api/agent/provider-tools/mcp")).header("x-agentsdock-token", "adm").json(&serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "run", "arguments": { "helper": "chats", "arguments": ["list"] }, "_meta": { "callId": "c1", "x-codex-turn-metadata": { "parent_thread_id": "p1", "thread_id": "t1", "turn_id": "u1" } } } })).send().await.unwrap().json().await.unwrap();
        assert_eq!(sub_rej["error"]["code"], -32602);
        // Unregistered/expired proof MUST fail closed with isError: true.
        let unreg: serde_json::Value = cli.post(format!("{base}/api/agent/provider-tools/mcp")).header(crate::provider_mcp::CODEX_PROVIDER_MCP_HEADER_NAME, crate::provider_mcp::codex_provider_mcp_header_secret()).json(&serde_json::json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "run", "arguments": { "helper": "chats", "arguments": ["list"] }, "_meta": { "callId": "c2", "x-codex-turn-metadata": { "thread_id": "t1", "turn_id": "u1", "responsesapi_client_metadata": { "agentsdock_run_id": "run_1", "agentsdock_run_proof": "a".repeat(64) } } } } })).send().await.unwrap().json().await.unwrap();
        assert_eq!(unreg["result"]["isError"], true);
        assert_eq!(unreg["result"]["content"][0]["text"], crate::provider_mcp::PROVIDER_TOOL_UNAVAILABLE_MSG);
    }

    #[tokio::test]
    async fn codex_provider_mcp_executes_real_publish_for_live_registered_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("c2.sqlite3").to_str().unwrap(), "test".into(), "adm".into()).unwrap());
        let sess = store.create_session(Some("s_cx_mcp".into()), "Codex MCP".into(), Backend::Codex, None, Some(dir.path().to_string_lossy().to_string()), None, None).unwrap();
        let (tx, _rx) = tokio::sync::oneshot::channel();
        store.register_active_run(&sess.id, "run_cx_1", tx);

        let reg = crate::agent_authority::registry_for_store(&store);
        let app = Router::new()
            .merge(router_with_config(store.clone(), dir.path().to_path_buf(), None))
            .merge(crate::agent_authority::router_with_registry(store.clone(), reg.clone()))
            .merge(crate::files_api::router_with_state_dir(store.clone(), dir.path().to_path_buf()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await; });

        let origin = format!("http://{addr}");
        let mut mreq = crate::agent_authority::MintCapabilityRequest::new(&sess.id, "run_cx_1", [crate::agent_authority::AgentScope::Publish]);
        mreq.server_origin = Some(origin.clone());
        let (minted, _lease) = reg.mint_leased(mreq).unwrap();
        let cli_env = crate::agent_authority::build_agent_cli_env(&sess.id, &origin, &minted.authority_file, dir.path(), &[crate::agent_authority::AgentScope::Publish]);
        let (proof, guard) = crate::provider_mcp::register_codex_mcp_run(&sess.id, "thr_live", "run_cx_1", &cli_env);

        let artifact = dir.path().join("out.txt");
        std::fs::write(&artifact, b"CODEX_MCP_DATA").unwrap();
        let entry = serde_json::json!({ "path": artifact.to_string_lossy(), "title": "Codex Out" }).to_string();

        let cli = reqwest::Client::new();
        let resp: serde_json::Value = cli.post(format!("{origin}/api/agent/provider-tools/mcp"))
            .header(crate::provider_mcp::CODEX_PROVIDER_MCP_HEADER_NAME, crate::provider_mcp::codex_provider_mcp_header_secret())
            .json(&serde_json::json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "run",
                    "arguments": { "helper": "publish", "arguments": ["--entry-json", entry] },
                    "_meta": { "callId": "call_pub_1", "x-codex-turn-metadata": { "thread_id": "thr_live", "turn_id": "u1", "responsesapi_client_metadata": { "agentsdock_run_id": "run_cx_1", "agentsdock_run_proof": proof } } }
                }
            }))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let receipt: serde_json::Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["ok"], true);
        let art_id = receipt["receipts"][0]["artifact_id"].as_str().unwrap();

        let dl = cli.get(format!("{origin}/api/sessions/{}/files/{art_id}", sess.id))
            .header("X-AgentsDock-Token", "adm").send().await.unwrap();
        assert_eq!(dl.status(), StatusCode::OK);
        assert_eq!(dl.bytes().await.unwrap().as_ref(), b"CODEX_MCP_DATA");

        drop(guard);
        store.finish_active_run(&sess.id, "run_cx_1");
        srv.abort();
    }

    #[tokio::test]
    async fn codex_runtime_sets_waiting_on_user_input_for_request_user_input() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ServerStore::open(dir.path().join("cx_flag.sqlite3").to_str().unwrap(), "test".into(), "adm".into()).unwrap());
        let sess = store.create_session(None, "Codex Q".into(), Backend::Codex, None, None, None, None).unwrap();
        let manager = crate::codex_app_server::CodexAppServerSupervisor::new(
            "codex".into(),
            Vec::new(),
            dir.path().to_path_buf(),
            4,
        );
        let (_item, _rx) = manager.interactions.register_full(
            sess.id.clone(),
            Some("thr_q".into()),
            Some("turn_1".into()),
            Some("item_1".into()),
            None,
            "item/tool/requestUserInput".into(),
            serde_json::json!({ "questions": [{ "id": "q1", "question": "Color?", "options": [{ "label": "Red" }] }] }),
        );
        let app = router_with_config(store.clone(), dir.path().to_path_buf(), Some(manager));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(l, app).await; });

        let rt: serde_json::Value = reqwest::Client::new()
            .get(format!("http://{addr}/api/sessions/{}/codex/runtime", sess.id))
            .header("X-AgentsDock-Token", "adm")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rt["status"]["activeFlags"], serde_json::json!(["waitingOnUserInput"]));
        assert_eq!(rt["pending_interactions"].as_array().unwrap().len(), 1);
        srv.abort();
    }
}
