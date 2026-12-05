use crate::pty::PtySession;
use agentsdock_core::storage::LocalStore;
use agentsdock_core::timeline::compact_event_for_bandwidth;
use agentsdock_proto::{
    Backend, Event, GroupChat, Health, Job, PinnedItem, QueuedTurn, Session, Surface,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, oneshot};
use uuid::Uuid;

const PROFILE_LOCAL: &str = "server";

pub struct ServerStore {
    local: LocalStore,
    server_identity: String,
    server_instance_id: String,
    server_name: String,
    auth_token: String,
    quic_port: AtomicU16,
    quic_cert_fingerprint: RwLock<Option<String>>,
    global_lsn: AtomicU64,
    idempotent_requests: Mutex<HashSet<String>>,
    /// Serializes read-modify-write seq allocation in `append_event`.
    append_lock: Mutex<()>,
    /// Bounded tombstone ring of `(lsn, session_id)` for ADK2 QUIC `session_deletes` propagation.
    deleted_sessions: Mutex<Vec<(u64, String)>>,
    /// Live subprocess cancellation channels keyed by session_id -> (run_id, cancel_tx).
    active_runs: Mutex<HashMap<String, (String, oneshot::Sender<()>)>>,
    /// Active port tunnel counters enforcing global (64) & per-session (16) caps.
    active_tunnels_total: AtomicUsize,
    active_tunnels_per_session: Mutex<HashMap<String, usize>>,
    /// Persistent multi-attach PTY sessions keyed by session_id or standalone `term_<id>`.
    ptys: Mutex<HashMap<String, Arc<PtySession>>>,
    /// LSN-keyed zero-copy `Arc` read cache of full & summary sessions plus pre-serialized
    /// HTTP summary `Bytes` + ETag + per-session JSON bytes so `/api/sessions?summary=true`
    /// and ADK2 QUIC sync serve 325..1,000 sessions with zero per-request cloning or JSON work.
    sessions_cache: RwLock<Option<Arc<SessionsCacheEntry>>>,
    /// Per-session bounded broadcast channel: slow consumers lag & catch up from SQLite
    /// instead of blocking other viewers or disabling transport backpressure!
    event_hub: Mutex<HashMap<String, broadcast::Sender<Event>>>,
    summary_tx: broadcast::Sender<Session>,
}

impl ServerStore {
    pub fn open(db_path: &str, server_name: String, auth_token: String) -> Result<Self> {
        let local = LocalStore::open(db_path)?;
        let server_identity = local
            .get_pref("server", "identity")?
            .unwrap_or_else(|| {
                let id = format!("srv_{}", &Uuid::new_v4().simple().to_string()[..16]);
                let _ = local.set_pref("server", "identity", &id);
                id
            });
        let stored_lsn = local
            .get_pref("server", "global_lsn")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);
        let (summary_tx, _) = broadcast::channel(256);

        // Clear any stale `running: true` left behind by a previous process crash/restart.
        if let Ok(existing) = local.list_sessions(PROFILE_LOCAL) {
            for mut s in existing {
                if s.running {
                    s.running = false;
                    let _ = local.upsert_session(PROFILE_LOCAL, &s);
                }
            }
        }

