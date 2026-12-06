//! Full `window.agentsDock` IPC channel dispatcher matching `electron/src/main/ipc.ts`
//! and `electron/src/preload/index.ts`.

use crate::state::{pct_encode, DesktopHostState, HubAuthMode};
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::Arc;

fn arg_str<'a>(args: &'a [Value], idx: usize) -> &'a str {
    args.get(idx).and_then(|v| v.as_str()).unwrap_or("")
}

fn arg_opt_str<'a>(args: &'a [Value], idx: usize) -> Option<&'a str> {
    args.get(idx).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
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

pub async fn dispatch_ipc(state: &Arc<DesktopHostState>, channel: &str, args: &[Value]) -> Result<Value> {
    match channel {
        // ── Bootstrap, Language, Updates & Servers ──────────────────────────────────────────
        "app:bootstrap" => state.bootstrap_active().await,
        "language:get" => Ok(state.language_snapshot()),
        "language:set" => Ok(state.set_language(arg_str(args, 0))),
        "native:retry-storage" => Ok(json!(true)),
        "native:notification:ready" | "native:secure-peer-invite:ready" => Ok(json!(true)),
        "native:log" => Ok(Value::Null),

        "updates:status" => Ok(state.updater.status_json()),
        "updates:check" => {
            let status = state.updater.check(arg_opt_str(args, 0)).await;
            state.emit("updates:status", status.clone());
            Ok(status)
        }
        "updates:cancel" => {
            let status = state.updater.cancel();
            state.emit("updates:status", status.clone());
            Ok(status)
        }
        "updates:set-track" => {
            let track = arg_opt_str(args, 0).unwrap_or("beta");
            let status = state.updater.set_track(track)?;
            state.emit("updates:status", status.clone());
            Ok(status)
        }
        "updates:install" => Ok(json!(state.updater.install()?)),
        "updates:retry-servers" => {
            let pid = arg_opt_str(args, 0);
            match state
                .hub_json(pid, Method::POST, "/api/admin/update/check", Some(json!({})), HubAuthMode::NativeAdmin)
                .await
            {
                Ok(v) => {
                    let list = v
                        .get("server_updates")
                        .or_else(|| v.get("updates"))
                        .and_then(|x| x.as_array())
                        .cloned()
                        .unwrap_or_default();
                    state.updater.set_server_updates(list, None);
                }
                Err(err) => {
                    state.updater.set_server_updates(Vec::new(), Some(err.to_string()));
                }
            }
            let status = state.updater.status_json();
            state.emit("updates:status", status.clone());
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
            let conn_changed = patch.get("serverUrl").is_some()
                || patch.get("accessToken").is_some()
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
            Ok(Value::Array(state.reorder_profiles(&ids)))
        }
        "servers:switch" => {
            let _ = state.switch_profile(arg_str(args, 0))?;
            state.bootstrap_active().await
        }
        "servers:refresh" => state.bootstrap_active().await,
        "servers:restart-status" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, "/api/admin/restart", None, HubAuthMode::NativeAdmin).await
        }
        "servers:restart" => {
            let pid = scope_profile_id(args, 0);
            let body = json!({
                "expected_server_instance_id": arg_val(args, 1),
                "force": arg_bool(args, 2),
            });
            state.hub_json(pid, Method::POST, "/api/admin/restart", Some(body), HubAuthMode::NativeAdmin).await
        }
        "servers:update-cli" => {
            let pid = arg_opt_str(args, 0);
            let backend = arg_str(args, 1);
            state
                .hub_json(
                    pid,
                    Method::POST,
                    &format!("/api/admin/runtimes/{}/update", pct_encode(backend)),
                    Some(json!({})),
                    HubAuthMode::NativeAdmin,
                )
                .await
        }

        "server-updates:status" => {
            state.hub_json(None, Method::GET, "/api/admin/update", None, HubAuthMode::NativeAdmin).await
        }
        "server-updates:check" => {
            let body = json!({ "track": arg_val(args, 0) });
            state.hub_json(None, Method::POST, "/api/admin/update/check", Some(body), HubAuthMode::NativeAdmin).await
        }
        "server-updates:start" => {
            let body = json!({ "version": arg_val(args, 0), "track": arg_val(args, 1), "when_idle": arg_bool(args, 2) });
            state.hub_json(None, Method::POST, "/api/admin/update/start", Some(body), HubAuthMode::NativeAdmin).await
        }
        "server-updates:cancel" => {
            let body = json!({ "schedule_id": arg_val(args, 0) });
            state.hub_json(None, Method::POST, "/api/admin/update/cancel", Some(body), HubAuthMode::NativeAdmin).await
        }
        "server-setup:capabilities" => Ok(json!({ "available": false, "local": false, "ssh": false, "reason": "Use local Hub service manager" })),
        "server-setup:diagnostics" => Ok(json!({ "logPath": state.user_data_dir.join("webview.log").to_string_lossy() })),
        "server-setup:run" => {
            let _ = state
                .hub_json(None, Method::GET, "/api/health", None, HubAuthMode::Bearer)
                .await?;
            Ok(json!({ "ok": true, "message": "Connected to local AgentsServer" }))
        }
        "server-setup:cancel" | "server-setup:open-log" => Ok(json!(false)),

        // ── Hub & Remote Servers ────────────────────────────────────────────────────────────
        "hub:pairing-url" => {
            let url = state
                .active_profile()
                .ok()
                .map(|p| p.server_url.trim().to_string())
                .filter(|s| !s.is_empty());
            Ok(url.map(Value::String).unwrap_or(Value::Null))
        }
        "hub:local-token-files" => Ok(json!(state.hub_local_token_files())),
        "hub:adopt-local-token" => {
            let tok = arg_str(args, 0);
            let pid = state.active_profile_id();
            state.upsert_profile(Some(&pid), &json!({ "accessToken": tok }), false)?;
            state.bootstrap_active().await
        }
        "hub:start-local-server" | "hub:restart-local-server" => {
            state.hub_json(None, Method::POST, "/api/admin/restart", Some(json!({ "force": arg_bool(args, 0) })), HubAuthMode::NativeAdmin).await
        }
        "hub:copy-token" => {
            let tok = state
                .active_profile()
                .ok()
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
        "hub:start-mirror" => {
            let res = state.start_mirror(&arg_val(args, 0))?;
            let _ = state.bootstrap_active().await;
            Ok(res)
        }
        "hub:stop-mirror" => {
            let res = state.stop_mirror()?;
            let _ = state.bootstrap_active().await;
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
            state.hub_json(None, Method::POST, "/api/admin/remote-servers/deploy", Some(arg_val(args, 0)), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:remove" => {
            state.hub_json(None, Method::DELETE, &format!("/api/admin/remote-servers/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::NativeAdmin).await
        }
        "remote-servers:set-hidden" => {
            state.hub_json(None, Method::PATCH, &format!("/api/admin/remote-servers/{}", pct_encode(arg_str(args, 0))), Some(json!({ "hidden": arg_bool(args, 1) })), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:rename" => {
            state.hub_json(None, Method::PATCH, &format!("/api/admin/remote-servers/{}", pct_encode(arg_str(args, 0))), Some(json!({ "name": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:move" => {
            state.hub_json(None, Method::PATCH, &format!("/api/admin/remote-servers/{}", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:redeploy" => {
            state.hub_json(None, Method::POST, &format!("/api/admin/remote-servers/{}/redeploy", pct_encode(arg_str(args, 0))), Some(json!({ "force": arg_bool(args, 1) })), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:update-all" => {
            state.hub_json(None, Method::POST, "/api/admin/remote-servers/update-all", Some(json!({ "force": arg_bool(args, 0), "hub_first": true })), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:delegated-hub:get" => {
            let listing = state
                .hub_json(None, Method::GET, "/api/admin/remote-servers", None, HubAuthMode::NativeAdmin)
                .await
                .ok();
            let status = listing
                .as_ref()
                .and_then(|l| l.get("delegated_hub"))
                .filter(|v| !v.is_null())
                .cloned()
                .or_else(|| None);
            let status = match status {
                Some(s) => Some(s),
                None => state
                    .hub_json(None, Method::GET, "/api/admin/remote-servers/delegated-hub", None, HubAuthMode::NativeAdmin)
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
            let mut body = arg_val(args, 1);
            if !body.is_object() {
                body = json!({});
            }
            if let Some(m) = body.as_object_mut() {
                m.insert("remote_id".to_string(), Value::String(arg_str(args, 0).to_string()));
            }
            state.hub_json(None, Method::PUT, "/api/admin/remote-servers/delegated-hub", Some(body), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:delegated-hub:clear" => {
            state.hub_json(None, Method::DELETE, "/api/admin/remote-servers/delegated-hub", None, HubAuthMode::NativeAdmin).await
        }
        "remote-servers:delegated-hub:sync-auth" => {
            state.hub_json(None, Method::POST, "/api/admin/remote-servers/delegated-hub/sync-auth", Some(json!({ "remote_id": arg_val(args, 0) })), HubAuthMode::NativeAdmin).await
        }
        "remote-servers:cancel" | "remote-servers:follow-running-job" => Ok(Value::Null),

        // ── Sessions ────────────────────────────────────────────────────────────────────────
        "sessions:list" => {
            let resp = state.hub_json(None, Method::GET, "/api/sessions?summary=true", None, HubAuthMode::Bearer).await?;
            Ok(resp.get("sessions").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:list-with-provider-ids" => {
            let resp = state.hub_json(None, Method::GET, "/api/sessions", None, HubAuthMode::Bearer).await?;
            Ok(resp.get("sessions").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:create" => {
            let resp = state.hub_json(None, Method::POST, "/api/sessions", Some(arg_val(args, 0)), HubAuthMode::Bearer).await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:resume" => {
            let resp = state.hub_json(None, Method::POST, "/api/sessions", Some(arg_val(args, 0)), HubAuthMode::Bearer).await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:update" => {
            let sid = arg_str(args, 0);
            let patch = arg_val(args, 1);
            let pid = scope_profile_id(args, 2);
            let resp = state.hub_json(pid, Method::PATCH, &format!("/api/sessions/{}", pct_encode(sid)), Some(patch), HubAuthMode::Bearer).await?;
            Ok(resp.get("session").cloned().unwrap_or(resp))
        }
        "sessions:provider:reload" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/provider/reload", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await
        }
        "sessions:remove" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "sessions:fork" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/fork", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await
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
            let body = json!({
                "relative_to": arg_val(args, 1),
                "placement": arg_val(args, 2),
                "folder": arg_val(args, 3),
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/order", pct_encode(sid)), Some(body), HubAuthMode::Bearer).await
        }
        "sessions:search-history" | "sessions:search-all-profiles" => {
            let q = build_query(&[
                ("q", arg_opt_str(args, 0).map(String::from)),
                ("limit", arg_u64(args, 1).map(|n| n.to_string())),
            ]);
            let resp = state.hub_json(None, Method::GET, &format!("/api/search{q}"), None, HubAuthMode::Bearer).await?;
            Ok(resp.get("results").cloned().unwrap_or_else(|| json!([])))
        }
        "sessions:read" => {
            let sid = arg_str(args, 0);
            let body = json!({ "seq": arg_val(args, 1) });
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
            let body = json!({ "alert_id": arg_val(args, 1) });
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/emergency/acknowledge", pct_encode(sid)), Some(body), HubAuthMode::Bearer).await
        }
        "sessions:import-history" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/import-history", pct_encode(sid)), Some(json!({ "force": arg_bool(args, 1) })), HubAuthMode::Bearer).await
        }
        "sessions:reload-history" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/history/reload", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await
        }
        "sessions:list-local" => {
            let q = build_query(&[
                ("limit", Some("200".to_string())),
                ("include_cursor", Some("true".to_string())),
                ("include_gemini", Some("true".to_string())),
                ("backend", arg_opt_str(args, 0).map(String::from)),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/local-sessions{q}"), None, HubAuthMode::Bearer).await
        }
        "sessions:bulk-import" => {
            state.hub_json(None, Method::POST, "/api/sessions/bulk-import", Some(json!({ "items": arg_val(args, 0) })), HubAuthMode::Bearer).await
        }
        "sessions:export" => {
            let sid = arg_str(args, 0);
            let fmt = arg_opt_str(args, 1).unwrap_or("markdown");
            let text = state.hub_text(None, &format!("/api/sessions/{}/export?format={}", pct_encode(sid), pct_encode(fmt)), HubAuthMode::Bearer).await?;
            Ok(json!({ "content": text, "format": fmt }))
        }

        // ── Timeline, Turns & Diffs ─────────────────────────────────────────────────────────
        "timeline:cached" | "timeline:open" => {
            let sid = arg_str(args, 0);
            if channel == "timeline:open" {
                state.set_selected_session(Some(sid.to_string()));
            }
            let mut snap = state
                .hub_json(None, Method::GET, &format!("/api/sessions/{}?limit=120", pct_encode(sid)), None, HubAuthMode::Bearer)
                .await?;
            let latest_seq = snap
                .get("latest_seq")
                .and_then(|v| v.as_u64())
                .or_else(|| {
                    snap.get("events")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.last())
                        .and_then(|e| e.get("seq"))
                        .and_then(|s| s.as_u64())
                })
                .unwrap_or(0);
            if let Some(obj) = snap.as_object_mut() {
                let queued = obj
                    .get("queuedTurns")
                    .or_else(|| obj.get("queued_turns"))
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let files = obj
                    .get("files")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let files_total = files.as_array().map(|a| a.len()).unwrap_or(0);
                let has_more = obj
                    .get("hasMoreEvents")
                    .or_else(|| obj.get("has_more"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let events_total = obj
                    .get("eventsTotal")
                    .or_else(|| obj.get("event_count"))
                    .or_else(|| obj.get("total"))
                    .cloned();
                obj.entry("queuedTurns".to_string()).or_insert(queued);
                obj.entry("files".to_string()).or_insert(files);
                obj.entry("filesTotal".to_string()).or_insert_with(|| json!(files_total));
                obj.entry("hasMoreEvents".to_string()).or_insert_with(|| json!(has_more));
                obj.entry("historyVerified".to_string()).or_insert_with(|| json!(true));
                obj.entry("queuedAsOfSeq".to_string()).or_insert_with(|| json!(latest_seq));
                obj.entry("cachedAt".to_string()).or_insert_with(|| json!(chrono::Utc::now().timestamp_millis()));
                if let Some(total) = events_total {
                    obj.entry("eventsTotal".to_string()).or_insert(total);
                }
            }
            if channel == "timeline:open" {
                // load-bearing: Electron renderer's `app-store.ts` assumes `timeline:open` activates
                // the live session event stream (needed for `history_rewound` & live turn updates).
                state.subscribe_session_ws(sid.to_string(), Some(latest_seq));
            }
            Ok(snap)
        }
        "timeline:older" | "timeline:historical-older" => {
            let sid = arg_str(args, 0);
            let q = build_query(&[
                ("before", arg_u64(args, 1).map(|n| n.to_string())),
                ("limit", Some(arg_u64(args, 2).unwrap_or(120).to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}{q}", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "timeline:around" => {
            let sid = arg_str(args, 0);
            let q = build_query(&[
                ("around", arg_u64(args, 1).map(|n| n.to_string())),
                ("limit", Some(arg_u64(args, 2).unwrap_or(120).to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}{q}", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "timeline:trace" => {
            let sid = arg_str(args, 0);
            let run_id = arg_str(args, 1);
            let q = build_query(&[
                ("anchor_seq", arg_u64(args, 2).map(|n| n.to_string())),
                ("after", arg_u64(args, 3).map(|n| n.to_string())),
                ("limit", arg_u64(args, 4).map(|n| n.to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/runs/{}/trace{q}", pct_encode(sid), pct_encode(run_id)), None, HubAuthMode::Bearer).await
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
        "timeline:subscribe" => {
            let sid = arg_str(args, 0).to_string();
            let after = arg_u64(args, 1);
            state.set_selected_session(Some(sid.clone()));
            state.subscribe_session_ws(sid, after);
            Ok(json!(true))
        }
        "timeline:unsubscribe" => {
            state.unsubscribe_session_ws(arg_str(args, 0));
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
            }
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/turns", pct_encode(&sid)), Some(input), HubAuthMode::Bearer).await
        }
        "turns:stop" => {
            let sid = arg_str(args, 0);
            state.hub_json(None, Method::POST, &format!("/api/sessions/{}/stop", pct_encode(sid)), Some(json!({})), HubAuthMode::Bearer).await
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
            let pid = scope_profile_id(args, 1);
            state.hub_json(pid, Method::DELETE, &format!("/api/surfaces/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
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
            state.hub_json(pid, Method::PUT, "/api/folders/order", Some(json!({ "order": arg_val(args, 1) })), HubAuthMode::Bearer).await
        }
        "provider-commands:list" => {
            let sid = arg_str(args, 0);
            let refresh = arg_bool(args, 1);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/provider-commands?refresh={refresh}", pct_encode(sid)), None, HubAuthMode::Bearer).await
        }
        "pins:list" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/pins", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "pins:put" => {
            let pid = scope_profile_id(args, 0);
            let item = arg_val(args, 1);
            let sid = item.get("sessionId").or_else(|| item.get("session_id")).and_then(|v| v.as_str()).unwrap_or("");
            let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
            state.hub_json(pid, Method::PUT, &format!("/api/sessions/{}/pins/{}", pct_encode(sid), pct_encode(id)), Some(item), HubAuthMode::Bearer).await
        }
        "pins:remove" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/pins/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "preferences:get" => Ok(state.get_preference(arg_str(args, 0), arg_val(args, 1))),
        "preferences:set" => {
            state.set_preference(arg_str(args, 0), arg_val(args, 1));
            Ok(json!(true))
        }
        "preferences:get-scoped" => {
            let sid = scope_profile_id(args, 0).unwrap_or("default");
            Ok(state.get_preference(&format!("{sid}:{}", arg_str(args, 1)), arg_val(args, 2)))
        }
        "preferences:set-scoped" => {
            let sid = scope_profile_id(args, 0).unwrap_or("default");
            state.set_preference(&format!("{sid}:{}", arg_str(args, 1)), arg_val(args, 2));
            Ok(json!(true))
        }
        "preferences:handover-template:get" => {
            state.hub_json(None, Method::GET, "/api/preferences/handover-template", None, HubAuthMode::Bearer).await
        }
        "preferences:handover-template:set" => {
            state.hub_json(None, Method::PUT, "/api/preferences/handover-template", Some(json!({ "template": arg_val(args, 0) })), HubAuthMode::Bearer).await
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
        "workspace:write" | "workspace:overwrite" => {
            let body = json!({
                "path": arg_str(args, 1),
                "content": arg_str(args, 2),
                "expected_revision": arg_val(args, 3),
                "force": channel == "workspace:overwrite",
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/file", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
        }
        "workspace:write-absolute" | "workspace:overwrite-absolute" => {
            let body = json!({
                "path": arg_str(args, 1),
                "content": arg_str(args, 2),
                "expected_revision": arg_val(args, 3),
                "force": channel == "workspace:overwrite-absolute",
            });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/workspace/absolute-file", pct_encode(arg_str(args, 0))), Some(body), HubAuthMode::Bearer).await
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
        "workspace:preview-available" => Ok(json!(true)),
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
        "canvas:get" | "canvas:cached" => {
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/canvases/{}?source=false", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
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
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/canvases/{}/state", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(json!({ "state": arg_val(args, 2) })), HubAuthMode::Bearer).await
        }
        "canvas:put-source" => {
            let body = json!({ "source": arg_str(args, 2), "base_revision": arg_val(args, 3) });
            state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/canvases/{}/source", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(body), HubAuthMode::Bearer).await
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
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/outputs", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }

        "files:stage-native-batch" => {
            let paths = args.first().and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let refs: Vec<Value> = paths
                .iter()
                .filter_map(|v| v.as_str())
                .map(|p| state.stage_file_path(std::path::PathBuf::from(p)))
                .collect();
            Ok(Value::Array(refs))
        }
        "files:stage-text" => {
            let content = arg_str(args, 0);
            let name = arg_opt_str(args, 1).unwrap_or("attachment.txt");
            state.stage_bytes(content.as_bytes(), name)
        }
        "files:stage-clipboard" => {
            let name = arg_opt_str(args, 1).unwrap_or("clipboard.png");
            let bytes: Vec<u8> = args
                .first()
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_u64().map(|n| n as u8)).collect())
                .unwrap_or_default();
            state.stage_bytes(&bytes, name)
        }
        "files:upload" => {
            let sid = arg_str(args, 0);
            let paths = args.get(1).and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let profile = state.active_profile()?;
            let mut uploaded = Vec::new();
            for pval in paths {
                let raw = pval.as_str().unwrap_or("");
                let disk_path = state.resolve_staged_path(raw);
                let bytes = std::fs::read(&disk_path)?;
                let filename = disk_path.file_name().and_then(|s| s.to_str()).unwrap_or("file").to_string();
                let url = format!("{}/api/sessions/{}/files", profile.server_url.trim_end_matches('/'), pct_encode(sid));
                let mut req = state.http.post(&url).body(bytes).header("X-File-Name", &filename);
                if !profile.access_token.trim().is_empty() {
                    req = req.header("Authorization", format!("Bearer {}", profile.access_token.trim()));
                }
                let resp = req.send().await?;
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        uploaded.push(v);
                    }
                }
            }
            Ok(Value::Array(uploaded))
        }
        "files:list" => {
            let q = build_query(&[
                ("offset", arg_u64(args, 1).map(|n| n.to_string())),
                ("limit", arg_u64(args, 2).map(|n| n.to_string())),
                ("content_prefix", arg_opt_str(args, 3).map(String::from)),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/files{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "files:event" => {
            let resp = state.hub_json(None, Method::GET, &format!("/api/sessions/{}/files/{}/event", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await?;
            Ok(resp.get("event").cloned().unwrap_or(resp))
        }
        "files:read-text" => {
            let sid = arg_str(args, 0);
            let file = arg_val(args, 1);
            let fid = file.get("id").or_else(|| file.get("file_id")).and_then(|v| v.as_str()).unwrap_or("");
            let text = state.hub_text(None, &format!("/api/sessions/{}/files/{}", pct_encode(sid), pct_encode(fid)), HubAuthMode::Bearer).await?;
            Ok(json!({ "text": text, "truncated": false }))
        }
        "files:read-text:cancel" => Ok(json!(true)),

        // ── Side Chat, Chat Shares, Background Activity ─────────────────────────────────────
        "side-chat:read" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/side-chat", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "side-chat:submit" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/side-chat", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "side-chat:stop" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/side-chat/requests/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "side-chat:clear" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/side-chat/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "side-chat:rewind" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/side-chat/rewind", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "side-questions:ask" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/side-questions", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::NativeAdmin).await
        }
        "side-questions:cancel" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/side-questions/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::NativeAdmin).await
        }
        "side-questions:close" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/side-chats/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "chat-shares:preview" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/shares/preview", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "chat-shares:list" => {
            let pid = scope_profile_id(args, 0);
            let mode = arg_opt_str(args, 2);
            let path = if mode == Some("interactive") {
                format!("/api/sessions/{}/interactive-shares", pct_encode(arg_str(args, 1)))
            } else {
                format!("/api/sessions/{}/shares", pct_encode(arg_str(args, 1)))
            };
            state.hub_json(pid, Method::GET, &path, None, HubAuthMode::Bearer).await
        }
        "chat-shares:create" => {
            let pid = scope_profile_id(args, 0);
            let input = arg_val(args, 2);
            let is_interactive = input.get("mode").and_then(|v| v.as_str()) == Some("interactive");
            let path = if is_interactive {
                format!("/api/sessions/{}/interactive-shares", pct_encode(arg_str(args, 1)))
            } else {
                format!("/api/sessions/{}/shares", pct_encode(arg_str(args, 1)))
            };
            state.hub_json(pid, Method::POST, &path, Some(input), HubAuthMode::Bearer).await
        }
        "chat-shares:revoke" => {
            let pid = scope_profile_id(args, 0);
            let mode = arg_opt_str(args, 2);
            let share_id = arg_str(args, 3);
            let path = if mode == Some("interactive") {
                format!("/api/sessions/{}/interactive-shares/{}", pct_encode(arg_str(args, 1)), pct_encode(share_id))
            } else {
                format!("/api/sessions/{}/shares/{}", pct_encode(arg_str(args, 1)), pct_encode(share_id))
            };
            state.hub_json(pid, Method::DELETE, &path, None, HubAuthMode::Bearer).await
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
        "queue:list" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/queue", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "queue:update" => {
            let body = json!({
                "prompt": arg_str(args, 2),
                "chat_references": arg_val(args, 3),
                "client_capabilities": arg_val(args, 4),
                "team_references": arg_val(args, 5),
                "expected_message_revision": arg_val(args, 6),
            });
            state.hub_json(None, Method::PATCH, &format!("/api/sessions/{}/queue/{}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(body), HubAuthMode::Bearer).await
        }
        "queue:remove" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/queue/{}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await,
        "queue:skip-cross-chat-delivery" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/queue/{}/skip-cross-chat-delivery", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await,
        "queue:move" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/queue/{}/move", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(json!({ "direction": arg_str(args, 2), "expected_adjacent_queued_id": arg_val(args, 3) })), HubAuthMode::Bearer).await,
        "queue:run-now" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/queue/{}/run-now", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(json!({})), HubAuthMode::Bearer).await,

        "jobs:list" => {
            let resp = state.hub_json(None, Method::GET, "/api/jobs", None, HubAuthMode::Bearer).await?;
            Ok(resp.get("jobs").cloned().unwrap_or_else(|| json!([])))
        }
        "jobs:runs" => {
            let q = build_query(&[
                ("before_seq", arg_u64(args, 2).map(|n| n.to_string())),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
                ("timeline_group_id", arg_opt_str(args, 4).map(String::from)),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/jobs/{}/runs{q}", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "jobs:create" => state.hub_json(None, Method::POST, "/api/jobs", Some(arg_val(args, 0)), HubAuthMode::Bearer).await,
        "jobs:update" => state.hub_json(None, Method::PATCH, &format!("/api/jobs/{}", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "jobs:remove" => state.hub_json(None, Method::DELETE, &format!("/api/jobs/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "jobs:run" => state.hub_json(None, Method::POST, &format!("/api/jobs/{}/run", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,

        // ── Providers (Codex, Claude, Gemini, Cursor) ───────────────────────────────────────
        "codex:server-goals:get" => state.hub_json(None, Method::GET, "/api/admin/codex/goals", None, HubAuthMode::NativeAdmin).await,
        "codex:server-goals:set" => state.hub_json(None, Method::PUT, "/api/admin/codex/goals", Some(json!({ "enabled": arg_bool(args, 0) })), HubAuthMode::NativeAdmin).await,
        "codex:auth:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/auth", None, HubAuthMode::NativeAdmin).await,
        "codex:provider:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/provider", None, HubAuthMode::NativeAdmin).await,
        "codex:provider:models" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[("session_id", arg_opt_str(args, 1).map(String::from))]);
            state.hub_json(pid, Method::GET, &format!("/api/admin/codex/provider/models{q}"), None, HubAuthMode::NativeAdmin).await
        }
        "codex:provider:test" => state.hub_json(scope_profile_id(args, 0), Method::POST, "/api/admin/codex/provider/test", Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await,
        "codex:provider:test-model" => state.hub_json(scope_profile_id(args, 0), Method::POST, "/api/admin/codex/provider/test-model", Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await,
        "codex:provider:set" => state.hub_json(scope_profile_id(args, 0), Method::PUT, "/api/admin/codex/provider", Some(arg_val(args, 1)), HubAuthMode::NativeAdmin).await,
        "codex:provider:reset" => state.hub_json(scope_profile_id(args, 0), Method::DELETE, "/api/admin/codex/provider", None, HubAuthMode::NativeAdmin).await,
        "codex:server-subagents:get" => state.hub_json(scope_profile_id(args, 0), Method::GET, "/api/admin/codex/subagents", None, HubAuthMode::NativeAdmin).await,
        "codex:server-subagents:set" => state.hub_json(scope_profile_id(args, 0), Method::PUT, "/api/admin/codex/subagents", Some(json!({ "max_threads": arg_val(args, 1) })), HubAuthMode::NativeAdmin).await,
        "codex:runtime" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/runtime", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:thread:load" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/load", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:interaction:resolve" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/interactions/{}/resolve", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await,
        "codex:goal:get" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/codex/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:compact" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/compact", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:rollback" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/rollback", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:review" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/review", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:shell" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/shell", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:kill-writers" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/kill-writers", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "codex:background-terminals" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/codex/background-terminals", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "codex:background-terminal:terminate" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/background-terminals/terminate", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "codex:background-terminals:clean" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/codex/background-terminals/clean", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,

        "claude:runtime" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/claude/runtime", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "claude:token:set" => state.hub_json(scope_profile_id(args, 0), Method::PUT, "/api/admin/claude/token", Some(json!({ "token": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await,
        "claude:goal:set" => state.hub_json(None, Method::PUT, &format!("/api/sessions/{}/claude/goal", pct_encode(arg_str(args, 0))), Some(json!({ "condition": arg_str(args, 1) })), HubAuthMode::NativeAdmin).await,
        "claude:goal:clear" => state.hub_json(None, Method::DELETE, &format!("/api/sessions/{}/claude/goal", pct_encode(arg_str(args, 0))), None, HubAuthMode::NativeAdmin).await,
        "claude:context-usage:refresh" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/context-usage/refresh", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:compact" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/compact", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:send-held-now" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/send-now", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "claude:mcp" => state.hub_json(None, Method::GET, &format!("/api/sessions/{}/claude/mcp", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "claude:mcp:control" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/mcp", pct_encode(arg_str(args, 0))), Some(arg_val(args, 1)), HubAuthMode::Bearer).await,
        "claude:interaction:resolve" => state.hub_json(None, Method::POST, &format!("/api/sessions/{}/claude/interactions/{}/resolve", pct_encode(arg_str(args, 0)), pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await,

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
            state.hub_json(None, Method::GET, &format!("/api/runtime/catalog{q}"), None, HubAuthMode::Bearer).await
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
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/processes/log{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "tmux:list" => {
            let q = if arg_bool(args, 1) { "?include_all=true" } else { "" };
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/tmux{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "tmux:capture" => {
            let q = build_query(&[
                ("pane_id", arg_opt_str(args, 1).map(String::from)),
                ("lines", arg_u64(args, 2).map(|n| n.to_string())),
            ]);
            state.hub_json(None, Method::GET, &format!("/api/sessions/{}/tmux/capture{q}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await
        }
        "terminal:connect" => {
            let pid = arg_opt_str(args, 0).map(String::from).unwrap_or_else(|| state.active_profile_id());
            let gen = arg_u64(args, 1).unwrap_or_else(|| state.profile_generation());
            let sid = arg_str(args, 2).to_string();
            let opts = args.get(3).cloned();
            state.connect_terminal(pid, gen, sid, opts).await
        }
        "terminal:write" => {
            state.write_terminal(arg_str(args, 0), arg_str(args, 2), arg_str(args, 3).to_string());
            Ok(Value::Null)
        }
        "terminal:resize" => {
            state.resize_terminal(
                arg_str(args, 0),
                arg_str(args, 2),
                arg_u64(args, 3).unwrap_or(120) as u16,
                arg_u64(args, 4).unwrap_or(32) as u16,
            );
            Ok(Value::Null)
        }
        "terminal:disconnect" => {
            state.disconnect_terminal(arg_str(args, 0), arg_str(args, 2));
            Ok(json!(true))
        }
        "terminal:windows" => {
            let pid = arg_opt_str(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/terminal/windows", pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "ports:list" => Ok(serde_json::to_value(state.list_ports())?),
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
            let pid = arg_opt_str(args, 0).unwrap_or("");
            let gen = arg_u64(args, 1).unwrap_or_else(|| state.profile_generation());
            state.stop_port_forward(pid, gen, arg_str(args, 2), arg_u64(args, 3).unwrap_or(0) as u16);
            Ok(json!(true))
        }

        // ── Collab: Agent Routes, Cross-Server, Group Chats, Mailbox, Digest & Team Hub ─────
        "agent-routes:list" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/agent-routes", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "agent-routes:search" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("q", arg_opt_str(args, 1).map(String::from)),
                ("exclude_session_id", arg_opt_str(args, 2).map(String::from)),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/agent-routes/targets{q}"), None, HubAuthMode::Bearer).await
        }
        "agent-routes:create" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/sessions/{}/agent-routes", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "agent-routes:update" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::PATCH, &format!("/api/sessions/{}/agent-routes/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), Some(arg_val(args, 3)), HubAuthMode::Bearer).await
        }
        "agent-routes:remove" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[("expected_revision", arg_u64(args, 3).map(|n| n.to_string()))]);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/agent-routes/{}{q}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "agent-team-mail-routes:list" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/team-mail-routes", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "agent-team-mail-routes:remove" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/team-mail-routes/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "cross-server:chats" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, "/api/cross-server/chats", None, HubAuthMode::Bearer).await
        }
        "cross-server:pair" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, "/api/cross-server/pairs", Some(arg_val(args, 1)), HubAuthMode::Bearer).await
        }
        "cross-server:create-chat" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, "/api/cross-server/chats", Some(arg_val(args, 1)), HubAuthMode::Bearer).await
        }
        "group-chats:list" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, "/api/group-chats", None, HubAuthMode::Bearer).await
        }
        "group-chats:create" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, "/api/group-chats", Some(arg_val(args, 1)), HubAuthMode::Bearer).await
        }
        "group-chats:get" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::GET, &format!("/api/group-chats/{}", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "group-chats:update" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::PATCH, &format!("/api/group-chats/{}", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "group-chats:delete" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/group-chats/{}", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "group-chats:members:add" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/group-chats/{}/members", pct_encode(arg_str(args, 1))), Some(json!({ "members": arg_val(args, 2) })), HubAuthMode::Bearer).await
        }
        "group-chats:members:remove" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/group-chats/{}/members", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "group-chats:messages:send" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/group-chats/{}/messages", pct_encode(arg_str(args, 1))), Some(arg_val(args, 2)), HubAuthMode::Bearer).await
        }
        "group-chats:stop" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/group-chats/{}/stop", pct_encode(arg_str(args, 1))), Some(json!({})), HubAuthMode::Bearer).await
        }
        "group-chats:read" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::POST, &format!("/api/group-chats/{}/read", pct_encode(arg_str(args, 1))), Some(json!({ "seq": arg_val(args, 2) })), HubAuthMode::Bearer).await
        }
        "group-chats:subscribe" => {
            state.subscribe_group_ws(arg_str(args, 1).to_string(), arg_u64(args, 2));
            Ok(json!(true))
        }
        "group-chats:unsubscribe" => {
            state.unsubscribe_group_ws(arg_str(args, 0));
            Ok(json!(true))
        }
        "handoffs:get" => state.hub_json(None, Method::GET, &format!("/api/handoffs/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "handoffs:cancel" => state.hub_json(None, Method::POST, &format!("/api/handoffs/{}/cancel", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "chat-inbox:list" => {
            let pid = scope_profile_id(args, 0);
            let q = build_query(&[
                ("cursor", arg_opt_str(args, 2).map(String::from)),
                ("limit", arg_u64(args, 3).map(|n| n.to_string())),
            ]);
            state.hub_json(pid, Method::GET, &format!("/api/sessions/{}/inbox{q}", pct_encode(arg_str(args, 1))), None, HubAuthMode::Bearer).await
        }
        "chat-inbox:remove" => {
            let pid = scope_profile_id(args, 0);
            state.hub_json(pid, Method::DELETE, &format!("/api/sessions/{}/inbox/{}", pct_encode(arg_str(args, 1)), pct_encode(arg_str(args, 2))), None, HubAuthMode::Bearer).await
        }
        "exchanges:get" => state.hub_json(None, Method::GET, &format!("/api/exchanges/{}", pct_encode(arg_str(args, 0))), None, HubAuthMode::Bearer).await,
        "exchanges:cancel" => state.hub_json(None, Method::POST, &format!("/api/exchanges/{}/cancel", pct_encode(arg_str(args, 0))), Some(json!({})), HubAuthMode::Bearer).await,
        "digest:preview" => state.hub_json(None, Method::POST, "/api/digest/preview", Some(arg_val(args, 0)), HubAuthMode::Bearer).await,
        "digest:send" => state.hub_json(None, Method::POST, "/api/digest/send", Some(arg_val(args, 0)), HubAuthMode::Bearer).await,
        "team:mail-hints:acknowledge-page" | "team:mail-hints:acknowledge-bulletin" => Ok(Value::Null),

        // ── Team Hub, Team Network & Secure Peer (all 75 channels) ──────────────────────────
        _ if channel.starts_with("team-hub:") => {
            state.team_hub.dispatch(state, channel, args).await
        }

        _ => Err(anyhow!("Unsupported IPC channel: {channel}")),
    }
}
