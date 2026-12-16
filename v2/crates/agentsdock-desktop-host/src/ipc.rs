//! Full `window.agentsDock` IPC channel dispatcher matching `electron/src/main/ipc.ts`
//! and `electron/src/preload/index.ts`.

use crate::state::{
    base64_decode, build_session_ws_req, compact_timeline_events_in_value, derive_has_more,
    json_events_max_end_seq, normalize_timeline_snapshot, normalize_url, pct_encode,
    read_token_file, DesktopHostState, HubAuthMode, TIMELINE_TAIL_LIMIT,
};
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SERVER_UPDATE_TIMEOUT: Duration = Duration::from_secs(120);
const CLI_UPDATE_TIMEOUT: Duration = Duration::from_secs(11 * 60);
const CODEX_PROVIDER_TEST_TIMEOUT: Duration = Duration::from_secs(55);
const MAX_AGENT_TEXT_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
const STALE_WORKSPACE_SCOPE_ERROR: &str = "Server profile switch superseded this operation.";
const REMOTE_AGENT_ROUTE_UNAVAILABLE: &str =
    "Remote agent routes cannot be used from @Chat. Use @@ Team Network Inbox for cross-server messages.";

struct VerifiedWorkspaceScope {
    profile_id: String,
    profile_generation: u64,
    server_identity: Option<String>,
    require_null_identity: bool,
}

fn active_server_identity(
    state: &DesktopHostState,
    profile: &crate::state::StoredProfile,
) -> Option<String> {
    profile
        .server_identity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            state.get_runtime_health(&profile.id).and_then(|h| {
                h.get("server_identity")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
        })
}

fn capture_current_scope(state: &DesktopHostState) -> Result<VerifiedWorkspaceScope> {
    let gen = state.profile_generation();
    let active = state.active_profile()?;
    let ident = active_server_identity(state, &active);
    Ok(VerifiedWorkspaceScope {
        profile_id: active.id,
        profile_generation: gen,
        server_identity: ident,
        require_null_identity: false,
    })
}

fn require_workspace_scope(
    state: &DesktopHostState,
    scope_arg: Option<&Value>,
) -> Result<VerifiedWorkspaceScope> {
    let obj = scope_arg
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR))?;
    let expected_pid = obj
        .get("profileId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR))?;
    let active_gen = state.profile_generation();
    let active = state.active_profile()?;
    if active.id != expected_pid {
        return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
    }
    if let Some(gen_val) = obj.get("profileGeneration") {
        if !gen_val.is_null() && gen_val.as_u64() != Some(active_gen) {
            return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
        }
    }
    let current_identity = active_server_identity(state, &active);
    let mut require_null_identity = false;
    if let Some(ident_val) = obj.get("serverIdentity") {
        match ident_val {
            Value::Null => {
                if current_identity.is_some() {
                    return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
                }
                require_null_identity = true;
            }
            Value::String(s) => {
                let expected = s.trim();
                if expected.is_empty() {
                    if current_identity.is_some() {
                        return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
                    }
                    require_null_identity = true;
                } else if current_identity.as_deref() != Some(expected) {
                    return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
                }
            }
            _ => return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR)),
        }
    }
    Ok(VerifiedWorkspaceScope {
        profile_id: active.id,
        profile_generation: active_gen,
        server_identity: current_identity,
        require_null_identity,
    })
}

fn assert_current_scope(
    state: &DesktopHostState,
    scope: &VerifiedWorkspaceScope,
) -> Result<()> {
    if state.active_profile_id() != scope.profile_id
        || state.profile_generation() != scope.profile_generation
    {
        return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
    }
    let current_identity = state
        .active_profile()
        .ok()
        .and_then(|p| active_server_identity(state, &p));
    if let Some(ref expected) = scope.server_identity {
        if current_identity.as_deref() != Some(expected.as_str()) {
            return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
        }
    } else if scope.require_null_identity && current_identity.is_some() {
        return Err(anyhow!("{}", STALE_WORKSPACE_SCOPE_ERROR));
    }
    Ok(())
}

fn is_route_revision_conflict(status: u16, parsed: &Value) -> bool {
    if status != 409 {
        return false;
    }
    match parsed.get("detail") {
        Some(Value::String(s)) => s == "route revision conflict",
        Some(Value::Object(map)) => {
            map.get("code").and_then(|v| v.as_str()) == Some("route_revision_conflict")
        }
        _ => false,
    }
}

fn arg_str<'a>(args: &'a [Value], idx: usize) -> &'a str {
    args.get(idx).and_then(|v| v.as_str()).unwrap_or("")
}

fn arg_opt_str<'a>(args: &'a [Value], idx: usize) -> Option<&'a str> {
    args.get(idx).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

