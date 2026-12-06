//! Unified SQLite WAL Pool & Automatic Lossless Legacy Migration (`R2`).
//!
//! Consolidates the 8 Hub metadata sidecar SQLite databases into a single WAL-mode
//! file (`<state_dir>/agentsdock_hub_meta.sqlite3`, mode `0600` on Unix) shared
//! across all services for the same `state_dir` via a weak global registry:
//! - 1 serialized read-write connection (`writer`)
//! - 4 concurrent read-only connections (`readers`, round-robin + non-blocking slot scan)
//! - Once-per-process subsystem DDL initialization (`init_subsystem_once`)
//! - Non-destructive, idempotent legacy sidecar import via `ATTACH DATABASE`
//!   (`migrate_legacy_file_once`)

use chrono::Utc;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

pub const UNIFIED_META_DB_FILENAME: &str = "agentsdock_hub_meta.sqlite3";
pub const READER_POOL_SIZE: usize = 4;
const WAL_TRUNCATE_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB

static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<UnifiedMetaDb>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<PathBuf, Weak<UnifiedMetaDb>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn io_to_sqlite_err(err: impl std::fmt::Display) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
        Some(err.to_string()),
    )
}

fn canonical_path_key(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn table_columns(conn: &Connection, schema: &str, tbl: &str) -> rusqlite::Result<Vec<String>> {
    let sql = format!("PRAGMA {schema}.table_info({})", quote_ident(tbl));
    let mut stmt = conn.prepare(&sql)?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(cols)
}

pub struct UnifiedMetaDb {
    db_path: PathBuf,
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    initialized_subsystems: Mutex<HashSet<String>>,
    migrated_subsystems: Mutex<HashSet<String>>,
}

impl UnifiedMetaDb {
    /// Open (or reuse from the global weak registry) the unified metadata DB for `state_dir`:
    /// `<state_dir>/agentsdock_hub_meta.sqlite3`.
    pub fn open_for_state_dir(state_dir: &Path) -> rusqlite::Result<Arc<Self>> {
        fs::create_dir_all(state_dir).map_err(io_to_sqlite_err)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700));
        }
        Self::open_at_path(&state_dir.join(UNIFIED_META_DB_FILENAME))
    }

    /// Open (or reuse from the global weak registry) a `UnifiedMetaDb` at an explicit file path.
    /// Used by standalone custom-path constructors and unit tests.
    pub fn open_at_path(db_path: &Path) -> rusqlite::Result<Arc<Self>> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).map_err(io_to_sqlite_err)?;
        }

        let key = canonical_path_key(db_path);
        let mut reg = registry().lock();
        reg.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = reg.get(&key).and_then(Weak::upgrade) {
            return Ok(existing);
        }

        let db = Arc::new(Self::open_uncached(db_path)?);
        let final_key = canonical_path_key(db_path);
        if final_key != key {
            reg.insert(key, Arc::downgrade(&db));
        }
        reg.insert(final_key, Arc::downgrade(&db));
        Ok(db)
    }

    fn open_uncached(db_path: &Path) -> rusqlite::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if db_path.exists() {
                let meta = fs::symlink_metadata(db_path).map_err(io_to_sqlite_err)?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(io_to_sqlite_err(format!(
                        "SQLite database path must be a regular file: {}",
                        db_path.display()
                    )));
                }
            } else {
                fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .open(db_path)
                    .map_err(io_to_sqlite_err)?;
            }
            fs::set_permissions(db_path, fs::Permissions::from_mode(0o600))
                .map_err(io_to_sqlite_err)?;
        }
        #[cfg(not(unix))]
        {
            if !db_path.exists() {
                fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .open(db_path)
                    .map_err(io_to_sqlite_err)?;
            }
        }

        let writer = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        writer.execute_batch(
            "PRAGMA trusted_schema = OFF;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA cache_size = -4000;
             PRAGMA wal_autocheckpoint = 1000;
             PRAGMA journal_size_limit = 67108864;
             CREATE TABLE IF NOT EXISTS _unified_legacy_imports (
                 subsystem TEXT PRIMARY KEY,
                 legacy_path TEXT NOT NULL,
                 rows_imported INTEGER NOT NULL,
                 imported_at TEXT NOT NULL
             );",
        )?;

        let fk: i64 = writer.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        if fk != 1 {
            return Err(io_to_sqlite_err("SQLite foreign_keys could not be enabled"));
        }

        // Truncate oversized WAL files left behind by prior crashes before opening readers.
        let mut wal_os = db_path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal_path = PathBuf::from(wal_os);
        if fs::metadata(&wal_path).is_ok_and(|m| m.len() > WAL_TRUNCATE_THRESHOLD_BYTES) {
            let _ = writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(db_path, fs::Permissions::from_mode(0o600));
            if wal_path.exists() {
                let _ = fs::set_permissions(&wal_path, fs::Permissions::from_mode(0o600));
            }
            let mut shm_os = db_path.as_os_str().to_os_string();
            shm_os.push("-shm");
            let shm_path = PathBuf::from(shm_os);
            if shm_path.exists() {
                let _ = fs::set_permissions(&shm_path, fs::Permissions::from_mode(0o600));
            }
        }

        let mut readers = Vec::with_capacity(READER_POOL_SIZE);
        for _ in 0..READER_POOL_SIZE {
            let reader = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            reader.execute_batch(
                "PRAGMA trusted_schema = OFF;
                 PRAGMA foreign_keys = ON;
                 PRAGMA busy_timeout = 5000;
                 PRAGMA cache_size = -2000;
                 PRAGMA query_only = ON;",
            )?;
            readers.push(Mutex::new(reader));
        }

        Ok(Self {
            db_path: db_path.to_path_buf(),
            writer: Mutex::new(writer),
            readers,
            next_reader: AtomicUsize::new(0),
            initialized_subsystems: Mutex::new(HashSet::new()),
            migrated_subsystems: Mutex::new(HashSet::new()),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Execute a serialized read-write operation on the single writer connection.
    pub fn write<T>(&self, f: impl FnOnce(&mut Connection) -> T) -> T {
        let mut guard = self.writer.lock();
        f(&mut guard)
    }

    /// Execute a concurrent read-only query on one of the 4 WAL reader connections.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let start = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        for offset in 0..self.readers.len() {
            let slot = (start + offset) % self.readers.len();
            if let Some(guard) = self.readers[slot].try_lock() {
                return f(&guard);
            }
        }
        let guard = self.readers[start].lock();
        f(&guard)
    }

    /// Run `init_fn` at most once per `UnifiedMetaDb` instance for `subsystem`.
    pub fn init_subsystem_once(
        &self,
        subsystem: &str,
        init_fn: impl FnOnce(&mut Connection) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<()> {
        let mut init = self.initialized_subsystems.lock();
        if init.contains(subsystem) {
            return Ok(());
        }
        let mut conn = self.writer.lock();
        init_fn(&mut conn)?;
        init.insert(subsystem.to_string());
        Ok(())
    }

    /// Non-destructively and idempotently import rows from an existing legacy SQLite
    /// sidecar file into `agentsdock_hub_meta.sqlite3` via `ATTACH DATABASE`.
    ///
    /// Pass `table_names` in parent-before-child topological order so `FOREIGN KEY`
    /// constraints remain satisfied throughout the import transaction.
    pub fn migrate_legacy_file_once(
        &self,
        subsystem: &str,
        legacy_path: &Path,
        table_names: &[&str],
    ) -> rusqlite::Result<usize> {
        if !legacy_path.is_file() {
            return Ok(0);
        }
        if canonical_path_key(legacy_path) == canonical_path_key(&self.db_path) {
            return Ok(0);
        }

        let mut mig_guard = self.migrated_subsystems.lock();
        if mig_guard.contains(subsystem) {
            return Ok(0);
        }

        let mut conn = self.writer.lock();

        let already_done: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM _unified_legacy_imports WHERE subsystem = ?1",
                params![subsystem],
                |r| r.get(0),
            )
            .optional()?;
        if already_done.is_some() {
            mig_guard.insert(subsystem.to_string());
            return Ok(0);
        }

        let legacy_str = legacy_path.to_string_lossy().to_string();
        conn.execute("ATTACH DATABASE ?1 AS legacy_src", params![&legacy_str])?;

        let copy_result = (|| -> rusqlite::Result<usize> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut total_rows: usize = 0;

            for &tbl in table_names {
                let exists_in_legacy = tx
                    .query_row(
                        "SELECT 1 FROM legacy_src.sqlite_master WHERE type = 'table' AND name = ?1",
                        params![tbl],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if !exists_in_legacy {
                    continue;
                }

                let main_cols = table_columns(&tx, "main", tbl)?;
                if main_cols.is_empty() {
                    continue;
                }
                let legacy_cols: HashSet<String> = table_columns(&tx, "legacy_src", tbl)?
                    .into_iter()
                    .map(|c| c.to_ascii_lowercase())
                    .collect();

                let shared_cols: Vec<String> = main_cols
                    .into_iter()
                    .filter(|c| legacy_cols.contains(&c.to_ascii_lowercase()))
                    .collect();
                if shared_cols.is_empty() {
                    continue;
                }

                let q_tbl = quote_ident(tbl);
                let q_cols = shared_cols
                    .iter()
                    .map(|c| quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "INSERT OR IGNORE INTO main.{q_tbl} ({q_cols}) SELECT {q_cols} FROM legacy_src.{q_tbl}"
                );
                let copied = tx.execute(&sql, [])?;
                total_rows = total_rows.saturating_add(copied);
            }

            let imported_at = Utc::now().to_rfc3339();
            tx.execute(
                "INSERT OR IGNORE INTO _unified_legacy_imports (subsystem, legacy_path, rows_imported, imported_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![subsystem, &legacy_str, total_rows as i64, imported_at],
            )?;
            tx.commit()?;
            Ok(total_rows)
        })();

        // Always detach `legacy_src` outside the transaction, even on error.
        let detach_res = conn.execute_batch("DETACH DATABASE legacy_src;");
        match copy_result {
            Ok(rows) => {
                detach_res?;
                mig_guard.insert(subsystem.to_string());
                if rows > 0 {
                    tracing::info!(
                        subsystem,
                        legacy_path = %legacy_path.display(),
                        rows_imported = rows,
                        "Migrated legacy SQLite sidecar into unified meta DB"
                    );
                }
                Ok(rows)
            }
            Err(err) => {
                let _ = detach_res;
                Err(err)
            }
        }
    }

    /// Run `PRAGMA wal_checkpoint(TRUNCATE)` on the writer connection.
    pub fn checkpoint_truncate(&self) -> rusqlite::Result<()> {
        let conn = self.writer.lock();
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat_shares::{ChatShareService, ProjectedMessage};
    use crate::cross_server_mail::CrossServerMailService;
    use crate::group_chats_api::{GroupChatManager, MemberSpec};
    use crate::interactive_shares::InteractiveShareService;
    use crate::mailbox_cross_chat::CrossChatMailbox;
    use crate::secure_peer_api::SecurePeerManager;
    use crate::side_chat::SideChatService;
    use crate::store::ServerStore;
    use crate::team_hub_api::TeamHubManager;
    use crate::team_hub_db::{sha256_hex, TeamHubDb};
    use agentsdock_proto::Backend;
    use serde_json::json;
    use std::sync::Barrier;

    fn collect_sqlite_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_sqlite_files(&p, out);
            } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                if ext == "sqlite3" || ext == "db" {
                    out.push(p);
                }
            }
        }
    }

    #[tokio::test]
    async fn single_file_proof_all_8_services_share_one_unified_db() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();
        let store = Arc::new(
            ServerStore::open(
                state_dir.join("agentsdock_v2.sqlite3").to_str().unwrap(),
                "unified-hub".into(),
                "tok-unified".into(),
            )
            .unwrap(),
        );
        let s1 = store
            .create_session(Some("s1".into()), "Alpha".into(), Backend::Codex, None, None, None, None)
            .unwrap();
        let s2 = store
            .create_session(Some("s2".into()), "Beta".into(), Backend::Claude, None, None, None, None)
            .unwrap();

        let side_chat = SideChatService::from_store(store.clone()).unwrap();
        let chat_shares = ChatShareService::from_store(store.clone()).unwrap();
        let interactive_shares = InteractiveShareService::from_store(store.clone()).unwrap();
        let group_mgr = GroupChatManager::from_store(store.clone()).unwrap();
        let mailbox = CrossChatMailbox::from_store(store.clone()).unwrap();
        let cross_mail = CrossServerMailService::from_store(store.clone()).unwrap();
        let team_hub = TeamHubManager::from_store(store.clone());
        team_hub.enable(None, None).unwrap();
        let secure_peer = SecurePeerManager::from_store(store.clone());

        // All 8 services must share the exact same Arc<UnifiedMetaDb> instance.
        let shared = side_chat.unified_db();
        assert!(Arc::ptr_eq(shared, chat_shares.unified_db()));
        assert!(Arc::ptr_eq(shared, interactive_shares.unified_db()));
        assert!(Arc::ptr_eq(shared, group_mgr.unified_db()));
        assert!(Arc::ptr_eq(shared, mailbox.unified_db()));
        assert!(Arc::ptr_eq(shared, cross_mail.unified_db()));
        assert!(Arc::ptr_eq(shared, &team_hub.unified_db().unwrap()));
        assert!(Arc::ptr_eq(shared, secure_peer.unified_db()));

        // Exercise a write + read through every subsystem on the shared WAL DB.
        let snap = side_chat.snapshot("owner-a", &s1.id).await.unwrap();
        assert_eq!(snap.revision, 0);

        let (cs_meta, _) = chat_shares
            .create_share(
                &s1.id,
                &[ProjectedMessage { role: "user".into(), text: "hi".into(), timestamp: None }],
                Some("Snap"),
                None,
            )
            .unwrap();
        assert!(chat_shares.get_metadata(&cs_meta.share_id).is_some());

        let (is_meta, _) = interactive_shares.create_share(&s1.id, Some("Live"), None, "").unwrap();
        assert!(interactive_shares.get_share(&is_meta.id).is_some());

        let grp = group_mgr
            .create_group(
                Some("Eng".into()),
                None,
                None,
                vec![MemberSpec { server_identity: None, session_id: s1.id.clone(), title: None, backend: None }],
                Some(2),
            )
            .unwrap();
        assert_eq!(group_mgr.list_groups().unwrap().len(), 1);
        assert!(grp["id"].as_str().is_some());

        let route = mailbox.create_route(&s1.id, &s2.id, "beta", vec!["instruction".into()], false).unwrap();
        assert_eq!(mailbox.list_routes(&s1.id).unwrap().len(), 1);
        assert!(route["route_id"].as_str().is_some());

        let outbox = cross_mail
            .enqueue_outbox("mail", "pair_1", "route_1", &s1.id, "srv_b", "s_remote", "ping", None, None)
            .unwrap();
        assert!(outbox["id"].as_str().is_some());
        assert_eq!(cross_mail.due_outbox(10, true).len(), 1);

        let th_db = team_hub.team_hub_db().unwrap();
        let (jm, fk, ts, uv) = th_db.verify_pragmas().unwrap();
        assert_eq!((jm.to_ascii_lowercase().as_str(), fk, ts, uv), ("wal", 1, 0, 23));
        let (owner, team, _) = th_db
            .bootstrap_direct_owner("o@example.com", "Owner", "Core", "Mac", &sha256_hex(b"r1"))
            .unwrap();
        let (_, _) = th_db
            .post_team_message(&team, &owner, "@@all", "Hello", "unified wal fts", None, &[])
            .unwrap();
        assert_eq!(th_db.search_team_messages_fts(&team, "unified", 10).unwrap().len(), 1);

        let deliv = secure_peer.ledger.record_idempotent("del-shared-1", "conn-1", &json!({"ok": true})).unwrap();
        assert_eq!(deliv.state, "pending");
        assert!(secure_peer.ledger.get("del-shared-1").unwrap().is_some());

        // Verify ONLY agentsdock_v2.sqlite3 (ServerStore) + agentsdock_hub_meta.sqlite3 exist on disk.
        let mut sqlite_files = Vec::new();
        collect_sqlite_files(state_dir, &mut sqlite_files);
        let mut names: Vec<String> = sqlite_files
            .iter()
            .map(|p| p.strip_prefix(state_dir).unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["agentsdock_hub_meta.sqlite3".to_string(), "agentsdock_v2.sqlite3".to_string()],
            "expected zero legacy sidecar DB files; found: {names:?}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(state_dir.join(UNIFIED_META_DB_FILENAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "agentsdock_hub_meta.sqlite3 must have mode 0600");
        }

        shared.checkpoint_truncate().unwrap();
    }

    #[tokio::test]
    async fn lossless_legacy_migration_and_idempotency_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();
        let store = Arc::new(
            ServerStore::open(
                state_dir.join("agentsdock_v2.sqlite3").to_str().unwrap(),
                "mig-hub".into(),
                "tok-mig".into(),
            )
            .unwrap(),
        );
        let s1 = store
            .create_session(Some("s1".into()), "Src".into(), Backend::Claude, None, None, None, None)
            .unwrap();
        let s2 = store
            .create_session(Some("s2".into()), "Dst".into(), Backend::Codex, None, None, None, None)
            .unwrap();

        // 1. Pre-populate legacy group_chats.db
        let legacy_group_path = state_dir.join("group_chats.db");
        {
            let c = Connection::open(&legacy_group_path).unwrap();
            c.execute_batch(
                "CREATE TABLE group_chats (id TEXT PRIMARY KEY, home_server_identity TEXT NOT NULL, home_server_name TEXT NOT NULL DEFAULT '', entry_server_identity TEXT NOT NULL, folder TEXT NOT NULL DEFAULT 'General', title TEXT NOT NULL, max_relay_rounds INTEGER NOT NULL DEFAULT 3, current_wave_id INTEGER NOT NULL DEFAULT 0, stop_epoch INTEGER NOT NULL DEFAULT 0, latest_seq INTEGER NOT NULL DEFAULT 0, last_read_seq INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, latest_event_at TEXT NOT NULL);
                 CREATE TABLE group_memberships (membership_id TEXT PRIMARY KEY, group_id TEXT NOT NULL, server_identity TEXT NOT NULL, server_name TEXT NOT NULL DEFAULT '', session_id TEXT NOT NULL, member_key TEXT NOT NULL, title TEXT NOT NULL, backend TEXT NOT NULL DEFAULT 'claude', joined_seq INTEGER NOT NULL, removed_seq INTEGER, last_delivered_seq INTEGER NOT NULL DEFAULT 0, joined_at TEXT NOT NULL, removed_at TEXT);
                 CREATE TABLE group_events (group_id TEXT NOT NULL, seq INTEGER NOT NULL, event_id TEXT UNIQUE NOT NULL, type TEXT NOT NULL, wave_id INTEGER NOT NULL DEFAULT 0, relay_round INTEGER NOT NULL DEFAULT 0, sender_kind TEXT NOT NULL, sender_membership_id TEXT, sender_server_identity TEXT, sender_server_name TEXT, sender_session_id TEXT, sender_title TEXT, sender_backend TEXT, text TEXT NOT NULL DEFAULT '', dispatch_id TEXT UNIQUE, client_request_id TEXT, metadata_json TEXT NOT NULL DEFAULT '{}', ts TEXT NOT NULL, PRIMARY KEY (group_id, seq));
                 INSERT INTO group_chats VALUES ('grp_legacy_1','srv_1','','srv_1','General','Legacy Room',3,1,0,1,1,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO group_memberships VALUES ('gmem_1','grp_legacy_1','srv_1','','s1','srv_1/s1','Src','claude',0,NULL,0,'2026-01-01T00:00:00Z',NULL);
                 INSERT INTO group_events (group_id,seq,event_id,type,wave_id,relay_round,sender_kind,text,ts) VALUES ('grp_legacy_1',1,'gevt_1','group_user_message',1,0,'user','migrated msg','2026-01-01T00:00:00Z');",
            ).unwrap();
        }

        // 2. Pre-populate legacy cross_chat.sqlite3
        let legacy_mailbox_path = state_dir.join("cross_chat.sqlite3");
        {
            let c = Connection::open(&legacy_mailbox_path).unwrap();
            c.execute_batch(
                "CREATE TABLE cross_chat_envelopes (id TEXT PRIMARY KEY, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'instruction', delivery_mode TEXT NOT NULL DEFAULT 'mailbox', status TEXT NOT NULL DEFAULT 'stored', authorization_kind TEXT NOT NULL DEFAULT 'configured_route', authorization_pair_id TEXT NOT NULL, source_run_id TEXT NOT NULL DEFAULT '', target_run_id TEXT, body TEXT NOT NULL, target_body TEXT, message_revision INTEGER NOT NULL DEFAULT 0, reply_to_message_id TEXT, source_user_instruction TEXT, source_user_delegation_action TEXT, attachments_json TEXT, error TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
                 CREATE TABLE chat_mailbox_messages (mailbox_seq INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT NOT NULL UNIQUE, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL, pair_id TEXT NOT NULL, stored_at TEXT NOT NULL, in_reply_to_message_id TEXT, read_id TEXT, read_at TEXT, excluded_at TEXT, excluded_reason TEXT, read_event_published INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE agent_handoff_routes (route_id TEXT PRIMARY KEY, source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL, pair_id TEXT NOT NULL, alias TEXT NOT NULL, actions_json TEXT NOT NULL, revision_num INTEGER NOT NULL DEFAULT 1, handover_and_archive INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, revoked_at TEXT);
                 CREATE TABLE handover_preferences (key TEXT PRIMARY KEY, template TEXT, updated_at TEXT);
                 INSERT INTO agent_handoff_routes VALUES ('route_leg_1','s1','s2','pair_leg_1','dst','[\"instruction\"]',2,0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',NULL);
                 INSERT INTO cross_chat_envelopes (id,source_session_id,target_session_id,authorization_pair_id,body,created_at,updated_at) VALUES ('mail_leg_1','s1','s2','pair_leg_1','legacy mail body','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
                 INSERT INTO chat_mailbox_messages (mailbox_seq,message_id,source_session_id,target_session_id,pair_id,stored_at) VALUES (7,'mail_leg_1','s1','s2','pair_leg_1','2026-01-01T00:00:00Z');
                 INSERT INTO handover_preferences VALUES ('default','Legacy template','2026-01-01T00:00:00Z');",
            ).unwrap();
        }

        // 3. Pre-populate legacy secure-peers/deliveries.sqlite3
        let legacy_deliv_path = state_dir.join("secure-peers").join("deliveries.sqlite3");
        fs::create_dir_all(legacy_deliv_path.parent().unwrap()).unwrap();
        {
            let c = Connection::open(&legacy_deliv_path).unwrap();
            c.execute_batch(
                "CREATE TABLE deliveries (delivery_id TEXT PRIMARY KEY, connection_id TEXT NOT NULL, state TEXT NOT NULL, payload_json TEXT NOT NULL, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 INSERT INTO deliveries VALUES ('del_legacy_1','conn_leg','in_flight','{\"k\":42}',NULL,100,101);
                 INSERT INTO deliveries VALUES ('del_legacy_2','conn_leg','acked','{\"k\":99}',NULL,102,103);",
            ).unwrap();
        }

        // 4. Pre-populate legacy side_chats.sqlite3 (including a running exchange to verify recovery)
        let legacy_side_path = state_dir.join("side_chats.sqlite3");
        {
            let doc_json = json!({
                "session_id": "s1",
                "side_chat_id": "sc_legacy_1",
                "revision": 3,
                "exchanges": [{
                    "request_id": "req_legacy_1",
                    "question": "Legacy question",
                    "status": "running",
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z"
                }],
                "last_request_id": null
            })
            .to_string();
            let c = Connection::open(&legacy_side_path).unwrap();
            c.execute_batch(
                "CREATE TABLE chats (owner TEXT, session TEXT, document TEXT NOT NULL, PRIMARY KEY(owner, session));
                 CREATE TABLE receipts (owner TEXT, session TEXT, request TEXT, side_chat TEXT NOT NULL, question TEXT NOT NULL, PRIMARY KEY(owner, session, request));
                 CREATE TABLE provider_threads (thread TEXT PRIMARY KEY);",
            ).unwrap();
            c.execute("INSERT INTO chats VALUES ('owner_leg','s1',?1)", params![doc_json]).unwrap();
            c.execute("INSERT INTO receipts VALUES ('owner_leg','s1','req_legacy_1','sc_legacy_1','digest123')", []).unwrap();
            c.execute("INSERT INTO provider_threads VALUES ('thread_leg_1')", []).unwrap();
        }

        // 5. Pre-populate legacy shares/snapshots.sqlite3 & shares/interactive.sqlite3
        let shares_dir = state_dir.join("shares");
        fs::create_dir_all(&shares_dir).unwrap();
        let legacy_snap_path = shares_dir.join("snapshots.sqlite3");
        {
            let snap_svc = ChatShareService::new(store.clone(), &shares_dir).unwrap();
            snap_svc
                .create_share(
                    &s1.id,
                    &[ProjectedMessage { role: "user".into(), text: "legacy snap".into(), timestamp: None }],
                    Some("Legacy Static Share"),
                    None,
                )
                .unwrap();
        }
        let legacy_inter_path = shares_dir.join("interactive.sqlite3");
        {
            let inter_svc = InteractiveShareService::new(store.clone(), &shares_dir, None, 1024).unwrap();
            inter_svc.create_share(&s1.id, Some("Legacy Interactive"), None, "").unwrap();
        }

        // 6. Pre-populate legacy cross_server_mail.sqlite3
        let legacy_csm_path = state_dir.join("cross_server_mail.sqlite3");
        {
            let c = Connection::open(&legacy_csm_path).unwrap();
            c.execute_batch(
                "CREATE TABLE cross_server_inbox (message_id TEXT PRIMARY KEY, pair_id TEXT NOT NULL, source_server_identity TEXT NOT NULL, source_server_name TEXT NOT NULL DEFAULT '', source_session_id TEXT NOT NULL, target_session_id TEXT NOT NULL, body TEXT NOT NULL, attachments_json TEXT, read_at TEXT, excluded INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL);
                 INSERT INTO cross_server_inbox VALUES ('csm_leg_1','pair_csm','srv_rem','Remote','s_rem','s1','hello across servers',NULL,NULL,0,'2026-01-01T00:00:00Z');",
            ).unwrap();
        }

        // 7. Pre-populate legacy team-hub/team-hub.sqlite3 with FTS5 messages (revised + deleted) & audit chain
        let legacy_th_path = state_dir.join("team-hub").join("team-hub.sqlite3");
        let legacy_team_id = {
            let legacy_th = TeamHubDb::open(&legacy_th_path).unwrap();
            let (owner, team, _) = legacy_th
                .bootstrap_direct_owner("leg@example.com", "LegacyOwner", "LegacyTeam", "Mac", &sha256_hex(b"ref"))
                .unwrap();
            let (m1, _) = legacy_th
                .post_team_message(&team, &owner, "@@all", "Subj1", "alpha nebula", None, &[])
                .unwrap();
            legacy_th.add_message_revision(&team, &m1.id, &owner, "photon propulsion").unwrap();
            let (m2, _) = legacy_th
                .post_team_message(&team, &owner, "@@all", "Subj2", "ephemeral ghost", None, &[])
                .unwrap();
            legacy_th.delete_message(&team, &m2.id, &owner).unwrap();
            legacy_th.append_audit_event(&team, &owner, "legacy.init", &json!({"v": 1})).unwrap();
            team
        };

        // Open ALL 8 unified services -> triggers automatic lossless migration!
        {
            let side_chat = SideChatService::from_store(store.clone()).unwrap();
            let chat_shares = ChatShareService::from_store(store.clone()).unwrap();
            let interactive_shares = InteractiveShareService::from_store(store.clone()).unwrap();
            let group_mgr = GroupChatManager::from_store(store.clone()).unwrap();
            let mailbox = CrossChatMailbox::from_store(store.clone()).unwrap();
            let cross_mail = CrossServerMailService::from_store(store.clone()).unwrap();
            let team_hub = TeamHubManager::from_store(store.clone());
            team_hub.enable(None, None).unwrap();
            let secure_peer = SecurePeerManager::from_store(store.clone());

            // Verify group_chats migration
            let groups = group_mgr.list_groups().unwrap();
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0]["title"], "Legacy Room");
            let gdetail = group_mgr.get_group("grp_legacy_1", None, None, 50).unwrap();
            assert_eq!(gdetail["events"].as_array().unwrap().len(), 1);
            assert_eq!(gdetail["events"][0]["text"], "migrated msg");

            // Verify mailbox_cross_chat migration
            let routes = mailbox.list_routes(&s1.id).unwrap();
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0]["route_id"], "route_leg_1");
            let inbox = mailbox.list_inbox(&s2.id, 0, 25, false).unwrap();
            assert_eq!(inbox["messages"].as_array().unwrap().len(), 1);
            assert_eq!(inbox["messages"][0]["body"], "legacy mail body");
            assert_eq!(mailbox.get_handover_template()["template"], "Legacy template");

            // Verify secure_peer deliveries migration
            let d1 = secure_peer.ledger.get("del_legacy_1").unwrap().unwrap();
            assert_eq!(d1.state, "in_flight");
            assert_eq!(d1.payload_json, "{\"k\":42}");
            let d2 = secure_peer.ledger.get("del_legacy_2").unwrap().unwrap();
            assert_eq!(d2.state, "acked");

            // Verify side_chat migration + running -> interrupted recovery
            let sc = side_chat.snapshot("owner_leg", &s1.id).await.unwrap();
            assert_eq!(sc.side_chat_id, "sc_legacy_1");
            assert_eq!(sc.exchanges.len(), 1);
            assert_eq!(sc.exchanges[0]["status"], "interrupted");

            // Verify chat_shares + interactive_shares migration
            let cs = chat_shares.list_shares(None);
            assert_eq!(cs.len(), 1);
            assert_eq!(cs[0].title, "Legacy Static Share");
            let is = interactive_shares.list_shares(None);
            assert_eq!(is.len(), 1);
            assert_eq!(is[0].title, "Legacy Interactive");

            // Verify cross_server_mail migration
            let insp = cross_mail.inspect_inbox(&["csm_leg_1".to_string()]);
            assert_eq!(insp["csm_leg_1"]["present"], true);

            // Verify team_hub migration + FTS5 rebuild (revised found, deleted absent) + audit chain
            let th_db = team_hub.team_hub_db().unwrap();
            assert_eq!(th_db.search_team_messages_fts(&legacy_team_id, "photon", 10).unwrap().len(), 1);
            assert!(th_db.search_team_messages_fts(&legacy_team_id, "ghost", 10).unwrap().is_empty());
            assert!(th_db.verify_audit_chain(&legacy_team_id).unwrap());

            // Verify all 8 subsystems recorded in _unified_legacy_imports
            let imported_count: i64 = group_mgr
                .unified_db()
                .read(|c| c.query_row("SELECT COUNT(*) FROM _unified_legacy_imports", [], |r| r.get(0)))
                .unwrap();
            assert_eq!(imported_count, 8);
        }

        // Verify original legacy files were NOT deleted (non-destructive!)
        for legacy in [
            &legacy_group_path,
            &legacy_mailbox_path,
            &legacy_deliv_path,
            &legacy_side_path,
            &legacy_snap_path,
            &legacy_inter_path,
            &legacy_csm_path,
            &legacy_th_path,
        ] {
            assert!(legacy.is_file(), "legacy file must not be deleted: {}", legacy.display());
        }

        // Simulate full Hub restart (all prior Arc<UnifiedMetaDb> dropped -> Weak expired):
        // re-opening all services must be 100% idempotent with zero duplicate rows.
        let group_mgr2 = GroupChatManager::from_store(store.clone()).unwrap();
        let mailbox2 = CrossChatMailbox::from_store(store.clone()).unwrap();
        let secure_peer2 = SecurePeerManager::from_store(store.clone());
        let side_chat2 = SideChatService::from_store(store.clone()).unwrap();
        let team_hub2 = TeamHubManager::from_store(store.clone());
        team_hub2.enable(None, None).unwrap();

        assert_eq!(group_mgr2.list_groups().unwrap().len(), 1);
        assert_eq!(mailbox2.list_routes(&s1.id).unwrap().len(), 1);
        assert_eq!(mailbox2.list_inbox(&s2.id, 0, 25, false).unwrap()["messages"].as_array().unwrap().len(), 1);
        assert!(secure_peer2.ledger.get("del_legacy_1").unwrap().is_some());
        assert_eq!(side_chat2.snapshot("owner_leg", &s1.id).await.unwrap().exchanges.len(), 1);
        let th_db2 = team_hub2.team_hub_db().unwrap();
        assert_eq!(th_db2.search_team_messages_fts(&legacy_team_id, "photon", 10).unwrap().len(), 1);
        assert_eq!(
            group_mgr2
                .unified_db()
                .migrate_legacy_file_once("group_chats", &legacy_group_path, &["group_chats"])
                .unwrap(),
            0,
            "re-running migration after restart must be a no-op"
        );
    }

    #[test]
    fn concurrent_read_write_stress_across_4_reader_pool_and_1_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = UnifiedMetaDb::open_for_state_dir(dir.path()).unwrap();
        db.init_subsystem_once("stress_test", |conn| {
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS stress_kv (id INTEGER PRIMARY KEY, val TEXT NOT NULL);",
            )
        })
        .unwrap();

        // Verify readers enforce query_only = ON
        let ro_err = db.read(|conn| conn.execute("INSERT INTO stress_kv VALUES (999999, 'bad')", []));
        assert!(ro_err.is_err(), "reader pool connections must enforce PRAGMA query_only=ON");

        // Seed 10 initial rows so readers immediately observe live data
        db.write(|conn| {
            let tx = conn.transaction().unwrap();
            for i in 0..10i64 {
                tx.execute("INSERT INTO stress_kv (id, val) VALUES (?1, ?2)", params![i, format!("seed-{i}")])
                    .unwrap();
            }
            tx.commit().unwrap();
        });

        let writer_rows = 200i64;
        let reader_threads = 8usize;
        let reads_per_thread = 100usize;
        let start = Arc::new(Barrier::new(reader_threads + 1));

        let mut handles = Vec::with_capacity(reader_threads + 1);

        // 1 serialized writer thread
        {
            let db_w = db.clone();
            let b_w = start.clone();
            handles.push(std::thread::spawn(move || {
                b_w.wait();
                for i in 10..(10 + writer_rows) {
                    db_w.write(|conn| {
                        let tx = conn.transaction().unwrap();
                        tx.execute(
                            "INSERT INTO stress_kv (id, val) VALUES (?1, ?2)",
                            params![i, format!("val-{i}")],
                        )
                        .unwrap();
                        tx.commit().unwrap();
                    });
                }
            }));
        }

        // 8 concurrent reader threads contending across the 4-reader pool while writer commits
        for _ in 0..reader_threads {
            let db_r = db.clone();
            let b_r = start.clone();
            handles.push(std::thread::spawn(move || {
                b_r.wait();
                let mut prev_count = 0i64;
                for _ in 0..reads_per_thread {
                    let count: i64 = db_r
                        .read(|conn| conn.query_row("SELECT COUNT(*) FROM stress_kv", [], |r| r.get(0)))
                        .unwrap();
                    assert!(count >= 10, "readers must see committed seed rows");
                    assert!(count >= prev_count, "WAL snapshot count must be monotonic per reader");
                    prev_count = count;
                }
            }));
        }

        for h in handles {
            h.join().expect("stress worker panicked");
        }

        let final_count: i64 = db
            .read(|conn| conn.query_row("SELECT COUNT(*) FROM stress_kv", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(final_count, 10 + writer_rows);
        db.checkpoint_truncate().unwrap();
    }
}
