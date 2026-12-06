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
    connection_state: String,
    hub_url: Option<String>,
    hub_identity: Option<String>,
    transport: Option<String>,
    connection_id: Option<String>,
    host_server_identity: Option<String>,
    designated_host: bool,
    server_managed: bool,
    authenticated: bool,
    bootstrap_required: bool,
    principal: Option<Value>,
    session: Option<Value>,
    teams: Vec<Value>,
    capabilities: Option<Value>,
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
    wait_cancels: RwLock<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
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
            wait_cancels: RwLock::new(HashMap::new()),
        })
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
        let saved = self.bindings.read().get(&pid).cloned();
        let rt = self.runtime.read();
        let auth_mode = if rt.authenticated {
            if rt.server_managed {
                Some("server")
            } else if rt.connection_id.is_some() {
                Some("paired_node")
            } else {
                Some("human")
            }
        } else {
            None
        };
        let mut obj = json!({
            "version": 1,
            "profileId": pid,
            "profileGeneration": state.profile_generation(),
            "serverIdentity": profile.as_ref().and_then(|p| p.server_identity.clone()),
            "serverName": profile.as_ref().map(|p| p.name.clone()),
            "serverUrl": profile.as_ref().map(|p| p.server_url.clone()),
            "generation": self.generation.load(Ordering::SeqCst),
            "hubUrl": rt.hub_url.clone().or_else(|| saved.as_ref().map(|b| b.hub_url.clone())),
            "hubIdentity": rt.hub_identity.clone().or_else(|| saved.as_ref().and_then(|b| b.hub_identity.clone())),
            "savedHubIdentity": saved.as_ref().and_then(|b| b.hub_identity.clone()),
            "transport": rt.transport.clone().or_else(|| saved.as_ref().and_then(|b| b.transport.clone())),
            "routes": rt.routes,
            "designatedHost": rt.designated_host,
            "availabilityMessage": rt.availability_message,
            "availabilityAction": Value::Null,
            "canForgetBinding": saved.is_some(),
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
        let rt = self.runtime.read();
        json!({
            "available": rt.authenticated,
            "state": rt.connection_state,
            "hubIdentity": rt.hub_identity,
        })
    }

    fn resolve_team_base(&self, state: &DesktopHostState, explicit_url: Option<&str>) -> Result<(String, Option<String>, Option<String>)> {
        if let Some(u) = explicit_url.filter(|s| !s.trim().is_empty()) {
            return Ok((u.trim_end_matches('/').to_string(), None, None));
        }
        let rt = self.runtime.read();
        if let Some(u) = &rt.hub_url {
            return Ok((u.trim_end_matches('/').to_string(), rt.access_token.clone(), rt.connection_id.clone()));
        }
        drop(rt);
        let p = state.active_profile()?;
        if let Some(b) = self.bindings.read().get(&p.id) {
            return Ok((
                b.hub_url.trim_end_matches('/').to_string(),
                b.access_token.clone(),
                b.connection_id.clone(),
            ));
        }
        Ok((
            format!("{}/api/team-hub", p.server_url.trim_end_matches('/')),
            None,
            None,
        ))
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
        let (base_url, access_token, _conn_id) = self.resolve_team_base(state, None)?;
        let url = format!("{base_url}{path}");
        let mut req = self.http.request(method, &url).header("Accept", "application/json");
        if require_auth {
            if let Some(tok) = access_token.filter(|s| !s.is_empty()) {
                req = req.header("Authorization", format!("Bearer {tok}"));
            } else if let Ok(p) = state.active_profile() {
                if !p.access_token.is_empty() {
                    req = req.header("X-AgentsDock-Token", p.access_token);
                }
            }
        }
        for (k, v) in extra_headers {
            req = req.header(*k, v.as_str());
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| anyhow!("Team Hub unreachable: {e}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v.get("message")
                        .or_else(|| v.get("detail"))
                        .or_else(|| v.get("error"))
                        .and_then(|s| s.as_str())
                        .map(String::from)
                })
                .unwrap_or_else(|| format!("Team Hub HTTP {} ({path})", status.as_u16()));
            return Err(anyhow!(msg));
        }
        if text.trim().is_empty() {
            Ok(json!({ "ok": true }))
        } else {
            serde_json::from_str(&text).map_err(|e| anyhow!("Invalid Team Hub JSON: {e}"))
        }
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
        let explicit_url = input
            .get("hubUrl")
            .or_else(|| input.get("url"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        // Discover Team Hub host config from active AgentsServer if no explicit URL provided.
        let mut discovered_url = explicit_url.clone();
        let mut designated_host = false;
        let mut transport = "loopback".to_string();
        if discovered_url.is_none() {
            if let Ok(host_info) = state
                .hub_json(None, Method::GET, "/api/admin/team-hub/host", None, HubAuthMode::NativeAdmin)
                .await
            {
                let enabled = host_info.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false)
                    || host_info.get("available").and_then(|v| v.as_bool()).unwrap_or(false);
                designated_host = host_info
                    .get("designated_host")
                    .or_else(|| host_info.get("designatedHost"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(enabled);
                if let Some(u) = host_info
                    .get("hub_url")
                    .or_else(|| host_info.get("hubUrl"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    discovered_url = Some(u.trim_end_matches('/').to_string());
                } else if enabled {
                    discovered_url = Some(format!("{}/api/team-hub", profile.server_url.trim_end_matches('/')));
                }
            }
        }
        if discovered_url.is_none() {
            if let Some(saved) = self.bindings.read().get(&profile.id) {
                discovered_url = Some(saved.hub_url.clone());
                if let Some(t) = &saved.transport {
                    transport = t.clone();
                }
            }
        }
        let Some(hub_url) = discovered_url else {
            {
                let mut rt = self.runtime.write();
                rt.connection_state = "unavailable".to_string();
                rt.authenticated = false;
                rt.availability_message = Some("Team Hub is not enabled on this server.".to_string());
            }
            return self.status(state);
        };

        // Probe /v1/health
        let health_url = format!("{hub_url}/v1/health");
        let resp = match self.http.get(&health_url).send().await {
            Ok(r) if r.status().is_success() => r.json::<Value>().await.ok(),
            Ok(r) => {
                {
                    let mut rt = self.runtime.write();
                    rt.connection_state = "error".to_string();
                    rt.error = Some(format!("Team Hub health failed ({})", r.status()));
                }
                return self.status(state);
            }
            Err(e) => {
                {
                    let mut rt = self.runtime.write();
                    rt.connection_state = "offline".to_string();
                    rt.error = Some(format!("Team Hub unreachable: {e}"));
                }
                return self.status(state);
            }
        };
        let Some(health) = resp else {
            {
                let mut rt = self.runtime.write();
                rt.connection_state = "error".to_string();
                rt.error = Some("Invalid Team Hub health payload".to_string());
            }
            return self.status(state);
        };

        let hub_identity = health
            .get("hub_id")
            .or_else(|| health.get("hubId"))
            .and_then(|v| v.as_str())
            .map(String::from);
        let bootstrap_required = health
            .get("bootstrap_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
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

        {
            let mut rt = self.runtime.write();
            rt.hub_url = Some(hub_url.clone());
            rt.hub_identity = hub_identity.clone();
            rt.transport = Some(transport.clone());
            rt.designated_host = designated_host;
            rt.bootstrap_required = bootstrap_required;
            rt.capabilities = health.get("capabilities").cloned();
            rt.access_token = saved_token.clone();
            rt.refresh_token = saved_refresh;
            rt.error = None;
            rt.availability_message = None;
            rt.routes = vec![json!({
                "transport": transport,
                "hubUrl": hub_url,
                "hubIdentity": hub_identity,
            })];
        }

        // Validate existing session if we hold an access token.
        if let Some(tok) = saved_token.filter(|s| !s.is_empty()) {
            if let Ok(sess) = self
                .http
                .get(format!("{hub_url}/v1/session"))
                .header("Authorization", format!("Bearer {tok}"))
                .send()
                .await
                .and_then(|r| Ok(r))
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

        let (hub_url, hub_identity, transport, designated_host) = {
            let mut rt = self.runtime.write();
            rt.access_token = access.clone();
            rt.refresh_token = refresh.clone();
            rt.principal = principal;
            rt.session = session;
            rt.teams = teams.clone();
            rt.authenticated = true;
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

        if let Ok(p) = state.active_profile() {
            if !hub_url.is_empty() {
                self.bindings.write().insert(
                    p.id.clone(),
                    PersistedTeamHubBinding {
                        profile_id: p.id,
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
        let arg_str = |idx: usize| args.get(idx).and_then(|v| v.as_str()).unwrap_or("");
        let arg_opt_str = |idx: usize| {
            args.get(idx)
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        };
        let arg_val = |idx: usize| args.get(idx).cloned().unwrap_or(Value::Null);
        let scope_pid = |idx: usize| {
            args.get(idx)
                .and_then(|v| v.get("profileId"))
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
        };

        match channel {
            "team-hub:status" => Ok(self.status(state)),
            "team-hub:dispatch:availability" => Ok(self.dispatch_availability()),
            "team-hub:connect" => {
                let st = self.connect(state, &arg_val(0)).await;
                state.emit("team-hub:status", st.clone());
                Ok(st)
            }
            "team-hub:server-role:configure" => {
                let pid = scope_pid(0);
                let mut input = arg_val(1);
                let role = input.get("role").and_then(|v| v.as_str()).unwrap_or("host").to_string();
                if role == "host" {
                    if let Ok(prof) = state.active_profile() {
                        if let Some(obj) = input.as_object_mut() {
                            obj.entry("hub_url".to_string()).or_insert_with(|| {
                                json!(format!("{}/api/team-hub", prof.server_url.trim_end_matches('/')))
                            });
                            obj.entry("transport".to_string()).or_insert_with(|| json!("loopback"));
                        }
                    }
                }
                let path = if role == "host" {
                    "/api/admin/team-hub/host/enable"
                } else {
                    "/api/admin/team-hub/host/disable"
                };
                let _ = state.hub_json(pid, Method::POST, path, Some(input), HubAuthMode::NativeAdmin).await?;
                let st = self.connect(state, &json!({})).await;
                state.emit("team-hub:status", st.clone());
                Ok(st)
            }
            "team-hub:bootstrap" => {
                let input = arg_val(0);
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

                // If no proof was passed explicitly, mint a bootstrap delegation proof using Bearer-only auth.
                let proof = match input.get("proof").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    Some(p) => p.to_string(),
                    None => {
                        let host_info = state
                            .hub_json(None, Method::GET, "/api/admin/team-hub/host", None, HubAuthMode::NativeAdmin)
                            .await?;
                        let health = state
                            .hub_json(None, Method::GET, "/api/health", None, HubAuthMode::Bearer)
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
                        let expected_hub_id = host_info
                            .get("hub_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let expected_hub_url = host_info
                            .get("hub_url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let expected_transport = host_info
                            .get("transport")
                            .and_then(|v| v.as_str())
                            .unwrap_or("loopback")
                            .to_string();
                        let req_body = json!({
                            "request_id": request_id,
                            "expected_server_identity": expected_server_identity,
                            "expected_server_instance_id": expected_server_instance_id,
                            "expected_hub_id": expected_hub_id,
                            "expected_hub_url": expected_hub_url,
                            "expected_transport": expected_transport,
                            "recipient_email": email,
                            "display_name": display_name,
                            "device_label": device_label,
                        });
                        let resp = state
                            .hub_json(None, Method::POST, "/api/admin/team-hub/bootstrap-proof", Some(req_body), HubAuthMode::Bearer)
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
                let body = json!({
                    "email": email,
                    "display_name": display_name,
                    "device_label": device_label,
                    "team_name": input.get("networkName").or_else(|| input.get("team_name")).and_then(|v| v.as_str()).unwrap_or("Personal Team"),
                });
                let bundle = self
                    .team_request(
                        state,
                        Method::POST,
                        "/v1/bootstrap/redeem",
                        Some(body),
                        &[
                            ("X-Team-Hub-Bootstrap-Proof", proof),
                            ("X-Team-Hub-Bootstrap-Request-Id", request_id),
                        ],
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
                let body = json!({
                    "token": input.get("token").or_else(|| input.get("invitationToken")).and_then(|v| v.as_str()).unwrap_or(""),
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
                let input = arg_val(0);
                let token = input
                    .get("token")
                    .or_else(|| input.get("invitationToken"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.team_request(state, Method::POST, "/v1/invitations/accept", Some(json!({ "token": token })), &[], true)
                    .await
            }
            "team-hub:device-recover" => {
                let input = arg_val(0);
                let proof = input.get("proof").and_then(|v| v.as_str()).unwrap_or("").to_string();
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
                let tid = arg_str(1);
                let team = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}", pct_encode(tid)), None, &[], true)
                    .await?;
                let nodes = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/nodes", pct_encode(tid)), None, &[], true)
                    .await
                    .unwrap_or_else(|_| json!({ "nodes": [] }));
                let channels = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/channels", pct_encode(tid)), None, &[], true)
                    .await
                    .unwrap_or_else(|_| json!({ "channels": [] }));
                Ok(json!({
                    "team": team.get("team").cloned().unwrap_or(team),
                    "nodes": nodes.get("nodes").cloned().unwrap_or_else(|| json!([])),
                    "channels": channels.get("channels").cloned().unwrap_or_else(|| json!([])),
                }))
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
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/members", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:member:update" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let pid = input.get("principalId").and_then(|v| v.as_str()).unwrap_or("");
                let patch = input.get("patch").cloned().unwrap_or_else(|| json!({}));
                self.team_request(
                    state,
                    Method::PATCH,
                    &format!("/v1/teams/{}/members/{}", pct_encode(tid), pct_encode(pid)),
                    Some(patch),
                    &[],
                    true,
                )
                .await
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
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/node-enrollments", pct_encode(tid)), Some(input), &[], true)
                    .await
            }
            "team-hub:channel:create" | "team-hub:direct:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mut body = input.clone();
                if let Some(m) = body.as_object_mut() {
                    if channel == "team-hub:direct:create" {
                        m.insert("kind".to_string(), json!("direct"));
                        m.insert("visibility".to_string(), json!("private"));
                    }
                    m.entry("idempotency_key".to_string())
                        .or_insert_with(|| json!(Uuid::new_v4().to_string()));
                }
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/channels", pct_encode(tid)), Some(body), &[], true)
                    .await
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
                let mut body = input.clone();
                if let Some(m) = body.as_object_mut() {
                    m.entry("body_format".to_string()).or_insert_with(|| json!("markdown"));
                    m.entry("kind".to_string()).or_insert_with(|| json!("post"));
                    m.entry("idempotency_key".to_string())
                        .or_insert_with(|| json!(Uuid::new_v4().to_string()));
                }
                self.team_request(state, Method::POST, &format!("/v1/channels/{}/messages", pct_encode(cid)), Some(body), &[], true)
                    .await
            }

            // ── Team Network ───────────────────────────────────────────────────────────────
            "team-hub:network:capabilities" => {
                let caps = self.runtime.read().capabilities.clone();
                Ok(caps
                    .and_then(|c| c.get("team_network_v1").cloned())
                    .unwrap_or_else(|| json!({ "available": true, "version": 1 })))
            }
            "team-hub:network:messages:capabilities" => {
                let caps = self.runtime.read().capabilities.clone();
                Ok(caps
                    .and_then(|c| c.get("team_messages_v1").cloned())
                    .unwrap_or_else(|| json!({ "available": true, "version": 1 })))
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
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/server-profile", pct_encode(tid)), Some(json!({ "display_name": name })), &[], true)
                    .await
            }
            "team-hub:network:agent:register" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/agents", pct_encode(tid)), Some(input), &[], true)
                    .await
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
                let mut body = input.clone();
                if let Some(m) = body.as_object_mut() {
                    m.entry("title".to_string()).or_insert_with(|| json!(""));
                    m.entry("body_format".to_string()).or_insert_with(|| json!("markdown"));
                    m.entry("idempotency_key".to_string()).or_insert_with(|| json!(Uuid::new_v4().to_string()));
                }
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/bulletin", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:bulletin:delete" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let post_id = input.get("postId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(
                    state,
                    Method::DELETE,
                    &format!("/v1/teams/{}/network/bulletin/{}", pct_encode(tid), pct_encode(post_id)),
                    Some(json!({ "idempotency_key": Uuid::new_v4().to_string() })),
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
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/deletions?after_sequence={after}&limit={limit}", pct_encode(tid)), None, &[], true)
                    .await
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
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/mailbox", pct_encode(tid)), Some(input), &[], true)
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
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/deliveries/{}/receipts", pct_encode(tid), pct_encode(did)), Some(input), &[], true)
                    .await
            }
            "team-hub:network:request:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/requests", pct_encode(tid)), Some(input), &[], true)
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
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/requests/{}/replies", pct_encode(tid), pct_encode(rid)), Some(input), &[], true)
                    .await
            }
            "team-hub:network:messages:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let box_name = q.get("box").and_then(|v| v.as_str()).unwrap_or("inbox");
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                let mut qs = format!("box={}&limit={limit}", pct_encode(box_name));
                for (js_k, api_k) in [
                    ("q", "q"),
                    ("addressKind", "address_kind"),
                    ("addressId", "address_id"),
                    ("fromKind", "from_kind"),
                    ("fromId", "from_id"),
                    ("since", "since"),
                    ("afterArrivalId", "after_arrival_id"),
                ] {
                    if let Some(val) = q.get(js_k).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        qs.push_str(&format!("&{api_k}={}", pct_encode(val)));
                    }
                }
                if let Some(seq) = q.get("afterSequence").and_then(|v| v.as_u64()) {
                    qs.push_str(&format!("&after_sequence={seq}"));
                }
                if q.get("unread").and_then(|v| v.as_bool()).unwrap_or(false) {
                    qs.push_str("&unread=1");
                }
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/messages?{qs}", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:network:message:get" => {
                let tid = arg_str(1);
                let mid = arg_str(2);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/messages/{}", pct_encode(tid), pct_encode(mid)), None, &[], true)
                    .await?;
                Ok(resp.get("message").cloned().unwrap_or(resp))
            }
            "team-hub:network:message:thread" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = q.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let after = q.get("afterSequence").and_then(|v| v.as_u64()).unwrap_or(0);
                let limit = q.get("limit").and_then(|v| v.as_u64()).unwrap_or(50);
                self.team_request(
                    state,
                    Method::GET,
                    &format!("/v1/teams/{}/network/messages/{}/thread?after_sequence={after}&limit={limit}", pct_encode(tid), pct_encode(mid)),
                    None,
                    &[],
                    true,
                )
                .await
            }
            "team-hub:network:message:create" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mut body = input.clone();
                if let Some(m) = body.as_object_mut() {
                    m.entry("idempotency_key".to_string()).or_insert_with(|| json!(Uuid::new_v4().to_string()));
                }
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages", pct_encode(tid)), Some(body), &[], true)
                    .await?;
                Ok(resp.get("message").cloned().unwrap_or(resp))
            }
            "team-hub:network:message:receipt" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/receipts", pct_encode(tid), pct_encode(mid)), Some(input), &[], true)
                    .await
            }
            "team-hub:network:message:mailbox-state" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/mailbox-state", pct_encode(tid), pct_encode(mid)), Some(input), &[], true)
                    .await
            }
            "team-hub:network:message:delete" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(
                    state,
                    Method::DELETE,
                    &format!("/v1/teams/{}/network/messages/{}", pct_encode(tid), pct_encode(mid)),
                    Some(json!({ "idempotency_key": Uuid::new_v4().to_string() })),
                    &[],
                    true,
                )
                .await
            }
            "team-hub:network:message:revise" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/revisions", pct_encode(tid), pct_encode(mid)), Some(input), &[], true)
                    .await?;
                Ok(resp.get("message").cloned().unwrap_or(resp))
            }
            "team-hub:network:message:dismiss" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let mid = input.get("messageId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/messages/{}/dismissals", pct_encode(tid), pct_encode(mid)), Some(input), &[], true)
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
                let bytes = std::fs::read(local_path).unwrap_or_default();
                let sha = hex::encode(Sha256::digest(&bytes));
                let fname = std::path::Path::new(local_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("attachment.bin");
                let body = json!({
                    "file_name": input.get("fileName").and_then(|v| v.as_str()).unwrap_or(fname),
                    "media_type": input.get("mediaType").and_then(|v| v.as_str()).unwrap_or("application/octet-stream"),
                    "byte_size": bytes.len(),
                    "sha256": sha,
                    "idempotency_key": Uuid::new_v4().to_string(),
                });
                self.team_request(state, Method::POST, &format!("/v1/teams/{}/network/attachments", pct_encode(tid)), Some(body), &[], true)
                    .await
            }
            "team-hub:network:attachment:upload" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let aid = input.get("attachmentId").and_then(|v| v.as_str()).unwrap_or("");
                let local_path = input.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let bytes = std::fs::read(local_path)?;
                let (base_url, access_token, _) = self.resolve_team_base(state, None)?;
                let url = format!("{base_url}/v1/teams/{}/network/attachments/{}/content", pct_encode(tid), pct_encode(aid));
                let total = bytes.len();
                let mut req = self.http.put(&url)
                    .header("Content-Type", "application/octet-stream")
                    .header("Content-Range", format!("bytes 0-{}/{}", total.saturating_sub(1), total))
                    .body(bytes);
                if let Some(tok) = access_token.filter(|s| !s.is_empty()) {
                    req = req.header("Authorization", format!("Bearer {tok}"));
                }
                let resp = req.send().await?;
                if !resp.status().is_success() {
                    return Err(anyhow!("Attachment upload failed ({})", resp.status()));
                }
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/attachments/{}", pct_encode(tid), pct_encode(aid)), None, &[], true)
                    .await
            }
            "team-hub:network:attachment:get" => {
                let tid = arg_str(1);
                let aid = arg_str(2);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/attachments/{}", pct_encode(tid), pct_encode(aid)), None, &[], true)
                    .await?;
                Ok(resp.get("attachment").cloned().unwrap_or(resp))
            }
            "team-hub:network:attachment:cache" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let aid = input.get("attachmentId").and_then(|v| v.as_str()).unwrap_or("");
                let (base_url, access_token, _) = self.resolve_team_base(state, None)?;
                let url = format!("{base_url}/v1/teams/{}/network/attachments/{}/content", pct_encode(tid), pct_encode(aid));
                let mut req = self.http.get(&url);
                if let Some(tok) = access_token.filter(|s| !s.is_empty()) {
                    req = req.header("Authorization", format!("Bearer {tok}"));
                }
                let resp = req.send().await?;
                if !resp.status().is_success() {
                    return Err(anyhow!("Attachment download failed ({})", resp.status()));
                }
                let bytes = resp.bytes().await?;
                let cache_dir = self.user_data_dir.join("team-attachments").join(sanitize_key(tid));
                std::fs::create_dir_all(&cache_dir)?;
                let out_path = cache_dir.join(sanitize_key(aid));
                std::fs::write(&out_path, &bytes)?;
                Ok(json!({ "path": out_path.to_string_lossy(), "byteSize": bytes.len() }))
            }
            "team-hub:network:skills:list" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let inc = if q.get("includeArchived").and_then(|v| v.as_bool()).unwrap_or(false) { "1" } else { "0" };
                let mut qs = format!("include_archived={inc}");
                if let Some(slug) = q.get("slug").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    qs.push_str(&format!("&slug={}", pct_encode(slug)));
                }
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills?{qs}", pct_encode(tid)), None, &[], true)
                    .await
            }
            "team-hub:network:skill:get" => {
                let tid = arg_str(1);
                let sid = arg_str(2);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await?;
                Ok(resp.get("skill").cloned().unwrap_or(resp))
            }
            "team-hub:network:skill:versions" => {
                let q = arg_val(1);
                let tid = q.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = q.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                self.team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}/versions", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await
            }
            "team-hub:network:skill:version:get" => {
                let tid = arg_str(1);
                let sid = arg_str(2);
                let ver = args.get(3).and_then(|v| v.as_u64()).unwrap_or(1);
                let resp = self
                    .team_request(state, Method::GET, &format!("/v1/teams/{}/network/skills/{}/versions/{ver}", pct_encode(tid), pct_encode(sid)), None, &[], true)
                    .await?;
                Ok(resp.get("version").cloned().unwrap_or(resp))
            }
            "team-hub:network:skill:pin" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = input.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/skills/{}/pin", pct_encode(tid), pct_encode(sid)), Some(input), &[], true)
                    .await?;
                Ok(resp.get("skill").cloned().unwrap_or(resp))
            }
            "team-hub:network:skill:archive" => {
                let input = arg_val(1);
                let tid = input.get("teamId").and_then(|v| v.as_str()).unwrap_or("");
                let sid = input.get("skillId").and_then(|v| v.as_str()).unwrap_or("");
                let resp = self
                    .team_request(state, Method::POST, &format!("/v1/teams/{}/network/skills/{}/archive", pct_encode(tid), pct_encode(sid)), Some(input), &[], true)
                    .await?;
                Ok(resp.get("skill").cloned().unwrap_or(resp))
            }

            // ── Secure Peers (all 17 Hub Realm 1 admin routes) ─────────────────────────────
            "team-hub:secure-peer:status" => {
                state.hub_json(scope_pid(0), Method::GET, "/api/admin/secure-peers/v1/status", None, HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:host" => {
                state.hub_json(scope_pid(0), Method::PUT, "/api/admin/secure-peers/v1/host", Some(arg_val(1)), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:list" => {
                let pid = scope_pid(0);
                let q = arg_opt_str(1).map(|t| format!("?team_id={}", pct_encode(t))).unwrap_or_default();
                state.hub_json(pid, Method::GET, &format!("/api/admin/secure-peers/v1/peers{q}"), None, HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:request" => {
                state.hub_json(scope_pid(0), Method::POST, "/api/admin/secure-peers/v1/pairings", Some(arg_val(1)), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:refresh" => {
                let pairing_id = arg_str(1);
                state.hub_json(scope_pid(0), Method::GET, &format!("/api/admin/secure-peers/v1/pairings/{}", pct_encode(pairing_id)), None, HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:completion-wait" => {
                let pid = scope_pid(0);
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                let request_id = input.get("requestId").and_then(|v| v.as_str()).unwrap_or(pairing_id).to_string();
                let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                self.wait_cancels.write().insert(request_id.clone(), Arc::clone(&cancel));
                let mut last = Value::Null;
                for _ in 0..30 {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let resp = state
                        .hub_json(
                            pid,
                            Method::GET,
                            &format!("/api/admin/secure-peers/v1/pairings/{}/completion", pct_encode(pairing_id)),
                            None,
                            HubAuthMode::NativeAdmin,
                        )
                        .await?;
                    let done = resp.get("completed").and_then(|v| v.as_bool()).unwrap_or(false)
                        || resp.get("state").and_then(|v| v.as_str()).is_some_and(|s| s != "pending");
                    last = resp;
                    if done {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
                self.wait_cancels.write().remove(&request_id);
                Ok(last)
            }
            "team-hub:secure-peer:completion-stop" => {
                let req_id = arg_str(1);
                if let Some(flag) = self.wait_cancels.write().remove(req_id) {
                    flag.store(true, Ordering::Relaxed);
                }
                Ok(json!(true))
            }
            "team-hub:secure-peer:cancel" => {
                let pairing_id = arg_str(1);
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/pairings/{}/cancel", pct_encode(pairing_id)), Some(json!({})), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:activate" => {
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/pairings/{}/activate", pct_encode(pairing_id)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:approve" => {
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/pairings/{}/approve", pct_encode(pairing_id)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:reject" => {
                let input = arg_val(1);
                let pairing_id = input.get("pairingId").or_else(|| input.get("pairing_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/pairings/{}/reject", pct_encode(pairing_id)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:connection:deactivate" => {
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/connections/{}/deactivate", pct_encode(cid)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:connection:endpoint" => {
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::PUT, &format!("/api/admin/secure-peers/v1/connections/{}/endpoint", pct_encode(cid)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:connection:forget" => {
                let input = arg_val(1);
                let cid = input.get("connectionId").or_else(|| input.get("connection_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/connections/{}/forget", pct_encode(cid)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:revoke" => {
                let pid = scope_pid(0);
                let input = arg_val(2);
                let peer_id = input.get("peerId").or_else(|| input.get("peer_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(pid, Method::POST, &format!("/api/admin/secure-peers/v1/peers/{}/revoke", pct_encode(peer_id)), Some(input), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:route:publish" => {
                state.hub_json(scope_pid(0), Method::POST, "/api/admin/secure-peers/v1/routes", Some(arg_val(1)), HubAuthMode::NativeAdmin).await
            }
            "team-hub:secure-peer:route:revoke" => {
                let input = arg_val(1);
                let rid = input.get("routeId").or_else(|| input.get("route_id")).and_then(|v| v.as_str()).unwrap_or("");
                state.hub_json(scope_pid(0), Method::POST, &format!("/api/admin/secure-peers/v1/routes/{}/revoke", pct_encode(rid)), Some(input), HubAuthMode::NativeAdmin).await
            }

            _ => Err(anyhow!("Unsupported Team Hub channel: {channel}")),
        }
    }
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