        Ok(Self {
            local,
            server_identity,
            server_instance_id: format!("boot_{}", &Uuid::new_v4().simple().to_string()[..12]),
            server_name,
            auth_token,
            quic_port: AtomicU16::new(0),
            quic_cert_fingerprint: RwLock::new(None),
            global_lsn: AtomicU64::new(stored_lsn),
            idempotent_requests: Mutex::new(HashSet::new()),
            append_lock: Mutex::new(()),
            deleted_sessions: Mutex::new(Vec::new()),
            active_runs: Mutex::new(HashMap::new()),
            active_tunnels_total: AtomicUsize::new(0),
            active_tunnels_per_session: Mutex::new(HashMap::new()),
            ptys: Mutex::new(HashMap::new()),
            sessions_cache: RwLock::new(None),
            event_hub: Mutex::new(HashMap::new()),
            summary_tx,
        })
    }

    pub fn set_quic_port(&self, port: u16) {
        self.quic_port.store(port, Ordering::Release);
    }

    pub fn set_quic_cert_fingerprint(&self, fp: String) {
        *self.quic_cert_fingerprint.write() = Some(fp);
    }

    pub fn has_auth_token(&self) -> bool {
        !self.auth_token.is_empty()
    }

    pub fn acquire_port_tunnel_slot(&self, session_id: &str) -> Result<(), &'static str> {
        let mut per_sess = self.active_tunnels_per_session.lock();
        let total = self.active_tunnels_total.load(Ordering::Acquire);
        if total >= 64 {
            return Err("global port tunnel limit (64) reached");
        }
        let count = per_sess.entry(session_id.to_string()).or_insert(0);
        if *count >= 16 {
            return Err("per-session port tunnel limit (16) reached");
        }
        *count += 1;
        self.active_tunnels_total.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn release_port_tunnel_slot(&self, session_id: &str) {
        let mut per_sess = self.active_tunnels_per_session.lock();
        if let Some(c) = per_sess.get_mut(session_id) {
            if *c > 1 {
                *c -= 1;
            } else {
                per_sess.remove(session_id);
            }
        }
        let _ = self
            .active_tunnels_total
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| Some(v.saturating_sub(1)));
    }

    pub fn deleted_sessions_since_lsn(&self, after_lsn: u64) -> Vec<String> {
        if after_lsn == 0 {
            return Vec::new();
        }
        self.deleted_sessions
            .lock()
            .iter()
            .filter(|(lsn, _)| *lsn > after_lsn)
            .map(|(_, id)| id.clone())
            .collect()
    }

    pub fn server_identity(&self) -> &str {
        &self.server_identity
    }

    pub fn authorize_token(&self, token: Option<&str>) -> bool {
        if self.auth_token.is_empty() {
            return true;
        }
        token.map(|t| t == self.auth_token).unwrap_or(false)
    }

    pub fn global_lsn(&self) -> u64 {
        self.global_lsn.load(Ordering::Acquire)
    }

    fn bump_lsn(&self) -> u64 {
        let next = self.global_lsn.fetch_add(1, Ordering::AcqRel) + 1;
        *self.sessions_cache.write() = None;
        let _ = self
            .local
            .set_pref("server", "global_lsn", &next.to_string());
        next
    }

    pub fn session_count(&self) -> Result<usize> {
        Ok(self.local.list_sessions(PROFILE_LOCAL)?.len())
    }

    pub fn import_legacy_state_dir(&self, state_dir: &Path) -> Result<(usize, usize)> {
        let res = self.local.import_legacy_state_dir(PROFILE_LOCAL, state_dir)?;
        self.bump_lsn();
        Ok(res)
    }

    pub fn health(&self) -> Result<Health> {
        // O(1) in-memory read of live active runs — zero SQLite scan on every health poll!
        let active: Vec<String> = self.active_runs.lock().keys().cloned().collect();
        let qport = self.quic_port.load(Ordering::Acquire);
        let qfp = self.quic_cert_fingerprint.read().clone();
        let mut caps = BTreeMap::new();
        caps.insert(
            "adk2_quic_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "quic_port": qport,
                "cert_fingerprint_sha256": qfp
            }),
        );
        caps.insert("stateful_zstd_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("skeleton_events_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("vt100_screen_diff_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("session_prefetch_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "session_summary_events_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "protocol": "agentsdock-session-summaries-v1",
                "stream_path": "/api/session-summaries/events"
            }),
        );
        caps.insert(
            "websocket_auth_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "version": 1,
                "event_protocol": "agentsdock-events-v1",
                "terminal_protocol": "agentsdock-terminal-v1"
            }),
        );
        caps.insert(
            "folder_order_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "path": "/api/folders/order",
                "stream_protocol": "agentsdock-session-summaries-v2"
            }),
        );
        caps.insert(
            "group_chats_v1".into(),
            serde_json::json!({
                "available": true,
                "version": 1,
                "dispatch_protocol": 1,
                "stream_protocol": "agentsdock-session-summaries-v3"
            }),
        );
        caps.insert("pinned_items".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("scheduled_jobs".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("session_rewind_v1".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert("workspace_files".into(), serde_json::json!({ "available": true, "version": 1 }));
        caps.insert(
            "port_forwarding_v1".into(),
            serde_json::json!({
                "available": true,
                "required": false,
                "version": 1,
                "websocket_path_template": "/api/sessions/{session_id}/ports/{remote_port}/tunnel/ws",
                "websocket_protocol": "agentsdock-port-tunnel-v1",
                "transport": "websocket",
                "destination_host": "127.0.0.1",
                "minimum_port": 1,
                "ssh_port": 22,
                "maximum_port": 65535,
                "max_active_connections": 64,
                "max_active_connections_per_session": 16,
                "max_client_frame_bytes": 1048576
            }),
        );
        caps.insert("browser_tunnel_hosts_v1".into(), serde_json::json!({ "available": true }));
        caps.insert("tmux".into(), serde_json::json!({ "available": true }));
        caps.insert("gemini_backend".into(), serde_json::json!({ "available": true, "version": 1, "native_resume": true, "goals": true }));
        caps.insert("cursor_backend".into(), serde_json::json!({ "available": true, "version": 2 }));
        caps.insert("opencode_backend".into(), serde_json::json!({ "available": true, "version": 1 }));

        Ok(Health {
            ok: true,
            server_identity: Some(self.server_identity.clone()),
            server_name: Some(self.server_name.clone()),
            server_instance_id: Some(self.server_instance_id.clone()),
            server_version: Some("2.0.0-rust-alpha.1".into()),
            api_contract_version: 28,
            global_lsn: self.global_lsn(),
            quic_port: if qport > 0 { Some(qport) } else { None },
            active,
            queued: BTreeMap::new(),
            surfaces_revision: 1,
            folder_order_revision: 1,
            group_chats_revision: 1,
            default_cwd: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string()),
            auth_required: !self.auth_token.is_empty(),
            websocket_runtime: true,
            capabilities: caps,
        })
    }

    pub fn create_session(
        &self,
        id: Option<String>,
        title: String,
        backend: Backend,
        folder: Option<String>,
        cwd: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Session> {
        let lsn = self.global_lsn.load(Ordering::Acquire) + 1;
        let now = Utc::now().to_rfc3339();
        let sid = id.unwrap_or_else(|| format!("sess_{}", &Uuid::new_v4().simple().to_string()[..16]));
        let sess = Session {
            id: sid,
            title: if title.trim().is_empty() {
                "New chat".into()
            } else {
                title
            },
            folder: Some(folder.unwrap_or_else(|| "General".into())),
            cwd,
            backend,
            model,
            effort,
            created_at: Some(now.clone()),
            updated_at: Some(now),
            global_lsn: lsn,
            ..Default::default()
        };
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.bump_lsn();
        let _ = self.summary_tx.send(sess.clone());
        Ok(sess)
    }

    fn ensure_sessions_cache(&self) -> Result<Arc<SessionsCacheEntry>> {
        let cur_lsn = self.global_lsn();
        if let Some(ref entry) = *self.sessions_cache.read() {
            if entry.lsn == cur_lsn {
                return Ok(Arc::clone(entry));
            }
        }
        let active_live: HashSet<String> = self.active_runs.lock().keys().cloned().collect();
        let mut full = self.local.list_sessions(PROFILE_LOCAL)?;
        for s in &mut full {
            if active_live.contains(&s.id) {
                s.running = true;
            }
        }
        let summary: Vec<Session> = full.iter().map(project_session_summary).collect();
        let summary_vec = serde_json::to_vec(&serde_json::json!({ "sessions": &summary }))?;
        let summary_http_etag = format!(
            "W/\"{}\"",
            hex::encode(&Sha256::digest(&summary_vec)[..16])
        );
        let summary_http_json = axum::body::Bytes::from(summary_vec);
        let summary_per_item_json: Vec<(u64, Vec<u8>)> = summary
            .iter()
            .filter_map(|s| serde_json::to_vec(s).ok().map(|b| (s.global_lsn, b)))
            .collect();
        let entry = Arc::new(SessionsCacheEntry {
            lsn: cur_lsn,
            full,
            summary,
            summary_http_json,
            summary_http_etag,
            summary_per_item_json,
        });
        *self.sessions_cache.write() = Some(Arc::clone(&entry));
        Ok(entry)
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        Ok(self.ensure_sessions_cache()?.full.clone())
    }

    pub fn list_sessions_summary(&self) -> Result<Vec<Session>> {
        Ok(self.ensure_sessions_cache()?.summary.clone())
    }

    pub fn list_sessions_summary_http_cached(&self) -> Result<(axum::body::Bytes, String)> {
        let e = self.ensure_sessions_cache()?;
        Ok((e.summary_http_json.clone(), e.summary_http_etag.clone()))
    }

    pub fn list_sessions_summary_json_since_lsn(&self, after_lsn: u64) -> Result<Vec<Vec<u8>>> {
        let e = self.ensure_sessions_cache()?;
        Ok(e.summary_per_item_json
            .iter()
            .filter(|(lsn, _)| after_lsn == 0 || *lsn > after_lsn)
            .map(|(_, bytes)| bytes.clone())
            .collect())
    }

    pub fn list_sessions_since_lsn(&self, after_lsn: u64) -> Result<Vec<Session>> {
        Ok(self
            .ensure_sessions_cache()?
            .summary
            .iter()
            .filter(|s| after_lsn == 0 || s.global_lsn > after_lsn)
            .cloned()
            .collect())
    }

    pub fn load_events_page_raw_json(
        &self,
        session_id: &str,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<String>> {
        self.local
            .load_events_page_raw_json(PROFILE_LOCAL, session_id, before, limit)
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<Session>> {
        let mut sess = self.local.get_session(PROFILE_LOCAL, session_id)?;
        if let Some(ref mut s) = sess {
            if self.active_runs.lock().contains_key(&s.id) {
                s.running = true;
            }
        }
        Ok(sess)
    }

    pub fn patch_session(&self, session_id: &str, patch: &serde_json::Value) -> Result<Session> {
        let mut sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        if let Some(t) = patch.get("title").and_then(|v| v.as_str()) {
            sess.title = t.to_string();
        }
        if let Some(f) = patch.get("folder").and_then(|v| v.as_str()) {
            sess.folder = Some(f.to_string());
        }
        if let Some(c) = patch.get("cwd").and_then(|v| v.as_str()) {
            sess.cwd = if c.trim().is_empty() { None } else { Some(c.to_string()) };
        }
        if let Some(p) = patch.get("pinned").and_then(|v| v.as_bool()) {
            sess.pinned = p;
            sess.pinned_at = if p { Some(Utc::now().to_rfc3339()) } else { None };
        }
        if let Some(a) = patch.get("archived").and_then(|v| v.as_bool()) {
            sess.archived = a;
            sess.archived_at = if a { Some(Utc::now().to_rfc3339()) } else { None };
        }
        if let Some(m) = patch.get("model").and_then(|v| v.as_str()) {
            sess.model = Some(m.to_string());
        }
        if let Some(e) = patch.get("effort").and_then(|v| v.as_str()) {
            sess.effort = Some(e.to_string());
        }
        if let Some(pm) = patch.get("permission_mode").and_then(|v| v.as_str()) {
            sess.permission_mode = Some(pm.to_string());
        }
        for key in [
            "claude_permission_mode",
            "cursor_permission_mode",
            "gemini_permission_mode",
            "opencode_permission_mode",
            "codex_sandbox_mode",
            "codex_approval_policy",
        ] {
            if let Some(val) = patch.get(key) {
                if val.is_null() {
                    sess.extra.remove(key);
                } else {
                    sess.extra.insert(key.into(), val.clone());
                    if key != "codex_approval_policy" {
                        if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            sess.permission_mode = Some(s.to_string());
                        }
                    }
                }
            }
        }
        if let Some(sp) = patch.get("system_prompt").and_then(|v| v.as_str()) {
            sess.system_prompt = if sp.is_empty() { None } else { Some(sp.to_string()) };
        }
        if let Some(b_val) = patch.get("backend") {
            if !sess.backend_locked {
                if let Ok(b) = serde_json::from_value::<Backend>(b_val.clone()) {
                    sess.backend = b;
                }
            }
        }
        if let Some(u) = patch.get("manual_unread").and_then(|v| v.as_bool()) {
            sess.manual_unread = u;
        }
        if let Some(h) = patch.get("handover_and_archive").and_then(|v| v.as_bool()) {
            sess.handover_and_archive = h;
        }
        if let Some(lr) = patch.get("last_read_agent_event_seq").and_then(|v| v.as_i64()) {
            sess.last_read_agent_event_seq = sess.last_read_agent_event_seq.max(lr);
        }
        if let Some(g_val) = patch.get("goal") {
            if g_val.is_null() {
                sess.goal = None;
            } else if let Ok(goal) = serde_json::from_value(g_val.clone()) {
                sess.goal = Some(goal);
            }
        }
        sess.global_lsn = self.global_lsn.load(Ordering::Acquire) + 1;
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.bump_lsn();
        let _ = self.summary_tx.send(sess.clone());
        Ok(sess)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        self.local.delete_session(PROFILE_LOCAL, session_id)?;
        let lsn = self.bump_lsn();
        let mut tombstones = self.deleted_sessions.lock();
        tombstones.push((lsn, session_id.to_string()));
        if tombstones.len() > 2048 {
            let excess = tombstones.len() - 2048;
            tombstones.drain(..excess);
        }
        Ok(())
    }

    /// Appends an event, stores any large tool output in the content-addressed Zstd blob store,
    /// updates session cursors, and broadcasts to subscribed clients with bounded queues.
    pub fn append_event(
        &self,
        session_id: &str,
        mut ev: Event,
        skeleton_threshold: usize,
    ) -> Result<Event> {
        let _guard = self.append_lock.lock();
        let mut sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        let next_seq = sess.latest_event_seq + 1;
        ev.seq = next_seq;
        ev.session_id = session_id.to_string();
        if ev.id.is_empty() {
            ev.id = format!("evt_{}", Uuid::new_v4().simple());
        }
        if ev.ts.is_empty() {
            ev.ts = Utc::now().to_rfc3339();
        }
        if let Some((_sha, raw_bytes)) = compact_event_for_bandwidth(&mut ev, skeleton_threshold) {
            self.local.put_blob(&raw_bytes, Some("text/plain"))?;
        }
        self.local.upsert_events(PROFILE_LOCAL, &[ev.clone()])?;

        sess.latest_event_seq = next_seq;
        sess.latest_event_at = Some(ev.ts.clone());
        sess.latest_event_type = Some(ev.event_type.clone());
        if matches!(
            ev.event_type.as_str(),
            "assistant_message" | "result" | "turn_finished"
        ) {
            sess.latest_agent_event_seq = next_seq;
        }
        if ev.event_type == "turn_started" {
            sess.running = true;
            sess.backend_locked = true;
        } else if matches!(
            ev.event_type.as_str(),
            "turn_finished" | "turn_stopped" | "turn_interrupted"
        ) {
            sess.running = false;
        }
        sess.global_lsn = self.global_lsn.load(Ordering::Acquire) + 1;
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        self.bump_lsn();

        let tx = self.session_channel(session_id);
        let _ = tx.send(ev.clone());
        let _ = self.summary_tx.send(sess);
        Ok(ev)
    }

    pub fn register_active_run(&self, session_id: &str, run_id: &str, cancel_tx: oneshot::Sender<()>) {
        if let Some((_old_run, old_tx)) = self
            .active_runs
            .lock()
            .insert(session_id.to_string(), (run_id.to_string(), cancel_tx))
        {
            let _ = old_tx.send(());
        }
        let _ = self.set_session_running(session_id, true);
    }

    pub fn finish_active_run(&self, session_id: &str, run_id: &str) {
        let mut runs = self.active_runs.lock();
        let matches = runs
            .get(session_id)
            .map(|(rid, _)| rid == run_id)
            .unwrap_or(false);
        if matches {
            runs.remove(session_id);
        }
        drop(runs);
        if matches {
            let _ = self.set_session_running(session_id, false);
        }
    }

    pub fn stop_active_run(&self, session_id: &str) -> bool {
        let stopped = if let Some((_rid, tx)) = self.active_runs.lock().remove(session_id) {
            let _ = tx.send(());
            true
        } else {
            false
        };
        let _ = self.set_session_running(session_id, false);
        stopped
    }

    fn set_session_running(&self, session_id: &str, running: bool) -> Result<()> {
        let _guard = self.append_lock.lock();
        if let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? {
            if sess.running != running {
                sess.running = running;
                sess.global_lsn = self.global_lsn.load(Ordering::Acquire) + 1;
                sess.updated_at = Some(Utc::now().to_rfc3339());
                self.local.upsert_session(PROFILE_LOCAL, &sess)?;
                self.bump_lsn();
                let _ = self.summary_tx.send(sess);
            }
        }
        Ok(())
    }

    pub fn record_provider_session_id(
        &self,
        session_id: &str,
        backend: Backend,
        provider_id: &str,
    ) -> Result<()> {
        if provider_id.trim().is_empty() {
            return Ok(());
        }
        let _guard = self.append_lock.lock();
        if let Some(mut sess) = self.local.get_session(PROFILE_LOCAL, session_id)? {
            let extra_key = match backend {
                Backend::Claude => "claude_session_id",
                Backend::Codex => "codex_thread_id",
                Backend::Cursor => "cursor_session_id",
                Backend::Gemini => "gemini_session_id",
                Backend::OpenCode => "opencode_session_id",
            };
            sess.provider_session_id = Some(provider_id.to_string());
            sess.extra
                .insert(extra_key.into(), serde_json::json!(provider_id));
            sess.extra
                .insert("session_id".into(), serde_json::json!(provider_id));
            sess.global_lsn = self.global_lsn.load(Ordering::Acquire) + 1;
            self.local.upsert_session(PROFILE_LOCAL, &sess)?;
            self.bump_lsn();
            let _ = self.summary_tx.send(sess);
        }
        Ok(())
    }

    pub fn list_remote_servers(&self) -> Vec<serde_json::Value> {
        self.local
            .get_pref("server", "remote_servers")
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
            .unwrap_or_default()
    }

    pub fn upsert_remote_server(&self, mut server: serde_json::Value) -> Result<Vec<serde_json::Value>> {
        let mut servers = self.list_remote_servers();
        let id = server
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("rem_{}", &Uuid::new_v4().simple().to_string()[..10]));
        if let Some(obj) = server.as_object_mut() {
            obj.insert("id".into(), serde_json::json!(id));
        }
        servers.retain(|item| item.get("id").and_then(|v| v.as_str()) != Some(id.as_str()));
        servers.push(server);
        self.local
            .set_pref("server", "remote_servers", &serde_json::to_string(&servers)?)?;
        Ok(servers)
    }

    pub fn delete_remote_server(&self, remote_id: &str) -> Result<Vec<serde_json::Value>> {
        let mut servers = self.list_remote_servers();
        servers.retain(|item| item.get("id").and_then(|v| v.as_str()) != Some(remote_id));
        self.local
            .set_pref("server", "remote_servers", &serde_json::to_string(&servers)?)?;
        Ok(servers)
    }

    /// Idempotent turn admission spawning the real provider CLI subprocess asynchronously.
    pub fn admit_turn(
        self: &Arc<Self>,
        session_id: &str,
        prompt: String,
        client_request_id: Option<&str>,
    ) -> Result<(String, bool)> {
        if let Some(req_id) = client_request_id {
            if !req_id.is_empty() {
                let mut seen = self.idempotent_requests.lock();
                if !seen.insert(format!("{}:{}", session_id, req_id)) {
                    return Ok((req_id.to_string(), true)); // Already admitted -> idempotent no-op!
                }
            }
        }
        let run_id = format!("run_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let sess = self
            .local
            .get_session(PROFILE_LOCAL, session_id)?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;

        self.append_event(
            session_id,
            Event {
                event_type: "turn_started".into(),
                run_id: Some(run_id.clone()),
                backend: Some(sess.backend),
                prompt: Some(prompt.clone()),
                ..Default::default()
            },
            4096,
        )?;

        crate::providers::spawn_provider_turn(self.clone(), sess, run_id.clone(), prompt);

        Ok((run_id, false))
    }

    pub fn load_events_page(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        if after > 0 {
            self.local
                .load_events_after(PROFILE_LOCAL, session_id, after, limit)
        } else {
            self.local
                .load_events_page(PROFILE_LOCAL, session_id, before, limit)
        }
    }

    pub fn count_events_window(
        &self,
        session_id: &str,
        after: i64,
        before: Option<i64>,
    ) -> Result<usize> {
        self.local
            .count_events_window(PROFILE_LOCAL, session_id, after, before)
    }

    pub fn max_event_seq(&self, session_id: &str) -> Result<i64> {
        self.local.max_local_event_seq(PROFILE_LOCAL, session_id)
    }

    pub fn rewind_session(&self, session_id: &str, through_seq: i64) -> Result<usize> {
        let deleted = self.local.apply_rewind(PROFILE_LOCAL, session_id, through_seq)?;
        self.bump_lsn();
        Ok(deleted)
    }

    pub fn fork_session(
        &self,
        source_id: &str,
        through_seq: Option<i64>,
        title: Option<String>,
    ) -> Result<Session> {
        let src = self
            .local
            .get_session(PROFILE_LOCAL, source_id)?
            .ok_or_else(|| anyhow!("session not found"))?;
        let mut events = self.local.load_events_page(PROFILE_LOCAL, source_id, None, 5000)?;
        if let Some(cap) = through_seq {
            events.retain(|e| e.seq <= cap);
        }
        let mut forked = self.create_session(
            None,
            title.unwrap_or_else(|| format!("{} (Fork)", src.title)),
            src.backend,
            src.folder,
            src.cwd,
            src.model,
            src.effort,
        )?;
        let mut max_seq = 0i64;
        for ev in &mut events {
            ev.session_id = forked.id.clone();
            max_seq = max_seq.max(ev.seq);
        }
        self.local.upsert_events(PROFILE_LOCAL, &events)?;
        if max_seq > 0 {
            forked.latest_event_seq = max_seq;
            forked.latest_agent_event_seq = max_seq;
            forked.global_lsn = self.global_lsn.load(Ordering::Acquire) + 1;
            self.local.upsert_session(PROFILE_LOCAL, &forked)?;
            self.bump_lsn();
        }
        Ok(forked)
    }

    pub fn put_blob(&self, data: &[u8], mime: Option<&str>) -> Result<String> {
        self.local.put_blob(data, mime)
    }

    pub fn get_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        self.local.get_blob(sha256)
    }

    pub fn search_fts(&self, query: &str, session_id: Option<&str>, limit: usize) -> Result<Vec<agentsdock_core::SearchHit>> {
        self.local.search_fts(PROFILE_LOCAL, query, session_id, limit)
    }

    pub fn list_jobs(&self) -> Result<Vec<Job>> {
        self.local.list_jobs(PROFILE_LOCAL)
    }

    pub fn upsert_job(&self, job: &Job) -> Result<()> {
        self.local.upsert_job(PROFILE_LOCAL, job)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn list_surfaces(&self) -> Result<Vec<Surface>> {
        self.local.list_surfaces(PROFILE_LOCAL)
    }

    pub fn get_folder_order(&self) -> Result<Vec<String>> {
        Ok(self
            .local
            .get_pref(PROFILE_LOCAL, "folder_order")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default())
    }

    pub fn set_folder_order(&self, order: &[String]) -> Result<()> {
        self.local
            .set_pref(PROFILE_LOCAL, "folder_order", &serde_json::to_string(order)?)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn list_files(&self, session_id: &str) -> Result<Vec<agentsdock_proto::AgentFile>> {
        self.local.list_files(PROFILE_LOCAL, session_id)
    }

    pub fn upsert_pin(&self, pin: &PinnedItem) -> Result<()> {
        self.local.upsert_pin(PROFILE_LOCAL, pin)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn delete_pin(&self, session_id: &str, pin_id: &str) -> Result<()> {
        self.local.delete_pin(PROFILE_LOCAL, session_id, pin_id)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn upsert_surface(&self, s: &Surface) -> Result<()> {
        self.local.upsert_surface(PROFILE_LOCAL, s)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn delete_surface(&self, surface_id: &str) -> Result<()> {
        self.close_pty(surface_id);
        self.local.delete_surface(PROFILE_LOCAL, surface_id)?;
        self.bump_lsn();
        Ok(())
    }

    pub fn get_or_spawn_pty(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        cwd: Option<&str>,
    ) -> Result<Arc<PtySession>> {
        let mut map = self.ptys.lock();
        if let Some(existing) = map.get(terminal_id) {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
        }
        let spawned = PtySession::spawn(terminal_id, cols, rows, cwd)?;
        map.insert(terminal_id.to_string(), spawned.clone());
        Ok(spawned)
    }

    pub fn get_pty(&self, terminal_id: &str) -> Option<Arc<PtySession>> {
        self.ptys.lock().get(terminal_id).cloned()
    }

    pub fn close_pty(&self, terminal_id: &str) {
        if let Some(pty) = self.ptys.lock().remove(terminal_id) {
            pty.kill();
        }
    }

    pub fn list_group_chats(&self) -> Result<Vec<GroupChat>> {
        self.local.list_group_chats(PROFILE_LOCAL)
    }

    pub fn list_pins(&self, session_id: &str) -> Result<Vec<PinnedItem>> {
        self.local.list_pins(PROFILE_LOCAL, session_id)
    }

    pub fn list_queued(&self, session_id: &str) -> Result<Vec<QueuedTurn>> {
        self.local.list_queued_turns(PROFILE_LOCAL, session_id)
    }

    pub fn subscribe_session(&self, session_id: &str) -> broadcast::Receiver<Event> {
        self.session_channel(session_id).subscribe()
    }

    pub fn subscribe_summaries(&self) -> broadcast::Receiver<Session> {
        self.summary_tx.subscribe()
    }

    fn session_channel(&self, session_id: &str) -> broadcast::Sender<Event> {
        let mut map = self.event_hub.lock();
        map.entry(session_id.to_string())
            .or_insert_with(|| broadcast::channel(512).0)
            .clone()
    }
}

struct SessionsCacheEntry {
    lsn: u64,
    full: Vec<Session>,
    summary: Vec<Session>,
    summary_http_json: axum::body::Bytes,
    summary_http_etag: String,
    summary_per_item_json: Vec<(u64, Vec<u8>)>,
}

/// Strip heavy internal checkpoints, subagent logs, and token-usage snapshots when serving
/// `/api/sessions?summary=true` and ADK2 QUIC summary deltas, matching Python
/// `public_session(..., summary=True)` while preserving every UI-visible field.
pub fn project_session_summary(s: &Session) -> Session {
    let mut out = s.clone();
    out.system_prompt = None;
    out.extra.retain(|k, _| {
        !k.starts_with('_')
            && !k.ends_with("_snapshot")
            && !k.ends_with("_audit")
            && !k.starts_with("provider_team_mail")
            && !k.starts_with("provider_cross_chat")
            && !k.starts_with("cross_chat_")
            && k != "agent_handoff_routes"
            && k != "codex_token_usage"
            && k != "codex_thread_lineage"
            && k != "codex_instruction_hash"
            && k != "codex_thread_status"
            && k != "claude_background_reconciliation"
            && k != "codex_subagents"
            && k != "memory_seed"
    });
    out
}
