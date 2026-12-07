//! Full Team Hub, Team Network, and Secure Peer client + state manager for
//! `agentsdock-desktop-host`, matching `electron/src/main/team-hub-client.ts`,
//! `team-hub-service.ts`, and `ipc.ts` (all 75 `team-hub:*` channels).

use crate::state::{pct_encode, DesktopHostState, HubAuthMode};
use anyhow::{anyhow, Result};
use parking_lot::RwLock;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTeamHubBinding {
    pub profile_id: String,
    pub hub_url: String,
    #[serde(default)]
    pub hub_identity: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub host_server_identity: Option<String>,
    #[serde(default)]
    pub designated_host: bool,
    #[serde(default)]
    pub server_managed: bool,
    #[serde(default = "default_true")]
    pub background_reconnect_allowed: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default)]
struct ActiveTeamRuntime {
    runtime_profile_id: Option<String>,
    connection_state: String,
    hub_url: Option<String>,
    hub_identity: Option<String>,
    transport: Option<String>,
    connection_id: Option<String>,
    host_server_identity: Option<String>,
    designated_host: bool,
    server_managed: bool,
    peer_authenticated: bool,
    uses_server_proxy: bool,
    server_session_base_path: Option<String>,
    server_name: Option<String>,
    authenticated: bool,
    bootstrap_required: bool,
    health_checked: bool,
    principal: Option<Value>,
    session: Option<Value>,
    teams: Vec<Value>,
    capabilities: Option<Value>,
    health_schema_version: Option<u64>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    routes: Vec<Value>,
    error: Option<String>,
    availability_message: Option<String>,
}

pub struct TeamHubManager {
    user_data_dir: PathBuf,
    http: reqwest::Client,
    bindings: RwLock<HashMap<String, PersistedTeamHubBinding>>,
    runtime: RwLock<ActiveTeamRuntime>,
    generation: AtomicU64,
    wait_seq: AtomicU64,
    wait_cancels: RwLock<HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>,
}

impl TeamHubManager {
    pub fn new(user_data_dir: PathBuf, http: reqwest::Client) -> Arc<Self> {
        let bindings = load_bindings(&user_data_dir);
        Arc::new(Self {
            user_data_dir,
            http,
            bindings: RwLock::new(bindings),
            runtime: RwLock::new(ActiveTeamRuntime {
                connection_state: "disconnected".to_string(),
                ..Default::default()
            }),
            generation: AtomicU64::new(1),
            wait_seq: AtomicU64::new(1),
            wait_cancels: RwLock::new(HashMap::new()),
        })
    }

