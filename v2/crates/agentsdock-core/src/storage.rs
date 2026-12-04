use agentsdock_proto::{
    AgentFile, CanvasSummary, Event, GroupChat, Job, PinnedItem, QueuedTurn, SecurePeer,
    ServerProfile, Session, SideChatThread, Surface, TeamMailMessage,
};
use anyhow::{anyhow, Result};
use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::Path;
use thiserror::Error;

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
    pub event_type: String,
    pub snippet: String,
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
}

impl LocalStore {
    pub fn open(path: &str) -> Result<Self> {
        let conn = if path == ":memory:" {
            Connection::open_in_memory()?
        } else {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            Connection::open(path)?
        };

        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -16000;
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
            "#,
        )?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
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
        let conn = self.conn.lock();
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
        ] {
            tx.execute(
                &format!("DELETE FROM {} WHERE profile_id = ?1", table),
                params![profile_id],
            )?;
        }
        tx.execute("DELETE FROM events_fts WHERE profile_id = ?1", params![profile_id])?;
        tx.execute("DELETE FROM profiles WHERE id = ?1", params![profile_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_profile_lsn(&self, profile_id: &str) -> Result<u64> {
        let conn = self.conn.lock();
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
            "UPDATE profiles SET global_lsn = MAX(global_lsn, ?2) WHERE id = ?1",
            params![profile_id, lsn as i64],
        )?;
        Ok(())
    }

    // ---- Sessions ----

    pub fn upsert_session(&self, profile_id: &str, session: &Session) -> Result<()> {
        let json = serde_json::to_string(session)?;
        let now = session
            .updated_at
            .clone()
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sessions (
                profile_id, id, title, folder, backend, pinned, archived, sort_order,
                latest_event_seq, latest_agent_event_seq, last_read_agent_event_seq,
                manual_unread, history_revision, json, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(profile_id, id) DO UPDATE SET
                title=excluded.title, folder=excluded.folder, backend=excluded.backend,
                pinned=excluded.pinned, archived=excluded.archived, sort_order=excluded.sort_order,
                latest_event_seq=MAX(sessions.latest_event_seq, excluded.latest_event_seq),
                latest_agent_event_seq=MAX(sessions.latest_agent_event_seq, excluded.latest_agent_event_seq),
                last_read_agent_event_seq=excluded.last_read_agent_event_seq,
                manual_unread=excluded.manual_unread,
                history_revision=excluded.history_revision,
                json=excluded.json, updated_at=excluded.updated_at",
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

    pub fn get_session(&self, profile_id: &str, session_id: &str) -> Result<Option<Session>> {
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM sessions WHERE profile_id = ?1 AND id = ?2",
            params![profile_id, session_id],
        )?;
        tx.execute(
            "DELETE FROM events WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        tx.execute(
            "DELETE FROM events_fts WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        tx.execute(
            "DELETE FROM queued_turns WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        tx.execute(
            "DELETE FROM pins WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        tx.execute(
            "DELETE FROM files WHERE profile_id = ?1 AND session_id = ?2",
            params![profile_id, session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- Events + FTS5 Search + Rewind ----

    pub fn upsert_events(&self, profile_id: &str, events: &[Event]) -> Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut written = 0usize;
        {
            let mut insert_evt = tx.prepare_cached(
                "INSERT INTO events (profile_id, session_id, seq, id, event_type, ts, searchable_text, json)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(profile_id, session_id, seq) DO UPDATE SET
                    id=excluded.id, event_type=excluded.event_type, ts=excluded.ts,
                    searchable_text=excluded.searchable_text, json=excluded.json",
            )?;
            let mut del_fts = tx.prepare_cached(
                "DELETE FROM events_fts WHERE profile_id = ?1 AND session_id = ?2 AND seq = ?3",
            )?;
            let mut ins_fts = tx.prepare_cached(
                "INSERT INTO events_fts (profile_id, session_id, seq, event_type, content)
                 VALUES (?1,?2,?3,?4,?5)",
            )?;

            for ev in events {
                let searchable = extract_searchable_text(ev);
                let json = serde_json::to_string(ev)?;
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
                if !searchable.is_empty() {
                    del_fts.execute(params![profile_id, ev.session_id, ev.seq])?;
                    ins_fts.execute(params![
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

    pub fn load_events_page(
        &self,
        profile_id: &str,
        session_id: &str,
        before_seq: Option<i64>,
        limit: usize,
    ) -> Result<Vec<Event>> {
        let conn = self.conn.lock();
        let mut out = Vec::new();
        if let Some(before) = before_seq {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2 AND seq < ?3
                 ORDER BY seq DESC LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id, before, limit as i64], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT json FROM events
                 WHERE profile_id = ?1 AND session_id = ?2
                 ORDER BY seq DESC LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![profile_id, session_id, limit as i64], |r| {
                r.get::<_, String>(0)
            })?;
            for r in rows {
                out.push(serde_json::from_str(&r?)?);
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
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT json FROM events
             WHERE profile_id = ?1 AND session_id = ?2 AND seq > ?3
             ORDER BY seq ASC LIMIT ?4",
        )?;
        let rows = stmt.query_map(params![profile_id, session_id, after_seq, limit as i64], |r| {
            r.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    /// Rewinds session history cleanly to `through_seq` (removing events > through_seq + FTS entries).
    pub fn apply_rewind(&self, profile_id: &str, session_id: &str, through_seq: i64) -> Result<usize> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let deleted = tx.execute(
            "DELETE FROM events WHERE profile_id = ?1 AND session_id = ?2 AND seq > ?3",
            params![profile_id, session_id, through_seq],
        )?;
        tx.execute(
            "DELETE FROM events_fts WHERE profile_id = ?1 AND session_id = ?2 AND CAST(seq AS INTEGER) > ?3",
            params![profile_id, session_id, through_seq],
        )?;
        tx.execute(
            "UPDATE sessions SET latest_event_seq = MIN(latest_event_seq, ?3), history_revision = history_revision + 1
             WHERE profile_id = ?1 AND id = ?2",
            params![profile_id, session_id, through_seq],
        )?;
        tx.commit()?;
        Ok(deleted)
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

        let conn = self.conn.lock();
        let mut out = Vec::new();
        let sql = if session_filter.is_some() {
            "SELECT f.session_id, COALESCE(s.title, f.session_id), f.seq, f.event_type,
                    snippet(events_fts, 4, '[', ']', '...', 18)
             FROM events_fts f
             LEFT JOIN sessions s ON s.profile_id = f.profile_id AND s.id = f.session_id
             WHERE events_fts MATCH ?1 AND f.profile_id = ?2 AND f.session_id = ?3
             LIMIT ?4"
        } else {
            "SELECT f.session_id, COALESCE(s.title, f.session_id), f.seq, f.event_type,
                    snippet(events_fts, 4, '[', ']', '...', 18)
             FROM events_fts f
             LEFT JOIN sessions s ON s.profile_id = f.profile_id AND s.id = f.session_id
             WHERE events_fts MATCH ?1 AND f.profile_id = ?2
             LIMIT ?3"
        };

        let mut stmt = conn.prepare(sql)?;
        if let Some(sid) = session_filter {
            let rows = stmt.query_map(params![sanitized, profile_id, sid, limit as i64], |r| {
                Ok(SearchHit {
                    session_id: r.get(0)?,
                    session_title: r.get(1)?,
                    event_seq: r.get(2)?,
                    event_type: r.get(3)?,
                    snippet: r.get(4)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let rows = stmt.query_map(params![sanitized, profile_id, limit as i64], |r| {
                Ok(SearchHit {
                    session_id: r.get(0)?,
                    session_title: r.get(1)?,
                    event_seq: r.get(2)?,
                    event_type: r.get(3)?,
                    snippet: r.get(4)?,
                })
            })?;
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
        let conn = self.conn.lock();
        let row: Option<(i64, Vec<u8>)> = conn
            .query_row(
                "SELECT byte_size, zstd_data FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((size, compressed)) => {
                let raw = zstd::bulk::decompress(&compressed, (size as usize).max(1024))?;
                Ok(Some(raw))
            }
            None => Ok(None),
        }
    }

    pub fn has_blob(&self, sha256: &str) -> Result<bool> {
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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
        let conn = self.conn.lock();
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

    pub fn list_files(&self, profile_id: &str, session_id: &str) -> Result<Vec<AgentFile>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT json FROM files WHERE profile_id = ?1 AND session_id = ?2")?;
        let rows = stmt.query_map(params![profile_id, session_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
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

    /// Namespace migration with session collision guard (exact parity with Electron persistence.ts).
    pub fn merge_namespace(
        &self,
        source_profile_id: &str,
        target_profile_id: &str,
    ) -> std::result::Result<NamespaceSummary, CacheMergeError> {
        let source_sessions = self
            .list_sessions(source_profile_id)
            .map_err(CacheMergeError::Storage)?;
        let target_sessions = self
            .list_sessions(target_profile_id)
            .map_err(CacheMergeError::Storage)?;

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

        let mut conn = self.conn.lock();
        let tx = conn
            .transaction()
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
            "UPDATE events_fts SET profile_id = ?2 WHERE profile_id = ?1",
            params![source_profile_id, target_profile_id],
        )
        .map_err(|e| CacheMergeError::Storage(anyhow!(e)))?;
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

    /// Imports legacy Python AgentsServer `sessions.json` + `events/<sid>.jsonl` into SQLite+FTS5.
    pub fn import_legacy_state_dir(&self, profile_id: &str, state_dir: &Path) -> Result<(usize, usize)> {
        let sessions_file = state_dir.join("sessions.json");
        let mut sessions_imported = 0usize;
        let mut events_imported = 0usize;

        if sessions_file.exists() {
            let raw = std::fs::read_to_string(&sessions_file)?;
            let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw)?;
            for (sid, val) in map {
                let mut sess: Session = serde_json::from_value(val).unwrap_or_else(|_| Session {
                    id: sid.clone(),
                    title: sid.clone(),
                    ..Default::default()
                });
                if sess.id.is_empty() {
                    sess.id = sid;
                }
                self.upsert_session(profile_id, &sess)?;
                sessions_imported += 1;
            }
        }

        let events_dir = state_dir.join("events");
        if events_dir.is_dir() {
            for entry in std::fs::read_dir(&events_dir)? {
                let path = entry?.path();
                if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                    continue;
                }
                let raw = std::fs::read_to_string(&path)?;
                let mut batch = Vec::new();
                for line in raw.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(ev) = serde_json::from_str::<Event>(line) {
                        batch.push(ev);
                    }
                }
                events_imported += self.upsert_events(profile_id, &batch)?;
            }
        }
        Ok((sessions_imported, events_imported))
    }
}

fn extract_searchable_text(ev: &Event) -> String {
    // Internal/metadata-only records are excluded from user-facing history search.
    if ev.metadata_only || ev.mailbox_wake_id.is_some() {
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
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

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
}
