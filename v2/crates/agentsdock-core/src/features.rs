use agentsdock_proto::{
    Event, QueuedTurn, Session, WorkspaceGitFile, WorkspaceGitSnapshot,
};
use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::str::FromStr;
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

/// Guarantees that late async responses from an abandoned server profile or chat selection
/// can NEVER mutate the newly active server/chat state (exact parity with RendererProfileScope).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileScopeFence {
    pub profile_id: String,
    pub profile_generation: u64,
    pub switch_epoch: u64,
}

impl ProfileScopeFence {
    pub fn matches(&self, current: &ProfileScopeFence) -> bool {
        self.profile_id == current.profile_id
            && self.profile_generation == current.profile_generation
            && self.switch_epoch == current.switch_epoch
    }
}

/// Exact parity with Electron/Mobile sessionSort:
/// unarchived before archived -> pinned before unpinned -> shared folder_order -> folder alpha -> sort_order -> created_at.
pub fn sort_sessions(sessions: &mut [Session], shared_folder_order: &[String]) {
    let folder_rank: HashMap<String, usize> = shared_folder_order
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.to_lowercase(), idx))
        .collect();

    sessions.sort_by(|a, b| {
        a.archived
            .cmp(&b.archived)
            .then_with(|| {
                if !a.archived && !b.archived {
                    (!a.pinned).cmp(&(!b.pinned))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| {
                let fa = if a.archived || a.pinned {
                    String::new()
                } else {
                    a.folder
                        .as_deref()
                        .unwrap_or("General")
                        .to_lowercase()
                };
                let fb = if b.archived || b.pinned {
                    String::new()
                } else {
                    b.folder
                        .as_deref()
                        .unwrap_or("General")
                        .to_lowercase()
                };
                let ra = folder_rank.get(&fa).copied().unwrap_or(usize::MAX);
                let rb = folder_rank.get(&fb).copied().unwrap_or(usize::MAX);
                ra.cmp(&rb).then_with(|| fa.cmp(&fb))
            })
            .then_with(|| a.sort_order.cmp(&b.sort_order))
            .then_with(|| {
                a.created_at
                    .as_deref()
                    .unwrap_or(&a.id)
                    .cmp(b.created_at.as_deref().unwrap_or(&b.id))
            })
    });
}

/// Reorders queued turns deterministically by moving `queued_id` to `new_index`.
pub fn reorder_queued_turns(turns: &mut Vec<QueuedTurn>, queued_id: &str, new_index: usize) -> bool {
    let Some(pos) = turns.iter().position(|t| t.id == queued_id) else {
        return false;
    };
    let item = turns.remove(pos);
    let target = new_index.min(turns.len());
    turns.insert(target, item);
    for (idx, t) in turns.iter_mut().enumerate() {
        t.position = idx as i64;
    }
    true
}

/// Parses 5-field (standard UNIX cron: `min hour dom month dow`) or 6/7-field cron expressions
/// and computes the next upcoming UTC firing timestamp.
pub fn parse_and_next_cron(expr: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let trimmed = expr.trim();
    let fields: Vec<&str> = trimmed.split_whitespace().collect();
    let normalized = match fields.len() {
        5 => format!("0 {}", trimmed),
        6 | 7 => trimmed.to_string(),
        _ => bail!("invalid cron expression '{}': expected 5 to 7 fields", expr),
    };
    let schedule = cron::Schedule::from_str(&normalized)
        .map_err(|e| anyhow!("invalid cron expression '{}': {}", expr, e))?;
    schedule
        .after(&after)
        .next()
        .ok_or_else(|| anyhow!("cron expression '{}' has no future occurrence", expr))
}

/// Real Workspace Git inspection & mutation engine with staleness-fingerprint fencing
/// (rejects commit if repository state changed between review and mutation, per APP_DEV_OPERATIONS.md).
pub struct WorkspaceGitEngine;

impl WorkspaceGitEngine {
    pub fn snapshot(repo_dir: &Path) -> Result<WorkspaceGitSnapshot> {
        let branch = git_stdout(repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "HEAD".into());
        let head_oid =
            git_stdout(repo_dir, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unborn".into());
        let porcelain = git_stdout(repo_dir, &["status", "--porcelain=v1", "-uall"])?;

        let mut files = Vec::new();
        let mut has_conflicts = false;
        let mut fp_hasher = Sha256::new();
        fp_hasher.update(head_oid.as_bytes());
        fp_hasher.update(b"\n");

        let staged_stats = git_numstat(repo_dir, true);
        let unstaged_stats = git_numstat(repo_dir, false);

        for line in porcelain.lines() {
            if line.len() < 4 {
                continue;
            }
            fp_hasher.update(line.as_bytes());
            fp_hasher.update(b"\n");
            let bytes = line.as_bytes();
            let x = bytes[0] as char;
            let y = bytes[1] as char;
            let path = line[3..].trim().to_string();

            let is_conflict = matches!((x, y), ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D'));
            if is_conflict {
                has_conflicts = true;
            }

            if x != ' ' && x != '?' {
                let (additions, deletions) = staged_stats.get(&path).copied().unwrap_or((0, 0));
                let diff_preview = if files.len() < 24 {
                    Self::diff(repo_dir, &path, true)
                        .ok()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(6000).collect())
                } else {
                    None
                };
                files.push(WorkspaceGitFile {
                    path: path.clone(),
                    status: git_code_status(x, is_conflict),
                    staged: true,
                    additions,
                    deletions,
                    diff_preview,
                });
            }
            if y != ' ' || x == '?' {
                let (additions, deletions) = unstaged_stats.get(&path).copied().unwrap_or((0, 0));
                let diff_preview = if files.len() < 24 {
                    if x == '?' {
                        std::fs::read_to_string(repo_dir.join(&path))
                            .ok()
                            .map(|body| {
                                body.lines()
                                    .take(80)
                                    .map(|l| format!("+{}", l))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                    } else {
                        Self::diff(repo_dir, &path, false)
                            .ok()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.chars().take(6000).collect())
                    }
                } else {
                    None
                };
                files.push(WorkspaceGitFile {
                    path,
                    status: if x == '?' {
                        "untracked".into()
                    } else {
                        git_code_status(y, is_conflict)
                    },
                    staged: false,
                    additions,
                    deletions,
                    diff_preview,
                });
            }
        }

        let status_fingerprint = hex::encode(&fp_hasher.finalize()[..12]);
        Ok(WorkspaceGitSnapshot {
            branch,
            head_oid,
            status_fingerprint,
            files,
            has_conflicts,
        })
    }

    pub fn stage(repo_dir: &Path, path: &str) -> Result<WorkspaceGitSnapshot> {
        git_stdout(repo_dir, &["add", "--", path])?;
        Self::snapshot(repo_dir)
    }

    pub fn unstage(repo_dir: &Path, path: &str) -> Result<WorkspaceGitSnapshot> {
        // Works both on repos with commits and unborn HEAD
        if git_stdout(repo_dir, &["restore", "--staged", "--", path]).is_err() {
            git_stdout(repo_dir, &["rm", "--cached", "--", path])?;
        }
        Self::snapshot(repo_dir)
    }

    pub fn diff(repo_dir: &Path, path: &str, staged: bool) -> Result<String> {
        if staged {
            git_stdout(repo_dir, &["diff", "--cached", "--", path])
        } else {
            git_stdout(repo_dir, &["diff", "--", path])
        }
    }

    /// Commits ONLY if the current repository fingerprint matches `expected_fingerprint`
    /// and there are no unresolved merge conflicts.
    pub fn commit_fenced(
        repo_dir: &Path,
        message: &str,
        expected_fingerprint: &str,
    ) -> Result<String> {
        let current = Self::snapshot(repo_dir)?;
        if current.has_conflicts {
            bail!("cannot commit while merge conflicts remain unresolved");
        }
        if current.status_fingerprint != expected_fingerprint {
            bail!(
                "repository changed since review (expected {}, actual {}); refresh before committing",
                expected_fingerprint,
                current.status_fingerprint
            );
        }
        if !current.files.iter().any(|f| f.staged) {
            bail!("no staged files to commit");
        }
        git_stdout(repo_dir, &["commit", "-m", message])?;
        git_stdout(repo_dir, &["rev-parse", "HEAD"])
    }
}

fn git_code_status(code: char, conflict: bool) -> String {
    if conflict {
        return "conflicted".into();
    }
    match code {
        'A' => "added".into(),
        'D' => "deleted".into(),
        'R' => "renamed".into(),
        _ => "modified".into(),
    }
}

fn git_numstat(repo_dir: &Path, staged: bool) -> HashMap<String, (usize, usize)> {
    let args: &[&str] = if staged {
        &["diff", "--cached", "--numstat"]
    } else {
        &["diff", "--numstat"]
    };
    let mut map = HashMap::new();
    if let Ok(out) = git_stdout(repo_dir, args) {
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 {
                let add = parts[0].parse::<usize>().unwrap_or(0);
                let del = parts[1].parse::<usize>().unwrap_or(0);
                map.insert(parts[2].to_string(), (add, del));
            }
        }
    }
    map
}

fn git_stdout(repo_dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .current_dir(repo_dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Real Ed25519 + X25519 identity for AgentsDock Secure Peer v1 pairing & invitation proof.
pub struct SecurePeerIdentity {
    signing_key: SigningKey,
    x25519_secret: X25519Secret,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SignedPeerInvite {
    pub version: u8,
    pub peer_id: String,
    pub endpoint: String,
    pub ed25519_pub_hex: String,
    pub x25519_pub_hex: String,
    pub nonce_hex: String,
    pub signature_hex: String,
}

impl SecurePeerIdentity {
    pub fn generate() -> Self {
        let mut csprng = OsRng;
        let signing_key = SigningKey::generate(&mut csprng);
        let x25519_secret = X25519Secret::random_from_rng(csprng);
        Self {
            signing_key,
            x25519_secret,
        }
    }

    pub fn peer_id(&self) -> String {
        let digest = Sha256::digest(self.signing_key.verifying_key().as_bytes());
        format!("peer_{}", hex::encode(&digest[..12]))
    }

    pub fn ed25519_pub_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().as_bytes())
    }

    pub fn x25519_pub_hex(&self) -> String {
        hex::encode(X25519Public::from(&self.x25519_secret).as_bytes())
    }

    pub fn create_signed_invite(&self, endpoint: &str) -> SignedPeerInvite {
        let nonce_hex = hex::encode(uuid::Uuid::new_v4().as_bytes());
        let ed_pub = self.ed25519_pub_hex();
        let x_pub = self.x25519_pub_hex();
        let peer_id = self.peer_id();
        let canonical = format!("v1|{}|{}|{}|{}|{}", peer_id, endpoint, ed_pub, x_pub, nonce_hex);
        let sig = self.signing_key.sign(canonical.as_bytes());
        SignedPeerInvite {
            version: 1,
            peer_id,
            endpoint: endpoint.to_string(),
            ed25519_pub_hex: ed_pub,
            x25519_pub_hex: x_pub,
            nonce_hex,
            signature_hex: hex::encode(sig.to_bytes()),
        }
    }

    pub fn verify_invite(invite: &SignedPeerInvite) -> Result<()> {
        if invite.version != 1 {
            bail!("unsupported invite version {}", invite.version);
        }
        let pub_bytes: [u8; 32] = hex::decode(&invite.ed25519_pub_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid ed25519 pubkey length"))?;
        let sig_bytes: [u8; 64] = hex::decode(&invite.signature_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid signature length"))?;
        let vk = VerifyingKey::from_bytes(&pub_bytes)?;
        let expected_id = format!("peer_{}", hex::encode(&Sha256::digest(vk.as_bytes())[..12]));
        if expected_id != invite.peer_id {
            bail!("peer_id does not match ed25519 public key");
        }
        let canonical = format!(
            "v1|{}|{}|{}|{}|{}",
            invite.peer_id,
            invite.endpoint,
            invite.ed25519_pub_hex,
            invite.x25519_pub_hex,
            invite.nonce_hex
        );
        vk.verify(canonical.as_bytes(), &Signature::from_bytes(&sig_bytes))?;
        Ok(())
    }

    pub fn shared_secret_hex(&self, peer_x25519_pub_hex: &str) -> Result<String> {
        let bytes: [u8; 32] = hex::decode(peer_x25519_pub_hex)?
            .try_into()
            .map_err(|_| anyhow!("invalid x25519 pubkey length"))?;
        let peer_pub = X25519Public::from(bytes);
        let shared = self.x25519_secret.diffie_hellman(&peer_pub);
        Ok(hex::encode(shared.as_bytes()))
    }
}

// ============================================================================
// Chat Export Engine (Markdown, CSP-Hardened HTML, JSONL)
// ============================================================================

pub fn export_session_markdown(session: &Session, events: &[Event]) -> String {
    let mut out = format!("# {}\n\n- Session: `{}`\n- Backend: `{}`\n\n---\n\n", session.title, session.id, session.backend.as_str());
    for ev in events {
        if crate::timeline::is_internal_hidden_event(ev) {
            continue;
        }
        match ev.event_type.as_str() {
            "turn_started" | "user_message" => {
                if let Some(ref p) = ev.prompt {
                    out.push_str(&format!("## User ({})\n\n{}\n\n", ev.ts, p));
                }
            }
            "assistant_message" | "result" => {
                if let Some(t) = ev.text.as_deref().or(ev.result_text.as_deref()) {
                    out.push_str(&format!("## Assistant ({})\n\n{}\n\n", ev.ts, t));
                }
            }
            "tool_result" => {
                let name = ev.tool_name.as_deref().unwrap_or("tool");
                let body = ev.output.as_deref().unwrap_or("");
                out.push_str(&format!("### Tool: `{}`\n\n```\n{}\n```\n\n", name, body));
            }
            _ => {}
        }
    }
    out
}

pub fn export_session_html(session: &Session, events: &[Event]) -> String {
    let mut parts = Vec::new();
    for ev in events {
        if crate::timeline::is_internal_hidden_event(ev) {
            continue;
        }
        if let Some(ref p) = ev.prompt {
            parts.push(format!(
                "<article class=\"user\"><h3>User</h3><pre>{}</pre></article>",
                escape_html(p)
            ));
        } else if let Some(t) = ev.text.as_deref().or(ev.result_text.as_deref()) {
            parts.push(format!(
                "<article class=\"assistant\"><h3>Assistant</h3><div>{}</div></article>",
                escape_html(t)
            ));
        }
    }
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data:\"><title>{}</title><style>body{{background:#2f343e;color:#dce0e5;font-family:system-ui,sans-serif;max-width:850px;margin:24px auto;padding:0 20px}}article.user{{background:#282c33;border:1px solid #464b57;border-radius:6px;padding:12px}}</style></head><body><h1>{}</h1>{}</body></html>\n",
        escape_html(&session.title),
        escape_html(&session.title),
        parts.join("\n")
    )
}

pub fn export_session_jsonl(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentsdock_proto::Backend;

    #[test]
    fn session_sorting_folder_order_and_cron_next_run() {
        let mut list = vec![
            Session {
                id: "s_arch".into(),
                title: "Archived".into(),
                archived: true,
                folder: Some("Alpha".into()),
                ..Default::default()
            },
            Session {
                id: "s_b".into(),
                title: "B".into(),
                folder: Some("Beta".into()),
                ..Default::default()
            },
            Session {
                id: "s_pin".into(),
                title: "Pinned".into(),
                pinned: true,
                folder: Some("Beta".into()),
                ..Default::default()
            },
            Session {
                id: "s_a".into(),
                title: "A".into(),
                folder: Some("Alpha".into()),
                ..Default::default()
            },
        ];
        sort_sessions(&mut list, &["Beta".into(), "Alpha".into()]);
        let ids: Vec<&str> = list.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["s_pin", "s_b", "s_a", "s_arch"]);

        let now = Utc::now();
        let next = parse_and_next_cron("*/5 * * * *", now).unwrap();
        assert!(next > now);
    }

    #[test]
    fn secure_peer_ed25519_invite_and_ecdh_shared_secret() {
        let alice = SecurePeerIdentity::generate();
        let bob = SecurePeerIdentity::generate();
        let invite = alice.create_signed_invite("quic://100.64.0.1:7851");
        SecurePeerIdentity::verify_invite(&invite).unwrap();

        let mut tampered = invite.clone();
        tampered.endpoint = "quic://evil.example:7851".into();
        assert!(SecurePeerIdentity::verify_invite(&tampered).is_err());

        let s1 = alice.shared_secret_hex(&bob.x25519_pub_hex()).unwrap();
        let s2 = bob.shared_secret_hex(&alice.x25519_pub_hex()).unwrap();
        assert_eq!(s1, s2);
    }

    #[test]
    fn workspace_git_staleness_guard_blocks_unreviewed_commit() {
        let dir = tempfile::tempdir().unwrap();
        git_stdout(dir.path(), &["init"]).unwrap();
        git_stdout(dir.path(), &["config", "user.email", "test@agentsdock.local"]).unwrap();
        git_stdout(dir.path(), &["config", "user.name", "Tester"]).unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();

        let snap1 = WorkspaceGitEngine::stage(dir.path(), "a.txt").unwrap();
        // Modify working tree AFTER review without refreshing fingerprint
        std::fs::write(dir.path().join("b.txt"), "unreviewed\n").unwrap();
        assert!(WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "stale commit",
            &snap1.status_fingerprint
        )
        .is_err());

        // Refresh fingerprint -> commit succeeds
        let snap2 = WorkspaceGitEngine::snapshot(dir.path()).unwrap();
        let oid = WorkspaceGitEngine::commit_fenced(
            dir.path(),
            "reviewed commit",
            &snap2.status_fingerprint,
        )
        .unwrap();
        assert_eq!(oid.len(), 40);
    }

    #[test]
    fn export_html_escapes_script_and_sets_strict_csp() {
        let s = Session {
            id: "s1".into(),
            title: "<script>alert(1)</script>".into(),
            backend: Backend::Claude,
            ..Default::default()
        };
        let html = export_session_html(&s, &[]);
        assert!(html.contains("Content-Security-Policy"));
        assert!(!html.contains("<script>alert(1)</script>"));
    }
}
