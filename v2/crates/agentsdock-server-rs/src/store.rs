use agentsdock_core::storage::LocalStore;
use agentsdock_core::timeline::compact_event_for_bandwidth;
use agentsdock_proto::{
    Backend, Event, GroupChat, Health, Job, PinnedItem, QueuedTurn, Session, Surface,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use tokio::sync::broadcast;
use uuid::Uuid;

const PROFILE_LOCAL: &str = "server";

pub struct ServerStore {
    local: LocalStore,
    server_identity: String,
    server_instance_id: String,
    server_name: String,
    auth_token: String,
    quic_port: AtomicU16,
    global_lsn: AtomicU64,
    idempotent_requests: Mutex<HashSet<String>>,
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

        Ok(Self {
            local,
            server_identity,
            server_instance_id: format!("boot_{}", &Uuid::new_v4().simple().to_string()[..12]),
            server_name,
            auth_token,
            quic_port: AtomicU16::new(0),
            global_lsn: AtomicU64::new(stored_lsn),
            idempotent_requests: Mutex::new(HashSet::new()),
            event_hub: Mutex::new(HashMap::new()),
            summary_tx,
        })
    }

    pub fn set_quic_port(&self, port: u16) {
        self.quic_port.store(port, Ordering::Release);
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
        let sessions = self.local.list_sessions(PROFILE_LOCAL)?;
        let active: Vec<String> = sessions
            .iter()
            .filter(|s| s.running)
            .map(|s| s.id.clone())
            .collect();
        let mut caps = BTreeMap::new();
        caps.insert("adk2_quic_v1".into(), serde_json::json!(true));
        caps.insert("stateful_zstd_v1".into(), serde_json::json!(true));
        caps.insert("skeleton_events_v1".into(), serde_json::json!(true));
        caps.insert("vt100_screen_diff_v1".into(), serde_json::json!(true));
        caps.insert("session_prefetch_v1".into(), serde_json::json!(true));
        caps.insert("folder_order_v1".into(), serde_json::json!(true));
        caps.insert("group_chats_v1".into(), serde_json::json!(true));

        let qport = self.quic_port.load(Ordering::Acquire);
        Ok(Health {
            ok: true,
            server_identity: Some(self.server_identity.clone()),
            server_name: Some(self.server_name.clone()),
            server_instance_id: Some(self.server_instance_id.clone()),
            server_version: Some("2.0.0-rust-alpha.1".into()),
            api_contract_version: 2,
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
        let lsn = self.bump_lsn();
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
        let _ = self.summary_tx.send(sess.clone());
        Ok(sess)
    }

    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        self.local.list_sessions(PROFILE_LOCAL)
    }

    pub fn list_sessions_since_lsn(&self, after_lsn: u64) -> Result<Vec<Session>> {
        Ok(self
            .local
            .list_sessions(PROFILE_LOCAL)?
            .into_iter()
            .filter(|s| s.global_lsn > after_lsn)
            .collect())
    }

    pub fn get_session(&self, session_id: &str) -> Result<Option<Session>> {
        self.local.get_session(PROFILE_LOCAL, session_id)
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
        if let Some(p) = patch.get("pinned").and_then(|v| v.as_bool()) {
            sess.pinned = p;
        }
        if let Some(a) = patch.get("archived").and_then(|v| v.as_bool()) {
            sess.archived = a;
        }
        if let Some(m) = patch.get("model").and_then(|v| v.as_str()) {
            sess.model = Some(m.to_string());
        }
        if let Some(e) = patch.get("effort").and_then(|v| v.as_str()) {
            sess.effort = Some(e.to_string());
        }
        sess.global_lsn = self.bump_lsn();
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;
        let _ = self.summary_tx.send(sess.clone());
        Ok(sess)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        self.local.delete_session(PROFILE_LOCAL, session_id)?;
        self.bump_lsn();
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
        sess.global_lsn = self.bump_lsn();
        sess.updated_at = Some(Utc::now().to_rfc3339());
        self.local.upsert_session(PROFILE_LOCAL, &sess)?;

        let tx = self.session_channel(session_id);
        let _ = tx.send(ev.clone());
        let _ = self.summary_tx.send(sess);
        Ok(ev)
    }

    /// Idempotent turn admission (prevents duplicate runs on weak-network retry!).
    pub fn admit_turn(
        &self,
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

        // Emit structured deterministic provider response (with reasoning trace + assistant reply)
        // so live end-to-end client tests exercise the full streaming pipeline immediately.
        self.append_event(
            session_id,
            Event {
                event_type: "reasoning_summary".into(),
                run_id: Some(run_id.clone()),
                backend: Some(sess.backend),
                text: Some(format!("Processed prompt ({} chars) on Rust AgentsServer v2.", prompt.len())),
                ..Default::default()
            },
            4096,
        )?;
        self.append_event(
            session_id,
            Event {
                event_type: "assistant_message".into(),
                run_id: Some(run_id.clone()),
                backend: Some(sess.backend),
                text: Some(format!("**[AgentsServer Rust v2]** Received: `{}`", prompt)),
                ..Default::default()
            },
            4096,
        )?;
        self.append_event(
            session_id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some(run_id.clone()),
                backend: Some(sess.backend),
                ..Default::default()
            },
            4096,
        )?;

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
        let forked = self.create_session(
            None,
            title.unwrap_or_else(|| format!("{} (Fork)", src.title)),
            src.backend,
            src.folder,
            src.cwd,
            src.model,
            src.effort,
        )?;
        for ev in &mut events {
            ev.session_id = forked.id.clone();
        }
        self.local.upsert_events(PROFILE_LOCAL, &events)?;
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

    pub fn upsert_surface(&self, s: &Surface) -> Result<()> {
        self.local.upsert_surface(PROFILE_LOCAL, s)?;
        self.bump_lsn();
        Ok(())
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