    /// Resets in-memory Team Hub runtime state and cancels any active pairing
    /// completion waiters so credentials/sessions cannot bleed across profiles.
    pub fn reset_runtime_for_profile_switch(&self) {
        {
            let mut rt = self.runtime.write();
            *rt = ActiveTeamRuntime {
                connection_state: "disconnected".to_string(),
                ..Default::default()
            };
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        let cancels: Vec<tokio::sync::watch::Sender<bool>> = {
            let mut map = self.wait_cancels.write();
            map.drain().map(|(_, (_, tx))| tx).collect()
        };
        for tx in cancels {
            let _ = tx.send(true);
        }
    }

    fn ensure_runtime_profile(&self, active_profile_id: &str) {
        let mismatch = {
            let rt = self.runtime.read();
            rt.runtime_profile_id
                .as_deref()
                .is_some_and(|pid| pid != active_profile_id)
        };
        if mismatch {
            self.reset_runtime_for_profile_switch();
        }
    }

    /// Resolves a cached Team attachment file path and optional MIME type from its
    /// `.meta.json` sidecar, preferring the profile-scoped cache directory with a
    /// safe fallback to the legacy cache layout. Rejects any path traversal.
    pub fn resolve_cached_attachment(
        &self,
        profile_id: Option<&str>,
        team_id: &str,
        attachment_id: &str,
    ) -> Option<(PathBuf, Option<String>)> {
        if !is_safe_attachment_segment(team_id) || !is_safe_attachment_segment(attachment_id) {
            return None;
        }
        let safe_t = sanitize_key(team_id);
        let safe_a = sanitize_key(attachment_id);
        let root = self.user_data_dir.join("team-attachments");
        if let Some(pid) = profile_id.filter(|s| !s.is_empty()) {
            let scoped = root
                .join(attachment_scope_hash(pid))
                .join(&safe_t)
                .join(&safe_a);
            if scoped.is_file() {
                let mime = read_attachment_sidecar_media_type(&scoped);
                return Some((scoped, mime));
            }
        }
        let legacy = root.join(&safe_t).join(&safe_a);
        if legacy.is_file() {
            let mime = read_attachment_sidecar_media_type(&legacy);
            return Some((legacy, mime));
        }
        None
    }

    fn persist_bindings(&self) {
        let path = self.user_data_dir.join("team-hub-bindings.json");
        let map = self.bindings.read().clone();
        if let Ok(bytes) = serde_json::to_vec_pretty(&map) {
            let _ = std::fs::write(&path, bytes);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn status(&self, state: &DesktopHostState) -> Value {
        let profile = state.active_profile().ok();
        let pid = profile
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_else(|| "team-hub-unbound".to_string());
        self.ensure_runtime_profile(&pid);
        let saved = self.bindings.read().get(&pid).cloned();
        let rt = self.runtime.read();
        let auth_mode = if rt.authenticated {
            if rt.server_managed {
                Some("server")
            } else if rt.peer_authenticated || rt.connection_id.is_some() {
                Some("paired_node")
            } else {
                Some("human")
            }
        } else {
            None
        };
        let server_name = rt
            .server_name
            .clone()
            .or_else(|| {
                state.get_runtime_health(&pid).and_then(|h| {
                    non_empty_str(&h, &["server_name", "serverName"]).map(String::from)
                })
            })
            .or_else(|| profile.as_ref().map(|p| p.name.clone()));
        let hide_stale_binding = rt.connection_state == "unavailable" && !rt.designated_host;
        let hub_url = rt.hub_url.clone().or_else(|| {
            if hide_stale_binding {
                None
            } else {
                saved.as_ref().map(|b| b.hub_url.clone())
            }
        });
        let hub_identity = rt.hub_identity.clone().or_else(|| {
            if hide_stale_binding {
                None
            } else {
                saved.as_ref().and_then(|b| b.hub_identity.clone())
            }
        });
        let transport = rt.transport.clone().or_else(|| {
            if hide_stale_binding {
                None
            } else {
                saved.as_ref().and_then(|b| b.transport.clone())
            }
        });
        let mut obj = json!({
            "version": 1,
            "profileId": pid,
            "profileGeneration": state.profile_generation(),
            "serverIdentity": profile.as_ref().and_then(|p| p.server_identity.clone()),
            "serverName": server_name,
            "serverUrl": profile.as_ref().map(|p| p.server_url.clone()),
            "generation": self.generation.load(Ordering::SeqCst),
            "hubUrl": hub_url,
            "hubIdentity": hub_identity,
            "savedHubIdentity": saved.as_ref().and_then(|b| b.hub_identity.clone()),
            "transport": transport,
            "routes": rt.routes,
            "designatedHost": rt.designated_host,
            "availabilityMessage": rt.availability_message,
            "availabilityAction": Value::Null,
            "canForgetBinding": saved.is_some() && !rt.peer_authenticated,
            "serverManaged": rt.server_managed,
            "backgroundReconnectAllowed": saved.as_ref().map(|b| b.background_reconnect_allowed).unwrap_or(true),
            "connectionState": rt.connection_state,
            "authenticated": rt.authenticated,
            "bootstrapRequired": rt.bootstrap_required,
            "principal": rt.principal,
            "session": rt.session,
            "error": rt.error,
        });
        if let Some(m) = auth_mode {
            obj["authenticationMode"] = json!(m);
        }
        if let Some(cid) = &rt.connection_id {
            obj["connectionId"] = json!(cid);
        }
        if let Some(hsi) = &rt.host_server_identity {
            obj["hostServerIdentity"] = json!(hsi);
        }
        obj
    }

    pub fn dispatch_availability(&self) -> Value {
        json!({
            "available": false,
            "reason": "Dispatch requires a scoped capability and an enrolled node connector. Passive posts never wake an agent.",
        })
    }

    fn current_scope(&self, state: &DesktopHostState, caller_scope: &Value) -> Value {
        let profile = caller_scope
            .get("profileId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .and_then(|id| state.profile_by_id(id))
            .or_else(|| state.active_profile().ok());
        let pid = caller_scope
            .get("profileId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| profile.as_ref().map(|p| p.id.clone()))
            .unwrap_or_else(|| "team-hub-unbound".to_string());
        let profile_generation = caller_scope
            .get("profileGeneration")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| state.profile_generation());
        let server_identity = caller_scope
            .get("serverIdentity")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| profile.as_ref().and_then(|p| p.server_identity.clone()))
            .or_else(|| {
                state
                    .get_runtime_health(&pid)
                    .and_then(|h| h.get("server_identity").and_then(|v| v.as_str()).map(String::from))
            })
            .unwrap_or_default();
        self.ensure_runtime_profile(&pid);
        let rt = self.runtime.read();
        let saved = self.bindings.read().get(&pid).cloned();
        let hub_identity = rt
            .hub_identity
            .clone()
            .or_else(|| saved.as_ref().and_then(|b| b.hub_identity.clone()));
        let mut scope = json!({
            "profileId": pid,
            "profileGeneration": profile_generation,
            "serverIdentity": server_identity,
            "generation": self.generation.load(Ordering::SeqCst),
            "hubIdentity": hub_identity,
        });
        if let Some(cid) = &rt.connection_id {
            scope["connectionId"] = json!(cid);
        }
        if let Some(hsi) = &rt.host_server_identity {
            scope["hostServerIdentity"] = json!(hsi);
        }
        scope
    }

    async fn resolve_server_fence(
        &self,
        state: &DesktopHostState,
        scope: &Value,
    ) -> Result<ServerFenceContext> {
        let pid_override = scope
            .get("profileId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let profile = pid_override
            .as_deref()
            .and_then(|id| state.profile_by_id(id))
            .or_else(|| state.active_profile().ok());
        let profile_id = pid_override
            .clone()
            .or_else(|| profile.as_ref().map(|p| p.id.clone()))
            .unwrap_or_else(|| "team-hub-unbound".to_string());
        let profile_generation = scope
            .get("profileGeneration")
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| state.profile_generation());
        let mut health = state.get_runtime_health(&profile_id);
        let has_both = health.as_ref().is_some_and(|h| {
            h.get("server_identity")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
                && h.get("server_instance_id")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
        });
        if !has_both {
            if let Ok(fresh) = state
                .hub_json(
                    pid_override.as_deref(),
                    Method::GET,
                    "/api/health",
                    None,
                    HubAuthMode::Bearer,
                )
                .await
            {
                state.set_runtime_health(&profile_id, fresh.clone());
                health = Some(fresh);
            }
        }
        let server_name = {
            let rt_name = self.runtime.read().server_name.clone();
            rt_name
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    health
                        .as_ref()
                        .and_then(|h| non_empty_str(h, &["server_name", "serverName"]))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    profile
                        .as_ref()
                        .map(|p| p.name.clone())
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_else(|| "AgentsServer".to_string())
        };
        let server_identity = health
            .as_ref()
            .and_then(|h| h.get("server_identity").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                scope
                    .get("serverIdentity")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            })
            .or_else(|| profile.as_ref().and_then(|p| p.server_identity.clone()))
            .unwrap_or_default();
        let server_instance_id = health
            .as_ref()
            .and_then(|h| h.get("server_instance_id").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_default();
        let health_caps = health.as_ref().and_then(|h| h.get("capabilities"));
        let endpoint_update_available =
            secure_peer_endpoint_update_available(health_caps.and_then(|c| c.get("secure_peer_v1")));
        let auto_completion_available = automatic_pairing_completion_available(
            health_caps.and_then(|c| c.get("automatic_pairing_completion_v1")),
        );

        Ok(ServerFenceContext {
            pid_override,
            profile_id,
            profile_generation,
            server_identity,
            server_instance_id,
            server_name,
            endpoint_update_available,
            auto_completion_available,
        })
    }

    async fn configure_server_role(
        &self,
        state: &Arc<DesktopHostState>,
        scope: &Value,
        input: &Value,
    ) -> Result<Value> {
        let fence = self.resolve_server_fence(state, scope).await?;
        self.ensure_runtime_profile(&fence.profile_id);
        let role = input
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("host");
        let path = if role == "host" {
            "/api/admin/team-hub/host/enable"
        } else {
            "/api/admin/team-hub/host/disable"
        };
        let body = build_server_role_configure_body(input, &fence);
        let resp = state
            .hub_json(
                fence.pid_override.as_deref(),
                Method::POST,
                path,
                Some(body),
                HubAuthMode::NativeAdmin,
            )
            .await?;
        let refreshed_health = state
            .hub_json(
                fence.pid_override.as_deref(),
                Method::GET,
                "/api/health",
                None,
                HubAuthMode::Bearer,
            )
            .await
            .ok();
        if let Some(fresh) = &refreshed_health {
            state.set_runtime_health(&fence.profile_id, fresh.clone());
        }
        let confirmed_server_name = non_empty_str(&resp, &["server_name", "serverName"])
            .or_else(|| {
                let th = extract_host_team_hub_info(&resp);
                non_empty_str(th, &["server_name", "serverName"])
            })
            .or_else(|| {
                refreshed_health
                    .as_ref()
                    .and_then(|h| non_empty_str(h, &["server_name", "serverName"]))
            })
            .or_else(|| non_empty_str(input, &["serverName", "server_name"]))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if role != "host" {
            {
                let mut rt = self.runtime.write();
                rt.runtime_profile_id = Some(fence.profile_id.clone());
                rt.designated_host = false;
                rt.server_managed = false;
                rt.peer_authenticated = false;
                rt.uses_server_proxy = false;
                rt.server_session_base_path = None;
                rt.authenticated = false;
                rt.bootstrap_required = false;
                rt.hub_url = None;
                rt.hub_identity = None;
                rt.transport = None;
                rt.connection_id = None;
                rt.host_server_identity = None;
                rt.access_token = None;
                rt.refresh_token = None;
                rt.principal = None;
                rt.session = None;
                rt.teams.clear();
                rt.routes.clear();
                rt.connection_state = "unavailable".to_string();
                rt.error = None;
                if let Some(sn) = confirmed_server_name.clone() {
                    rt.server_name = Some(sn);
                }
            }
            {
                let mut map = self.bindings.write();
                if map
                    .get(&fence.profile_id)
                    .is_some_and(|b| b.connection_id.is_none())
                {
                    map.remove(&fence.profile_id);
                    drop(map);
                    self.persist_bindings();
                }
            }
        } else if let Some(sn) = confirmed_server_name.clone() {
            let mut rt = self.runtime.write();
            rt.runtime_profile_id = Some(fence.profile_id.clone());
            rt.server_name = Some(sn);
        }

        let _ = self.connect(state, &json!({})).await;
        if let Some(sn) = confirmed_server_name {
            let mut rt = self.runtime.write();
            if rt.server_name.is_none() {
                rt.server_name = Some(sn);
            }
        }
        if role != "host" {
            let mut rt = self.runtime.write();
            if !rt.peer_authenticated {
                rt.designated_host = false;
                if !rt.authenticated {
                    rt.connection_state = "unavailable".to_string();
                }
            }
        }
        Ok(self.status(state))
    }

    fn resolve_team_base(
        &self,
        state: &DesktopHostState,
        explicit_url: Option<&str>,
    ) -> Result<(String, Option<String>, Option<String>, bool)> {
        if let Some(u) = explicit_url.filter(|s| !s.trim().is_empty()) {
            let clean = u.trim_end_matches('/').to_string();
            let proxy = base_url_uses_server_proxy(&clean);
            return Ok((clean, None, None, proxy));
        }
        let p = state.active_profile()?;
        self.ensure_runtime_profile(&p.id);
        let rt = self.runtime.read();
        if let Some(u) = &rt.hub_url {
            let clean = u.trim_end_matches('/').to_string();
            let proxy = rt.uses_server_proxy
                || rt.server_managed
                || rt.peer_authenticated
                || base_url_uses_server_proxy(&clean);
            return Ok((clean, rt.access_token.clone(), rt.connection_id.clone(), proxy));
        }
        drop(rt);
        if let Some(b) = self.bindings.read().get(&p.id) {
            let clean = b.hub_url.trim_end_matches('/').to_string();
            let proxy = b.server_managed || base_url_uses_server_proxy(&clean);
            return Ok((clean, b.access_token.clone(), b.connection_id.clone(), proxy));
        }
        Ok((
            format!("{}/api/team-hub", p.server_url.trim_end_matches('/')),
            None,
            None,
            false,
        ))
    }

    fn apply_team_auth_headers(
        &self,
        state: &DesktopHostState,
        mut req: reqwest::RequestBuilder,
        access_token: Option<&str>,
        uses_server_proxy: bool,
        require_auth: bool,
    ) -> reqwest::RequestBuilder {
        if uses_server_proxy {
            if let Ok(p) = state.active_profile() {
                let tok = p.access_token.trim();
                if !tok.is_empty() {
                    req = req.header("X-AgentsDock-Token", tok);
                }
            }
            return req;
        }
        if require_auth {
            if let Some(tok) = access_token.filter(|s| !s.is_empty()) {
                req = req.header("Authorization", format!("Bearer {tok}"));
            } else if let Ok(p) = state.active_profile() {
                let tok = p.access_token.trim();
                if !tok.is_empty() {
                    req = req.header("X-AgentsDock-Token", tok);
                }
            }
        }
        req
    }

    async fn team_request_with_status(
        &self,
        state: &DesktopHostState,
        method: Method,
        path: &str,
        body: Option<Value>,
        extra_headers: &[(&str, String)],
        require_auth: bool,
    ) -> Result<(u16, Value)> {
        let (base_url, access_token, _conn_id, uses_server_proxy) =
            self.resolve_team_base(state, None)?;
        let url = format!("{base_url}{path}");
        let mut req = self.http.request(method, &url).header("Accept", "application/json");
        req = self.apply_team_auth_headers(
            state,
            req,
            access_token.as_deref(),
            uses_server_proxy,
            require_auth,
        );
        for (k, v) in extra_headers {
            req = req.header(*k, v.as_str());
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| anyhow!("Team Hub unreachable: {e}"))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed = if text.trim().is_empty() {
            if (200..300).contains(&status) {
                json!({ "ok": true })
            } else {
                Value::Null
            }
        } else {
            serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text))
        };
        Ok((status, parsed))
    }

    async fn team_request(
        &self,
        state: &DesktopHostState,
        method: Method,
        path: &str,
        body: Option<Value>,
        extra_headers: &[(&str, String)],
        require_auth: bool,
    ) -> Result<Value> {
        let (status, parsed) = self
            .team_request_with_status(state, method, path, body, extra_headers, require_auth)
            .await?;
        if !(200..300).contains(&status) {
            let msg = parsed
                .get("message")
                .or_else(|| parsed.get("detail"))
                .or_else(|| parsed.get("error").and_then(|e| e.get("message").or(Some(e))))
                .and_then(|s| s.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("Team Hub HTTP {status} ({path})"));
            return Err(anyhow!(msg));
        }
        Ok(parsed)
    }

    async fn fetch_proxy_session(
        &self,
        state: &DesktopHostState,
        hub_url: &str,
        session_path: &str,
    ) -> Result<Value> {
        let url = format!("{hub_url}{session_path}");
        let req = self.apply_team_auth_headers(
            state,
            self.http.get(&url).header("Accept", "application/json"),
            None,
            true,
            true,
        );
        let mut resp = req
            .send()
            .await
            .map_err(|e| anyhow!("Team Hub session failed: {e}"))?;
        if resp.status().as_u16() == 405 {
            let post_req = self.apply_team_auth_headers(
                state,
                self.http.post(&url).header("Accept", "application/json"),
                None,
                true,
                true,
            );
            resp = post_req
                .send()
                .await
                .map_err(|e| anyhow!("Team Hub session failed: {e}"))?;
        }
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text));
        if !(200..300).contains(&status) {
            let msg = parsed
                .get("message")
                .or_else(|| parsed.get("detail"))
                .or_else(|| parsed.get("error").and_then(|e| e.get("message").or(Some(e))))
                .and_then(|s| s.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("Team Hub session failed (HTTP {status})"));
            return Err(anyhow!(msg));
        }
        Ok(parsed)
    }

    async fn download_attachment_bytes(
        &self,
        state: &DesktopHostState,
        url: &str,
        access_token: Option<&str>,
        uses_server_proxy: bool,
        declared_size: Option<usize>,
    ) -> Result<Vec<u8>> {
        if let Some(total) = declared_size.filter(|&n| n > MAX_DOWNLOAD_CHUNK_BYTES) {
            let mut out = Vec::with_capacity(total);
            let mut offset = 0usize;
            while offset < total {
                let end_inclusive = (offset + MAX_DOWNLOAD_CHUNK_BYTES).min(total) - 1;
                let req = self.apply_team_auth_headers(
                    state,
                    self.http
                        .get(url)
                        .header("Range", format!("bytes={offset}-{end_inclusive}")),
                    access_token,
                    uses_server_proxy,
                    true,
                );
                let resp = req
                    .send()
                    .await
                    .map_err(|e| anyhow!("Attachment download failed: {e}"))?;
                let status = resp.status();
                if status == reqwest::StatusCode::OK && offset == 0 {
                    let full = resp.bytes().await?;
                    return Ok(full.to_vec());
                }
                if !status.is_success() {
                    return Err(anyhow!("Attachment download failed ({status})"));
                }
                let chunk = resp.bytes().await?;
                if chunk.is_empty() {
                    return Err(anyhow!("Attachment download truncated at byte {offset}"));
                }
                out.extend_from_slice(&chunk);
                offset += chunk.len();
            }
            return Ok(out);
        }

        let req = self.apply_team_auth_headers(
            state,
            self.http.get(url),
            access_token,
            uses_server_proxy,
            true,
        );
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow!("Attachment download failed: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("Attachment download failed ({status})"));
        }
        let content_range_total = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total);
        let first = resp.bytes().await?;
        let mut out = first.to_vec();
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            if let Some(total) = content_range_total.or(declared_size) {
                while out.len() < total {
                    let offset = out.len();
                    let end_inclusive = (offset + MAX_DOWNLOAD_CHUNK_BYTES).min(total) - 1;
                    let next_req = self.apply_team_auth_headers(
                        state,
                        self.http
                            .get(url)
                            .header("Range", format!("bytes={offset}-{end_inclusive}")),
                        access_token,
                        uses_server_proxy,
                        true,
                    );
                    let next_resp = next_req
                        .send()
                        .await
                        .map_err(|e| anyhow!("Attachment download failed: {e}"))?;
                    if !next_resp.status().is_success() {
                        return Err(anyhow!(
                            "Attachment download failed ({})",
                            next_resp.status()
                        ));
                    }
                    let chunk = next_resp.bytes().await?;
                    if chunk.is_empty() {
                        return Err(anyhow!("Attachment download truncated at byte {offset}"));
                    }
                    out.extend_from_slice(&chunk);
                }
            }
        }
        Ok(out)
    }

    pub async fn connect(&self, state: &Arc<DesktopHostState>, input: &Value) -> Value {
        let profile = match state.active_profile() {
            Ok(p) => p,
            Err(e) => {
                {
                    let mut rt = self.runtime.write();
                    rt.connection_state = "unavailable".to_string();
                    rt.error = Some(e.to_string());
                }
                return self.status(state);
            }
        };
        self.ensure_runtime_profile(&profile.id);
        let explicit_url = input
            .get("hubUrl")
            .or_else(|| input.get("url"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        let preferred_transport = input
            .get("preferredTransport")
            .or_else(|| input.get("transport"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        // Discover Team Hub host config from active AgentsServer if no explicit URL provided.
        let mut discovered_url = explicit_url.clone();
        let mut designated_host = false;
        let mut transport = "loopback".to_string();
        let mut server_session_base_path: Option<String> = None;
        let mut connection_id: Option<String> = None;
        let mut host_server_identity: Option<String> = None;
        let mut discovered_hub_id: Option<String> = None;
        let mut discovered_server_name: Option<String> = None;
        let mut discovered_routes: Vec<Value> = Vec::new();
        let mut availability_message: Option<String> = None;
        let mut host_info_fetched = false;
        let mut host_explicitly_unavailable = false;

        if discovered_url.is_none() {
            if let Ok(host_info) = state
                .hub_json(None, Method::GET, "/api/admin/team-hub/host", None, HubAuthMode::NativeAdmin)
                .await
            {
                host_info_fetched = true;
                let th = extract_host_team_hub_info(&host_info);
                discovered_server_name = non_empty_str(&host_info, &["server_name", "serverName"])
                    .or_else(|| non_empty_str(th, &["server_name", "serverName"]))
                    .map(String::from);
                discovered_hub_id = non_empty_str(th, &["hub_id", "hubId", "hubIdentity"])
                    .or_else(|| non_empty_str(&host_info, &["hub_id", "hubId", "hubIdentity"]))
                    .map(String::from);
                host_server_identity =
                    non_empty_str(th, &["host_server_identity", "hostServerIdentity"])
                        .or_else(|| {
                            non_empty_str(&host_info, &["host_server_identity", "hostServerIdentity"])
                        })
                        .map(String::from);
                availability_message = non_empty_str(th, &["message"])
                    .or_else(|| non_empty_str(&host_info, &["message"]))
                    .map(String::from);
                discovered_routes = th
                    .get("routes")
                    .or_else(|| host_info.get("routes"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();

                let available = th
                    .get("available")
                    .and_then(|v| v.as_bool())
                    .or_else(|| host_info.get("available").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                let enabled = th
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .or_else(|| host_info.get("enabled").and_then(|v| v.as_bool()))
                    .unwrap_or(false)
                    || available;
                designated_host = th
                    .get("designated_host")
                    .or_else(|| th.get("designatedHost"))
                    .or_else(|| host_info.get("designated_host"))
                    .or_else(|| host_info.get("designatedHost"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                server_session_base_path =
                    non_empty_str(th, &["server_session_base_path", "serverSessionBasePath"])
                        .or_else(|| {
                            non_empty_str(
                                &host_info,
                                &["server_session_base_path", "serverSessionBasePath"],
                            )
                        })
                        .filter(|s| s.starts_with('/'))
                        .map(|s| s.trim_end_matches('/').to_string());

                let secure_peer_route = discovered_routes
                    .iter()
                    .find(|r| r.get("transport").and_then(|v| v.as_str()) == Some("secure_peer"));
                let host_transport = non_empty_str(th, &["transport"])
                    .or_else(|| non_empty_str(&host_info, &["transport"]));

                let server_base = profile.server_url.trim_end_matches('/');

                if let Some(ssbp) = server_session_base_path
                    .as_deref()
                    .filter(|_| preferred_transport != Some("secure_peer"))
                {
                    transport = host_transport.unwrap_or("loopback").to_string();
                    discovered_url = Some(format!("{server_base}{ssbp}"));
                } else if host_transport == Some("secure_peer")
                    || (!designated_host && secure_peer_route.is_some())
                {
                    transport = "secure_peer".to_string();
                    connection_id = non_empty_str(th, &["connection_id", "connectionId"])
                        .or_else(|| {
                            secure_peer_route
                                .and_then(|r| non_empty_str(r, &["connection_id", "connectionId"]))
                        })
                        .map(String::from);
                    if host_server_identity.is_none() {
                        host_server_identity = secure_peer_route
                            .and_then(|r| {
                                non_empty_str(r, &["host_server_identity", "hostServerIdentity"])
                            })
                            .map(String::from);
                    }
                    if discovered_hub_id.is_none() {
                        discovered_hub_id = secure_peer_route
                            .and_then(|r| non_empty_str(r, &["hub_id", "hubIdentity"]))
                            .map(String::from);
                    }
                    let route_base_path = non_empty_str(th, &["base_path", "basePath"])
                        .or_else(|| {
                            secure_peer_route
                                .and_then(|r| non_empty_str(r, &["base_path", "basePath"]))
                        })
                        .filter(|s| s.starts_with('/'))
                        .map(|s| s.trim_end_matches('/').to_string())
                        .or_else(|| {
                            connection_id
                                .as_ref()
                                .map(|cid| format!("/api/team-hub-secure/{cid}"))
                        });
                    if let Some(bp) = route_base_path {
                        discovered_url = Some(format!("{server_base}{bp}"));
                    }
                } else if enabled {
                    let eff_transport = host_transport.unwrap_or("loopback");
                    transport = eff_transport.to_string();
                    if eff_transport == "loopback" {
                        let base_path = non_empty_str(th, &["base_path", "basePath"])
                            .or_else(|| non_empty_str(&host_info, &["base_path", "basePath"]))
                            .filter(|s| s.starts_with('/'))
                            .unwrap_or("/api/team-hub");
                        discovered_url =
                            Some(format!("{server_base}{}", base_path.trim_end_matches('/')));
                    } else if let Some(u) = non_empty_str(th, &["hub_url", "hubUrl"])
                        .or_else(|| non_empty_str(&host_info, &["hub_url", "hubUrl"]))
                    {
                        discovered_url = Some(u.trim_end_matches('/').to_string());
                    } else {
                        discovered_url = Some(format!("{server_base}/api/team-hub"));
                    }
                } else if let Some(u) = non_empty_str(th, &["hub_url", "hubUrl"])
                    .or_else(|| non_empty_str(&host_info, &["hub_url", "hubUrl"]))
                {
                    discovered_url = Some(u.trim_end_matches('/').to_string());
                } else {
                    host_explicitly_unavailable = true;
                }
            }
        }
        if discovered_url.is_none() && !host_explicitly_unavailable {
            if let Some(saved) = self.bindings.read().get(&profile.id) {
                discovered_url = Some(saved.hub_url.clone());
                if let Some(t) = &saved.transport {
                    transport = t.clone();
                }
                if saved.server_managed && server_session_base_path.is_none() {
                    if saved.hub_url.contains("/api/team-hub-server") {
                        server_session_base_path = Some("/api/team-hub-server".to_string());
                    }
                }
                if connection_id.is_none() {
                    connection_id = saved.connection_id.clone();
                }
                if host_server_identity.is_none() {
                    host_server_identity = saved.host_server_identity.clone();
                }
                if !host_info_fetched {
                    designated_host = saved.designated_host;
                }
            }
        }
        let Some(hub_url) = discovered_url else {
            {
                let mut rt = self.runtime.write();
                rt.runtime_profile_id = Some(profile.id.clone());
                rt.connection_state = "unavailable".to_string();
                rt.designated_host = designated_host;
                rt.server_managed = false;
                rt.peer_authenticated = false;
                rt.uses_server_proxy = false;
                rt.server_session_base_path = None;
                rt.authenticated = false;
                rt.hub_url = None;
                rt.hub_identity = None;
                rt.connection_id = None;
                rt.host_server_identity = None;
                rt.routes = discovered_routes;
                if let Some(sn) = discovered_server_name {
                    rt.server_name = Some(sn);
                }
                rt.availability_message = availability_message
                    .or_else(|| Some("Team Hub is not enabled on this server.".to_string()));
                rt.error = None;
            }
            return self.status(state);
        };

        let uses_server_proxy = server_session_base_path.is_some()
            || transport == "secure_peer"
            || base_url_uses_server_proxy(&hub_url);
        let is_server_session =
            server_session_base_path.is_some() || hub_url.ends_with("/api/team-hub-server");
        let is_secure_peer =
            transport == "secure_peer" || hub_url.contains("/api/team-hub-secure/");

        // Probe /v1/health (sending X-AgentsDock-Token when routing through the server proxy).
        let health_url = format!("{hub_url}/v1/health");
        let health_req = self.apply_team_auth_headers(
            state,
            self.http.get(&health_url).header("Accept", "application/json"),
            None,
            uses_server_proxy,
            false,
        );
        let resp = match health_req.send().await {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            Ok(r) => {
                {
                    let mut rt = self.runtime.write();
                    rt.runtime_profile_id = Some(profile.id.clone());
                    rt.connection_state = "error".to_string();
                    rt.authenticated = false;
                    rt.error = Some(format!("Team Hub health failed ({})", r.status()));
                    if let Some(sn) = discovered_server_name {
                        rt.server_name = Some(sn);
                    }
                }
                return self.status(state);
            }
            Err(e) => {
                {
                    let mut rt = self.runtime.write();
                    rt.runtime_profile_id = Some(profile.id.clone());
                    rt.connection_state = "offline".to_string();
                    rt.authenticated = false;
                    rt.error = Some(format!("Team Hub unreachable: {e}"));
                    if let Some(sn) = discovered_server_name {
                        rt.server_name = Some(sn);
                    }
                }
                return self.status(state);
            }
        };
        let Some(health) = resp else {
            {
                let mut rt = self.runtime.write();
                rt.runtime_profile_id = Some(profile.id.clone());
                rt.connection_state = "error".to_string();
                rt.authenticated = false;
                rt.error = Some("Invalid Team Hub health payload".to_string());
            }
            return self.status(state);
        };

        let hub_identity = health
            .get("hub_id")
            .or_else(|| health.get("hubId"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or(discovered_hub_id);
        let bootstrap_required = health
            .get("bootstrap_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || health.get("bootstrapped").and_then(|v| v.as_bool()) == Some(false);
        let saved_token = self
            .bindings
            .read()
            .get(&profile.id)
            .and_then(|b| b.access_token.clone());
        let saved_refresh = self
            .bindings
            .read()
            .get(&profile.id)
            .and_then(|b| b.refresh_token.clone());
        let effective_routes = if discovered_routes.is_empty() {
            vec![json!({
                "transport": transport,
                "hubUrl": hub_url,
                "hubIdentity": hub_identity,
            })]
        } else {
            discovered_routes
        };

        {
            let mut rt = self.runtime.write();
            rt.runtime_profile_id = Some(profile.id.clone());
            rt.hub_url = Some(hub_url.clone());
            rt.hub_identity = hub_identity.clone();
            rt.transport = Some(transport.clone());
            rt.connection_id = connection_id.clone();
            rt.host_server_identity = host_server_identity.clone();
            rt.designated_host = designated_host;
            rt.server_managed = is_server_session;
            rt.peer_authenticated = false;
            rt.uses_server_proxy = uses_server_proxy;
            rt.server_session_base_path = server_session_base_path.clone();
            rt.bootstrap_required = bootstrap_required;
            rt.health_checked = true;
            rt.capabilities = health.get("capabilities").cloned();
            rt.health_schema_version = health.get("schema_version").and_then(|v| v.as_u64());
            rt.access_token = if uses_server_proxy { None } else { saved_token.clone() };
            rt.refresh_token = if uses_server_proxy { None } else { saved_refresh };
            rt.error = None;
            rt.availability_message = availability_message;
            rt.routes = effective_routes;
            if let Some(sn) = discovered_server_name {
                rt.server_name = Some(sn);
            }
        }

        // Server-managed session (/api/team-hub-server -> /v1/server-session).
        if is_server_session {
            if bootstrap_required {
                let mut rt = self.runtime.write();
                rt.authenticated = false;
                rt.connection_state = "needs-bootstrap".to_string();
                let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                drop(rt);
                return self.status(state);
            }
            match self
                .fetch_proxy_session(state, &hub_url, "/v1/server-session")
                .await
            {
                Ok(v) => {
                    let tok = v
                        .get("access_token")
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    {
                        let mut rt = self.runtime.write();
                        rt.authenticated = true;
                        rt.server_managed = true;
                        rt.peer_authenticated = false;
                        rt.uses_server_proxy = true;
                        rt.bootstrap_required = false;
                        rt.connection_state = "authenticated".to_string();
                        rt.principal = v.get("principal").cloned();
                        rt.session = v.get("session").cloned();
                        rt.teams = v
                            .get("teams")
                            .and_then(|t| t.as_array())
                            .cloned()
                            .unwrap_or_default();
                        rt.access_token = tok;
                        rt.host_server_identity = host_server_identity
                            .clone()
                            .or_else(|| profile.server_identity.clone());
                        rt.error = None;
                    }
                    self.bindings.write().insert(
                        profile.id.clone(),
                        PersistedTeamHubBinding {
                            profile_id: profile.id.clone(),
                            hub_url: hub_url.clone(),
                            hub_identity: hub_identity.clone(),
                            access_token: None,
                            refresh_token: None,
                            transport: Some(transport.clone()),
                            connection_id: None,
                            host_server_identity: host_server_identity
                                .clone()
                                .or_else(|| profile.server_identity.clone()),
                            designated_host,
                            server_managed: true,
                            background_reconnect_allowed: true,
                        },
                    );
                    self.persist_bindings();
                    let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                    return self.status(state);
                }
                Err(e) => {
                    {
                        let mut rt = self.runtime.write();
                        rt.authenticated = false;
                        rt.connection_state = "offline".to_string();
                        rt.error = Some(e.to_string());
                    }
                    let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                    return self.status(state);
                }
            }
        }

        // Paired-node / secure_peer session (/api/team-hub-secure/<cid> -> /v1/peer-session).
        if is_secure_peer {
            if bootstrap_required {
                {
                    let mut rt = self.runtime.write();
                    rt.authenticated = false;
                    rt.peer_authenticated = false;
                    rt.connection_state = "offline".to_string();
                    rt.error = Some("The paired Teamspace host is not initialized.".to_string());
                }
                let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                return self.status(state);
            }
            match self
                .fetch_proxy_session(state, &hub_url, "/v1/peer-session")
                .await
            {
                Ok(v) => {
                    let tok = v
                        .get("access_token")
                        .and_then(|s| s.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    {
                        let mut rt = self.runtime.write();
                        rt.authenticated = true;
                        rt.server_managed = false;
                        rt.peer_authenticated = true;
                        rt.uses_server_proxy = true;
                        rt.bootstrap_required = false;
                        rt.connection_state = "authenticated".to_string();
                        rt.connection_id = connection_id.clone();
                        rt.host_server_identity = host_server_identity.clone();
                        rt.principal = v.get("principal").cloned();
                        rt.session = v.get("session").cloned();
                        rt.teams = v
                            .get("teams")
                            .and_then(|t| t.as_array())
                            .cloned()
                            .unwrap_or_default();
                        rt.access_token = tok;
                        rt.error = None;
                    }
                    let has_local_binding = self
                        .bindings
                        .read()
                        .get(&profile.id)
                        .is_some_and(|b| b.connection_id.is_none());
                    if !has_local_binding {
                        self.bindings.write().insert(
                            profile.id.clone(),
                            PersistedTeamHubBinding {
                                profile_id: profile.id.clone(),
                                hub_url: hub_url.clone(),
                                hub_identity: hub_identity.clone(),
                                access_token: None,
                                refresh_token: None,
                                transport: Some("secure_peer".to_string()),
                                connection_id: connection_id.clone(),
                                host_server_identity: host_server_identity.clone(),
                                designated_host: false,
                                server_managed: false,
                                background_reconnect_allowed: true,
                            },
                        );
                        self.persist_bindings();
                    }
                    let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                    return self.status(state);
                }
                Err(e) => {
                    {
                        let mut rt = self.runtime.write();
                        rt.authenticated = false;
                        rt.peer_authenticated = false;
                        rt.connection_state = "offline".to_string();
                        rt.error = Some(e.to_string());
                    }
                    let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                    return self.status(state);
                }
            }
        }

        // Human session: validate existing session if we hold an access token.
        if let Some(tok) = saved_token.filter(|s| !s.is_empty()) {
            if let Ok(sess) = self
                .http
                .get(format!("{hub_url}/v1/session"))
                .header("Authorization", format!("Bearer {tok}"))
                .send()
                .await
            {
                if sess.status().is_success() {
                    if let Ok(v) = sess.json::<Value>().await {
                        {
                            let mut rt = self.runtime.write();
                            rt.authenticated = true;
                            rt.connection_state = "authenticated".to_string();
                            rt.principal = v.get("principal").cloned();
                            rt.session = v.get("session").cloned();
                            rt.teams = v
                                .get("teams")
                                .and_then(|t| t.as_array())
                                .cloned()
                                .unwrap_or_default();
                        }
                        let _ = self.generation.fetch_add(1, Ordering::SeqCst);
                        return self.status(state);
                    }
                }
            }
        }

        {
            let mut rt = self.runtime.write();
            rt.authenticated = false;
            rt.connection_state = if bootstrap_required {
                "needs-bootstrap".to_string()
            } else {
                "signed-out".to_string()
            };
        }
        let _ = self.generation.fetch_add(1, Ordering::SeqCst);
        self.status(state)
    }

    fn apply_auth_bundle(&self, state: &DesktopHostState, bundle: &Value) -> Value {
        let access = bundle.get("access_token").and_then(|v| v.as_str()).map(String::from);
        let refresh = bundle.get("refresh_token").and_then(|v| v.as_str()).map(String::from);
        let principal = bundle.get("principal").cloned().or_else(|| {
            bundle.get("principal_id").and_then(|v| v.as_str()).map(|pid| {
                json!({ "id": pid, "display_name": "Owner", "kind": "human" })
            })
        });
        let session = bundle.get("session").cloned().or_else(|| {
            bundle.get("session_id").and_then(|v| v.as_str()).map(|sid| {
                json!({
                    "id": sid,
                    "device_label": "AgentsDock WebView",
                    "expires_at": bundle.get("expires_at").cloned().unwrap_or(Value::Null),
                })
            })
        });
        let mut teams = bundle
            .get("teams")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        if teams.is_empty() {
            if let Some(tid) = bundle.get("team_id").and_then(|v| v.as_str()) {
                teams.push(json!({
                    "id": tid,
                    "kind": "personal",
                    "slug": "personal",
                    "display_name": "Personal Team",
                    "role": "owner",
                    "status": "active",
                }));
            }
        }

        let active_pid = state.active_profile().ok().map(|p| p.id);
        let (hub_url, hub_identity, transport, designated_host) = {
            let mut rt = self.runtime.write();
            if let Some(pid) = active_pid.clone() {
                rt.runtime_profile_id = Some(pid);
            }
            rt.access_token = access.clone();
            rt.refresh_token = refresh.clone();
            rt.principal = principal;
            rt.session = session;
            rt.teams = teams.clone();
            rt.authenticated = true;
            rt.server_managed = false;
            rt.peer_authenticated = false;
            rt.uses_server_proxy = false;
            rt.bootstrap_required = false;
            rt.connection_state = "authenticated".to_string();
            rt.error = None;
            (
                rt.hub_url.clone().unwrap_or_default(),
                rt.hub_identity.clone(),
                rt.transport.clone(),
                rt.designated_host,
            )
        };

        if let Some(pid) = active_pid {
            if !hub_url.is_empty() {
                self.bindings.write().insert(
                    pid.clone(),
                    PersistedTeamHubBinding {
                        profile_id: pid,
                        hub_url,
                        hub_identity,
                        access_token: access,
                        refresh_token: refresh,
                        transport,
                        connection_id: None,
                        host_server_identity: None,
                        designated_host,
                        server_managed: false,
                        background_reconnect_allowed: true,
                    },
                );
                self.persist_bindings();
            }
        }
        json!({
            "status": self.status(state),
            "teams": teams,
        })
    }

    pub async fn dispatch(
        &self,
        state: &Arc<DesktopHostState>,
        channel: &str,
        args: &[Value],
    ) -> Result<Value> {
        self.ensure_runtime_profile(&state.active_profile_id());
        let arg_str = |idx: usize| args.get(idx).and_then(|v| v.as_str()).unwrap_or("");
        let arg_opt_str = |idx: usize| {
            args.get(idx)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let arg_val = |idx: usize| args.get(idx).cloned().unwrap_or(Value::Null);

        match channel {
            "team-hub:status" => Ok(self.status(state)),
            "team-hub:dispatch:availability" => Ok(self.dispatch_availability()),
            "team-hub:connect" => Ok(self.connect(state, &arg_val(0)).await),
            "team-hub:server-role:configure" => {
                self.configure_server_role(state, &arg_val(0), &arg_val(1))
                    .await
            }
            "team-hub:bootstrap" => {
                let input = arg_val(0);
                let profile_scope = input
                    .get("profileScope")
                    .or_else(|| input.get("profile_scope"))
                    .filter(|v| v.is_object());
                let pid = profile_scope
                    .and_then(|s| s.get("profileId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let explicit_team_name = input
                    .get("teamName")
                    .or_else(|| input.get("networkName"))
                    .or_else(|| input.get("team_name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let team_name = explicit_team_name.unwrap_or("Personal Team");

                // Managed server-owned bootstrap: { profileScope, teamName } without email.
                let has_email = input
                    .get("email")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.trim().is_empty());
                if let Some(scope_obj) = profile_scope {
                    if !has_email {
                        let already_managed_auth = {
                            let rt = self.runtime.read();
                            rt.server_managed && rt.authenticated
                        };
                        if already_managed_auth {
                            if let Some(name) = explicit_team_name {
                                let _ = self
                                    .team_request(
                                        state,
                                        Method::POST,
                                        "/v1/teams",
                                        Some(json!({ "display_name": name, "kind": "team" })),
                                        &[],
                                        true,
                                    )
                                    .await;
                            }
                            let teams_resp = self
                                .team_request(state, Method::GET, "/v1/teams", None, &[], true)
                                .await
                                .unwrap_or_else(|_| json!({ "teams": self.runtime.read().teams.clone() }));
                            let teams = teams_resp
                                .get("teams")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            self.runtime.write().teams = teams.clone();
                            return Ok(json!({ "status": self.status(state), "teams": teams }));
                        }

                        let server_name = self
                            .runtime
                            .read()
                            .server_name
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| {
                                pid.and_then(|id| state.profile_by_id(id))
                                    .or_else(|| state.active_profile().ok())
                                    .map(|p| p.name)
                                    .filter(|s| !s.trim().is_empty())
                            })
                            .unwrap_or_else(|| "AgentsServer".to_string());
                        let role_input = json!({
                            "role": "host",
                            "serverName": server_name,
                            "networkName": team_name,
                        });
                        let st = self
                            .configure_server_role(state, scope_obj, &role_input)
                            .await?;
                        let (is_auth, is_managed) = {
                            let rt = self.runtime.read();
                            (rt.authenticated, rt.server_managed)
                        };
                        if is_auth {
                            let mut teams_resp = self
                                .team_request(state, Method::GET, "/v1/teams", None, &[], true)
                                .await
                                .unwrap_or_else(|_| json!({ "teams": self.runtime.read().teams.clone() }));
                            let mut teams = teams_resp
                                .get("teams")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            if teams.is_empty() && is_managed {
                                if self
                                    .team_request(
                                        state,
                                        Method::POST,
                                        "/v1/teams",
                                        Some(json!({ "display_name": team_name, "kind": "team" })),
                                        &[],
                                        true,
                                    )
                                    .await
                                    .is_ok()
                                {
                                    teams_resp = self
                                        .team_request(state, Method::GET, "/v1/teams", None, &[], true)
                                        .await
                                        .unwrap_or(teams_resp);
                                    teams = teams_resp
                                        .get("teams")
                                        .and_then(|v| v.as_array())
                                        .cloned()
                                        .unwrap_or_default();
                                }
                            }
                            self.runtime.write().teams = teams.clone();
                            return Ok(json!({ "status": st, "teams": teams }));
                        }
                        if is_managed {
                            let err_msg = st
                                .get("error")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .unwrap_or("The network was created, but the server connection is not ready. Retry connecting.");
                            return Err(anyhow!("{err_msg}"));
                        }
                    }
                }

                let email = input
                    .get("email")
                    .and_then(|v| v.as_str())
                    .unwrap_or("owner@local");
                let display_name = input
                    .get("displayName")
                    .or_else(|| input.get("display_name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Owner");
                let device_label = input
                    .get("deviceLabel")
                    .or_else(|| input.get("device_label"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("AgentsDock WebView");
                let request_id = Uuid::new_v4().to_string();
                let mut bootstrap_transport = self
                    .runtime
                    .read()
                    .transport
                    .clone()
                    .unwrap_or_else(|| "loopback".to_string());
                let mut used_remote_proof_flow = false;

                // If no proof was passed explicitly, mint a bootstrap delegation proof using Bearer-only auth.
                let proof = match input.get("proof").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    Some(p) => p.to_string(),
                    None => {
                        let host_info = state
                            .hub_json(pid, Method::GET, "/api/admin/team-hub/host", None, HubAuthMode::NativeAdmin)
                            .await?;
                        let th = extract_host_team_hub_info(&host_info);
                        let health = state
                            .hub_json(pid, Method::GET, "/api/health", None, HubAuthMode::Bearer)
                            .await?;
                        let expected_server_identity = health
                            .get("server_identity")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let expected_server_instance_id = health
                            .get("server_instance_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let expected_hub_id = non_empty_str(th, &["hub_id", "hubId"])
                            .or_else(|| non_empty_str(&host_info, &["hub_id", "hubId"]))
                            .unwrap_or("")
                            .to_string();
                        let expected_hub_url = non_empty_str(th, &["hub_url", "hubUrl"])
                            .or_else(|| non_empty_str(&host_info, &["hub_url", "hubUrl"]))
                            .unwrap_or("")
                            .to_string();
                        let host_transport = non_empty_str(th, &["transport"])
                            .or_else(|| non_empty_str(&host_info, &["transport"]))
                            .unwrap_or("loopback");
                        bootstrap_transport = host_transport.to_string();
                        let mut req_body = json!({
                            "request_id": request_id,
                            "expected_server_identity": expected_server_identity,
                            "expected_server_instance_id": expected_server_instance_id,
                            "expected_hub_id": expected_hub_id,
                            "expected_hub_url": expected_hub_url,
                            "confirmed": true,
                            "recipient_email": email,
                            "display_name": display_name,
                            "device_label": device_label,
                        });
                        if matches!(host_transport, "tailscale_serve" | "direct_ip") {
                            used_remote_proof_flow = true;
                            req_body["expected_transport"] = json!(host_transport);
                            if host_transport == "direct_ip"
                                && input
                                    .get("unsafeDirectIPConfirmed")
                                    .and_then(|v| v.as_bool())
                                    == Some(true)
                            {
                                req_body["unsafe_direct_ip_confirmed"] = json!(true);
                            }
                        }
                        let resp = state
                            .hub_json(pid, Method::POST, "/api/admin/team-hub/bootstrap-proof", Some(req_body), HubAuthMode::Bearer)
                            .await?;
                        resp.get("proof")
                            .or_else(|| resp.get("bootstrap_proof"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string()
                    }
                };
                if self.runtime.read().hub_url.is_none() {
                    let _ = self.connect(state, &input).await;
                }
                let req_id_opt = if used_remote_proof_flow
                    || matches!(bootstrap_transport.as_str(), "tailscale_serve" | "direct_ip")
                {
                    Some(request_id.as_str())
                } else {
                    None
                };
                let (body, headers) = build_bootstrap_redeem_request(
                    email,
                    display_name,
                    device_label,
                    &proof,
                    req_id_opt,
                    &bootstrap_transport,
                );
                let bundle = self
                    .team_request(
                        state,
                        Method::POST,
                        "/v1/bootstrap/redeem",
                        Some(body),
                        &headers,
                        false,
                    )
                    .await?;
                Ok(self.apply_auth_bundle(state, &bundle))
            }
            "team-hub:join" => {
                let input = arg_val(0);
                if self.runtime.read().hub_url.is_none() {
                    let _ = self.connect(state, &input).await;
                }
                let token = resolve_secret_input(
                    state,
                    "invitation_token",
                    &[&input],
                    None,
                    &["token", "invitationToken", "invitation_token"],
                    "An invitation token or secret handle is required to join a Team Hub.",
                )?;
                let body = json!({
                    "token": token,
                    "email": input.get("email").and_then(|v| v.as_str()).unwrap_or(""),
                    "display_name": input.get("displayName").or_else(|| input.get("display_name")).and_then(|v| v.as_str()).unwrap_or("Member"),
                    "device_label": input.get("deviceLabel").or_else(|| input.get("device_label")).and_then(|v| v.as_str()).unwrap_or("AgentsDock WebView"),
                });
                let bundle = self
                    .team_request(state, Method::POST, "/v1/invitations/redeem", Some(body), &[], false)
                    .await?;
                Ok(self.apply_auth_bundle(state, &bundle))
            }
            "team-hub:invitation:accept" => {
                let a0 = arg_val(0);
                let a1 = arg_val(1);
                let token = resolve_secret_input(
                    state,
                    "invitation_token",
                    &[&a1, &a0],
                    arg_opt_str(1),
                    &["token", "invitationToken", "invitation_token"],
                    "An invitation token or secret handle is required to accept an invitation.",
                )?;
                let resp = self
                    .team_request(
                        state,
                        Method::POST,
                        "/v1/invitations/accept",
                        Some(json!({ "token": token })),
                        &[],
                        true,
                    )
                    .await?;
                let membership = resp.get("membership").cloned().unwrap_or(Value::Null);
                let teams = match resp.get("teams").and_then(|v| v.as_array()).cloned() {
                    Some(t) => t,
                    None => self
                        .team_request(state, Method::GET, "/v1/teams", None, &[], true)
                        .await
                        .ok()
                        .and_then(|v| v.get("teams").and_then(|t| t.as_array()).cloned())
                        .unwrap_or_else(|| self.runtime.read().teams.clone()),
                };
                self.runtime.write().teams = teams.clone();
                Ok(json!({
                    "membership": membership,
                    "workspace": {
                        "status": self.status(state),
                        "teams": teams,
                    }
                }))
            }
            "team-hub:device-recover" => {
                let input = arg_val(0);
                let proof = resolve_secret_input(
                    state,
                    "device_recovery_proof",
                    &[&input],
                    None,
                    &["proof", "recoveryProof", "recovery_proof", "deviceRecoveryProof"],
                    "A device recovery proof or secret handle is required for device recovery.",
                )?;
                let label = input
                    .get("deviceLabel")
                    .or_else(|| input.get("device_label"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("AgentsDock WebView");
                let bundle = self
                    .team_request(
                        state,
                        Method::POST,
                        "/v1/device-recovery/redeem",
                        Some(json!({ "device_label": label })),
                        &[("X-Team-Hub-Device-Recovery-Proof", proof)],
                        false,
                    )
                    .await?;
                Ok(self.apply_auth_bundle(state, &bundle))
            }
            "team-hub:refresh" => {
                let refresh = self.runtime.read().refresh_token.clone();
                if let Some(rtok) = refresh.filter(|s| !s.is_empty()) {
                    if let Ok(bundle) = self
                        .team_request(state, Method::POST, "/v1/sessions/refresh", Some(json!({ "refresh_token": rtok })), &[], false)
                        .await
                    {
                        return Ok(self.apply_auth_bundle(state, &bundle));
                    }
                }
                let st = self.connect(state, &json!({})).await;
                Ok(json!({ "status": st, "teams": self.runtime.read().teams.clone() }))
            }
            "team-hub:logout" => {
                let refresh = self.runtime.read().refresh_token.clone().unwrap_or_default();
                let _ = self
                    .team_request(state, Method::POST, "/v1/sessions/revoke", Some(json!({ "refresh_token": refresh })), &[], true)
                    .await;
                {
                    let mut rt = self.runtime.write();
                    rt.access_token = None;
                    rt.refresh_token = None;
                    rt.authenticated = false;
                    rt.principal = None;
                    rt.session = None;
                    rt.teams.clear();
                    rt.connection_state = "signed-out".to_string();
                }
                if let Ok(p) = state.active_profile() {
                    if let Some(b) = self.bindings.write().get_mut(&p.id) {
                        b.access_token = None;
                        b.refresh_token = None;
                    }
                    self.persist_bindings();
                }
                Ok(self.status(state))
            }
            "team-hub:disconnect" => {
                {
                    let mut rt = self.runtime.write();
                    rt.authenticated = false;
                    rt.connection_state = "disconnected".to_string();
                }
                if let Ok(p) = state.active_profile() {
                    if let Some(b) = self.bindings.write().get_mut(&p.id) {
                        b.background_reconnect_allowed = false;
                    }
                    self.persist_bindings();
                }
                Ok(self.status(state))
            }
            "team-hub:binding:forget" => {
                if let Ok(p) = state.active_profile() {
                    self.bindings.write().remove(&p.id);
                    self.persist_bindings();
                }
                *self.runtime.write() = ActiveTeamRuntime {
                    connection_state: "disconnected".to_string(),
                    ..Default::default()
                };
                Ok(self.status(state))
            }
            "team-hub:workspace" => {
                let teams_resp = self
                    .team_request(state, Method::GET, "/v1/teams", None, &[], true)
                    .await
                    .unwrap_or_else(|_| json!({ "teams": self.runtime.read().teams.clone() }));
                let teams = teams_resp
                    .get("teams")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                self.runtime.write().teams = teams.clone();
                Ok(json!({ "status": self.status(state), "teams": teams }))
            }
            "team-hub:team" => {
                let caller_scope = arg_val(0);
                let tid = arg_str(1);
                let team_resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}", pct_encode(tid)), None, &[], true)
                    .await?;
                let team_val = unwrap_field(team_resp, "team");
                let role = team_val.get("role").and_then(|v| v.as_str()).unwrap_or("");
                let can_view_nodes = matches!(role, "owner" | "admin");
                let members_resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/members", pct_encode(tid)), None, &[], true)
                    .await
                    .unwrap_or_else(|_| json!({ "members": [], "has_more": false, "next_cursor": null }));
                let nodes_resp = if can_view_nodes {
                    self.team_request(state, Method::GET, &format!("/v1/teams/{}/nodes", pct_encode(tid)), None, &[], true)
                        .await
                        .unwrap_or_else(|_| json!({ "nodes": [] }))
                } else {
                    json!({ "nodes": [] })
                };
                let channels_resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/channels", pct_encode(tid)), None, &[], true)
                    .await
                    .unwrap_or_else(|_| json!({ "channels": [] }));
                let principal = self.runtime.read().principal.clone();
                let scope = self.current_scope(state, &caller_scope);
                Ok(build_team_details(
                    scope,
                    team_val,
                    &members_resp,
                    &nodes_resp,
                    &channels_resp,
                    principal.as_ref(),
                ))
            }
            "team-hub:device-sessions" => {
                let q = match arg_opt_str(1) {
                    Some(c) => format!("?cursor={}&limit=50", pct_encode(c)),
                    None => "?limit=50".to_string(),
                };
                self.team_request(state, Method::GET, &format!("/v1/sessions{q}"), None, &[], true).await
            }
            "team-hub:device-session:revoke" => {
                let sid = arg_str(1);
                self.team_request(state, Method::POST, &format!("/v1/sessions/{}/revoke", pct_encode(sid)), None, &[], true)
                    .await
            }
            "team-hub:members" => {
                let tid = arg_str(1);
                let path = build_members_path(tid, arg_opt_str(2));
                self.team_request(state, Method::GET, &path, None, &[], true)
                    .await
            }
            "team-hub:member:update" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let pid = input.get("principalId").and_then(|v| v.as_str()).unwrap_or("");
                let patch = input.get("patch").cloned().unwrap_or_else(|| json!({}));
                let resp = self
                    .team_request(
                        state,
                        Method::PATCH,
                        &format!("/v1/teams/{}/members/{}", pct_encode(tid), pct_encode(pid)),
                        Some(patch),
                        &[],
                        true,
                    )
                    .await?;
                Ok(unwrap_field(resp, "member"))
            }
            "team-hub:invitations" => {
                let tid = arg_str(1);
                let q = match arg_opt_str(2) {
                    Some(c) => format!("?cursor={}&limit=50", pct_encode(c)),
                    None => "?limit=50".to_string(),
                };
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/invitations{q}", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:invitation:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = json!({
                    "invitee_email": input.get("inviteeEmail").or_else(|| input.get("invitee_email")).and_then(|v| v.as_str()).unwrap_or(""),
                    "role": input.get("role").and_then(|v| v.as_str()).unwrap_or("member"),
                    "ttl_seconds": input.get("ttlSeconds").or_else(|| input.get("ttl_seconds")).and_then(|v| v.as_u64()).unwrap_or(86400),
                });
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/invitations", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:invitation:revoke" => {
                let tid = arg_str(1);
                let iid = arg_str(2);
                self.team_request(
                    state,
                    Method::POST,
                    &format!("/v1/teams/{}/invitations/{}/revoke", pct_encode(tid), pct_encode(iid)),
                    None,
                    &[],
                    true,
                )
                .await
            }
            "team-hub:node-enrollment:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_node_enrollment_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/node-enrollments", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:channel:create" | "team-hub:direct:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let principal_id = self
                    .runtime
                    .read()
                    .principal
                    .as_ref()
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let body = build_create_channel_body(
                    &input,
                    channel == "team-hub:direct:create",
                    principal_id.as_deref(),
                );
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/channels", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                Ok(unwrap_field(resp, "channel"))
            }
            "team-hub:messages" => {
                let cid = arg_str(1);
                let mut q = "limit=20".to_string();
                if let Some(bs) = args.get(2).and_then(|v| v.as_u64()) {
                    q.push_str(&format!("&before_sequence={bs}"));
                }
                self.team_request(state, Method::GET, &format!("/v1/channels/{}/messages?{q}", pct_encode(cid)), None, &[], true)
                    .await
            }
            "team-hub:message:post" => {
                let input = arg_val(1);
                let cid = input.get("channelId").or_else(|| input.get("channel_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_post_message_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/channels/{}/messages", pct_encode(cid)), Some(body), &[], true)
                    .await?;
                Ok(unwrap_field(resp, "message"))
            }

            // ── Team Network ───────────────────────────────────────────────────────────────
            "team-hub:network:capabilities" => {
                let rt = self.runtime.read();
                Ok(resolve_team_network_capabilities(rt.capabilities.as_ref()))
            }
            "team-hub:network:messages:capabilities" => {
                let rt = self.runtime.read();
                resolve_team_messages_capabilities(
                    rt.capabilities.as_ref(),
                    rt.health_schema_version,
                    rt.health_checked,
                )
            }
            "team-hub:network:get" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                let mut qs = format!("limit={limit}");
                if let Some(a) = q.get("afterServerId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    qs.push_str(&format!("&after_server_id={}", pct_encode(a)));
                }
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network?{qs}", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:network:server:rename" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let name = input.get("displayName").or_else(|| input.get("display_name")).and_then(|v| v.as_str()).unwrap_or("");
                let resp = self
                    .team_request(
                        state,
                        Method::POST,
                        &format!("/v1/teams/{}/network/server-profile", pct_encode(tid)),
                        Some(json!({ "display_name": name })),
                        &[],
                        true,
                    )
                    .await?;
                Ok(unwrap_field(resp, "server"))
            }
            "team-hub:network:agent:register" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_register_agent_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/agents", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                Ok(unwrap_field(resp, "agent"))
            }
            "team-hub:network:bulletin:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let after = q.get("afterSequence").and_then(|v| v.as_u64()).unwrap_or(0);
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/bulletin?after_sequence={after}&limit={limit}", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:network:bulletin:post" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_post_bulletin_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/bulletin", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                Ok(unwrap_field(resp, "post"))
            }
            "team-hub:network:bulletin:delete" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let post_id = input.get("postId").and_then(|v| v.as_str()).unwrap_or("");
                let idem = opt_idempotency_key(&input);
                self.team_request(
                    state,
                    Method::DELETE,
                    &format!("/v1/teams/{}/network/bulletin/{}", pct_encode(tid), pct_encode(post_id)),
                    Some(json!({ "idempotency_key": idem })),
                    &[],
                    true,
                )
                .await
            }
            "team-hub:network:deletions:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let after = q.get("afterSequence").and_then(|v| v.as_u64()).unwrap_or(0);
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                let path = format!("/v1/teams/{}/network/deletions?after_sequence={after}&limit={limit}", pct_encode(tid));
                let (status, parsed) = self
                    .team_request_with_status(state, Method::GET, &path, None, &[], true)
                    .await?;
                wrap_network_deletions_result(status, parsed, &path)
            }
            "team-hub:network:mailbox:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let kind = q.get("address").and_then(|a| a.get("kind")).and_then(|v| v.as_str()).unwrap_or("human");
                let aid = q.get("address").and_then(|a| a.get("id")).and_then(|v| v.as_str()).unwrap_or("");
                let after = q.get("afterSequence").and_then(|v| v.as_u64()).unwrap_or(0);
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                self.team_request(
                    state,
                    Method::GET,
                    &format!("/v1/teams/{}/network/mailbox?address_kind={}&address_id={}&after_sequence={after}&limit={limit}", pct_encode(tid), pct_encode(kind), pct_encode(aid)),
                    None,
                    &[],
                    true,
                )
                .await
            }
            "team-hub:network:mailbox:send" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_send_mailbox_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/mailbox", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:item:get" => {
                let tid = arg_str(1);
                let iid = arg_str(2);
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/items/{}", pct_encode(tid), pct_encode(iid)), None, &[], true)
                    .await
            }
            "team-hub:network:delivery:receipt" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let did = input.get("deliveryId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_delivery_receipt_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/deliveries/{}/receipts", pct_encode(tid), pct_encode(did)), Some(body), &[], true)
                    .await?;
                Ok(unwrap_field(resp, "delivery"))
            }
            "team-hub:network:request:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_create_passive_request_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/requests", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:request:get" => {
                let tid = arg_str(1);
                let rid = arg_str(2);
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/requests/{}", pct_encode(tid), pct_encode(rid)), None, &[], true)
                    .await
            }
            "team-hub:network:request:reply" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let rid = input.get("requestId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_reply_passive_request_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/requests/{}/replies", pct_encode(tid), pct_encode(rid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:messages:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let qs = build_team_messages_list_query(&q);
                let mut page = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/messages?{qs}", pct_encode(tid)), None, &[], true)
                    .await?;
                if let Some(msgs) = page.get_mut("messages").and_then(|v| v.as_array_mut()) {
                    for msg in msgs {
                        inject_team_message_context(msg, tid);
                    }
                }
                Ok(page)
            }
            "team-hub:network:message:get" => {
                let tid = arg_str(1);
                let mid = arg_str(2);
                let qs = build_team_message_get_query();
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/messages/{}?{qs}", pct_encode(tid), pct_encode(mid)), None, &[], true)
                    .await?;
                let mut msg = unwrap_field(resp, "message");
                inject_team_message_context(&mut msg, tid);
                Ok(msg)
            }
            "team-hub:network:message:thread" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = q.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let qs = build_team_message_thread_query(&q);
                let mut page = self
                    .team_request(
                        state,
                        Method::GET,
                        &format!("/v1/teams/{}/network/messages/{}/thread?{qs}", pct_encode(tid), pct_encode(mid)),
                        None,
                        &[],
                        true,
                    )
                    .await?;
                if let Some(obj) = page.as_object_mut() {
                    obj.entry("team_id".to_string()).or_insert_with(|| json!(tid));
                }
                if let Some(msgs) = page.get_mut("messages").and_then(|v| v.as_array_mut()) {
                    for msg in msgs {
                        inject_team_message_context(msg, tid);
                    }
                }
                Ok(page)
            }
            "team-hub:network:message:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_create_team_message_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                let mut msg = unwrap_field(resp, "message");
                inject_team_message_context(&mut msg, tid);
                Ok(msg)
            }
            "team-hub:network:message:receipt" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_team_message_receipt_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/receipts", pct_encode(tid), pct_encode(mid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:message:mailbox-state" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_team_message_mailbox_state_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/mailbox-state", pct_encode(tid), pct_encode(mid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:message:delete" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let idem = opt_idempotency_key(&input);
                self.team_request(
                    state,
                    Method::DELETE,
                    &format!("/v1/teams/{}/network/messages/{}", pct_encode(tid), pct_encode(mid)),
                    Some(json!({ "idempotency_key": idem })),
                    &[],
                    true,
                )
                .await
            }
            "team-hub:network:message:revise" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_revise_team_message_body(&input);
                let resp = self
                    .team_request(
                        state,
                        Method::POST,
                        &format!("/v1/teams/{}/network/messages/{}/revisions?include_mail_subject=true", pct_encode(tid), pct_encode(mid)),
                        Some(body),
                        &[],
                        true,
                    )
                    .await?;
                let mut msg = unwrap_field(resp, "message");
                inject_team_message_context(&mut msg, tid);
                Ok(msg)
            }
            "team-hub:network:message:dismiss" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_dismiss_team_message_body(&input);
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/dismissals", pct_encode(tid), pct_encode(mid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:message:history" => {
                let tid = arg_str(1);
                let mid = arg_str(2);
                let q = args.get(3).and_then(|v| v.as_u64()).map(|v| format!("?version={v}")).unwrap_or_default();
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/messages/{}/revisions{q}", pct_encode(tid), pct_encode(mid)), None, &[], true)
                    .await
            }
            "team-hub:network:attachment:declare" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let local_path = input.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let admitted_path = state
                    .resolve_admitted_upload_path(local_path)
                    .map_err(|e| anyhow!(e))?;
                let bytes = std::fs::read(&admitted_path)
                    .map_err(|e| anyhow!("Failed to read attachment file: {e}"))?;
                if bytes.is_empty() {
                    return Err(anyhow!("Attachment file is empty"));
                }
                let sha = hex::encode(Sha256::digest(&bytes));
                let fname = admitted_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment.bin");
                let body = json!({
                    "file_name": input.get("fileName").or_else(|| input.get("file_name")).and_then(|v| v.as_str()).unwrap_or(fname),
                    "media_type": input.get("mediaType").or_else(|| input.get("media_type")).and_then(|v| v.as_str()).unwrap_or("application/octet-stream"),
                    "byte_size": bytes.len(),
                    "sha256": sha,
                    "idempotency_key": opt_idempotency_key(&input),
                });
                let mut resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/attachments", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                if let Some(att) = resp.get_mut("attachment") {
                    inject_team_id(att, tid);
                }
                Ok(resp)
            }
            "team-hub:network:attachment:upload" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let aid = input.get("attachmentId").and_then(|v| v.as_str()).unwrap_or("");
                let local_path = input.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let admitted_path = state
                    .resolve_admitted_upload_path(local_path)
                    .map_err(|e| anyhow!(e))?;
                let bytes = std::fs::read(&admitted_path)
                    .map_err(|e| anyhow!("Failed to read attachment file: {e}"))?;
                if bytes.is_empty() {
                    return Err(anyhow!("Attachment file is empty"));
                }
                let (base_url, access_token, _, uses_server_proxy) =
                    self.resolve_team_base(state, None)?;
                let chunk_size = effective_upload_chunk_bytes(self.runtime.read().capabilities.as_ref());
                let url = format!("{base_url}/v1/teams/{}/network/attachments/{}/content", pct_encode(tid), pct_encode(aid));
                let total = bytes.len();
                let mut offset = 0usize;
                while offset < total {
                    let end_exclusive = (offset + chunk_size).min(total);
                    let end_inclusive = end_exclusive - 1;
                    let chunk = bytes[offset..end_exclusive].to_vec();
                    let req = self.apply_team_auth_headers(
                        state,
                        self.http
                            .put(&url)
                            .header("Content-Type", "application/octet-stream")
                            .header("Content-Range", format!("bytes {offset}-{end_inclusive}/{total}"))
                            .body(chunk),
                        access_token.as_deref(),
                        uses_server_proxy,
                        true,
                    );
                    let resp = req
                        .send()
                        .await
                        .map_err(|e| anyhow!("Attachment upload failed: {e}"))?;
                    if !resp.status().is_success() {
                        return Err(anyhow!("Attachment upload failed ({})", resp.status()));
                    }
                    offset = end_exclusive;
                }
                let meta = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/attachments/{}", pct_encode(tid), pct_encode(aid)), None, &[], true)
                    .await?;
                let mut att = unwrap_field(meta, "attachment");
                inject_team_id(&mut att, tid);
                Ok(att)
            }
            "team-hub:network:attachment:get" => {
                let tid = arg_str(1);
                let aid = arg_str(2);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/attachments/{}", pct_encode(tid), pct_encode(aid)), None, &[], true)
                    .await?;
                let mut att = unwrap_field(resp, "attachment");
                inject_team_id(&mut att, tid);
                Ok(att)
            }
            "team-hub:network:attachment:cache" => {
                let caller_scope = arg_val(0);
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let aid = input.get("attachmentId").and_then(|v| v.as_str()).unwrap_or("");
                if !is_safe_attachment_segment(tid) || !is_safe_attachment_segment(aid) {
                    return Err(anyhow!("Invalid attachment identifier."));
                }
                let preview_bytes = input
                    .get("previewBytes")
                    .or_else(|| input.get("preview_bytes"))
                    .and_then(|v| v.as_u64());
                let meta = self
                    .team_request(
                        state,
                        Method::GET,
                        &format!("/v1/teams/{}/network/attachments/{}", pct_encode(tid), pct_encode(aid)),
                        None,
                        &[],
                        true,
                    )
                    .await?;
                let mut attachment = unwrap_field(meta, "attachment");
                inject_team_id(&mut attachment, tid);

                let declared_size = attachment
                    .get("byte_size")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok());
                let expected_sha256 = attachment
                    .get("sha256")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());
                let media_type = attachment
                    .get("media_type")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);

                let (base_url, access_token, _, uses_server_proxy) =
                    self.resolve_team_base(state, None)?;
                let url = format!("{base_url}/v1/teams/{}/network/attachments/{}/content", pct_encode(tid), pct_encode(aid));
                let bytes = self
                    .download_attachment_bytes(
                        state,
                        &url,
                        access_token.as_deref(),
                        uses_server_proxy,
                        declared_size,
                    )
                    .await?;
                if let Some(expected_total) = declared_size {
                    if bytes.len() != expected_total {
                        return Err(anyhow!(
                            "Attachment size mismatch: expected {expected_total} bytes, got {}",
                            bytes.len()
                        ));
                    }
                }
                let actual_sha256 = hex::encode(Sha256::digest(&bytes));
                if let Some(expected_sha) = expected_sha256 {
                    if actual_sha256 != expected_sha {
                        return Err(anyhow!(
                            "Attachment SHA-256 verification failed: expected {expected_sha}, got {actual_sha256}"
                        ));
                    }
                }

                let scope = self.current_scope(state, &caller_scope);
                let profile_id = scope.get("profileId").and_then(|v| v.as_str()).unwrap_or("default");
                let profile_gen = scope.get("profileGeneration").and_then(|v| v.as_u64()).unwrap_or(1);
                let hub_gen = scope.get("generation").and_then(|v| v.as_u64()).unwrap_or(1);
                let safe_t = sanitize_key(tid);
                let safe_a = sanitize_key(aid);
                let cache_dir = self
                    .user_data_dir
                    .join("team-attachments")
                    .join(attachment_scope_hash(profile_id))
                    .join(&safe_t);
                std::fs::create_dir_all(&cache_dir)?;
                let out_path = cache_dir.join(&safe_a);
                let meta_path = cache_dir.join(format!("{safe_a}.meta.json"));
                atomic_write_file(&out_path, &bytes)?;
                let sidecar = json!({
                    "media_type": media_type,
                    "byte_size": bytes.len(),
                    "sha256": actual_sha256,
                });
                let sidecar_bytes = serde_json::to_vec(&sidecar)?;
                atomic_write_file(&meta_path, &sidecar_bytes)?;

                let media_url = format!(
                    "agentsdock-media://team/{}/{}/{}/{}/{}/{}",
                    pct_encode(profile_id),
                    profile_gen,
                    hub_gen,
                    "cache",
                    pct_encode(tid),
                    pct_encode(aid),
                );
                build_attachment_cache_result(attachment, &media_url, &bytes, preview_bytes)
            }
            "team-hub:network:skills:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let inc = if q.get("includeArchived").and_then(|v| v.as_bool()).unwrap_or(false) { "1" } else { "0" };
                let mut qs = format!("include_archived={inc}");
                if let Some(slug) = q.get("slug").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    qs.push_str(&format!("&slug={}", pct_encode(slug)));
                }
                let mut page = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills?{qs}", pct_encode(tid)), None, &[], true)
                    .await?;
                if let Some(skills) = page.get_mut("skills").and_then(|v| v.as_array_mut()) {
                    for s in skills {
                        inject_skill_team_context(s, tid);
                    }
                }
                Ok(page)
            }
            "team-hub:network:skill:get" => {
                let tid = arg_str(1);
                let sid = arg_str(2);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await?;
                let mut skill = unwrap_field(resp, "skill");
                inject_skill_team_context(&mut skill, tid);
                Ok(skill)
            }
            "team-hub:network:skill:versions" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = q.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                let mut page = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}/versions", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await?;
                if let Some(versions) = page.get_mut("versions").and_then(|v| v.as_array_mut()) {
                    for ver in versions {
                        inject_skill_team_context(ver, tid);
                        if let Some(obj) = ver.as_object_mut() {
                            obj.entry("skill_id".to_string()).or_insert_with(|| json!(sid));
                        }
                    }
                }
                Ok(page)
            }
            "team-hub:network:skill:version:get" => {
                let tid = arg_str(1);
                let sid = arg_str(2);
                let ver = args.get(3).and_then(|v| v.as_u64()).unwrap_or(1);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}/versions/{ver}", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await?;
                let mut v = unwrap_field(resp, "version");
                inject_skill_team_context(&mut v, tid);
                if let Some(obj) = v.as_object_mut() {
                    obj.entry("skill_id".to_string()).or_insert_with(|| json!(sid));
                }
                Ok(v)
            }
            "team-hub:network:skill:pin" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = input.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_skill_pin_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/skills/{}/pin", pct_encode(tid), pct_encode(sid)), Some(body), &[], true)
                    .await?;
                let mut skill = unwrap_field(resp, "skill");
                inject_skill_team_context(&mut skill, tid);
                Ok(skill)
            }
            "team-hub:network:skill:archive" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = input.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                let body = build_skill_archive_body(&input);
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/skills/{}/archive", pct_encode(tid), pct_encode(sid)), Some(body), &[], true)
                    .await?;
                let mut skill = unwrap_field(resp, "skill");
                inject_skill_team_context(&mut skill, tid);
                Ok(skill)
            }

            // ── Secure Peers (all 16 Hub Realm 1 admin routes + completion-stop) ───────────
            "team-hub:secure-peer:status" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let path = build_secure_peer_status_path(&fence);
                let raw = state
                    .hub_json(fence.pid_override.as_deref(), Method::GET, &path, None, HubAuthMode::NativeAdmin)
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:host" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let body = build_secure_peer_host_body(&arg_val(1), &fence)?;
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::PUT,
                        "/api/admin/secure-peers/v1/host",
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:list" => {
                let tid = arg_str(1);
                let is_human_hub_auth = {
                    let rt = self.runtime.read();
                    rt.authenticated && !rt.server_managed && !rt.peer_authenticated
                };
                let raw = if is_human_hub_auth {
                    self.team_request(
                        state,
                        Method::GET,
                        &format!("/v1/teams/{}/secure-peers", pct_encode(tid)),
                        None,
                        &[],
                        true,
                    )
                    .await?
                } else {
                    let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                    let path = build_secure_peer_list_path(&fence, tid);
                    match state
                        .hub_json(
                            fence.pid_override.as_deref(),
                            Method::GET,
                            &path,
                            None,
                            HubAuthMode::NativeAdmin,
                        )
                        .await
                    {
                        Ok(v) => v,
                        Err(e) => {
                            if self.runtime.read().authenticated {
                                self.team_request(
                                    state,
                                    Method::GET,
                                    &format!("/v1/teams/{}/secure-peers", pct_encode(tid)),
                                    None,
                                    &[],
                                    true,
                                )
                                .await?
                            } else {
                                return Err(e);
                            }
                        }
                    }
                };
                Ok(normalize_secure_peer_list(&raw))
            }
            "team-hub:secure-peer:request" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let body = build_secure_peer_request_body(&arg_val(1), &fence)?;
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        "/api/admin/secure-peers/v1/pairings",
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                let pairing = raw.get("pairing").unwrap_or(&raw);
                Ok(normalize_secure_peer_pairing(pairing))
            }
            "team-hub:secure-peer:refresh" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let pairing_id = arg_str(1);
                let path = build_secure_peer_refresh_path(&fence, pairing_id);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::GET,
                        &path,
                        None,
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                let pairing = raw.get("pairing").unwrap_or(&raw);
                Ok(normalize_secure_peer_pairing(pairing))
            }
            "team-hub:secure-peer:completion-wait" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let pairing_id = input
                    .get("pairingId")
                    .or_else(|| input.get("pairing_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let expected_transcript_hash = input
                    .get("expectedTranscriptHash")
                    .or_else(|| input.get("expected_transcript_hash"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let request_id = input
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(pairing_id)
                    .to_string();
                let seq = self.wait_seq.fetch_add(1, Ordering::SeqCst);
                let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
                {
                    let mut map = self.wait_cancels.write();
                    if let Some((_, prev_tx)) = map.insert(request_id.clone(), (seq, cancel_tx)) {
                        let _ = prev_tx.send(true);
                    }
                }
                // RAII cleanup guarantees wait_cancels never leaks on error, cancellation, or drop.
                let _guard = WaitCancelGuard {
                    map: &self.wait_cancels,
                    request_id: request_id.clone(),
                    seq,
                };
                let completion_path = build_secure_peer_completion_path(
                    &fence,
                    pairing_id,
                    expected_transcript_hash,
                );
                let mut terminal_state: Option<&'static str> = None;
                let mut completed_ok = false;
                let mut terminal_transcript = expected_transcript_hash.to_string();
                for _ in 0..30 {
                    if *cancel_rx.borrow() {
                        return Err(anyhow!("Secure pairing completion wait was cancelled."));
                    }
                    let resp = tokio::select! {
                        biased;
                        _ = wait_for_cancel(&mut cancel_rx) => {
                            return Err(anyhow!("Secure pairing completion wait was cancelled."));
                        }
                        res = state.hub_json_with_timeout(
                            fence.pid_override.as_deref(),
                            Method::GET,
                            &completion_path,
                            None,
                            HubAuthMode::NativeAdmin,
                            std::time::Duration::from_secs(610),
                        ) => res?,
                    };
                    if let Some(p_hash) = resp
                        .get("pairing")
                        .and_then(|p| p.get("transcript_hash"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        terminal_transcript = p_hash.to_string();
                    }
                    match classify_completion_response(&resp) {
                        CompletionPollOutcome::Completed => {
                            completed_ok = true;
                            break;
                        }
                        CompletionPollOutcome::Terminal(st) => {
                            terminal_state = Some(st);
                            break;
                        }
                        CompletionPollOutcome::Unavailable(msg) => {
                            return Err(anyhow!(msg));
                        }
                        CompletionPollOutcome::Continue => {}
                    }
                    tokio::select! {
                        biased;
                        _ = wait_for_cancel(&mut cancel_rx) => {
                            return Err(anyhow!("Secure pairing completion wait was cancelled."));
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                    }
                }
                if !completed_ok && terminal_state.is_none() {
                    return Err(anyhow!(
                        "Automatic pairing completion timed out. Check the current pairing status before trying again."
                    ));
                }
                if *cancel_rx.borrow() {
                    return Err(anyhow!("Secure pairing completion wait was cancelled."));
                }
                let status_path = build_secure_peer_status_path(&fence);
                let status_raw = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => {
                        return Err(anyhow!("Secure pairing completion wait was cancelled."));
                    }
                    res = state.hub_json(
                        fence.pid_override.as_deref(),
                        Method::GET,
                        &status_path,
                        None,
                        HubAuthMode::NativeAdmin,
                    ) => res?,
                };
                let mut normalized = enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&status_raw),
                    &fence,
                );
                if let Some(t_state) = terminal_state {
                    normalized["pairingCompletion"] = json!({
                        "pairingId": pairing_id,
                        "transcriptHash": terminal_transcript,
                        "state": t_state,
                    });
                }
                Ok(normalized)
            }
            "team-hub:secure-peer:completion-stop" => {
                let req_id = arg_str(1);
                if let Some((_, tx)) = self.wait_cancels.write().remove(req_id) {
                    let _ = tx.send(true);
                }
                Ok(json!(true))
            }
            "team-hub:secure-peer:cancel" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let pairing_id = arg_str(1);
                let body = build_secure_peer_confirmed_body(&fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/pairings/{}/cancel", pct_encode(pairing_id)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                let status_raw = if looks_like_control_status(&raw) {
                    raw
                } else {
                    let path = build_secure_peer_status_path(&fence);
                    state
                        .hub_json(fence.pid_override.as_deref(), Method::GET, &path, None, HubAuthMode::NativeAdmin)
                        .await?
                };
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&status_raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:activate" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_activate_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/pairings/{}/activate", pct_encode(pairing_id)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:approve" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_approve_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/pairings/{}/approve", pct_encode(pairing_id)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:reject" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_reject_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/pairings/{}/reject", pct_encode(pairing_id)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:connection:deactivate" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_deactivate_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/connections/{}/deactivate", pct_encode(cid)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:connection:endpoint" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_endpoint_body(&input, &fence)?;
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::PUT,
                        &format!("/api/admin/secure-peers/v1/connections/{}/endpoint", pct_encode(cid)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:connection:forget" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_forget_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/connections/{}/forget", pct_encode(cid)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:revoke" => {
                let tid = arg_str(1);
                let input = arg_val(2);
                let peer_id = input.get("peerId").or_else(|| input.get("peer_id")).and_then(|v| v.as_str()).unwrap_or("");
                let is_human_hub_auth = {
                    let rt = self.runtime.read();
                    rt.authenticated && !rt.server_managed && !rt.peer_authenticated
                };
                let raw = if is_human_hub_auth {
                    let body = build_team_hub_secure_peer_revoke_body(&input);
                    self.team_request(
                        state,
                        Method::POST,
                        &format!("/v1/teams/{}/secure-peers/{}/revoke", pct_encode(tid), pct_encode(peer_id)),
                        Some(body),
                        &[],
                        true,
                    )
                    .await?
                } else {
                    let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                    let body = build_secure_peer_revoke_body(&input, tid, &fence);
                    state
                        .hub_json(
                            fence.pid_override.as_deref(),
                            Method::POST,
                            &format!("/api/admin/secure-peers/v1/peers/{}/revoke", pct_encode(peer_id)),
                            Some(body),
                            HubAuthMode::NativeAdmin,
                        )
                        .await?
                };
                Ok(extract_revoked_peer_record(&raw, peer_id, tid))
            }
            "team-hub:secure-peer:route:publish" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let body = build_secure_peer_route_publish_body(&arg_val(1), &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        "/api/admin/secure-peers/v1/routes",
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                let status_raw = if looks_like_control_status(&raw) {
                    raw
                } else {
                    let path = build_secure_peer_status_path(&fence);
                    state
                        .hub_json(fence.pid_override.as_deref(), Method::GET, &path, None, HubAuthMode::NativeAdmin)
                        .await?
                };
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&status_raw),
                    &fence,
                ))
            }
            "team-hub:secure-peer:route:revoke" => {
                let fence = self.resolve_server_fence(state, &arg_val(0)).await?;
                let input = arg_val(1);
                let rid = input.get("routeId").or_else(|| input.get("route_id")).and_then(|v| v.as_str()).unwrap_or("");
                let body = build_secure_peer_route_revoke_body(&input, &fence);
                let raw = state
                    .hub_json(
                        fence.pid_override.as_deref(),
                        Method::POST,
                        &format!("/api/admin/secure-peers/v1/routes/{}/revoke", pct_encode(rid)),
                        Some(body),
                        HubAuthMode::NativeAdmin,
                    )
                    .await?;
                let status_raw = if looks_like_control_status(&raw) {
                    raw
                } else {
                    let path = build_secure_peer_status_path(&fence);
                    state
                        .hub_json(fence.pid_override.as_deref(), Method::GET, &path, None, HubAuthMode::NativeAdmin)
                        .await?
                };
                Ok(enrich_secure_peer_control_status(
                    normalize_secure_peer_control_status(&status_raw),
                    &fence,
                ))
            }

            _ => Err(anyhow!("Unsupported Team Hub channel: {channel}")),
        }
    }
}

