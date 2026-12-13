use agentsdock_proto::{
    AgentFile, Backend, CanvasSummary, Event, GroupChat, Job, PinnedItem, QueuedTurn, SecurePeer,
    ServerProfile, Session, SideChatThread, Surface, TeamMailMessage,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;
use thiserror::Error;
use uuid::Uuid;

const EVENT_SEQUENCE_CHECKPOINT_TYPE: &str = "_event_sequence_checkpoint";
const MAX_EVENT_QUERY_LIMIT: usize = 10_000;
const MAX_SEARCH_QUERY_LIMIT: usize = 500;

/// Event type visibility filter for `/api/sessions/:id` and live event streams, matching Python
/// `is_visible_timeline_event` / `COMPACT_TIMELINE_HIDDEN_TYPES` (`server/agent_server.py`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventPageFilter {
    /// All non-checkpoint events (default when neither `visible=true` nor `compact=true` is set).
    #[default]
    All,
    /// Client-visible timeline events (`visible=true`): omits `raw_event`.
    Visible,
    /// Conversation-first compact history (`compact=true`): omits `raw_event` and trace/lifecycle rows.
    Compact,
}

impl EventPageFilter {
    fn sql_predicate(self) -> &'static str {
        match self {
            Self::All => "event_type != '_event_sequence_checkpoint'",
            Self::Visible => "event_type NOT IN ('_event_sequence_checkpoint', 'raw_event')",
            Self::Compact => {
                "event_type NOT IN (\
                    '_event_sequence_checkpoint', 'raw_event', \
                    'reasoning_summary', 'reasoning_text', \
                    'tool_started', 'tool_finished', 'process_started', \
                    'provider_session', 'cwd_fallback', 'history_imported', \
                    'backend_changed', 'session_created', 'code_diff', 'turn_checkpoint'\
                )"
            }
        }
    }
}

/// Clamps a caller-supplied row limit into `1..=max_cap` (capped at `i64::MAX`)
/// so `usize as i64` can never wrap negative and turn SQLite `LIMIT` into unbounded `-1`.
pub fn clamp_limit(limit: usize, max_cap: usize) -> i64 {
    let cap = max_cap.clamp(1, i64::MAX as usize);
    limit.clamp(1, cap) as i64
}

#[derive(Debug, Error)]
#[error("session id already used: {0}")]
pub struct SessionIdConflict(pub String);

#[derive(Debug, Error)]
pub enum CacheMergeError {
    #[error("Cannot merge cache namespaces with conflicting sessions: {0:?}")]
    SessionCollision(Vec<String>),
    #[error("Storage error: {0}")]
    Storage(#[from] anyhow::Error),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct OutboxItem {
    pub client_request_id: String,
    pub profile_id: String,
    pub session_id: String,
    pub action: String,
    pub payload_json: String,
    pub created_at: String,
    pub attempts: u32,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct SearchHit {
    pub session_id: String,
    pub session_title: String,
    pub event_seq: i64,
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub event_id: String,
    #[serde(default)]
    pub ts: String,
    #[serde(default)]
    pub role: String,
    pub event_type: String,
    pub snippet: String,
    #[serde(default)]
    pub match_count: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct NamespaceSummary {
    pub profile_id: String,
    pub session_count: usize,
    pub active_session_count: usize,
    pub archived_session_count: usize,
    pub unread_count: usize,
    pub pinned_count: usize,
}

/// Local-First SQLite engine (WAL + FTS5 + Zstd Content-Addressed Blobs + Outbox).
/// Replaces Electron's ad-hoc SQLite + Android's size-capped AsyncStorage + Server JSONL scans.
pub struct LocalStore {
    conn: Mutex<Connection>,
    /// Separate read-only WAL connection for file-backed DBs so concurrent HTTP & QUIC
    /// readers never block behind background writes or 1,000-agent event bursts.
    read_conn: Option<Mutex<Connection>>,
    /// Substring searches can scan every chat. Leave the timeline reader available.
    search_conn: Option<Mutex<Connection>>,
}

impl LocalStore {
    pub fn open(path: &str) -> Result<Self> {
        let mut conn = if path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            let db_path = Path::new(path);
            for candidate in [
                db_path.to_path_buf(),
                Path::new(&format!("{}-wal", path)).to_path_buf(),
                Path::new(&format!("{}-shm", path)).to_path_buf(),
            ] {
                if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                    if meta.file_type().is_symlink() {
                        return Err(anyhow!(
                            "refusing to open symlink SQLite target: {}",
                            candidate.display()
                        ));
                    }
                }
            }
            if let Some(parent) = db_path.parent() {
                if !parent.as_os_str().is_empty() && !parent.exists() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                        std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(parent)?;
                        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                    }
                    #[cfg(not(unix))]
                    {
                        std::fs::create_dir_all(parent)?;
                    }
                }
            }
            let conn = Connection::open(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(db_path, std::fs::Permissions::from_mode(0o600))?;
            }
            conn
        };

        conn.execute_batch(
            r#"
            PRAGMA trusted_schema = OFF;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = FULL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -4000;
            PRAGMA wal_autocheckpoint = 1000;
            PRAGMA journal_size_limit = 67108864;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS profiles (
                id TEXT PRIMARY KEY,
                json TEXT NOT NULL,
                global_lsn INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                profile_id TEXT NOT NULL,
                id TEXT NOT NULL,
                title TEXT NOT NULL,
                folder TEXT,
                backend TEXT NOT NULL,
                pinned INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                sort_order INTEGER NOT NULL DEFAULT 0,
                latest_event_seq INTEGER NOT NULL DEFAULT 0,
                latest_agent_event_seq INTEGER NOT NULL DEFAULT 0,
                last_read_agent_event_seq INTEGER NOT NULL DEFAULT 0,
                manual_unread INTEGER NOT NULL DEFAULT 0,
                history_revision INTEGER NOT NULL DEFAULT 0,
                json TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (profile_id, id)
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_profile_order
                ON sessions(profile_id, archived, pinned, folder, sort_order);

            CREATE TABLE IF NOT EXISTS events (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                ts TEXT NOT NULL,
                searchable_text TEXT NOT NULL DEFAULT '',
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id, seq)
            );
            CREATE INDEX IF NOT EXISTS idx_events_session_seq
                ON events(profile_id, session_id, seq DESC);
            CREATE INDEX IF NOT EXISTS idx_events_session_seq_type
                ON events(profile_id, session_id, seq DESC, event_type);
            CREATE INDEX IF NOT EXISTS idx_events_profile_type
                ON events(profile_id, event_type, session_id, seq);

            CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
                profile_id UNINDEXED,
                session_id UNINDEXED,
                seq UNINDEXED,
                event_type UNINDEXED,
                content
            );

            CREATE TABLE IF NOT EXISTS blobs (
                sha256 TEXT PRIMARY KEY,
                byte_size INTEGER NOT NULL,
                mime_type TEXT,
                zstd_data BLOB NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS outbox (
                client_request_id TEXT PRIMARY KEY,
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                action TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_error TEXT
            );

            CREATE TABLE IF NOT EXISTS queued_turns (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                id TEXT NOT NULL,
                position INTEGER NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id, id)
            );

