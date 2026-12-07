//! Hardened `team-hub.sqlite3` Storage Engine covering all 23 Team Hub migrations (`G-02`,
//! parity with `server/agentsdock_team_hub/database.py`, `migrations/0001..0023`, and `store.py`).

use crate::unified_db::UnifiedMetaDb;
use anyhow::{anyhow, bail, Context, Result};
use chrono::Utc;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

pub const LATEST_SCHEMA_VERSION: i64 = 23;
pub const MAX_ATTACHMENT_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB

pub const MIGRATIONS: &[(i64, &str)] = &[
    (1, "identity_auth"), (2, "teamspace_ledger"), (3, "service_runtime"), (4, "managed_host_binding"),
    (5, "tailnet_bootstrap_delegations"), (6, "team_network_mailbox"), (7, "local_agent_mail"),
    (8, "managed_server_session"), (9, "team_messages"), (10, "team_attachment_orphan_reclamation"),
    (11, "human_admin_paging"), (12, "network_content_deletions"), (13, "team_message_revisions"),
    (14, "managed_network_owner"), (15, "team_message_inbox_dismissals"), (16, "team_message_all_servers"),
    (17, "skill_announcement_deletions"), (18, "team_mail_subjects"), (19, "team_mailbox_state"),
    (20, "team_mail_arrivals"), (21, "team_mail_threads"), (22, "team_bulletin_changes"), (23, "team_message_search"),
];

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, sha256 TEXT NOT NULL, applied_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS hub_metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS managed_host_bindings (hub_id TEXT PRIMARY KEY, server_identity TEXT NOT NULL, hub_url TEXT, transport TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS bootstrap_delegations (id TEXT PRIMARY KEY, request_id TEXT NOT NULL UNIQUE, proof_hash TEXT NOT NULL UNIQUE, recipient_email TEXT NOT NULL, display_name TEXT NOT NULL, device_label TEXT NOT NULL, transport TEXT NOT NULL, expires_at INTEGER NOT NULL, redeemed_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS principals (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('human','service','node')), display_name TEXT NOT NULL, email TEXT, status TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS teams (id TEXT PRIMARY KEY, name TEXT NOT NULL, owner_principal_id TEXT NOT NULL REFERENCES principals(id), created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS memberships (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, principal_id TEXT NOT NULL REFERENCES principals(id) ON DELETE CASCADE, role TEXT NOT NULL CHECK(role IN ('owner','admin','member','node','guest')), status TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL, UNIQUE(team_id, principal_id));
CREATE TABLE IF NOT EXISTS invitations (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, token_hash TEXT NOT NULL UNIQUE, role TEXT NOT NULL, recipient_email TEXT, invited_by TEXT NOT NULL REFERENCES principals(id), expires_at INTEGER NOT NULL, redeemed_at INTEGER, revoked_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS owner_recovery_claims (id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals(id), token_hash TEXT NOT NULL UNIQUE, expires_at INTEGER NOT NULL, redeemed_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS device_sessions (id TEXT PRIMARY KEY, principal_id TEXT NOT NULL REFERENCES principals(id) ON DELETE CASCADE, device_label TEXT NOT NULL, refresh_hash TEXT NOT NULL UNIQUE, revoked_at INTEGER, expires_at INTEGER NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS access_token_revocations (jti TEXT PRIMARY KEY, revoked_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS node_enrollment_grants (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, token_hash TEXT NOT NULL UNIQUE, issued_by TEXT NOT NULL, expires_at INTEGER NOT NULL, redeemed_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS nodes (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, principal_id TEXT NOT NULL REFERENCES principals(id) ON DELETE CASCADE, server_identity TEXT NOT NULL, display_name TEXT NOT NULL, ed25519_pubkey TEXT NOT NULL, pubkey_sha256 TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL, UNIQUE(team_id, server_identity));
CREATE TABLE IF NOT EXISTS network_boards (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, author_id TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, deleted_at INTEGER, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_bulletin_changes (seq INTEGER PRIMARY KEY AUTOINCREMENT, team_id TEXT NOT NULL, post_id TEXT NOT NULL, action TEXT NOT NULL, changed_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_messages (queue_ordinal INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, kind TEXT NOT NULL DEFAULT 'message' CHECK(kind IN ('message','skill','bulletin')), destination TEXT NOT NULL DEFAULT 'direct', mail_subject TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '', body TEXT NOT NULL, thread_id TEXT NOT NULL, parent_message_id TEXT, sender_kind TEXT NOT NULL DEFAULT 'human', sender_principal_id TEXT, sender_node_id TEXT, deleted_at INTEGER, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_message_recipients (team_id TEXT NOT NULL, message_id TEXT NOT NULL REFERENCES team_messages(id) ON DELETE CASCADE, recipient_id TEXT NOT NULL, dismissed_at INTEGER, inbox_unread INTEGER NOT NULL DEFAULT 1, mailbox_state_version INTEGER NOT NULL DEFAULT 0, receipt_state TEXT NOT NULL DEFAULT 'delivered', updated_at INTEGER NOT NULL, PRIMARY KEY(team_id, message_id, recipient_id));
CREATE TABLE IF NOT EXISTS team_message_revisions (id TEXT PRIMARY KEY, team_id TEXT NOT NULL, message_id TEXT NOT NULL REFERENCES team_messages(id) ON DELETE CASCADE, version INTEGER NOT NULL, body TEXT NOT NULL, edited_by TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(team_id, message_id, version));
CREATE TABLE IF NOT EXISTS team_mail_arrivals (seq INTEGER PRIMARY KEY AUTOINCREMENT, team_id TEXT NOT NULL, recipient_server_id TEXT NOT NULL, arrival_id TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS network_content_deletions (id TEXT PRIMARY KEY, team_id TEXT NOT NULL, resource_kind TEXT NOT NULL, resource_id TEXT NOT NULL, deleted_by TEXT NOT NULL, deleted_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_attachments (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, message_id TEXT, filename TEXT NOT NULL, content_type TEXT NOT NULL, declared_size INTEGER NOT NULL, uploaded_bytes INTEGER NOT NULL DEFAULT 0, expected_sha256 TEXT, actual_sha256 TEXT, status TEXT NOT NULL DEFAULT 'uploading' CHECK(status IN ('uploading','ready','orphaned','deleted')), storage_path TEXT NOT NULL, created_by TEXT NOT NULL, expires_at INTEGER NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_attachment_cleanup_queue (attachment_id TEXT PRIMARY KEY, storage_path TEXT NOT NULL, queued_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS team_skills (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, slug TEXT NOT NULL, title TEXT NOT NULL, pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0, latest_version INTEGER NOT NULL DEFAULT 1, created_by TEXT NOT NULL, updated_at INTEGER NOT NULL, UNIQUE(team_id, slug));
CREATE TABLE IF NOT EXISTS team_skill_versions (skill_id TEXT NOT NULL REFERENCES team_skills(id) ON DELETE CASCADE, version INTEGER NOT NULL, body TEXT NOT NULL, sha256 TEXT NOT NULL, created_by TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY(skill_id, version));
CREATE TABLE IF NOT EXISTS channels (id TEXT PRIMARY KEY, team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE, slug TEXT NOT NULL, name TEXT NOT NULL, visibility TEXT NOT NULL DEFAULT 'team', created_by TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE(team_id, slug));
CREATE TABLE IF NOT EXISTS channel_acl_entries (channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE, principal_id TEXT NOT NULL, permission TEXT NOT NULL CHECK(permission IN ('read','write','admin')), created_at INTEGER NOT NULL, PRIMARY KEY(channel_id, principal_id));
CREATE TABLE IF NOT EXISTS channel_messages (id TEXT PRIMARY KEY, channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE, author_id TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS audit_events (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT NOT NULL UNIQUE, team_id TEXT NOT NULL, actor_id TEXT NOT NULL, action TEXT NOT NULL, payload_json TEXT NOT NULL, prev_hash TEXT NOT NULL, event_hash TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS audit_chain_heads (team_id TEXT PRIMARY KEY, event_id TEXT NOT NULL, event_hash TEXT NOT NULL, sequence INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS team_message_search USING fts5(scope, subject, body, tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3 4');
CREATE TRIGGER IF NOT EXISTS team_message_search_insert AFTER INSERT ON team_messages BEGIN
    INSERT INTO team_message_search(rowid, scope, subject, body) VALUES (NEW.queue_ordinal, NEW.team_id, CASE WHEN NEW.kind='skill' THEN NEW.title ELSE NEW.mail_subject END, NEW.body);
END;
CREATE TRIGGER IF NOT EXISTS team_message_search_revision AFTER INSERT ON team_message_revisions BEGIN
    UPDATE team_message_search SET body=NEW.body WHERE rowid=(SELECT queue_ordinal FROM team_messages WHERE team_id=NEW.team_id AND id=NEW.message_id);
END;
CREATE TRIGGER IF NOT EXISTS team_message_search_delete AFTER INSERT ON network_content_deletions WHEN NEW.resource_kind='message' BEGIN
    DELETE FROM team_message_search WHERE rowid=(SELECT queue_ordinal FROM team_messages WHERE team_id=NEW.team_id AND id=NEW.resource_id);
END;
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: String, pub team_id: String, pub sequence: i64, pub actor_id: String, pub action: String,
    pub payload_json: String, pub prev_hash: String, pub event_hash: String, pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMessageRow {
    pub id: String, pub queue_ordinal: i64, pub team_id: String, pub kind: String, pub destination: String,
    pub mail_subject: String, pub title: String, pub body: String, pub thread_id: String,
    pub parent_message_id: Option<String>, pub sender_principal_id: Option<String>, pub created_at: i64,
}

pub const TEAM_HUB_TABLES: &[&str] = &[
    "schema_migrations",
    "hub_metadata",
    "managed_host_bindings",
    "bootstrap_delegations",
    "principals",
    "teams",
    "memberships",
    "invitations",
    "owner_recovery_claims",
    "device_sessions",
    "access_token_revocations",
    "node_enrollment_grants",
    "nodes",
    "network_boards",
    "team_bulletin_changes",
    "team_messages",
    "team_message_recipients",
    "team_message_revisions",
    "team_mail_arrivals",
    "network_content_deletions",
    "team_attachments",
    "team_attachment_cleanup_queue",
    "team_skills",
    "team_skill_versions",
    "channels",
    "channel_acl_entries",
    "channel_messages",
    "audit_events",
    "audit_chain_heads",
];

pub struct TeamHubDb { path: PathBuf, db: Arc<UnifiedMetaDb> }

pub fn now_unix() -> i64 { Utc::now().timestamp() }
pub fn unix_to_iso(ts: i64) -> String {
    chrono::DateTime::<Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339()
}
pub fn sha256_hex(data: &[u8]) -> String { hex::encode(Sha256::digest(data)) }
pub fn compute_hub_id(server_identity: &str) -> String {
    format!("hub_{}", &sha256_hex(server_identity.as_bytes())[..16])
}
fn new_id(prefix: &str) -> String { format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..16]) }
pub(crate) fn slugify_name(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in name.chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_alphanumeric() {
            out.push(low);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() { "general".into() } else { trimmed.chars().take(64).collect() }
}

/// Validates an OpenSSH `ssh-ed25519 <base64>` public key and returns `(canonical, sha256_hex)`.
pub fn parse_openssh_ed25519_pubkey(raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.to_ascii_uppercase().contains("PRIVATE KEY") { bail!("private key material is not accepted"); }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "ssh-ed25519" { bail!("ed25519 credential must be an OpenSSH public key"); }
    let wire = decode_std_base64(parts[1]).ok_or_else(|| anyhow!("invalid base64 ed25519 public key"))?;
    if wire.len() < 8 { bail!("ed25519 public key encoding is truncated"); }
    let alg_len = u32::from_be_bytes([wire[0], wire[1], wire[2], wire[3]]) as usize;
    if 4 + alg_len + 4 > wire.len() || &wire[4..4 + alg_len] != b"ssh-ed25519" { bail!("ed25519 public key algorithm mismatch"); }
    let off = 4 + alg_len;
    let key_len = u32::from_be_bytes([wire[off], wire[off + 1], wire[off + 2], wire[off + 3]]) as usize;
    if key_len != 32 || off + 4 + key_len != wire.len() { bail!("ed25519 public key length must be 32 bytes"); }
    Ok((format!("ssh-ed25519 {}", parts[1]), sha256_hex(&wire)))
}

pub(crate) fn decode_std_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 != 0 { return None; }
    let val = |b: u8| match b {
        b'A'..=b'Z' => Some(b - b'A'), b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52), b'+' => Some(62), b'/' => Some(63), _ => None,
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for ch in bytes.chunks_exact(4) {
        let (a, b) = (val(ch[0])?, val(ch[1])?);
        out.push((a << 2) | (b >> 4));
        if ch[2] != b'=' {
            let c = val(ch[2])?;
            out.push((b << 4) | (c >> 2));
            if ch[3] != b'=' { out.push((c << 6) | val(ch[3])?); }
        } else if ch[3] != b'=' { return None; }
    }
    Some(out)
}

fn init_team_hub_schema(db: &UnifiedMetaDb) -> Result<()> {
    db.init_subsystem_once("team_hub", |conn| {
        conn.execute_batch(SCHEMA_SQL)?;
        // Upgrade pre-existing `memberships` tables whose CHECK constraint lacked `'guest'`.
        let mem_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='memberships'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(sql) = mem_sql {
            if !sql.contains("'guest'") {
                conn.execute_batch(
                    "BEGIN IMMEDIATE;
                     CREATE TABLE memberships_migrated (
                         id TEXT PRIMARY KEY,
                         team_id TEXT NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
                         principal_id TEXT NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
                         role TEXT NOT NULL CHECK(role IN ('owner','admin','member','node','guest')),
                         status TEXT NOT NULL DEFAULT 'active',
                         created_at INTEGER NOT NULL,
                         UNIQUE(team_id, principal_id)
                     );
                     INSERT INTO memberships_migrated(id,team_id,principal_id,role,status,created_at)
                         SELECT id,team_id,principal_id,role,status,created_at FROM memberships;
                     DROP TABLE memberships;
                     ALTER TABLE memberships_migrated RENAME TO memberships;
                     COMMIT;",
                )?;
            }
        }
        let (ts, digest) = (now_unix(), sha256_hex(SCHEMA_SQL.as_bytes()));
        for (ver, name) in MIGRATIONS {
            let dig = sha256_hex(format!("{ver}:{name}:{digest}").as_bytes());
            conn.execute(
                "INSERT OR IGNORE INTO schema_migrations(version,name,sha256,applied_at) VALUES(?1,?2,?3,?4)",
                params![ver, name, dig, ts],
            )?;
        }
        conn.execute_batch(&format!("PRAGMA user_version = {LATEST_SCHEMA_VERSION};"))?;
        Ok(())
    })?;
    Ok(())
}

fn rebuild_fts_index(db: &UnifiedMetaDb) -> Result<()> {
    db.write(|conn| -> rusqlite::Result<()> {
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM team_message_search", [])?;
        tx.execute(
            "INSERT INTO team_message_search(rowid, scope, subject, body)
             SELECT queue_ordinal, team_id,
                    CASE WHEN kind='skill' THEN title ELSE mail_subject END,
                    body
             FROM team_messages
             WHERE deleted_at IS NULL",
            [],
        )?;
        tx.commit()
    })?;
    Ok(())
}

impl TeamHubDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
            #[cfg(unix)] {
                use std::os::unix::fs::PermissionsExt;
                if fs::symlink_metadata(parent)?.file_type().is_symlink() { bail!("Team Hub directory cannot be a symlink"); }
                fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
            }
        }
        if path.exists() {
            #[cfg(unix)] {
                let meta = fs::symlink_metadata(path)?;
                if meta.file_type().is_symlink() || !meta.is_file() { bail!("Team Hub database must be a regular file"); }
            }
        }
        let db = UnifiedMetaDb::open_at_path(path)?;
        init_team_hub_schema(&db)?;
        Ok(Self { path: path.to_path_buf(), db })
    }
    pub fn open_for_state_dir(state_dir: &Path, legacy_path: &Path) -> Result<Self> {
        let db = UnifiedMetaDb::open_for_state_dir(state_dir)?;
        init_team_hub_schema(&db)?;
        let imported = db.migrate_legacy_file_once("team_hub", legacy_path, TEAM_HUB_TABLES)?;
        if imported > 0 {
            rebuild_fts_index(&db)?;
        }
        let path = db.db_path().to_path_buf();
        Ok(Self { path, db })
    }
    pub fn path(&self) -> &Path { &self.path }
    pub fn unified_db(&self) -> &Arc<UnifiedMetaDb> { &self.db }
    pub fn verify_pragmas(&self) -> Result<(String, i64, i64, i64)> {
        self.db.read(|c| {
            Ok((c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?, c.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?,
                c.query_row("PRAGMA trusted_schema", [], |r| r.get(0))?, c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
        })
    }
    pub fn migration_versions(&self) -> Result<Vec<(i64, String)>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT version,name FROM schema_migrations ORDER BY version ASC")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn set_metadata(&self, key: &str, value: &str) -> Result<()> {
        self.db.write(|c| {
            c.execute("INSERT INTO hub_metadata(key,value,updated_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at", params![key, value, now_unix()])
        })?;
        Ok(())
    }
    pub fn get_metadata(&self, key: &str) -> Result<Option<String>> {
        self.db.read(|c| Ok(c.query_row("SELECT value FROM hub_metadata WHERE key=?1", params![key], |r| r.get(0)).optional()?))
    }
    pub fn create_bootstrap_delegation(&self, request_id: &str, proof_hash: &str, email: &str, display_name: &str, device_label: &str, transport: &str, ttl: i64) -> Result<String> {
        let (id, ts) = (new_id("bdel"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO bootstrap_delegations(id,request_id,proof_hash,recipient_email,display_name,device_label,transport,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![id, request_id, proof_hash, email, display_name, device_label, transport, ts + ttl, ts])
        })?;
        Ok(id)
    }
    pub fn redeem_bootstrap(&self, proof_hash: &str, team_name: &str, refresh_hash: &str) -> Result<(String, String, String)> {
        let ts = now_unix();
        self.db.write(|c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let row: Option<(String, String, String, String, i64, Option<i64>)> = tx.query_row(
                "SELECT id,recipient_email,display_name,device_label,expires_at,redeemed_at FROM bootstrap_delegations WHERE proof_hash=?1",
                params![proof_hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            ).optional()?;
            let (did, email, dname, dev, exp, red) = row.ok_or_else(|| anyhow!("invalid bootstrap proof"))?;
            if red.is_some() || exp <= ts { bail!("bootstrap proof expired or already redeemed"); }
            let (pid, tid, mid, sid) = (new_id("prn"), new_id("team"), new_id("mem"), new_id("dses"));
            tx.execute("UPDATE bootstrap_delegations SET redeemed_at=?1 WHERE id=?2", params![ts, did])?;
            tx.execute("INSERT INTO principals(id,kind,display_name,email,status,created_at) VALUES(?1,'human',?2,?3,'active',?4)", params![pid, dname, email, ts])?;
            tx.execute("INSERT INTO teams(id,name,owner_principal_id,created_at) VALUES(?1,?2,?3,?4)", params![tid, team_name, pid, ts])?;
            tx.execute("INSERT INTO memberships(id,team_id,principal_id,role,status,created_at) VALUES(?1,?2,?3,'owner','active',?4)", params![mid, tid, pid, ts])?;
            tx.execute("INSERT INTO device_sessions(id,principal_id,device_label,refresh_hash,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6)", params![sid, pid, dev, refresh_hash, ts + 30 * 86400, ts])?;
            tx.commit()?;
            Ok((pid, tid, sid))
        })
    }
    pub fn bootstrap_direct_owner(&self, email: &str, display_name: &str, team_name: &str, device_label: &str, refresh_hash: &str) -> Result<(String, String, String)> {
        let ts = now_unix();
        self.db.write(|c| {
            let (pid, tid, mid, sid) = (new_id("prn"), new_id("team"), new_id("mem"), new_id("dses"));
            c.execute("INSERT INTO principals(id,kind,display_name,email,status,created_at) VALUES(?1,'human',?2,?3,'active',?4)", params![pid, display_name, email, ts])?;
            c.execute("INSERT INTO teams(id,name,owner_principal_id,created_at) VALUES(?1,?2,?3,?4)", params![tid, team_name, pid, ts])?;
            c.execute("INSERT INTO memberships(id,team_id,principal_id,role,status,created_at) VALUES(?1,?2,?3,'owner','active',?4)", params![mid, tid, pid, ts])?;
            c.execute("INSERT INTO device_sessions(id,principal_id,device_label,refresh_hash,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6)", params![sid, pid, device_label, refresh_hash, ts + 30 * 86400, ts])?;
            Ok((pid, tid, sid))
        })
    }
    pub fn is_session_active(&self, session_id: &str, principal_id: &str, jti: &str) -> Result<bool> {
        self.db.read(|c| {
            if c.query_row("SELECT 1 FROM access_token_revocations WHERE jti=?1", params![jti], |r| r.get::<_, i64>(0)).optional()?.is_some() { return Ok(false); }
            Ok(c.query_row("SELECT 1 FROM device_sessions ds JOIN principals p ON p.id=ds.principal_id WHERE ds.id=?1 AND ds.principal_id=?2 AND ds.revoked_at IS NULL AND ds.expires_at>?3 AND p.status='active'", params![session_id, principal_id, now_unix()], |r| r.get::<_, i64>(0)).optional()?.is_some())
        })
    }
    pub fn revoke_session(&self, session_id: &str) -> Result<bool> {
        self.db.write(|c| Ok(c.execute("UPDATE device_sessions SET revoked_at=?1 WHERE id=?2 AND revoked_at IS NULL", params![now_unix(), session_id])? > 0))
    }
    pub fn rotate_refresh_session(&self, old_hash: &str, new_hash: &str) -> Result<(String, String)> {
        let ts = now_unix();
        self.db.write(|c| {
            let (sid, pid): (String, String) = c.query_row("SELECT id,principal_id FROM device_sessions WHERE refresh_hash=?1 AND revoked_at IS NULL AND expires_at>?2", params![old_hash, ts], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?.ok_or_else(|| anyhow!("invalid or expired refresh token"))?;
            c.execute("UPDATE device_sessions SET refresh_hash=?1, expires_at=?2 WHERE id=?3", params![new_hash, ts + 30 * 86400, sid])?;
            Ok((sid, pid))
        })
    }
    pub fn create_invitation(&self, team_id: &str, invited_by: &str, role: &str, email: Option<&str>, token_hash: &str, ttl: i64) -> Result<String> {
        let (id, ts) = (new_id("inv"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO invitations(id,team_id,token_hash,role,recipient_email,invited_by,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![id, team_id, token_hash, role, email, invited_by, ts + ttl, ts])
        })?;
        Ok(id)
    }
    pub fn redeem_invitation(&self, token_hash: &str, display_name: &str, email: &str, device_label: &str, refresh_hash: &str) -> Result<(String, String, String)> {
        let ts = now_unix();
        self.db.write(|c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let (inv_id, tid, role, exp, red, rev): (String, String, String, i64, Option<i64>, Option<i64>) = tx.query_row(
                "SELECT id,team_id,role,expires_at,redeemed_at,revoked_at FROM invitations WHERE token_hash=?1",
                params![token_hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            ).optional()?.ok_or_else(|| anyhow!("invalid invitation"))?;
            if red.is_some() || rev.is_some() || exp <= ts { bail!("invitation expired, revoked, or already redeemed"); }
            let (pid, mid, sid) = (new_id("prn"), new_id("mem"), new_id("dses"));
            tx.execute("UPDATE invitations SET redeemed_at=?1 WHERE id=?2", params![ts, inv_id])?;
            tx.execute("INSERT INTO principals(id,kind,display_name,email,status,created_at) VALUES(?1,'human',?2,?3,'active',?4)", params![pid, display_name, email, ts])?;
            tx.execute("INSERT INTO memberships(id,team_id,principal_id,role,status,created_at) VALUES(?1,?2,?3,?4,'active',?5)", params![mid, tid, pid, role, ts])?;
            tx.execute("INSERT INTO device_sessions(id,principal_id,device_label,refresh_hash,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6)", params![sid, pid, device_label, refresh_hash, ts + 30 * 86400, ts])?;
            tx.commit()?;
            Ok((pid, tid, sid))
        })
    }
    pub fn first_team_id(&self) -> Result<Option<String>> {
        self.db.read(|c| {
            Ok(c.query_row("SELECT id FROM teams ORDER BY created_at ASC, rowid ASC LIMIT 1", [], |r| r.get(0)).optional()?)
        })
    }
    pub fn get_membership_role(&self, team_id: &str, principal_id: &str) -> Result<Option<String>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT role FROM memberships WHERE team_id=?1 AND principal_id=?2 AND status='active'",
                params![team_id, principal_id],
                |r| r.get(0),
            ).optional()?)
        })
    }
    pub fn list_members(&self, team_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare(
                "SELECT m.principal_id, p.email, p.display_name, m.role, m.status
                 FROM memberships m JOIN principals p ON p.id=m.principal_id
                 WHERE m.team_id=?1 ORDER BY m.created_at ASC, m.rowid ASC"
            )?;
            let rows = st.query_map(params![team_id], |r| {
                let raw_role: String = r.get(3)?;
                let role = if raw_role == "node" { "automation".to_string() } else { raw_role };
                Ok(json!({
                    "principal_id": r.get::<_, String>(0)?,
                    "email": r.get::<_, Option<String>>(1)?,
                    "display_name": r.get::<_, String>(2)?,
                    "role": role,
                    "status": r.get::<_, String>(4)?,
                }))
            })?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn update_member(&self, team_id: &str, principal_id: &str, role: Option<&str>, status: Option<&str>) -> Result<Option<Value>> {
        self.db.write(|c| {
            let existing: Option<(String, String)> = c.query_row(
                "SELECT role, status FROM memberships WHERE team_id=?1 AND principal_id=?2",
                params![team_id, principal_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?;
            let Some((cur_role, cur_status)) = existing else { return Ok(None); };
            let next_role = role.unwrap_or(&cur_role);
            let next_status = status.unwrap_or(&cur_status);
            c.execute(
                "UPDATE memberships SET role=?1, status=?2 WHERE team_id=?3 AND principal_id=?4",
                params![next_role, next_status, team_id, principal_id],
            )?;
            let row = c.query_row(
                "SELECT m.principal_id, p.email, p.display_name, m.role, m.status
                 FROM memberships m JOIN principals p ON p.id=m.principal_id
                 WHERE m.team_id=?1 AND m.principal_id=?2",
                params![team_id, principal_id],
                |r| {
                    let rr: String = r.get(3)?;
                    let wire_role = if rr == "node" { "automation".to_string() } else { rr };
                    Ok(json!({
                        "principal_id": r.get::<_, String>(0)?,
                        "email": r.get::<_, Option<String>>(1)?,
                        "display_name": r.get::<_, String>(2)?,
                        "role": wire_role,
                        "status": r.get::<_, String>(4)?,
                    }))
                },
            ).optional()?;
            Ok(row)
        })
    }
    pub fn list_invitations(&self, team_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare(
                "SELECT id, recipient_email, role, invited_by, created_at, expires_at
                 FROM invitations
                 WHERE team_id=?1 AND redeemed_at IS NULL AND revoked_at IS NULL
                 ORDER BY created_at DESC"
            )?;
            let rows = st.query_map(params![team_id], |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "invitee_email": r.get::<_, Option<String>>(1)?.unwrap_or_else(|| "invitee@example.com".into()),
                    "role": r.get::<_, String>(2)?,
                    "issued_by_principal_id": r.get::<_, String>(3)?,
                    "created_at": unix_to_iso(r.get::<_, i64>(4)?),
                    "expires_at": unix_to_iso(r.get::<_, i64>(5)?),
                }))
            })?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn revoke_invitation(&self, team_id: &str, invitation_id: &str) -> Result<bool> {
        self.db.write(|c| {
            Ok(c.execute(
                "UPDATE invitations SET revoked_at=?1 WHERE team_id=?2 AND id=?3 AND revoked_at IS NULL AND redeemed_at IS NULL",
                params![now_unix(), team_id, invitation_id],
            )? > 0)
        })
    }
    pub fn get_channel_team_id(&self, channel_id: &str) -> Result<Option<String>> {
        self.db.read(|c| {
            Ok(c.query_row("SELECT team_id FROM channels WHERE id=?1", params![channel_id], |r| r.get(0)).optional()?)
        })
    }
    pub fn enroll_node(&self, team_id: &str, server_identity: &str, display_name: &str, openssh_ed25519: &str) -> Result<Value> {
        let (canonical_pk, pk_sha) = parse_openssh_ed25519_pubkey(openssh_ed25519)?;
        let ts = now_unix();
        self.db.write(|c| {
            let (pid, nid, mid) = (new_id("nprn"), new_id("node"), new_id("mem"));
            c.execute("INSERT INTO principals(id,kind,display_name,status,created_at) VALUES(?1,'node',?2,'active',?3)", params![pid, display_name, ts])?;
            c.execute("INSERT INTO memberships(id,team_id,principal_id,role,status,created_at) VALUES(?1,?2,?3,'node','active',?4)", params![mid, team_id, pid, ts])?;
            c.execute("INSERT INTO nodes(id,team_id,principal_id,server_identity,display_name,ed25519_pubkey,pubkey_sha256,status,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'active',?8)", params![nid, team_id, pid, server_identity, display_name, canonical_pk, pk_sha, ts])?;
            Ok(json!({ "id": nid, "team_id": team_id, "principal_id": pid, "server_identity": server_identity, "display_name": display_name, "pubkey_sha256": pk_sha }))
        })
    }
    pub fn list_nodes(&self, team_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT id,server_identity,display_name,pubkey_sha256,status,created_at FROM nodes WHERE team_id=?1 ORDER BY created_at ASC")?;
            let rows = st.query_map(params![team_id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "server_identity": r.get::<_, String>(1)?, "display_name": r.get::<_, String>(2)?, "pubkey_sha256": r.get::<_, String>(3)?, "status": r.get::<_, String>(4)?, "created_at": r.get::<_, i64>(5)? })))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn list_teams_for(&self, principal_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT t.id,t.name,m.role,t.created_at FROM teams t JOIN memberships m ON m.team_id=t.id WHERE m.principal_id=?1 AND m.status='active'")?;
            let rows = st.query_map(params![principal_id], |r| {
                let id: String = r.get(0)?;
                let name: String = r.get(1)?;
                let raw_role: String = r.get(2)?;
                let role = if raw_role == "node" { "automation".to_string() } else { raw_role };
                let created_at: i64 = r.get(3)?;
                Ok(json!({
                    "id": id,
                    "kind": "shared",
                    "slug": slugify_name(&name),
                    "display_name": name,
                    "name": name,
                    "role": role,
                    "status": "active",
                    "created_at": created_at,
                }))
            })?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn is_bootstrapped(&self) -> Result<bool> {
        self.db.read(|c| {
            let count: i64 = c.query_row("SELECT COUNT(*) FROM principals WHERE kind='human'", [], |r| r.get(0))?;
            Ok(count > 0)
        })
    }
    pub fn get_principal(&self, principal_id: &str) -> Result<Option<Value>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT id,kind,display_name,email,status FROM principals WHERE id=?1",
                params![principal_id],
                |r| Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "kind": r.get::<_, String>(1)?,
                    "display_name": r.get::<_, String>(2)?,
                    "email": r.get::<_, Option<String>>(3)?,
                    "status": r.get::<_, String>(4)?,
                })),
            ).optional()?)
        })
    }
    pub fn get_device_session(&self, session_id: &str) -> Result<Option<(Value, i64)>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT id,device_label,expires_at FROM device_sessions WHERE id=?1",
                params![session_id],
                |r| {
                    let id: String = r.get(0)?;
                    let label: String = r.get(1)?;
                    let exp: i64 = r.get(2)?;
                    Ok((json!({
                        "id": id,
                        "device_label": label,
                        "expires_at": unix_to_iso(exp),
                    }), exp))
                },
            ).optional()?)
        })
    }
    pub fn get_team(&self, team_id: &str) -> Result<Option<Value>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT id,name FROM teams WHERE id=?1",
                params![team_id],
                |r| {
                    let id: String = r.get(0)?;
                    let name: String = r.get(1)?;
                    Ok(json!({ "id": id, "name": name, "display_name": name, "slug": slugify_name(&name) }))
                },
            ).optional()?)
        })
    }
    pub fn get_message_recipients(&self, team_id: &str, message_id: &str) -> Result<Vec<(String, String, i64)>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT recipient_id,receipt_state,updated_at FROM team_message_recipients WHERE team_id=?1 AND message_id=?2 ORDER BY rowid ASC")?;
            let rows = st.query_map(params![team_id, message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn post_bulletin_with_seq(&self, team_id: &str, author_id: &str, title: &str, body: &str) -> Result<(String, i64, i64)> {
        let (id, ts) = (new_id("blt"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO network_boards(id,team_id,author_id,title,body,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![id, team_id, author_id, title, body, ts, ts])?;
            c.execute("INSERT INTO team_bulletin_changes(team_id,post_id,action,changed_at) VALUES(?1,?2,'created',?3)", params![team_id, id, ts])?;
            let seq = c.last_insert_rowid();
            Ok((id, seq, ts))
        })
    }
    pub fn list_bulletin_with_seq(&self, team_id: &str) -> Result<Vec<(String, i64, String, String, String, i64)>> {
        self.db.read(|c| {
            let mut st = c.prepare(
                "SELECT b.id, COALESCE((SELECT MAX(c.seq) FROM team_bulletin_changes c WHERE c.team_id=b.team_id AND c.post_id=b.id), b.rowid), b.author_id, b.title, b.body, b.created_at
                 FROM network_boards b WHERE b.team_id=?1 AND b.deleted_at IS NULL ORDER BY 2 ASC"
            )?;
            let rows = st.query_map(params![team_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn update_attachment_uploaded_bytes(&self, attachment_id: &str, uploaded_bytes: u64) -> Result<()> {
        self.db.write(|c| {
            c.execute("UPDATE team_attachments SET uploaded_bytes=?1 WHERE id=?2", params![uploaded_bytes as i64, attachment_id])
        })?;
        Ok(())
    }
    pub fn get_attachment_full(&self, team_id: &str, attachment_id: &str) -> Result<Option<Value>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT id,message_id,filename,content_type,declared_size,uploaded_bytes,expected_sha256,actual_sha256,status,storage_path,created_at FROM team_attachments WHERE team_id=?1 AND id=?2",
                params![team_id, attachment_id],
                |r| Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "message_id": r.get::<_, Option<String>>(1)?,
                    "filename": r.get::<_, String>(2)?,
                    "content_type": r.get::<_, String>(3)?,
                    "declared_size": r.get::<_, i64>(4)?,
                    "uploaded_bytes": r.get::<_, i64>(5)?,
                    "expected_sha256": r.get::<_, Option<String>>(6)?,
                    "actual_sha256": r.get::<_, Option<String>>(7)?,
                    "status": r.get::<_, String>(8)?,
                    "storage_path": r.get::<_, String>(9)?,
                    "created_at": r.get::<_, i64>(10)?,
                })),
            ).optional()?)
        })
    }
    pub fn get_team_skill(&self, team_id: &str, skill_id: &str) -> Result<Option<Value>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT s.id,s.slug,s.title,s.pinned,s.archived,s.latest_version,s.created_by,s.updated_at,
                        COALESCE((SELECT COUNT(*) FROM team_skill_versions v WHERE v.skill_id=s.id), 1),
                        COALESCE((SELECT LENGTH(CAST(v.body AS BLOB)) FROM team_skill_versions v WHERE v.skill_id=s.id AND v.version=s.latest_version), 1),
                        COALESCE((SELECT v.created_at FROM team_skill_versions v WHERE v.skill_id=s.id AND v.version=1), s.updated_at)
                 FROM team_skills s WHERE s.team_id=?1 AND s.id=?2",
                params![team_id, skill_id],
                |r| Ok(json!({
                    "id": r.get::<_, String>(0)?,
                    "slug": r.get::<_, String>(1)?,
                    "title": r.get::<_, String>(2)?,
                    "pinned": r.get::<_, i64>(3)? != 0,
                    "archived": r.get::<_, i64>(4)? != 0,
                    "latest_version": r.get::<_, i64>(5)?,
                    "created_by": r.get::<_, String>(6)?,
                    "updated_at": r.get::<_, i64>(7)?,
                    "versions_count": r.get::<_, i64>(8)?,
                    "body_bytes": r.get::<_, i64>(9)?,
                    "created_at": r.get::<_, i64>(10)?,
                })),
            ).optional()?)
        })
    }
    pub fn post_bulletin(&self, team_id: &str, author_id: &str, title: &str, body: &str) -> Result<Value> {
        let (id, ts) = (new_id("blt"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO network_boards(id,team_id,author_id,title,body,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![id, team_id, author_id, title, body, ts, ts])?;
            c.execute("INSERT INTO team_bulletin_changes(team_id,post_id,action,changed_at) VALUES(?1,?2,'created',?3)", params![team_id, id, ts])?;
            Ok(json!({ "id": id, "team_id": team_id, "author_id": author_id, "title": title, "body": body, "created_at": ts }))
        })
    }
    pub fn list_bulletin(&self, team_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT id,author_id,title,body,created_at FROM network_boards WHERE team_id=?1 AND deleted_at IS NULL ORDER BY created_at DESC")?;
            let rows = st.query_map(params![team_id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "author_id": r.get::<_, String>(1)?, "title": r.get::<_, String>(2)?, "body": r.get::<_, String>(3)?, "created_at": r.get::<_, i64>(4)? })))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn post_team_message(&self, team_id: &str, sender_id: &str, destination: &str, subject: &str, body: &str, parent_id: Option<&str>, recipients: &[String]) -> Result<(TeamMessageRow, i64)> {
        let (id, ts) = (format!("tmsg_{}", Uuid::new_v4().simple()), now_unix());
        self.db.write(|c| {
            let thread_id = parent_id.and_then(|pid| c.query_row("SELECT thread_id FROM team_messages WHERE team_id=?1 AND id=?2", params![team_id, pid], |r| r.get::<_, String>(0)).ok()).unwrap_or_else(|| id.clone());
            c.execute("INSERT INTO team_messages(id,team_id,kind,destination,mail_subject,title,body,thread_id,parent_message_id,sender_kind,sender_principal_id,created_at) VALUES(?1,?2,'message',?3,?4,'',?5,?6,?7,'human',?8,?9)", params![id, team_id, destination, subject, body, thread_id, parent_id, sender_id, ts])?;
            let ord = c.last_insert_rowid();
            let eff = if destination == "@@all" || recipients.is_empty() { vec!["@@all".to_string()] } else { recipients.to_vec() };
            let mut seq = 0i64;
            for rcpt in &eff {
                c.execute("INSERT OR IGNORE INTO team_message_recipients(team_id,message_id,recipient_id,updated_at) VALUES(?1,?2,?3,?4)", params![team_id, id, rcpt, ts])?;
                c.execute("INSERT INTO team_mail_arrivals(team_id,recipient_server_id,arrival_id,created_at) VALUES(?1,?2,?3,?4)", params![team_id, rcpt, id, ts])?;
                seq = c.last_insert_rowid();
            }
            Ok((TeamMessageRow { id, queue_ordinal: ord, team_id: team_id.into(), kind: "message".into(), destination: destination.into(), mail_subject: subject.into(), title: String::new(), body: body.into(), thread_id, parent_message_id: parent_id.map(ToString::to_string), sender_principal_id: Some(sender_id.into()), created_at: ts }, seq))
        })
    }
    pub fn get_team_message(&self, team_id: &str, message_id: &str) -> Result<Option<TeamMessageRow>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT id,queue_ordinal,team_id,kind,destination,mail_subject,title,body,thread_id,parent_message_id,sender_principal_id,created_at
                 FROM team_messages WHERE team_id=?1 AND id=?2 AND deleted_at IS NULL",
                params![team_id, message_id],
                Self::map_msg,
            ).optional()?)
        })
    }
    pub fn list_team_messages(&self, team_id: &str, limit: i64) -> Result<Vec<TeamMessageRow>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT id,queue_ordinal,team_id,kind,destination,mail_subject,title,body,thread_id,parent_message_id,sender_principal_id,created_at FROM team_messages WHERE team_id=?1 AND deleted_at IS NULL ORDER BY queue_ordinal DESC LIMIT ?2")?;
            let rows = st.query_map(params![team_id, limit], Self::map_msg)?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn list_team_messages_after(&self, team_id: &str, after_sequence: i64, limit: i64) -> Result<Vec<TeamMessageRow>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT id,queue_ordinal,team_id,kind,destination,mail_subject,title,body,thread_id,parent_message_id,sender_principal_id,created_at FROM team_messages WHERE team_id=?1 AND deleted_at IS NULL AND queue_ordinal>?2 ORDER BY queue_ordinal ASC LIMIT ?3")?;
            let rows = st.query_map(params![team_id, after_sequence, limit], Self::map_msg)?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn list_message_revisions(&self, team_id: &str, message_id: &str) -> Result<Vec<(i64, String, String, i64)>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT version,body,edited_by,created_at FROM team_message_revisions WHERE team_id=?1 AND message_id=?2 ORDER BY version ASC")?;
            let rows = st.query_map(params![team_id, message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn record_message_receipt(&self, team_id: &str, message_id: &str, actor_principal_id: &str, state: &str, recipient_id: Option<&str>) -> Result<Option<Vec<(String, String, i64)>>> {
        let ts = now_unix();
        self.db.write(|c| {
            let exists: Option<String> = c.query_row(
                "SELECT id FROM team_messages WHERE team_id=?1 AND id=?2 AND deleted_at IS NULL",
                params![team_id, message_id],
                |r| r.get(0),
            ).optional()?;
            if exists.is_none() {
                return Ok(None);
            }
            if let Some(rcpt) = recipient_id.filter(|s| !s.trim().is_empty() && *s != "@@all" && *s != "all") {
                let updated = c.execute(
                    "UPDATE team_message_recipients SET receipt_state=?1, inbox_unread=CASE WHEN ?1='read' THEN 0 ELSE inbox_unread END, updated_at=?2 WHERE team_id=?3 AND message_id=?4 AND recipient_id=?5",
                    params![state, ts, team_id, message_id, rcpt],
                )?;
                if updated == 0 {
                    c.execute(
                        "INSERT INTO team_message_recipients(team_id,message_id,recipient_id,inbox_unread,receipt_state,updated_at) VALUES(?1,?2,?3,?4,?5,?6)",
                        params![team_id, message_id, rcpt, if state == "read" { 0 } else { 1 }, state, ts],
                    )?;
                }
            } else {
                let updated = c.execute(
                    "UPDATE team_message_recipients SET receipt_state=?1, inbox_unread=CASE WHEN ?1='read' THEN 0 ELSE inbox_unread END, updated_at=?2 WHERE team_id=?3 AND message_id=?4 AND recipient_id NOT IN ('@@all','all')",
                    params![state, ts, team_id, message_id],
                )?;
                if updated == 0 {
                    let fallback = format!("human:{actor_principal_id}");
                    c.execute(
                        "INSERT INTO team_message_recipients(team_id,message_id,recipient_id,inbox_unread,receipt_state,updated_at) VALUES(?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(team_id,message_id,recipient_id) DO UPDATE SET receipt_state=excluded.receipt_state, inbox_unread=excluded.inbox_unread, updated_at=excluded.updated_at",
                        params![team_id, message_id, fallback, if state == "read" { 0 } else { 1 }, state, ts],
                    )?;
                }
            }
            let mut st = c.prepare(
                "SELECT recipient_id,receipt_state,updated_at FROM team_message_recipients WHERE team_id=?1 AND message_id=?2 AND recipient_id NOT IN ('@@all','all') ORDER BY rowid ASC"
            )?;
            let rows: Vec<(String, String, i64)> = st.query_map(params![team_id, message_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.filter_map(Result::ok).collect();
            Ok(Some(rows))
        })
    }
    pub fn search_team_messages_fts(&self, team_id: &str, query: &str, limit: i64) -> Result<Vec<TeamMessageRow>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT m.id,m.queue_ordinal,m.team_id,m.kind,m.destination,m.mail_subject,m.title,m.body,m.thread_id,m.parent_message_id,m.sender_principal_id,m.created_at FROM team_message_search s JOIN team_messages m ON m.queue_ordinal=s.rowid WHERE m.team_id=?1 AND m.deleted_at IS NULL AND team_message_search MATCH ?2 ORDER BY m.queue_ordinal DESC LIMIT ?3")?;
            let rows = st.query_map(params![team_id, query, limit], Self::map_msg)?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    fn map_msg(r: &rusqlite::Row<'_>) -> rusqlite::Result<TeamMessageRow> {
        Ok(TeamMessageRow { id: r.get(0)?, queue_ordinal: r.get(1)?, team_id: r.get(2)?, kind: r.get(3)?, destination: r.get(4)?, mail_subject: r.get(5)?, title: r.get(6)?, body: r.get(7)?, thread_id: r.get(8)?, parent_message_id: r.get(9)?, sender_principal_id: r.get(10)?, created_at: r.get(11)? })
    }
    pub fn add_message_revision(&self, team_id: &str, message_id: &str, edited_by: &str, new_body: &str) -> Result<i64> {
        self.db.write(|c| {
            let next_ver: i64 = c.query_row("SELECT COALESCE(MAX(version),0)+1 FROM team_message_revisions WHERE team_id=?1 AND message_id=?2", params![team_id, message_id], |r| r.get(0))?;
            c.execute("INSERT INTO team_message_revisions(id,team_id,message_id,version,body,edited_by,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![new_id("rev"), team_id, message_id, next_ver, new_body, edited_by, now_unix()])?;
            c.execute("UPDATE team_messages SET body=?1 WHERE team_id=?2 AND id=?3", params![new_body, team_id, message_id])?;
            Ok(next_ver)
        })
    }
    pub fn dismiss_message(&self, team_id: &str, message_id: &str, recipient_id: &str) -> Result<bool> {
        self.db.write(|c| Ok(c.execute("UPDATE team_message_recipients SET dismissed_at=?1, updated_at=?1 WHERE team_id=?2 AND message_id=?3 AND recipient_id=?4", params![now_unix(), team_id, message_id, recipient_id])? > 0))
    }
    pub fn set_mailbox_state(&self, team_id: &str, message_id: &str, recipient_id: &str, unread: bool) -> Result<i64> {
        let ts = now_unix();
        self.db.write(|c| {
            c.execute("UPDATE team_message_recipients SET inbox_unread=?1, mailbox_state_version=mailbox_state_version+1, updated_at=?2 WHERE team_id=?3 AND message_id=?4 AND recipient_id=?5", params![if unread { 1 } else { 0 }, ts, team_id, message_id, recipient_id])?;
            Ok(c.query_row("SELECT mailbox_state_version FROM team_message_recipients WHERE team_id=?1 AND message_id=?2 AND recipient_id=?3", params![team_id, message_id, recipient_id], |r| r.get(0))?)
        })
    }
    pub fn delete_message(&self, team_id: &str, message_id: &str, deleted_by: &str) -> Result<bool> {
        let ts = now_unix();
        self.db.write(|c| {
            let n = c.execute("UPDATE team_messages SET deleted_at=?1 WHERE team_id=?2 AND id=?3 AND deleted_at IS NULL", params![ts, team_id, message_id])?;
            if n > 0 { c.execute("INSERT INTO network_content_deletions(id,team_id,resource_kind,resource_id,deleted_by,deleted_at) VALUES(?1,?2,'message',?3,?4,?5)", params![new_id("del"), team_id, message_id, deleted_by, ts])?; }
            Ok(n > 0)
        })
    }
    pub fn get_thread(&self, team_id: &str, message_id: &str) -> Result<Vec<TeamMessageRow>> {
        self.db.read(|c| {
            let Some(tid) = c.query_row("SELECT thread_id FROM team_messages WHERE team_id=?1 AND id=?2", params![team_id, message_id], |r| r.get::<_, String>(0)).optional()? else { return Ok(Vec::new()); };
            let mut st = c.prepare("SELECT id,queue_ordinal,team_id,kind,destination,mail_subject,title,body,thread_id,parent_message_id,sender_principal_id,created_at FROM team_messages WHERE team_id=?1 AND thread_id=?2 AND deleted_at IS NULL ORDER BY queue_ordinal ASC")?;
            let rows = st.query_map(params![team_id, tid], Self::map_msg)?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn init_attachment(&self, team_id: &str, filename: &str, content_type: &str, declared_size: u64, expected_sha256: Option<&str>, storage_path: &str, created_by: &str) -> Result<String> {
        if declared_size > MAX_ATTACHMENT_BYTES { bail!("attachment exceeds 512 MiB limit"); }
        let (id, ts) = (new_id("att"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO team_attachments(id,team_id,filename,content_type,declared_size,expected_sha256,storage_path,created_by,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)", params![id, team_id, filename, content_type, declared_size as i64, expected_sha256, storage_path, created_by, ts + 3600, ts])
        })?;
        Ok(id)
    }
    pub fn finalize_attachment(&self, attachment_id: &str, uploaded_bytes: u64, actual_sha256: &str) -> Result<Value> {
        self.db.write(|c| {
            let (decl, exp): (i64, Option<String>) = c.query_row("SELECT declared_size,expected_sha256 FROM team_attachments WHERE id=?1", params![attachment_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if uploaded_bytes as i64 != decl { bail!("uploaded byte count mismatch"); }
            if let Some(e) = exp { if !e.eq_ignore_ascii_case(actual_sha256) { bail!("attachment sha256 mismatch"); } }
            c.execute("UPDATE team_attachments SET uploaded_bytes=?1, actual_sha256=?2, status='ready' WHERE id=?3", params![uploaded_bytes as i64, actual_sha256, attachment_id])?;
            Ok(json!({ "id": attachment_id, "status": "ready", "size": uploaded_bytes, "sha256": actual_sha256 }))
        })
    }
    pub fn get_attachment(&self, team_id: &str, attachment_id: &str) -> Result<Option<Value>> {
        self.db.read(|c| {
            Ok(c.query_row("SELECT id,filename,content_type,declared_size,uploaded_bytes,actual_sha256,status,storage_path FROM team_attachments WHERE team_id=?1 AND id=?2", params![team_id, attachment_id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "filename": r.get::<_, String>(1)?, "content_type": r.get::<_, String>(2)?, "declared_size": r.get::<_, i64>(3)?, "uploaded_bytes": r.get::<_, i64>(4)?, "sha256": r.get::<_, Option<String>>(5)?, "status": r.get::<_, String>(6)?, "storage_path": r.get::<_, String>(7)? }))).optional()?)
        })
    }
    pub fn reclaim_orphan_attachments(&self, cutoff_unix: i64) -> Result<usize> {
        self.db.write(|c| {
            let mut st = c.prepare("SELECT id,storage_path FROM team_attachments WHERE status='uploading' AND expires_at<=?1")?;
            let orphans: Vec<(String, String)> = st.query_map(params![cutoff_unix], |r| Ok((r.get(0)?, r.get(1)?)))?.filter_map(Result::ok).collect();
            drop(st);
            for (id, path) in &orphans {
                c.execute("UPDATE team_attachments SET status='orphaned' WHERE id=?1", params![id])?;
                c.execute("INSERT OR IGNORE INTO team_attachment_cleanup_queue(attachment_id,storage_path,queued_at) VALUES(?1,?2,?3)", params![id, path, cutoff_unix])?;
            }
            Ok(orphans.len())
        })
    }
    pub fn upsert_team_skill(&self, team_id: &str, slug: &str, title: &str, body: &str, actor: &str) -> Result<Value> {
        let (ts, dig) = (now_unix(), sha256_hex(body.as_bytes()));
        self.db.write(|c| {
            let existing: Option<(String, i64)> = c.query_row("SELECT id,latest_version FROM team_skills WHERE team_id=?1 AND slug=?2", params![team_id, slug], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            let (sid, ver) = match existing {
                Some((id, cur)) => { c.execute("UPDATE team_skills SET title=?1, latest_version=?2, updated_at=?3 WHERE id=?4", params![title, cur + 1, ts, id])?; (id, cur + 1) }
                None => { let id = new_id("skl"); c.execute("INSERT INTO team_skills(id,team_id,slug,title,latest_version,created_by,updated_at) VALUES(?1,?2,?3,?4,1,?5,?6)", params![id, team_id, slug, title, actor, ts])?; (id, 1) }
            };
            c.execute("INSERT INTO team_skill_versions(skill_id,version,body,sha256,created_by,created_at) VALUES(?1,?2,?3,?4,?5,?6)", params![sid, ver, body, dig, actor, ts])?;
            Ok(json!({ "id": sid, "team_id": team_id, "slug": slug, "title": title, "version": ver, "sha256": dig }))
        })
    }
    pub fn list_team_skills(&self, team_id: &str) -> Result<Vec<Value>> {
        self.db.read(|c| {
            let mut st = c.prepare(
                "SELECT s.id,s.slug,s.title,s.pinned,s.archived,s.latest_version,s.created_by,s.updated_at,
                        COALESCE((SELECT COUNT(*) FROM team_skill_versions v WHERE v.skill_id=s.id), 1),
                        COALESCE((SELECT LENGTH(CAST(v.body AS BLOB)) FROM team_skill_versions v WHERE v.skill_id=s.id AND v.version=s.latest_version), 1),
                        COALESCE((SELECT v.created_at FROM team_skill_versions v WHERE v.skill_id=s.id AND v.version=1), s.updated_at)
                 FROM team_skills s WHERE s.team_id=?1 ORDER BY s.pinned DESC, s.updated_at DESC"
            )?;
            let rows = st.query_map(params![team_id], |r| Ok(json!({
                "id": r.get::<_, String>(0)?,
                "slug": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?,
                "pinned": r.get::<_, i64>(3)? != 0,
                "archived": r.get::<_, i64>(4)? != 0,
                "latest_version": r.get::<_, i64>(5)?,
                "created_by": r.get::<_, String>(6)?,
                "updated_at": r.get::<_, i64>(7)?,
                "versions_count": r.get::<_, i64>(8)?,
                "body_bytes": r.get::<_, i64>(9)?,
                "created_at": r.get::<_, i64>(10)?,
            })))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn list_team_skill_versions(&self, skill_id: &str) -> Result<Vec<(i64, String, String, String, i64)>> {
        self.db.read(|c| {
            let mut st = c.prepare(
                "SELECT version,body,sha256,created_by,created_at FROM team_skill_versions WHERE skill_id=?1 ORDER BY version DESC"
            )?;
            let rows = st.query_map(params![skill_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn get_team_skill_version(&self, skill_id: &str, version: i64) -> Result<Option<(i64, String, String, String, i64)>> {
        self.db.read(|c| {
            Ok(c.query_row(
                "SELECT version,body,sha256,created_by,created_at FROM team_skill_versions WHERE skill_id=?1 AND version=?2",
                params![skill_id, version],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            ).optional()?)
        })
    }
    pub fn set_skill_flag(&self, team_id: &str, skill_id: &str, col: &str, val: bool) -> Result<bool> {
        let sql = match col {
            "pinned" => {
                if val {
                    "UPDATE team_skills SET pinned=1, archived=0, updated_at=?2 WHERE team_id=?3 AND id=?4 AND (?1=1 OR 1=1)"
                } else {
                    "UPDATE team_skills SET pinned=?1, updated_at=?2 WHERE team_id=?3 AND id=?4"
                }
            }
            "archived" => {
                if val {
                    "UPDATE team_skills SET archived=1, pinned=0, updated_at=?2 WHERE team_id=?3 AND id=?4 AND (?1=1 OR 1=1)"
                } else {
                    "UPDATE team_skills SET archived=?1, updated_at=?2 WHERE team_id=?3 AND id=?4"
                }
            }
            _ => bail!("invalid flag"),
        };
        self.db.write(|c| Ok(c.execute(sql, params![if val { 1 } else { 0 }, now_unix(), team_id, skill_id])? > 0))
    }
    pub fn create_channel(&self, team_id: &str, slug: &str, name: &str, actor: &str) -> Result<Value> {
        let (id, ts) = (new_id("ch"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO channels(id,team_id,slug,name,created_by,created_at) VALUES(?1,?2,?3,?4,?5,?6)", params![id, team_id, slug, name, actor, ts])?;
            c.execute("INSERT INTO channel_acl_entries(channel_id,principal_id,permission,created_at) VALUES(?1,?2,'admin',?3)", params![id, actor, ts])?;
            Ok(json!({ "id": id, "team_id": team_id, "slug": slug, "name": name, "created_at": ts }))
        })
    }
    pub fn post_channel_message(&self, channel_id: &str, author_id: &str, body: &str) -> Result<Value> {
        let (id, ts) = (new_id("cmsg"), now_unix());
        self.db.write(|c| {
            c.execute("INSERT INTO channel_messages(id,channel_id,author_id,body,created_at) VALUES(?1,?2,?3,?4,?5)", params![id, channel_id, author_id, body, ts])
        })?;
        Ok(json!({ "id": id, "channel_id": channel_id, "author_id": author_id, "body": body, "created_at": ts }))
    }
    pub fn append_audit_event(&self, team_id: &str, actor_id: &str, action: &str, payload: &Value) -> Result<AuditEntry> {
        let (ts, id, pjson) = (now_unix(), new_id("aud"), serde_json::to_string(payload)?);
        self.db.write(|c| {
            let (prev, seq) = c.query_row("SELECT event_hash,sequence FROM audit_chain_heads WHERE team_id=?1", params![team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).optional()?.unwrap_or_else(|| ("0".repeat(64), 0));
            let next = seq + 1;
            let hash = sha256_hex(format!("{prev}|{next}|{team_id}|{actor_id}|{action}|{pjson}").as_bytes());
            c.execute("INSERT INTO audit_events(id,team_id,actor_id,action,payload_json,prev_hash,event_hash,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![id, team_id, actor_id, action, pjson, prev, hash, ts])?;
            c.execute("INSERT INTO audit_chain_heads(team_id,event_id,event_hash,sequence,updated_at) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(team_id) DO UPDATE SET event_id=excluded.event_id, event_hash=excluded.event_hash, sequence=excluded.sequence, updated_at=excluded.updated_at", params![team_id, id, hash, next, ts])?;
            Ok(AuditEntry { id, team_id: team_id.into(), sequence: next, actor_id: actor_id.into(), action: action.into(), payload_json: pjson, prev_hash: prev, event_hash: hash, created_at: ts })
        })
    }
    pub fn list_audit_events(&self, team_id: &str, limit: i64) -> Result<Vec<AuditEntry>> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT id,team_id,seq,actor_id,action,payload_json,prev_hash,event_hash,created_at FROM audit_events WHERE team_id=?1 ORDER BY seq DESC LIMIT ?2")?;
            let rows = st.query_map(params![team_id, limit], |r| Ok(AuditEntry { id: r.get(0)?, team_id: r.get(1)?, sequence: r.get(2)?, actor_id: r.get(3)?, action: r.get(4)?, payload_json: r.get(5)?, prev_hash: r.get(6)?, event_hash: r.get(7)?, created_at: r.get(8)? }))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
    }
    pub fn verify_audit_chain(&self, team_id: &str) -> Result<bool> {
        self.db.read(|c| {
            let mut st = c.prepare("SELECT actor_id,action,payload_json,prev_hash,event_hash FROM audit_events WHERE team_id=?1 ORDER BY seq ASC")?;
            let (mut expected_prev, mut seq) = ("0".repeat(64), 0i64);
            for row in st.query_map(params![team_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))? {
                let (actor, action, payload, prev, hash) = row?;
                seq += 1;
                if prev != expected_prev || sha256_hex(format!("{prev}|{seq}|{team_id}|{actor}|{action}|{payload}").as_bytes()) != hash { return Ok(false); }
                expected_prev = hash;
            }
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_openssh_ed25519() -> String {
        let mut wire = Vec::new();
        wire.extend_from_slice(&(11u32).to_be_bytes());
        wire.extend_from_slice(b"ssh-ed25519");
        wire.extend_from_slice(&(32u32).to_be_bytes());
        wire.extend_from_slice(&[7u8; 32]);
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for ch in wire.chunks(3) {
            let n = ((ch[0] as u32) << 16) | ((ch.get(1).copied().unwrap_or(0) as u32) << 8) | (ch.get(2).copied().unwrap_or(0) as u32);
            b64.push(T[((n >> 18) & 63) as usize] as char);
            b64.push(T[((n >> 12) & 63) as usize] as char);
            b64.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
            b64.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
        }
        format!("ssh-ed25519 {b64} test@host")
    }

    #[test]
    fn hardened_db_23_migrations_fts5_attachments_skills_and_audit_chain() {
        let dir = tempfile::tempdir().unwrap();
        let db = TeamHubDb::open(&dir.path().join("hub/team-hub.sqlite3")).unwrap();
        let (jm, fk, ts, uv) = db.verify_pragmas().unwrap();
        assert_eq!((jm.to_ascii_lowercase().as_str(), fk, ts, uv), ("wal", 1, 0, 23));
        assert_eq!(db.migration_versions().unwrap().len(), 23);

        let (owner, team, _sid) = db.bootstrap_direct_owner("a@example.com", "Alice", "Core", "Mac", &sha256_hex(b"r1")).unwrap();
        assert!(db.enroll_node(&team, "srv_node_001", "Node-1", &sample_openssh_ed25519()).is_ok());
        assert!(db.enroll_node(&team, "srv_bad", "Bad", "-----BEGIN OPENSSH PRIVATE KEY-----").is_err());

        let (m1, seq1) = db.post_team_message(&team, &owner, "@@all", "Deploy plan", "rollout quantum kernel", None, &[]).unwrap();
        assert!(seq1 >= 1 && db.search_team_messages_fts(&team, "quantum", 10).unwrap().len() == 1);
        assert_eq!(db.add_message_revision(&team, &m1.id, &owner, "rollout photon engine").unwrap(), 1);
        assert_eq!(db.search_team_messages_fts(&team, "photon", 10).unwrap().len(), 1);
        assert_eq!(db.set_mailbox_state(&team, &m1.id, "@@all", false).unwrap(), 1);
        assert!(db.dismiss_message(&team, &m1.id, "@@all").unwrap() && db.delete_message(&team, &m1.id, &owner).unwrap());
        assert!(db.search_team_messages_fts(&team, "photon", 10).unwrap().is_empty());

        let att = db.init_attachment(&team, "bin.tar", "application/octet-stream", 4, Some(&sha256_hex(b"abcd")), "/tmp/x", &owner).unwrap();
        assert!(db.finalize_attachment(&att, 4, &sha256_hex(b"abcd")).is_ok());
        assert!(db.init_attachment(&team, "huge", "application/octet-stream", MAX_ATTACHMENT_BYTES + 1, None, "/tmp/h", &owner).is_err());
        let sk1 = db.upsert_team_skill(&team, "deploy", "Deploy v1", "step1", &owner).unwrap();
        let sk2 = db.upsert_team_skill(&team, "deploy", "Deploy v2", "step2", &owner).unwrap();
        assert_eq!((sk1["version"].as_i64(), sk2["version"].as_i64()), (Some(1), Some(2)));
        db.append_audit_event(&team, &owner, "team.created", &json!({"team": team})).unwrap();
        db.append_audit_event(&team, &owner, "skill.updated", &json!({"v": 2})).unwrap();
        assert!(db.verify_audit_chain(&team).unwrap());
    }
}