struct WaitCancelGuard<'a> {
    map: &'a RwLock<HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>,
    request_id: String,
    seq: u64,
}

impl Drop for WaitCancelGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.map.write();
        if map
            .get(&self.request_id)
            .is_some_and(|(existing_seq, _)| *existing_seq == self.seq)
        {
            map.remove(&self.request_id);
        }
    }
}

async fn wait_for_cancel(rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() || *rx.borrow() {
            return;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompletionPollOutcome {
    Completed,
    Terminal(&'static str),
    Continue,
    Unavailable(String),
}

pub(crate) fn classify_completion_response(resp: &Value) -> CompletionPollOutcome {
    if let Some(comp_state) = resp.get("completion_state").and_then(|v| v.as_str()) {
        return match comp_state {
            "completed" => CompletionPollOutcome::Completed,
            "cancelled" => CompletionPollOutcome::Terminal("cancelled"),
            "expired" => CompletionPollOutcome::Terminal("expired"),
            "rejected" => CompletionPollOutcome::Terminal("rejected"),
            "unavailable" => {
                if resp.get("reason").and_then(|v| v.as_str())
                    == Some("observation_window_elapsed")
                {
                    CompletionPollOutcome::Continue
                } else {
                    let msg = resp
                        .get("message")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Automatic pairing completion stopped. Check the current pairing status before trying again.")
                        .to_string();
                    CompletionPollOutcome::Unavailable(msg)
                }
            }
            _ => CompletionPollOutcome::Unavailable(
                "Automatic pairing completion stopped. Check the current pairing status before trying again.".to_string(),
            ),
        };
    }
    let pairing_status = resp
        .get("pairing")
        .and_then(|p| p.get("status"))
        .and_then(|v| v.as_str())
        .or_else(|| resp.get("state").and_then(|v| v.as_str()));
    match pairing_status {
        Some("cancelled") => CompletionPollOutcome::Terminal("cancelled"),
        Some("expired") => CompletionPollOutcome::Terminal("expired"),
        Some("rejected") => CompletionPollOutcome::Terminal("rejected"),
        Some("approved" | "active" | "connected" | "completed") => {
            CompletionPollOutcome::Completed
        }
        _ if resp.get("completed").and_then(|v| v.as_bool()) == Some(true) => {
            CompletionPollOutcome::Completed
        }
        _ => CompletionPollOutcome::Continue,
    }
}

pub(crate) fn extract_host_team_hub_info(host_info: &Value) -> &Value {
    host_info
        .get("team_hub")
        .filter(|v| v.is_object())
        .unwrap_or(host_info)
}

fn base_url_uses_server_proxy(base_url: &str) -> bool {
    let trimmed = base_url.trim_end_matches('/');
    trimmed.ends_with("/api/team-hub-server")
        || trimmed.contains("/api/team-hub-server/")
        || trimmed.contains("/api/team-hub-secure/")
}

pub(crate) fn build_bootstrap_redeem_request(
    email: &str,
    display_name: &str,
    device_label: &str,
    proof: &str,
    request_id: Option<&str>,
    transport: &str,
) -> (Value, Vec<(&'static str, String)>) {
    // Pydantic BootstrapRequest uses extra="forbid": send ONLY email, display_name, device_label.
    let body = json!({
        "email": email,
        "display_name": display_name,
        "device_label": device_label,
    });
    let mut headers = vec![("X-Team-Hub-Bootstrap-Proof", proof.to_string())];
    // Never send X-Team-Hub-Bootstrap-Request-Id on loopback transport (service.py returns HTTP 403).
    if transport != "loopback" {
        if let Some(req_id) = request_id.filter(|s| !s.is_empty()) {
            headers.push(("X-Team-Hub-Bootstrap-Request-Id", req_id.to_string()));
        }
    }
    (body, headers)
}

fn resolve_secret_input(
    state: &DesktopHostState,
    purpose: &str,
    candidates: &[&Value],
    raw_fallback: Option<&str>,
    explicit_keys: &[&str],
    missing_err: &str,
) -> Result<String> {
    for candidate in candidates {
        if let Some(handle) = non_empty_str(candidate, &["secretHandle", "secret_handle"]) {
            return state
                .take_ephemeral_secret(purpose, handle)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "Selected secret handle is invalid or expired. Please select the secret file again."
                    )
                });
        }
    }
    for candidate in candidates {
        if let Some(val) = non_empty_str(candidate, explicit_keys)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(val.to_string());
        }
    }
    if let Some(val) = raw_fallback.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(val.to_string());
    }
    Err(anyhow!("{missing_err}"))
}