            CREATE TABLE IF NOT EXISTS jobs (
                profile_id TEXT NOT NULL,
                id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, id)
            );

            CREATE TABLE IF NOT EXISTS pins (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                id TEXT NOT NULL,
                event_seq INTEGER NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id, id)
            );

            CREATE TABLE IF NOT EXISTS surfaces (
                profile_id TEXT NOT NULL,
                id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, id)
            );

            CREATE TABLE IF NOT EXISTS group_chats (
                profile_id TEXT NOT NULL,
                id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, id)
            );

            CREATE TABLE IF NOT EXISTS files (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id, id)
            );
            CREATE INDEX IF NOT EXISTS idx_files_profile_id
                ON files(profile_id, id);

            CREATE TABLE IF NOT EXISTS canvases (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id, id)
            );

            CREATE TABLE IF NOT EXISTS side_chats (
                profile_id TEXT NOT NULL,
                parent_session_id TEXT NOT NULL,
                id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, parent_session_id, id)
            );

            CREATE TABLE IF NOT EXISTS team_mail (
                profile_id TEXT NOT NULL,
                id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, id)
            );

            CREATE TABLE IF NOT EXISTS secure_peers (
                profile_id TEXT NOT NULL,
                peer_id TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (profile_id, peer_id)
            );

            CREATE TABLE IF NOT EXISTS preferences (
                scope TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                PRIMARY KEY (scope, key)
            );

            CREATE TABLE IF NOT EXISTS deleted_sessions (
                profile_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                lsn INTEGER NOT NULL,
                deleted_at TEXT NOT NULL,
                PRIMARY KEY (profile_id, session_id)
            );
            CREATE INDEX IF NOT EXISTS idx_deleted_sessions_lsn
                ON deleted_sessions(profile_id, lsn);
            "#,
        )?;

        // One-time alignment: bind `events_fts.rowid = events.rowid` so every rewind, upsert, and
        // session/profile delete uses O(log N) rowid deletes instead of scanning all UNINDEXED FTS rows.
        let aligned: Option<String> = conn
            .query_row(
                "SELECT value FROM preferences WHERE scope = '__internal__' AND key = 'fts_rowid_aligned_v1'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if aligned.as_deref() != Some("1") {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM events_fts", [])?;
            tx.execute(
                "INSERT INTO events_fts (rowid, profile_id, session_id, seq, event_type, content)
                 SELECT rowid, profile_id, session_id, seq, event_type, searchable_text
                 FROM events WHERE searchable_text != ''",
                [],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO preferences (scope, key, value)
                 VALUES ('__internal__', 'fts_rowid_aligned_v1', '1')",
                [],
            )?;
            tx.commit()?;
        }

        #[cfg(unix)]
        if path != ":memory:" {
            use std::os::unix::fs::PermissionsExt;
            for sidecar in [format!("{}-wal", path), format!("{}-shm", path)] {
                let p = Path::new(&sidecar);
                if p.exists() {
                    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
                }
            }
        }

        if path != ":memory:" {
            let wal_path = format!("{}-wal", path);
            if std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0) > 64 * 1024 * 1024 {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
        }

        let open_reader = || -> rusqlite::Result<Option<Mutex<Connection>>> {
            if path == ":memory:" {
                return Ok(None);
            }
            let rc = Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            rc.execute_batch(
                "PRAGMA trusted_schema = OFF; PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA cache_size = -4000; PRAGMA busy_timeout = 5000;",
            )?;
            Ok(Some(Mutex::new(rc)))
        };

        Ok(Self {
            conn: Mutex::new(conn),
            read_conn: open_reader()?,
            search_conn: open_reader()?,
        })
    }

    fn reader(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.read_conn.as_ref().unwrap_or(&self.conn).lock()
    }

    fn search_reader(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.search_conn.as_ref().unwrap_or(&self.conn).lock()
    }

    // ---- Server Profiles ----

    pub fn upsert_profile(&self, profile: &ServerProfile) -> Result<()> {
        let json = serde_json::to_string(profile)?;
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO profiles (id, json, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at",
            params![profile.id, json, now],
        )?;
        Ok(())
    }

    pub fn list_profiles(&self) -> Result<Vec<ServerProfile>> {
        let conn = self.reader();
        let mut stmt = conn.prepare("SELECT json FROM profiles ORDER BY updated_at ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(p) = serde_json::from_str::<ServerProfile>(&r?) {
                out.push(p);
            }
        }
        Ok(out)
    }

    pub fn delete_profile(&self, profile_id: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        // Delete FTS5 rows via indexed `events.rowid` BEFORE removing `events` (O(K log N), no full scan).
        tx.execute(
            "DELETE FROM events_fts WHERE rowid IN (SELECT rowid FROM events WHERE profile_id = ?1)",
            params![profile_id],
        )?;
        for table in [
            "sessions",
            "events",
            "queued_turns",
            "jobs",
            "pins",
            "surfaces",
            "group_chats",
            "files",
            "canvases",
            "side_chats",
            "team_mail",
            "secure_peers",
            "outbox",
            "deleted_sessions",
        ] {
            tx.execute(
                &format!("DELETE FROM {} WHERE profile_id = ?1", table),
                params![profile_id],
            )?;
        }
        tx.execute("DELETE FROM preferences WHERE scope = ?1", params![profile_id])?;
        tx.execute("DELETE FROM profiles WHERE id = ?1", params![profile_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_profile_lsn(&self, profile_id: &str) -> Result<u64> {
        let conn = self.reader();
        let lsn: Option<i64> = conn
            .query_row(
                "SELECT global_lsn FROM profiles WHERE id = ?1",
                params![profile_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(lsn.unwrap_or(0).max(0) as u64)
    }

    pub fn set_profile_lsn(&self, profile_id: &str, lsn: u64) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE profiles SET global_lsn = ?2 WHERE id = ?1",
            params![profile_id, lsn as i64],
        )?;
        Ok(())
    }

    // ---- Sessions ----

    pub fn check_new_session_id(&self, profile_id: &str, session_id: &str) -> Result<()> {
        // An old DELETE can be replayed after a disconnect, so a deleted ID stays reserved.
        let used: bool = self.reader().query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE profile_id=?1 AND id=?2)
                 OR EXISTS(SELECT 1 FROM deleted_sessions WHERE profile_id=?1 AND session_id=?2)",
            params![profile_id, session_id],
            |row| row.get(0),
        )?;
        if used {
            return Err(SessionIdConflict(session_id.to_owned()).into());
        }
        Ok(())
    }

    pub fn upsert_session(&self, profile_id: &str, session: &Session) -> Result<()> {
        Self::upsert_session_row(&self.conn.lock(), profile_id, session)
    }

    fn upsert_session_row(conn: &Connection, profile_id: &str, session: &Session) -> Result<()> {
        let json = serde_json::to_string(session)?;
        let now = session
            .updated_at
            .clone()
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        conn.prepare_cached(
            "INSERT INTO sessions (
                profile_id, id, title, folder, backend, pinned, archived, sort_order,
                latest_event_seq, latest_agent_event_seq, last_read_agent_event_seq,
                manual_unread, history_revision, json, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(profile_id, id) DO UPDATE SET
                title=excluded.title, folder=excluded.folder, backend=excluded.backend,
                pinned=excluded.pinned, archived=excluded.archived, sort_order=excluded.sort_order,
                latest_event_seq=excluded.latest_event_seq,
                latest_agent_event_seq=excluded.latest_agent_event_seq,
                last_read_agent_event_seq=excluded.last_read_agent_event_seq,
                manual_unread=excluded.manual_unread,
                history_revision=excluded.history_revision,
                json=excluded.json, updated_at=excluded.updated_at",
        )?.execute(
            params![
                profile_id,
                session.id,
                session.title,
                session.folder,
                session.backend.as_str(),
                session.pinned as i64,
                session.archived as i64,
                session.sort_order,
                session.latest_event_seq,
                session.latest_agent_event_seq,
                session.last_read_agent_event_seq,
                session.manual_unread as i64,
                session.history_revision,
                json,
                now
            ],
        )?;
        Ok(())
    }

    pub fn reconcile_sessions(&self, profile_id: &str, upserts: &[Session], deleted: &[String]) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        for session in upserts {
            Self::upsert_session_row(&tx, profile_id, session)?;
        }
        for sid in deleted {
            Self::delete_session_rows(&tx, profile_id, sid)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn commit_session_order(&self, profile_id: &str, changed: &[Session], lsn: u64, signature: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        for session in changed {
            Self::upsert_session_row(&tx, profile_id, session)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO preferences (scope, key, value)
             VALUES (?1,'applied_session_order',?2), (?1,'global_lsn',?3)",
            params![profile_id, signature, lsn.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_session(&self, profile_id: &str, session_id: &str) -> Result<Option<Session>> {
        let conn = self.reader();
        let json: Option<String> = conn
            .query_row(
                "SELECT json FROM sessions WHERE profile_id = ?1 AND id = ?2",
                params![profile_id, session_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match json {
            Some(j) => Some(serde_json::from_str(&j)?),
            None => None,
        })
    }

    pub fn list_sessions(&self, profile_id: &str) -> Result<Vec<Session>> {
        let conn = self.reader();
        let mut stmt = conn.prepare("SELECT json FROM sessions WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(s) = serde_json::from_str::<Session>(&r?) {
                out.push(s);
            }
        }
        Ok(out)
    }

    pub fn delete_session(&self, profile_id: &str, session_id: &str) -> Result<()> {
        self.delete_session_checked(profile_id, session_id)?;
        Ok(())
    }

    pub fn delete_session_checked(&self, profile_id: &str, session_id: &str) -> Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let removed = Self::delete_session_rows(&tx, profile_id, session_id)?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn delete_session_with_tombstone(&self, profile_id: &str, session_id: &str, lsn: u64) -> Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        if !Self::delete_session_rows(&tx, profile_id, session_id)? {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO deleted_sessions (profile_id, session_id, lsn, deleted_at) VALUES (?1,?2,?3,?4)",
            params![profile_id, session_id, lsn as i64, Utc::now().to_rfc3339()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO preferences (scope, key, value) VALUES (?1,'global_lsn',?2)",
            params![profile_id, lsn.to_string()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn delete_session_rows(tx: &Connection, profile_id: &str, session_id: &str) -> Result<bool> {
        let removed = tx.execute(
            "DELETE FROM sessions WHERE profile_id = ?1 AND id = ?2",
            params![profile_id, session_id],
        )?;
        // Delete FTS5 entries by indexed `events.rowid` BEFORE deleting `events` rows.
        tx.execute(
            "DELETE FROM events_fts
             WHERE rowid IN (SELECT rowid FROM events WHERE profile_id = ?1 AND session_id = ?2)",
            params![profile_id, session_id],
        )?;
        for table in [
            "events",
            "queued_turns",
            "pins",
            "files",
            "jobs",
            "canvases",
            "outbox",
            "deleted_sessions",
        ] {
            tx.execute(
                &format!(
                    "DELETE FROM {} WHERE profile_id = ?1 AND session_id = ?2",
                    table
                ),
                params![profile_id, session_id],
            )?;
        }
        tx.execute(
            "DELETE FROM side_chats WHERE profile_id = ?1 AND parent_session_id = ?2",
            params![profile_id, session_id],
        )?;
        Ok(removed > 0)
    }

    pub fn record_deleted_session(
        &self,
        profile_id: &str,
        session_id: &str,
        lsn: u64,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO deleted_sessions (profile_id, session_id, lsn, deleted_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(profile_id, session_id) DO UPDATE SET
                lsn = excluded.lsn,
                deleted_at = excluded.deleted_at",
            params![profile_id, session_id, lsn as i64, now],
        )?;
        Ok(())
    }

    pub fn list_deleted_sessions_since(
        &self,
        profile_id: &str,
        after_lsn: u64,
    ) -> Result<Vec<String>> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT session_id FROM deleted_sessions
             WHERE profile_id = ?1 AND lsn > ?2
             ORDER BY lsn ASC, session_id ASC",
        )?;
        let rows = stmt.query_map(params![profile_id, after_lsn as i64], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ---- Events + FTS5 Search + Rewind ----

    pub fn upsert_events(&self, profile_id: &str, events: &[Event]) -> Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;

        // Collect closed `[from_seq, through_seq]` ranges from incoming `history_rewound`
        // tombstones so synced rewinds delete covered rows instead of appending alongside them.
        let mut rewind_ranges: std::collections::HashMap<&str, Vec<(i64, i64, i64)>> =
            std::collections::HashMap::new();
        for ev in events {
            if ev.event_type == "history_rewound" {
                let from = ev.extra.get("from_seq").and_then(|v| v.as_i64());
                let through = ev.extra.get("through_seq").and_then(|v| v.as_i64());
                if let (Some(f), Some(t)) = (from, through) {
                    if f > 0 && t >= f {
                        rewind_ranges
                            .entry(ev.session_id.as_str())
                            .or_default()
                            .push((f, t, ev.seq));
                    }
                }
            }
        }
        if !rewind_ranges.is_empty() {
            // Delete FTS5 entries by indexed `events.rowid` BEFORE removing `events` (O(K log N)).
            let mut del_fts_range = tx.prepare_cached(
                "DELETE FROM events_fts
                 WHERE rowid IN (
                     SELECT rowid FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND seq >= ?3 AND seq <= ?4 AND seq != ?5
                       AND event_type != '_event_sequence_checkpoint'
                 )",
            )?;
            let mut del_ev_range = tx.prepare_cached(
                "DELETE FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND seq >= ?3 AND seq <= ?4 AND seq != ?5
                   AND event_type != '_event_sequence_checkpoint'",
            )?;
            for (sid, ranges) in &rewind_ranges {
                for &(from_seq, through_seq, tombstone_seq) in ranges {
                    del_fts_range.execute(params![
                        profile_id,
                        *sid,
                        from_seq,
                        through_seq,
                        tombstone_seq
                    ])?;
                    del_ev_range.execute(params![
                        profile_id,
                        *sid,
                        from_seq,
                        through_seq,
                        tombstone_seq
                    ])?;
                }
            }
        }

        // Also guard against stale older pages resurrecting rows covered by already-stored
        // `history_rewound` tombstones when any incoming event lands below a session's stored max.
        let mut session_min_seq: std::collections::HashMap<&str, i64> =
            std::collections::HashMap::new();
        for ev in events {
            session_min_seq
                .entry(ev.session_id.as_str())
                .and_modify(|m| *m = (*m).min(ev.seq))
                .or_insert(ev.seq);
        }
        {
            let mut max_stmt = tx.prepare_cached(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1 AND session_id = ?2",
            )?;
            let mut tomb_stmt = tx.prepare_cached(
                "SELECT seq, json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2 AND event_type = 'history_rewound'",
            )?;
            for (sid, min_seq) in session_min_seq {
                let stored_max: i64 = max_stmt
                    .query_row(params![profile_id, sid], |r| r.get(0))
                    .unwrap_or(0);
                if stored_max > 0 && min_seq <= stored_max {
                    let rows = tomb_stmt.query_map(params![profile_id, sid], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        let (tseq, raw) = row?;
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                            let f = val.get("from_seq").and_then(|v| v.as_i64());
                            let t = val.get("through_seq").and_then(|v| v.as_i64());
                            if let (Some(f), Some(t)) = (f, t) {
                                if f > 0 && t >= f {
                                    rewind_ranges.entry(sid).or_default().push((f, t, tseq));
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut written = 0usize;
        {
            let mut exists_evt = tx.prepare_cached(
                "SELECT rowid FROM events WHERE profile_id = ?1 AND session_id = ?2 AND seq = ?3",
            )?;
            let mut insert_evt = tx.prepare_cached(
                "INSERT INTO events (profile_id, session_id, seq, id, event_type, ts, searchable_text, json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(profile_id, session_id, seq) DO UPDATE SET
                    id=excluded.id, event_type=excluded.event_type, ts=excluded.ts,
                    searchable_text=excluded.searchable_text, json=excluded.json",
            )?;
            let mut del_fts = tx.prepare_cached(
                "DELETE FROM events_fts WHERE rowid = ?1",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO events_fts (rowid, profile_id, session_id, seq, event_type, content)
                 VALUES (?1,?2,?3,?4,?5,?6)",
            )?;

            for ev in events {
                // load-bearing: match the SQL DELETE above — never drop internal
                // `_event_sequence_checkpoint` high-water marks covered by a `history_rewound`
                // range in the same batch (e.g. legacy Python rewind history import).
                if ev.event_type != EVENT_SEQUENCE_CHECKPOINT_TYPE {
                    if let Some(ranges) = rewind_ranges.get(ev.session_id.as_str()) {
                        if ranges
                            .iter()
                            .any(|&(f, t, tseq)| ev.seq >= f && ev.seq <= t && ev.seq != tseq)
                        {
                            continue;
                        }
                    }
                }
                let searchable = extract_searchable_text(ev);
                let json = serde_json::to_string(ev)?;
                // Lookup existing rowid in O(log N) via PK so updates delete by exact FTS5 rowid.
                let existing_rowid: Option<i64> = exists_evt
                    .query_row(params![profile_id, ev.session_id, ev.seq], |r| r.get(0))
                    .optional()?;
                insert_evt.execute(params![
                    profile_id,
                    ev.session_id,
                    ev.seq,
                    ev.id,
                    ev.event_type,
                    ev.ts,
                    searchable,
                    json
                ])?;
                let ev_rowid = match existing_rowid {
                    Some(rid) => {
                        del_fts.execute(params![rid])?;
                        rid
                    }
                    None => tx.last_insert_rowid(),
                };
                if !searchable.is_empty() {
                    ins_fts.execute(params![
                        ev_rowid,
                        profile_id,
                        ev.session_id,
                        ev.seq,
                        ev.event_type,
                        searchable
                    ])?;
                }
                written += 1;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    /// Atomically allocates the next strictly increasing sequence number (never reusing rewound
    /// sequences protected by `_event_sequence_checkpoint`), inserts the event and its FTS5 entry,
    /// updates the session row via `update_session`, and advances `preferences('server', 'global_lsn')`
    /// in one SQLite transaction.
    pub fn append_event_tx<F>(
        &self,
        profile_id: &str,
        session_id: &str,
        mut ev: Event,
        next_lsn: u64,
        update_session: F,
    ) -> Result<(Event, Session)>
    where
        F: FnOnce(&mut Session, &Event),
    {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let raw_sess: String = tx
            .query_row(
                "SELECT json FROM sessions WHERE profile_id = ?1 AND id = ?2",
                params![profile_id, session_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| anyhow!("session not found: {}", session_id))?;
        let mut sess: Session = serde_json::from_str(&raw_sess)?;

        let max_db_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
            |r| r.get(0),
        )?;
        let next_seq = sess.latest_event_seq.max(max_db_seq) + 1;

        ev.seq = next_seq;
        ev.session_id = session_id.to_string();
        if ev.id.is_empty() {
            ev.id = format!("evt_{}", Uuid::new_v4().simple());
        }
        if ev.ts.is_empty() {
            ev.ts = Utc::now().to_rfc3339();
        }

        let searchable = extract_searchable_text(&ev);
        let ev_json = serde_json::to_string(&ev)?;
        tx.execute(
            "INSERT INTO events (profile_id, session_id, seq, id, event_type, ts, searchable_text, json)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                profile_id,
                ev.session_id,
                ev.seq,
                ev.id,
                ev.event_type,
                ev.ts,
                searchable,
                ev_json
            ],
        )?;
        let ev_rowid = tx.last_insert_rowid();
        if !searchable.is_empty() {
            tx.execute(
                "INSERT INTO events_fts (rowid, profile_id, session_id, seq, event_type, content)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    ev_rowid,
                    profile_id,
                    ev.session_id,
                    ev.seq,
                    ev.event_type,
                    searchable
                ],
            )?;
        }

        let now = Utc::now().to_rfc3339();
        sess.latest_event_seq = next_seq;
        sess.latest_event_at = Some(ev.ts.clone());
        sess.latest_event_type = Some(ev.event_type.clone());
        sess.global_lsn = next_lsn;
        sess.updated_at = Some(now.clone());
        update_session(&mut sess, &ev);

        let updated_at = sess.updated_at.clone().unwrap_or(now);
        let sess_json = serde_json::to_string(&sess)?;
        tx.execute(
            "UPDATE sessions SET
                title = ?3, folder = ?4, backend = ?5, pinned = ?6, archived = ?7, sort_order = ?8,
                latest_event_seq = ?9, latest_agent_event_seq = ?10, last_read_agent_event_seq = ?11,
                manual_unread = ?12, history_revision = ?13, json = ?14, updated_at = ?15
             WHERE profile_id = ?1 AND id = ?2",
            params![
                profile_id,
                session_id,
                sess.title,
                sess.folder,
                sess.backend.as_str(),
                sess.pinned as i64,
                sess.archived as i64,
                sess.sort_order,
                sess.latest_event_seq,
                sess.latest_agent_event_seq,
                sess.last_read_agent_event_seq,
                sess.manual_unread as i64,
                sess.history_revision,
                sess_json,
                updated_at
            ],
        )?;

        tx.execute(
            "INSERT INTO preferences (scope, key, value) VALUES ('server', 'global_lsn', ?1)
             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
            params![next_lsn.to_string()],
        )?;

        tx.commit()?;
        Ok((ev, sess))
    }

    pub fn load_events_page(
        &self,
        profile_id: &str,
        session_id: &str,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let safe_limit = clamp_limit(limit, MAX_EVENT_QUERY_LIMIT);
        let conn = self.reader();
        let mut out = Vec::new();
        if let Some(before) = before_seq {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND event_type != '_event_sequence_checkpoint'
                   AND seq < ?3
                 ORDER BY seq DESC LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id, before, safe_limit], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND event_type != '_event_sequence_checkpoint'
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id, safe_limit], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Fast raw-JSON event page reader for HTTP `/api/sessions/:id` avoiding double JSON parse+serialize.
    pub fn load_events_page_raw_json(
        &self,
        profile_id: &str,
        session_id: &str,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<Vec<String>> {
        self.load_events_page_raw_json_filtered(
            profile_id,
            session_id,
            before_seq,
            limit,
            EventPageFilter::All,
        )
    }

    pub fn load_events_page_raw_json_filtered(
        &self,
        profile_id: &str,
        session_id: &str,
        before_seq: Option<i64>,
        limit: usize,
        filter: EventPageFilter,
    ) -> Result<Vec<String>> {
        let safe_limit = clamp_limit(limit, MAX_EVENT_QUERY_LIMIT);
        let pred = filter.sql_predicate();
        let conn = self.reader();
        let mut out = Vec::with_capacity((safe_limit as usize).min(512));
        if let Some(before) = before_seq {
            let sql = format!(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND {pred}
                   AND seq < ?3
                 ORDER BY seq DESC LIMIT ?4"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![profile_id, session_id, before, safe_limit], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let sql = format!(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND {pred}
                 ORDER BY seq DESC LIMIT ?3"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![profile_id, session_id, safe_limit], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        out.reverse();
        Ok(out)
    }

    pub fn load_events_after(
        &self,
        profile_id: &str,
        session_id: &str,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<Event>> {
        self.load_events_window_filtered(
            profile_id,
            session_id,
            after_seq,
            None,
            limit,
            false,
            EventPageFilter::All,
        )
    }

    /// Loads visible events in an optional `(after_seq, before_seq)` window, supporting both bounds
    /// simultaneously (`seq > after_seq AND seq < before_seq ORDER BY seq ASC LIMIT ?`).
    pub fn load_events_window(
        &self,
        profile_id: &str,
        session_id: &str,
        after_seq: i64,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        self.load_events_window_filtered(
            profile_id,
            session_id,
            after_seq,
            before_seq,
            limit,
            after_seq <= 0,
            EventPageFilter::All,
        )
    }

    pub fn load_events_window_filtered(
        &self,
        profile_id: &str,
        session_id: &str,
        after_seq: i64,
        before_seq: Option<i64>,
        limit: usize,
        tail: bool,
        filter: EventPageFilter,
    ) -> Result<Vec<Event>> {
        let safe_limit = clamp_limit(limit, MAX_EVENT_QUERY_LIMIT);
        let pred = filter.sql_predicate();
        let conn = self.reader();
        let mut out = Vec::new();
        if tail && after_seq <= 0 {
            if let Some(before) = before_seq {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq < ?3
                     ORDER BY seq DESC LIMIT ?4"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows =
                    stmt.query_map(params![profile_id, session_id, before, safe_limit], |r| {
                        r.get::<_, String>(0)
                    })?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            } else {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                     ORDER BY seq DESC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![profile_id, session_id, safe_limit], |r| {
                    r.get::<_, String>(0)
                })?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            }
            out.reverse();
            return Ok(out);
        }
        match (after_seq > 0, before_seq) {
            (true, Some(before)) => {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq > ?3 AND seq < ?4
                     ORDER BY seq ASC LIMIT ?5"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![profile_id, session_id, after_seq, before, safe_limit],
                    |r| r.get::<_, String>(0),
                )?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            }
            (true, None) => {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq > ?3
                     ORDER BY seq ASC LIMIT ?4"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(
                    params![profile_id, session_id, after_seq, safe_limit],
                    |r| r.get::<_, String>(0),
                )?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            }
            (false, Some(before)) => {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq < ?3
                     ORDER BY seq ASC LIMIT ?4"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows =
                    stmt.query_map(params![profile_id, session_id, before, safe_limit], |r| {
                        r.get::<_, String>(0)
                    })?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            }
            (false, None) => {
                let sql = format!(
                    "SELECT json FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                     ORDER BY seq ASC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt.query_map(params![profile_id, session_id, safe_limit], |r| {
                    r.get::<_, String>(0)
                })?;
                for r in rows {
                    out.push(serde_json::from_str(&r?)?);
                }
            }
        }
        Ok(out)
    }

    /// Returns all visible events for a session in ascending `seq` order (optionally capped at
    /// `<= through_seq`), avoiding arbitrary tail truncation during fork and export.
    pub fn load_events_range_asc(
        &self,
        profile_id: &str,
        session_id: &str,
        through_seq: Option<i64>,
    ) -> Result<Vec<Event>> {
        let conn = self.reader();
        let mut out = Vec::new();
        if let Some(cap) = through_seq {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND event_type != '_event_sequence_checkpoint'
                   AND seq <= ?3
                 ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id, cap], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                   AND event_type != '_event_sequence_checkpoint'
                 ORDER BY seq ASC",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        }
        Ok(out)
    }

    /// Loads only events whose `event_type` matches one of `event_types` across all sessions in a
    /// profile using `idx_events_profile_type`, avoiding full-table event scans on large DBs.
    pub fn load_events_by_types(
        &self,
        profile_id: &str,
        event_types: &[&str],
    ) -> Result<Vec<Event>> {
        if event_types.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.reader();
        let placeholders = (0..event_types.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        // Without this index, SQLite can scan every chat in session order to avoid
        // sorting the handful of alerts needed during startup reconciliation.
        let sql = format!(
            "SELECT json FROM events INDEXED BY idx_events_profile_type
             WHERE profile_id = ?1 AND event_type IN ({})
             ORDER BY session_id ASC, seq ASC",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(event_types.len() + 1);
        bound.push(&profile_id);
        for t in event_types {
            bound.push(t);
        }
        let rows = stmt.query_map(rusqlite::params_from_iter(bound), |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(ev) = serde_json::from_str::<Event>(&r?) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Loads only events whose `event_type` matches `event_types` for a single session using
    /// `idx_events_profile_type`.
    pub fn load_session_events_by_types(
        &self,
        profile_id: &str,
        session_id: &str,
        event_types: &[&str],
    ) -> Result<Vec<Event>> {
        if event_types.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.reader();
        let placeholders = (0..event_types.len())
            .map(|i| format!("?{}", i + 3))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT json FROM events
             WHERE profile_id = ?1 AND session_id = ?2 AND event_type IN ({})
             ORDER BY seq ASC",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut bound: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(event_types.len() + 2);
        bound.push(&profile_id);
        bound.push(&session_id);
        for t in event_types {
            bound.push(t);
        }
        let rows = stmt.query_map(rusqlite::params_from_iter(bound), |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(ev) = serde_json::from_str::<Event>(&r?) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Highest visible (client-facing) event sequence stored locally, excluding internal
    /// `_event_sequence_checkpoint` high-water marks.
    pub fn max_local_event_seq(&self, profile_id: &str, session_id: &str) -> Result<i64> {
        let conn = self.reader();
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events
             WHERE profile_id = ?1 AND session_id = ?2
               AND event_type != '_event_sequence_checkpoint'",
            params![profile_id, session_id],
            |r| r.get(0),
        )?;
        Ok(seq)
    }

    /// Highest ever allocated sequence number for a session, including `_event_sequence_checkpoint`
    /// rows written by `apply_rewind` so subsequent appends never reuse rewound `seq` numbers.
    pub fn max_allocated_event_seq(&self, profile_id: &str, session_id: &str) -> Result<i64> {
        let conn = self.reader();
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
            |r| r.get(0),
        )?;
        Ok(seq)
    }

    pub fn count_events_window(
        &self,
        profile_id: &str,
        session_id: &str,
        after_seq: i64,
        before_seq: Option<i64>,
    ) -> Result<usize> {
        self.count_events_window_filtered(
            profile_id,
            session_id,
            after_seq,
            before_seq,
            EventPageFilter::All,
        )
    }

    pub fn count_events_window_filtered(
        &self,
        profile_id: &str,
        session_id: &str,
        after_seq: i64,
        before_seq: Option<i64>,
        filter: EventPageFilter,
    ) -> Result<usize> {
        let pred = filter.sql_predicate();
        let conn = self.reader();
        let count: i64 = match (after_seq > 0, before_seq) {
            (true, Some(before)) => conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq > ?3 AND seq < ?4"
                ),
                params![profile_id, session_id, after_seq, before],
                |r| r.get(0),
            )?,
            (true, None) => conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq > ?3"
                ),
                params![profile_id, session_id, after_seq],
                |r| r.get(0),
            )?,
            (false, Some(before)) => conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}
                       AND seq < ?3"
                ),
                params![profile_id, session_id, before],
                |r| r.get(0),
            )?,
            (false, None) => conn.query_row(
                &format!(
                    "SELECT COUNT(*) FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND {pred}"
                ),
                params![profile_id, session_id],
                |r| r.get(0),
            )?,
        };
        Ok(count.max(0) as usize)
    }

    /// Rewinds session history cleanly to `through_seq`, removing events > `through_seq` + FTS entries,
    /// persisting an internal `_event_sequence_checkpoint` at `old_max_seq` when `old_max_seq > through_seq`
    /// so rewound sequence numbers are never reused, and updating both SQL columns and JSON payload.
    pub fn apply_rewind(&self, profile_id: &str, session_id: &str, through_seq: i64) -> Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let max_db_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
            |r| r.get(0),
        )?;
        let existing_json: Option<String> = tx
            .query_row(
                "SELECT json FROM sessions WHERE profile_id = ?1 AND id = ?2",
                params![profile_id, session_id],
                |r| r.get(0),
            )
            .optional()?;
        let mut parsed_sess = existing_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Session>(raw).ok());
        let sess_latest_seq = parsed_sess.as_ref().map(|s| s.latest_event_seq).unwrap_or(0);
        let old_max_seq = sess_latest_seq.max(max_db_seq);

        // Delete FTS5 rows via indexed `events.rowid` BEFORE deleting from `events` — O(K log N)
        // instead of scanning every UNINDEXED row across all sessions under the write lock.
        tx.execute(
            "DELETE FROM events_fts
             WHERE rowid IN (
                 SELECT rowid FROM events
                 WHERE profile_id = ?1 AND session_id = ?2 AND seq > ?3
             )",
            params![profile_id, session_id, through_seq],
        )?;
        let deleted = tx.execute(
            "DELETE FROM events
             WHERE profile_id = ?1 AND session_id = ?2
               AND seq > ?3 AND event_type != ?4",
            params![profile_id, session_id, through_seq, EVENT_SEQUENCE_CHECKPOINT_TYPE],
        )?;
        tx.execute(
            "DELETE FROM events WHERE profile_id = ?1 AND session_id = ?2 AND seq > ?3",
            params![profile_id, session_id, through_seq],
        )?;

        if old_max_seq > through_seq {
            let checkpoint = Event {
                seq: old_max_seq,
                id: format!("evt_checkpoint_{}", &Uuid::new_v4().simple().to_string()[..16]),
                session_id: session_id.to_string(),
                event_type: EVENT_SEQUENCE_CHECKPOINT_TYPE.to_string(),
                ts: Utc::now().to_rfc3339(),
                server_internal: true,
                ..Default::default()
            };
            let cp_json = serde_json::to_string(&checkpoint)?;
            tx.execute(
                "INSERT INTO events (profile_id, session_id, seq, id, event_type, ts, searchable_text, json)
                 VALUES (?1,?2,?3,?4,?5,?6,'',?7)",
                params![
                    profile_id,
                    checkpoint.session_id,
                    checkpoint.seq,
                    checkpoint.id,
                    checkpoint.event_type,
                    checkpoint.ts,
                    cp_json
                ],
            )?;
        }

        if let Some(ref mut sess) = parsed_sess {
            sess.latest_event_seq = sess.latest_event_seq.min(through_seq);
            sess.latest_agent_event_seq = sess.latest_agent_event_seq.min(through_seq);
            sess.history_revision += 1;
            sess.running = false;
            let updated_json = serde_json::to_string(sess)?;
            tx.execute(
                "UPDATE sessions SET latest_event_seq = ?3, latest_agent_event_seq = ?4, history_revision = ?5, json = ?6
                 WHERE profile_id = ?1 AND id = ?2",
                params![
                    profile_id,
                    session_id,
                    sess.latest_event_seq,
                    sess.latest_agent_event_seq,
                    sess.history_revision,
                    updated_json
                ],
            )?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// Lightweight SQL projection returning distinct `(kept_run_ids, removed_run_ids)` around
    /// `keep_through_seq` without deserializing full event JSON payloads.
    pub fn load_event_run_ids_split(
        &self,
        profile_id: &str,
        session_id: &str,
        keep_through_seq: i64,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT json_extract(json, '$.run_id'), CASE WHEN seq <= ?3 THEN 1 ELSE 0 END
             FROM events
             WHERE profile_id = ?1 AND session_id = ?2
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![profile_id, session_id, keep_through_seq], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut kept = Vec::new();
        let mut removed = Vec::new();
        for row in rows {
            let (rid_opt, is_kept) = row?;
            let Some(rid) = rid_opt.filter(|s| !s.is_empty()) else {
                continue;
            };
            if is_kept != 0 {
                if !kept.contains(&rid) {
                    kept.push(rid);
                }
            } else if !removed.contains(&rid) {
                removed.push(rid);
            }
        }
        Ok((kept, removed))
    }

    /// Loads only the specified `seqs` for one session (primary-key lookup in ascending seq order),
    /// avoiding deserializing unrelated events on FTS5 search hits.
    pub fn load_events_by_seqs(
        &self,
        profile_id: &str,
        session_id: &str,
        seqs: &[i64],
    ) -> Result<Vec<Event>> {
        if seqs.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<i64> = seqs.to_vec();
        unique.sort_unstable();
        unique.dedup();
        let conn = self.search_reader();
        let mut out = Vec::with_capacity(unique.len());
        for chunk in unique.chunks(400) {
            let placeholders = (0..chunk.len())
                .map(|i| format!("?{}", i + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2 AND seq IN ({placeholders})
                 ORDER BY seq ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut bind_vals: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 2);
            bind_vals.push(rusqlite::types::Value::Text(profile_id.to_string()));
            bind_vals.push(rusqlite::types::Value::Text(session_id.to_string()));
            for &s in chunk {
                bind_vals.push(rusqlite::types::Value::Integer(s));
            }
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        }
        Ok(out)
    }

    /// Fast candidate `(session_id, seq)` index query for server search:
    /// 1. Uses SQLite FTS5 (`events_fts MATCH`) for ASCII word/prefix queries in O(hits log N).
    /// 2. Falls back to an in-SQLite `instr(lower(searchable_text), ?)` scan (zero JSON parsing)
    ///    for CJK substrings, punctuation, or mid-word infixes where unicode61 returns empty.
    pub fn search_event_seqs(
        &self,
        profile_id: &str,
        query: &str,
        session_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, i64)>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let cap = limit.clamp(1, 5000) as i64;
        let conn = self.search_reader();

        let fts_query: String = trimmed
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" AND ");

        let mut out: Vec<(String, i64)> = Vec::new();
        // FTS5 unicode61 excels on ASCII word/prefix queries; for non-ASCII (e.g. CJK substrings
        // without spaces) go directly to the SQLite `instr()` scan on `searchable_text`.
        if trimmed.is_ascii() && !fts_query.is_empty() {
            if let Some(sid) = session_filter {
                let mut stmt = conn.prepare(
                    "SELECT f.session_id, CAST(f.seq AS INTEGER)
                     FROM events_fts f
                     WHERE events_fts MATCH ?1 AND f.profile_id = ?2 AND f.session_id = ?3
                     LIMIT ?4",
                )?;
                let rows = stmt.query_map(params![fts_query, profile_id, sid, cap], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT f.session_id, CAST(f.seq AS INTEGER)
                     FROM events_fts f
                     WHERE events_fts MATCH ?1 AND f.profile_id = ?2
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![fts_query, profile_id, cap], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
        }

        if out.is_empty() {
            let needle = trimmed.to_lowercase();
            if let Some(sid) = session_filter {
                let mut stmt = conn.prepare(
                    "SELECT session_id, seq FROM events
                     WHERE profile_id = ?1 AND session_id = ?2
                       AND searchable_text != '' AND instr(lower(searchable_text), ?3) > 0
                     ORDER BY seq DESC
                     LIMIT ?4",
                )?;
                let rows = stmt.query_map(params![profile_id, sid, needle, cap], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT session_id, seq FROM events
                     WHERE profile_id = ?1
                       AND searchable_text != '' AND instr(lower(searchable_text), ?2) > 0
                     ORDER BY seq DESC
                     LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![profile_id, needle, cap], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    out.push(r?);
                }
            }
        }

        Ok(out)
    }

    pub fn search_fts(
        &self,
        profile_id: &str,
        query: &str,
        session_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let sanitized: String = query
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{}\"*", t.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" AND ");
        if sanitized.is_empty() {
            return Ok(Vec::new());
        }

        let safe_limit = clamp_limit(limit, MAX_SEARCH_QUERY_LIMIT);
        let safe_session_limit = clamp_limit(limit, 12);
        let conn = self.reader();
        let mut out = Vec::new();
        // 1. Match session titles and folder names first (when searching across all sessions)
        if session_filter.is_none() {
            let like = format!("%{}%", query.trim().to_lowercase());
            let mut s_stmt = conn.prepare(
                "SELECT id, title, COALESCE(folder, 'General'), updated_at
                 FROM sessions
                 WHERE profile_id = ?1 AND (LOWER(title) LIKE ?2 OR LOWER(COALESCE(folder, '')) LIKE ?2)
                 LIMIT ?3",
            )?;
            let s_rows = s_stmt.query_map(params![profile_id, like, safe_session_limit], |r| {
                Ok(SearchHit {
                    session_id: r.get(0)?,
                    session_title: r.get(1)?,
                    event_seq: 0,
                    seq: 0,
                    event_id: String::new(),
                    ts: r.get(3)?,
                    role: "system".into(),
                    event_type: "session_match".into(),
                    snippet: format!("Folder: {}", r.get::<_, String>(2)?),
                    match_count: 1,
                })
            })?;
            for r in s_rows {
                out.push(r?);
            }
        }
        let sql = if session_filter.is_some() {
            "SELECT f.session_id, COALESCE(s.title, f.session_id), CAST(f.seq AS INTEGER), f.event_type,
                    snippet(events_fts, 4, '[', ']', '...', 18),
                    COALESCE(e.id, ''), COALESCE(e.ts, '')
             FROM events_fts f
             LEFT JOIN sessions s ON s.profile_id = f.profile_id AND s.id = f.session_id
             LEFT JOIN events e ON e.profile_id = f.profile_id AND e.session_id = f.session_id AND e.seq = CAST(f.seq AS INTEGER)
             WHERE events_fts MATCH ?1 AND f.profile_id = ?2 AND f.session_id = ?3
             LIMIT ?4"
        } else {
            "SELECT f.session_id, COALESCE(s.title, f.session_id), CAST(f.seq AS INTEGER), f.event_type,
                    snippet(events_fts, 4, '[', ']', '...', 18),
                    COALESCE(e.id, ''), COALESCE(e.ts, '')
             FROM events_fts f
             LEFT JOIN sessions s ON s.profile_id = f.profile_id AND s.id = f.session_id
             LEFT JOIN events e ON e.profile_id = f.profile_id AND e.session_id = f.session_id AND e.seq = CAST(f.seq AS INTEGER)
             WHERE events_fts MATCH ?1 AND f.profile_id = ?2
             LIMIT ?3"
        };

        let mut stmt = conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<SearchHit> {
            let event_seq: i64 = r.get(2)?;
            let event_type: String = r.get(3)?;
            let role = search_role_for_event_type(&event_type).to_string();
            Ok(SearchHit {
                session_id: r.get(0)?,
                session_title: r.get(1)?,
                event_seq,
                seq: event_seq,
                event_id: r.get(5)?,
                ts: r.get(6)?,
                role,
                event_type,
                snippet: r.get(4)?,
                match_count: 1,
            })
        };
        if let Some(sid) = session_filter {
            let rows = stmt.query_map(params![sanitized, profile_id, sid, safe_limit], map_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map(params![sanitized, profile_id, safe_limit], map_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    // ---- Content-Addressed Zstd Blob Store ----

    pub fn put_blob(&self, data: &[u8], mime_type: Option<&str>) -> Result<String> {
        let sha256 = hex::encode(Sha256::digest(data));
        let compressed = zstd::bulk::compress(data, 3)?;
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO blobs (sha256, byte_size, mime_type, zstd_data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![sha256, data.len() as i64, mime_type, compressed, now],
        )?;
        Ok(sha256)
    }

    pub fn get_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.get_blob_with_mime(sha256)?.map(|(data, _)| data))
    }

    pub fn get_blob_with_mime(&self, sha256: &str) -> Result<Option<(Vec<u8>, Option<String>)>> {
        let conn = self.reader();
        let row: Option<(i64, Option<String>, Vec<u8>)> = conn
            .query_row(
                "SELECT byte_size, mime_type, zstd_data FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            Some((size, mime_type, compressed)) => {
                let raw = zstd::bulk::decompress(&compressed, (size.max(0) as usize).max(1024))?;
                Ok(Some((raw, mime_type)))
            }
            None => Ok(None),
        }
    }

    pub fn head_blob(&self, sha256: &str) -> Result<Option<(u64, Option<String>)>> {
        let conn = self.reader();
        let row: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT byte_size, mime_type FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(size, mime_type)| (size.max(0) as u64, mime_type)))
    }

    pub fn has_blob(&self, sha256: &str) -> Result<bool> {
        let conn = self.reader();
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |r| r.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    // ---- Offline Idempotent Outbox ----

    pub fn enqueue_outbox(&self, item: &OutboxItem) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO outbox
             (client_request_id, profile_id, session_id, action, payload_json, created_at, attempts, last_error)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                item.client_request_id,
                item.profile_id,
                item.session_id,
                item.action,
                item.payload_json,
                item.created_at,
                item.attempts,
                item.last_error
            ],
        )?;
        Ok(())
    }

    pub fn list_outbox(&self, profile_id: &str) -> Result<Vec<OutboxItem>> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT client_request_id, profile_id, session_id, action, payload_json, created_at, attempts, last_error
             FROM outbox WHERE profile_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map(params![profile_id], |r| {
            Ok(OutboxItem {
                client_request_id: r.get(0)?,
                profile_id: r.get(1)?,
                session_id: r.get(2)?,
                action: r.get(3)?,
                payload_json: r.get(4)?,
                created_at: r.get(5)?,
                attempts: r.get(6)?,
                last_error: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn ack_outbox(&self, client_request_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM outbox WHERE client_request_id = ?1",
            params![client_request_id],
        )?;
        Ok(())
    }

    pub fn record_outbox_failure(&self, client_request_id: &str, err: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE outbox SET attempts = attempts + 1, last_error = ?2 WHERE client_request_id = ?1",
            params![client_request_id, err],
        )?;
        Ok(())
    }

    // ---- Auxiliary Entities (Queue, Jobs, Pins, Surfaces, GroupChats, Files, Canvases, SideChats, TeamMail, Peers, Prefs) ----

    pub fn replace_queued_turns(
        &self,
        profile_id: &str,
        session_id: &str,
        turns: &[QueuedTurn],
    ) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM queued_turns WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        for t in turns {
            tx.execute(
                "INSERT INTO queued_turns (profile_id, session_id, id, position, json) VALUES (?1,?2,?3,?4,?5)",
                params![profile_id, session_id, t.id, t.position, serde_json::to_string(t)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_queued_turns(&self, profile_id: &str, session_id: &str) -> Result<Vec<QueuedTurn>> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT json FROM queued_turns WHERE profile_id = ?1 AND session_id = ?2 ORDER BY position ASC",
        )?;
        let rows = stmt.query_map(params![profile_id, session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_job(&self, profile_id: &str, job: &Job) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO jobs (profile_id, id, session_id, json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(profile_id, id) DO UPDATE SET session_id=excluded.session_id, json=excluded.json",
            params![profile_id, job.id, job.session_id, serde_json::to_string(job)?],
        )?;
        Ok(())
    }

    pub fn list_jobs(&self, profile_id: &str) -> Result<Vec<Job>> {
        let conn = self.reader();
        let mut stmt = conn.prepare("SELECT json FROM jobs WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn delete_job(&self, profile_id: &str, job_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM jobs WHERE profile_id = ?1 AND id = ?2",
            params![profile_id, job_id],
        )?;
        Ok(())
    }

    pub fn upsert_pin(&self, profile_id: &str, pin: &PinnedItem) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO pins (profile_id, session_id, id, event_seq, json) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(profile_id, session_id, id) DO UPDATE SET event_seq=excluded.event_seq, json=excluded.json",
            params![profile_id, pin.session_id, pin.id, pin.event_seq, serde_json::to_string(pin)?],
        )?;
        Ok(())
    }

    pub fn list_pins(&self, profile_id: &str, session_id: &str) -> Result<Vec<PinnedItem>> {
        let conn = self.reader();
        let mut stmt = conn.prepare(
            "SELECT json FROM pins WHERE profile_id = ?1 AND session_id = ?2 ORDER BY event_seq ASC",
        )?;
        let rows = stmt.query_map(params![profile_id, session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn delete_pin(&self, profile_id: &str, session_id: &str, pin_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM pins WHERE profile_id = ?1 AND session_id = ?2 AND id = ?3",
            params![profile_id, session_id, pin_id],
        )?;
        Ok(())
    }

    pub fn upsert_surface(&self, profile_id: &str, surface: &Surface) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO surfaces (profile_id, id, json) VALUES (?1,?2,?3)
             ON CONFLICT(profile_id, id) DO UPDATE SET json=excluded.json",
            params![profile_id, surface.id, serde_json::to_string(surface)?],
        )?;
        Ok(())
    }

    pub fn list_surfaces(&self, profile_id: &str) -> Result<Vec<Surface>> {
        let conn = self.reader();
        let mut stmt = conn.prepare("SELECT json FROM surfaces WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn delete_surface(&self, profile_id: &str, surface_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM surfaces WHERE profile_id = ?1 AND id = ?2",
            params![profile_id, surface_id],
        )?;
        Ok(())
    }

    pub fn upsert_group_chat(&self, profile_id: &str, group: &GroupChat) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO group_chats (profile_id, id, json) VALUES (?1,?2,?3)
             ON CONFLICT(profile_id, id) DO UPDATE SET json=excluded.json",
            params![profile_id, group.id, serde_json::to_string(group)?],
        )?;
        Ok(())
    }

    pub fn list_group_chats(&self, profile_id: &str) -> Result<Vec<GroupChat>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT json FROM group_chats WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_file(&self, profile_id: &str, file: &AgentFile) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO files (profile_id, session_id, id, json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(profile_id, session_id, id) DO UPDATE SET json=excluded.json",
            params![profile_id, file.session_id, file.id, serde_json::to_string(file)?],
        )?;
        Ok(())
    }

    pub fn delete_file(&self, profile_id: &str, session_id: &str, file_id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM files WHERE profile_id = ?1 AND session_id = ?2 AND id = ?3",
            params![profile_id, session_id, file_id],
        )?;
        Ok(())
    }

    pub fn list_files(&self, profile_id: &str, session_id: &str) -> Result<Vec<AgentFile>> {
        let conn = self.reader();
        let mut stmt =
            conn.prepare("SELECT json FROM files WHERE profile_id = ?1 AND session_id = ?2")?;
        let rows = stmt.query_map(params![profile_id, session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    /// O(1) indexed lookup of a file record across all sessions of a profile (`idx_files_profile_id`).
    pub fn get_file_by_id(&self, profile_id: &str, file_id: &str) -> Result<Option<AgentFile>> {
        let conn = self.reader();
        let raw: Option<String> = conn
            .query_row(
                "SELECT json FROM files WHERE profile_id = ?1 AND id = ?2 LIMIT 1",
                params![profile_id, file_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn upsert_canvas(&self, profile_id: &str, canvas: &CanvasSummary) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO canvases (profile_id, session_id, id, json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(profile_id, session_id, id) DO UPDATE SET json=excluded.json",
            params![profile_id, canvas.session_id, canvas.id, serde_json::to_string(canvas)?],
        )?;
        Ok(())
    }

    pub fn list_canvases(&self, profile_id: &str, session_id: &str) -> Result<Vec<CanvasSummary>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT json FROM canvases WHERE profile_id = ?1 AND session_id = ?2")?;
        let rows = stmt.query_map(params![profile_id, session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_side_chat(&self, profile_id: &str, thread: &SideChatThread) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO side_chats (profile_id, parent_session_id, id, json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(profile_id, parent_session_id, id) DO UPDATE SET json=excluded.json",
            params![profile_id, thread.parent_session_id, thread.id, serde_json::to_string(thread)?],
        )?;
        Ok(())
    }

    pub fn list_side_chats(&self, profile_id: &str, parent_id: &str) -> Result<Vec<SideChatThread>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT json FROM side_chats WHERE profile_id = ?1 AND parent_session_id = ?2",
        )?;
        let rows = stmt.query_map(params![profile_id, parent_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_team_mail(&self, profile_id: &str, mail: &TeamMailMessage) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO team_mail (profile_id, id, thread_id, json) VALUES (?1,?2,?3,?4)
             ON CONFLICT(profile_id, id) DO UPDATE SET thread_id=excluded.thread_id, json=excluded.json",
            params![profile_id, mail.id, mail.thread_id, serde_json::to_string(mail)?],
        )?;
        Ok(())
    }

    pub fn list_team_mail(&self, profile_id: &str) -> Result<Vec<TeamMailMessage>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT json FROM team_mail WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_secure_peer(&self, profile_id: &str, peer: &SecurePeer) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO secure_peers (profile_id, peer_id, json) VALUES (?1,?2,?3)
             ON CONFLICT(profile_id, peer_id) DO UPDATE SET json=excluded.json",
            params![profile_id, peer.peer_id, serde_json::to_string(peer)?],
        )?;
        Ok(())
    }

    pub fn list_secure_peers(&self, profile_id: &str) -> Result<Vec<SecurePeer>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT json FROM secure_peers WHERE profile_id = ?1")?;
        let rows = stmt.query_map(params![profile_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn set_pref(&self, scope: &str, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO preferences (scope, key, value) VALUES (?1,?2,?3)
             ON CONFLICT(scope, key) DO UPDATE SET value=excluded.value",
            params![scope, key, value],
        )?;
        Ok(())
    }

    pub fn get_pref(&self, scope: &str, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock();
        Ok(conn
            .query_row(
                "SELECT value FROM preferences WHERE scope = ?1 AND key = ?2",
                params![scope, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn delete_pref(&self, scope: &str, key: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM preferences WHERE scope = ?1 AND key = ?2",
            params![scope, key],
        )?;
        Ok(())
    }

    pub fn delete_pref_prefix(&self, scope: &str, prefix: &str) -> Result<usize> {
        let conn = self.conn.lock();
        let deleted = conn.execute(
            "DELETE FROM preferences WHERE scope = ?1 AND substr(key, 1, length(?2)) = ?2",
            params![scope, prefix],
        )?;
        Ok(deleted)
    }

    /// Namespace migration with atomic session collision guard, deduplicated FTS5 re-indexing,
    /// and preferences + `profiles.global_lsn` migration.
    pub fn merge_namespace(
        &self,
        source_profile_id: &str,
        target_profile_id: &str,
    ) -> std::result::Result<NamespaceSummary, CacheMergeError> {
        if source_profile_id == target_profile_id {
            return self
                .namespace_summary(target_profile_id)
                .map_err(CacheMergeError::Storage);
        }

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction()
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;

        let read_sessions = |pid: &str| -> std::result::Result<Vec<Session>, CacheMergeError> {
            let mut stmt = tx
                .prepare("SELECT json FROM sessions WHERE profile_id = ?1")
                .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
            let rows = stmt
                .query_map(params![pid], |r| r.get::<_, String>(0))
                .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
            let mut out = Vec::new();
            for r in rows {
                let raw = r.map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
                if let Ok(s) = serde_json::from_str::<Session>(&raw) {
                    out.push(s);
                }
            }
            Ok(out)
        };

        let source_sessions = read_sessions(source_profile_id)?;
        let target_sessions = read_sessions(target_profile_id)?;

        let mut collisions = Vec::new();
        for src in &source_sessions {
            if let Some(dst) = target_sessions.iter().find(|s| s.id == src.id) {
                if src.backend != dst.backend || src.created_at != dst.created_at {
                    collisions.push(src.id.clone());
                }
            }
        }
        if !collisions.is_empty() {
            return Err(CacheMergeError::SessionCollision(collisions));
        }

        // Remove source FTS5 entries by indexed `events.rowid` and re-insert deduplicated rows
        // preserving `src.rowid` (which `UPDATE OR IGNORE events SET profile_id = ?2` keeps intact).
        tx.execute(
            "DELETE FROM events_fts WHERE rowid IN (SELECT rowid FROM events WHERE profile_id = ?1)",
            params![source_profile_id],
        )
        .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        tx.execute(
            "INSERT INTO events_fts (rowid, profile_id, session_id, seq, event_type, content)
             SELECT src.rowid, ?2, src.session_id, src.seq, src.event_type, src.searchable_text
             FROM events src
             WHERE src.profile_id = ?1
               AND src.searchable_text != ''
               AND NOT EXISTS (
                   SELECT 1 FROM events dst
                   WHERE dst.profile_id = ?2
                     AND dst.session_id = src.session_id
                     AND dst.seq = src.seq
               )",
            params![source_profile_id, target_profile_id],
        )
        .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;

        for table in [
            "sessions",
            "events",
            "queued_turns",
            "jobs",
            "pins",
            "surfaces",
            "group_chats",
            "files",
            "canvases",
            "side_chats",
            "team_mail",
            "secure_peers",
            "outbox",
            "deleted_sessions",
        ] {
            tx.execute(
                &format!(
                    "UPDATE OR IGNORE {} SET profile_id = ?2 WHERE profile_id = ?1",
                    table
                ),
                params![source_profile_id, target_profile_id],
            )
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
            tx.execute(
                &format!("DELETE FROM {} WHERE profile_id = ?1", table),
                params![source_profile_id],
            )
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        }

        tx.execute(
            "UPDATE OR IGNORE preferences SET scope = ?2 WHERE scope = ?1",
            params![source_profile_id, target_profile_id],
        )
        .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        tx.execute(
            "DELETE FROM preferences WHERE scope = ?1",
            params![source_profile_id],
        )
        .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;

        let source_lsn: Option<i64> = tx
            .query_row(
                "SELECT global_lsn FROM profiles WHERE id = ?1",
                params![source_profile_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        if let Some(src_lsn) = source_lsn {
            tx.execute(
                "UPDATE profiles SET global_lsn = MAX(global_lsn, ?2) WHERE id = ?1",
                params![target_profile_id, src_lsn],
            )
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        }

        tx.commit()
            .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
        drop(conn);

        self.namespace_summary(target_profile_id)
            .map_err(CacheMergeError::Storage)
    }

    pub fn namespace_summary(&self, profile_id: &str) -> Result<NamespaceSummary> {
        let sessions = self.list_sessions(profile_id)?;
        let archived_session_count = sessions.iter().filter(|s| s.archived).count();
        let active_session_count = sessions.len() - archived_session_count;
        let pinned_count = sessions.iter().filter(|s| s.pinned && !s.archived).count();
        let unread_count = sessions
            .iter()
            .filter(|s| {
                !s.archived
                    && (s.manual_unread || s.latest_agent_event_seq > s.last_read_agent_event_seq)
            })
            .count();
        Ok(NamespaceSummary {
            profile_id: profile_id.to_string(),
            session_count: sessions.len(),
            active_session_count,
            archived_session_count,
            unread_count,
            pinned_count,
        })
    }

    /// Imports legacy Python AgentsServer `sessions.json` + `sessions/<sid>/events.jsonl`
    /// (and legacy `events/<sid>.jsonl`) + `server-identity` + `folder-order.json` +
    /// `surfaces.json` + `jobs.json` + `sessions/<sid>/pins.json` (`pinned-items.json`) +
    /// `sessions/<sid>/files/*/meta.json` (`files/*/meta.json`) read-only into SQLite WAL + FTS5
    /// without modifying the source directory.
    ///
    /// Idempotent via a persisted `legacy_imported:<canonical_path>` sentinel in `preferences`
    /// and fail-closed if `sessions.json` exists but cannot be read or parsed.
    pub fn import_legacy_state_dir(&self, profile_id: &str, state_dir: &Path) -> Result<(usize, usize)> {
        if !state_dir.exists() {
            return Ok((0, 0));
        }
        let canonical = std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        let sentinel_key = format!("legacy_imported:{}", canonical.to_string_lossy());
        if self.get_pref(profile_id, &sentinel_key)?.is_some() {
            return Ok((0, 0));
        }

        let sessions_file = state_dir.join("sessions.json");
        let mut sessions_imported = 0usize;
        let mut events_imported = 0usize;

        match std::fs::symlink_metadata(&sessions_file) {
            Ok(_) => {
                let raw = std::fs::read_to_string(&sessions_file)
                    .map_err(|e| anyhow!("failed to read {}: {}", sessions_file.display(), e))?;
                let parsed: serde_json::Value = serde_json::from_str(&raw)
                    .map_err(|e| anyhow!("failed to parse {}: {}", sessions_file.display(), e))?;
                let map = parsed
                    .as_object()
                    .ok_or_else(|| anyhow!("{} must be a JSON object", sessions_file.display()))?;
                for (sid, val) in map {
                    let mut sess = deserialize_legacy_session(sid, val);
                    // Imported sessions start non-running on the newly started v2 hub until active runs attach.
                    sess.running = false;
                    if sess.global_lsn == 0 {
                        sess.global_lsn = 1;
                    }
                    self.upsert_session(profile_id, &sess)?;
                    sessions_imported += 1;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow!(
                    "failed to stat {}: {}",
                    sessions_file.display(),
                    e
                ));
            }
        }

        // Import server-identity -> preferences('server', 'identity')
        let identity_file = state_dir.join("server-identity");
        if identity_file.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&identity_file) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    self.set_pref("server", "identity", trimmed)?;
                }
            }
        }

        // Import folder-order.json
        let folder_order_file = state_dir.join("folder-order.json");
        if folder_order_file.exists() {
            if let Ok(raw) = std::fs::read_to_string(&folder_order_file) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(order) = v.get("order").and_then(|o| o.as_array()) {
                        let names: Vec<String> = order
                            .iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect();
                        let _ = self.set_pref(
                            profile_id,
                            "folder_order",
                            &serde_json::to_string(&names)?,
                        );
                    }
                }
            }
        }

        // Import surfaces.json
        let surfaces_file = state_dir.join("surfaces.json");
        if surfaces_file.exists() {
            if let Ok(raw) = std::fs::read_to_string(&surfaces_file) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(arr) = v.get("surfaces").and_then(|a| a.as_array()) {
                        for item in arr {
                            if let Ok(surf) = serde_json::from_value::<Surface>(item.clone()) {
                                let _ = self.upsert_surface(profile_id, &surf);
                            }
                        }
                    }
                }
            }
        }

        // Import jobs.json (supports `{ job_id: Job }`, `{ "jobs": [Job] }`, or `[Job]`)
        let jobs_file = state_dir.join("jobs.json");
        if jobs_file.exists() {
            if let Ok(raw) = std::fs::read_to_string(&jobs_file) {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(arr) = parsed.as_array() {
                        for item in arr {
                            if let Ok(job) = serde_json::from_value::<Job>(item.clone()) {
                                if !job.id.is_empty() {
                                    let _ = self.upsert_job(profile_id, &job);
                                }
                            }
                        }
                    } else if let Some(obj) = parsed.as_object() {
                        if let Some(arr) = obj.get("jobs").and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Ok(job) = serde_json::from_value::<Job>(item.clone()) {
                                    if !job.id.is_empty() {
                                        let _ = self.upsert_job(profile_id, &job);
                                    }
                                }
                            }
                        } else {
                            for (jid, val) in obj {
                                if let Ok(mut job) = serde_json::from_value::<Job>(val.clone()) {
                                    if job.id.is_empty() {
                                        job.id = jid.clone();
                                    }
                                    let _ = self.upsert_job(profile_id, &job);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Helper to ingest one events.jsonl file while preserving `_event_sequence_checkpoint`
        // rows (`server_internal: true`) and keeping `ev.output` intact (also storing Zstd blobs
        // alongside >16 KiB tool outputs so both legacy HTTP/WS and ADK2 clients work seamlessly).
        let import_jsonl = |path: &Path, fallback_sid: Option<&str>, expected_seq: i64| -> Result<usize> {
            let have_seq = fallback_sid
                .and_then(|sid| self.max_allocated_event_seq(profile_id, sid).ok())
                .unwrap_or(0);
            if have_seq > 0 && (expected_seq == 0 || have_seq >= expected_seq) {
                return Ok(0);
            }
            let file = match std::fs::File::open(path) {
                Ok(f) => f,
                Err(_) => return Ok(0),
            };
            let reader = std::io::BufReader::with_capacity(256 * 1024, file);
            use std::io::BufRead;
            let mut batch = Vec::with_capacity(2000);
            let mut total_written = 0usize;
            let mut auto_seq = 0i64;
            let mut max_visible_seq = 0i64;
            let mut last_sid = fallback_sid.map(|s| s.to_string()).unwrap_or_default();
            for line_res in reader.lines() {
                let Ok(line) = line_res else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(mut ev) = serde_json::from_str::<Event>(trimmed) {
                    if ev.session_id.is_empty() && !last_sid.is_empty() {
                        ev.session_id = last_sid.clone();
                    } else if last_sid.is_empty() && !ev.session_id.is_empty() {
                        last_sid = ev.session_id.clone();
                    }
                    if ev.seq == 0 {
                        auto_seq += 1;
                        ev.seq = auto_seq;
                    } else {
                        auto_seq = auto_seq.max(ev.seq);
                    }
                    let is_checkpoint = ev.event_type == EVENT_SEQUENCE_CHECKPOINT_TYPE;
                    if is_checkpoint {
                        ev.server_internal = true;
                    } else {
                        max_visible_seq = max_visible_seq.max(ev.seq);
                    }
                    // Skip events already imported into SQLite on an earlier run.
                    if ev.seq <= have_seq {
                        continue;
                    }
                    if let Some(ref raw_output) = ev.output {
                        if raw_output.len() > 16 * 1024 {
                            let preserved = raw_output.clone();
                            if let Some((_sha, raw_bytes)) =
                                crate::timeline::compact_event_for_bandwidth(&mut ev, 16 * 1024)
                            {
                                let _ = self.put_blob(&raw_bytes, Some("text/plain"));
                            }
                            // Preserve full `ev.output` so legacy HTTP/WS clients never lose tool outputs.
                            ev.output = Some(preserved);
                        }
                    }
                    if !ev.session_id.is_empty() {
                        batch.push(ev);
                        if batch.len() >= 2000 {
                            total_written += self.upsert_events(profile_id, &batch)?;
                            batch.clear();
                        }
                    }
                }
            }
            if !batch.is_empty() {
                total_written += self.upsert_events(profile_id, &batch)?;
            }
            if !last_sid.is_empty() {
                if let Ok(Some(mut sess)) = self.get_session(profile_id, &last_sid) {
                    if max_visible_seq > sess.latest_event_seq {
                        sess.latest_event_seq = max_visible_seq;
                        let _ = self.upsert_session(profile_id, &sess);
                    }
                }
            }
            Ok(total_written)
        };

        // 1. Real AgentsServer layout: sessions/<session_id>/{events.jsonl, pins.json, pinned-items.json, files/*/meta.json}
        // Prioritize active (non-archived) sessions ordered newest-first so open chats hydrate in seconds.
        let sessions_dir = state_dir.join("sessions");
        if sessions_dir.is_dir() {
            let meta_map: std::collections::HashMap<String, (bool, String, i64)> = self
                .list_sessions(profile_id)
                .unwrap_or_default()
                .into_iter()
                .map(|s| {
                    (
                        s.id,
                        (
                            s.archived,
                            s.updated_at.unwrap_or_default(),
                            s.latest_event_seq,
                        ),
                    )
                })
                .collect();
            let mut dirs: Vec<(bool, String, i64, String, std::path::PathBuf)> = Vec::new();
            for entry in std::fs::read_dir(&sessions_dir)? {
                let dir = entry?.path();
                if !dir.is_dir() {
                    continue;
                }
                let sid = dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if sid.is_empty() {
                    continue;
                }
                for pins_name in ["pins.json", "pinned-items.json"] {
                    let pins_path = dir.join(pins_name);
                    if pins_path.is_file() {
                        self.import_legacy_pins_file(profile_id, &sid, &pins_path);
                    }
                }
                let session_files_dir = dir.join("files");
                if session_files_dir.is_dir() {
                    self.import_legacy_files_dir(profile_id, Some(&sid), &session_files_dir);
                }
                let ev_file = dir.join("events.jsonl");
                if ev_file.exists() {
                    let (archived, updated, expected_seq) = meta_map
                        .get(&sid)
                        .cloned()
                        .unwrap_or((true, String::new(), 0));
                    dirs.push((archived, updated, expected_seq, sid, ev_file));
                }
            }
            dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
            for (_archived, _updated, expected_seq, sid, ev_file) in dirs {
                if let Ok(n) = import_jsonl(&ev_file, Some(&sid), expected_seq) {
                    events_imported += n;
                }
            }
        }

        // Top-level legacy FILES_ROOT layout: files/<file_id>/meta.json
        let root_files_dir = state_dir.join("files");
        if root_files_dir.is_dir() {
            self.import_legacy_files_dir(profile_id, None, &root_files_dir);
        }

        // 2. Legacy/benchmark layout: events/<session_id>.jsonl
        let events_dir = state_dir.join("events");
        if events_dir.is_dir() {
            for entry in std::fs::read_dir(&events_dir)? {
                let path = entry?.path();
                if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string());
                events_imported += import_jsonl(&path, stem.as_deref(), 0)?;
            }
        }

        self.set_pref(profile_id, &sentinel_key, &Utc::now().to_rfc3339())?;
        if events_imported > 0 {
            let _ = self.conn.lock().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        Ok((sessions_imported, events_imported))
    }

    fn import_legacy_pins_file(&self, profile_id: &str, session_id: &str, pins_path: &Path) {
        let Ok(raw) = std::fs::read_to_string(pins_path) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return;
        };
        let upsert_val = |fallback_id: Option<&str>, val: serde_json::Value| {
            if let Ok(mut pin) = serde_json::from_value::<PinnedItem>(val) {
                if pin.session_id.is_empty() {
                    pin.session_id = session_id.to_string();
                }
                if pin.id.is_empty() {
                    if let Some(fid) = fallback_id {
                        pin.id = fid.to_string();
                    }
                }
                if !pin.id.is_empty() {
                    let _ = self.upsert_pin(profile_id, &pin);
                }
            }
        };
        if let Some(arr) = parsed.as_array() {
            for item in arr {
                upsert_val(None, item.clone());
            }
        } else if let Some(obj) = parsed.as_object() {
            if let Some(pins_val) = obj.get("pins") {
                if let Some(arr) = pins_val.as_array() {
                    for item in arr {
                        upsert_val(None, item.clone());
                    }
                } else if let Some(map) = pins_val.as_object() {
                    for (k, v) in map {
                        upsert_val(Some(k), v.clone());
                    }
                }
            } else {
                for (k, v) in obj {
                    upsert_val(Some(k), v.clone());
                }
            }
        }
    }

    fn import_legacy_files_dir(
        &self,
        profile_id: &str,
        fallback_session_id: Option<&str>,
        files_dir: &Path,
    ) {
        let Ok(entries) = std::fs::read_dir(files_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let meta_path = dir.join("meta.json");
            if !meta_path.is_file() {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(mut file) = serde_json::from_str::<AgentFile>(&raw) else {
                continue;
            };
            if file.id.is_empty() {
                if let Some(name) = dir.file_name().map(|n| n.to_string_lossy().to_string()) {
                    file.id = name;
                }
            }
            if file.session_id.is_empty() {
                if let Some(sid) = fallback_session_id {
                    file.session_id = sid.to_string();
                }
            }
            if !file.id.is_empty() && !file.session_id.is_empty() {
                let _ = self.upsert_file(profile_id, &file);
            }
        }
    }
}

fn search_role_for_event_type(event_type: &str) -> &'static str {
    match event_type {
        "user_message" | "turn_started" => "user",
        "assistant_message" | "assistant_text" | "turn_finished" | "result" => "assistant",
        "reasoning_summary" | "reasoning" | "thinking" => "trace",
        "artifact_created" | "file_uploaded" => "file",
        "error" | "turn_error" => "error",
        t if t.starts_with("job_") => "job",
        _ => "system",
    }
}

fn deserialize_legacy_session(sid: &str, val: &serde_json::Value) -> Session {
    let mut normalized = val.clone();
    // Python persisted the native Codex status object. The Rust summary stores its type;
    // one mismatched field must not discard the rest of the typed session metadata.
    if let Some(status) = val.pointer("/codex_thread_status/type").and_then(|s| s.as_str()) {
        normalized["codex_thread_status"] = serde_json::json!(status);
    }
    if let Ok(mut sess) = serde_json::from_value::<Session>(normalized) {
        if sess.id.is_empty() {
            sess.id = sid.to_string();
        }
        if sess.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none() {
            sess.provider_session_id = sess.effective_provider_session_id().map(str::to_string);
        }
        return sess;
    }

    let mut sess = Session {
        id: sid.to_string(),
        title: sid.to_string(),
        ..Default::default()
    };
    let Some(obj) = val.as_object() else {
        return sess;
    };

    let get_str = |k: &str| -> Option<String> {
        obj.get(k)
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
    };
    let get_bool = |k: &str| -> Option<bool> {
        match obj.get(k)? {
            serde_json::Value::Bool(b) => Some(*b),
            serde_json::Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
            _ => None,
        }
    };
    let get_i64 = |k: &str| -> Option<i64> {
        match obj.get(k)? {
            serde_json::Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            serde_json::Value::String(s) => s.parse::<i64>().ok(),
            _ => None,
        }
    };

    if let Some(id) = get_str("id").filter(|s| !s.is_empty()) {
        sess.id = id;
    }
    if let Some(title) = get_str("title") {
        sess.title = title;
    }
    sess.folder = get_str("folder");
    sess.cwd = get_str("cwd");
    if let Some(b) = get_str("backend") {
        sess.backend = match b.trim().to_ascii_lowercase().as_str() {
            "claude" => Backend::Claude,
            "codex" => Backend::Codex,
            "cursor" => Backend::Cursor,
            "opencode" => Backend::OpenCode,
            "gemini" => Backend::Gemini,
            _ => Backend::default(),
        };
    }
    sess.model = get_str("model");
    sess.effort = get_str("effort");
    sess.permission_mode = get_str("permission_mode");
    sess.system_prompt = get_str("system_prompt");
    if let Some(v) = get_bool("backend_locked") {
        sess.backend_locked = v;
    }
    sess.parent_id = get_str("parent_id");
    if let Some(v) = get_bool("pinned") {
        sess.pinned = v;
    }
    sess.pinned_at = get_str("pinned_at");
    if let Some(v) = get_bool("archived") {
        sess.archived = v;
    }
    sess.archived_at = get_str("archived_at");
    if let Some(v) = get_bool("handover_and_archive") {
        sess.handover_and_archive = v;
    }
    if let Some(v) = get_i64("sort_order") {
        sess.sort_order = v;
    }
    sess.created_at = get_str("created_at");
    sess.updated_at = get_str("updated_at");
    if let Some(v) = get_i64("latest_event_seq") {
        sess.latest_event_seq = v;
    }
    sess.latest_event_at = get_str("latest_event_at");
    sess.latest_event_type = get_str("latest_event_type");
    if let Some(v) = get_i64("history_revision") {
        sess.history_revision = v;
    }
    if let Some(v) = get_i64("latest_agent_event_seq") {
        sess.latest_agent_event_seq = v;
    }
    if let Some(v) = get_i64("last_read_agent_event_seq") {
        sess.last_read_agent_event_seq = v;
    }
    if let Some(v) = get_bool("manual_unread") {
        sess.manual_unread = v;
    }
    sess.provider_session_id = get_str("provider_session_id");
    if let Some(v) = obj.get("global_lsn").and_then(|v| v.as_u64()) {
        sess.global_lsn = v;
    }
    if let Some(v) = obj.get("goal") {
        sess.goal = serde_json::from_value(v.clone()).ok();
    }
    if let Some(v) = obj.get("emergency_alert") {
        sess.emergency_alert = serde_json::from_value(v.clone()).ok();
    }
    if let Some(v) = obj.get("fork_from") {
        sess.fork_from = Some(v.clone());
    }
    if let Some(v) = obj.get("context_used_tokens").and_then(|v| v.as_u64()) {
        sess.context_used_tokens = Some(v);
    }
    if let Some(v) = obj.get("context_window_tokens").and_then(|v| v.as_u64()) {
        sess.context_window_tokens = Some(v);
    }

    // Exclude every named field of `Session` so unparseable legacy values under a known field name
    // can never be copied into `extra` and later break `Session` deserialization on read-back.
    const KNOWN_SESSION_KEYS: &[&str] = &[
        "id",
        "title",
        "folder",
        "cwd",
        "backend",
        "model",
        "effort",
        "permission_mode",
        "system_prompt",
        "backend_locked",
        "parent_id",
        "fork_from",
        "memory_forked",
        "memory_seed_used",
        "pinned",
        "pinned_at",
        "archived",
        "archived_at",
        "handover_and_archive",
        "sort_order",
        "created_at",
        "updated_at",
        "latest_event_seq",
        "latest_event_at",
        "latest_event_type",
        "history_revision",
        "latest_agent_event_seq",
        "latest_agent_event_at",
        "latest_agent_event_type",
        "last_read_agent_event_seq",
        "last_read_agent_event_at",
        "manual_unread",
        "running",
        "needs_user_action",
        "pending_interaction_count",
        "codex_needs_user_action",
        "codex_pending_interaction_count",
        "claude_needs_user_action",
        "claude_pending_interaction_count",
        "emergency_alert",
        "unacknowledged_emergency_count",
        "goal",
        "codex_goal",
        "codex_goal_time_budget_seconds",
        "codex_goal_time_budget_exhausted",
        "gemini_goal",
        "scheduled_job_run",
        "subagent_limit",
        "subagent_limit_control",
        "claude_transport",
        "claude_stop_fence_pending",
        "codex_provider",
        "codex_provider_catalog",
        "codex_thread_status",
        "context_used_tokens",
        "context_window_tokens",
        "provider_session_id",
        "global_lsn",
    ];
    for (k, v) in obj {
        if !KNOWN_SESSION_KEYS.contains(&k.as_str()) {
            sess.extra.insert(k.clone(), v.clone());
        }
    }
    if sess.provider_session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none() {
        sess.provider_session_id = sess.effective_provider_session_id().map(str::to_string);
    }
    sess
}

fn extract_searchable_text(ev: &Event) -> String {
    // Internal/metadata-only/wake records are excluded from user-facing history search.
    if crate::timeline::is_internal_hidden_event(ev)
        || ev.event_type == EVENT_SEQUENCE_CHECKPOINT_TYPE
    {
        return String::new();
    }
    let mut parts = Vec::new();
    for s in [
        ev.prompt.as_deref(),
        ev.text.as_deref(),
        ev.result_text.as_deref(),
        ev.message.as_deref(),
        ev.output.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !s.trim().is_empty() {
            parts.push(s);
        }
    }
    let handoff_preview = ev
        .extra
        .get("handoff_preview")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let message_body = ev
        .extra
        .get("message_body")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    if let Some(p) = handoff_preview {
        parts.push(p);
    }
    if let Some(b) = message_body {
        if handoff_preview != Some(b) {
            parts.push(b);
        }
    }
    if matches!(ev.event_type.as_str(), "file_uploaded" | "artifact_created") {
        for key in ["file", "artifact"] {
            if let Some(obj) = ev.extra.get(key) {
                for field in ["filename", "name"] {
                    if let Some(fname) = obj.get(field).and_then(|v| v.as_str()) {
                        if !fname.trim().is_empty() {
                            parts.push(fname);
                        }
                    }
                }
            }
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::{Backend, BandwidthMode, TransportKind};

    fn test_profile(id: &str) -> ServerProfile {
        ServerProfile {
            id: id.into(),
            name: id.into(),
            server_url: "http://127.0.0.1:8787".into(),
            quic_addr: None,
            cert_fingerprint_sha256: None,
            access_token: String::new(),
            server_identity: None,
            ssh_host: None,
            hidden: false,
            preferred_transport: TransportKind::default(),
            bandwidth_mode: BandwidthMode::default(),
        }
    }

    #[test]
    fn sqlite_wal_fts5_blob_dedup_outbox_and_collision_merge() {
        let store = LocalStore::open(":memory:").unwrap();
        let s1 = Session {
            id: "sess_1".into(),
            title: "Rust Core Rewrite".into(),
            backend: Backend::Claude,
            created_at: Some("2026-12-04T00:00:00Z".into()),
            latest_agent_event_seq: 5,
            last_read_agent_event_seq: 2,
            ..Default::default()
        };
        store.upsert_session("p1", &s1).unwrap();

        let events = vec![
            Event {
                seq: 1,
                id: "e1".into(),
                session_id: "sess_1".into(),
                event_type: "user_message".into(),
                ts: "2026-12-04T00:00:01Z".into(),
                prompt: Some("Please benchmark QUIC stateful zstd compression".into()),
                ..Default::default()
            },
            Event {
                seq: 2,
                id: "e2".into(),
                session_id: "sess_1".into(),
                event_type: "assistant_message".into(),
                ts: "2026-12-04T00:00:02Z".into(),
                text: Some("Measured 9.4x compression on streaming token deltas.".into()),
                ..Default::default()
            },
        ];
        store.upsert_events("p1", &events).unwrap();

        // FTS5 search hits
        assert_eq!(store.search_event_seqs("p1", "stateful zstd", None, 10).unwrap(), vec![("sess_1".into(), 1)]);
        let hits = store.search_fts("p1", "stateful zstd", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_seq, 1);

        // Content-addressed blob deduplication
        let big = vec![b'A'; 64 * 1024];
        let h1 = store.put_blob(&big, Some("text/plain")).unwrap();
        let h2 = store.put_blob(&big, Some("text/plain")).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(store.get_blob(&h1).unwrap().unwrap(), big);

        // Rewind cleans events + FTS5
        assert_eq!(store.apply_rewind("p1", "sess_1", 1).unwrap(), 1);
        assert_eq!(
            store.load_events_page("p1", "sess_1", None, 20).unwrap().len(),
            1
        );
        assert!(store.search_fts("p1", "9.4x", None, 10).unwrap().is_empty());

        // Namespace merge collision guard
        let conflict = Session {
            id: "sess_1".into(),
            title: "Other".into(),
            backend: Backend::Codex,
            created_at: Some("2026-12-04T01:00:00Z".into()),
            ..Default::default()
        };
        store.upsert_session("p2", &conflict).unwrap();
        let err = store.merge_namespace("p1", "p2").unwrap_err();
        assert!(matches!(err, CacheMergeError::SessionCollision(ids) if ids == vec!["sess_1"]));
    }

    #[test]
    fn startup_alerts_keep_session_and_sequence_order_across_event_types() {
        let store = LocalStore::open(":memory:").unwrap();
        let raised = "emergency_alert_raised";
        let acknowledged = "emergency_alert_acknowledged";
        let events = [
            ("b", 1, raised),
            ("a", 1, raised),
            ("a", 2, "assistant_text"),
            ("a", 3, acknowledged),
        ].map(|(sid, seq, kind)| Event {
            id: format!("{sid}{seq}"),
            session_id: sid.into(),
            seq,
            event_type: kind.into(),
            ..Default::default()
        });
        store.upsert_events("p1", &events).unwrap();
        store.upsert_events("p2", &events).unwrap();
        let alerts = store.load_events_by_types("p1", &[raised, acknowledged]).unwrap();
        assert_eq!(alerts.iter().map(|ev| ev.id.as_str()).collect::<Vec<_>>(), ["a1", "a3", "b1"]);
    }

    #[test]
    fn history_search_can_run_while_the_timeline_reader_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open(dir.path().join("search.db").to_str().unwrap()).unwrap();
        store.upsert_events("p1", &[Event {
            id: "e1".into(),
            seq: 1,
            session_id: "s1".into(),
            event_type: "assistant_text".into(),
            text: Some("Fix 延迟问题 in SearchPicker".into()),
            ..Default::default()
        }]).unwrap();

        std::thread::scope(|scope| {
            let timeline = store.reader();
            let (tx, rx) = std::sync::mpsc::channel();
            let db = &store;
            scope.spawn(move || {
                let hits = db.search_event_seqs("p1", "延迟", None, 40).unwrap();
                let (session, seq) = &hits[0];
                let events = db.load_events_by_seqs("p1", session, &[*seq]).unwrap();
                let _ = tx.send(events);
            });
            let result = rx.recv_timeout(std::time::Duration::from_secs(2));
            drop(timeline);
            assert_eq!(result.expect("blocked by timeline reader")[0].id, "e1");
        });
    }

    #[test]
    fn sqlite_hardening_permissions_symlink_and_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let nested_parent = dir.path().join("private_dir").join("nested");
        let db_path = nested_parent.join("store.sqlite3");

        let store = LocalStore::open(db_path.to_str().unwrap()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let parent_mode = std::fs::metadata(&nested_parent).unwrap().permissions().mode() & 0o777;
            assert_eq!(parent_mode, 0o700);
            let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        // Verify PRAGMAs on both write and read connections.
        {
            let conn = store.conn.lock();
            let trusted: i64 = conn
                .query_row("PRAGMA trusted_schema", [], |r| r.get(0))
                .unwrap();
            assert_eq!(trusted, 0);
            let sync_mode: i64 = conn
                .query_row("PRAGMA synchronous", [], |r| r.get(0))
                .unwrap();
            assert_eq!(sync_mode, 2); // FULL = 2
            let journal: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(journal.to_ascii_lowercase(), "wal");
        }
        for rc in [&store.read_conn, &store.search_conn] {
            let rc = rc.as_ref().unwrap().lock();
            let trusted: i64 = rc
                .query_row("PRAGMA trusted_schema", [], |r| r.get(0))
                .unwrap();
            assert_eq!(trusted, 0);
            let query_only: i64 = rc
                .query_row("PRAGMA query_only", [], |r| r.get(0))
                .unwrap();
            assert_eq!(query_only, 1);
        }

        // Verify FTS5 reads work through `read_conn` under `trusted_schema = OFF`.
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s1".into(),
                    title: "Hardened".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_events(
                "p1",
                &[Event {
                    seq: 1,
                    id: "e1".into(),
                    session_id: "s1".into(),
                    event_type: "user_message".into(),
                    ts: "2026-12-05T00:00:00Z".into(),
                    prompt: Some("hardened sqlite fts query".into()),
                    ..Default::default()
                }],
            )
            .unwrap();
        let hits = store.search_fts("p1", "hardened", Some("s1"), 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_id, "e1");

        // Reject symlink targets before opening.
        #[cfg(unix)]
        {
            let link_path = dir.path().join("db_link.sqlite3");
            std::os::unix::fs::symlink(&db_path, &link_path).unwrap();
            assert!(LocalStore::open(link_path.to_str().unwrap()).is_err());

            let dangling_link = dir.path().join("dangling.sqlite3");
            std::os::unix::fs::symlink(dir.path().join("nonexistent.sqlite3"), &dangling_link)
                .unwrap();
            assert!(LocalStore::open(dangling_link.to_str().unwrap()).is_err());
        }
    }

    #[test]
    fn failed_session_reconciliation_and_tombstone_writes_rollback() {
        let store = LocalStore::open(":memory:").unwrap();
        let old = Session { id: "old".into(), ..Default::default() };
        let new = Session { id: "new".into(), ..Default::default() };
        store.upsert_session("server", &old).unwrap();
        store.conn.lock().execute_batch(
            "CREATE TRIGGER fail_delete BEFORE DELETE ON sessions
             BEGIN SELECT RAISE(ABORT, 'test deletion failure'); END;",
        ).unwrap();
        assert!(store.reconcile_sessions("server", &[new], &[old.id.clone()]).is_err());
        assert!(store.get_session("server", "new").unwrap().is_none());
        store.conn.lock().execute_batch(
            "DROP TRIGGER fail_delete;
             CREATE TRIGGER fail_tombstone BEFORE INSERT ON deleted_sessions
             BEGIN SELECT RAISE(ABORT, 'test tombstone failure'); END;",
        ).unwrap();
        assert!(store.delete_session_with_tombstone("server", "old", 5).is_err());
        assert!(store.get_session("server", "old").unwrap().is_some());
        assert!(store.list_deleted_sessions_since("server", 0).unwrap().is_empty());
        assert_eq!(store.get_pref("server", "global_lsn").unwrap(), None);
    }

    #[test]
    fn deleted_sessions_tombstones_persist_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("tombstones.sqlite3");
        {
            let store = LocalStore::open(db_path.to_str().unwrap()).unwrap();
            store.record_deleted_session("p1", "s_a", 5).unwrap();
            store.record_deleted_session("p1", "s_b", 10).unwrap();
            store.record_deleted_session("p1", "s_c", 15).unwrap();
            // Upsert updates existing tombstone LSN
            store.record_deleted_session("p1", "s_a", 20).unwrap();
            store.record_deleted_session("p2", "s_other", 12).unwrap();
        }
        let reopened = LocalStore::open(db_path.to_str().unwrap()).unwrap();
        assert_eq!(
            reopened.list_deleted_sessions_since("p1", 0).unwrap(),
            vec!["s_b", "s_c", "s_a"]
        );
        assert_eq!(
            reopened.list_deleted_sessions_since("p1", 10).unwrap(),
            vec!["s_c", "s_a"]
        );
        assert!(reopened.list_deleted_sessions_since("p1", 20).unwrap().is_empty());
    }

    #[test]
    fn preferences_lifecycle_and_delete_profile_cleanup() {
        let store = LocalStore::open(":memory:").unwrap();
        store.upsert_profile(&test_profile("p1")).unwrap();
        store.set_pref("p1", "draft:s1", "hello").unwrap();
        store.set_pref("p1", "draft:s2", "world").unwrap();
        store.set_pref("p1", "DRAFT:s3", "upper").unwrap();
        store.set_pref("p1", "folder_order", "[\"A\"]").unwrap();
        store.set_pref("p1", "pct_%_key", "wild").unwrap();
        store.set_pref("p1", "pct_x_key", "not_wild").unwrap();
        store.set_pref("p2", "draft:s1", "other_scope").unwrap();
        store.record_deleted_session("p1", "s_del", 7).unwrap();

        store.delete_pref("p1", "folder_order").unwrap();
        assert_eq!(store.get_pref("p1", "folder_order").unwrap(), None);

        // Prefix delete is exact & wildcard-safe (does not match DRAFT: or treat %/_ as LIKE wildcards).
        assert_eq!(store.delete_pref_prefix("p1", "draft:").unwrap(), 2);
        assert_eq!(store.get_pref("p1", "draft:s1").unwrap(), None);
        assert_eq!(store.get_pref("p1", "DRAFT:s3").unwrap().as_deref(), Some("upper"));
        assert_eq!(store.delete_pref_prefix("p1", "pct_%_").unwrap(), 1);
        assert_eq!(store.get_pref("p1", "pct_x_key").unwrap().as_deref(), Some("not_wild"));
        assert_eq!(store.get_pref("p2", "draft:s1").unwrap().as_deref(), Some("other_scope"));

        // delete_profile clears preferences under scope=p1 and deleted_sessions for p1.
        store.delete_profile("p1").unwrap();
        assert_eq!(store.get_pref("p1", "DRAFT:s3").unwrap(), None);
        assert_eq!(store.get_pref("p1", "pct_x_key").unwrap(), None);
        assert!(store.list_deleted_sessions_since("p1", 0).unwrap().is_empty());
        assert_eq!(store.get_pref("p2", "draft:s1").unwrap().as_deref(), Some("other_scope"));
    }

    #[test]
    fn set_profile_lsn_downward_reset_and_rewind_safe_upsert_session() {
        let store = LocalStore::open(":memory:").unwrap();
        store.upsert_profile(&test_profile("p1")).unwrap();
        store.set_profile_lsn("p1", 100).unwrap();
        assert_eq!(store.get_profile_lsn("p1").unwrap(), 100);
        store.set_profile_lsn("p1", 12).unwrap();
        assert_eq!(store.get_profile_lsn("p1").unwrap(), 12);
        store.set_profile_lsn("p1", 0).unwrap();
        assert_eq!(store.get_profile_lsn("p1").unwrap(), 0);

        // Rewind-safe upsert_session lowers both JSON and SQL column values.
        let mut s = Session {
            id: "s1".into(),
            title: "Rewind".into(),
            latest_event_seq: 10,
            latest_agent_event_seq: 8,
            ..Default::default()
        };
        store.upsert_session("p1", &s).unwrap();
        s.latest_event_seq = 3;
        s.latest_agent_event_seq = 2;
        store.upsert_session("p1", &s).unwrap();

        let (col_latest, col_agent): (i64, i64) = store
            .conn
            .lock()
            .query_row(
                "SELECT latest_event_seq, latest_agent_event_seq FROM sessions WHERE profile_id = 'p1' AND id = 's1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((col_latest, col_agent), (3, 2));
    }

    #[test]
    fn delete_session_checked_cascades_all_dependent_tables() {
        let store = LocalStore::open(":memory:").unwrap();
        for sid in ["s1", "s2"] {
            store
                .upsert_session(
                    "p1",
                    &Session {
                        id: sid.into(),
                        title: sid.into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_events(
                    "p1",
                    &[Event {
                        seq: 1,
                        id: format!("e_{sid}"),
                        session_id: sid.into(),
                        event_type: "user_message".into(),
                        ts: "2026-12-05T00:00:00Z".into(),
                        prompt: Some(format!("cascade_{sid}")),
                        ..Default::default()
                    }],
                )
                .unwrap();
            store
                .replace_queued_turns(
                    "p1",
                    sid,
                    &[QueuedTurn {
                        id: format!("q_{sid}"),
                        session_id: sid.into(),
                        prompt: "queued".into(),
                        position: 0,
                        ..Default::default()
                    }],
                )
                .unwrap();
            store
                .upsert_pin(
                    "p1",
                    &PinnedItem {
                        id: format!("pin_{sid}"),
                        session_id: sid.into(),
                        event_seq: 1,
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_file(
                    "p1",
                    &AgentFile {
                        id: format!("file_{sid}"),
                        session_id: sid.into(),
                        name: "a.txt".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_job(
                    "p1",
                    &Job {
                        id: format!("job_{sid}"),
                        session_id: sid.into(),
                        title: "J".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_canvas(
                    "p1",
                    &CanvasSummary {
                        id: Some(format!("cv_{sid}")),
                        session_id: Some(sid.into()),
                        name: "c".into(),
                        ..Default::default()
                    },
                )
                .unwrap();
            store
                .upsert_side_chat(
                    "p1",
                    &SideChatThread {
                        id: format!("sc_{sid}"),
                        parent_session_id: sid.into(),
                        anchor_event_seq: Some(1),
                        canvas_id: None,
                        question: "Q".into(),
                        answer: None,
                        status: "completed".into(),
                        created_at: "2026-12-05T00:00:00Z".into(),
                    },
                )
                .unwrap();
            store
                .enqueue_outbox(&OutboxItem {
                    client_request_id: format!("req_{sid}"),
                    profile_id: "p1".into(),
                    session_id: sid.into(),
                    action: "send_turn".into(),
                    payload_json: "{}".into(),
                    created_at: "2026-12-05T00:00:00Z".into(),
                    attempts: 0,
                    last_error: None,
                })
                .unwrap();
            store.record_deleted_session("p1", sid, 10).unwrap();
        }

        assert!(store.delete_session_checked("p1", "s1").unwrap());
        assert!(!store.delete_session_checked("p1", "s1").unwrap());

        assert!(store.get_session("p1", "s1").unwrap().is_none());
        assert!(store.load_events_page("p1", "s1", None, 10).unwrap().is_empty());
        assert!(store.search_fts("p1", "cascade_s1", None, 10).unwrap().is_empty());
        assert!(store.list_queued_turns("p1", "s1").unwrap().is_empty());
        assert!(store.list_pins("p1", "s1").unwrap().is_empty());
        assert!(store.list_files("p1", "s1").unwrap().is_empty());
        assert_eq!(store.list_jobs("p1").unwrap().len(), 1);
        assert_eq!(store.list_jobs("p1").unwrap()[0].session_id, "s2");
        assert!(store.list_canvases("p1", "s1").unwrap().is_empty());
        assert!(store.list_side_chats("p1", "s1").unwrap().is_empty());
        assert_eq!(store.list_outbox("p1").unwrap().len(), 1);
        assert_eq!(store.list_outbox("p1").unwrap()[0].session_id, "s2");
        assert_eq!(store.list_deleted_sessions_since("p1", 0).unwrap(), vec!["s2"]);
        // Sibling s2 remains intact across all tables.
        assert!(store.get_session("p1", "s2").unwrap().is_some());
        assert_eq!(store.list_canvases("p1", "s2").unwrap().len(), 1);
        assert_eq!(store.list_side_chats("p1", "s2").unwrap().len(), 1);
    }

    #[test]
    fn upsert_events_cleans_stale_fts5_on_empty_or_redacted_overwrite() {
        let store = LocalStore::open(":memory:").unwrap();
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s1".into(),
                    title: "Redaction".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_events(
                "p1",
                &[
                    Event {
                        seq: 1,
                        id: "e1".into(),
                        session_id: "s1".into(),
                        event_type: "assistant_message".into(),
                        ts: "2026-12-05T00:00:01Z".into(),
                        text: Some("classified_alpha_secret".into()),
                        ..Default::default()
                    },
                    Event {
                        seq: 2,
                        id: "e2".into(),
                        session_id: "s1".into(),
                        event_type: "assistant_message".into(),
                        ts: "2026-12-05T00:00:02Z".into(),
                        text: Some("classified_beta_secret".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        assert_eq!(store.search_fts("p1", "classified_alpha_secret", Some("s1"), 10).unwrap().len(), 1);
        assert_eq!(store.search_fts("p1", "classified_beta_secret", Some("s1"), 10).unwrap().len(), 1);

        // Overwrite seq 1 with empty text and seq 2 with metadata_only = true.
        store
            .upsert_events(
                "p1",
                &[
                    Event {
                        seq: 1,
                        id: "e1".into(),
                        session_id: "s1".into(),
                        event_type: "assistant_message".into(),
                        ts: "2026-12-05T00:00:01Z".into(),
                        text: None,
                        ..Default::default()
                    },
                    Event {
                        seq: 2,
                        id: "e2".into(),
                        session_id: "s1".into(),
                        event_type: "assistant_message".into(),
                        ts: "2026-12-05T00:00:02Z".into(),
                        text: Some("classified_beta_secret".into()),
                        metadata_only: true,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        assert!(store.search_fts("p1", "classified_alpha_secret", Some("s1"), 10).unwrap().is_empty());
        assert!(store.search_fts("p1", "classified_beta_secret", Some("s1"), 10).unwrap().is_empty());
    }

    #[test]
    fn append_event_tx_and_rewind_checkpoint_never_reuse_seq() {
        let store = LocalStore::open(":memory:").unwrap();
        store
            .upsert_session(
                "server",
                &Session {
                    id: "s1".into(),
                    title: "Checkpoint".into(),
                    backend: Backend::Claude,
                    ..Default::default()
                },
            )
            .unwrap();

        for i in 1..=3u64 {
            let (ev, sess) = store
                .append_event_tx(
                    "server",
                    "s1",
                    Event {
                        event_type: "assistant_message".into(),
                        text: Some(format!("turn_{i}")),
                        ..Default::default()
                    },
                    10 + i,
                    |s, e| {
                        s.latest_agent_event_seq = e.seq;
                    },
                )
                .unwrap();
            assert_eq!(ev.seq, i as i64);
            assert_eq!(sess.latest_event_seq, i as i64);
            assert_eq!(sess.latest_agent_event_seq, i as i64);
            assert_eq!(
                store.get_pref("server", "global_lsn").unwrap().as_deref(),
                Some((10 + i).to_string().as_str())
            );
        }

        // Rewind to seq 1: removes 2 visible events, keeps checkpoint at seq 3.
        assert_eq!(store.apply_rewind("server", "s1", 1).unwrap(), 2);
        assert_eq!(store.max_local_event_seq("server", "s1").unwrap(), 1);
        assert_eq!(store.max_allocated_event_seq("server", "s1").unwrap(), 3);
        assert_eq!(store.count_events_window("server", "s1", 0, None).unwrap(), 1);
        assert_eq!(store.load_events_page("server", "s1", None, 20).unwrap().len(), 1);
        assert_eq!(store.load_events_page_raw_json("server", "s1", None, 20).unwrap().len(), 1);
        assert!(store.load_events_after("server", "s1", 1, 20).unwrap().is_empty());
        assert!(store.load_events_window("server", "s1", 1, Some(10), 20).unwrap().is_empty());
        assert_eq!(store.load_events_range_asc("server", "s1", None).unwrap().len(), 1);

        // Second rewind to seq 0: deletes 1 visible event, still preserves high-water mark 3.
        assert_eq!(store.apply_rewind("server", "s1", 0).unwrap(), 1);
        assert_eq!(store.max_local_event_seq("server", "s1").unwrap(), 0);
        assert_eq!(store.max_allocated_event_seq("server", "s1").unwrap(), 3);

        // Next append allocates seq 4 (never reusing 1, 2, or 3).
        let (ev4, sess4) = store
            .append_event_tx(
                "server",
                "s1",
                Event {
                    event_type: "user_message".into(),
                    prompt: Some("after rewind".into()),
                    ..Default::default()
                },
                20,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(ev4.seq, 4);
        assert_eq!(sess4.latest_event_seq, 4);
        let visible = store.load_events_page("server", "s1", None, 20).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].seq, 4);
    }

    #[test]
    fn windowed_ascending_queries_and_clamp_limit_safety() {
        assert_eq!(clamp_limit(0, 100), 1);
        assert_eq!(clamp_limit(usize::MAX, 10_000), 10_000);
        assert_eq!(clamp_limit(42, 100), 42);

        let store = LocalStore::open(":memory:").unwrap();
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s1".into(),
                    title: "Window".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let events: Vec<Event> = (1..=10)
            .map(|i| Event {
                seq: i,
                id: format!("e{i}"),
                session_id: "s1".into(),
                event_type: "assistant_message".into(),
                ts: format!("2026-12-05T00:00:{i:02}Z"),
                text: Some(format!("window_item_{i}")),
                ..Default::default()
            })
            .collect();
        store.upsert_events("p1", &events).unwrap();

        // Both after_seq > 0 and before_seq = Some(...) simultaneously.
        let win = store.load_events_window("p1", "s1", 2, Some(8), 3).unwrap();
        let seqs: Vec<i64> = win.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4, 5]);
        assert_eq!(store.count_events_window("p1", "s1", 2, Some(8)).unwrap(), 5);

        // Full ascending range + capped ascending range.
        let all_asc = store.load_events_range_asc("p1", "s1", None).unwrap();
        assert_eq!(all_asc.iter().map(|e| e.seq).collect::<Vec<_>>(), (1..=10).collect::<Vec<_>>());
        let cap_asc = store.load_events_range_asc("p1", "s1", Some(4)).unwrap();
        assert_eq!(cap_asc.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4]);

        // usize::MAX limit must clamp safely without wrapping negative in SQLite.
        assert_eq!(store.load_events_page("p1", "s1", None, usize::MAX).unwrap().len(), 10);
        assert_eq!(store.load_events_page_raw_json("p1", "s1", None, usize::MAX).unwrap().len(), 10);
        assert_eq!(store.load_events_after("p1", "s1", 0, usize::MAX).unwrap().len(), 10);
        assert_eq!(store.load_events_window("p1", "s1", 1, Some(10), usize::MAX).unwrap().len(), 8);
        assert!(!store.search_fts("p1", "window_item", None, usize::MAX).unwrap().is_empty());
    }

    #[test]
    fn blob_metadata_helpers_and_search_hit_wire_dto() {
        let store = LocalStore::open(":memory:").unwrap();
        let sha = store.put_blob(b"png-bytes-123", Some("image/png")).unwrap();
        assert_eq!(
            store.get_blob_with_mime(&sha).unwrap(),
            Some((b"png-bytes-123".to_vec(), Some("image/png".to_string())))
        );
        assert_eq!(
            store.head_blob(&sha).unwrap(),
            Some((13, Some("image/png".to_string())))
        );
        assert_eq!(store.head_blob("deadbeef").unwrap(), None);
        assert_eq!(store.get_blob_with_mime("deadbeef").unwrap(), None);

        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s1".into(),
                    title: "Wire DTO".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_events(
                "p1",
                &[Event {
                    seq: 7,
                    id: "evt_7".into(),
                    session_id: "s1".into(),
                    event_type: "assistant_message".into(),
                    ts: "2026-12-05T12:34:56Z".into(),
                    text: Some("wire_protocol_match".into()),
                    ..Default::default()
                }],
            )
            .unwrap();
        let hits = store.search_fts("p1", "wire_protocol_match", Some("s1"), 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].event_seq, 7);
        assert_eq!(hits[0].seq, 7);
        assert_eq!(hits[0].event_id, "evt_7");
        assert_eq!(hits[0].ts, "2026-12-05T12:34:56Z");
        assert_eq!(hits[0].role, "assistant");
        assert_eq!(hits[0].match_count, 1);
    }

    #[test]
    fn upsert_events_prunes_rows_and_fts_covered_by_history_rewound_tombstone() {
        let store = LocalStore::open(":memory:").unwrap();
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s1".into(),
                    title: "Rewind Sync".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_events(
                "p1",
                &[
                    Event {
                        seq: 1,
                        id: "e1".into(),
                        session_id: "s1".into(),
                        event_type: "turn_started".into(),
                        prompt: Some("keep_prompt_alpha".into()),
                        ..Default::default()
                    },
                    Event {
                        seq: 2,
                        id: "e2".into(),
                        session_id: "s1".into(),
                        event_type: "turn_started".into(),
                        prompt: Some("reverted_prompt_beta".into()),
                        ..Default::default()
                    },
                    Event {
                        seq: 3,
                        id: "e3".into(),
                        session_id: "s1".into(),
                        event_type: "assistant_text".into(),
                        text: Some("reverted_reply_beta".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();

        let mut tomb = Event {
            seq: 4,
            id: "e4".into(),
            session_id: "s1".into(),
            event_type: "history_rewound".into(),
            ..Default::default()
        };
        tomb.extra.insert("from_seq".into(), serde_json::json!(2));
        tomb.extra.insert("through_seq".into(), serde_json::json!(3));
        let replacement = Event {
            seq: 5,
            id: "e5".into(),
            session_id: "s1".into(),
            event_type: "turn_started".into(),
            prompt: Some("replacement_prompt_gamma".into()),
            ..Default::default()
        };
        store.upsert_events("p1", &[tomb, replacement]).unwrap();

        let page = store.load_events_range_asc("p1", "s1", None).unwrap();
        let seqs: Vec<i64> = page.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 4, 5], "reverted seqs 2..=3 must be deleted on sync");
        assert!(store.search_fts("p1", "reverted_prompt_beta", Some("s1"), 10).unwrap().is_empty());
        assert_eq!(store.search_fts("p1", "replacement_prompt_gamma", Some("s1"), 10).unwrap().len(), 1);

        // A stale backfill page carrying seq 2 must not resurrect the rewound turn.
        store
            .upsert_events(
                "p1",
                &[Event {
                    seq: 2,
                    id: "e2_stale".into(),
                    session_id: "s1".into(),
                    event_type: "turn_started".into(),
                    prompt: Some("reverted_prompt_beta".into()),
                    ..Default::default()
                }],
            )
            .unwrap();
        let page2 = store.load_events_range_asc("p1", "s1", None).unwrap();
        assert_eq!(page2.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 4, 5]);
    }

    #[test]
    fn merge_namespace_dedups_fts_and_migrates_prefs_and_lsn() {
        let store = LocalStore::open(":memory:").unwrap();
        for (pid, lsn) in [("p1", 88u64), ("p2", 12u64)] {
            store.upsert_profile(&test_profile(pid)).unwrap();
            store.set_profile_lsn(pid, lsn).unwrap();
        }

        let shared = Session {
            id: "s_shared".into(),
            title: "Shared".into(),
            backend: Backend::Claude,
            created_at: Some("2026-12-05T00:00:00Z".into()),
            ..Default::default()
        };
        store.upsert_session("p1", &shared).unwrap();
        store.upsert_session("p2", &shared).unwrap();
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s_only_p1".into(),
                    title: "Only P1".into(),
                    backend: Backend::Codex,
                    created_at: Some("2026-12-05T01:00:00Z".into()),
                    ..Default::default()
                },
            )
            .unwrap();

        let dup_ev = Event {
            seq: 1,
            id: "e1".into(),
            session_id: "s_shared".into(),
            event_type: "user_message".into(),
            ts: "2026-12-05T00:00:01Z".into(),
            prompt: Some("dedup_needle_common".into()),
            ..Default::default()
        };
        store.upsert_events("p1", &[dup_ev.clone()]).unwrap();
        store.upsert_events("p2", &[dup_ev]).unwrap();
        store
            .upsert_events(
                "p1",
                &[
                    Event {
                        seq: 2,
                        id: "e2".into(),
                        session_id: "s_shared".into(),
                        event_type: "assistant_message".into(),
                        ts: "2026-12-05T00:00:02Z".into(),
                        text: Some("only_from_source_seq2".into()),
                        ..Default::default()
                    },
                    Event {
                        seq: 1,
                        id: "e3".into(),
                        session_id: "s_only_p1".into(),
                        event_type: "user_message".into(),
                        ts: "2026-12-05T01:00:01Z".into(),
                        prompt: Some("unique_p1_message".into()),
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        store.set_pref("p1", "only_p1_pref", "v1").unwrap();
        store.set_pref("p1", "shared_pref", "from_p1").unwrap();
        store.set_pref("p2", "shared_pref", "from_p2").unwrap();

        let summary = store.merge_namespace("p1", "p2").unwrap();
        assert_eq!(summary.session_count, 2);
        // No duplicate FTS5 rows for the overlapping event!
        assert_eq!(
            store.search_fts("p2", "dedup_needle_common", Some("s_shared"), 10).unwrap().len(),
            1
        );
        assert_eq!(
            store.search_fts("p2", "only_from_source_seq2", Some("s_shared"), 10).unwrap().len(),
            1
        );
        assert_eq!(
            store.search_fts("p2", "unique_p1_message", Some("s_only_p1"), 10).unwrap().len(),
            1
        );
        assert!(store.search_fts("p1", "dedup_needle_common", None, 10).unwrap().is_empty());

        // Preferences and global_lsn migrated cleanly.
        assert_eq!(store.get_pref("p2", "only_p1_pref").unwrap().as_deref(), Some("v1"));
        assert_eq!(store.get_pref("p2", "shared_pref").unwrap().as_deref(), Some("from_p2"));
        assert_eq!(store.get_pref("p1", "only_p1_pref").unwrap(), None);
        assert_eq!(store.get_profile_lsn("p2").unwrap(), 88);

        // Self-merge is a safe no-op.
        let self_summary = store.merge_namespace("p2", "p2").unwrap();
        assert_eq!(self_summary.session_count, 2);
    }

    #[test]
    fn python_codex_thread_status_keeps_the_provider_and_read_cursor() {
        let value = serde_json::json!({
            "id": "sess_import", "backend": "codex", "codex_provider": "openai",
            "last_read_agent_event_at": "2026-01-01T01:02:03Z",
            "codex_thread_status": { "type": "idle" }
        });
        let s = deserialize_legacy_session("sess_import", &value);
        assert_eq!(s.codex_thread_status.as_deref(), Some("idle"));
        assert_eq!(s.codex_provider.as_deref(), Some("openai"));
        assert_eq!(s.last_read_agent_event_at.as_deref(), Some("2026-01-01T01:02:03Z"));
    }

    #[test]
    fn import_legacy_state_dir_fail_closed_graceful_complete_and_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();

        // 1. Fail-closed on corrupt sessions.json (and does NOT poison idempotent sentinel).
        std::fs::write(state_dir.join("sessions.json"), "{ not valid json").unwrap();
        let store = LocalStore::open(":memory:").unwrap();
        assert!(store.import_legacy_state_dir("server", state_dir).is_err());

        // 2. Write valid legacy state dir including a session needing field-by-field fallback,
        //    server-identity, jobs.json, pins.json, files/*/meta.json, checkpoint & large output.
        let sessions_json = serde_json::json!({
            "s1": {
                "id": "s1",
                "title": "Legacy Graceful",
                "folder": "Research",
                "cwd": "/workspace/demo",
                "backend": "Codex",
                "model": "gpt-5",
                "effort": "high",
                "pinned": true,
                "archived": false,
                "latest_event_seq": 2,
                "goal": "unparseable_legacy_goal_string",
                "codex_thread_id": "thread_legacy_1",
                "custom_meta": "keep_me"
            },
            "s2": {
                "id": "s2",
                "title": "To Be Deleted",
                "backend": "claude",
                "claude_session_id": "4c841ea8-d82d-4fc3-bff0-4f6f3168602d"
            }
        });
        std::fs::write(
            state_dir.join("sessions.json"),
            serde_json::to_string_pretty(&sessions_json).unwrap(),
        )
        .unwrap();
        std::fs::write(state_dir.join("server-identity"), "srv_legacy_ident_999\n").unwrap();
        std::fs::write(
            state_dir.join("jobs.json"),
            serde_json::json!({
                "job_1": {
                    "session_id": "s1",
                    "title": "Nightly",
                    "prompt": "Check status",
                    "enabled": true
                }
            })
            .to_string(),
        )
        .unwrap();

        let s1_dir = state_dir.join("sessions").join("s1");
        std::fs::create_dir_all(s1_dir.join("files").join("file_1")).unwrap();
        std::fs::write(
            s1_dir.join("pins.json"),
            serde_json::json!({
                "pins": [
                    { "id": "message:e1", "eventId": "e1", "event_seq": 1, "title": "Pinned msg" }
                ]
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            s1_dir.join("files").join("file_1").join("meta.json"),
            serde_json::json!({
                "filename": "report.pdf",
                "content_type": "application/pdf",
                "size": 1234
            })
            .to_string(),
        )
        .unwrap();

        let big_output = "Z".repeat(20 * 1024);
        let events_jsonl = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({
                "seq": 1,
                "id": "e1",
                "type": "user_message",
                "ts": "2026-12-05T00:00:01Z",
                "prompt": "Run legacy tool"
            }),
            serde_json::json!({
                "seq": 2,
                "id": "e2",
                "type": "tool_result",
                "ts": "2026-12-05T00:00:02Z",
                "output": big_output
            }),
            serde_json::json!({
                "seq": 10,
                "id": "evt_cp_10",
                "type": "_event_sequence_checkpoint",
                "ts": "2026-12-05T00:00:03Z"
            }),
        );
        std::fs::write(s1_dir.join("events.jsonl"), events_jsonl).unwrap();

        let (imported_s, imported_e) = store.import_legacy_state_dir("server", state_dir).unwrap();
        assert_eq!(imported_s, 2);
        assert_eq!(imported_e, 3);

        // Verify graceful fallback preserved all session fields & extra metadata.
        let mut s1 = store.get_session("server", "s1").unwrap().unwrap();
        assert_eq!(s1.title, "Legacy Graceful");
        assert_eq!(s1.folder.as_deref(), Some("Research"));
        assert_eq!(s1.cwd.as_deref(), Some("/workspace/demo"));
        assert_eq!(s1.backend, Backend::Codex);
        assert_eq!(s1.model.as_deref(), Some("gpt-5"));
        assert_eq!(s1.effort.as_deref(), Some("high"));
        assert!(s1.pinned);
        assert!(!s1.archived);
        assert_eq!(s1.provider_session_id.as_deref(), Some("thread_legacy_1"));
        assert_eq!(s1.latest_event_seq, 2);
        assert_eq!(s1.extra.get("custom_meta").and_then(|v| v.as_str()), Some("keep_me"));
        let s2 = store.get_session("server", "s2").unwrap().unwrap();
        assert_eq!(s2.provider_session_id.as_deref(), Some("4c841ea8-d82d-4fc3-bff0-4f6f3168602d"));

        // Verify server-identity, jobs, pins, files imported.
        assert_eq!(
            store.get_pref("server", "identity").unwrap().as_deref(),
            Some("srv_legacy_ident_999")
        );
        assert_eq!(store.list_jobs("server").unwrap().len(), 1);
        assert_eq!(store.list_jobs("server").unwrap()[0].id, "job_1");
        assert_eq!(store.list_pins("server", "s1").unwrap().len(), 1);
        assert_eq!(store.list_files("server", "s1").unwrap().len(), 1);
        assert_eq!(store.list_files("server", "s1").unwrap()[0].id, "file_1");

        // Verify large `ev.output` was NOT destructively stripped AND checkpoint never leaks
        // while keeping high-water mark at 10.
        let visible = store.load_events_page("server", "s1", None, 20).unwrap();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[1].output.as_deref().map(str::len), Some(20 * 1024));
        assert!(visible[1].output_blob.is_some());
        assert_eq!(store.max_local_event_seq("server", "s1").unwrap(), 2);
        assert_eq!(store.max_allocated_event_seq("server", "s1").unwrap(), 10);

        let (next_ev, _) = store
            .append_event_tx(
                "server",
                "s1",
                Event {
                    event_type: "assistant_message".into(),
                    text: Some("post-import".into()),
                    ..Default::default()
                },
                5,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(next_ev.seq, 11);

        // 3. Idempotent sentinel: live edits & deletions survive repeated import calls!
        s1.title = "Edited Live".into();
        store.upsert_session("server", &s1).unwrap();
        store.delete_session("server", "s2").unwrap();
        let (again_s, again_e) = store.import_legacy_state_dir("server", state_dir).unwrap();
        assert_eq!((again_s, again_e), (0, 0));
        assert_eq!(
            store.get_session("server", "s1").unwrap().unwrap().title,
            "Edited Live"
        );
        assert!(store.get_session("server", "s2").unwrap().is_none());
    }

    #[test]
    fn import_legacy_preserves_sequence_checkpoint_covered_by_history_rewound() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();
        let db_path = state_dir.join("v2.sqlite3");
        let store = LocalStore::open(db_path.to_str().unwrap()).unwrap();

        std::fs::write(
            state_dir.join("sessions.json"),
            serde_json::json!({
                "s_rewound": {
                    "id": "s_rewound",
                    "title": "Rewound Chat",
                    "backend": "claude",
                    "latest_event_seq": 82
                }
            })
            .to_string(),
        )
        .unwrap();
        let s_dir = state_dir.join("sessions").join("s_rewound");
        std::fs::create_dir_all(&s_dir).unwrap();
        let events_jsonl = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({
                "seq": 74,
                "id": "evt_74",
                "session_id": "s_rewound",
                "type": "assistant_message",
                "ts": "2026-11-06T16:29:00Z",
                "text": "before rewind"
            }),
            serde_json::json!({
                "seq": 81,
                "id": "evt_checkpoint_81",
                "session_id": "s_rewound",
                "type": "_event_sequence_checkpoint",
                "ts": "2026-11-06T16:29:24Z",
                "server_internal": true
            }),
            serde_json::json!({
                "seq": 82,
                "id": "evt_rewound_82",
                "session_id": "s_rewound",
                "type": "history_rewound",
                "ts": "2026-11-06T16:29:24Z",
                "from_seq": 75,
                "through_seq": 81,
                "removed_events": 7
            })
        );
        std::fs::write(s_dir.join("events.jsonl"), events_jsonl).unwrap();

        let (imported_s, imported_e) = store.import_legacy_state_dir("server", state_dir).unwrap();
        assert_eq!(imported_s, 1);
        assert_eq!(imported_e, 3);

        // Checkpoint row at seq 81 must exist in SQLite events table while staying hidden from visible pages.
        let conn = store.conn.lock();
        let cp_type: Option<String> = conn
            .query_row(
                "SELECT event_type FROM events WHERE profile_id = 'server' AND session_id = 's_rewound' AND seq = 81",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        drop(conn);
        assert_eq!(cp_type.as_deref(), Some("_event_sequence_checkpoint"));
        let visible = store.load_events_page("server", "s_rewound", None, 20).unwrap();
        assert_eq!(visible.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![74, 82]);
    }

    #[test]
    fn fts_search_indexes_dm_preview_and_body_while_skipping_hidden_wake_turns() {
        let store = LocalStore::open(":memory:").unwrap();
        store
            .upsert_session(
                "p1",
                &Session {
                    id: "s_dm".into(),
                    title: "DM Search".into(),
                    backend: Backend::Claude,
                    ..Default::default()
                },
            )
            .unwrap();

        let mut dm_ev = Event {
            seq: 1,
            id: "ev_dm_1".into(),
            session_id: "s_dm".into(),
            event_type: "chat_conversation_message_received".into(),
            ts: "2026-12-09T02:00:00Z".into(),
            message: Some("Agent mail stored in the chat inbox.".into()),
            ..Default::default()
        };
        dm_ev
            .extra
            .insert("handoff_preview".into(), serde_json::json!("Quantum checkpoint alpha"));
        dm_ev
            .extra
            .insert("message_body".into(), serde_json::json!("Detailed hyperdrive diagnostics"));

        let wake_ev = Event {
            seq: 2,
            id: "ev_wake_2".into(),
            session_id: "s_dm".into(),
            event_type: "turn_started".into(),
            ts: "2026-12-09T02:00:01Z".into(),
            purpose: Some("chat_mailbox_wake".into()),
            prompt: Some("SecretWakeToken999".into()),
            ..Default::default()
        };
        let digest_ev = Event {
            seq: 3,
            id: "ev_digest_3".into(),
            session_id: "s_dm".into(),
            event_type: "turn_started".into(),
            ts: "2026-12-09T02:00:02Z".into(),
            purpose: Some("handoff_digest_delivery".into()),
            prompt: Some("SecretDigestToken888".into()),
            ..Default::default()
        };

        store.upsert_events("p1", &[dm_ev, wake_ev, digest_ev]).unwrap();

        let preview_hits = store.search_fts("p1", "Quantum", None, 10).unwrap();
        assert_eq!(preview_hits.len(), 1);
        assert_eq!(preview_hits[0].event_seq, 1);

        let body_hits = store.search_fts("p1", "hyperdrive", None, 10).unwrap();
        assert_eq!(body_hits.len(), 1);
        assert_eq!(body_hits[0].event_seq, 1);

        assert!(store
            .search_fts("p1", "SecretWakeToken999", None, 10)
            .unwrap()
            .is_empty());
        assert!(store
            .search_fts("p1", "SecretDigestToken888", None, 10)
            .unwrap()
            .is_empty());
    }
}