fn arg_str_or_u64(args: &[Value], idx: usize) -> Option<String> {
    match args.get(idx) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn arg_u64(args: &[Value], idx: usize) -> Option<u64> {
    args.get(idx).and_then(|v| v.as_u64())
}

fn arg_bool(args: &[Value], idx: usize) -> bool {
    args.get(idx).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn arg_val(args: &[Value], idx: usize) -> Value {
    args.get(idx).cloned().unwrap_or(Value::Null)
}

fn scope_profile_id(args: &[Value], idx: usize) -> Option<&str> {
    args.get(idx).and_then(|s| s.get("profileId")).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

fn build_query(pairs: &[(&str, Option<String>)]) -> String {
    let mut parts = Vec::new();
    for (k, v) in pairs {
        if let Some(val) = v {
            parts.push(format!("{}={}", pct_encode(k), pct_encode(val)));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

fn normalize_timeline_page(mut page: Value) -> Value {
    compact_timeline_events_in_value(&mut page);
    if let Some(obj) = page.as_object_mut() {
        let has_more = derive_has_more(obj);
        obj.insert("has_more".to_string(), Value::Bool(has_more));
        obj.insert("hasMoreEvents".to_string(), Value::Bool(has_more));
        if obj.get("before").map(|v| v.is_null()).unwrap_or(true) {
            let first_seq = obj
                .get("events")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|e| e.get("seq"))
                .cloned()
                .unwrap_or(Value::Null);
            obj.insert("before".to_string(), first_seq);
        }
        if !obj.contains_key("queued_turns") {
            let qt = obj.get("queuedTurns").cloned().unwrap_or_else(|| json!([]));
            obj.insert("queued_turns".to_string(), qt);
        }
    }
    page
}

fn normalize_server_update_status(mut status: Value) -> Value {
    if let Some(obj) = status.as_object_mut() {
        let phase = obj.get("phase").and_then(|v| v.as_str()).unwrap_or("");
        if phase == "current" || phase == "complete" {
            obj.insert("update_available".to_string(), Value::Bool(false));
        }
    }
    status
}

async fn resolve_server_update_target(
    state: &DesktopHostState,
    pid: Option<&str>,
) -> Option<(String, String)> {
    let profile = match pid {
        Some(id) => state.profile_by_id(id)?,
        None => state.active_profile().ok()?,
    };
    let mut health = state.get_runtime_health(&profile.id);
    if health.is_none() {
        if let Ok(h) = state
            .hub_json(Some(&profile.id), Method::GET, "/api/health", None, HubAuthMode::Bearer)
            .await
        {
            state.set_runtime_health(&profile.id, h.clone());
            health = Some(h);
        }
    }
    let ident = profile
        .server_identity
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            health
                .as_ref()
                .and_then(|h| h.get("server_identity"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })?;
    let inst = health
        .as_ref()
        .and_then(|h| h.get("server_instance_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)?;
    Some((ident, inst))
}

const HUB_DEPLOY_NO_ANSWER_WINDOW: Duration = Duration::from_secs(120);

fn resolve_hub_job_row_profile_id(state: &DesktopHostState, hub_pid: &str, server: &str) -> Option<String> {
    if server == "hub" {
        return Some(hub_pid.to_string());
    }
    let hub = state.profile_by_id(hub_pid)?;
    let prefix = format!("{}/api/remote/", normalize_url(&hub.server_url));
    state.all_profiles().into_iter().find_map(|p| {
        let u = normalize_url(&p.server_url);
        let rest = u.strip_prefix(&prefix)?;
        (rest.trim_matches('/') == server).then_some(p.id)
    })
}

fn strip_entry_label(message: &str, label: Option<&str>) -> String {
    if let Some(lbl) = label {
        let prefix = format!("{lbl}: ");
        if let Some(rest) = message.strip_prefix(&prefix) {
            return rest.to_string();
        }
    }
    message.to_string()
}

fn emit_hub_deploy_job_progress(
    state: &DesktopHostState,
    hub_pid: &str,
    progress_event: &str,
    target_profile_id: Option<&str>,
    entries: &[Value],
    seen_log_len: usize,
    job: &Value,
    rows: &mut HashMap<String, String>,
    cli_results: &mut HashMap<String, Vec<String>>,
    reported: &mut HashSet<String>,
) {
    let is_update_all = progress_event == "remote-servers:update-all-progress";
    let is_running_job = progress_event == "remote-servers:running-job-progress";

    if !is_update_all && !is_running_job {
        for entry in entries.iter().skip(seen_log_len) {
            let mut payload = entry.clone();
            if let (Some(pid), Some(obj)) = (target_profile_id, payload.as_object_mut()) {
                obj.entry("profileId".to_string()).or_insert_with(|| json!(pid));
            }
            state.emit(progress_event, payload);
        }
        return;
    }

    for entry in entries.iter().skip(seen_log_len) {
        let phase = entry.get("phase").and_then(|v| v.as_str()).unwrap_or("");
        let raw_msg = entry.get("message").and_then(|v| v.as_str()).unwrap_or("");
        let label = entry.get("label").and_then(|v| v.as_str());
        let server = entry.get("server").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        let row_pid = server.and_then(|s| resolve_hub_job_row_profile_id(state, hub_pid, s));

        if let (Some(srv), Some(pid)) = (server, row_pid) {
            rows.insert(pid.clone(), srv.to_string());
            let msg = strip_entry_label(raw_msg, label);
            if phase == "cli" && !msg.ends_with('…') && !msg.is_empty() {
                cli_results.entry(pid.clone()).or_default().push(msg.clone());
            }
            if is_update_all {
                let step = if phase == "restart" { "restart" } else { "redeploy" };
                state.emit(
                    progress_event,
                    json!({
                        "profileId": pid,
                        "step": step,
                        "message": msg,
                        "detail": msg,
                    }),
                );
            } else {
                state.emit(
                    progress_event,
                    json!({
                        "phase": phase,
                        "profileId": pid,
                        "message": msg,
                    }),
                );
            }
        } else if is_running_job {
            state.emit(
                progress_event,
                json!({
                    "phase": phase,
                    "message": raw_msg,
                }),
            );
        } else {
            let step = if phase == "restart" { "restart" } else { "redeploy" };
            state.emit(
                progress_event,
                json!({
                    "profileId": hub_pid,
                    "step": step,
                    "message": raw_msg,
                    "detail": raw_msg,
                }),
            );
        }
    }

    if let Some(results) = job.get("results").and_then(|v| v.as_object()) {
        for (pid, srv) in rows.iter() {
            if reported.contains(srv) {
                continue;
            }
            let Some(failures) = results.get(srv).and_then(|v| v.as_array()) else {
                continue;
            };
            reported.insert(srv.clone());
            let fail_strs: Vec<String> = failures
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            let failed = !fail_strs.is_empty();
            let summary = if failed {
                fail_strs.join(" · ")
            } else {
                cli_results.get(pid).map(|v| v.join(" · ")).unwrap_or_default()
            };
            if is_update_all {
                let mut payload = json!({
                    "profileId": pid,
                    "step": "done",
                    "failed": failed,
                    "message": summary,
                    "detail": summary,
                });
                if failed {
                    payload["error"] = Value::String(summary);
                }
                state.emit(progress_event, payload);
            } else {
                state.emit(
                    progress_event,
                    json!({
                        "phase": "complete",
                        "profileId": pid,
                        "finished": { "failed": failed },
                        "message": summary,
                    }),
                );
            }
        }
    }
}

async fn poll_hub_deploy_job(
    state: &DesktopHostState,
    hub_pid: &str,
    job_id: &str,
    progress_event: &str,
    target_profile_id: Option<&str>,
) -> Result<Value> {
    struct ActiveJobGuard<'a> {
        state: &'a DesktopHostState,
        job_id: String,
    }
    impl Drop for ActiveJobGuard<'_> {
        fn drop(&mut self) {
            self.state.clear_active_hub_deploy_job(&self.job_id);
        }
    }
    let track_cancel = progress_event != "remote-servers:redeploy-progress";
    let _guard = if track_cancel {
        state.set_active_hub_deploy_job(job_id.to_string());
        Some(ActiveJobGuard {
            state,
            job_id: job_id.to_string(),
        })
    } else {
        None
    };

    let mut seen_log_len = 0usize;
    let mut unanswered_since: Option<Instant> = None;
    let mut rows: HashMap<String, String> = HashMap::new();
    if progress_event == "remote-servers:update-all-progress" {
        rows.insert(hub_pid.to_string(), "hub".to_string());
    }
    let mut cli_results: HashMap<String, Vec<String>> = HashMap::new();
    let mut reported: HashSet<String> = HashSet::new();
    let path = format!("/api/admin/remote-servers/deploy/{}", pct_encode(job_id));
    let started_at = Instant::now();
    let overall_timeout = Duration::from_secs(30 * 60);

    loop {
        if track_cancel && state.is_hub_deploy_cancelled() {
            return Err(anyhow!("Remote server deployment job {job_id} was cancelled"));
        }
        if started_at.elapsed() > overall_timeout {
            return Err(anyhow!("Remote server deployment job {job_id} timed out"));
        }
        let poll_res = state
            .hub_json_with_status(Some(hub_pid), Method::GET, &path, None, HubAuthMode::NativeAdmin)
            .await;
        let job = match poll_res {
            Ok((status, parsed)) if (200..300).contains(&status) => {
                unanswered_since = None;
                parsed
            }
            Ok((404, parsed)) => {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(404, &parsed)));
            }
            Ok((status, parsed)) if matches!(status, 502 | 503 | 504) => {
                let since = *unanswered_since.get_or_insert_with(Instant::now);
                if since.elapsed() > HUB_DEPLOY_NO_ANSWER_WINDOW {
                    return Err(anyhow!(
                        "Hub did not answer for 2 minutes during deployment ({})",
                        DesktopHostState::format_hub_error(status, &parsed)
                    ));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            Ok((status, parsed)) => {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            Err(err) => {
                // load-bearing: during `hub_first` update-all, the hub restarts itself mid-job;
                // tolerate connection refused / reset for up to 120s instead of aborting immediately.
                let since = *unanswered_since.get_or_insert_with(Instant::now);
                if since.elapsed() > HUB_DEPLOY_NO_ANSWER_WINDOW {
                    return Err(anyhow!(
                        "Hub did not come back within 2 minutes during deployment: {err}"
                    ));
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        let entries = job
            .get("log")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        emit_hub_deploy_job_progress(
            state,
            hub_pid,
            progress_event,
            target_profile_id,
            &entries,
            seen_log_len,
            &job,
            &mut rows,
            &mut cli_results,
            &mut reported,
        );
        seen_log_len = entries.len();

        let job_status = job.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let is_done = job.get("done").and_then(|v| v.as_bool()) == Some(true)
            || matches!(job_status, "done" | "completed" | "failed" | "error" | "cancelled" | "canceled");
        if is_done {
            let job_err = job
                .get("error")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let failed = job_err.is_some()
                || matches!(job_status, "failed" | "error" | "cancelled" | "canceled");
            if progress_event == "remote-servers:update-all-progress"
                || progress_event == "remote-servers:running-job-progress"
            {
                let shown: HashSet<&str> = rows.values().map(String::as_str).collect();
                let unshown_failures = job
                    .get("results")
                    .and_then(|v| v.as_object())
                    .is_some_and(|m| {
                        m.iter().any(|(srv, val)| {
                            !shown.contains(srv.as_str())
                                && val.as_array().is_some_and(|a| !a.is_empty())
                        })
                    });
                for (pid, srv) in &rows {
                    if !reported.contains(srv) || (unshown_failures && pid == hub_pid) {
                        let msg = job_err.unwrap_or("").to_string();
                        if progress_event == "remote-servers:update-all-progress" {
                            let mut payload = json!({
                                "profileId": pid,
                                "step": "done",
                                "failed": failed || unshown_failures,
                                "message": msg,
                                "detail": msg,
                            });
                            if failed || unshown_failures {
                                payload["error"] = Value::String(msg);
                            }
                            state.emit(progress_event, payload);
                        } else {
                            state.emit(
                                progress_event,
                                json!({
                                    "phase": "complete",
                                    "profileId": pid,
                                    "finished": { "failed": failed || unshown_failures },
                                    "message": msg,
                                }),
                            );
                        }
                    }
                }
            }
            return Ok(job);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn normalize_share_record(mut item: Value) -> Value {
    if let Some(obj) = item.as_object_mut() {
        if !obj.contains_key("id") {
            if let Some(sid) = obj.get("share_id").cloned() {
                obj.insert("id".to_string(), sid);
            }
        }
    }
    item
}

fn origin_of_url(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(p) => Some(format!("{}://{host}:{p}", parsed.scheme())),
        None => Some(format!("{}://{host}", parsed.scheme())),
    }
}

fn guess_upload_mime(filename: &str) -> &'static str {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "heic" | "heif" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" => "text/plain",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

fn build_multipart_file_body(filename: &str, content_type: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("----AgentsDock-{}", uuid::Uuid::new_v4().simple());
    let quoted_name = filename.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], "_");
    let header = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{quoted_name}\"; filename*=UTF-8''{}\r\nContent-Type: {content_type}\r\n\r\n",
        pct_encode(filename)
    );
    let footer = format!("\r\n--{boundary}--\r\n");
    let mut body = Vec::with_capacity(header.len() + bytes.len() + footer.len());
    body.extend_from_slice(header.as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(footer.as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[cfg(target_os = "macos")]
fn launchctl_kickstart_local_server(restart: bool) -> Result<bool> {
    use std::process::Command;
    let home = std::env::var("HOME").unwrap_or_default();
    let agents_dir = PathBuf::from(&home).join("Library").join("LaunchAgents");
    let labels = ["com.agentsdock.server", "com.agentsdock.local-server"];
    let uid_out = Command::new("/usr/bin/id").arg("-u").output()?;
    let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
    let domain = format!("gui/{uid}");
    for label in labels {
        let plist = agents_dir.join(format!("{label}.plist"));
        if !plist.exists() {
            continue;
        }
        let target = format!("{domain}/{label}");
        let mut args: Vec<&str> = vec!["kickstart"];
        if restart {
            args.push("-k");
        }
        args.push(&target);
        let ok = Command::new("/bin/launchctl")
            .args(&args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Ok(true);
        }
        let boot_ok = Command::new("/bin/launchctl")
            .args(["bootstrap", &domain])
            .arg(&plist)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if boot_ok {
            let ks_ok = Command::new("/bin/launchctl")
                .args(["kickstart", &target])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if ks_ok {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "macos"))]
fn launchctl_kickstart_local_server(_restart: bool) -> Result<bool> {
    Ok(false)
}

async fn refresh_and_emit_jobs(state: &DesktopHostState, pid: Option<&str>) {
    if let Ok(resp) = state
        .hub_json(pid, Method::GET, "/api/jobs", None, HubAuthMode::Bearer)
        .await
    {
        if let Some(arr) = resp.get("jobs").and_then(|v| v.as_array()) {
            let eff_pid = pid
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            let ident = state.profile_by_id(&eff_pid).and_then(|p| p.server_identity);
            state.set_runtime_jobs(&eff_pid, arr.clone());
            state.emit(
                "server:jobs",
                json!({
                    "profileId": eff_pid,
                    "profileGeneration": state.profile_generation(),
                    "serverIdentity": ident,
                    "jobs": arr,
                }),
            );
        }
    }
}

async fn refresh_codex_picker(state: &DesktopHostState, profile: &crate::state::StoredProfile, gen: u64) {
    // Saving a configuration must still succeed if the endpoint or CLI is offline.
    if state.profile_generation() != gen || !state.endpoint_matches(profile) {
        return;
    }
    let Ok(catalog) = state.hub_json(Some(&profile.id), Method::GET, "/api/runtime/catalog", None, HubAuthMode::Bearer).await else {
        return;
    };
    if state.profile_generation() != gen || !state.endpoint_matches(profile) {
        return;
    }
    state.accept_runtime_catalog(profile, &catalog);
    state.emit("server:runtime", json!({
        "profileId": profile.id, "profileGeneration": gen,
        "serverIdentity": profile.server_identity, "runtimeCatalog": catalog,
    }));
}

fn tokenize_search_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = query.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        if c == '"' {
            chars.next();
            let mut phrase = String::new();
            for ch in chars.by_ref() {
                if ch == '"' {
                    break;
                }
                phrase.push(ch);
            }
            let lower = phrase.trim().to_lowercase();
            if !lower.is_empty() {
                tokens.push(lower);
            }
        } else {
            let mut word = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                word.push(ch);
                chars.next();
            }
            let lower = word.to_lowercase();
            if !lower.is_empty() {
                tokens.push(lower);
            }
        }
    }
    tokens
}

pub async fn dispatch_ipc(state: &Arc<DesktopHostState>, channel: &str, args: &[Value]) -> Result<Value> {
    // load-bearing: route to heap-pinned domain sub-dispatchers so callers (and tokio worker
    // threads with 2 MiB stacks in debug builds) never inline the full 180-arm Future state machine.
    if channel.starts_with("team-hub:") {
        return Box::pin(state.team_hub.dispatch(state, channel, args)).await;
    }
    if channel.starts_with("app:")
        || channel.starts_with("language:")
        || channel.starts_with("native:")
        || channel.starts_with("updates:")
        || channel.starts_with("servers:")
        || channel.starts_with("server-updates:")
        || channel.starts_with("server-setup:")
        || channel.starts_with("hub:")
        || channel.starts_with("remote-servers:")
        || channel == "files:download-to-path"
        || channel == "workspace:download-to-path"
    {
        return Box::pin(dispatch_servers_and_hub(state, channel, args)).await;
    }
    if channel.starts_with("sessions:")
        || channel.starts_with("timeline:")
        || channel.starts_with("diffs:")
        || channel.starts_with("turns:")
        || channel.starts_with("surfaces:")
        || channel.starts_with("folders:")
        || channel.starts_with("provider-commands:")
        || channel.starts_with("pins:")
        || channel.starts_with("preferences:")
        || channel.starts_with("workspace:")
        || channel.starts_with("working-directories:")
        || channel.starts_with("workspace-git:")
        || channel.starts_with("canvas:")
        || channel == "chat:outputs"
        || channel.starts_with("files:")
    {
        return Box::pin(dispatch_sessions_and_workspace(state, channel, args)).await;
    }
    Box::pin(dispatch_providers_and_collab(state, channel, args)).await
}

async fn dispatch_servers_and_hub(state: &Arc<DesktopHostState>, channel: &str, args: &[Value]) -> Result<Value> {
    match channel {
        // ── Bootstrap, Language, Updates & Servers ──────────────────────────────────────────
        "app:bootstrap" => state.bootstrap_window().await,
        "language:get" => Ok(state.language_snapshot()),
        "language:set" => Ok(state.set_language(arg_str(args, 0))),
        "native:retry-storage" => Ok(json!(true)),
        "native:notification:ready" | "native:secure-peer-invite:ready" => Ok(json!(true)),
        "native:log" => Ok(Value::Null),

        "updates:status" => Ok(state.updater.status_json()),
        "updates:check" => {
            // load-bearing: never forward renderer-supplied args as feed URL (SSRF prevention).
            let status = state.updater.check(None).await;
            state.emit("app:update", status.clone());
            Ok(status)
        }
        "updates:cancel" => {
            let status = state.updater.cancel();
            state.emit("app:update", status.clone());
            Ok(status)
        }
        "updates:set-track" => {
            let track = arg_opt_str(args, 0).unwrap_or("beta");
            let status = state.updater.set_track(track)?;
            state.emit("app:update", status.clone());
            Ok(status)
        }
        "updates:install" => Ok(json!(state.updater.install()?)),
        "updates:retry-servers" => {
            let pid_opt = arg_opt_str(args, 0);
            let target_profile = match pid_opt {
                Some(id) => state
                    .profile_by_id(id)
                    .ok_or_else(|| anyhow!("Unknown server profile: {id}"))?,
                None => state.active_profile()?,
            };
            let track = state.updater.track();
            let target = resolve_server_update_target(state, Some(&target_profile.id)).await;
            let mut check_body = serde_json::Map::new();
            check_body.insert("track".to_string(), Value::String(track.clone()));
            if let Some((ref ident, ref inst)) = target {
                check_body.insert("expected_server_identity".to_string(), Value::String(ident.clone()));
                check_body.insert("expected_server_instance_id".to_string(), Value::String(inst.clone()));
            }
            let check_res = state
                .hub_json_with_timeout(
                    Some(&target_profile.id),
                    Method::POST,
                    "/api/admin/update/check",
                    Some(Value::Object(check_body)),
                    HubAuthMode::NativeAdmin,
                    SERVER_UPDATE_TIMEOUT,
                )
                .await;
            let final_res = match check_res {
                Ok(checked) => {
                    let update_avail = checked
                        .get("update_available")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let target_ver = checked
                        .get("target_version")
                        .or_else(|| checked.get("available_version"))
                        .or_else(|| checked.get("latest_version"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    if update_avail {
                        if let Some(ver) = target_ver {
                            let mut start_body = serde_json::Map::new();
                            start_body.insert("version".to_string(), Value::String(ver));
                            start_body.insert("track".to_string(), Value::String(track.clone()));
                            if let Some((ref ident, ref inst)) = target {
                                start_body.insert("expected_server_identity".to_string(), Value::String(ident.clone()));
                                start_body.insert("expected_server_instance_id".to_string(), Value::String(inst.clone()));
                            }
                            state
                                .hub_json_with_timeout(
                                    Some(&target_profile.id),
                                    Method::POST,
                                    "/api/admin/update/start",
                                    Some(Value::Object(start_body)),
                                    HubAuthMode::NativeAdmin,
                                    SERVER_UPDATE_TIMEOUT,
                                )
                                .await
                                .or(Ok(checked))
                        } else {
                            Ok(checked)
                        }
                    } else {
                        Ok(checked)
                    }
                }
                Err(err) => Err(err),
            };
            match final_res {
                Ok(v) => {
                    let normalized = normalize_server_update_status(v);
                    let raw_phase = normalized.get("phase").and_then(|x| x.as_str()).unwrap_or("checking");
                    let mapped_phase = match raw_phase {
                        "current" | "complete" => "current",
                        "pending" | "starting" | "checking" | "downloading" | "verifying" | "installing" | "restarting" => "updating",
                        "failed" | "error" => "failed",
                        other => other,
                    };
                    let target_ver = normalized
                        .get("target_version")
                        .or_else(|| normalized.get("available_version"))
                        .or_else(|| normalized.get("latest_version"))
                        .or_else(|| normalized.get("current_version"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("");
                    let msg = normalized
                        .get("message")
                        .and_then(|x| x.as_str())
                        .unwrap_or(if mapped_phase == "current" {
                            "Server is up to date."
                        } else {
                            "Retrying the paired server update…"
                        });
                    let record = json!({
                        "profileId": target_profile.id,
                        "name": target_profile.name,
                        "serverIdentity": target_profile.server_identity,
                        "targetVersion": target_ver,
                        "phase": mapped_phase,
                        "message": msg,
                        "operationId": normalized.get("operation_id").cloned().unwrap_or(Value::Null),
                        "scheduleId": normalized.get("schedule_id").cloned().unwrap_or(Value::Null),
                        "paused": false,
                    });
                    state.updater.upsert_server_update(record, None);
                }
                Err(err) => {
                    let err_str = err.to_string();
                    let record = json!({
                        "profileId": target_profile.id,
                        "name": target_profile.name,
                        "serverIdentity": target_profile.server_identity,
                        "targetVersion": "",
                        "phase": "failed",
                        "message": err_str,
                        "paused": false,
                    });
                    state.updater.upsert_server_update(record, Some(err_str));
                }
            }
            let status = state.updater.status_json();
            state.emit("app:update", status.clone());
            Ok(status)
        }

        "servers:list" => Ok(Value::Array(state.public_profiles())),
        "servers:get-active" => {
            let p = state.active_profile()?;
            Ok(state.public_profile(&p))
        }
        "servers:update" => {
            let patch = arg_val(args, 1);
            let pid_opt = arg_opt_str(args, 0);
            let res = state.upsert_profile(pid_opt, &patch, false)?;
            let tok_val = patch.get("accessToken").and_then(|v| v.as_str()).map(str::trim);
            let tok_changed = match patch.get("accessToken") {
                Some(Value::String(s)) => s.trim() != "__KEEP__",
                Some(_) => true,
                None => false,
            };
            if let (Some(pid), Some(new_tok)) = (pid_opt, tok_val.filter(|s| !s.is_empty() && *s != "__KEEP__")) {
                if let (Some(updated_prof), Some(hub)) = (state.profile_by_id(pid), state.hub_profile()) {
                    if normalize_url(&updated_prof.server_url) == normalize_url(&hub.server_url) {
                        state.copy_hub_token_to_remotes(&hub.server_url, new_tok);
                    }
                }
            }
            let conn_changed = patch.get("serverUrl").is_some()
                || tok_changed
                || patch.get("resetServerIdentity").and_then(|v| v.as_bool()) == Some(true);
            if conn_changed && pid_opt == Some(state.active_profile_id().as_str()) {
                let _ = state.bootstrap_active().await;
                state.spawn_hub_event_stream();
            }
            Ok(res)
        }
        "servers:update-and-switch" => {
            let _ = state.upsert_profile(arg_opt_str(args, 0), &arg_val(args, 1), true)?;
            state.bootstrap_active().await
        }
        "servers:remove" => Ok(json!(state.remove_profile(arg_str(args, 0))?)),
        "servers:reorder" => {
            let ids: Vec<String> = args
                .first()
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let reordered = state.reorder_profiles(&ids);
            if let Some(hub) = state.hub_profile() {
                let prefix = format!("{}/api/remote/", normalize_url(&hub.server_url));
                let remote_ids: Vec<String> = state
                    .all_profiles()
                    .into_iter()
                    .filter_map(|p| {
                        normalize_url(&p.server_url)
                            .strip_prefix(&prefix)
                            .map(|rest| rest.trim_matches('/').to_string())
                            .filter(|id| !id.is_empty())
                    })
                    .collect();
                if !remote_ids.is_empty() {
                    let _ = state
                        .hub_json(
                            Some(&hub.id),
                            Method::PUT,
                            "/api/admin/remote-servers/order",
                            Some(json!({ "ids": remote_ids })),
                            HubAuthMode::NativeAdmin,
                        )
                        .await;
                }
            }
            Ok(Value::Array(reordered))
        }
        "servers:switch" => {
            let _ = state.switch_profile(arg_str(args, 0))?;
            state.bootstrap_profile(!arg_bool(args, 1)).await
        }
        "servers:refresh" => state.bootstrap_active_with_options(true).await,
        "servers:restart-status" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, "/api/admin/restart", None, HubAuthMode::NativeAdmin).await
        }
        "servers:restart" => {
            let pid = scope_profile_id(args, 0);
            let target_prof = match pid {
                Some(id) => state
                    .profile_by_id(id)
                    .ok_or_else(|| anyhow!("Unknown profile {id}"))?,
                None => state.active_profile()?,
            };
            let mut cached_health = state.get_runtime_health(&target_prof.id);
            if cached_health.is_none() {
                cached_health = state
                    .hub_json(Some(&target_prof.id), Method::GET, "/api/health", None, HubAuthMode::Bearer)
                    .await
                    .ok();
            }
            let expected_identity = target_prof
                .server_identity
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    cached_health
                        .as_ref()
                        .and_then(|h| h.get("server_identity"))
                        .and_then(|v| v.as_str())
                        .map(String::from)
                })
                .unwrap_or_default();
            let expected_instance_id = arg_opt_str(args, 1)
                .map(|s| s.trim().to_string())
                .or_else(|| {
                    cached_health
                        .as_ref()
                        .and_then(|h| h.get("server_instance_id"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                })
                .unwrap_or_default();

            let mut body_map = serde_json::Map::new();
            body_map.insert("request_id".to_string(), Value::String(uuid::Uuid::new_v4().to_string()));
            body_map.insert("expected_server_identity".to_string(), Value::String(expected_identity));
            body_map.insert("expected_server_instance_id".to_string(), Value::String(expected_instance_id.clone()));
            body_map.insert("confirmed".to_string(), Value::Bool(true));

            let mut has_schedule_id = false;
            if let Some(arg2) = args.get(2).filter(|v| !v.is_null()) {
                let Some(force_obj) = arg2.as_object() else {
                    return Err(anyhow!("Force restart confirmation must be an object."));
                };
                let f = force_obj.get("force").and_then(|v| v.as_bool()) == Some(true);
                let fc = force_obj.get("forceConfirmed").and_then(|v| v.as_bool()) == Some(true);
                if !f || !fc {
                    return Err(anyhow!("Force restart requires explicit confirmation."));
                }
                body_map.insert("force".to_string(), Value::Bool(true));
                body_map.insert("force_confirmed".to_string(), Value::Bool(true));
                if let Some(rev) = force_obj
                    .get("expectedBlockerRevision")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    body_map.insert("expected_blocker_revision".to_string(), Value::String(rev.to_string()));
                }
                if let Some(sched) = force_obj
                    .get("expectedUpdateScheduleId")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    has_schedule_id = true;
                    body_map.insert("expected_update_schedule_id".to_string(), Value::String(sched.to_string()));
                }
            }

            let post_res = state
                .hub_json_with_options(
                    Some(&target_prof.id),
                    Method::POST,
                    "/api/admin/restart",
                    Some(Value::Object(body_map)),
                    HubAuthMode::NativeAdmin,
                    None,
                    Some(Duration::from_secs(30)),
                )
                .await;
            match post_res {
                Ok((status, parsed)) => {
                    if !(200..300).contains(&status) {
                        return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
                    }
                    let phase = parsed.get("phase").and_then(|v| v.as_str()).unwrap_or("");
                    if phase == "idle" || phase == "failed" {
                        let msg = parsed
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("AgentsServer did not accept the restart request.");
                        return Err(anyhow!("{msg}"));
                    }
                }
                Err(err) => {
                    if has_schedule_id {
                        return Err(err);
                    }
                    // Ambiguous transport drop may occur if the server closed its listener while restarting.
                }
            }

            // Briefly poll `/api/health` (bounded) for a new `server_instance_id`.
            for _ in 0..20 {
                if let Ok(h) = state
                    .hub_json_with_timeout(
                        Some(&target_prof.id),
                        Method::GET,
                        "/api/health",
                        None,
                        HubAuthMode::Bearer,
                        Duration::from_secs(3),
                    )
                    .await
                {
                    if h.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                        let next_inst = h
                            .get("server_instance_id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .unwrap_or("");
                        if expected_instance_id.is_empty()
                            || (!next_inst.is_empty() && next_inst != expected_instance_id)
                        {
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            state.bootstrap_active().await
        }
        "servers:update-cli" => {
            let pid = arg_opt_str(args, 0).ok_or_else(|| anyhow!("profileId is required"))?;
            let backend = arg_opt_str(args, 1).ok_or_else(|| anyhow!("backend is required"))?;
            state
                .hub_json_with_timeout(
                    Some(pid),
                    Method::POST,
                    &format!("/api/admin/runtimes/{}/update", pct_encode(backend)),
                    Some(json!({})),
                    HubAuthMode::NativeAdmin,
                    CLI_UPDATE_TIMEOUT,
                )
                .await
        }

        "server-updates:status" => {
            let target = resolve_server_update_target(state, None).await;
            let q = match target {
                Some((ident, inst)) => build_query(&[
                    ("expected_server_identity", Some(ident)),
                    ("expected_server_instance_id", Some(inst)),
                ]),
                None => String::new(),
            };
            let v = state
                .hub_json_with_timeout(
                    None,
                    Method::GET,
                    &format!("/api/admin/update{q}"),
                    None,
                    HubAuthMode::NativeAdmin,
                    SERVER_UPDATE_TIMEOUT,
                )
                .await?;
            Ok(normalize_server_update_status(v))
        }
        "server-updates:check" => {
            let mut body = serde_json::Map::new();
            body.insert("track".to_string(), arg_val(args, 0));
            if let Some((ident, inst)) = resolve_server_update_target(state, None).await {
                body.insert("expected_server_identity".to_string(), Value::String(ident));
                body.insert("expected_server_instance_id".to_string(), Value::String(inst));
            }
            let v = state
                .hub_json_with_timeout(
                    None,
                    Method::POST,
                    "/api/admin/update/check",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                    SERVER_UPDATE_TIMEOUT,
                )
                .await?;
            Ok(normalize_server_update_status(v))
        }
        "server-updates:start" => {
            let mut body = serde_json::Map::new();
            body.insert("version".to_string(), arg_val(args, 0));
            body.insert("track".to_string(), arg_val(args, 1));
            if arg_bool(args, 2) {
                body.insert("when_idle".to_string(), Value::Bool(true));
            }
            if let Some((ident, inst)) = resolve_server_update_target(state, None).await {
                body.insert("expected_server_identity".to_string(), Value::String(ident));
                body.insert("expected_server_instance_id".to_string(), Value::String(inst));
            }
            let v = state
                .hub_json_with_timeout(
                    None,
                    Method::POST,
                    "/api/admin/update/start",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                    SERVER_UPDATE_TIMEOUT,
                )
                .await?;
            Ok(normalize_server_update_status(v))
        }
        "server-updates:cancel" => {
            let mut body = serde_json::Map::new();
            body.insert("schedule_id".to_string(), arg_val(args, 0));
            if let Some((ident, inst)) = resolve_server_update_target(state, None).await {
                body.insert("expected_server_identity".to_string(), Value::String(ident));
                body.insert("expected_server_instance_id".to_string(), Value::String(inst));
            }
            let v = state
                .hub_json_with_timeout(
                    None,
                    Method::POST,
                    "/api/admin/update/cancel",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                    SERVER_UPDATE_TIMEOUT,
                )
                .await?;
            Ok(normalize_server_update_status(v))
        }
        "server-setup:capabilities" => Ok(json!({ "available": false, "local": false, "ssh": false, "reason": "Use local Hub service manager" })),
        "server-setup:diagnostics" => Ok(json!({
            "logPath": state.user_data_dir.join("webview.log").to_string_lossy(),
            "state": "idle",
            "tail": [],
        })),
        "server-setup:run" => {
            if state.mirror_hub_url().is_some() {
                return Err(anyhow!(
                    "This Mac is mirroring another Mac and does not install a server of its own."
                ));
            }
            let health = state
                .hub_json(None, Method::GET, "/api/health", None, HubAuthMode::Bearer)
                .await?;
            let p = state.active_profile()?;
            let version = health
                .get("server_version")
                .or_else(|| health.get("version"))
                .and_then(|v| v.as_str())
                .map(String::from);
            Ok(json!({
                "serverUrl": p.server_url,
                "accessToken": "",
                "service": "local",
                "tailscaleIP": Value::Null,
                "serverVersion": version,
            }))
        }
        "server-setup:cancel" | "server-setup:open-log" => Ok(json!(false)),

        // ── Hub & Remote Servers ────────────────────────────────────────────────────────────
        "hub:pairing-url" => {
            let url = state
                .mirror_hub_url()
                .or_else(|| {
                    state
                        .hub_profile()
                        .map(|p| p.server_url.trim().to_string())
                        .filter(|s| !s.is_empty())
                });
            Ok(url.map(Value::String).unwrap_or(Value::Null))
        }
        "hub:local-token-files" => Ok(json!(state.hub_local_token_files())),
        "hub:adopt-local-token" => {
            let Some(hub) = state.hub_profile() else {
                return Ok(Value::Bool(false));
            };
            let pasted = args
                .first()
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let candidates: Vec<String> = if let Some(tok) = pasted {
                vec![tok.to_string()]
            } else if state.mirror_hub_url().is_some() {
                // load-bearing: never read or offer this Mac's local token files to a mirrored Mac's hub.
                Vec::new()
            } else {
                let mut paths: Vec<PathBuf> = state
                    .hub_local_token_files()
                    .into_iter()
                    .map(PathBuf::from)
                    .collect();
                if let Ok(home) = std::env::var("HOME") {
                    let default_env = PathBuf::from(home).join(".config/agents-server/env");
                    if !paths.iter().any(|p| p == &default_env) {
                        paths.push(default_env);
                    }
                }
                let mut seen = std::collections::HashSet::new();
                let mut tokens = Vec::new();
                for path in paths {
                    if let Some(tok) = read_token_file(&path) {
                        if seen.insert(tok.clone()) {
                            tokens.push(tok);
                        }
                    }
                }
                tokens
            };
            for tok in candidates {
                if state.probe_health_with_token(&hub.server_url, &tok).await {
                    if hub.access_token.trim() != tok {
                        let _ = state.upsert_profile(
                            Some(&hub.id),
                            &json!({ "accessToken": tok, "serverSetupComplete": true }),
                            false,
                        );
                        state.copy_hub_token_to_remotes(&hub.server_url, &tok);
                    }
                    if hub.id == state.active_profile_id() {
                        let _ = state.bootstrap_active().await;
                    }
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        "hub:start-local-server" => {
            if state.mirror_hub_url().is_some() {
                return Err(anyhow!(
                    "This Mac is mirroring another Mac; start the hub on that Mac instead."
                ));
            }
            let hub_pid = state.hub_profile_id().ok();
            if let Some(ref pid) = hub_pid {
                if state
                    .hub_json_with_timeout(
                        Some(pid),
                        Method::GET,
                        "/api/health",
                        None,
                        HubAuthMode::Bearer,
                        Duration::from_secs(3),
                    )
                    .await
                    .is_ok()
                {
                    return Ok(Value::Null);
                }
            }
            let _ = launchctl_kickstart_local_server(false)?;
            Ok(Value::Null)
        }
        "hub:restart-local-server" => {
            let force = arg_bool(args, 0);
            let hub_pid = state.hub_profile_id()?;
            let health = state
                .hub_json_with_timeout(
                    Some(&hub_pid),
                    Method::GET,
                    "/api/health",
                    None,
                    HubAuthMode::Bearer,
                    Duration::from_secs(5),
                )
                .await
                .ok();
            let previous_instance_id = health
                .as_ref()
                .and_then(|h| h.get("server_instance_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let supports_hub_restart_api = health
                .as_ref()
                .and_then(|h| h.pointer("/capabilities/remote_servers_v1/update_all_hub_first"))
                .and_then(|v| v.as_bool())
                == Some(true);
            if !force {
                let Some(ref h) = health else {
                    return Ok(json!({ "restarted": false, "running": Value::Null }));
                };
                let running = h
                    .get("active")
                    .or_else(|| h.get("active_sessions"))
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                if running > 0 {
                    return Ok(json!({ "restarted": false, "running": running }));
                }
            }
            if state.mirror_hub_url().is_none() && !supports_hub_restart_api {
                if let Ok(listing) = state
                    .hub_json_with_timeout(
                        Some(&hub_pid),
                        Method::GET,
                        "/api/admin/remote-servers",
                        None,
                        HubAuthMode::NativeAdmin,
                        Duration::from_secs(5),
                    )
                    .await
                {
                    if listing
                        .get("running_job_id")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        return Err(anyhow!(
                            "A remote deployment is running; restart the hub after it finishes."
                        ));
                    }
                }
            }
            if state.mirror_hub_url().is_some() || supports_hub_restart_api {
                let started = state
                    .hub_json(
                        Some(&hub_pid),
                        Method::POST,
                        "/api/admin/remote-servers/hub/restart",
                        Some(json!({})),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                if let Some(job_id) = started
                    .get("job_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let path = format!("/api/admin/remote-servers/deploy/{}", pct_encode(job_id));
                    let started_at = Instant::now();
                    let build_timeout = Duration::from_secs(45 * 60);
                    let mut unanswered_since: Option<Instant> = None;
                    loop {
                        if started_at.elapsed() > build_timeout {
                            return Err(anyhow!("Hub rebuild before restart timed out."));
                        }
                        match state
                            .hub_json_with_status(
                                Some(&hub_pid),
                                Method::GET,
                                &path,
                                None,
                                HubAuthMode::NativeAdmin,
                            )
                            .await
                        {
                            Ok((status, parsed)) if (200..300).contains(&status) => {
                                unanswered_since = None;
                                if let Some(err) = parsed
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    return Err(anyhow!("{err}"));
                                }
                                let restarting = parsed
                                    .get("restarting")
                                    .and_then(|v| v.as_bool())
                                    == Some(true);
                                let done =
                                    parsed.get("done").and_then(|v| v.as_bool()) == Some(true);
                                if restarting || done {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                            // 404 means the hub/worker already restarted and cleared in-memory jobs.
                            Ok((404, _)) => break,
                            Ok((status, parsed)) if matches!(status, 502 | 503 | 504) => {
                                let since = *unanswered_since.get_or_insert_with(Instant::now);
                                if since.elapsed() > HUB_DEPLOY_NO_ANSWER_WINDOW {
                                    return Err(anyhow!(
                                        "Hub did not answer during rebuild ({})",
                                        DesktopHostState::format_hub_error(status, &parsed)
                                    ));
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                            Ok((status, parsed)) => {
                                return Err(anyhow!(
                                    "{}",
                                    DesktopHostState::format_hub_error(status, &parsed)
                                ));
                            }
                            Err(err) => {
                                let since = *unanswered_since.get_or_insert_with(Instant::now);
                                if since.elapsed() > HUB_DEPLOY_NO_ANSWER_WINDOW {
                                    return Err(anyhow!(
                                        "Hub did not answer during rebuild: {err}"
                                    ));
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    }
                }
                if let Some(prev) = previous_instance_id {
                    let deadline = Instant::now() + HUB_DEPLOY_NO_ANSWER_WINDOW;
                    loop {
                        if let Ok(h) = state
                            .hub_json_with_timeout(
                                Some(&hub_pid),
                                Method::GET,
                                "/api/health",
                                None,
                                HubAuthMode::Bearer,
                                Duration::from_secs(5),
                            )
                            .await
                        {
                            let current = h
                                .get("server_instance_id")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            if current.is_some_and(|c| c != prev) {
                                break;
                            }
                        }
                        if Instant::now() > deadline {
                            return Err(anyhow!(
                                "The hub did not come back within 2 minutes of its restart."
                            ));
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            } else {
                let kickstarted = launchctl_kickstart_local_server(true).unwrap_or(false);
                if !kickstarted {
                    let _ = state
                        .hub_json(
                            Some(&hub_pid),
                            Method::POST,
                            "/api/admin/remote-servers/hub/restart",
                            Some(json!({})),
                            HubAuthMode::NativeAdmin,
                        )
                        .await;
                }
            }
            Ok(json!({ "restarted": true, "running": 0 }))
        }
        "hub:copy-token" => {
            let tok = state
                .hub_profile()
                .map(|p| p.access_token.trim().to_string())
                .filter(|s| !s.is_empty());
            let Some(tok) = tok else {
                return Ok(Value::Bool(false));
            };
            #[cfg(target_os = "macos")]
            {
                use std::io::Write;
                use std::process::{Command, Stdio};
                if let Ok(mut child) = Command::new("pbcopy")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(tok.as_bytes());
                    }
                    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                    return Ok(Value::Bool(ok));
                }
            }
            Ok(Value::Bool(false))
        }
        "hub:check-mirror" => {
            let checked = state.check_mirror_hub(&arg_val(args, 0)).await?;
            Ok(json!({
                "hubUrl": checked.hub_url,
                "serverIdentity": checked.server_identity,
                "sshHost": checked.ssh_host,
            }))
        }
        "hub:start-mirror" => {
            let res = state.start_mirror(&arg_val(args, 0)).await?;
            if !arg_bool(args, 1) {
                let _ = state.bootstrap_active().await;
            }
            Ok(res)
        }
        "hub:stop-mirror" => {
            let res = state.stop_mirror()?;
            if !arg_bool(args, 0) {
                let _ = state.bootstrap_active().await;
            }
            Ok(res)
        }
        "files:download-to-path" => {
            let sid = arg_str(args, 0);
            let file_obj = arg_val(args, 1);
            let dest = arg_opt_str(args, 2);
            let saved = state.download_session_file_to_path(sid, &file_obj, dest).await?;
            Ok(json!(saved))
        }
        "workspace:download-to-path" => {
            let sid = arg_str(args, 0);
            let rel_path = arg_str(args, 1);
            let dest = arg_opt_str(args, 2);
            let saved = state
                .download_session_file_to_path(sid, &json!({ "path": rel_path }), dest)
                .await?;
            Ok(json!(saved))
        }
        "native:zed-workspace-folders" => Ok(json!(state.zed_workspace_folders(&arg_val(args, 0)))),

        "remote-servers:deploy" => {
            let hub_pid = state.hub_profile_id()?;
            let hub = state
                .profile_by_id(&hub_pid)
                .ok_or_else(|| anyhow!("No hub server profile configured"))?;
            let input = arg_val(args, 0);
            let mut body = serde_json::Map::new();
            if let Some(v) = input.get("sshHost").or_else(|| input.get("ssh_host")) {
                body.insert("ssh_host".to_string(), v.clone());
            }
            if let Some(v) = input.get("installDir").or_else(|| input.get("install_dir")) {
                if !v.is_null() {
                    body.insert("install_dir".to_string(), v.clone());
                }
            }
            if let Some(v) = input.get("name") {
                if !v.is_null() {
                    body.insert("name".to_string(), v.clone());
                }
            }
            if let Some(v) = input.get("password") {
                if !v.is_null() {
                    body.insert("password".to_string(), v.clone());
                }
            }
            let started = state
                .hub_json(
                    Some(&hub_pid),
                    Method::POST,
                    "/api/admin/remote-servers/deploy",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let job = if let Some(job_id) = started.get("job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                poll_hub_deploy_job(state, &hub_pid, job_id, "server:setup-progress", None).await?
            } else {
                started
            };
            if let Some(err) = job.get("error").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                return Err(anyhow!("{err}"));
            }
            let cli_failures: Vec<String> = job
                .get("cli_failures")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let profiles = state.reconcile_hub_remotes().await.unwrap_or_else(|_| state.public_profiles());
            let hub_base = normalize_url(&hub.server_url);
            let target_url = job.get("server").and_then(|s| {
                s.get("proxy_path")
                    .and_then(|v| v.as_str())
                    .map(|pp| normalize_url(&format!("{hub_base}{pp}")))
                    .or_else(|| {
                        s.get("id")
                            .and_then(|v| v.as_str())
                            .map(|id| normalize_url(&format!("{hub_base}/api/remote/{id}")))
                    })
            });
            let profile = if let Some(ref tu) = target_url {
                if let Some(found) = profiles.iter().find(|p| {
                    p.get("serverUrl")
                        .and_then(|v| v.as_str())
                        .map(normalize_url)
                        .as_deref()
                        == Some(tu.as_str())
                }) {
                    found.clone()
                } else {
                    let s = job.get("server").cloned().unwrap_or(Value::Null);
                    let rname = s.get("name").and_then(|v| v.as_str()).unwrap_or("Remote Server");
                    let rssh = s.get("ssh_host").and_then(|v| v.as_str());
                    state.upsert_profile(
                        None,
                        &json!({
                            "name": rname,
                            "serverUrl": tu,
                            "accessToken": hub.access_token,
                            "sshHost": rssh,
                            "serverSetupComplete": true,
                        }),
                        false,
                    )?
                }
            } else {
                profiles.last().cloned().unwrap_or(Value::Null)
            };
            Ok(json!({
                "profile": profile,
                "cliFailures": cli_failures,
            }))
        }
        "remote-servers:remove" => {
            let hub_pid = state.hub_profile_id()?;
            let profile_arg = arg_str(args, 0);
            let remote_id = state.extract_hub_remote_id(profile_arg);
            let (status, parsed) = state
                .hub_json_with_status(
                    Some(&hub_pid),
                    Method::DELETE,
                    &format!("/api/admin/remote-servers/{}", pct_encode(&remote_id)),
                    None,
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            if status != 404 && !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            let _ = state.reconcile_hub_remotes().await;
            Ok(Value::Null)
        }
        "remote-servers:set-hidden" => {
            let hub_pid = state.hub_profile_id()?;
            let remote_id = state.extract_hub_remote_id(arg_str(args, 0));
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::PATCH,
                    &format!("/api/admin/remote-servers/{}", pct_encode(&remote_id)),
                    Some(json!({ "hidden": arg_bool(args, 1) })),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let _ = state.reconcile_hub_remotes().await;
            Ok(resp)
        }
        "remote-servers:rename" => {
            let hub_pid = state.hub_profile_id()?;
            let remote_id = state.extract_hub_remote_id(arg_str(args, 0));
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::PATCH,
                    &format!("/api/admin/remote-servers/{}", pct_encode(&remote_id)),
                    Some(json!({ "name": arg_str(args, 1) })),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let _ = state.reconcile_hub_remotes().await;
            Ok(resp)
        }
        "remote-servers:move" => {
            let hub_pid = state.hub_profile_id()?;
            let remote_id = state.extract_hub_remote_id(arg_str(args, 0));
            let input = arg_val(args, 1);
            let mut body = serde_json::Map::new();
            if let Some(v) = input.get("sshHost").or_else(|| input.get("ssh_host")) {
                if !v.is_null() {
                    body.insert("ssh_host".to_string(), v.clone());
                }
            }
            if let Some(v) = input.get("installDir").or_else(|| input.get("install_dir")) {
                if !v.is_null() {
                    body.insert("install_dir".to_string(), v.clone());
                }
            }
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::PATCH,
                    &format!("/api/admin/remote-servers/{}", pct_encode(&remote_id)),
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let Some(job_id) = resp.get("job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                return Ok(json!([]));
            };
            let job = poll_hub_deploy_job(state, &hub_pid, job_id, "server:setup-progress", None).await?;
            let _ = state.reconcile_hub_remotes().await;
            if let Some(err) = job.get("error").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                return Err(anyhow!("{err}"));
            }
            let cli_failures: Vec<String> = job
                .get("cli_failures")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            Ok(json!(cli_failures))
        }
        "remote-servers:redeploy" => {
            let hub_pid = state.hub_profile_id()?;
            let remote_id = state.extract_hub_remote_id(arg_str(args, 0));
            let force = arg_bool(args, 1);
            if !force {
                if let Ok(st) = state
                    .hub_json(
                        Some(&hub_pid),
                        Method::GET,
                        &format!("/api/admin/remote-servers/{}/status", pct_encode(&remote_id)),
                        None,
                        HubAuthMode::NativeAdmin,
                    )
                    .await
                {
                    let running = st
                        .pointer("/health/active")
                        .or_else(|| st.pointer("/health/active_sessions"))
                        .and_then(|v| v.as_array())
                        .map(|a| a.len());
                    let waits = st.get("deploy_waits").and_then(|v| v.as_bool()) == Some(true);
                    if running.is_some_and(|n| n > 0) || waits {
                        return Ok(json!({
                            "redeployed": false,
                            "running": running.unwrap_or(0),
                        }));
                    }
                }
            }
            let started = state
                .hub_json(
                    Some(&hub_pid),
                    Method::POST,
                    &format!("/api/admin/remote-servers/{}/redeploy", pct_encode(&remote_id)),
                    Some(json!({ "force": force })),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let target_pid = arg_str(args, 0);
            let mut cli_failures: Vec<String> = Vec::new();
            if let Some(job_id) = started.get("job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                let job = poll_hub_deploy_job(
                    state,
                    &hub_pid,
                    job_id,
                    "remote-servers:redeploy-progress",
                    (!target_pid.is_empty()).then_some(target_pid),
                )
                .await?;
                if let Some(err) = job.get("error").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                    return Err(anyhow!("{err}"));
                }
                cli_failures = job
                    .get("cli_failures")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                    .unwrap_or_default();
            }
            Ok(json!({
                "redeployed": true,
                "running": 0,
                "cliFailures": cli_failures,
            }))
        }
        "remote-servers:update-all" => {
            let hub_pid = state.hub_profile_id()?;
            let hub_name = state
                .profile_by_id(&hub_pid)
                .map(|p| p.name)
                .unwrap_or_else(|| "Local Server".to_string());
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::POST,
                    "/api/admin/remote-servers/update-all",
                    Some(json!({ "force": arg_bool(args, 0), "hub_first": true })),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            if let Some(running) = resp.get("running").and_then(|v| v.as_array()) {
                let mapped: Vec<Value> = running
                    .iter()
                    .map(|entry| {
                        let name = entry
                            .get("name")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&hub_name);
                        json!({
                            "name": name,
                            "running": entry.get("running").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                return Ok(Value::Array(mapped));
            }
            if let Some(job_id) = resp.get("job_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                state.emit(
                    "remote-servers:update-all-progress",
                    json!({ "profileId": hub_pid, "step": "restart" }),
                );
                let job = poll_hub_deploy_job(state, &hub_pid, job_id, "remote-servers:update-all-progress", None).await?;
                let job_status = job.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(err) = job.get("error").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
                    return Err(anyhow!("{err}"));
                }
                if matches!(job_status, "failed" | "error" | "cancelled" | "canceled") {
                    return Err(anyhow!("Update & redeploy all {job_status}"));
                }
            }
            Ok(json!([]))
        }
        "remote-servers:delegated-hub:get" => {
            let hub_pid = state.hub_profile_id()?;
            let listing = state
                .hub_json(Some(&hub_pid), Method::GET, "/api/admin/remote-servers", None, HubAuthMode::NativeAdmin)
                .await
                .ok();
            let status = listing
                .as_ref()
                .and_then(|l| l.get("delegated_hub"))
                .filter(|v| !v.is_null())
                .cloned();
            let status = match status {
                Some(s) => Some(s),
                None => state
                    .hub_json(Some(&hub_pid), Method::GET, "/api/admin/remote-servers/delegated-hub", None, HubAuthMode::NativeAdmin)
                    .await
                    .ok()
                    .and_then(|v| v.get("delegated_hub").cloned())
                    .filter(|v| !v.is_null()),
            };
            let Some(status) = status else {
                return Ok(Value::Null);
            };
            let mut direct_remote_ids: Vec<String> = Vec::new();
            let mut delegated_remote_ids: Vec<String> = Vec::new();
            if let Some(servers) = listing.as_ref().and_then(|l| l.get("servers")).and_then(|v| v.as_array()) {
                for s in servers {
                    let Some(id) = s.get("id").and_then(|v| v.as_str()).filter(|id| !id.is_empty()) else { continue };
                    let delegated_via = s.get("delegated_via").and_then(|v| v.as_str()).filter(|v| !v.is_empty());
                    let transport = s.get("transport").and_then(|v| v.as_str()).unwrap_or("");
                    if delegated_via.is_some() {
                        delegated_remote_ids.push(id.to_string());
                    } else if transport != "loopback" {
                        direct_remote_ids.push(id.to_string());
                    }
                }
            }
            Ok(json!({
                "status": status,
                "directRemoteIds": direct_remote_ids,
                "delegatedRemoteIds": delegated_remote_ids,
            }))
        }
        "remote-servers:delegated-hub:set" => {
            let hub_pid = state.hub_profile_id()?;
            let remote_id = state.extract_hub_remote_id(arg_str(args, 0));
            let opts = arg_val(args, 1);
            let sync_auth = opts
                .get("syncAuth")
                .or_else(|| opts.get("sync_auth"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mut body = serde_json::Map::new();
            body.insert("remote_id".to_string(), Value::String(remote_id));
            body.insert("sync_auth".to_string(), Value::Bool(sync_auth));
            if let Some(rp) = opts.get("reversePort").or_else(|| opts.get("reverse_port")) {
                if !rp.is_null() {
                    body.insert("reverse_port".to_string(), rp.clone());
                }
            }
            if let Some(pr) = opts.get("proxyRemotes").or_else(|| opts.get("proxy_remotes")) {
                if !pr.is_null() {
                    body.insert("proxy_remotes".to_string(), pr.clone());
                }
            }
            if let Some(rs) = opts.get("registerSelf").or_else(|| opts.get("register_self")) {
                if !rs.is_null() {
                    body.insert("register_self".to_string(), rs.clone());
                }
            }
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::PUT,
                    "/api/admin/remote-servers/delegated-hub",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let _ = state.reconcile_hub_remotes().await;
            Ok(resp)
        }
        "remote-servers:delegated-hub:clear" => {
            let hub_pid = state.hub_profile_id()?;
            let resp = state
                .hub_json(
                    Some(&hub_pid),
                    Method::DELETE,
                    "/api/admin/remote-servers/delegated-hub",
                    None,
                    HubAuthMode::NativeAdmin,
                )
                .await?;
            let _ = state.reconcile_hub_remotes().await;
            Ok(resp.get("delegated_hub").cloned().unwrap_or(resp))
        }
        "remote-servers:delegated-hub:sync-auth" => {
            let hub_pid = state.hub_profile_id()?;
            let mut body = serde_json::Map::new();
            if let Some(raw_id) = arg_opt_str(args, 0) {
                body.insert("remote_id".to_string(), Value::String(state.extract_hub_remote_id(raw_id)));
            }
            body.insert("promote_standalone_hub".to_string(), Value::Bool(true));
            state
                .hub_json(
                    Some(&hub_pid),
                    Method::POST,
                    "/api/admin/remote-servers/delegated-hub/sync-auth",
                    Some(Value::Object(body)),
                    HubAuthMode::NativeAdmin,
                )
                .await
        }
        "remote-servers:cancel" => {
            state.request_hub_deploy_cancel();
            let Ok(hub_pid) = state.hub_profile_id() else {
                return Ok(Value::Null);
            };
            let job_id = arg_opt_str(args, 0)
                .map(String::from)
                .or_else(|| state.active_hub_deploy_job_id());
            let job_id = match job_id {
                Some(id) => Some(id),
                None => state
                    .hub_json(Some(&hub_pid), Method::GET, "/api/admin/remote-servers", None, HubAuthMode::NativeAdmin)
                    .await
                    .ok()
                    .and_then(|v| {
                        v.get("running_job_id")
                            .and_then(|j| j.as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                    }),
            };
            if let Some(jid) = job_id {
                let _ = state
                    .hub_json(
                        Some(&hub_pid),
                        Method::POST,
                        &format!("/api/admin/remote-servers/deploy/{}/cancel", pct_encode(&jid)),
                        Some(json!({})),
                        HubAuthMode::NativeAdmin,
                    )
                    .await;
            }
            Ok(Value::Null)
        }
        "remote-servers:follow-running-job" => {
            let Ok(hub_pid) = state.hub_profile_id() else {
                return Ok(Value::Null);
            };
            let running_job_id = match state
                .hub_json_with_status(
                    Some(&hub_pid),
                    Method::GET,
                    "/api/admin/remote-servers",
                    None,
                    HubAuthMode::NativeAdmin,
                )
                .await
            {
                Ok((status, parsed)) if (200..300).contains(&status) => {
                    let from_list = parsed
                        .get("running_job_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    if from_list.is_some() {
                        from_list
                    } else {
                        state
                            .hub_json(Some(&hub_pid), Method::GET, "/api/admin/remote-servers/jobs", None, HubAuthMode::NativeAdmin)
                            .await
                            .ok()
                            .and_then(|v| {
                                v.get("jobs")
                                    .and_then(|j| j.as_array())
                                    .or_else(|| v.as_array())
                                    .and_then(|arr| {
                                        arr.iter().find_map(|item| {
                                            let done = item.get("done").and_then(|d| d.as_bool()).unwrap_or(false);
                                            if done {
                                                return None;
                                            }
                                            item.get("job_id")
                                                .or_else(|| item.get("id"))
                                                .and_then(|id| id.as_str())
                                                .filter(|s| !s.is_empty())
                                                .map(String::from)
                                        })
                                    })
                            })
                    }
                }
                _ => None,
            };
            let Some(job_id) = running_job_id else {
                return Ok(Value::Null);
            };
            if state.active_hub_deploy_job_id().as_deref() == Some(job_id.as_str()) {
                return Ok(Value::Null);
            }
            let job = poll_hub_deploy_job(state, &hub_pid, &job_id, "remote-servers:running-job-progress", None).await?;
            let failures = job
                .get("error")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            Ok(json!({ "failures": failures }))
        }
        _ => Err(anyhow!("Unsupported IPC channel: {channel}")),
    }
}

async fn create_session_on_server(state: &DesktopHostState, path: &str, input: Value) -> Result<Value> {
    let pid = state.active_profile_id();
    let profile = state.bound_profile(&pid)?;
    let response = state.hub_json(Some(&pid), Method::POST, path, Some(input), HubAuthMode::Bearer).await?;
    let session = response.get("session").cloned().unwrap_or(response);
    if state.endpoint_matches(&profile) {
        state.upsert_session_summary(&pid, &session);
    }
    Ok(session)
}

async fn dispatch_sessions_and_workspace(state: &Arc<DesktopHostState>, channel: &str, args: &[Value]) -> Result<Value> {
    match channel {
        // ── Sessions ────────────────────────────────────────────────────────────────────────
        "sessions:list" => {
            let pid = state.active_profile_id();
            let profile = state.bound_profile(&pid)?;
            state.reconcile_summary_list(&profile, state.profile_generation(), false).await?;
            Ok(Value::Array(state.get_runtime_sessions(&pid)))
        }
        "sessions:list-with-provider-ids" => {
            let resp = state.hub_json(None, Method::GET, "/api/sessions", None, HubAuthMode::Bearer).await?;
            Ok(resp.get("sessions").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:create" => {
            create_session_on_server(state, "/api/sessions", arg_val(args, 0)).await
        }
        "sessions:resume" => {
            let mut input = arg_val(args, 0);
            if let Some(obj) = input.as_object_mut() {
                if !obj.contains_key("provider_session_id") {
                    if let Some(pid) = obj.get("providerId").cloned().filter(|v| !v.is_null()) {
                        obj.insert("provider_session_id".to_string(), pid);
                    }
                }
                let backend = obj.get("backend").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let has_pid = obj
                    .get("provider_session_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty());
                if !obj.contains_key("import_history") {
                    let import_hist = has_pid && backend != "cursor" && backend != "gemini";
                    obj.insert("import_history".to_string(), Value::Bool(import_hist));
                }
            }
            create_session_on_server(state, "/api/sessions", input).await
        }
        "sessions:update" => {
            let sid = arg_str(args, 0);
            let patch = arg_val(args, 1);
            let scope = match args.get(2) {
                Some(v) if !v.is_null() => require_workspace_scope(state, Some(v))?,
                _ => capture_current_scope(state)?,
            };
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::PATCH,
                    &format!("/api/sessions/{}", pct_encode(sid)),
                    Some(patch),
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:interactions" => {
            state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/interactions", pct_encode(arg_str(args, 0))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await
        }
        "sessions:interaction:resolve" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!(
                        "/api/sessions/{}/interactions/{}/resolve",
                        pct_encode(arg_str(args, 0)),
                        pct_encode(arg_str(args, 1))
                    ),
                    Some(json!({ "response": arg_val(args, 2) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("interaction").cloned().unwrap_or(resp))
        }
        "sessions:provider:reload" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/provider/reload", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await
        }
        "sessions:remove" => {
            let sid = arg_str(args, 0);
            let pid = state.active_profile_id();
            let gen = state.profile_generation();
            let profile = state.bound_profile(&pid)?;
            let (status, parsed) = state.request_profile_json(
                &profile, Method::DELETE, &format!("/api/sessions/{}", pct_encode(sid)),
                None, HubAuthMode::Bearer, None, None,
            ).await?;
            if !state.endpoint_matches(&profile) {
                return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR));
            }
            // Treat HTTP 404 as idempotent deletion ONLY when the server explicitly reports
            // the session itself is missing — never when a proxy/route returns `remote_not_found`.
            let deleted = if status == 404 && is_session_not_found_404(&parsed) {
                true
            } else if (200..300).contains(&status) {
                // Python acknowledges a replayed DELETE with {ok:true, deleted:false}.
                parsed.get("deleted").and_then(Value::as_bool) != Some(false)
                    || (status == 200 && parsed.get("ok").and_then(Value::as_bool) == Some(true))
            } else {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            };
            if deleted {
                state.remove_local_session(&pid, sid);
                if state.profile_generation() == gen && state.active_profile_id() == pid {
                    let ident = state.profile_by_id(&pid).and_then(|p| p.server_identity);
                    let snapshot = state.get_runtime_sessions(&pid);
                    state.emit(
                        "server:sessions",
                        json!({
                            "profileId": pid,
                            "profileGeneration": gen,
                            "serverIdentity": ident,
                            "sessions": snapshot,
                        }),
                    );
                }
            }
            Ok(Value::Bool(deleted))
        }
        "sessions:fork" => {
            let sid = arg_str(args, 0);
            create_session_on_server(state, &format!("/api/sessions/{}/fork", pct_encode(sid)), json!({})).await
        }
        "sessions:rewind" => {
            let sid = arg_str(args, 0);
            let to_run_id = arg_val(args, 1);
            let expected_latest_seq = arg_val(args, 2);
            let to_seq = arg_val(args, 3);
            let opts = arg_val(args, 4);
            let path = format!("/api/sessions/{}/rewind", pct_encode(sid));
            let build_body = |latest_seq: Value| {
                let mut map = serde_json::Map::new();
                map.insert("to_run_id".into(), to_run_id.clone());
                map.insert("expected_latest_seq".into(), latest_seq);
                if !to_seq.is_null() {
                    map.insert("to_seq".into(), to_seq.clone());
                }
                if opts.get("restoreCheckpoint").and_then(|v| v.as_bool()) == Some(true) {
                    map.insert("restore_checkpoint".into(), json!(true));
                }
                if let Some(rev) = opts.get("expectedGitRevision").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    map.insert("expected_git_revision".into(), json!(rev));
                }
                map.insert("confirmed".into(), json!(true));
                Value::Object(map)
            };
            let (status, parsed) = state
                .hub_json_with_status(None, Method::POST, &path, Some(build_body(expected_latest_seq)), HubAuthMode::Bearer)
                .await?;
            if status == 409 {
                let detail = parsed.get("detail");
                let code = detail.and_then(|d| d.get("code")).and_then(|c| c.as_str());
                let latest = detail
                    .and_then(|d| d.get("latest_seq").or_else(|| d.get("latest_event_seq")))
                    .and_then(|v| v.as_i64());
                if code == Some("stale_latest_seq") {
                    if let Some(latest_seq) = latest {
                        return state
                            .hub_json(None, Method::POST, &path, Some(build_body(json!(latest_seq))), HubAuthMode::Bearer)
                            .await;
                    }
                }
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            state.invalidate_cached_timeline(&state.active_profile_id(), sid);
            Ok(parsed)
        }
        "sessions:restore-checkpoint" => {
            let sid = arg_str(args, 0);
            let body = json!({
                "run_id": arg_val(args, 1),
                "expected_revision": arg_val(args, 2),
                "confirmed": true,
            });
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/workspace/git/checkpoint/restore", pct_encode(sid)), Some(body), HubAuthMode::NativeAdmin).await
        }
        "sessions:reorder" => {
            let sid = arg_str(args, 0);
            let mut body = serde_json::Map::new();
            body.insert("target_id".to_string(), arg_val(args, 1));
            body.insert("placement".to_string(), arg_val(args, 2));
            if let Some(folder) = arg_opt_str(args, 3) {
                body.insert("target_folder".to_string(), Value::String(folder.to_string()));
            }
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/order", pct_encode(sid)),
                    Some(Value::Object(body)),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("sessions").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:search-history" => {
            let q = build_query(&[
                ("q", arg_opt_str(args, 0).map(String::from)),
                ("limit", arg_u64(args, 1).map(|n| n.to_string())),
            ]);
            let resp = state.hub_json(None, Method::GET, &format!("/api/search{q}"), None, HubAuthMode::Bearer).await?;
            Ok(resp.get("results").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:search-all-profiles" => {
            let raw_query = arg_str(args, 0).trim();
            let limit = arg_u64(args, 1).unwrap_or(100).clamp(1, 200) as usize;
            if raw_query.len() < 2 {
                return Ok(json!([]));
            }
            let tokens = tokenize_search_query(raw_query);
            if tokens.is_empty() {
                return Ok(json!([]));
            }
            let active_id = state.active_profile_id();
            let mut profiles = state.all_profiles();
            profiles.sort_by_key(|p| if p.id == active_id { 0 } else { 1 });

            let mut results: Vec<Value> = Vec::new();
            let search_q = build_query(&[
                ("q", Some(raw_query.to_string())),
                ("limit", Some(limit.to_string())),
            ]);

            for prof in profiles {
                if results.len() >= limit {
                    break;
                }
                let mut sessions = state.get_runtime_sessions(&prof.id);
                if sessions.is_empty() {
                    if let Ok(resp) = state
                        .hub_json_with_timeout(
                            Some(&prof.id),
                            Method::GET,
                            "/api/sessions?summary=true",
                            None,
                            HubAuthMode::Bearer,
                            Duration::from_secs(5),
                        )
                        .await
                    {
                        if let Some(arr) = resp.get("sessions").and_then(|v| v.as_array()) {
                            sessions = arr.clone();
                        }
                    } else if let Ok(cached) = state.local_store.lock().list_sessions(&prof.id) {
                        sessions = cached
                            .into_iter()
                            .filter_map(|s| serde_json::to_value(s).ok())
                            .collect();
                    }
                }
                let mut by_id: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
                let mut matched_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

                for sess in &sessions {
                    let sid = sess.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !sid.is_empty() {
                        by_id.insert(sid.clone(), sess.clone());
                    }
                    let hay = format!(
                        "{} {} {}",
                        sess.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                        sess.get("folder").and_then(|v| v.as_str()).unwrap_or(""),
                        sess.get("cwd").and_then(|v| v.as_str()).unwrap_or("")
                    )
                    .to_lowercase();
                    if tokens.iter().all(|tok| hay.contains(tok)) {
                        matched_ids.insert(sid);
                        results.push(json!({
                            "profileId": prof.id,
                            "profileName": prof.name,
                            "serverIdentity": prof.server_identity,
                            "session": sess,
                            "source": "title",
                        }));
                        if results.len() >= limit {
                            break;
                        }
                    }
                }

                if results.len() >= limit {
                    break;
                }

                let hist_resp = match state
                    .hub_json_with_timeout(
                        Some(&prof.id),
                        Method::GET,
                        &format!("/api/sessions/search{search_q}"),
                        None,
                        HubAuthMode::Bearer,
                        Duration::from_secs(5),
                    )
                    .await
                {
                    Ok(v) => Some(v),
                    Err(_) => state
                        .hub_json_with_timeout(
                            Some(&prof.id),
                            Method::GET,
                            &format!("/api/search{search_q}"),
                            None,
                            HubAuthMode::Bearer,
                            Duration::from_secs(5),
                        )
                        .await
                        .ok(),
                };
                if let Some(hits) = hist_resp.as_ref().and_then(|v| v.get("results")).and_then(|v| v.as_array()) {
                    for hit in hits {
                        let Some(sid) = hit.get("session_id").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        if matched_ids.contains(sid) {
                            continue;
                        }
                        if let Some(sess) = by_id.get(sid) {
                            matched_ids.insert(sid.to_string());
                            results.push(json!({
                                "profileId": prof.id,
                                "profileName": prof.name,
                                "serverIdentity": prof.server_identity,
                                "session": sess,
                                "source": "content",
                                "history": hit,
                            }));
                            if results.len() >= limit {
                                break;
                            }
                        }
                    }
                }
            }
            Ok(Value::Array(results))
        }
        "sessions:read" => {
            let sid = arg_str(args, 0);
            let body = json!({ "last_read_agent_event_seq": arg_val(args, 1) });
            let resp = state.hub_json(None, Method::POST, &format!("/api/sessions/{}/read", pct_encode(sid)), Some(body), HubAuthMode::Bearer).await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:unread" => {
            let sid = arg_str(args, 0);
            let resp = state.hub_json(None, Method::POST, &format!("/api/sessions/{}/unread", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:emergency:acknowledge" => {
            let sid = arg_str(args, 0);
            let body = json!({ "expected_alert_id": arg_val(args, 1) });
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/emergency/acknowledge", pct_encode(sid)),
                    Some(body),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:import-history" => {
            let sid = arg_str(args, 0);
            let _ = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/import-history", pct_encode(sid)),
                    Some(json!({ "force": arg_bool(args, 1) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            let page = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}?limit=120", pct_encode(sid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(normalize_timeline_page(page))
        }
        "sessions:reload-history" => {
            let sid = arg_str(args, 0);
            let mut resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/history/reload", pct_encode(sid)),
                    Some(json!({})),
                    HubAuthMode::Bearer,
                )
                .await?;
            state.invalidate_cached_timeline(&state.active_profile_id(), sid);
            if let Some(obj) = resp.as_object_mut() {
                obj.entry("removed".to_string()).or_insert_with(|| json!([]));
            }
            Ok(resp)
        }
        "sessions:list-local" => {
            let q = build_query(&[
                ("limit", Some("200".to_string())),
                ("include_cursor", Some("true".to_string())),
                ("include_gemini", Some("true".to_string())),
                ("backend", arg_opt_str(args, 0).map(String::from)),
            ]);
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/local-sessions{q}"), None, HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("sessions").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:bulk-import" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    "/api/sessions/bulk-import",
                    Some(json!({ "items": arg_val(args, 0) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("results").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:export" => {
            let sid = arg_str(args, 0);
            let fmt = arg_opt_str(args, 1).unwrap_or("markdown");
            let text = state.hub_text(None, &format!("/api/sessions/{}/export?format={}", pct_encode(sid), pct_encode(fmt)), HubAuthMode::Bearer).await?;
            Ok(json!({ "content": text, "format": fmt }))
        }

        // ── Timeline, Turns & Diffs ─────────────────────────────────────────────────────────
        "timeline:cached" => {
            let sid = arg_str(args, 0);
            let pid = state.active_profile_id();
            Ok(state.get_cached_timeline(&pid, sid).unwrap_or(Value::Null))
        }
        "timeline:open" => {
            let _interactive = state.begin_interactive_op();
            let sid = arg_str(args, 0);
            let pid = state.active_profile_id();
            let gen = state.profile_generation();
            let profile = state.bound_profile(&pid)?;
            let epoch = state.session_epoch(&pid, sid);
            state.set_selected_session(Some(sid.to_string()));
            let use_skeleton = state.profile_supports_skeleton(&pid);
            let skeleton_q = if use_skeleton { "&skeleton=true" } else { "" };
            let tail_path = format!(
                "/api/sessions/{}?limit={TIMELINE_TAIL_LIMIT}&tail=true&visible=true{skeleton_q}",
                pct_encode(sid)
            );
            // Overlap the live session WS handshake with the initial HTTP tail fetch whenever
            // `sessions?summary=true` already gave a positive `latest_event_seq`, cutting cold
            // open `Syncing` latency from RTT(HTTP)+RTT(WS) to max(HTTP, WS) without ever
            // letting a stalled WS upgrade block the HTTP first paint.
            let (known_latest_seq, _) = state.known_session_cursor(&pid, sid);
            let parallel_ws_cursor = known_latest_seq.filter(|&n| n > 0);
            let parallel_ws_handle = parallel_ws_cursor.and_then(|cursor| {
                let ws_req = build_session_ws_req(&profile, sid, cursor, use_skeleton)?;
                Some(tokio::spawn(async move {
                    tokio::time::timeout(
                        crate::state::WS_HANDSHAKE_TIMEOUT,
                        tokio_tungstenite::connect_async(ws_req),
                    )
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .map(|(ws, _)| ws)
                }))
            });
            let snap_res = state
                .hub_json(Some(&pid), Method::GET, &tail_path, None, HubAuthMode::Bearer)
                .await;
            let mut snap = match snap_res {
                Ok(s) => s,
                Err(e) => {
                    if let Some(h) = parallel_ws_handle {
                        h.abort();
                    }
                    return Err(e);
                }
            };
            let latest_seq = normalize_timeline_snapshot(&mut snap, None, true);
            // Never cache or register A's preconnected WS under B if profile switched mid-flight.
            if state.profile_generation() != gen || state.active_profile_id() != pid {
                if let Some(h) = parallel_ws_handle {
                    h.abort();
                }
                return Ok(snap);
            }
            let mut preconnected_ws = if let Some(mut h) = parallel_ws_handle {
                if parallel_ws_cursor.is_some_and(|cursor| latest_seq < cursor) {
                    // History rewound between summary listing and tail open; reconnect at `latest_seq`.
                    h.abort();
                    None
                } else {
                    match tokio::time::timeout(crate::state::PRECONNECT_WS_GRACE, &mut h).await {
                        Ok(Ok(ws)) => ws,
                        _ => {
                            h.abort();
                            None
                        }
                    }
                }
            } else {
                None
            };
            if state.profile_generation() != gen || state.active_profile_id() != pid {
                drop(preconnected_ws.take());
                return Ok(snap);
            }
            let _read = state.session_read_guard(&pid, sid, epoch)?;
            if !state.endpoint_matches(&profile) {
                return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR));
            }
            state.set_cached_timeline(&pid, sid, snap.clone());
            // load-bearing: Electron renderer's `app-store.ts` assumes `timeline:open` activates
            // the live session event stream (needed for `history_rewound` & live turn updates).
            state.subscribe_session_ws_preconnected_scoped(
                pid.clone(),
                gen,
                state.profile_by_id(&pid).and_then(|p| p.server_identity),
                sid.to_string(),
                Some(latest_seq),
                preconnected_ws,
            );
            if use_skeleton {
                // `skeleton=true` omits inline `files` on GET /api/sessions/:id; hydrate asynchronously
                // via ETag-revalidated `/files` just like mobile and Electron `refreshTimelineFiles`.
                state.spawn_background_files_refresh(pid, gen, sid.to_string());
            }
            Ok(snap)
        }
        "timeline:older" | "timeline:historical-older" => {
            let _interactive = state.begin_interactive_op();
            let sid = arg_str(args, 0);
            let before = arg_u64(args, 1);
            let pid = state.active_profile_id();
            let gen = state.profile_generation();
            let epoch = state.session_epoch(&pid, sid);
            // Cap older pages to 240 rows while keeping `visible=true` + `skeleton=true` (never
            // `compact=true`) so native reasoning, tool trace expanders, code diffs, and
            // `turn_checkpoint` revert metadata survive paging and cache reloads.
            const OLDER_EVENT_LIMIT: u64 = 240;
            let limit = arg_u64(args, 2)
                .unwrap_or(120)
                .clamp(1, OLDER_EVENT_LIMIT);
            let q = build_query(&[
                ("before", before.map(|n| n.to_string())),
                ("limit", Some(limit.to_string())),
                ("tail", Some("true".to_string())),
                ("visible", Some("true".to_string())),
                ("skeleton", state.profile_supports_skeleton(&pid).then(|| "true".to_string())),
            ]);
            let page = state
                .hub_json(Some(&pid), Method::GET, &format!("/api/sessions/{}{q}", pct_encode(sid)), None, HubAuthMode::Bearer)
                .await?;
            let normalized = normalize_timeline_page(page);
            if channel == "timeline:older"
                && state.profile_generation() == gen
                && state.active_profile_id() == pid
            {
                if let Some(before_seq) = before {
                    let _read = state.session_read_guard(&pid, sid, epoch)?;
                    state.prepend_cached_timeline(&pid, sid, before_seq, &normalized);
                }
            }
            Ok(normalized)
        }
        "timeline:around" => {
            let _interactive = state.begin_interactive_op();
            let sid = arg_str(args, 0);
            let pid = state.active_profile_id();
            let skeleton_q = if state.profile_supports_skeleton(&pid) { "&skeleton=true" } else { "" };
            let anchor_seq = arg_u64(args, 1).unwrap_or(0);
            let bounded_limit = arg_u64(args, 2).unwrap_or(120).clamp(40, 400);
            let older_limit = bounded_limit / 2;
            let newer_limit = bounded_limit - older_limit;
            let older_path = format!(
                "/api/sessions/{}?before={anchor_seq}&limit={older_limit}&tail=true&visible=true{skeleton_q}",
                pct_encode(sid)
            );
            let newer_path = format!(
                "/api/sessions/{}?after={}&limit={newer_limit}&tail=false&visible=true{skeleton_q}",
                pct_encode(sid),
                anchor_seq.saturating_sub(1)
            );
            let (older_res, newer_res) = tokio::join!(
                state.hub_json(None, Method::GET, &older_path, None, HubAuthMode::Bearer),
                state.hub_json(None, Method::GET, &newer_path, None, HubAuthMode::Bearer),
            );
            let mut older = older_res?;
            let mut newer = newer_res?;
            compact_timeline_events_in_value(&mut older);
            compact_timeline_events_in_value(&mut newer);

            let mut by_seq: BTreeMap<u64, Value> = BTreeMap::new();
            let mut no_seq: Vec<Value> = Vec::new();
            for page in [&older, &newer] {
                if let Some(arr) = page.get("events").and_then(|v| v.as_array()) {
                    for ev in arr {
                        if let Some(seq) = ev.get("seq").and_then(|v| v.as_u64()) {
                            by_seq.insert(seq, ev.clone());
                        } else {
                            no_seq.push(ev.clone());
                        }
                    }
                }
            }
            let mut events: Vec<Value> = by_seq.into_values().collect();
            events.extend(no_seq);
            let first_seq = events.first().and_then(|e| e.get("seq")).cloned().unwrap_or(Value::Null);
            let last_seq = json_events_max_end_seq(&events).map(|s| json!(s));
            let older_has_more = older.as_object().map(derive_has_more).unwrap_or(false);
            let session = newer.get("session").or_else(|| older.get("session")).cloned().unwrap_or(Value::Null);
            let queued_turns = newer
                .get("queued_turns")
                .or_else(|| older.get("queued_turns"))
                .cloned()
                .unwrap_or_else(|| json!([]));
            let next_before = older
                .get("next_before")
                .cloned()
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| first_seq.clone());
            let latest_seq = newer
                .get("latest_seq")
                .or_else(|| older.get("latest_seq"))
                .cloned()
                .filter(|v| !v.is_null())
                .or(last_seq)
                .unwrap_or(Value::Null);
            let total = newer
                .get("event_count")
                .or_else(|| older.get("event_count"))
                .or_else(|| newer.get("total"))
                .or_else(|| older.get("total"))
                .cloned()
                .unwrap_or(Value::Null);
            Ok(json!({
                "session": session,
                "events": events,
                "queued_turns": queued_turns,
                "has_more": older_has_more,
                "hasMoreEvents": older_has_more,
                "before": first_seq,
                "next_before": next_before,
                "total": total,
                "latest_seq": latest_seq,
                "events_omitted_before": older.get("events_omitted_before").cloned().unwrap_or(json!(0)),
                "events_omitted_after": newer.get("events_omitted_after").cloned().unwrap_or(json!(0)),
            }))
        }
        "timeline:trace" => {
            let sid = arg_str(args, 0);
            let run_id = arg_str(args, 1);
            let pid = state.active_profile_id();
            let anchor_seq = arg_u64(args, 2).filter(|&n| n > 0);
            let after_seq = arg_u64(args, 3).unwrap_or(0);
            let limit = arg_u64(args, 4).unwrap_or(160);
            let q = build_query(&[
                ("anchor_seq", anchor_seq.map(|n| n.to_string())),
                ("after_seq", Some(after_seq.to_string())),
                ("limit", Some(limit.to_string())),
                ("skeleton", state.profile_supports_skeleton(&pid).then(|| "true".to_string())),
            ]);
            let mut resp = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/runs/{}/trace{q}", pct_encode(sid), pct_encode(run_id)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            compact_timeline_events_in_value(&mut resp);
            if let Some(obj) = resp.as_object_mut() {
                if !obj.contains_key("next_after") || obj.get("next_after").is_some_and(|v| v.is_null()) {
                    let synthesized = obj
                        .get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| json_events_max_end_seq(a))
                        .map(|s| json!(s))
                        .unwrap_or(Value::Null);
                    obj.insert("next_after".to_string(), synthesized);
                }
            }
            Ok(resp)
        }
        "timeline:index" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/timeline-index", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "timeline:search" => {
            let sid = arg_str(args, 0);
            let q = build_query(&[
                ("q", arg_opt_str(args, 1).map(String::from)),
                ("limit", arg_u64(args, 2).map(|n| n.to_string())),
            ]);
            let resp = state.hub_json(None, Method::GET, &format!("/api/sessions/{}/search{q}", pct_encode(sid)), None, HubAuthMode::Bearer).await?;
            Ok(resp.get("results").cloned().unwrap_or_else(|| json!([])))
        }
        "timeline:blob" => state.fetch_blob_text(arg_str(args, 0)).await,
        "timeline:subscribe" => {
            let sid = arg_str(args, 0).to_string();
            let after = arg_u64(args, 1);
            state.set_selected_session(Some(sid.clone()));
            state.subscribe_session_timeline(sid, after);
            Ok(json!(true))
        }
        "timeline:unsubscribe" => {
            state.park_or_unsubscribe_session_ws(arg_str(args, 0));
            Ok(json!(true))
        }
        "timeline:view-state:get" => {
            let scope_id = scope_profile_id(args, 0).unwrap_or("default");
            let sid = arg_str(args, 1);
            Ok(state.get_view_state(&format!("{scope_id}:{sid}")))
        }
        "timeline:view-state:save" => {
            let scope_id = scope_profile_id(args, 0).unwrap_or("default");
            let st = arg_val(args, 1);
            let sid = st.get("sessionId").and_then(|v| v.as_str()).unwrap_or("");
            if !sid.is_empty() {
                state.set_view_state(&format!("{scope_id}:{sid}"), st);
            }
            Ok(json!(true))
        }
        "diffs:get" => {
            let sid = arg_str(args, 0);
            let run_id = arg_str(args, 1);
            let text = state.hub_text(None, &format!("/api/sessions/{}/diffs/{}", pct_encode(sid), pct_encode(run_id)), HubAuthMode::Bearer).await?;
            Ok(Value::String(text))
        }
        "turns:send" => {
            let mut input = arg_val(args, 0);
            let sid = input
                .get("sessionId")
                .or_else(|| input.get("session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(obj) = input.as_object_mut() {
                for (camel, snake) in [
                    ("fileIds", "file_ids"),
                    ("clientRequestId", "client_request_id"),
                    ("sharedChatRequestId", "shared_chat_request_id"),
                    ("chatReferences", "chat_references"),
                    ("teamReferences", "team_references"),
                    ("skillSelection", "skill_selection"),
                    ("clientCapabilities", "client_capabilities"),
                    ("displayPrompt", "display_prompt"),
                ] {
                    if !obj.contains_key(snake) {
                        if let Some(val) = obj.get(camel).cloned() {
                            if !val.is_null() {
                                obj.insert(snake.to_string(), val);
                            }
                        }
                    }
                }
                if !obj.contains_key("client_capabilities")
                    || obj.get("client_capabilities").is_some_and(|v| v.is_null())
                {
                    obj.insert("client_capabilities".to_string(), json!(["codex_interactive_v1"]));
                }
            }
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/turns", pct_encode(&sid)), Some(input), HubAuthMode::Bearer).await
        }
        "turns:stop" => {
            let sid = arg_str(args, 0);
            let pid = state.active_profile_id();
            let gen = state.profile_generation();
            let profile = state.bound_profile(&pid)?;
            let (status, mut resp) = state.request_profile_json(
                &profile, Method::POST, &format!("/api/sessions/{}/stop", pct_encode(sid)),
                Some(json!({})), HubAuthMode::Bearer, None, None,
            ).await?;
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &resp)));
            }
            if !state.endpoint_matches(&profile) {
                return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR));
            }
            let mut needs_idle_verify = false;
            if let Some(obj) = resp.as_object_mut() {
                if !obj.get("stopped").is_some_and(|v| v.is_boolean()) {
                    let stopped = obj.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                    obj.insert("stopped".to_string(), Value::Bool(stopped));
                }
                let stopped = obj.get("stopped").and_then(|v| v.as_bool()).unwrap_or(false);
                let ok = obj.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                let flagged = ["timed_out", "pending", "deferred", "superseded"]
                    .iter()
                    .any(|k| obj.get(*k).and_then(|v| v.as_bool()) == Some(true));
                let has_message = obj
                    .get("message")
                    .and_then(|v| v.as_str())
                    .is_some_and(|m| !m.trim().is_empty());
                // Older Rust Hubs return bare `{ ok: true, stopped: false }` when the session was
                // already idle; verify against `/api/health` before surfacing a false stop failure.
                if !stopped && ok && !flagged && !has_message {
                    needs_idle_verify = true;
                }
            }
            if needs_idle_verify {
                if let Ok((200..=299, health)) = state.request_profile_json(
                    &profile, Method::GET, "/api/health", None, HubAuthMode::Bearer, None, None,
                ).await {
                    if !state.endpoint_matches(&profile)
                        || (profile.server_identity.is_some()
                            && health.get("server_identity").and_then(Value::as_str) != profile.server_identity.as_deref())
                    {
                        return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR));
                    }
                    let is_active = crate::state::health_contains_active_session(&health, sid);
                    state.set_runtime_health(&pid, health.clone());
                    if state.profile_generation() == gen && state.active_profile_id() == pid {
                        let ident = state.profile_by_id(&pid).and_then(|p| p.server_identity);
                        state.emit(
                            "server:connection",
                            json!({
                                "profileId": pid,
                                "profileGeneration": gen,
                                "serverIdentity": ident,
                                "connected": true,
                                "connectionState": "online",
                                "health": health,
                            }),
                        );
                    }
                    if !is_active {
                        if let Some(obj) = resp.as_object_mut() {
                            obj.insert("stopped".to_string(), Value::Bool(true));
                        }
                    }
                }
            }
            if resp.get("stopped").and_then(|v| v.as_bool()) == Some(true) {
                state.sync_runtime_health_activity(&pid, gen, &[(sid, false, None)], false);
            }
            Ok(resp)
        }

        // ── Surfaces, Folders, Pins, Preferences & Provider Commands ────────────────────────
        "surfaces:list" => {
            let pid = scope_profile_id(args, 0);
            let resp = state.hub_json(pid, Method::GET, "/api/surfaces", None, HubAuthMode::Bearer).await?;
            Ok(resp.get("surfaces").cloned().unwrap_or_else(|| json!([])))
        }
        "surfaces:create" => {
            let pid = scope_profile_id(args, 1);
            let resp = state.hub_json(pid, Method::POST, "/api/surfaces", Some(arg_val(args, 0)), HubAuthMode::Bearer).await?;
            Ok(resp.get("surface").cloned().unwrap_or(resp))
        }
        "surfaces:update" => {
            let pid = scope_profile_id(args, 2);
            let resp = state.hub_json(pid, Method::PATCH, &format!("/api/surfaces/{}", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await?;
            Ok(resp.get("surface").cloned().unwrap_or(resp))
        }
        "surfaces:remove" => {
            let surface_id = arg_str(args, 0);
            let pid = scope_profile_id(args, 1);
            let _ = state
                .hub_json(pid, Method::DELETE, &format!("/api/surfaces/{}", pct_encode(surface_id)), None, HubAuthMode::Bearer)
                .await?;
            let eff_pid = pid.map(String::from).unwrap_or_else(|| state.active_profile_id());
            state.disconnect_terminal(&eff_pid, surface_id);
            state.browser_proxy.dispose_surface(surface_id);
            Ok(Value::Null)
        }
        "surfaces:browser:prepare" => {
            let surface_id = arg_str(args, 0);
            let profile = match scope_profile_id(args, 1) {
                Some(pid) => state.profile_by_id(pid).ok_or_else(|| anyhow!("Unknown profile {pid}"))?,
                None => state.active_profile()?,
            };
            let all_hosts = state.server_supports_browser_tunnel_hosts(&profile.id);
            let (quic_addr, cert_fingerprint_sha256) = state.profile_quic_target(&profile.id);
            let target = crate::browser_proxy::BrowserProxyTarget {
                profile_id: profile.id,
                hub_base_url: profile.server_url,
                access_token: profile.access_token,
                surface_id: surface_id.to_string(),
                all_hosts,
                quic_addr,
                cert_fingerprint_sha256,
            };
            let prepared = state.browser_proxy.prepare_surface(surface_id, target).await?;
            Ok(serde_json::to_value(prepared)?)
        }
        "surfaces:browser:resolve-origin" => {
            let surface_id = arg_str(args, 0);
            let remote_host = arg_str(args, 1);
            let remote_port = arg_val(args, 2).as_u64().unwrap_or(0) as u16;
            let local_port = state
                .browser_proxy
                .resolve_origin_port(surface_id, remote_host, remote_port)
                .await?;
            Ok(json!({
                "localPort": local_port,
                "origin": format!("http://127.0.0.1:{local_port}"),
            }))
        }

        "folders:set-order" => {
            let pid = scope_profile_id(args, 0);
            let eff_pid = pid.map(String::from).unwrap_or_else(|| state.active_profile_id());
            let gen = state.profile_generation();
            let ident = state.profile_by_id(&eff_pid).and_then(|p| p.server_identity);
            let (old_order, old_shared) = state.get_runtime_folder_order(&eff_pid);
            let order_val = arg_val(args, 1);
            match state
                .hub_json(pid, Method::PUT, "/api/folders/order", Some(json!({ "order": order_val })), HubAuthMode::Bearer)
                .await
            {
                Ok(resp) => {
                    let saved_order: Vec<String> = resp
                        .get("order")
                        .and_then(|v| v.as_array())
                        .or_else(|| order_val.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    state.set_runtime_folder_order(&eff_pid, saved_order.clone(), true);
                    state.emit(
                        "server:folder-order",
                        json!({
                            "profileId": eff_pid,
                            "profileGeneration": gen,
                            "serverIdentity": ident,
                            "folderOrder": saved_order,
                            "sharedFolderOrder": true,
                        }),
                    );
                    Ok(Value::Null)
                }
                Err(err) => {
                    state.emit(
                        "server:folder-order",
                        json!({
                            "profileId": eff_pid,
                            "profileGeneration": gen,
                            "serverIdentity": ident,
                            "folderOrder": old_order,
                            "sharedFolderOrder": old_shared,
                        }),
                    );
                    Err(err)
                }
            }
        }
        "provider-commands:list" => {
            let sid = arg_str(args, 0);
            let refresh = arg_bool(args, 1);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/provider-commands?refresh={refresh}", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "pins:list" => {
            let pid = scope_profile_id(args, 0);
            let resp = state
                .hub_json_revalidated(pid, &format!("/api/sessions/{}/pins", pct_encode(arg_str(args, 1))), HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("pins").cloned().unwrap_or_else(|| json!([])))
        }
        "pins:put" => {
            let pid = scope_profile_id(args, 0);
            let item = arg_val(args, 1);
            let sid = item.get("sessionId").or_else(|| item.get("session_id")).and_then(|v| v.as_str()).unwrap_or("");
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let list_path = format!("/api/sessions/{}/pins", pct_encode(sid));
            let put_path = format!("/api/sessions/{}/pins/{}", pct_encode(sid), pct_encode(id));
            let current = state
                .hub_json(pid, Method::GET, &list_path, None, HubAuthMode::Bearer)
                .await?;
            let mut rev = current.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
            for attempt in 0..2 {
                let if_match = format!("\"{rev}\"");
                let (status, parsed) = state
                    .hub_json_with_options(
                        pid,
                        Method::PUT,
                        &put_path,
                        Some(item.clone()),
                        HubAuthMode::Bearer,
                        Some(&[("If-Match", &if_match)]),
                        None,
                    )
                    .await?;
                if status == 409 && attempt == 0 {
                    if let Some(next_rev) = parsed
                        .pointer("/detail/revision")
                        .or_else(|| parsed.get("revision"))
                        .and_then(|v| v.as_u64())
                    {
                        rev = next_rev;
                        continue;
                    }
                }
                if !(200..300).contains(&status) {
                    return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
                }
                return Ok(parsed.get("pins").cloned().unwrap_or_else(|| json!([])));
            }
            Err(anyhow!("Pinned item update conflicted on revision"))
        }
        "pins:remove" => {
            let pid = scope_profile_id(args, 0);
            let sid = arg_str(args, 1);
            let item_id = arg_str(args, 2);
            let list_path = format!("/api/sessions/{}/pins", pct_encode(sid));
            let del_path = format!("/api/sessions/{}/pins/{}", pct_encode(sid), pct_encode(item_id));
            let current = state
                .hub_json(pid, Method::GET, &list_path, None, HubAuthMode::Bearer)
                .await?;
            let mut rev = current.get("revision").and_then(|v| v.as_u64()).unwrap_or(0);
            for attempt in 0..2 {
                let if_match = format!("\"{rev}\"");
                let (status, parsed) = state
                    .hub_json_with_options(
                        pid,
                        Method::DELETE,
                        &del_path,
                        None,
                        HubAuthMode::Bearer,
                        Some(&[("If-Match", &if_match)]),
                        None,
                    )
                    .await?;
                if status == 409 && attempt == 0 {
                    if let Some(next_rev) = parsed
                        .pointer("/detail/revision")
                        .or_else(|| parsed.get("revision"))
                        .and_then(|v| v.as_u64())
                    {
                        rev = next_rev;
                        continue;
                    }
                }
                if !(200..300).contains(&status) {
                    return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
                }
                return Ok(parsed.get("pins").cloned().unwrap_or_else(|| json!([])));
            }
            Err(anyhow!("Pinned item removal conflicted on revision"))
        }
        "preferences:get" => {
            let pid = state.active_profile_id();
            Ok(state.get_scoped_preference(&pid, arg_str(args, 0), arg_val(args, 1)))
        }
        "preferences:set" => {
            let pid = state.active_profile_id();
            state.set_scoped_preference(&pid, arg_str(args, 0), arg_val(args, 1));
            Ok(json!(true))
        }
        "preferences:get-scoped" => {
            let pid = scope_profile_id(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            Ok(state.get_scoped_preference(&pid, arg_str(args, 1), arg_val(args, 2)))
        }
        "preferences:set-scoped" => {
            let pid = scope_profile_id(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            state.set_scoped_preference(&pid, arg_str(args, 1), arg_val(args, 2));
            Ok(json!(true))
        }
        "preferences:handover-template:get" => {
            let (status, mut parsed) = state
                .hub_json_with_status(None, Method::GET, "/api/preferences/handover-template", None, HubAuthMode::Bearer)
                .await?;
            if matches!(status, 404 | 405 | 501) {
                return Ok(json!({
                    "template": Value::Null,
                    "default_template": "",
                    "placeholders": ["{{chat}}", "{{session_id}}"],
                    "updated_at": Value::Null,
                    "supported": false,
                }));
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            if let Some(obj) = parsed.as_object_mut() {
                obj.insert("supported".to_string(), Value::Bool(true));
            }
            Ok(parsed)
        }
        "preferences:handover-template:set" => {
            let mut resp = state
                .hub_json(
                    None,
                    Method::PUT,
                    "/api/preferences/handover-template",
                    Some(json!({ "template": arg_val(args, 0) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("supported".to_string(), Value::Bool(true));
            }
            Ok(resp)
        }

        // ── Workspace & Native Rust gix Git ─────────────────────────────────────────────────
        "workspace:info" => {
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:entries" => {
            let q = build_query(&[
                ("path", arg_opt_str(args, 1).map(String::from)),
                ("offset", arg_u64(args, 2).map(|n| n.to_string())),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/entries{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:search" => {
            let q = build_query(&[
                ("q", arg_opt_str(args, 1).map(String::from)),
                ("limit", arg_u64(args, 2).map(|n| n.to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/search{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:read" => {
            let q = build_query(&[("path", arg_opt_str(args, 1).map(String::from))]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/file{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:read-absolute" => {
            let q = build_query(&[("path", arg_opt_str(args, 1).map(String::from))]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/absolute-file{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:write" => {
            let body = json!({
                "path": arg_str(args, 1),
                "content": arg_str(args, 2),
                "expected_revision": arg_val(args, 3),
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/file", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:overwrite" => {
            let sid = arg_str(args, 0);
            let path = arg_str(args, 1);
            let content = arg_str(args, 2);
            let q = build_query(&[("path", Some(path.to_string()))]);
            let disk = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/file{q}", pct_encode(sid)), None, HubAuthMode::Bearer)
                .await?;
            let revision = disk.get("revision").cloned().unwrap_or(Value::Null);
            let body = json!({
                "path": path,
                "content": content,
                "expected_revision": revision,
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/file", pct_encode(sid)), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:write-absolute" => {
            let body = json!({
                "path": arg_str(args, 1),
                "content": arg_str(args, 2),
                "expected_revision": arg_val(args, 3),
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/absolute-file", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:overwrite-absolute" => {
            let sid = arg_str(args, 0);
            let path = arg_str(args, 1);
            let content = arg_str(args, 2);
            let q = build_query(&[("path", Some(path.to_string()))]);
            let disk = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}/workspace/absolute-file{q}", pct_encode(sid)), None, HubAuthMode::Bearer)
                .await?;
            let revision = disk.get("revision").cloned().unwrap_or(Value::Null);
            let body = json!({
                "path": path,
                "content": content,
                "expected_revision": revision,
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/absolute-file", pct_encode(sid)), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:create" => {
            let body = json!({ "path": arg_str(args, 1), "kind": arg_str(args, 2) });
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/workspace/entry", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:rename" => {
            let body = json!({ "path": arg_str(args, 1), "new_name": arg_str(args, 2), "expected_revision": arg_val(args, 3) });
            state.hub_json(None, Method::PATCH, &format!("/api/sessions/{}/workspace/entry", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:remove" => {
            let q = build_query(&[
                ("path", arg_opt_str(args, 1).map(String::from)),
                ("expected_revision", arg_opt_str(args, 2).map(String::from)),
                ("recursive", Some(arg_bool(args, 3).to_string())),
            ]);
            state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/workspace/entry{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "workspace:preview-available" => {
            let (pid, sid, path) = if args.first().is_some_and(|v| v.is_object()) || args.len() >= 3 {
                (scope_profile_id(args, 0), arg_str(args, 1), arg_str(args, 2))
            } else {
                (None, arg_str(args, 0), arg_str(args, 1))
            };
            let q = build_query(&[("path", Some(path.to_string()))]);
            let status = state
                .hub_head_status(
                    pid,
                    &format!("/api/sessions/{}/workspace/preview{q}", pct_encode(sid)),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(Value::Bool((200..300).contains(&status)))
        }
        "working-directories:complete" => {
            let q = build_query(&[
                ("path", arg_opt_str(args, 0).map(String::from)),
                ("limit", arg_u64(args, 1).map(|n| n.to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/working-directories/complete{q}"), None, HubAuthMode::Bearer).await
        }

        "workspace-git:status" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:diff" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("path", arg_opt_str(args, 2).map(String::from)),
                ("view", arg_opt_str(args, 3).map(String::from)),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git/diff{q}", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:conflict" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[("path", arg_opt_str(args, 2).map(String::from))]);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git/conflict{q}", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:refs" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git/refs", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:compare" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("base", arg_opt_str(args, 2).map(String::from)),
                ("target", arg_opt_str(args, 3).map(String::from)),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git/compare{q}", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:compare-diff" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("base", arg_opt_str(args, 2).map(String::from)),
                ("target", arg_opt_str(args, 3).map(String::from)),
                ("path", arg_opt_str(args, 4).map(String::from)),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/workspace/git/compare/diff{q}", pct_encode(arg_str(args, 1))), None, HubAuthMode::NativeAdmin).await
        }
        "workspace-git:action" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/workspace/git/action", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::NativeAdmin).await
        }

        // ── Canvas & Files ──────────────────────────────────────────────────────────────────
        "canvas:list" => {
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/canvases", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "canvas:get" => {
            let sid = arg_str(args, 0);
            let name = arg_str(args, 1);
            let resp = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/canvases/{}?source=false", pct_encode(sid), pct_encode(name)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            state.set_cached_canvas(&state.active_profile_id(), sid, name, resp.clone());
            Ok(resp)
        }
        "canvas:cached" => {
            let sid = arg_str(args, 0);
            let name = arg_str(args, 1);
            Ok(state
                .get_cached_canvas(&state.active_profile_id(), sid, name)
                .unwrap_or(Value::Null))
        }
        "canvas:source" => {
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/canvases/{}/source", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "canvas:export-html" => {
            let pid = state.active_profile_id();
            let html = state.build_canvas_html(&pid, arg_str(args, 0), arg_str(args, 1), arg_opt_str(args, 2).unwrap_or("dark")).await?;
            Ok(Value::String(html))
        }
        "canvas:put-state" => {
            let sid = arg_str(args, 0);
            let name = arg_str(args, 1);
            let resp = state
                .hub_json(None, Method::PUT, &format!("/api/sessions/{}/canvases/{}/state", pct_encode(sid), pct_encode(name)), Some(json!({ "state": arg_val(args, 2) })), HubAuthMode::Bearer)
                .await?;
            state.invalidate_cached_canvas(&state.active_profile_id(), sid, name);
            Ok(resp)
        }
        "canvas:put-source" => {
            let sid = arg_str(args, 0);
            let name = arg_str(args, 1);
            let body = json!({ "source": arg_str(args, 2), "base_revision": arg_val(args, 3) });
            let resp = state
                .hub_json(None, Method::PUT, &format!("/api/sessions/{}/canvases/{}/source", pct_encode(sid), pct_encode(name)), Some(body), HubAuthMode::Bearer)
                .await?;
            state.invalidate_cached_canvas(&state.active_profile_id(), sid, name);
            Ok(resp)
        }
        "canvas:comments" => {
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/canvases/{}/comments", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "canvas:comment" => {
            let mut body = arg_val(args, 3);
            if !body.is_object() {
                body = json!({});
            }
            if let Some(m) = body.as_object_mut() {
                m.insert("anchor".to_string(), arg_val(args, 2));
            }
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/canvases/{}/comments", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(body), HubAuthMode::Bearer).await
        }
        "canvas:reply" => {
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/canvases/{}/comments/{}/messages", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), Some(arg_val(args, 3)), HubAuthMode::Bearer).await
        }
        "canvas:comment-status" => {
            state.hub_json(None, Method::PATCH, &format!("/api/sessions/{}/canvases/{}/comments/{}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), Some(json!({ "status": arg_val(args, 3) })), HubAuthMode::Bearer).await
        }
        "canvas:delete-comment" => {
            state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/canvases/{}/comments/{}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "chat:outputs" => {
            let sid = arg_str(args, 0);
            let mut outputs: Vec<Value> = Vec::new();
            if let Ok(resp) = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/canvases", pct_encode(sid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await
            {
                if let Some(canvases) = resp.get("canvases").and_then(|v| v.as_array()) {
                    for c in canvases {
                        let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let path = c.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        if !name.is_empty() || !path.is_empty() {
                            outputs.push(json!({
                                "kind": "canvas",
                                "label": if name.is_empty() { path } else { name },
                                "path": path,
                            }));
                        }
                    }
                }
            }
            Ok(json!({
                "outputs": outputs,
                "sources": [],
            }))
        }

        "files:stage-native-batch" => {
            let paths = args.first().and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let mut refs = Vec::with_capacity(paths.len());
            for item in &paths {
                let raw = item
                    .as_str()
                    .ok_or_else(|| anyhow!("Native file path must be a string"))?;
                let admitted = state
                    .resolve_admitted_upload_path(raw)
                    .map_err(|e| anyhow!("{e}"))?;
                refs.push(state.stage_file_path(admitted));
            }
            Ok(Value::Array(refs))
        }
        "files:stage-text" => {
            let content = arg_str(args, 0);
            let raw_name = arg_opt_str(args, 1).unwrap_or("attachment.md").trim();
            let md_name = if raw_name.to_ascii_lowercase().ends_with(".md") {
                raw_name.to_string()
            } else if let Some(stem) = raw_name.strip_suffix(".txt") {
                format!("{stem}.md")
            } else if raw_name.is_empty() {
                "attachment.md".to_string()
            } else {
                format!("{raw_name}.md")
            };
            state.stage_bytes_with_type(content.as_bytes(), &md_name, Some("text/markdown"))
        }
        "files:stage-clipboard" => {
            let raw_name = arg_opt_str(args, 1).unwrap_or("clipboard.png").trim();
            let mime = arg_opt_str(args, 2).unwrap_or("image/png");
            let name = if raw_name.contains('.') && !raw_name.ends_with('.') {
                raw_name.to_string()
            } else {
                let ext = match mime.to_ascii_lowercase().as_str() {
                    "image/jpeg" | "image/jpg" => "jpg",
                    "image/gif" => "gif",
                    "image/webp" => "webp",
                    "image/svg+xml" => "svg",
                    "image/heic" | "image/heif" => "heic",
                    "image/tiff" => "tiff",
                    "image/bmp" => "bmp",
                    _ => "png",
                };
                let stem = raw_name.trim_end_matches('.');
                if stem.is_empty() {
                    format!("clipboard.{ext}")
                } else {
                    format!("{stem}.{ext}")
                }
            };
            let bytes: Vec<u8> = match args.first() {
                Some(Value::String(b64)) => base64_decode(b64)?,
                Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_u64().map(|n| n as u8)).collect(),
                _ => Vec::new(),
            };
            state.stage_bytes_with_type(&bytes, &name, Some(mime))
        }
        "files:upload" => {
            let sid = arg_str(args, 0);
            let paths = args.get(1).and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let profile = state.active_profile()?;
            let mut uploaded = Vec::new();
            for pval in paths {
                let raw = pval.as_str().unwrap_or("");
                let disk_path = state
                    .resolve_admitted_upload_path(raw)
                    .map_err(|e| anyhow!("{e}"))?;
                let bytes = std::fs::read(&disk_path)?;
                let filename = disk_path.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_string();
                let mime = guess_upload_mime(&filename);
                let (content_type, body) = build_multipart_file_body(&filename, mime, &bytes);
                let url = format!("{}/api/sessions/{}/files", profile.server_url.trim_end_matches('/'), pct_encode(sid));
                let mut req = state
                    .http
                    .post(&url)
                    .timeout(Duration::from_secs(300))
                    .header("Content-Type", content_type)
                    .body(body);
                if !profile.access_token.trim().is_empty() {
                    req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
                }
                let resp = req.send().await?;
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let parsed = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| Value::String(text));
                if !(200..300).contains(&status) {
                    return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
                }
                uploaded.push(parsed.get("file").cloned().unwrap_or(parsed));
            }
            Ok(Value::Array(uploaded))
        }
        "files:download-linked" => {
            let sid = arg_str(args, 0);
            let target = arg_str(args, 1);
            state.download_linked_file(sid, target).await
        }
        "files:list" => {
            let q = build_query(&[
                ("offset", arg_u64(args, 1).map(|n| n.to_string())),
                ("limit", arg_u64(args, 2).map(|n| n.to_string())),
                ("content_prefix", arg_opt_str(args, 3).map(String::from)),
            ]);
            state.hub_json_revalidated(None, &format!("/api/sessions/{}/files{q}", pct_encode(arg_str(args, 0))), HubAuthMode::Bearer).await
        }
        "files:event" => {
            let (status, parsed) = state
                .hub_json_with_status(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/files/{}/event", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            if status == 404 {
                return Ok(Value::Null);
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            Ok(parsed.get("event").cloned().unwrap_or(parsed))
        }
        "files:read-text" => {
            let sid = arg_str(args, 0);
            let file = arg_val(args, 1);
            let fid = file.get("id").or_else(|| file.get("file_id")).and_then(|v| v.as_str()).unwrap_or("");
            let filename = file
                .get("filename")
                .or_else(|| file.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pid = state.active_profile_id();
            let path = format!("/api/sessions/{}/files/{}", pct_encode(sid), pct_encode(fid));
            let size = file.get("size").and_then(|v| v.as_u64());
            // Keep gzip for normal text; a large log only needs its visible prefix.
            let range = size.filter(|&n| n > MAX_AGENT_TEXT_PREVIEW_BYTES as u64)
                .map(|_| format!("bytes=0-{}", MAX_AGENT_TEXT_PREVIEW_BYTES - 1));
            let (status, headers, raw_bytes) = state
                .session_file_media(&pid, &state.profile_generation().to_string(), &path, range.as_deref())
                .await?;
            if !(200..300).contains(&status) {
                return Err(anyhow!("Artifact download failed (HTTP {status})."));
            }
            let total_size = headers.get("content-range")
                .and_then(|v| v.to_str().ok()?.split_once('/')?.1.parse::<u64>().ok())
                .or(size)
                .unwrap_or(raw_bytes.len() as u64);
            let content_type = file
                .get("content_type")
                .and_then(|v| v.as_str())
                .map(String::from)
                .or_else(|| {
                    headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                });
            let slice = &raw_bytes[..raw_bytes.len().min(MAX_AGENT_TEXT_PREVIEW_BYTES)];
            let truncated = raw_bytes.len() > slice.len() || (status == 206 && total_size > slice.len() as u64);
            if slice.contains(&0u8) {
                return Err(anyhow!("Artifact appears to be binary and cannot be viewed as text."));
            }
            let content = if truncated {
                String::from_utf8_lossy(slice).into_owned()
            } else {
                std::str::from_utf8(slice)
                    .map(String::from)
                    .map_err(|_| anyhow!("Artifact is not valid UTF-8 text."))?
            };
            let revision = hex::encode(Sha256::digest(slice));
            let mut out = json!({
                "id": fid,
                "filename": filename,
                "content": content,
                "content_type": content_type,
                "size": total_size,
                "revision": revision,
                "truncated": truncated,
            });
            if truncated {
                out["preview_size"] = json!(slice.len());
            }
            Ok(out)
        }
        "files:read-text:cancel" => Ok(json!(true)),
        _ => Err(anyhow!("Unsupported IPC channel: {channel}")),
    }
}

async fn side_chat_hub_json(
    state: &Arc<DesktopHostState>,
    pid: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value> {
    let (status, parsed) = state
        .hub_json_with_status(pid, method, path, body, HubAuthMode::NativeAdmin)
        .await?;
    if !(200..300).contains(&status) {
        return Err(anyhow!(
            "side_question_http_{status}: {}",
            DesktopHostState::format_hub_error(status, &parsed)
        ));
    }
    Ok(parsed)
}

async fn dispatch_providers_and_collab(state: &Arc<DesktopHostState>, channel: &str, args: &[Value]) -> Result<Value> {
    match channel {
        // ── Side Chat, Chat Shares, Background Activity ─────────────────────────────────────
        "side-chat:read" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::GET, &format!("/api/sessions/{}/side-chat", pct_encode(arg_str(args, 1))), None).await
        }
        "side-chat:submit" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::POST, &format!("/api/sessions/{}/side-chat", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2))).await
        }
        "side-chat:stop" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::DELETE, &format!("/api/sessions/{}/side-chat/requests/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None).await
        }
        "side-chat:clear" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::DELETE, &format!("/api/sessions/{}/side-chat/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None).await
        }
        "side-chat:rewind" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::POST, &format!("/api/sessions/{}/side-chat/rewind", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2))).await
        }
        "side-questions:ask" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::POST, &format!("/api/sessions/{}/side-questions", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2))).await
        }
        "side-questions:cancel" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::DELETE, &format!("/api/sessions/{}/side-questions/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None).await
        }
        "side-questions:close" => {
            let pid = scope_profile_id(args, 0);
            side_chat_hub_json(state, pid, Method::DELETE, &format!("/api/sessions/{}/side-chats/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None).await
        }
        "chat-shares:preview" => {
            let pid = scope_profile_id(args, 0);
            let sid = arg_str(args, 1);
            state
                .hub_json(
                    pid,
                    Method::POST,
                    &format!("/api/admin/chat-shares/{}/preview", pct_encode(sid)),
                    Some(json!({})),
                    HubAuthMode::NativeAdmin,
                )
                .await
        }
        "chat-shares:list" => {
            let pid = scope_profile_id(args, 0);
            let sid = arg_str(args, 1);
            let mode = arg_opt_str(args, 2);
            let path = if mode == Some("interactive") {
                format!("/api/admin/interactive-chat-shares/{}", pct_encode(sid))
            } else {
                format!("/api/admin/chat-shares/{}", pct_encode(sid))
            };
            let resp = state.hub_json(pid, Method::GET, &path, None, HubAuthMode::NativeAdmin).await?;
            let shares = resp
                .get("shares")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(normalize_share_record)
                .collect();
            Ok(Value::Array(shares))
        }
        "chat-shares:create" => {
            let pid = scope_profile_id(args, 0);
            let sid = arg_str(args, 1);
            let mut input = arg_val(args, 2);
            let is_interactive = input.get("mode").and_then(|v| v.as_str()) == Some("interactive");
            let path = if is_interactive {
                format!("/api/admin/interactive-chat-shares/{}", pct_encode(sid))
            } else {
                format!("/api/admin/chat-shares/{}", pct_encode(sid))
            };
            if let Some(obj) = input.as_object_mut() {
                obj.remove("mode");
                if !obj.contains_key("base_url") || obj.get("base_url").is_some_and(|v| v.is_null()) {
                    let prof = match pid {
                        Some(id) => state.profile_by_id(id),
                        None => state.active_profile().ok(),
                    };
                    if let Some(origin) = prof.and_then(|p| origin_of_url(&p.server_url)) {
                        obj.insert("base_url".to_string(), Value::String(origin));
                    }
                }
            }
            let resp = state
                .hub_json(pid, Method::POST, &path, Some(input), HubAuthMode::NativeAdmin)
                .await?;
            Ok(normalize_share_record(resp))
        }
        "chat-shares:revoke" => {
            let pid = scope_profile_id(args, 0);
            let sid = arg_str(args, 1);
            let mode = arg_opt_str(args, 2);
            let share_id = arg_str(args, 3);
            let path = if mode == Some("interactive") {
                format!("/api/admin/interactive-chat-shares/{}/{}", pct_encode(sid), pct_encode(share_id))
            } else {
                format!("/api/admin/chat-shares/{}/{}", pct_encode(sid), pct_encode(share_id))
            };
            let _ = state.hub_json(pid, Method::DELETE, &path, None, HubAuthMode::NativeAdmin).await?;
            Ok(Value::Null)
        }
        "background-activity:list" => {
            let pid = scope_profile_id(args, 0);
            let resp = state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/background-activity", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await?;
            Ok(resp.get("items").cloned().unwrap_or_else(|| json!([])))
        }
        "background-activity:stop" => {
            let pid = scope_profile_id(args, 0);
            let resp = state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/background-activity/stop", pct_encode(arg_str(args, 1))), Some(json!({ "id": arg_str(args, 2) })), HubAuthMode::Bearer).await?;
            Ok(resp.get("stopped").cloned().unwrap_or(json!(true)))
        }

        // ── Queue & Jobs ────────────────────────────────────────────────────────────────────
        "queue:list" => {
            let sid = arg_str(args, 0);
            let resp = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}?limit=1", pct_encode(sid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp
                .get("queued_turns")
                .or_else(|| resp.get("queuedTurns"))
                .cloned()
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([])))
        }
        "queue:update" => {
            if let Some(refs) = args.get(3).and_then(|v| v.as_array()) {
                if refs
                    .iter()
                    .any(|r| r.get("target_kind").and_then(|v| v.as_str()) == Some("secure_peer"))
                {
                    return Err(anyhow!("{}", REMOTE_AGENT_ROUTE_UNAVAILABLE));
                }
            }
            let scope = capture_current_scope(state)?;
            let mut body = serde_json::Map::new();
            body.insert("prompt".to_string(), Value::String(arg_str(args, 2).to_string()));
            for (idx, key) in [
                (3, "chat_references"),
                (4, "client_capabilities"),
                (5, "team_references"),
                (6, "expected_message_revision"),
            ] {
                if let Some(val) = args.get(idx) {
                    if !val.is_null() {
                        body.insert(key.to_string(), val.clone());
                    }
                }
            }
            let _ = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::PATCH,
                    &format!(
                        "/api/sessions/{}/queue/{}",
                        pct_encode(arg_str(args, 0)),
                        pct_encode(arg_str(args, 1))
                    ),
                    Some(Value::Object(body)),
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(Value::Bool(true))
        }
        "queue:remove" => {
            let resp = state
                .hub_json(
                    None,
                    Method::DELETE,
                    &format!("/api/sessions/{}/queue/{}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            let ok = resp
                .get("deleted")
                .or_else(|| resp.get("ok"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Ok(Value::Bool(ok))
        }
        "queue:skip-cross-chat-delivery" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/queue/{}/skip-cross-chat-delivery", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    Some(arg_val(args, 2)),
                    HubAuthMode::Bearer,
                )
                .await?;
            let ok = resp
                .get("deleted")
                .or_else(|| resp.get("ok"))
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Ok(Value::Bool(ok))
        }
        "queue:move" => {
            let sid = arg_str(args, 0);
            let qid = arg_str(args, 1);
            let mut body = serde_json::Map::new();
            body.insert("direction".to_string(), Value::String(arg_str(args, 2).to_string()));
            if let Some(adj) = args.get(3).filter(|v| !v.is_null()) {
                body.insert("expected_adjacent_queued_id".to_string(), adj.clone());
            }
            let _ = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/queue/{}/move", pct_encode(sid), pct_encode(qid)),
                    Some(Value::Object(body)),
                    HubAuthMode::Bearer,
                )
                .await?;
            let resp = state
                .hub_json(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}?limit=1", pct_encode(sid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp
                .get("queued_turns")
                .or_else(|| resp.get("queuedTurns"))
                .cloned()
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([])))
        }
        "queue:run-now" => {
            state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/queue/{}/run-now", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    Some(json!({ "accept_deferred_queue_response": true })),
                    HubAuthMode::Bearer,
                )
                .await
        }

        "jobs:list" => {
            let resp = state.hub_json_revalidated(None, "/api/jobs", HubAuthMode::Bearer).await?;
            Ok(resp.get("jobs").cloned().unwrap_or_else(|| json!([])))
        }
        "jobs:runs" => {
            let q = build_query(&[
                ("before_seq", arg_u64(args, 2).map(|n| n.to_string())),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
                ("timeline_group_id", arg_opt_str(args, 4).map(String::from)),
            ]);
            let (status, mut parsed) = state
                .hub_json_with_status(
                    None,
                    Method::GET,
                    &format!("/api/sessions/{}/jobs/{}/runs{q}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            if status == 404 {
                return Ok(json!({
                    "runs": [],
                    "total": 0,
                    "has_more": false,
                    "next_before": Value::Null,
                    "supported": false,
                }));
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            if let Some(obj) = parsed.as_object_mut() {
                obj.insert("supported".to_string(), Value::Bool(true));
            }
            Ok(parsed)
        }
        "jobs:create" => {
            let resp = state.hub_json(None, Method::POST, "/api/jobs", Some(arg_val(args, 0)), HubAuthMode::Bearer).await?;
            let job = resp.get("job").cloned().unwrap_or(resp);
            refresh_and_emit_jobs(state, None).await;
            Ok(job)
        }
        "jobs:update" => {
            let resp = state
                .hub_json(None, Method::PATCH, &format!("/api/jobs/{}", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer)
                .await?;
            let job = resp.get("job").cloned().unwrap_or(resp);
            refresh_and_emit_jobs(state, None).await;
            Ok(job)
        }
        "jobs:remove" => {
            let resp = state
                .hub_json(None, Method::DELETE, &format!("/api/jobs/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            let deleted = resp.get("deleted").and_then(|v| v.as_bool()).unwrap_or(true);
            refresh_and_emit_jobs(state, None).await;
            Ok(Value::Bool(deleted))
        }
        "jobs:run" => state.hub_json(None, Method::POST, &format!("/api/jobs/{}/run", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,

        // ── Providers (Codex, Claude, Gemini, Cursor) ───────────────────────────────────────
        "codex:server-goals:get" => state.hub_json(None, Method::GET, "/api/admin/codex/goals", None, HubAuthMode::NativeAdmin).await,
        "codex:server-goals:set" => state.hub_json(None, Method::PUT, "/api/admin/codex/goals", Some(json!({ "enabled": arg_bool(args, 0) })), HubAuthMode::NativeAdmin).await,
        "codex:auth:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/auth", None, HubAuthMode::NativeAdmin).await,
        "codex:provider:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/provider", None, HubAuthMode::NativeAdmin).await,
        "codex:provider:set" | "codex:provider:reset" | "codex:provider:models" | "codex:provider:test" | "codex:provider:test-model" => {
            let scope = require_workspace_scope(state, args.first())?;
            let gen = scope.profile_generation;
            let profile = state.bound_profile(&scope.profile_id)?;
            let pid = Some(profile.id.as_str());
            let health = state.get_runtime_health(&profile.id).unwrap_or_default();
            let cap = &health["capabilities"]["codex_provider_v1"];
            // Older implementations changed the global Codex login instead of a per-chat binding.
            if cap["per_chat"] != true || cap["per_chat_models"] != true
                || (channel == "codex:provider:test-model" && cap["model_compatibility"] != true) {
                return Err(anyhow!("CODEX_PROVIDER_UPDATE"));
            }
            let session_id = match channel {
                "codex:provider:models" => arg_opt_str(args, 1),
                "codex:provider:test-model" => args.get(1).and_then(|v| v["session_id"].as_str()),
                _ => None,
            };
            let result = match channel {
                "codex:provider:set" => state.hub_json(pid, Method::PUT, "/api/admin/codex/provider", Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await?,
                "codex:provider:reset" => state.hub_json(pid, Method::DELETE, "/api/admin/codex/provider", None, HubAuthMode::NativeAdmin).await?,
                "codex:provider:models" => {
                    let q = build_query(&[("session_id", session_id.map(String::from))]);
                    state.hub_json(pid, Method::GET, &format!("/api/admin/codex/provider/models{q}"), None, HubAuthMode::NativeAdmin).await?
                }
                _ => state.hub_json_with_timeout(pid, Method::POST, "/api/admin/codex/provider/test",
                    Some(arg_val(args, 1)), HubAuthMode::NativeAdmin, CODEX_PROVIDER_TEST_TIMEOUT).await?,
            };
            assert_current_scope(state, &scope)?;
            if !state.endpoint_matches(&profile) { return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR)); }
            if let Some(sid) = session_id {
                state.refresh_codex_session_catalog(&profile, gen, sid).await?;
            } else if channel != "codex:provider:test" {
                refresh_codex_picker(state, &profile, gen).await;
            }
            assert_current_scope(state, &scope)?;
            if channel == "codex:provider:set" {
                // Discover once on explicit Save. Editing a draft and opening a picker do no I/O.
                let state = Arc::clone(state);
                tokio::spawn(async move {
                    if state.profile_generation() == gen && state.endpoint_matches(&profile)
                        && state.hub_json(Some(&profile.id), Method::GET, "/api/admin/codex/provider/models", None, HubAuthMode::NativeAdmin).await.is_ok() {
                        refresh_codex_picker(&state, &profile, gen).await;
                    }
                });
            }
            Ok(result)
        }
        "codex:server-subagents:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/subagents", None, HubAuthMode::NativeAdmin).await,
        "codex:server-subagents:set" => {
            let (pid, limit) = if args.len() >= 2 || args.first().is_some_and(|v| v.is_object()) {
                (scope_profile_id(args, 0), arg_val(args, 1))
            } else {
                (None, arg_val(args, 0))
            };
            state
                .hub_json(
                    pid,
                    Method::PUT,
                    "/api/admin/codex/subagents",
                    Some(json!({ "max_concurrent_threads_per_session": limit })),
                    HubAuthMode::NativeAdmin,
                )
                .await
        }
        "codex:runtime" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/runtime", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:thread:load" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/load", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:interaction:resolve" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/codex/interactions/{}/resolve", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    Some(json!({ "response": arg_val(args, 2) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("interaction").cloned().unwrap_or(resp))
        }
        "codex:goal:get" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:compact" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/compact", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:rollback" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/rollback", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:review" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/review", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:shell" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/shell", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:kill-writers" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/kill-writers", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:background-terminals" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/background-terminals", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:background-terminal:terminate" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/codex/background-terminals/terminate", pct_encode(arg_str(args, 0))),
                    Some(arg_val(args, 1)),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(Value::Bool(resp.get("terminated").and_then(|v| v.as_bool()).unwrap_or(false)))
        }
        "codex:background-terminals:clean" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/codex/background-terminals/clean", pct_encode(arg_str(args, 0))),
                    Some(arg_val(args, 1)),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(Value::Bool(resp.get("cleaned").and_then(|v| v.as_bool()).unwrap_or(false)))
        }

        "claude:runtime" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/claude/runtime", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "claude:token:set" => state.hub_json(scope_profile_id(args, 0), Method::PUT, "/api/admin/claude/token", Some(json!({ "token": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await,
        "claude:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/claude/goal", pct_encode(arg_str(args, 0))), Some(json!({ "condition": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await,
        "claude:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/claude/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::NativeAdmin).await,
        "claude:context-usage:refresh" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/context-usage/refresh", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:compact" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/compact", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:send-held-now" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/send-now", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:mcp" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/claude/mcp", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "claude:mcp:control" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/mcp", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "claude:interaction:resolve" => {
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/claude/interactions/{}/resolve", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))),
                    Some(json!({ "response": arg_val(args, 2) })),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("interaction").cloned().unwrap_or(resp))
        }

        "gemini:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/gemini/goal", pct_encode(arg_str(args, 0))), Some(json!({ "objective": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await,
        "gemini:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/gemini/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::NativeAdmin).await,

        "cursor:runtime" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/cursor/runtime", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "cursor:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/cursor/goal", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await,
        "cursor:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/cursor/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::NativeAdmin).await,

        // ── Runtime, Processes, Tmux, Terminal & Port Forwarder ─────────────────────────────
        "runtime:catalog" => {
            let refresh = arg_bool(args, 0);
            let handoff = arg_bool(args, 1);
            let q = if refresh {
                if handoff { "?refresh=true&handoff=true" } else { "?refresh=true" }
            } else {
                ""
            };
            let gen = state.profile_generation();
            let profile = state.bound_profile(&state.active_profile_id())?;
            if !refresh {
                if let Some(catalog) = state.pending_catalog(&profile, gen).await? {
                    return if catalog.is_null() { Err(anyhow!("Runtime catalog unavailable")) } else { Ok(catalog) };
                }
            }
            let catalog = state.hub_json(Some(&profile.id), Method::GET, &format!("/api/runtime/catalog{q}"), None, HubAuthMode::Bearer).await?;
            if state.profile_generation() != gen || !state.endpoint_matches(&profile) {
                return Err(anyhow!(STALE_WORKSPACE_SCOPE_ERROR));
            }
            state.accept_runtime_catalog(&profile, &catalog);
            Ok(catalog)
        }
        "runtime:usage" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("backend", arg_opt_str(args, 1).map(String::from)),
                ("session_id", arg_opt_str(args, 2).map(String::from)),
                ("refresh", if arg_bool(args, 3) { Some("true".to_string()) } else { None }),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/runtime/usage{q}"), None, HubAuthMode::NativeAdmin).await
        }
        "processes:list" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/processes", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "processes:tail" => {
            let q = build_query(&[
                ("path", arg_opt_str(args, 1).map(String::from)),
                ("lines", arg_u64(args, 2).map(|n| n.to_string())),
            ]);
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}/processes/log{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            let text = resp
                .get("text")
                .or_else(|| resp.get("output"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Ok(Value::String(text.to_string()))
        }
        "tmux:list" => {
            let q = if arg_bool(args, 1) { "?include_all=true" } else { "" };
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}/tmux{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            Ok(resp
                .get("panes")
                .cloned()
                .filter(|v| v.is_array())
                .unwrap_or_else(|| json!([])))
        }
        "tmux:capture" => {
            let q = build_query(&[
                ("pane_id", arg_opt_str(args, 1).map(String::from)),
                ("lines", arg_u64(args, 2).map(|n| n.to_string())),
            ]);
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}/tmux/capture{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            let text = resp
                .get("text")
                .or_else(|| resp.get("output"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Ok(Value::String(text.to_string()))
        }
        "terminal:connect" => {
            let pid = arg_opt_str(args, 0).map(String::from).unwrap_or_else(|| state.active_profile_id());
            let gen = arg_u64(args, 1).unwrap_or_else(|| state.profile_generation());
            let sid = arg_str(args, 2).to_string();
            let opts = args.get(3).cloned();
            state.connect_terminal(pid, gen, sid, opts).await
        }
        "terminal:write" => {
            let pid = arg_opt_str(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            state.write_terminal(&pid, arg_str(args, 2), arg_str(args, 3).to_string());
            Ok(Value::Null)
        }
        "terminal:resize" => {
            let pid = arg_opt_str(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            state.resize_terminal(
                &pid,
                arg_str(args, 2),
                arg_u64(args, 3).unwrap_or(120) as u16,
                arg_u64(args, 4).unwrap_or(32) as u16,
            );
            Ok(Value::Null)
        }
        "terminal:disconnect" => {
            let pid = arg_opt_str(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            state.disconnect_terminal(&pid, arg_str(args, 2));
            Ok(json!(true))
        }
        "terminal:windows" => {
            let pid = arg_opt_str(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/terminal/windows", pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "ports:list" => {
            let pid = arg_opt_str(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            Ok(serde_json::to_value(state.list_ports_for_profile(&pid))?)
        }
        "ports:start" => {
            let pid = arg_opt_str(args, 0).map(String::from).unwrap_or_else(|| state.active_profile_id());
            let gen = arg_u64(args, 1).unwrap_or_else(|| state.profile_generation());
            let sid = arg_str(args, 2).to_string();
            let rport = arg_u64(args, 3).unwrap_or(0) as u16;
            let lport = arg_u64(args, 4).map(|n| n as u16);
            let rec = state.start_port_forward(pid, gen, sid, rport, lport).await?;
            Ok(serde_json::to_value(rec)?)
        }
        "ports:stop" => {
            let pid = arg_opt_str(args, 0)
                .map(String::from)
                .unwrap_or_else(|| state.active_profile_id());
            let gen = arg_u64(args, 1).unwrap_or_else(|| state.profile_generation());
            state.stop_port_forward(&pid, gen, arg_str(args, 2), arg_u64(args, 3).unwrap_or(0) as u16);
            Ok(json!(true))
        }

        // ── Collab: Agent Routes, Cross-Server, Group Chats, Mailbox, Digest & Team Hub ─────
        "agent-routes:list" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::GET,
                    &format!("/api/sessions/{}/agent-handoff-routes?unlimited_routes=true", pct_encode(arg_str(args, 1))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp)
        }
        "agent-routes:search" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let q = build_query(&[
                ("q", arg_opt_str(args, 1).map(String::from)),
                ("exclude_session_id", arg_opt_str(args, 2).map(String::from)),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
            ]);
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::GET,
                    &format!("/api/chats/search{q}"),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp)
        }
        "agent-routes:create" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::POST,
                    &format!("/api/sessions/{}/agent-handoff-routes", pct_encode(arg_str(args, 1))),
                    Some(arg_val(args, 2)),
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp.get("route").cloned().unwrap_or(resp))
        }
        "agent-routes:update" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let (status, parsed) = state
                .hub_json_with_status(
                    Some(&scope.profile_id),
                    Method::PATCH,
                    &format!("/api/sessions/{}/agent-handoff-routes/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))),
                    Some(arg_val(args, 3)),
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            if is_route_revision_conflict(status, &parsed) {
                return Ok(json!({ "status": "revision_conflict" }));
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            let route = parsed.get("route").cloned().unwrap_or(parsed);
            Ok(json!({ "status": "updated", "route": route }))
        }
        "agent-routes:remove" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let route_id = arg_str(args, 2);
            let q = build_query(&[("expected_revision", arg_str_or_u64(args, 3))]);
            let (status, parsed) = state
                .hub_json_with_status(
                    Some(&scope.profile_id),
                    Method::DELETE,
                    &format!("/api/sessions/{}/agent-handoff-routes/{}{q}", pct_encode(arg_str(args, 1)), pct_encode(route_id)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            if is_route_revision_conflict(status, &parsed) {
                return Ok(json!({ "status": "revision_conflict" }));
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            let deleted = parsed.get("deleted").and_then(|v| v.as_bool()).unwrap_or(true);
            let rid_out = parsed.get("route_id").and_then(|v| v.as_str()).unwrap_or(route_id);
            Ok(json!({ "status": "deleted", "deleted": deleted, "route_id": rid_out }))
        }
        "agent-team-mail-routes:list" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::GET,
                    &format!("/api/sessions/{}/agent-team-mail-routes", pct_encode(arg_str(args, 1))),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp)
        }
        "agent-team-mail-routes:remove" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let route_id = arg_str(args, 2);
            let q = build_query(&[("expected_revision", arg_str_or_u64(args, 3))]);
            let (status, parsed) = state
                .hub_json_with_status(
                    Some(&scope.profile_id),
                    Method::DELETE,
                    &format!("/api/sessions/{}/agent-team-mail-routes/{}{q}", pct_encode(arg_str(args, 1)), pct_encode(route_id)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            if is_route_revision_conflict(status, &parsed) {
                return Ok(json!({ "status": "revision_conflict" }));
            }
            if !(200..300).contains(&status) {
                return Err(anyhow!("{}", DesktopHostState::format_hub_error(status, &parsed)));
            }
            let deleted = parsed.get("deleted").and_then(|v| v.as_bool()).unwrap_or(true);
            let rid_out = parsed.get("route_id").and_then(|v| v.as_str()).unwrap_or(route_id);
            Ok(json!({ "status": "deleted", "deleted": deleted, "route_id": rid_out }))
        }
        "cross-server:chats" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .cross_server_json(Some(&scope.profile_id), Method::GET, "/api/cross-server/chats", None)
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp)
        }
        "cross-server:pair" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .cross_server_json(
                    Some(&scope.profile_id),
                    Method::POST,
                    "/api/cross-server/pairs",
                    Some(arg_val(args, 1)),
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp)
        }
        "cross-server:create-chat" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let resp = state
                .cross_server_json(
                    Some(&scope.profile_id),
                    Method::POST,
                    "/api/cross-server/chats",
                    Some(arg_val(args, 1)),
                )
                .await?;
            assert_current_scope(state, &scope)?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "group-chats:list" => {
            let pid = scope_profile_id(args, 0);
            state.cross_server_json(pid, Method::GET, "/api/group-chats", None).await
        }
        "group-chats:create" => {
            let pid = scope_profile_id(args, 0);
            let mut input = arg_val(args, 1);
            if let Some(obj) = input.as_object_mut() {
                if !obj.contains_key("entry_server_identity") {
                    let target_prof = match pid {
                        Some(id) => state.profile_by_id(id),
                        None => state.active_profile().ok(),
                    };
                    let ident = target_prof
                        .as_ref()
                        .and_then(|p| p.server_identity.clone())
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            target_prof
                                .as_ref()
                                .and_then(|p| state.get_runtime_health(&p.id))
                                .and_then(|h| h.get("server_identity").and_then(|v| v.as_str()).map(String::from))
                                .filter(|s| !s.trim().is_empty())
                        });
                    if let Some(id) = ident {
                        obj.insert("entry_server_identity".to_string(), Value::String(id));
                    }
                }
            }
            let resp = state
                .cross_server_json(pid, Method::POST, "/api/group-chats", Some(input))
                .await?;
            Ok(resp.get("group").cloned().unwrap_or(resp))
        }
        "group-chats:get" => {
            let pid = scope_profile_id(args, 0);
            let opts = args.get(2);
            let q = build_query(&[
                ("after", opts.and_then(|o| o.get("after")).and_then(|v| v.as_u64()).map(|n| n.to_string())),
                ("before", opts.and_then(|o| o.get("before")).and_then(|v| v.as_u64()).map(|n| n.to_string())),
                ("limit", opts.and_then(|o| o.get("limit")).and_then(|v| v.as_u64()).map(|n| n.to_string())),
            ]);
            state
                .cross_server_json(pid, Method::GET, &format!("/api/group-chats/{}{q}", pct_encode(arg_str(args, 1))), None)
                .await
        }
        "group-chats:update" => {
            let pid = scope_profile_id(args, 0);
            let resp = state
                .cross_server_json(
                    pid,
                    Method::PATCH,
                    &format!("/api/group-chats/{}", pct_encode(arg_str(args, 1))),
                    Some(arg_val(args, 2)),
                )
                .await?;
            Ok(resp.get("group").cloned().unwrap_or(resp))
        }
        "group-chats:delete" => {
            let pid = scope_profile_id(args, 0);
            let gid = arg_str(args, 1);
            let resp = state
                .cross_server_json(pid, Method::DELETE, &format!("/api/group-chats/{}", pct_encode(gid)), None)
                .await?;
            state.unsubscribe_group_ws(gid);
            Ok(resp)
        }
        "group-chats:members:add" => {
            let pid = scope_profile_id(args, 0);
            state
                .cross_server_json(
                    pid,
                    Method::POST,
                    &format!("/api/group-chats/{}/members", pct_encode(arg_str(args, 1))),
                    Some(json!({ "members": arg_val(args, 2) })),
                )
                .await
        }
        "group-chats:members:remove" => {
            let pid = scope_profile_id(args, 0);
            state
                .cross_server_json(
                    pid,
                    Method::POST,
                    &format!("/api/group-chats/{}/members/remove", pct_encode(arg_str(args, 1))),
                    Some(arg_val(args, 2)),
                )
                .await
        }
        "group-chats:messages:send" => {
            let pid = scope_profile_id(args, 0);
            state
                .cross_server_json(
                    pid,
                    Method::POST,
                    &format!("/api/group-chats/{}/messages", pct_encode(arg_str(args, 1))),
                    Some(arg_val(args, 2)),
                )
                .await
        }
        "group-chats:stop" => {
            let pid = scope_profile_id(args, 0);
            state
                .cross_server_json(
                    pid,
                    Method::POST,
                    &format!("/api/group-chats/{}/stop", pct_encode(arg_str(args, 1))),
                    Some(json!({})),
                )
                .await
        }
        "group-chats:read" => {
            let pid = scope_profile_id(args, 0);
            let body = match args.get(2) {
                Some(v) if !v.is_null() => json!({ "seq": v }),
                _ => json!({}),
            };
            let resp = state
                .cross_server_json(
                    pid,
                    Method::POST,
                    &format!("/api/group-chats/{}/read", pct_encode(arg_str(args, 1))),
                    Some(body),
                )
                .await?;
            Ok(resp.get("group").cloned().unwrap_or(resp))
        }
        "group-chats:subscribe" => {
            let pid = scope_profile_id(args, 0).map(String::from);
            state.subscribe_group_ws(pid, arg_str(args, 1).to_string(), arg_u64(args, 2));
            Ok(json!(true))
        }
        "group-chats:unsubscribe" => {
            state.unsubscribe_group_ws(arg_str(args, 0));
            Ok(json!(true))
        }
        "handoffs:get" => {
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/cross-chat/handoffs/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("handoff").cloned().unwrap_or(resp))
        }
        "handoffs:cancel" => {
            let resp = state
                .hub_json(None, Method::POST, &format!("/api/cross-chat/handoffs/{}/cancel", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("handoff").cloned().unwrap_or(resp))
        }
        "chat-inbox:list" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let sid = arg_str(args, 1);
            let cursor = match args.get(2) {
                None | Some(Value::Null) => None,
                Some(Value::String(s))
                    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    Some(s.clone())
                }
                _ => return Err(anyhow!("Invalid inbox page request.")),
            };
            let limit = match args.get(3) {
                None | Some(Value::Null) => 25u64,
                Some(v) => match v.as_u64() {
                    Some(n) if (1..=25).contains(&n) => n,
                    _ => return Err(anyhow!("Invalid inbox page request.")),
                },
            };
            let q = build_query(&[
                ("limit", Some(limit.to_string())),
                ("cursor", cursor),
            ]);
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::GET,
                    &format!("/api/sessions/{}/inbox{q}", pct_encode(sid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            let obj = resp
                .as_object()
                .ok_or_else(|| anyhow!("Invalid chat inbox response."))?;
            let msgs = obj
                .get("messages")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("Invalid chat inbox response."))?;
            let senders = obj
                .get("senders")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow!("Invalid chat inbox response."))?;
            let has_more = obj
                .get("has_more")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| anyhow!("Invalid chat inbox response."))?;
            let next_cursor_ok = match obj.get("next_cursor") {
                Some(Value::Null) => !has_more,
                Some(Value::String(s)) => !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                _ => false,
            };
            if obj.get("session_id").and_then(|v| v.as_str()) != Some(sid)
                || msgs.len() > limit as usize
                || !next_cursor_ok
            {
                return Err(anyhow!("Invalid chat inbox response."));
            }
            let non_empty_str = |m: &serde_json::Map<String, Value>, k: &str| {
                m.get(k).and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
            };
            let nullable_non_empty_str = |m: &serde_json::Map<String, Value>, k: &str| {
                matches!(m.get(k), Some(Value::Null)) || non_empty_str(m, k)
            };
            let mut seen_ids = HashSet::with_capacity(msgs.len());
            for msg in msgs {
                let Some(m) = msg.as_object() else {
                    return Err(anyhow!("Invalid chat inbox message."));
                };
                let Some(mid) = m.get("message_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                    return Err(anyhow!("Invalid chat inbox message."));
                };
                if !seen_ids.insert(mid)
                    || m.get("target_session_id").and_then(|v| v.as_str()) != Some(sid)
                    || !non_empty_str(m, "source_session_id")
                    || !matches!(m.get("source_title"), Some(Value::String(_)))
                    || !non_empty_str(m, "conversation_id")
                    || m.get("conversation_mode").and_then(|v| v.as_str()) != Some("async_route_v1")
                    || m.get("delivery_mode").and_then(|v| v.as_str()) != Some("mailbox")
                    || !matches!(
                        m.get("state").and_then(|v| v.as_str()),
                        Some("unread" | "read" | "cancelled" | "deleted")
                    )
                    || !matches!(m.get("body"), Some(Value::String(_)))
                    || m.get("body_chars").and_then(|v| v.as_u64()).is_none()
                    || m.get("message_revision").and_then(|v| v.as_u64()).is_none()
                    || !m
                        .get("body_sha256")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    || !non_empty_str(m, "created_at")
                    || !nullable_non_empty_str(m, "received_at")
                    || !nullable_non_empty_str(m, "read_at")
                    || !nullable_non_empty_str(m, "reply_to_message_id")
                {
                    return Err(anyhow!("Invalid chat inbox message."));
                }
            }
            for sender in senders {
                let Some(s) = sender.as_object() else {
                    return Err(anyhow!("Invalid chat inbox sender."));
                };
                if !non_empty_str(s, "source_session_id")
                    || !matches!(s.get("source_title"), Some(Value::String(_)))
                    || s.get("unread_count").and_then(|v| v.as_u64()).is_none()
                {
                    return Err(anyhow!("Invalid chat inbox sender."));
                }
            }
            Ok(resp)
        }
        "chat-inbox:remove" => {
            let scope = require_workspace_scope(state, args.get(0))?;
            let sid = arg_str(args, 1);
            let mid = arg_str(args, 2);
            let resp = state
                .hub_json(
                    Some(&scope.profile_id),
                    Method::DELETE,
                    &format!("/api/sessions/{}/inbox/{}", pct_encode(sid), pct_encode(mid)),
                    None,
                    HubAuthMode::Bearer,
                )
                .await?;
            assert_current_scope(state, &scope)?;
            let valid = resp.as_object().is_some_and(|obj| {
                obj.get("ok").and_then(|v| v.as_bool()) == Some(true)
                    && obj.get("session_id").and_then(|v| v.as_str()) == Some(sid)
                    && obj.get("message_id").and_then(|v| v.as_str()) == Some(mid)
                    && obj.get("state").and_then(|v| v.as_str()) == Some("deleted")
            });
            if !valid {
                return Err(anyhow!("Invalid chat inbox deletion receipt."));
            }
            Ok(resp)
        }
        "exchanges:get" => {
            let resp = state
                .hub_json(None, Method::GET, &format!("/api/cross-chat/exchanges/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("exchange").cloned().unwrap_or(resp))
        }
        "exchanges:cancel" => {
            let resp = state
                .hub_json(None, Method::POST, &format!("/api/cross-chat/exchanges/{}/cancel", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer)
                .await?;
            Ok(resp.get("exchange").cloned().unwrap_or(resp))
        }
        "digest:preview" => {
            let input = arg_val(args, 0);
            let source_sid = input
                .get("sourceSessionId")
                .or_else(|| input.get("source_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target_sid = input
                .get("targetSessionId")
                .or_else(|| input.get("target_session_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let detail = input.get("detail").cloned().unwrap_or_else(|| json!("brief"));
            let user_prompt = input
                .get("userPrompt")
                .or_else(|| input.get("user_prompt"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let body = json!({
                "target_session_id": target_sid,
                "detail": detail,
                "user_prompt": user_prompt,
            });
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/digest", pct_encode(source_sid)),
                    Some(body),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(resp.get("digest").cloned().unwrap_or_else(|| Value::String(String::new())))
        }
        "digest:send" => {
            let input = arg_val(args, 0);
            let source_sid = input
                .get("sourceSessionId")
                .or_else(|| input.get("source_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target_sid = input
                .get("targetSessionId")
                .or_else(|| input.get("target_session_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let detail = input.get("detail").cloned().unwrap_or_else(|| json!("brief"));
            let user_prompt = input
                .get("userPrompt")
                .or_else(|| input.get("user_prompt"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let body = json!({
                "target_session_id": target_sid,
                "detail": detail,
                "user_prompt": user_prompt,
            });
            let resp = state
                .hub_json(
                    None,
                    Method::POST,
                    &format!("/api/sessions/{}/digest/send", pct_encode(source_sid)),
                    Some(body),
                    HubAuthMode::Bearer,
                )
                .await?;
            Ok(Value::Bool(resp.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)))
        }
        "team:mail-hints:acknowledge-page" | "team:mail-hints:acknowledge-bulletin" => Ok(Value::Null),

        _ => Err(anyhow!("Unsupported IPC channel: {channel}")),
    }
}

/// Returns true only when an HTTP 404 payload explicitly indicates the target session itself
/// is missing (never when a proxy/route returns `remote_not_found` or another 404 code).
fn is_session_not_found_404(parsed: &Value) -> bool {
    let Some(detail) = parsed.get("detail") else {
        return false;
    };
    if let Some(s) = detail.as_str() {
        let lower = s.trim().to_ascii_lowercase();
        return matches!(lower.as_str(), "not found" | "session not found");
    }
    if let Some(obj) = detail.as_object() {
        if let Some(code) = obj.get("code").and_then(|v| v.as_str()) {
            let lower = code.trim().to_ascii_lowercase();
            return matches!(lower.as_str(), "session_not_found" | "not_found");
        }
        if let Some(msg) = obj.get("message").and_then(|v| v.as_str()) {
            let lower = msg.trim().to_ascii_lowercase();
            return matches!(lower.as_str(), "not found" | "session not found");
        }
    }
    false
}