pub(crate) const MAX_UPLOAD_CHUNK_BYTES: usize = 1_048_576; // 1 MiB (< 2 MiB Axum & < 8 MiB Python caps)
pub(crate) const MAX_DOWNLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024; // 4 MiB (< 8 MiB secure-peer response cap)
const MAX_TEAM_MAIL_THREAD_PAGE_ITEMS: u64 = 25;

pub(crate) fn effective_upload_chunk_bytes(capabilities: Option<&Value>) -> usize {
    let declared = capabilities
        .and_then(|c| c.get("team_messages_v1").or_else(|| c.get("team_messages")))
        .and_then(|tm| tm.get("attachments"))
        .and_then(|a| a.get("chunk_bytes"))
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(MAX_UPLOAD_CHUNK_BYTES);
    declared.min(MAX_UPLOAD_CHUNK_BYTES).max(1)
}

fn parse_content_range_total(header_val: &str) -> Option<usize> {
    let (_, total_part) = header_val.trim().rsplit_once('/')?;
    total_part.trim().parse::<usize>().ok()
}

fn is_safe_attachment_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains("..")
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
}

pub(crate) fn attachment_scope_hash(profile_id: &str) -> String {
    hex::encode(Sha256::digest(profile_id.as_bytes()))
}

fn read_attachment_sidecar_media_type(file_path: &std::path::Path) -> Option<String> {
    let fname = file_path.file_name()?.to_str()?;
    let meta_path = file_path.with_file_name(format!("{fname}.meta.json"));
    let raw = std::fs::read_to_string(meta_path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    parsed
        .get("media_type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn atomic_write_file(dest: &std::path::Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow!("Invalid target path without parent"))?;
    let fname = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{fname}.{}.tmp", Uuid::new_v4()));
    std::fs::write(&tmp_path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ServerFenceContext {
    pid_override: Option<String>,
    profile_id: String,
    profile_generation: u64,
    server_identity: String,
    server_instance_id: String,
    server_name: String,
    endpoint_update_available: bool,
    auto_completion_available: bool,
}

fn str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = v.get(*key).and_then(|x| x.as_str()) {
            return Some(s);
        }
    }
    None
}

fn non_empty_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    str_field(v, keys).filter(|s| !s.is_empty())
}

fn opt_idempotency_key(input: &Value) -> String {
    non_empty_str(input, &["idempotencyKey", "idempotency_key"])
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn unwrap_field(mut resp: Value, field: &str) -> Value {
    if let Some(obj) = resp.as_object_mut() {
        if let Some(inner) = obj.remove(field) {
            return inner;
        }
    }
    resp
}

fn inject_team_id(val: &mut Value, team_id: &str) {
    if !team_id.is_empty() {
        if let Some(obj) = val.as_object_mut() {
            obj.entry("team_id".to_string()).or_insert_with(|| json!(team_id));
        }
    }
}

fn inject_team_message_context(msg: &mut Value, team_id: &str) {
    inject_team_id(msg, team_id);
    if let Some(atts) = msg.get_mut("attachments").and_then(|v| v.as_array_mut()) {
        for att in atts {
            inject_team_id(att, team_id);
        }
    }
}

pub(crate) fn inject_skill_team_context(val: &mut Value, team_id: &str) {
    inject_team_id(val, team_id);
    if let Some(atts) = val.get_mut("attachments").and_then(|v| v.as_array_mut()) {
        for att in atts {
            inject_team_id(att, team_id);
        }
    }
    if let Some(latest) = val.get_mut("latest_version").filter(|v| v.is_object()) {
        inject_skill_team_context(latest, team_id);
    }
    if let Some(ver) = val.get_mut("version").filter(|v| v.is_object()) {
        inject_skill_team_context(ver, team_id);
    }
    if let Some(versions) = val.get_mut("versions").and_then(|v| v.as_array_mut()) {
        for ver in versions {
            inject_skill_team_context(ver, team_id);
        }
    }
}

fn build_team_details(
    scope: Value,
    team: Value,
    members_resp: &Value,
    nodes_resp: &Value,
    channels_resp: &Value,
    principal: Option<&Value>,
) -> Value {
    let members_arr = members_resp
        .get("members")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let members_has_more = members_resp
        .get("has_more")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let members_next_cursor = members_resp
        .get("next_cursor")
        .cloned()
        .unwrap_or(Value::Null);

    let principal_id = principal
        .and_then(|p| p.get("id"))
        .and_then(|v| v.as_str());
    let listed_membership = principal_id.and_then(|pid| {
        members_arr
            .iter()
            .find(|m| m.get("principal_id").and_then(|v| v.as_str()) == Some(pid))
            .cloned()
    });
    let membership = listed_membership.unwrap_or_else(|| {
        json!({
            "principal_id": principal_id.unwrap_or(""),
            "display_name": principal
                .and_then(|p| p.get("display_name"))
                .and_then(|v| v.as_str())
                .unwrap_or("Owner"),
            "email": principal
                .and_then(|p| p.get("email"))
                .cloned()
                .unwrap_or(Value::Null),
            "role": team
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("member"),
            "status": team
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("active"),
        })
    });

    json!({
        "scope": scope,
        "team": team,
        "membership": membership,
        "members": members_arr,
        "membersHasMore": members_has_more,
        "membersNextCursor": members_next_cursor,
        "nodes": nodes_resp.get("nodes").cloned().unwrap_or_else(|| json!([])),
        "channels": channels_resp.get("channels").cloned().unwrap_or_else(|| json!([])),
    })
}

fn build_members_path(tid: &str, cursor: Option<&str>) -> String {
    match cursor.filter(|c| !c.is_empty()) {
        Some(c) => format!(
            "/v1/teams/{}/members?cursor={}&limit=50",
            pct_encode(tid),
            pct_encode(c)
        ),
        None => format!("/v1/teams/{}/members", pct_encode(tid)),
    }
}

fn wrap_network_deletions_result(status: u16, parsed: Value, path: &str) -> Result<Value> {
    if matches!(status, 404 | 405 | 501) {
        return Ok(json!({
            "supported": false,
            "reason": "unsupported",
        }));
    }
    if !(200..300).contains(&status) {
        let msg = parsed
            .get("message")
            .or_else(|| parsed.get("detail"))
            .or_else(|| parsed.get("error").and_then(|e| e.get("message").or(Some(e))))
            .and_then(|s| s.as_str())
            .map(String::from)
            .unwrap_or_else(|| format!("Team Hub HTTP {status} ({path})"));
        return Err(anyhow!(msg));
    }
    Ok(json!({
        "supported": true,
        "page": parsed,
    }))
}

fn decode_utf8_prefix(bytes: &[u8], truncated: bool) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(s.to_string()),
        Err(e) if truncated && e.error_len().is_none() => {
            // Trailing incomplete multi-byte UTF-8 sequence at truncation boundary: omit it.
            let valid = std::str::from_utf8(&bytes[..e.valid_up_to()])
                .map_err(|_| anyhow!("This text attachment is not valid UTF-8."))?;
            Ok(valid.to_string())
        }
        Err(_) => Err(anyhow!("This text attachment is not valid UTF-8.")),
    }
}

fn build_attachment_cache_result(
    attachment: Value,
    media_url: &str,
    bytes: &[u8],
    preview_bytes: Option<u64>,
) -> Result<Value> {
    let mut out = json!({
        "attachment": attachment,
        "media_url": media_url,
    });
    if let Some(req_bytes) = preview_bytes {
        const MAX_PREVIEW_BYTES: usize = 512 * 1024;
        let preview_len = (req_bytes as usize).min(bytes.len()).min(MAX_PREVIEW_BYTES);
        let truncated = bytes.len() > preview_len;
        let text = decode_utf8_prefix(&bytes[..preview_len], truncated)?;
        out["text_preview"] = json!({
            "text": text,
            "byte_size": preview_len,
            "truncated": truncated,
        });
    }
    Ok(out)
}

// ── Capabilities (TeamNetworkCapabilities & TeamMessagesCapability) ────────────────────────

pub(crate) fn default_team_network_capabilities() -> Value {
    json!({
        "available": true,
        "version": 1,
        "logical_servers": true,
        "agent_registry": true,
        "bulletin": true,
        "mailbox": true,
        "delivery_receipts": ["delivered", "read"],
        "passive_requests": true,
        "server_invites": false,
        "skill_attachments": false,
        "dispatch": false,
        "max_agents_per_server": 256,
        "max_page_items": 100,
        "max_body_bytes": 65536,
    })
}

pub(crate) fn default_team_messages_capabilities() -> Value {
    json!({
        "available": true,
        "version": 1,
        "kinds": ["message", "skill"],
        "recipient_kinds": ["server", "human", "all"],
        "max_body_bytes": 49152,
        "max_recipients_per_message": 16,
        "max_page_items": 100,
        "attachments": {
            "max_bytes_per_file": 52428800_u64,
            "max_files_per_message": 16,
            "max_bytes_per_message": 104857600_u64,
            "chunk_bytes": 8388608_u64,
            "range_downloads": true,
            "team_quota_bytes": 1073741824_u64,
        },
        "skills": {
            "slug_pattern": "^[a-z0-9][a-z0-9-]{0,63}$",
            "max_per_team": 500,
            "max_versions_per_skill": 200,
            "max_tags": 8,
        },
    })
}

fn merge_object_defaults(base: &mut Value, defaults: Value) {
    if let (Some(dst), Some(src)) = (base.as_object_mut(), defaults.as_object()) {
        for (k, v) in src {
            match dst.get_mut(k) {
                Some(existing) if existing.is_object() && v.is_object() => {
                    merge_object_defaults(existing, v.clone());
                }
                Some(existing) if !existing.is_null() => {}
                _ => {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

pub(crate) fn resolve_team_network_capabilities(health_caps: Option<&Value>) -> Value {
    match health_caps.and_then(|c| c.get("team_network_v1")).filter(|v| v.is_object()) {
        Some(v) => {
            let mut merged = v.clone();
            merge_object_defaults(&mut merged, default_team_network_capabilities());
            merged
        }
        None => default_team_network_capabilities(),
    }
}

pub(crate) fn resolve_team_messages_capabilities(
    health_caps: Option<&Value>,
    schema_version: Option<u64>,
    health_checked: bool,
) -> Result<Value> {
    let mut cap = match health_caps {
        Some(caps) => {
            let tm = caps
                .get("team_messages_v1")
                .or_else(|| caps.get("team_messages"))
                .filter(|v| v.is_object());
            match tm {
                Some(v)
                    if v.get("available").and_then(|a| a.as_bool()) != Some(false) =>
                {
                    let mut merged = v.clone();
                    merge_object_defaults(&mut merged, default_team_messages_capabilities());
                    merged
                }
                _ => return Err(anyhow!("Team Hub does not support Team Messages yet.")),
            }
        }
        None if health_checked => {
            return Err(anyhow!("Team Hub does not support Team Messages yet."));
        }
        None => default_team_messages_capabilities(),
    };
    if let Some(obj) = cap.as_object_mut() {
        if schema_version.is_some_and(|v| v >= 17) {
            obj.entry("skill_announcement_deletion".to_string())
                .or_insert_with(|| json!(true));
        }
        if let Some(caps) = health_caps {
            if caps
                .get("team_host_content_deletion_v1")
                .is_some_and(|c| {
                    c.get("available").and_then(|v| v.as_bool()) == Some(true)
                        && c.get("version").and_then(|v| v.as_u64()) == Some(1)
                })
            {
                obj.entry("host_content_deletion".to_string())
                    .or_insert_with(|| json!(true));
            }
            for (src_key, dst_key) in [
                ("team_all_servers_alias_v1", "all_servers"),
                ("team_mail_subjects_v1", "mail_subjects"),
                ("team_mail_threads_v1", "mail_threads"),
                ("team_message_search_v1", "search"),
                ("team_mailbox_state_v1", "mailbox_state"),
            ] {
                if let Some(sub) = caps.get(src_key).filter(|v| v.is_object()) {
                    obj.entry(dst_key.to_string()).or_insert_with(|| sub.clone());
                }
            }
        }
    }
    Ok(cap)
}

// ── Team Hub / Team Network snake_case Request Builders ────────────────────────────────────

fn build_server_role_configure_body(input: &Value, fence: &ServerFenceContext) -> Value {
    let role = input.get("role").and_then(|v| v.as_str()).unwrap_or("host");
    let server_name = non_empty_str(input, &["serverName", "server_name"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&fence.server_name);
    let mut body = json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "confirmed": true,
        "server_name": server_name,
    });
    if role == "host" {
        if let Some(net) = non_empty_str(input, &["networkName", "network_name"])
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body["network_name"] = json!(net);
        }
        if input
            .get("renameOnly")
            .or_else(|| input.get("require_existing_host"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            body["require_existing_host"] = json!(true);
        }
    }
    body
}

fn build_node_enrollment_body(input: &Value) -> Value {
    let mut body = json!({
        "server_identity": str_field(input, &["serverIdentity", "server_identity"]).unwrap_or(""),
        "display_name": str_field(input, &["displayName", "display_name"]).unwrap_or(""),
        "public_key": str_field(input, &["publicKey", "public_key"]).unwrap_or(""),
    });
    if let Some(ttl) = input
        .get("ttlSeconds")
        .or_else(|| input.get("ttl_seconds"))
        .and_then(|v| v.as_u64())
    {
        body["ttl_seconds"] = json!(ttl);
    }
    body
}

fn build_create_channel_body(
    input: &Value,
    is_direct: bool,
    principal_id: Option<&str>,
) -> Value {
    let idem = opt_idempotency_key(input);
    if is_direct {
        let mut participants: Vec<String> = input
            .get("participant_principal_ids")
            .or_else(|| input.get("participantPrincipalIds"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if participants.is_empty() {
            if let Some(self_pid) = principal_id.filter(|s| !s.is_empty()) {
                participants.push(self_pid.to_string());
            }
            if let Some(other) = non_empty_str(input, &["participantPrincipalId", "participant_principal_id"]) {
                if !participants.iter().any(|p| p == other) {
                    participants.push(other.to_string());
                }
            }
        }
        return json!({
            "kind": "direct",
            "visibility": "private",
            "participant_principal_ids": participants,
            "idempotency_key": idem,
        });
    }
    let kind = str_field(input, &["kind"]).unwrap_or("board");
    let visibility = str_field(input, &["visibility"]).unwrap_or("team");
    let mut body = json!({
        "kind": kind,
        "visibility": visibility,
        "idempotency_key": idem,
    });
    if let Some(slug) = non_empty_str(input, &["slug"]) {
        body["slug"] = json!(slug);
    }
    if let Some(name) = non_empty_str(input, &["displayName", "display_name"]) {
        body["display_name"] = json!(name);
    }
    if let Some(arr) = input
        .get("participant_principal_ids")
        .or_else(|| input.get("participantPrincipalIds"))
        .and_then(|v| v.as_array())
    {
        body["participant_principal_ids"] = Value::Array(arr.clone());
    } else if visibility == "private" {
        if let Some(self_pid) = principal_id.filter(|s| !s.is_empty()) {
            body["participant_principal_ids"] = json!([self_pid]);
        }
    }
    body
}

fn build_post_message_body(input: &Value) -> Value {
    let body_format = match str_field(input, &["bodyFormat", "body_format"]) {
        Some("markdown") => "markdown",
        _ => "plain",
    };
    let kind = match str_field(input, &["kind"]) {
        Some("announcement") => "announcement",
        _ => "post",
    };
    let mut body = json!({
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "kind": kind,
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(root) = non_empty_str(input, &["threadRootMessageId", "thread_root_message_id"]) {
        body["thread_root_message_id"] = json!(root);
    }
    if let Some(parent) = non_empty_str(input, &["parentMessageId", "parent_message_id"]) {
        body["parent_message_id"] = json!(parent);
    }
    body
}

fn build_register_agent_body(input: &Value) -> Value {
    json!({
        "external_agent_id": str_field(input, &["externalAgentId", "external_agent_id"]).unwrap_or(""),
        "backend": str_field(input, &["backend"]).unwrap_or("other"),
        "display_name": str_field(input, &["displayName", "display_name"]).unwrap_or(""),
        "idempotency_key": opt_idempotency_key(input),
    })
}

fn build_post_bulletin_body(input: &Value) -> Value {
    let body_format = str_field(input, &["bodyFormat", "body_format"]).unwrap_or("markdown");
    let mut body = json!({
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(reply_to) = non_empty_str(input, &["replyToPostId", "reply_to_post_id"]) {
        body["reply_to_post_id"] = json!(reply_to);
    }
    body
}

fn build_send_mailbox_body(input: &Value) -> Value {
    let body_format = str_field(input, &["bodyFormat", "body_format"]).unwrap_or("markdown");
    let mut body = json!({
        "to": input.get("to").cloned().unwrap_or(Value::Null),
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(from_agent) = non_empty_str(input, &["fromAgentId", "from_agent_id"]) {
        body["from_agent_id"] = json!(from_agent);
    }
    body
}

fn build_delivery_receipt_body(input: &Value) -> Value {
    let mut body = json!({
        "state": str_field(input, &["state"]).unwrap_or("read"),
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(kind) = non_empty_str(input, &["addressKind", "address_kind"]) {
        body["address_kind"] = json!(kind);
    }
    if let Some(id) = non_empty_str(input, &["addressId", "address_id"]) {
        body["address_id"] = json!(id);
    }
    body
}

fn build_create_passive_request_body(input: &Value) -> Value {
    let mut body = build_send_mailbox_body(input);
    if let Some(exp) = input
        .get("expiresInSeconds")
        .or_else(|| input.get("expires_in_seconds"))
        .and_then(|v| v.as_u64())
    {
        body["expires_in_seconds"] = json!(exp);
    }
    body
}

fn build_reply_passive_request_body(input: &Value) -> Value {
    let body_format = str_field(input, &["bodyFormat", "body_format"]).unwrap_or("markdown");
    let mut body = json!({
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(from_agent) = non_empty_str(input, &["fromAgentId", "from_agent_id"]) {
        body["from_agent_id"] = json!(from_agent);
    }
    body
}

fn build_team_messages_list_query(q: &Value) -> String {
    let box_name = q.get("box").and_then(|v| v.as_str()).unwrap_or("inbox");
    let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
    let mut qs = format!(
        "box={}&limit={limit}&include_mailbox_state=true&include_mail_subject=true&include_revision=1",
        pct_encode(box_name)
    );
    if q.get("includeMailboxCoverage").and_then(|v| v.as_bool()) != Some(false) {
        qs.push_str("&include_mailbox_coverage=1");
    }
    for (js_k, api_k) in [
        ("q", "q"),
        ("addressKind", "address_kind"),
        ("addressId", "address_id"),
        ("fromKind", "from_kind"),
        ("fromId", "from_id"),
        ("since", "since"),
        ("afterArrivalId", "after_arrival_id"),
    ] {
        if let Some(val) = q
            .get(js_k)
            .or_else(|| q.get(api_k))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            qs.push_str(&format!("&{api_k}={}", pct_encode(val)));
        }
    }
    if let Some(seq) = q
        .get("afterSequence")
        .or_else(|| q.get("after_sequence"))
        .and_then(|v| v.as_u64())
    {
        qs.push_str(&format!("&after_sequence={seq}"));
    }
    if q.get("unread").and_then(|v| v.as_bool()).unwrap_or(false) {
        qs.push_str("&unread=1");
    }
    qs
}

fn build_team_message_get_query() -> &'static str {
    "include_mailbox_state=true&include_mail_subject=true&include_revision=1"
}

pub(crate) fn build_team_message_thread_query(q: &Value) -> String {
    let after = q
        .get("afterSequence")
        .or_else(|| q.get("after_sequence"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let limit = q
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(MAX_TEAM_MAIL_THREAD_PAGE_ITEMS)
        .clamp(1, MAX_TEAM_MAIL_THREAD_PAGE_ITEMS);
    format!("after_sequence={after}&limit={limit}")
}

fn build_create_team_message_body(input: &Value) -> Value {
    let kind = str_field(input, &["kind"]).unwrap_or("message");
    let body_format = str_field(input, &["bodyFormat", "body_format"]).unwrap_or("markdown");
    let recipients = input
        .get("recipients")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let attachment_ids = input
        .get("attachmentIds")
        .or_else(|| input.get("attachment_ids"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut body = json!({
        "kind": kind,
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "recipients": recipients,
        "attachment_ids": attachment_ids,
        "idempotency_key": opt_idempotency_key(input),
    });
    if let Some(title) = non_empty_str(input, &["title"]) {
        body["title"] = json!(title);
    }
    if let Some(reply_to) = non_empty_str(input, &["inReplyToMessageId", "in_reply_to_message_id"]) {
        body["in_reply_to_message_id"] = json!(reply_to);
    }
    if let Some(skill) = input.get("skill").filter(|v| v.is_object()) {
        let mut s_out = json!({
            "slug": str_field(skill, &["slug"]).unwrap_or(""),
        });
        if let Some(summary) = non_empty_str(skill, &["summary"]) {
            s_out["summary"] = json!(summary);
        }
        if let Some(tags) = skill.get("tags").filter(|v| v.is_array()) {
            s_out["tags"] = tags.clone();
        }
        if let Some(note) = non_empty_str(skill, &["changeNote", "change_note"]) {
            s_out["change_note"] = json!(note);
        }
        if let Some(ver) = skill
            .get("expectedVersion")
            .or_else(|| skill.get("expected_version"))
            .and_then(|v| v.as_u64())
        {
            s_out["expected_version"] = json!(ver);
        }
        body["skill"] = s_out;
    }
    if let Some(prov) = input.get("provenance").filter(|v| v.is_object()) {
        body["provenance"] = prov.clone();
    }
    body
}

fn build_team_message_receipt_body(input: &Value) -> Value {
    build_delivery_receipt_body(input)
}

fn build_team_message_mailbox_state_body(input: &Value) -> Value {
    json!({
        "address_kind": str_field(input, &["addressKind", "address_kind"]).unwrap_or("server"),
        "address_id": str_field(input, &["addressId", "address_id"]).unwrap_or(""),
        "unread": input.get("unread").and_then(|v| v.as_bool()).unwrap_or(false),
        "expected_version": input
            .get("expectedVersion")
            .or_else(|| input.get("expected_version"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        "idempotency_key": opt_idempotency_key(input),
    })
}

fn build_revise_team_message_body(input: &Value) -> Value {
    let body_format = str_field(input, &["bodyFormat", "body_format"]).unwrap_or("markdown");
    json!({
        "body": str_field(input, &["body"]).unwrap_or(""),
        "body_format": body_format,
        "expected_version": input
            .get("expectedVersion")
            .or_else(|| input.get("expected_version"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1),
        "idempotency_key": opt_idempotency_key(input),
    })
}

fn build_dismiss_team_message_body(input: &Value) -> Value {
    json!({
        "address_kind": str_field(input, &["addressKind", "address_kind"]).unwrap_or("server"),
        "address_id": str_field(input, &["addressId", "address_id"]).unwrap_or(""),
        "idempotency_key": opt_idempotency_key(input),
    })
}

fn build_skill_pin_body(input: &Value) -> Value {
    json!({
        "pinned": input.get("pinned").and_then(|v| v.as_bool()).unwrap_or(true),
        "idempotency_key": opt_idempotency_key(input),
    })
}

fn build_skill_archive_body(input: &Value) -> Value {
    json!({
        "archived": input.get("archived").and_then(|v| v.as_bool()).unwrap_or(true),
        "idempotency_key": opt_idempotency_key(input),
    })
}

// ── Secure Peer Normalizers, Parsers & Request Builders ────────────────────────────────────

const SECURE_PEER_DEFAULT_PORT: u16 = 7851;
const SECURE_PEER_DEFAULT_HEARTBEAT_SECONDS: u64 = 30;
const SECURE_PEER_DEFAULT_LEASE_SECONDS: u64 = 90;

fn automatic_pairing_completion_available(value: Option<&Value>) -> bool {
    let Some(c) = value.and_then(|v| v.as_object()) else {
        return false;
    };
    c.get("available").and_then(|v| v.as_bool()) == Some(true)
        && c.get("version").and_then(|v| v.as_u64()) == Some(1)
        && c.get("completion_path").and_then(|v| v.as_str())
            == Some("/api/admin/secure-peers/v1/pairings/{pairing_id}/completion")
        && c.get("max_wait_seconds").and_then(|v| v.as_u64()) == Some(600)
}

fn secure_peer_endpoint_update_available(value: Option<&Value>) -> bool {
    let Some(c) = value.and_then(|v| v.as_object()) else {
        return false;
    };
    c.get("available").and_then(|v| v.as_bool()) == Some(true)
        && c.get("version").and_then(|v| v.as_u64()) == Some(1)
        && c.get("endpoint_update_version").and_then(|v| v.as_u64()) == Some(1)
        && c.get("endpoint_update_path").and_then(|v| v.as_str())
            == Some("/api/admin/secure-peers/v1/connections/{connection_id}/endpoint")
}

fn looks_like_control_status(v: &Value) -> bool {
    v.get("host").is_some() || v.get("pairings").is_some()
}

fn validate_secure_peer_ipv4(value: &str) -> Result<String> {
    if value.trim() != value || value.is_empty() {
        return Err(anyhow!("Enter a canonical non-loopback IPv4 address."));
    }
    let parts: Vec<&str> = value.split('.').collect();
    if parts.len() != 4 {
        return Err(anyhow!("Enter a canonical non-loopback IPv4 address."));
    }
    let mut octets = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(anyhow!("Enter a canonical non-loopback IPv4 address."));
        }
        let n: u8 = part
            .parse()
            .map_err(|_| anyhow!("Enter a canonical non-loopback IPv4 address."))?;
        octets[i] = n;
    }
    if octets[0] == 0
        || octets[0] == 127
        || octets[0] >= 224
        || (octets[0] == 169 && octets[1] == 254)
    {
        return Err(anyhow!("Enter a canonical non-loopback IPv4 address."));
    }
    Ok(value.to_string())
}

fn validate_secure_peer_port(port: u64) -> Result<u16> {
    if !(1024..=65535).contains(&port) {
        return Err(anyhow!(
            "Enter a canonical secure pairing port from 1024 through 65535."
        ));
    }
    Ok(port as u16)
}

fn pct_decode_query_value(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_secure_peer_endpoint(value: &str) -> Result<(String, u16)> {
    if value.is_empty()
        || value.trim() != value
        || value.len() > 64
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#' | '\\'))
    {
        return Err(anyhow!(
            "Enter a literal IPv4 address, optionally followed by :port."
        ));
    }
    let pieces: Vec<&str> = value.split(':').collect();
    if pieces.len() > 2 {
        return Err(anyhow!(
            "Enter a literal IPv4 address, optionally followed by :port."
        ));
    }
    let host = validate_secure_peer_ipv4(pieces[0])?;
    let port = if pieces.len() == 2 {
        let p_str = pieces[1];
        if p_str.starts_with('0') || !p_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(anyhow!(
                "Enter a canonical secure pairing port from 1024 through 65535."
            ));
        }
        let parsed: u64 = p_str
            .parse()
            .map_err(|_| anyhow!("Enter a canonical secure pairing port from 1024 through 65535."))?;
        validate_secure_peer_port(parsed)?
    } else {
        SECURE_PEER_DEFAULT_PORT
    };
    Ok((host, port))
}

pub(crate) fn parse_secure_peer_join_target(value: &str) -> Result<(String, u16, Option<String>)> {
    if !value.starts_with("agentsdock:") {
        let (host, port) = parse_secure_peer_endpoint(value)?;
        return Ok((host, port, None));
    }
    if value.len() > 512 || value.trim() != value || value.contains('#') {
        return Err(anyhow!("The secure pairing link is invalid."));
    }
    let query = value
        .strip_prefix("agentsdock://secure-peer/join?")
        .ok_or_else(|| anyhow!("The secure pairing link is invalid."))?;
    let mut host_val: Option<String> = None;
    let mut port_val: Option<u16> = None;
    let mut fp_val: Option<String> = None;
    let mut count = 0usize;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            return Err(anyhow!("The secure pairing link is invalid."));
        };
        count += 1;
        match k {
            "host" if host_val.is_none() => {
                host_val = Some(validate_secure_peer_ipv4(&pct_decode_query_value(v))?);
            }
            "port" if port_val.is_none() => {
                let decoded = pct_decode_query_value(v);
                if decoded.starts_with('0') || !decoded.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(anyhow!("The secure pairing link is invalid."));
                }
                let p: u64 = decoded
                    .parse()
                    .map_err(|_| anyhow!("The secure pairing link is invalid."))?;
                port_val = Some(validate_secure_peer_port(p)?);
            }
            "fingerprint" if fp_val.is_none() => {
                let decoded = pct_decode_query_value(v).to_ascii_lowercase();
                let hex_part = decoded
                    .strip_prefix("sha256:")
                    .ok_or_else(|| anyhow!("The secure pairing link fingerprint is invalid."))?;
                if hex_part.len() != 64 || !hex_part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    return Err(anyhow!("The secure pairing link fingerprint is invalid."));
                }
                fp_val = Some(decoded);
            }
            _ => return Err(anyhow!("The secure pairing link is invalid.")),
        }
    }
    if count != 3 {
        return Err(anyhow!("The secure pairing link is invalid."));
    }
    match (host_val, port_val, fp_val) {
        (Some(h), Some(p), Some(fp)) => Ok((h, p, Some(fp))),
        _ => Err(anyhow!("The secure pairing link is invalid.")),
    }
}

fn legacy_trust_state(status: &str) -> &'static str {
    match status {
        "requesting" | "pending_approval" => "pending",
        "approved" | "connected" => "approved",
        "revoked" => "revoked",
        "rejected" => "rejected",
        "expired" => "expired",
        _ => "error",
    }
}

fn legacy_transport_state(status: &str) -> &'static str {
    match status {
        "connected" => "online",
        "revoked" => "revoked",
        _ => "disconnected",
    }
}

fn normalize_pairing_status(raw: &Value) -> &'static str {
    if raw.get("revoked").and_then(|v| v.as_bool()) == Some(true) {
        return "revoked";
    }
    if let Some(status) = str_field(raw, &["status"]) {
        return match status {
            "requesting" => "requesting",
            "pending_approval" | "pending" => "pending_approval",
            "approved" => "approved",
            "connected" | "active" => "connected",
            "rejected" | "cancelled" => "rejected",
            "revoked" => "revoked",
            "expired" => "expired",
            _ => "error",
        };
    }
    if raw.get("revoked").and_then(|v| v.as_bool()) == Some(false)
        && non_empty_str(raw, &["peer_id"]).is_some()
    {
        return "approved";
    }
    "requesting"
}

/// Pure normalizer converting a Hub snake_case pairing/peer object into exact Electron
/// camelCase `SecurePeerPairing` (`electron/src/shared/secure-peer.ts`).
pub(crate) fn normalize_secure_peer_pairing(raw: &Value) -> Value {
    let status = normalize_pairing_status(raw);
    let is_rust_trusted_peer = str_field(raw, &["status"]).is_none()
        && raw.get("revoked").and_then(|v| v.as_bool()) == Some(false)
        && non_empty_str(raw, &["peer_id"]).is_some();
    let trust_state = str_field(raw, &["trust_state", "trustState"]).unwrap_or_else(|| {
        if is_rust_trusted_peer {
            "trusted"
        } else {
            legacy_trust_state(status)
        }
    });
    let transport_state = str_field(raw, &["transport_state", "transportState"])
        .unwrap_or_else(|| legacy_transport_state(status));
    let id = str_field(raw, &["id", "pairing_id", "peer_id"]).unwrap_or("");
    let direction = str_field(raw, &["direction"]).unwrap_or_else(|| {
        if raw.get("peer_id").is_some() && raw.get("pairing_id").is_none() {
            "incoming"
        } else {
            "outgoing"
        }
    });
    let remote_endpoint = str_field(raw, &["remote_endpoint", "remoteEndpoint"])
        .map(String::from)
        .unwrap_or_else(|| match (
            str_field(raw, &["host", "host_ip"]),
            raw.get("port").and_then(|v| v.as_u64()),
        ) {
            (Some(h), Some(p)) if !h.is_empty() => format!("{h}:{p}"),
            (Some(h), None) if !h.is_empty() => format!("{h}:{SECURE_PEER_DEFAULT_PORT}"),
            _ => String::new(),
        });
    let sas_words = raw
        .get("sas_words")
        .or_else(|| raw.get("sasWords"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let requested_scopes = raw
        .get("requested_scopes")
        .or_else(|| raw.get("requestedScopes"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let granted_scopes = raw
        .get("granted_scopes")
        .or_else(|| raw.get("grantedScopes"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut out = json!({
        "id": id,
        "direction": direction,
        "status": status,
        "trustState": trust_state,
        "transportState": transport_state,
        "peerServerIdentity": str_field(raw, &["peer_server_identity", "peerServerIdentity"]).unwrap_or(""),
        "peerDisplayName": str_field(raw, &["peer_display_name", "peerDisplayName", "display_name"]).unwrap_or(""),
        "remoteEndpoint": remote_endpoint,
        "hostServerIdentity": str_field(raw, &["host_server_identity", "hostServerIdentity"]).unwrap_or(""),
        "hostCaFingerprint": str_field(raw, &["host_ca_fingerprint", "hostCaFingerprint"]).unwrap_or(""),
        "peerPublicKeyFingerprint": str_field(raw, &["peer_public_key_fingerprint", "peerPublicKeyFingerprint"]).unwrap_or(""),
        "transcriptHash": str_field(raw, &["transcript_hash", "transcriptHash"]).unwrap_or(""),
        "sasWords": sas_words,
        "requestedScopes": requested_scopes,
        "grantedScopes": granted_scopes,
        "teamId": raw.get("team_id").or_else(|| raw.get("teamId")).cloned().unwrap_or(Value::Null),
        "teamDisplayName": raw.get("team_display_name").or_else(|| raw.get("teamDisplayName")).cloned().unwrap_or(Value::Null),
        "hubIdentity": raw.get("hub_id").or_else(|| raw.get("hubIdentity")).cloned().unwrap_or(Value::Null),
        "connectionId": raw
            .get("connection_id")
            .or_else(|| raw.get("connectionId"))
            .filter(|v| !v.is_null())
            .or_else(|| raw.get("peer_id").filter(|v| !v.is_null()))
            .cloned()
            .unwrap_or(Value::Null),
        "localProxyBasePath": raw.get("local_proxy_base_path").or_else(|| raw.get("localProxyBasePath")).cloned().unwrap_or(Value::Null),
        "certificateExpiresAt": raw.get("certificate_expires_at").or_else(|| raw.get("certificateExpiresAt")).cloned().unwrap_or(Value::Null),
        "certificateFingerprint": raw.get("certificate_fingerprint").or_else(|| raw.get("certificateFingerprint")).cloned().unwrap_or(Value::Null),
        "lastSeenAt": raw.get("last_seen_at").or_else(|| raw.get("lastSeenAt")).cloned().unwrap_or(Value::Null),
        "expiresAt": raw.get("expires_at").or_else(|| raw.get("expiresAt")).cloned().unwrap_or(Value::Null),
        "error": raw.get("error").or_else(|| raw.get("reason")).cloned().unwrap_or(Value::Null),
    });
    if let Some(coa) = raw
        .get("complete_on_approval")
        .or_else(|| raw.get("completeOnApproval"))
        .and_then(|v| v.as_bool())
    {
        out["completeOnApproval"] = json!(coa);
    }
    out
}

fn normalize_secure_peer_host(raw: &Value) -> Value {
    let enabled = raw.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
    let available = raw
        .get("available")
        .and_then(|v| v.as_bool())
        .unwrap_or(enabled);
    let listen_port = raw
        .get("listen_port")
        .or_else(|| raw.get("listenPort"))
        .and_then(|v| v.as_u64())
        .unwrap_or(SECURE_PEER_DEFAULT_PORT as u64);
    let advertised_hosts = raw
        .get("advertised_hosts")
        .or_else(|| raw.get("advertisedHosts"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    json!({
        "available": available,
        "enabled": enabled,
        "listenPort": listen_port,
        "advertisedHost": raw.get("advertised_host").or_else(|| raw.get("advertisedHost")).cloned().unwrap_or(Value::Null),
        "advertisedHosts": advertised_hosts,
        "caFingerprint": raw.get("ca_fingerprint").or_else(|| raw.get("caFingerprint")).cloned().unwrap_or(Value::Null),
        "pairingLink": raw.get("pairing_link").or_else(|| raw.get("pairingLink")).cloned().unwrap_or(Value::Null),
        "certificateExpiresAt": raw.get("certificate_expires_at").or_else(|| raw.get("certificateExpiresAt")).cloned().unwrap_or(Value::Null),
        "error": raw.get("error").cloned().unwrap_or(Value::Null),
        "errorCode": raw.get("error_code").or_else(|| raw.get("errorCode")).cloned().unwrap_or(Value::Null),
        "action": raw.get("action").cloned().unwrap_or(Value::Null),
    })
}

fn normalize_secure_peer_remote_route(raw: &Value) -> Value {
    let revision = match raw.get("revision") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let actions = raw
        .get("actions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    json!({
        "peerServerIdentity": str_field(raw, &["peer_server_identity", "peerServerIdentity"]).unwrap_or(""),
        "peerDisplayName": str_field(raw, &["peer_display_name", "peerDisplayName"]).unwrap_or(""),
        "connectionId": str_field(raw, &["connection_id", "connectionId"]).unwrap_or(""),
        "routeId": str_field(raw, &["route_id", "routeId"]).unwrap_or(""),
        "revision": revision,
        "alias": str_field(raw, &["alias"]).unwrap_or(""),
        "displayTitle": str_field(raw, &["display_title", "displayTitle"]).unwrap_or(""),
        "actions": actions,
    })
}

fn normalize_secure_peer_published_route(raw: &Value) -> Value {
    let mut route = normalize_secure_peer_remote_route(raw);
    let status = str_field(raw, &["status"]).unwrap_or_else(|| {
        if raw.get("revoked").and_then(|v| v.as_bool()) == Some(true) {
            "revoked"
        } else {
            "active"
        }
    });
    route["chatId"] = json!(str_field(raw, &["chat_id", "chatId"]).unwrap_or(""));
    route["status"] = json!(status);
    route
}

/// Pure normalizer converting a Hub snake_case status payload into exact Electron
/// camelCase `SecurePeerControlStatus` (`electron/src/shared/secure-peer.ts`).
pub(crate) fn normalize_secure_peer_control_status(raw: &Value) -> Value {
    let version = raw
        .get("version")
        .and_then(|v| v.as_u64())
        .filter(|&v| v == 1 || v == 2)
        .unwrap_or(2);
    let heartbeat = raw
        .get("heartbeat_interval_seconds")
        .or_else(|| raw.get("heartbeatIntervalSeconds"))
        .and_then(|v| v.as_u64())
        .unwrap_or(SECURE_PEER_DEFAULT_HEARTBEAT_SECONDS);
    let lease = raw
        .get("lease_seconds")
        .or_else(|| raw.get("leaseSeconds"))
        .and_then(|v| v.as_u64())
        .unwrap_or(SECURE_PEER_DEFAULT_LEASE_SECONDS);
    let pairings: Vec<Value> = raw
        .get("pairings")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(normalize_secure_peer_pairing).collect())
        .unwrap_or_default();
    let remote_routes: Vec<Value> = raw
        .get("remote_routes")
        .or_else(|| raw.get("remoteRoutes"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().map(normalize_secure_peer_remote_route).collect())
        .unwrap_or_default();
    let published_routes: Vec<Value> = raw
        .get("published_routes")
        .or_else(|| raw.get("publishedRoutes"))
        .or_else(|| raw.get("routes"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(normalize_secure_peer_published_route)
                .collect()
        })
        .unwrap_or_default();
    let host = raw
        .get("host")
        .map(normalize_secure_peer_host)
        .unwrap_or_else(|| normalize_secure_peer_host(&json!({})));

    let active_connection_id = raw
        .get("active_connection_id")
        .or_else(|| raw.get("activeConnectionId"))
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            raw.get("connections")
                .and_then(|v| v.as_array())
                .and_then(|conns| {
                    conns.iter().find(|c| {
                        c.get("active").and_then(|v| v.as_bool()) == Some(true)
                    })
                })
                .and_then(|c| non_empty_str(c, &["connection_id", "connectionId", "id"]))
                .map(|cid| json!(cid))
        })
        .unwrap_or(Value::Null);

    let mut out = json!({
        "version": version,
        "heartbeatIntervalSeconds": heartbeat,
        "leaseSeconds": lease,
        "profileId": str_field(raw, &["profileId", "profile_id"]).unwrap_or(""),
        "profileGeneration": raw
            .get("profileGeneration")
            .or_else(|| raw.get("profile_generation"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1),
        "serverIdentity": str_field(raw, &["server_identity", "serverIdentity"]).unwrap_or(""),
        "serverInstanceId": str_field(raw, &["server_instance_id", "serverInstanceId"]).unwrap_or(""),
        "activeConnectionId": active_connection_id,
        "remoteRouteDeliveryAvailable": raw
            .get("remote_route_delivery_available")
            .or_else(|| raw.get("remoteRouteDeliveryAvailable"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        "connectionError": raw
            .get("connection_error")
            .or_else(|| raw.get("connectionError"))
            .cloned()
            .unwrap_or(Value::Null),
        "host": host,
        "pairings": pairings,
        "remoteRoutes": remote_routes,
        "publishedRoutes": published_routes,
    });
    if let Some(auto) = raw
        .get("automatic_pairing_completion_available")
        .or_else(|| raw.get("automaticPairingCompletionAvailable"))
        .and_then(|v| v.as_bool())
    {
        out["automaticPairingCompletionAvailable"] = json!(auto);
    }
    if let Some(ep) = raw
        .get("endpoint_update_available")
        .or_else(|| raw.get("endpointUpdateAvailable"))
        .and_then(|v| v.as_bool())
    {
        out["endpointUpdateAvailable"] = json!(ep);
    }
    if let Some(pc) = raw
        .get("pairing_completion")
        .or_else(|| raw.get("pairingCompletion"))
        .filter(|v| v.is_object())
    {
        out["pairingCompletion"] = json!({
            "pairingId": str_field(pc, &["pairing_id", "pairingId"]).unwrap_or(""),
            "transcriptHash": str_field(pc, &["transcript_hash", "transcriptHash"]).unwrap_or(""),
            "state": str_field(pc, &["state"]).unwrap_or(""),
        });
    }
    out
}

fn enrich_secure_peer_control_status(mut normalized: Value, fence: &ServerFenceContext) -> Value {
    if let Some(obj) = normalized.as_object_mut() {
        if obj
            .get("profileId")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
        {
            obj.insert("profileId".to_string(), json!(fence.profile_id));
        }
        obj.insert(
            "profileGeneration".to_string(),
            json!(fence.profile_generation),
        );
        if obj
            .get("serverIdentity")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
            && !fence.server_identity.is_empty()
        {
            obj.insert("serverIdentity".to_string(), json!(fence.server_identity));
        }
        if obj
            .get("serverInstanceId")
            .and_then(|v| v.as_str())
            .is_none_or(|s| s.is_empty())
            && !fence.server_instance_id.is_empty()
        {
            obj.insert(
                "serverInstanceId".to_string(),
                json!(fence.server_instance_id),
            );
        }
        obj.entry("endpointUpdateAvailable".to_string())
            .or_insert_with(|| json!(fence.endpoint_update_available));
        obj.entry("automaticPairingCompletionAvailable".to_string())
            .or_insert_with(|| json!(fence.auto_completion_available));
    }
    normalized
}

fn normalize_secure_peer_list(raw: &Value) -> Value {
    let peers = raw
        .get("peers")
        .and_then(|v| v.as_array())
        .or_else(|| raw.as_array());
    match peers {
        Some(arr) => Value::Array(arr.iter().map(normalize_secure_peer_pairing).collect()),
        None => Value::Array(Vec::new()),
    }
}

pub(crate) fn extract_revoked_peer_record(raw: &Value, peer_id: &str, team_id: &str) -> Value {
    if let Some(peer) = raw.get("peer").filter(|v| v.is_object()) {
        return normalize_secure_peer_pairing(peer);
    }
    if !looks_like_control_status(raw)
        && (raw.get("peer_id").is_some()
            || raw.get("id").is_some()
            || raw.get("pairing_id").is_some())
    {
        return normalize_secure_peer_pairing(raw);
    }
    for key in ["peers", "pairings"] {
        if let Some(arr) = raw.get(key).and_then(|v| v.as_array()) {
            if let Some(found) = arr.iter().find(|item| {
                str_field(item, &["peer_id", "id", "pairing_id"]) == Some(peer_id)
            }) {
                let mut cloned = found.clone();
                if let Some(obj) = cloned.as_object_mut() {
                    obj.insert("revoked".to_string(), json!(true));
                    obj.insert("status".to_string(), json!("revoked"));
                }
                return normalize_secure_peer_pairing(&cloned);
            }
        }
    }
    let fallback = json!({
        "peer_id": peer_id,
        "team_id": if team_id.is_empty() { Value::Null } else { json!(team_id) },
        "status": "revoked",
        "revoked": true,
    });
    normalize_secure_peer_pairing(&fallback)
}

fn build_secure_peer_status_path(fence: &ServerFenceContext) -> String {
    if !fence.server_identity.is_empty() && !fence.server_instance_id.is_empty() {
        format!(
            "/api/admin/secure-peers/v1/status?expected_server_identity={}&expected_server_instance_id={}",
            pct_encode(&fence.server_identity),
            pct_encode(&fence.server_instance_id),
        )
    } else {
        "/api/admin/secure-peers/v1/status".to_string()
    }
}

fn build_secure_peer_list_path(fence: &ServerFenceContext, team_id: &str) -> String {
    format!(
        "/api/admin/secure-peers/v1/peers?expected_server_identity={}&expected_server_instance_id={}&team_id={}",
        pct_encode(&fence.server_identity),
        pct_encode(&fence.server_instance_id),
        pct_encode(team_id),
    )
}

fn build_secure_peer_refresh_path(fence: &ServerFenceContext, pairing_id: &str) -> String {
    let base = format!(
        "/api/admin/secure-peers/v1/pairings/{}",
        pct_encode(pairing_id)
    );
    if !fence.server_identity.is_empty() && !fence.server_instance_id.is_empty() {
        format!(
            "{base}?expected_server_identity={}&expected_server_instance_id={}",
            pct_encode(&fence.server_identity),
            pct_encode(&fence.server_instance_id),
        )
    } else {
        base
    }
}

fn build_secure_peer_completion_path(
    fence: &ServerFenceContext,
    pairing_id: &str,
    expected_transcript_hash: &str,
) -> String {
    format!(
        "/api/admin/secure-peers/v1/pairings/{}/completion?expected_server_identity={}&expected_server_instance_id={}&expected_transcript_hash={}",
        pct_encode(pairing_id),
        pct_encode(&fence.server_identity),
        pct_encode(&fence.server_instance_id),
        pct_encode(expected_transcript_hash),
    )
}

fn build_secure_peer_confirmed_body(fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "confirmed": true,
    })
}

fn build_secure_peer_host_body(input: &Value, fence: &ServerFenceContext) -> Result<Value> {
    let enabled = input
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let advertised_host = if enabled {
        match non_empty_str(input, &["advertisedHost", "advertised_host"]) {
            Some(h) => Value::String(validate_secure_peer_ipv4(h)?),
            None => Value::Null,
        }
    } else {
        Value::Null
    };
    let listen_port = validate_secure_peer_port(
        input
            .get("listenPort")
            .or_else(|| input.get("listen_port"))
            .and_then(|v| v.as_u64())
            .unwrap_or(SECURE_PEER_DEFAULT_PORT as u64),
    )?;
    Ok(json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "enabled": enabled,
        "advertised_host": advertised_host,
        "listen_port": listen_port,
        "confirmed": true,
    }))
}

fn build_secure_peer_request_body(input: &Value, fence: &ServerFenceContext) -> Result<Value> {
    let raw_host = str_field(input, &["host"]).unwrap_or("");
    let (host, mut port, mut expected_ca_fp) = parse_secure_peer_join_target(raw_host)?;
    if !raw_host.starts_with("agentsdock:") && !raw_host.contains(':') {
        if let Some(p) = input.get("port").and_then(|v| v.as_u64()) {
            port = validate_secure_peer_port(p)?;
        }
    }
    if expected_ca_fp.is_none() {
        expected_ca_fp = non_empty_str(input, &["expectedCaFingerprint", "expected_ca_fingerprint"])
            .map(String::from);
    }
    let display_name = str_field(input, &["displayName", "display_name"]).unwrap_or("");
    let requested_scopes = input
        .get("requestedScopes")
        .or_else(|| input.get("requested_scopes"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    // Exact SecurePeerPairingRequest fields (extra="forbid" on AgentsServer; no `confirmed` or `confirmLocalBindingReplacement`).
    let mut body = json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "host": host,
        "port": port,
        "expected_ca_fingerprint": expected_ca_fp,
        "display_name": display_name,
        "requested_scopes": requested_scopes,
    });
    if input
        .get("completeOnApproval")
        .or_else(|| input.get("complete_on_approval"))
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        body["complete_on_approval"] = json!(true);
    }
    Ok(body)
}

fn build_secure_peer_activate_body(input: &Value, fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "expected_connection_id": str_field(input, &["expectedConnectionId", "expected_connection_id"]).unwrap_or(""),
        "expected_host_server_identity": str_field(input, &["expectedHostServerIdentity", "expected_host_server_identity"]).unwrap_or(""),
        "expected_hub_id": str_field(input, &["expectedHubIdentity", "expected_hub_id"]).unwrap_or(""),
        "confirmed": true,
    })
}

fn build_secure_peer_approve_body(input: &Value, fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "team_id": str_field(input, &["teamId", "team_id"]).unwrap_or(""),
        "expected_peer_server_identity": str_field(input, &["expectedPeerServerIdentity", "expected_peer_server_identity"]).unwrap_or(""),
        "expected_transcript_hash": str_field(input, &["expectedTranscriptHash", "expected_transcript_hash"]).unwrap_or(""),
        "scopes": input.get("scopes").cloned().unwrap_or_else(|| json!([])),
        "sas_confirmed": input
            .get("sasConfirmed")
            .or_else(|| input.get("sas_confirmed"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        "confirmed": true,
    })
}

fn build_secure_peer_reject_body(input: &Value, fence: &ServerFenceContext) -> Value {
    let mut body = json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "expected_peer_server_identity": str_field(input, &["expectedPeerServerIdentity", "expected_peer_server_identity"]).unwrap_or(""),
        "expected_transcript_hash": str_field(input, &["expectedTranscriptHash", "expected_transcript_hash"]).unwrap_or(""),
        "confirmed": true,
    });
    if let Some(reason) = non_empty_str(input, &["reason"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body["reason"] = json!(reason);
    }
    body
}

fn build_secure_peer_deactivate_body(input: &Value, fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "expected_host_server_identity": str_field(input, &["expectedHostServerIdentity", "expected_host_server_identity"]).unwrap_or(""),
        "expected_hub_id": str_field(input, &["expectedHubIdentity", "expected_hub_id"]).unwrap_or(""),
        "confirmed": true,
    })
}

fn build_secure_peer_endpoint_body(input: &Value, fence: &ServerFenceContext) -> Result<Value> {
    let (host_ip, port) = if let Some(raw) = non_empty_str(input, &["host"]) {
        parse_secure_peer_endpoint(raw)?
    } else {
        let ip = validate_secure_peer_ipv4(str_field(input, &["host_ip"]).unwrap_or(""))?;
        let p = validate_secure_peer_port(
            input
                .get("port")
                .and_then(|v| v.as_u64())
                .unwrap_or(SECURE_PEER_DEFAULT_PORT as u64),
        )?;
        (ip, p)
    };
    let (expected_host_ip, expected_port) =
        if let Some(raw) = non_empty_str(input, &["expectedRemoteEndpoint", "expected_remote_endpoint"]) {
            parse_secure_peer_endpoint(raw)?
        } else {
            let ip = validate_secure_peer_ipv4(str_field(input, &["expected_host_ip"]).unwrap_or(""))?;
            let p = validate_secure_peer_port(
                input
                    .get("expected_port")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(SECURE_PEER_DEFAULT_PORT as u64),
            )?;
            (ip, p)
        };
    let expected_instance = non_empty_str(
        input,
        &["expectedServerInstanceId", "expected_server_instance_id"],
    )
    .unwrap_or(&fence.server_instance_id);
    Ok(json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": expected_instance,
        "expected_host_server_identity": str_field(input, &["expectedHostServerIdentity", "expected_host_server_identity"]).unwrap_or(""),
        "expected_hub_id": str_field(input, &["expectedHubIdentity", "expected_hub_id"]).unwrap_or(""),
        "expected_host_ip": expected_host_ip,
        "expected_port": expected_port,
        "host_ip": host_ip,
        "port": port,
        "confirmed": true,
    }))
}

fn build_secure_peer_forget_body(input: &Value, fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "expected_host_server_identity": str_field(input, &["expectedHostServerIdentity", "expected_host_server_identity"]).unwrap_or(""),
        "expected_hub_id": str_field(input, &["expectedHubIdentity", "expected_hub_id"]).unwrap_or(""),
        "expected_certificate_fingerprint": str_field(input, &["expectedCertificateFingerprint", "expected_certificate_fingerprint"]).unwrap_or(""),
        "confirmed": true,
    })
}

fn build_secure_peer_revoke_body(input: &Value, team_id: &str, fence: &ServerFenceContext) -> Value {
    let request_id = non_empty_str(input, &["idempotencyKey", "idempotency_key", "request_id"])
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    json!({
        "request_id": request_id,
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "team_id": team_id,
        "expected_certificate_fingerprint": str_field(input, &["expectedCertificateFingerprint", "expected_certificate_fingerprint"]).unwrap_or(""),
        "confirmed": true,
    })
}

fn build_team_hub_secure_peer_revoke_body(input: &Value) -> Value {
    json!({
        "idempotency_key": opt_idempotency_key(input),
        "expected_certificate_fingerprint": str_field(input, &["expectedCertificateFingerprint", "expected_certificate_fingerprint"]).unwrap_or(""),
    })
}

fn build_secure_peer_route_publish_body(input: &Value, fence: &ServerFenceContext) -> Value {
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "connection_id": str_field(input, &["connectionId", "connection_id"]).unwrap_or(""),
        "chat_id": str_field(input, &["chatId", "chat_id"]).unwrap_or(""),
        "alias": str_field(input, &["alias"]).unwrap_or(""),
        "display_title": str_field(input, &["displayTitle", "display_title"]).unwrap_or(""),
        "actions": input.get("actions").cloned().unwrap_or_else(|| json!([])),
        "confirmed": true,
    })
}

fn build_secure_peer_route_revoke_body(input: &Value, fence: &ServerFenceContext) -> Value {
    // Parse purely ASCII-digit string revisions into u64 for agentsdock-server-rs,
    // while keeping Python rev_<32 hex> strings intact.
    let expected_revision = match input
        .get("expectedRevision")
        .or_else(|| input.get("expected_revision"))
    {
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            match s.parse::<u64>() {
                Ok(n) => json!(n),
                Err(_) => Value::String(s.clone()),
            }
        }
        Some(v) => v.clone(),
        None => Value::Null,
    };
    json!({
        "request_id": Uuid::new_v4().to_string(),
        "expected_server_identity": fence.server_identity,
        "expected_server_instance_id": fence.server_instance_id,
        "expected_connection_id": str_field(input, &["expectedConnectionId", "expected_connection_id"]).unwrap_or(""),
        "expected_revision": expected_revision,
        "confirmed": true,
    })
}

fn load_bindings(dir: &std::path::Path) -> HashMap<String, PersistedTeamHubBinding> {
    let path = dir.join("team-hub-bindings.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn sanitize_key(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fence() -> ServerFenceContext {
        ServerFenceContext {
            pid_override: Some("prof-1".to_string()),
            profile_id: "prof-1".to_string(),
            profile_generation: 7,
            server_identity: "srv-identity-abc12345".to_string(),
            server_instance_id: "inst-xyz98765".to_string(),
            server_name: "Alpha Server".to_string(),
            endpoint_update_available: true,
            auto_completion_available: true,
        }
    }

    #[test]
    fn normalize_secure_peer_pairing_converts_all_snake_case_fields() {
        let raw = json!({
            "id": "11111111-1111-4111-8111-111111111111",
            "complete_on_approval": true,
            "direction": "outgoing",
            "status": "connected",
            "trust_state": "approved",
            "transport_state": "online",
            "peer_server_identity": "srv-peer-1",
            "peer_display_name": "Peer One",
            "remote_endpoint": "10.0.0.5:7851",
            "host_server_identity": "srv-host-1",
            "host_ca_fingerprint": "sha256:aaaa",
            "peer_public_key_fingerprint": "sha256:bbbb",
            "transcript_hash": "deadbeef",
            "sas_words": ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"],
            "requested_scopes": ["teamspace.read", "teamspace.write"],
            "granted_scopes": ["teamspace.read"],
            "team_id": "team-1",
            "team_display_name": "Core Team",
            "hub_id": "hub-99",
            "connection_id": "22222222-2222-4222-8222-222222222222",
            "local_proxy_base_path": "/api/team-hub-secure/22222222-2222-4222-8222-222222222222",
            "certificate_expires_at": "2027-01-01T00:00:00Z",
            "certificate_fingerprint": "sha256:cccc",
            "last_seen_at": "2026-12-06T00:00:00Z",
            "expires_at": null,
            "error": null,
        });
        let p = normalize_secure_peer_pairing(&raw);
        assert_eq!(p["id"], "11111111-1111-4111-8111-111111111111");
        assert_eq!(p["completeOnApproval"], true);
        assert_eq!(p["direction"], "outgoing");
        assert_eq!(p["status"], "connected");
        assert_eq!(p["trustState"], "approved");
        assert_eq!(p["transportState"], "online");
        assert_eq!(p["peerServerIdentity"], "srv-peer-1");
        assert_eq!(p["peerDisplayName"], "Peer One");
        assert_eq!(p["remoteEndpoint"], "10.0.0.5:7851");
        assert_eq!(p["hostServerIdentity"], "srv-host-1");
        assert_eq!(p["hostCaFingerprint"], "sha256:aaaa");
        assert_eq!(p["peerPublicKeyFingerprint"], "sha256:bbbb");
        assert_eq!(p["transcriptHash"], "deadbeef");
        assert_eq!(p["sasWords"].as_array().unwrap().len(), 6);
        assert_eq!(p["requestedScopes"], json!(["teamspace.read", "teamspace.write"]));
        assert_eq!(p["grantedScopes"], json!(["teamspace.read"]));
        assert_eq!(p["teamId"], "team-1");
        assert_eq!(p["teamDisplayName"], "Core Team");
        assert_eq!(p["hubIdentity"], "hub-99");
        assert_eq!(p["connectionId"], "22222222-2222-4222-8222-222222222222");
        assert_eq!(p["localProxyBasePath"], "/api/team-hub-secure/22222222-2222-4222-8222-222222222222");
        assert_eq!(p["certificateExpiresAt"], "2027-01-01T00:00:00Z");
        assert_eq!(p["certificateFingerprint"], "sha256:cccc");
        assert_eq!(p["lastSeenAt"], "2026-12-06T00:00:00Z");
        assert!(p["expiresAt"].is_null());
        assert!(p["error"].is_null());
        // Idempotent when called on already-normalized camelCase output
        assert_eq!(normalize_secure_peer_pairing(&p), p);
    }

    #[test]
    fn normalize_secure_peer_pairing_derives_legacy_lifecycle_and_handles_rust_records() {
        let rust_rec = json!({
            "pairing_id": "33333333-3333-4333-8333-333333333333",
            "host": "10.0.0.8",
            "port": 8445,
            "display_name": "Guest",
            "requested_scopes": ["teamspace.read"],
            "transcript_hash": "abcd",
            "status": "pending",
        });
        let p = normalize_secure_peer_pairing(&rust_rec);
        assert_eq!(p["id"], "33333333-3333-4333-8333-333333333333");
        assert_eq!(p["status"], "pending_approval");
        assert_eq!(p["trustState"], "pending");
        assert_eq!(p["transportState"], "disconnected");
        assert_eq!(p["remoteEndpoint"], "10.0.0.8:8445");
        assert_eq!(p["peerDisplayName"], "Guest");
        assert!(p.get("completeOnApproval").is_none());

        let revoked_peer = json!({
            "peer_id": "44444444-4444-4444-8444-444444444444",
            "team_id": "t1",
            "display_name": "OldPeer",
            "certificate_fingerprint": "sha256:1234",
            "revoked": true,
        });
        let rp = normalize_secure_peer_pairing(&revoked_peer);
        assert_eq!(rp["direction"], "incoming");
        assert_eq!(rp["status"], "revoked");
        assert_eq!(rp["trustState"], "revoked");
        assert_eq!(rp["transportState"], "revoked");
    }

    #[test]
    fn normalize_secure_peer_control_status_and_enrich_all_fields() {
        let raw = json!({
            "version": 2,
            "heartbeat_interval_seconds": 30,
            "lease_seconds": 90,
            "server_identity": "srv-identity-abc12345",
            "server_instance_id": "inst-xyz98765",
            "active_connection_id": "22222222-2222-4222-8222-222222222222",
            "remote_route_delivery_available": true,
            "connection_error": null,
            "host": {
                "available": true,
                "enabled": true,
                "listen_port": 7851,
                "advertised_host": "10.1.2.3",
                "advertised_hosts": ["10.1.2.3"],
                "ca_fingerprint": "sha256:1111",
                "pairing_link": "agentsdock://secure-peer/join?host=10.1.2.3&port=7851&fingerprint=sha256%3A1111",
                "certificate_expires_at": "2027-01-01T00:00:00Z",
                "error": null,
                "error_code": null,
                "action": null,
            },
            "pairings": [{
                "id": "11111111-1111-4111-8111-111111111111",
                "direction": "outgoing",
                "status": "approved",
                "hub_id": "hub-1",
            }],
            "remote_routes": [{
                "peer_server_identity": "srv-peer",
                "peer_display_name": "Peer",
                "connection_id": "22222222-2222-4222-8222-222222222222",
                "route_id": "55555555-5555-4555-8555-555555555555",
                "revision": "rev_00000000000000000000000000000001",
                "alias": "ops",
                "display_title": "Ops Chat",
                "actions": ["instruction"],
            }],
            "published_routes": [{
                "peer_server_identity": "srv-peer",
                "peer_display_name": "Peer",
                "connection_id": "22222222-2222-4222-8222-222222222222",
                "route_id": "66666666-6666-4666-8666-666666666666",
                "revision": "rev_00000000000000000000000000000002",
                "alias": "dev",
                "display_title": "Dev Chat",
                "actions": ["request_reply"],
                "chat_id": "chat-42",
                "status": "active",
            }],
        });
        let st = enrich_secure_peer_control_status(
            normalize_secure_peer_control_status(&raw),
            &sample_fence(),
        );
        assert_eq!(st["version"], 2);
        assert_eq!(st["heartbeatIntervalSeconds"], 30);
        assert_eq!(st["leaseSeconds"], 90);
        assert_eq!(st["profileId"], "prof-1");
        assert_eq!(st["profileGeneration"], 7);
        assert_eq!(st["serverIdentity"], "srv-identity-abc12345");
        assert_eq!(st["serverInstanceId"], "inst-xyz98765");
        assert_eq!(st["activeConnectionId"], "22222222-2222-4222-8222-222222222222");
        assert_eq!(st["remoteRouteDeliveryAvailable"], true);
        assert_eq!(st["endpointUpdateAvailable"], true);
        assert_eq!(st["automaticPairingCompletionAvailable"], true);
        assert_eq!(st["host"]["listenPort"], 7851);
        assert_eq!(st["host"]["advertisedHost"], "10.1.2.3");
        assert_eq!(st["host"]["advertisedHosts"], json!(["10.1.2.3"]));
        assert_eq!(st["host"]["caFingerprint"], "sha256:1111");
        assert!(st["host"]["errorCode"].is_null());
        assert_eq!(st["pairings"][0]["hubIdentity"], "hub-1");
        assert_eq!(st["remoteRoutes"][0]["displayTitle"], "Ops Chat");
        assert_eq!(st["remoteRoutes"][0]["routeId"], "55555555-5555-4555-8555-555555555555");
        assert_eq!(st["publishedRoutes"][0]["chatId"], "chat-42");
        assert_eq!(st["publishedRoutes"][0]["status"], "active");
    }

    #[test]
    fn parse_secure_peer_join_target_handles_ip_port_and_uri() {
        assert_eq!(
            parse_secure_peer_join_target("10.0.0.5").unwrap(),
            ("10.0.0.5".to_string(), 7851, None)
        );
        assert_eq!(
            parse_secure_peer_join_target("10.0.0.5:8445").unwrap(),
            ("10.0.0.5".to_string(), 8445, None)
        );
        let fp = format!("sha256:{}", "a".repeat(64));
        let uri = format!(
            "agentsdock://secure-peer/join?host=10.0.0.5&port=8445&fingerprint=sha256%3A{}",
            "a".repeat(64)
        );
        assert_eq!(
            parse_secure_peer_join_target(&uri).unwrap(),
            ("10.0.0.5".to_string(), 8445, Some(fp))
        );
        assert!(parse_secure_peer_join_target("127.0.0.1:7851").is_err());
        assert!(parse_secure_peer_join_target("10.0.0.5:80").is_err());
        assert!(parse_secure_peer_join_target("agentsdock://secure-peer/join?host=10.0.0.5").is_err());
    }

    #[test]
    fn secure_peer_request_builders_match_exact_pydantic_schemas() {
        let fence = sample_fence();

        // request: strips confirmLocalBindingReplacement & does NOT send confirmed or teamId!
        let req_body = build_secure_peer_request_body(
            &json!({
                "host": format!("agentsdock://secure-peer/join?host=10.0.0.9&port=7852&fingerprint=sha256%3A{}", "b".repeat(64)),
                "displayName": "Laptop",
                "requestedScopes": ["teamspace.read", "teamspace.write"],
                "completeOnApproval": true,
                "confirmLocalBindingReplacement": true,
            }),
            &fence,
        )
        .unwrap();
        assert_eq!(req_body["host"], "10.0.0.9");
        assert_eq!(req_body["port"], 7852);
        assert_eq!(req_body["expected_ca_fingerprint"], format!("sha256:{}", "b".repeat(64)));
        assert_eq!(req_body["display_name"], "Laptop");
        assert_eq!(req_body["requested_scopes"], json!(["teamspace.read", "teamspace.write"]));
        assert_eq!(req_body["complete_on_approval"], true);
        assert_eq!(req_body["expected_server_identity"], fence.server_identity);
        assert_eq!(req_body["expected_server_instance_id"], fence.server_instance_id);
        assert!(req_body.get("confirmed").is_none());
        assert!(req_body.get("confirmLocalBindingReplacement").is_none());
        assert!(req_body.get("displayName").is_none());

        // host
        let host_body = build_secure_peer_host_body(
            &json!({ "enabled": true, "advertisedHost": "10.0.0.2", "listenPort": 7855 }),
            &fence,
        )
        .unwrap();
        assert_eq!(host_body["advertised_host"], "10.0.0.2");
        assert_eq!(host_body["listen_port"], 7855);
        assert_eq!(host_body["confirmed"], true);
        assert!(host_body.get("advertisedHost").is_none());

        // approve
        let approve = build_secure_peer_approve_body(
            &json!({
                "pairingId": "p1",
                "teamId": "team-1",
                "expectedPeerServerIdentity": "srv-peer",
                "expectedTranscriptHash": "a".repeat(64),
                "scopes": ["teamspace.read"],
                "sasConfirmed": true,
            }),
            &fence,
        );
        assert_eq!(approve["team_id"], "team-1");
        assert_eq!(approve["expected_peer_server_identity"], "srv-peer");
        assert_eq!(approve["expected_transcript_hash"], "a".repeat(64));
        assert_eq!(approve["sas_confirmed"], true);
        assert_eq!(approve["confirmed"], true);
        assert!(approve.get("pairingId").is_none());

        // endpoint
        let ep = build_secure_peer_endpoint_body(
            &json!({
                "connectionId": "c1",
                "expectedServerInstanceId": "inst-override",
                "expectedHostServerIdentity": "srv-host",
                "expectedHubIdentity": "hub-1",
                "expectedRemoteEndpoint": "10.0.0.1:7851",
                "host": "10.0.0.2:7859",
                "confirmed": true,
            }),
            &fence,
        )
        .unwrap();
        assert_eq!(ep["expected_server_instance_id"], "inst-override");
        assert_eq!(ep["expected_host_ip"], "10.0.0.1");
        assert_eq!(ep["expected_port"], 7851);
        assert_eq!(ep["host_ip"], "10.0.0.2");
        assert_eq!(ep["port"], 7859);
        assert_eq!(ep["expected_hub_id"], "hub-1");
        assert!(ep.get("connectionId").is_none());

        // activate (strips confirmLocalBindingReplacement)
        let act = build_secure_peer_activate_body(
            &json!({
                "pairingId": "p1",
                "expectedConnectionId": "c1",
                "expectedHostServerIdentity": "srv-host",
                "expectedHubIdentity": "hub-1",
                "confirmLocalBindingReplacement": true,
            }),
            &fence,
        );
        assert_eq!(act["expected_connection_id"], "c1");
        assert_eq!(act["expected_hub_id"], "hub-1");
        assert!(act.get("confirmLocalBindingReplacement").is_none());

        // forget & revoke
        let fgt = build_secure_peer_forget_body(
            &json!({
                "connectionId": "c1",
                "expectedHostServerIdentity": "srv-host",
                "expectedHubIdentity": "hub-1",
                "expectedCertificateFingerprint": "sha256:abcd",
            }),
            &fence,
        );
        assert_eq!(fgt["expected_certificate_fingerprint"], "sha256:abcd");
        assert!(fgt.get("connectionId").is_none());

        let rev = build_secure_peer_revoke_body(
            &json!({
                "peerId": "peer-1",
                "idempotencyKey": "11111111-1111-4111-8111-111111111111",
                "expectedCertificateFingerprint": "sha256:abcd",
            }),
            "team-1",
            &fence,
        );
        assert_eq!(rev["request_id"], "11111111-1111-4111-8111-111111111111");
        assert_eq!(rev["team_id"], "team-1");
        assert_eq!(rev["expected_certificate_fingerprint"], "sha256:abcd");
        assert_eq!(rev["confirmed"], true);

        // routes
        let pub_r = build_secure_peer_route_publish_body(
            &json!({
                "connectionId": "c1",
                "chatId": "chat-1",
                "alias": "ops",
                "displayTitle": "Ops",
                "actions": ["instruction"],
            }),
            &fence,
        );
        assert_eq!(pub_r["connection_id"], "c1");
        assert_eq!(pub_r["chat_id"], "chat-1");
        assert_eq!(pub_r["display_title"], "Ops");
        assert_eq!(pub_r["confirmed"], true);

        let rev_r = build_secure_peer_route_revoke_body(
            &json!({
                "routeId": "r1",
                "expectedConnectionId": "c1",
                "expectedRevision": "rev_00000000000000000000000000000001",
            }),
            &fence,
        );
        assert_eq!(rev_r["expected_connection_id"], "c1");
        assert_eq!(rev_r["expected_revision"], "rev_00000000000000000000000000000001");
        assert!(rev_r.get("routeId").is_none());

        // server-role:configure
        let role_host = build_server_role_configure_body(
            &json!({ "role": "host", "serverName": "MyHost", "networkName": "MyNet" }),
            &fence,
        );
        assert_eq!(role_host["server_name"], "MyHost");
        assert_eq!(role_host["network_name"], "MyNet");
        assert_eq!(role_host["confirmed"], true);
        assert_eq!(role_host["expected_server_identity"], fence.server_identity);
        assert_eq!(role_host["expected_server_instance_id"], fence.server_instance_id);
        assert!(role_host.get("role").is_none());
        assert!(role_host.get("hub_url").is_none());
    }

    #[test]
    fn fallback_capabilities_include_nested_attachments_and_skills_and_overlays() {
        let net = resolve_team_network_capabilities(None);
        assert_eq!(net["available"], true);
        assert_eq!(net["version"], 1);
        assert_eq!(net["max_agents_per_server"], 256);
        assert_eq!(net["max_page_items"], 100);
        assert_eq!(net["max_body_bytes"], 65536);

        let msg_default = resolve_team_messages_capabilities(None, None, false).unwrap();
        assert_eq!(msg_default["available"], true);
        assert_eq!(msg_default["version"], 1);
        assert!(msg_default["attachments"]["max_files_per_message"].as_u64().unwrap() > 0);
        assert!(msg_default["attachments"]["max_bytes_per_file"].as_u64().unwrap() > 0);
        assert!(msg_default["attachments"]["max_bytes_per_message"].as_u64().unwrap() > 0);
        assert!(msg_default["attachments"]["chunk_bytes"].as_u64().unwrap() > 0);
        assert_eq!(msg_default["attachments"]["range_downloads"], true);
        assert!(msg_default["attachments"]["team_quota_bytes"].as_u64().unwrap() > 0);
        assert_eq!(msg_default["skills"]["slug_pattern"], "^[a-z0-9][a-z0-9-]{0,63}$");
        assert!(msg_default["skills"]["max_per_team"].as_u64().unwrap() > 0);
        assert!(msg_default["skills"]["max_versions_per_skill"].as_u64().unwrap() > 0);
        assert!(msg_default["skills"]["max_tags"].as_u64().unwrap() > 0);

        let health_caps = json!({
            "team_messages_v1": { "available": true, "version": 1 },
            "team_host_content_deletion_v1": { "available": true, "version": 1 },
            "team_mail_subjects_v1": { "available": true, "version": 1, "max_subject_chars": 160 },
            "team_mailbox_state_v1": { "available": true, "version": 1, "address_kinds": ["server"] },
        });
        let overlaid = resolve_team_messages_capabilities(Some(&health_caps), Some(18), true).unwrap();
        assert_eq!(overlaid["skill_announcement_deletion"], true);
        assert_eq!(overlaid["host_content_deletion"], true);
        assert_eq!(overlaid["mail_subjects"]["max_subject_chars"], 160);
        assert_eq!(overlaid["mailbox_state"]["available"], true);
        // Nested defaults still populated even when health returned minimal object!
        assert!(overlaid["attachments"]["max_files_per_message"].is_u64());
        assert!(overlaid["skills"]["max_tags"].is_u64());
    }

    #[test]
    fn team_hub_and_network_snake_case_payload_builders_and_queries() {
        let ne = build_node_enrollment_body(&json!({
            "teamId": "t1",
            "serverIdentity": "srv-1",
            "displayName": "Node 1",
            "publicKey": "PEM",
        }));
        assert_eq!(ne["server_identity"], "srv-1");
        assert_eq!(ne["display_name"], "Node 1");
        assert_eq!(ne["public_key"], "PEM");
        assert!(ne.get("teamId").is_none());

        let dm = build_create_channel_body(
            &json!({ "teamId": "t1", "participantPrincipalId": "p2", "idempotencyKey": "k1" }),
            true,
            Some("p1"),
        );
        assert_eq!(dm["kind"], "direct");
        assert_eq!(dm["visibility"], "private");
        assert_eq!(dm["participant_principal_ids"], json!(["p1", "p2"]));
        assert_eq!(dm["idempotency_key"], "k1");
        assert!(dm.get("teamId").is_none());
        assert!(dm.get("participantPrincipalId").is_none());

        let pm = build_post_message_body(&json!({
            "channelId": "c1",
            "body": "hi",
            "bodyFormat": "markdown",
            "idempotencyKey": "k2",
        }));
        assert_eq!(pm["body_format"], "markdown");
        assert_eq!(pm["idempotency_key"], "k2");
        assert!(pm.get("channelId").is_none());

        let ag = build_register_agent_body(&json!({
            "teamId": "t1",
            "externalAgentId": "ext-1",
            "backend": "claude",
            "displayName": "Claude",
            "idempotencyKey": "k3",
        }));
        assert_eq!(ag["external_agent_id"], "ext-1");
        assert_eq!(ag["display_name"], "Claude");
        assert!(ag.get("teamId").is_none());

        let blt = build_post_bulletin_body(&json!({
            "teamId": "t1",
            "body": "hello",
            "bodyFormat": "plain",
            "replyToPostId": "post-0",
            "idempotencyKey": "k4",
        }));
        assert_eq!(blt["body_format"], "plain");
        assert_eq!(blt["reply_to_post_id"], "post-0");
        assert!(blt.get("title").is_none());
        assert!(blt.get("teamId").is_none());

        let dr = build_delivery_receipt_body(&json!({
            "teamId": "t1",
            "deliveryId": "d1",
            "state": "read",
            "addressKind": "server",
            "addressId": "s1",
            "idempotencyKey": "k5",
        }));
        assert_eq!(dr["address_kind"], "server");
        assert_eq!(dr["address_id"], "s1");
        assert!(dr.get("teamId").is_none());
        assert!(dr.get("deliveryId").is_none());

        let pr = build_create_passive_request_body(&json!({
            "teamId": "t1",
            "to": { "kind": "server", "id": "s2" },
            "fromAgentId": "a1",
            "body": "ping",
            "bodyFormat": "plain",
            "expiresInSeconds": 300,
            "idempotencyKey": "k6",
        }));
        assert_eq!(pr["from_agent_id"], "a1");
        assert_eq!(pr["expires_in_seconds"], 300);
        assert!(pr.get("teamId").is_none());

        let mc = build_create_team_message_body(&json!({
            "teamId": "t1",
            "kind": "skill",
            "body": "# Skill",
            "bodyFormat": "markdown",
            "recipients": [{ "kind": "all" }],
            "attachmentIds": ["att-1"],
            "inReplyToMessageId": "m0",
            "skill": {
                "slug": "my-skill",
                "summary": "desc",
                "changeNote": "v2 fix",
                "expectedVersion": 1,
            },
            "idempotencyKey": "k7",
        }));
        assert_eq!(mc["attachment_ids"], json!(["att-1"]));
        assert_eq!(mc["in_reply_to_message_id"], "m0");
        assert_eq!(mc["skill"]["change_note"], "v2 fix");
        assert_eq!(mc["skill"]["expected_version"], 1);
        assert!(mc.get("teamId").is_none());

        let ms = build_team_message_mailbox_state_body(&json!({
            "teamId": "t1",
            "messageId": "m1",
            "addressKind": "server",
            "addressId": "s1",
            "unread": true,
            "expectedVersion": 3,
            "idempotencyKey": "k8",
        }));
        assert_eq!(ms["expected_version"], 3);
        assert!(ms.get("messageId").is_none());

        let pin = build_skill_pin_body(&json!({
            "teamId": "t1",
            "skillId": "sk1",
            "pinned": true,
            "idempotencyKey": "k9",
        }));
        assert_eq!(pin["pinned"], true);
        assert_eq!(pin["idempotency_key"], "k9");
        assert!(pin.get("teamId").is_none());
        assert!(pin.get("skillId").is_none());

        assert_eq!(build_members_path("t1", None), "/v1/teams/t1/members");
        assert_eq!(build_members_path("t1", Some("cur-1")), "/v1/teams/t1/members?cursor=cur-1&limit=50");

        let list_q = build_team_messages_list_query(&json!({ "box": "inbox", "limit": 25 }));
        assert!(list_q.contains("include_mailbox_state=true"));
        assert!(list_q.contains("include_mail_subject=true"));
        assert!(list_q.contains("include_revision=1"));
        assert!(list_q.contains("include_mailbox_coverage=1"));
        let get_q = build_team_message_get_query();
        assert!(get_q.contains("include_mailbox_state=true"));
        assert!(get_q.contains("include_mail_subject=true"));
        assert!(get_q.contains("include_revision=1"));
    }

    #[test]
    fn unwrappers_team_details_deletions_and_attachment_cache() {
        assert_eq!(unwrap_field(json!({ "member": { "id": "m1" } }), "member")["id"], "m1");
        assert_eq!(unwrap_field(json!({ "channel": { "id": "c1" } }), "channel")["id"], "c1");
        assert_eq!(unwrap_field(json!({ "message": { "id": "msg1" } }), "message")["id"], "msg1");
        assert_eq!(unwrap_field(json!({ "server": { "id": "s1" } }), "server")["id"], "s1");
        assert_eq!(unwrap_field(json!({ "agent": { "id": "a1" } }), "agent")["id"], "a1");
        assert_eq!(unwrap_field(json!({ "post": { "id": "p1" } }), "post")["id"], "p1");
        assert_eq!(unwrap_field(json!({ "delivery": { "id": "d1" } }), "delivery")["id"], "d1");
        assert_eq!(unwrap_field(json!({ "attachment": { "id": "att1" } }), "attachment")["id"], "att1");

        // team-hub:team details includes scope, membership, members array, pagination, nodes, channels
        let details = build_team_details(
            json!({ "profileId": "p1", "profileGeneration": 1, "serverIdentity": "srv", "generation": 2, "hubIdentity": "hub" }),
            json!({ "id": "t1", "role": "owner", "status": "active" }),
            &json!({
                "members": [{ "principal_id": "u1", "role": "owner", "status": "active", "display_name": "Alice" }],
                "has_more": true,
                "next_cursor": "c-next",
            }),
            &json!({ "nodes": [] }),
            &json!({ "channels": [] }),
            Some(&json!({ "id": "u1", "display_name": "Alice" })),
        );
        assert_eq!(details["scope"]["profileId"], "p1");
        assert_eq!(details["membership"]["principal_id"], "u1");
        assert_eq!(details["members"].as_array().unwrap().len(), 1);
        assert_eq!(details["membersHasMore"], true);
        assert_eq!(details["membersNextCursor"], "c-next");

        // deletions:list wrapper
        let sup = wrap_network_deletions_result(200, json!({ "deletions": [], "next_after_sequence": 0, "has_more": false }), "/d").unwrap();
        assert_eq!(sup["supported"], true);
        assert!(sup["page"]["deletions"].is_array());
        let unsup = wrap_network_deletions_result(404, json!({ "detail": "Not found" }), "/d").unwrap();
        assert_eq!(unsup["supported"], false);
        assert_eq!(unsup["reason"], "unsupported");
        let unsup501 = wrap_network_deletions_result(501, json!({}), "/d").unwrap();
        assert_eq!(unsup501["supported"], false);

        // attachment:cache result + UTF-8 truncation preview
        let cached = build_attachment_cache_result(
            json!({ "id": "att1", "team_id": "t1", "file_name": "notes.md", "media_type": "text/markdown" }),
            "agentsdock-media://team/p1/1/1/cache/t1/att1",
            "hello 🌍 world".as_bytes(),
            Some(8), // cuts right inside the 4-byte emoji
        )
        .unwrap();
        assert_eq!(cached["attachment"]["id"], "att1");
        assert_eq!(cached["media_url"], "agentsdock-media://team/p1/1/1/cache/t1/att1");
        assert_eq!(cached["text_preview"]["text"], "hello ");
        assert_eq!(cached["text_preview"]["byte_size"], 8);
        assert_eq!(cached["text_preview"]["truncated"], true);

        // normalize_secure_peer_list returns bare array
        let list = normalize_secure_peer_list(&json!({
            "peers": [{ "id": "11111111-1111-4111-8111-111111111111", "direction": "incoming", "status": "connected", "hub_id": "hub-1" }]
        }));
        assert!(list.is_array());
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["hubIdentity"], "hub-1");

        // dispatch_availability returns { available, reason }
        let dir = tempfile::tempdir().unwrap();
        let mgr = TeamHubManager::new(dir.path().to_path_buf(), reqwest::Client::new());
        let avail = mgr.dispatch_availability();
        assert_eq!(avail["available"], false);
        assert!(avail["reason"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(avail.get("state").is_none());

        // remaining snake_case builders
        let rev_msg = build_revise_team_message_body(&json!({
            "teamId": "t1", "messageId": "m1", "body": "edited", "bodyFormat": "plain", "expectedVersion": 2, "idempotencyKey": "k10"
        }));
        assert_eq!(rev_msg["expected_version"], 2);
        assert_eq!(rev_msg["body_format"], "plain");
        assert!(rev_msg.get("messageId").is_none());

        let dis_msg = build_dismiss_team_message_body(&json!({
            "teamId": "t1", "messageId": "m1", "addressKind": "server", "addressId": "s1", "idempotencyKey": "k11"
        }));
        assert_eq!(dis_msg["address_kind"], "server");
        assert_eq!(dis_msg["address_id"], "s1");
        assert!(dis_msg.get("messageId").is_none());

        let arch = build_skill_archive_body(&json!({
            "teamId": "t1", "skillId": "sk1", "archived": true, "idempotencyKey": "k12"
        }));
        assert_eq!(arch["archived"], true);
        assert!(arch.get("skillId").is_none());

        let rpr = build_reply_passive_request_body(&json!({
            "teamId": "t1", "requestId": "req1", "fromAgentId": "ag1", "body": "ok", "bodyFormat": "plain", "idempotencyKey": "k13"
        }));
        assert_eq!(rpr["from_agent_id"], "ag1");
        assert!(rpr.get("requestId").is_none());

        let fence = sample_fence();
        let rej = build_secure_peer_reject_body(&json!({
            "pairingId": "p1", "expectedPeerServerIdentity": "srv-p", "expectedTranscriptHash": "a".repeat(64), "reason": "nope"
        }), &fence);
        assert_eq!(rej["expected_peer_server_identity"], "srv-p");
        assert_eq!(rej["reason"], "nope");
        assert_eq!(rej["confirmed"], true);

        let deact = build_secure_peer_deactivate_body(&json!({
            "connectionId": "c1", "expectedHostServerIdentity": "srv-h", "expectedHubIdentity": "hub-1"
        }), &fence);
        assert_eq!(deact["expected_host_server_identity"], "srv-h");
        assert_eq!(deact["expected_hub_id"], "hub-1");
        assert!(deact.get("connectionId").is_none());

        let th_rev = build_team_hub_secure_peer_revoke_body(&json!({
            "peerId": "p1", "idempotencyKey": "k14", "expectedCertificateFingerprint": "sha256:abcd"
        }));
        assert_eq!(th_rev["idempotency_key"], "k14");
        assert_eq!(th_rev["expected_certificate_fingerprint"], "sha256:abcd");
        assert!(th_rev.get("peerId").is_none());
    }

    #[test]
    fn wave2_pure_helpers_cover_extraction_bootstrap_thread_skills_caps_and_secure_peer() {
        // 1. Nested host_info["team_hub"] extraction + flat fallback
        let nested = json!({
            "phase": "idle",
            "server_name": "Host Alpha",
            "team_hub": {
                "available": true,
                "designated_host": true,
                "server_session_base_path": "/api/team-hub-server",
                "hub_id": "hub-nested",
                "transport": "loopback",
            }
        });
        let th = extract_host_team_hub_info(&nested);
        assert_eq!(th["hub_id"], "hub-nested");
        assert_eq!(th["server_session_base_path"], "/api/team-hub-server");
        let flat = json!({ "enabled": true, "hub_id": "hub-flat" });
        assert_eq!(extract_host_team_hub_info(&flat)["hub_id"], "hub-flat");

        // 3. Bootstrap redeem body omits team_name & loopback omits request-id header
        let (lb_body, lb_headers) = build_bootstrap_redeem_request(
            "owner@example.com",
            "Alice",
            "MacBook",
            "proof-123",
            Some("req-1"),
            "loopback",
        );
        assert_eq!(lb_body, json!({
            "email": "owner@example.com",
            "display_name": "Alice",
            "device_label": "MacBook",
        }));
        assert!(lb_body.get("team_name").is_none());
        assert_eq!(lb_headers.len(), 1);
        assert_eq!(lb_headers[0], ("X-Team-Hub-Bootstrap-Proof", "proof-123".to_string()));

        let (ts_body, ts_headers) = build_bootstrap_redeem_request(
            "owner@example.com",
            "Alice",
            "MacBook",
            "proof-456",
            Some("req-2"),
            "tailscale_serve",
        );
        assert!(ts_body.get("team_name").is_none());
        assert_eq!(ts_headers.len(), 2);
        assert_eq!(ts_headers[1], ("X-Team-Hub-Bootstrap-Request-Id", "req-2".to_string()));

        // 5. Upload chunk sizing caps at 1 MiB
        assert_eq!(
            effective_upload_chunk_bytes(Some(&json!({
                "team_messages_v1": { "attachments": { "chunk_bytes": 8_388_608 } }
            }))),
            1_048_576
        );
        assert_eq!(
            effective_upload_chunk_bytes(Some(&json!({
                "team_messages_v1": { "attachments": { "chunk_bytes": 262_144 } }
            }))),
            262_144
        );

        // 8. Nested skill attachments receive team_id recursively
        let mut skill = json!({
            "id": "sk-1",
            "attachments": [{ "id": "att-a" }],
            "latest_version": { "version": 2, "attachments": [{ "id": "att-b" }] },
            "versions": [{ "version": 1, "attachments": [{ "id": "att-c" }] }],
        });
        inject_skill_team_context(&mut skill, "team-42");
        assert_eq!(skill["team_id"], "team-42");
        assert_eq!(skill["attachments"][0]["team_id"], "team-42");
        assert_eq!(skill["latest_version"]["team_id"], "team-42");
        assert_eq!(skill["latest_version"]["attachments"][0]["team_id"], "team-42");
        assert_eq!(skill["versions"][0]["team_id"], "team-42");
        assert_eq!(skill["versions"][0]["attachments"][0]["team_id"], "team-42");

        // 9. Completion response classification for Python + agentsdock-server-rs
        assert_eq!(
            classify_completion_response(&json!({ "completion_state": "completed" })),
            CompletionPollOutcome::Completed
        );
        assert_eq!(
            classify_completion_response(&json!({ "completion_state": "cancelled" })),
            CompletionPollOutcome::Terminal("cancelled")
        );
        assert_eq!(
            classify_completion_response(&json!({ "completion_state": "expired" })),
            CompletionPollOutcome::Terminal("expired")
        );
        assert_eq!(
            classify_completion_response(&json!({
                "completion_state": "unavailable",
                "reason": "observation_window_elapsed"
            })),
            CompletionPollOutcome::Continue
        );
        assert!(matches!(
            classify_completion_response(&json!({
                "completion_state": "unavailable",
                "reason": "host_disconnected"
            })),
            CompletionPollOutcome::Unavailable(_)
        ));
        assert_eq!(
            classify_completion_response(&json!({
                "pairing": { "status": "cancelled" },
                "completed": false
            })),
            CompletionPollOutcome::Terminal("cancelled")
        );
        assert_eq!(
            classify_completion_response(&json!({
                "pairing": { "status": "approved" },
                "completed": true
            })),
            CompletionPollOutcome::Completed
        );
        assert_eq!(
            classify_completion_response(&json!({
                "pairing": { "status": "pending" },
                "completed": false
            })),
            CompletionPollOutcome::Continue
        );

        // 10. Secure peer normalizer & wire compat (Python + Rust)
        let rust_status = normalize_secure_peer_control_status(&json!({
            "server_identity": "srv-rs",
            "connections": [
                { "connection_id": "conn-inactive", "active": false },
                { "connection_id": "conn-active-1", "active": true }
            ],
            "pairings": []
        }));
        assert_eq!(rust_status["activeConnectionId"], "conn-active-1");

        let trusted_peer = normalize_secure_peer_pairing(&json!({
            "peer_id": "peer-uuid-1",
            "team_id": "team-1",
            "display_name": "Peer Node",
            "revoked": false,
        }));
        assert_eq!(trusted_peer["status"], "approved");
        assert_eq!(trusted_peer["trustState"], "trusted");
        assert_eq!(trusted_peer["connectionId"], "peer-uuid-1");
        assert_eq!(normalize_secure_peer_pairing(&trusted_peer), trusted_peer);

        let fence = sample_fence();
        let rev_rs = build_secure_peer_route_revoke_body(
            &json!({ "expectedConnectionId": "c1", "expectedRevision": "7" }),
            &fence,
        );
        assert_eq!(rev_rs["expected_revision"], json!(7));
        let rev_py = build_secure_peer_route_revoke_body(
            &json!({ "expectedConnectionId": "c1", "expectedRevision": "rev_00000000000000000000000000000001" }),
            &fence,
        );
        assert_eq!(rev_py["expected_revision"], "rev_00000000000000000000000000000001");

        let revoked_from_status = extract_revoked_peer_record(
            &json!({
                "host": { "enabled": true },
                "pairings": [{ "id": "p-9", "peer_id": "p-9", "status": "approved" }]
            }),
            "p-9",
            "team-1",
        );
        assert_eq!(revoked_from_status["status"], "revoked");
        assert_eq!(revoked_from_status["trustState"], "revoked");
        assert_eq!(revoked_from_status["id"], "p-9");

        let revoked_fallback = extract_revoked_peer_record(
            &json!({ "host": { "enabled": true }, "pairings": [] }),
            "p-missing",
            "team-2",
        );
        assert_eq!(revoked_fallback["status"], "revoked");
        assert_eq!(revoked_fallback["id"], "p-missing");
        assert_eq!(revoked_fallback["teamId"], "team-2");

        // 11. Thread default limit = 25 and clamped <= 25
        assert_eq!(
            build_team_message_thread_query(&json!({ "teamId": "t1", "messageId": "m1" })),
            "after_sequence=0&limit=25"
        );
        assert_eq!(
            build_team_message_thread_query(&json!({ "limit": 50, "afterSequence": 10 })),
            "after_sequence=10&limit=25"
        );
        assert_eq!(
            build_team_message_thread_query(&json!({ "limit": 12 })),
            "after_sequence=0&limit=12"
        );
        assert_eq!(
            build_team_message_thread_query(&json!({ "limit": 0 })),
            "after_sequence=0&limit=1"
        );

        // 13. Legacy Hub missing team_messages_v1 returns error matching TeamNetwork.tsx check
        let legacy_err = resolve_team_messages_capabilities(
            Some(&json!({ "team_network_v1": { "available": true, "version": 1 } })),
            Some(12),
            true,
        )
        .unwrap_err();
        assert!(legacy_err
            .to_string()
            .contains("does not support Team Messages yet"));
        let no_caps_err = resolve_team_messages_capabilities(None, Some(10), true).unwrap_err();
        assert!(no_caps_err
            .to_string()
            .contains("does not support Team Messages yet"));
        let disabled_err = resolve_team_messages_capabilities(
            Some(&json!({ "team_messages_v1": { "available": false } })),
            Some(18),
            true,
        )
        .unwrap_err();
        assert!(disabled_err
            .to_string()
            .contains("does not support Team Messages yet"));
    }

    async fn spawn_mock_server(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    fn make_test_state(base_url: &str, token: &str) -> (tempfile::TempDir, Arc<DesktopHostState>) {
        let dir = tempfile::tempdir().unwrap();
        let state = DesktopHostState::new(
            dir.path().join("user"),
            dir.path().join("renderer"),
            "bridge-test-token".to_string(),
            Some(base_url.to_string()),
            Some(token.to_string()),
        )
        .unwrap();
        (dir, state)
    }

    #[tokio::test]
    async fn wave2_server_managed_paired_node_profile_isolation_and_role_configure() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::{get, post};
        use axum::{Json, Router};

        let mode = Arc::new(RwLock::new("server_managed".to_string()));
        let server_name_store = Arc::new(RwLock::new("Host Alpha".to_string()));

        let m1 = Arc::clone(&mode);
        let sn1 = Arc::clone(&server_name_store);
        let m2 = Arc::clone(&mode);
        let sn2 = Arc::clone(&server_name_store);
        let m3 = Arc::clone(&mode);
        let sn3 = Arc::clone(&server_name_store);
        let sn4 = Arc::clone(&server_name_store);

        let app = Router::new()
            .route(
                "/api/health",
                get(move || {
                    let sn = sn4.read().clone();
                    async move {
                        Json(json!({
                            "ok": true,
                            "server_identity": "srv-1",
                            "server_instance_id": "inst-1",
                            "server_name": sn,
                        }))
                    }
                }),
            )
            .route(
                "/api/admin/team-hub/host",
                get(move |headers: HeaderMap| {
                    let cur_mode = m1.read().clone();
                    let sn = sn1.read().clone();
                    async move {
                        assert_eq!(
                            headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()),
                            Some("tok-secret")
                        );
                        match cur_mode.as_str() {
                            "server_managed" => Json(json!({
                                "phase": "idle",
                                "server_identity": "srv-1",
                                "server_name": sn,
                                "team_hub": {
                                    "available": true,
                                    "designated_host": true,
                                    "base_path": "/api/team-hub",
                                    "server_session_base_path": "/api/team-hub-server",
                                    "transport": "loopback",
                                    "hub_id": "hub-srv-1",
                                    "host_server_identity": "srv-1",
                                    "routes": [],
                                }
                            })),
                            "secure_peer" => Json(json!({
                                "phase": "idle",
                                "server_identity": "srv-1",
                                "server_name": sn,
                                "team_hub": {
                                    "available": true,
                                    "designated_host": false,
                                    "transport": "secure_peer",
                                    "base_path": "/api/team-hub-secure/conn-99",
                                    "connection_id": "conn-99",
                                    "host_server_identity": "host-remote-1",
                                    "hub_id": "hub-peer-99",
                                    "routes": [{
                                        "transport": "secure_peer",
                                        "base_path": "/api/team-hub-secure/conn-99",
                                        "connection_id": "conn-99",
                                        "host_server_identity": "host-remote-1",
                                        "hub_id": "hub-peer-99",
                                    }]
                                }
                            })),
                            _ => Json(json!({
                                "phase": "idle",
                                "server_identity": "srv-1",
                                "server_name": sn,
                                "team_hub": {
                                    "available": false,
                                    "designated_host": false,
                                    "routes": [],
                                    "message": "This server is a Team Network member."
                                }
                            })),
                        }
                    }
                }),
            )
            .route(
                "/api/admin/team-hub/host/enable",
                post(move |Json(body): Json<Value>| {
                    let m = Arc::clone(&m2);
                    let sn = Arc::clone(&sn2);
                    async move {
                        let new_name = body["server_name"].as_str().unwrap_or("Host").to_string();
                        *sn.write() = new_name.clone();
                        *m.write() = "server_managed".to_string();
                        Json(json!({
                            "phase": "complete",
                            "server_name": new_name,
                            "team_hub": {
                                "available": true,
                                "designated_host": true,
                                "server_session_base_path": "/api/team-hub-server",
                                "hub_id": "hub-srv-1",
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/admin/team-hub/host/disable",
                post(move |Json(body): Json<Value>| {
                    let m = Arc::clone(&m3);
                    let sn = Arc::clone(&sn3);
                    async move {
                        let new_name = body["server_name"].as_str().unwrap_or("Member").to_string();
                        *sn.write() = new_name.clone();
                        *m.write() = "disabled".to_string();
                        Json(json!({
                            "phase": "complete",
                            "server_name": new_name,
                            "team_hub": {
                                "available": false,
                                "designated_host": false,
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/team-hub-server/v1/health",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) != Some("tok-secret") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "unauthorized" })));
                    }
                    assert!(headers.get("authorization").is_none());
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "service": "agentsdock-team-hub",
                            "api_version": 1,
                            "hub_id": "hub-srv-1",
                            "bootstrapped": true,
                            "bootstrap_required": false,
                            "server_session_available": true,
                            "capabilities": {
                                "team_network_v1": { "available": true, "version": 1 },
                                "team_messages_v1": { "available": true, "version": 1 }
                            }
                        })),
                    )
                }),
            )
            .route(
                "/api/team-hub-server/v1/server-session",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) != Some("tok-secret") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "unauthorized" })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "principal": { "id": "srv-principal-1", "display_name": "Host Alpha", "kind": "server" },
                            "session": { "id": "srv-sess-1" },
                            "teams": [{ "id": "team-1", "display_name": "Core", "status": "active" }]
                        })),
                    )
                }),
            )
            .route(
                "/api/team-hub-secure/conn-99/v1/health",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) != Some("tok-secret") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "unauthorized" })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "ok": true,
                            "hub_id": "hub-peer-99",
                            "bootstrapped": true,
                            "bootstrap_required": false,
                            "peer_session_available": true,
                            "capabilities": { "team_network_v1": { "available": true, "version": 1 } }
                        })),
                    )
                }),
            )
            .route(
                "/api/team-hub-secure/conn-99/v1/peer-session",
                get(|headers: HeaderMap| async move {
                    if headers.get("x-agentsdock-token").and_then(|v| v.to_str().ok()) != Some("tok-secret") {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "detail": "unauthorized" })));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "principal": { "id": "peer-principal-99", "display_name": "Peer Node", "kind": "server" },
                            "session": { "id": "peer-sess-99" },
                            "teams": [{ "id": "team-peer", "display_name": "Shared", "status": "active" }]
                        })),
                    )
                }),
            );

        let (base_url, srv_handle) = spawn_mock_server(app).await;
        let (_dir, state) = make_test_state(&base_url, "tok-secret");

        // Bug 1 & 2a: Server-managed connect through nested team_hub + /api/team-hub-server
        let st = state.team_hub.connect(&state, &json!({})).await;
        assert_eq!(st["authenticated"], true);
        assert_eq!(st["serverManaged"], true);
        assert_eq!(st["authenticationMode"], "server");
        assert_eq!(st["connectionState"], "authenticated");
        assert_eq!(st["designatedHost"], true);
        assert_eq!(st["serverName"], "Host Alpha");
        assert_eq!(st["hubIdentity"], "hub-srv-1");
        assert_eq!(st["principal"]["id"], "srv-principal-1");

        // Bug 7a: Rename host updates status().serverName over local profile name
        let renamed = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:server-role:configure",
                &[
                    json!({ "profileId": state.active_profile_id() }),
                    json!({ "role": "host", "serverName": "Renamed Host", "renameOnly": true }),
                ],
            )
            .await
            .unwrap();
        assert_eq!(renamed["serverName"], "Renamed Host");
        assert_eq!(renamed["designatedHost"], true);

        // Bug 7b: Disabling host resets designatedHost=false & connectionState=unavailable
        let disabled = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:server-role:configure",
                &[
                    json!({ "profileId": state.active_profile_id() }),
                    json!({ "role": "member", "serverName": "Member Node" }),
                ],
            )
            .await
            .unwrap();
        assert_eq!(disabled["designatedHost"], false);
        assert_eq!(disabled["connectionState"], "unavailable");
        assert_eq!(disabled["authenticated"], false);
        assert_eq!(disabled["serverName"], "Member Node");
        assert!(disabled["hubUrl"].is_null());

        // Bug 2b: Paired-node secure_peer session establishment + legacy Hub team_messages error
        *mode.write() = "secure_peer".to_string();
        let peer_st = state.team_hub.connect(&state, &json!({})).await;
        assert_eq!(peer_st["authenticated"], true);
        assert_eq!(peer_st["authenticationMode"], "paired_node");
        assert_eq!(peer_st["connectionState"], "authenticated");
        assert_eq!(peer_st["connectionId"], "conn-99");
        assert_eq!(peer_st["hostServerIdentity"], "host-remote-1");
        assert_eq!(peer_st["principal"]["id"], "peer-principal-99");
        // Verify legacy hub missing team_messages_v1 returns error via dispatch
        let tm_err = state
            .team_hub
            .dispatch(&state, "team-hub:network:messages:capabilities", &[])
            .await
            .unwrap_err();
        assert!(tm_err.to_string().contains("does not support Team Messages yet"));

        // Bug 4: Cross-profile isolation auto-resets runtime & cancels waiters on profile switch
        let (tx, rx) = tokio::sync::watch::channel(false);
        state
            .team_hub
            .wait_cancels
            .write()
            .insert("req-stale".to_string(), (1, tx));
        let gen_before = state.team_hub.generation.load(Ordering::SeqCst);
        let prof_b = state
            .upsert_profile(
                None,
                &json!({ "name": "Profile B", "serverUrl": "http://127.0.0.1:9", "accessToken": "tok-b" }),
                true,
            )
            .unwrap();
        assert_ne!(prof_b["id"].as_str().unwrap(), "default");
        let st_b = state.team_hub.status(&state);
        assert_eq!(st_b["authenticated"], false);
        assert_eq!(st_b["connectionState"], "disconnected");
        assert!(st_b["principal"].is_null());
        assert!(st_b["hubUrl"].is_null());
        assert!(*rx.borrow(), "wait_cancels must be cancelled on profile switch");
        assert!(state.team_hub.generation.load(Ordering::SeqCst) > gen_before);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn wave2_attachments_admission_chunking_sha256_cache_secrets_and_cancellable_wait() {
        use axum::body::Bytes;
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::{get, post, put};
        use axum::{Json, Router};

        let uploaded_ranges = Arc::new(RwLock::new(Vec::<String>::new()));
        let uploaded_bytes = Arc::new(RwLock::new(Vec::<u8>::new()));
        let download_ranges = Arc::new(RwLock::new(Vec::<Option<String>>::new()));
        // 5 MiB deterministic payload (> 4 MiB download chunk threshold)
        let big_payload = Arc::new((0..(5 * 1024 * 1024)).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
        let big_sha = hex::encode(Sha256::digest(big_payload.as_slice()));
        let bad_sha = "0".repeat(64);
        let received_secrets = Arc::new(RwLock::new(Vec::<String>::new()));

        let ur = Arc::clone(&uploaded_ranges);
        let ub = Arc::clone(&uploaded_bytes);
        let dr = Arc::clone(&download_ranges);
        let bp = Arc::clone(&big_payload);
        let bsha = big_sha.clone();
        let badsha = bad_sha.clone();
        let rs1 = Arc::clone(&received_secrets);
        let rs2 = Arc::clone(&received_secrets);

        let app = Router::new()
            .route(
                "/api/health",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "server_identity": "srv-att",
                        "server_instance_id": "inst-att",
                    }))
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments",
                post(|Json(b): Json<Value>| async move {
                    Json(json!({
                        "attachment": {
                            "id": "att-1",
                            "file_name": b["file_name"],
                            "media_type": b["media_type"],
                            "byte_size": b["byte_size"],
                            "sha256": b["sha256"],
                            "state": "uploading",
                        }
                    }))
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-1/content",
                put(move |headers: HeaderMap, body: Bytes| {
                    let ur = Arc::clone(&ur);
                    let ub = Arc::clone(&ub);
                    async move {
                        let cr = headers
                            .get("content-range")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        ur.write().push(cr);
                        ub.write().extend_from_slice(&body);
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-1",
                get(|| async {
                    Json(json!({
                        "attachment": { "id": "att-1", "state": "ready", "media_type": "application/octet-stream" }
                    }))
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-big",
                get(move || {
                    let sha = bsha.clone();
                    async move {
                        Json(json!({
                            "attachment": {
                                "id": "att-big",
                                "file_name": "big.bin",
                                "media_type": "application/x-custom",
                                "byte_size": 5 * 1024 * 1024,
                                "sha256": sha,
                                "state": "ready",
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-big/content",
                get(move |headers: HeaderMap| {
                    let dr = Arc::clone(&dr);
                    let bp = Arc::clone(&bp);
                    async move {
                        let range_hdr = headers
                            .get("range")
                            .and_then(|v| v.to_str().ok())
                            .map(String::from);
                        dr.write().push(range_hdr.clone());
                        if let Some(r) = range_hdr.and_then(|s| s.strip_prefix("bytes=").map(String::from)) {
                            let (s, e) = r.split_once('-').unwrap();
                            let start: usize = s.parse().unwrap();
                            let end: usize = e.parse().unwrap();
                            let slice = bp[start..=end].to_vec();
                            return (
                                StatusCode::PARTIAL_CONTENT,
                                [(
                                    axum::http::header::CONTENT_RANGE,
                                    format!("bytes {start}-{end}/{}", bp.len()),
                                )],
                                slice,
                            );
                        }
                        (
                            StatusCode::OK,
                            [(
                                axum::http::header::CONTENT_RANGE,
                                format!("bytes 0-{}/{}", bp.len() - 1, bp.len()),
                            )],
                            bp.as_ref().clone(),
                        )
                    }
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-bad",
                get(move || {
                    let sha = badsha.clone();
                    async move {
                        Json(json!({
                            "attachment": {
                                "id": "att-bad",
                                "media_type": "text/plain",
                                "byte_size": 5,
                                "sha256": sha,
                                "state": "ready",
                            }
                        }))
                    }
                }),
            )
            .route(
                "/api/team-hub/v1/teams/t1/network/attachments/att-bad/content",
                get(|| async { "hello" }),
            )
            .route(
                "/api/team-hub/v1/invitations/redeem",
                post(move |Json(b): Json<Value>| {
                    let rs1 = Arc::clone(&rs1);
                    async move {
                        rs1.write().push(b["token"].as_str().unwrap_or("").to_string());
                        Json(json!({
                            "access_token": "jwt-joined",
                            "principal": { "id": "p-join", "display_name": "Bob", "kind": "human" },
                            "session": { "id": "s-join" },
                            "teams": [{ "id": "t1", "status": "active" }]
                        }))
                    }
                }),
            )
            .route(
                "/api/team-hub/v1/device-recovery/redeem",
                post(move |headers: HeaderMap| {
                    let rs2 = Arc::clone(&rs2);
                    async move {
                        let p = headers
                            .get("x-team-hub-device-recovery-proof")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        rs2.write().push(p);
                        Json(json!({
                            "access_token": "jwt-rec",
                            "principal": { "id": "p-rec", "display_name": "Bob", "kind": "human" },
                            "session": { "id": "s-rec" },
                            "teams": [{ "id": "t1", "status": "active" }]
                        }))
                    }
                }),
            )
            .route(
                "/api/admin/secure-peers/v1/pairings/11111111-1111-4111-8111-111111111111/completion",
                get(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    Json(json!({ "completion_state": "completed" }))
                }),
            );

        let (base_url, srv_handle) = spawn_mock_server(app).await;
        let (dir, state) = make_test_state(&base_url, "tok-att");
        {
            let mut rt = state.team_hub.runtime.write();
            rt.runtime_profile_id = Some(state.active_profile_id());
            rt.hub_url = Some(format!("{base_url}/api/team-hub"));
            rt.capabilities = Some(json!({
                "team_messages_v1": { "available": true, "attachments": { "chunk_bytes": 8_388_608 } }
            }));
        }

        // Bug 6: Unadmitted path rejected on declare and upload
        let secret_file = dir.path().join("unadmitted.txt");
        std::fs::write(&secret_file, b"top-secret").unwrap();
        let decl_unadmitted = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:declare",
                &[json!({}), json!({ "teamId": "t1", "path": secret_file.to_str().unwrap() })],
            )
            .await;
        assert!(decl_unadmitted.is_err());

        // Bug 5 & 6: Admitted 0-byte file rejected cleanly before HTTP call
        let empty_file = dir.path().join("empty.bin");
        std::fs::write(&empty_file, b"").unwrap();
        state.admit_upload_path(empty_file.clone());
        let empty_decl = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:declare",
                &[json!({}), json!({ "teamId": "t1", "path": empty_file.to_str().unwrap() })],
            )
            .await
            .unwrap_err();
        assert!(empty_decl.to_string().contains("empty"));
        let empty_up = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:upload",
                &[json!({}), json!({ "teamId": "t1", "attachmentId": "att-1", "path": empty_file.to_str().unwrap() })],
            )
            .await
            .unwrap_err();
        assert!(empty_up.to_string().contains("empty"));
        assert!(uploaded_ranges.read().is_empty());

        // Bug 5: Admitted 2.5 MiB file uploads in 3 chunks of <= 1 MiB with exact Content-Range
        let upload_file = dir.path().join("payload.bin");
        let payload_len = 2 * 1_048_576 + 524_288; // 2.5 MiB
        let payload_data: Vec<u8> = (0..payload_len).map(|i| (i % 199) as u8).collect();
        std::fs::write(&upload_file, &payload_data).unwrap();
        state.admit_upload_path(upload_file.clone());
        let declared = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:declare",
                &[json!({}), json!({ "teamId": "t1", "path": upload_file.to_str().unwrap() })],
            )
            .await
            .unwrap();
        assert_eq!(declared["attachment"]["byte_size"], payload_len);
        let uploaded = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:upload",
                &[json!({}), json!({ "teamId": "t1", "attachmentId": "att-1", "path": upload_file.to_str().unwrap() })],
            )
            .await
            .unwrap();
        assert_eq!(uploaded["team_id"], "t1");
        assert_eq!(
            *uploaded_ranges.read(),
            vec![
                format!("bytes 0-1048575/{payload_len}"),
                format!("bytes 1048576-2097151/{payload_len}"),
                format!("bytes 2097152-{}/{payload_len}", payload_len - 1),
            ]
        );
        assert_eq!(*uploaded_bytes.read(), payload_data);

        // Bug 5: Chunked <= 4 MiB Range download, SHA-256 verification, atomic sidecar & resolve_cached_attachment
        let cached = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:cache",
                &[json!({}), json!({ "teamId": "t1", "attachmentId": "att-big" })],
            )
            .await
            .unwrap();
        assert_eq!(cached["attachment"]["id"], "att-big");
        assert_eq!(
            *download_ranges.read(),
            vec![
                Some("bytes=0-4194303".to_string()),
                Some("bytes=4194304-5242879".to_string()),
            ]
        );
        let pid = state.active_profile_id();
        let (cached_path, cached_mime) = state
            .team_hub
            .resolve_cached_attachment(Some(&pid), "t1", "att-big")
            .expect("scoped cached attachment must resolve");
        assert_eq!(cached_mime.as_deref(), Some("application/x-custom"));
        assert_eq!(std::fs::read(&cached_path).unwrap().len(), 5 * 1024 * 1024);
        // Traversal rejected
        assert!(state.team_hub.resolve_cached_attachment(Some(&pid), "../etc", "att-big").is_none());
        assert!(state.team_hub.resolve_cached_attachment(Some(&pid), "t1", "a/b").is_none());
        // Legacy fallback resolves when scoped file absent
        let legacy_dir = state.user_data_dir.join("team-attachments").join("legacy-t");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        std::fs::write(legacy_dir.join("legacy-a"), b"legacy-data").unwrap();
        let (leg_path, leg_mime) = state
            .team_hub
            .resolve_cached_attachment(Some(&pid), "legacy-t", "legacy-a")
            .expect("legacy fallback must resolve");
        assert_eq!(std::fs::read(leg_path).unwrap(), b"legacy-data");
        assert!(leg_mime.is_none());

        // SHA-256 mismatch rejects caching
        let sha_err = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:network:attachment:cache",
                &[json!({}), json!({ "teamId": "t1", "attachmentId": "att-bad" })],
            )
            .await
            .unwrap_err();
        assert!(sha_err.to_string().contains("SHA-256"));
        assert!(state.team_hub.resolve_cached_attachment(Some(&pid), "t1", "att-bad").is_none());

        // Bug 12: Ephemeral secret consumption (one-time) + missing secret error
        let join_missing = state
            .team_hub
            .dispatch(&state, "team-hub:join", &[json!({ "email": "bob@example.com" })])
            .await;
        assert!(join_missing.is_err());

        let inv_handle = state.store_ephemeral_secret("invitation_token", "inv-secret-xyz");
        let joined = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:join",
                &[json!({ "email": "bob@example.com", "secretHandle": inv_handle })],
            )
            .await
            .unwrap();
        assert_eq!(joined["status"]["authenticated"], true);
        // Re-using consumed handle must fail
        let replay = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:join",
                &[json!({ "email": "bob@example.com", "secretHandle": inv_handle })],
            )
            .await;
        assert!(replay.is_err());

        let rec_handle = state.store_ephemeral_secret("device_recovery_proof", "rec-proof-999");
        let recovered = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:device-recover",
                &[json!({ "deviceLabel": "Mac", "secretHandle": rec_handle })],
            )
            .await
            .unwrap();
        assert_eq!(recovered["status"]["authenticated"], true);
        assert_eq!(
            *received_secrets.read(),
            vec!["inv-secret-xyz".to_string(), "rec-proof-999".to_string()]
        );

        // Bug 9: Cancellable completion-wait immediately drops long-poll HTTP & cleans up wait_cancels
        let state_wait = Arc::clone(&state);
        let wait_task = tokio::spawn(async move {
            state_wait
                .team_hub
                .dispatch(
                    &state_wait,
                    "team-hub:secure-peer:completion-wait",
                    &[
                        json!({ "profileId": state_wait.active_profile_id() }),
                        json!({
                            "pairingId": "11111111-1111-4111-8111-111111111111",
                            "expectedTranscriptHash": "a".repeat(64),
                            "requestId": "obs-cancel-1",
                        }),
                    ],
                )
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let stop_started = std::time::Instant::now();
        let _ = state
            .team_hub
            .dispatch(
                &state,
                "team-hub:secure-peer:completion-stop",
                &[json!({}), json!("obs-cancel-1")],
            )
            .await
            .unwrap();
        let wait_res = wait_task.await.unwrap();
        assert!(wait_res.is_err(), "cancelled completion-wait must return Err");
        assert!(
            stop_started.elapsed() < std::time::Duration::from_secs(2),
            "completion-stop must immediately cancel in-flight long-poll"
        );
        assert!(
            state.team_hub.wait_cancels.read().is_empty(),
            "wait_cancels must not leak after cancellation/error"
        );

        srv_handle.abort();
    }
}
