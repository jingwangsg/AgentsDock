//! Native macOS desktop auto-updater matching `electron/src/main/updater.ts`
//! and `electron/src/main/updater-feed.mjs` SemVer track precedence.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

const DEFAULT_RELEASES_ATOM_URL: &str = "https://github.com/ZhengyiLuo/AgentsDock/releases.atom";
const CURRENT_VERSION: &str = "2.0.0";
const MAX_FEED_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibleRelease {
    pub version: String,
    pub track: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrackFile {
    track: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateStatus {
    pub state: String,
    pub channel: String,
    pub track: String,
    pub current_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloaded_at: Option<String>,
    pub cancelable: bool,
    pub server_updates: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_update_message: Option<String>,
}

pub struct AppUpdater {
    user_data_dir: PathBuf,
    http: reqwest::Client,
    status: Mutex<AppUpdateStatus>,
    downloaded_pkg_path: Mutex<Option<PathBuf>>,
    cancellation_epoch: AtomicU64,
}

impl AppUpdater {
    pub fn new(user_data_dir: PathBuf, http: reqwest::Client) -> Arc<Self> {
        let track = read_track(&user_data_dir);
        let status = AppUpdateStatus {
            state: "idle".to_string(),
            // load-bearing: `check()` only queries the Atom feed and does not auto-download a `.pkg`,
            // so defaulting to `development` prevents the UI from locking on `direct` + `available`.
            channel: "development".to_string(),
            track: track.clone(),
            current_version: CURRENT_VERSION.to_string(),
            available_version: None,
            progress: None,
            message: Some(track_message(&track)),
            checked_at: None,
            downloaded_at: None,
            cancelable: false,
            server_updates: Vec::new(),
            server_update_message: None,
        };
        Arc::new(Self {
            user_data_dir,
            http,
            status: Mutex::new(status),
            downloaded_pkg_path: Mutex::new(None),
            cancellation_epoch: AtomicU64::new(0),
        })
    }

    pub fn status_json(&self) -> Value {
        let mut s = self.status.lock().clone();
        s.cancelable = match s.state.as_str() {
            "checking" | "downloading" | "downloaded" | "installing" => true,
            "available" => s.channel == "direct",
            _ => false,
        };
        serde_json::to_value(s).unwrap_or_else(|_| json!({ "state": "idle" }))
    }

    pub fn track(&self) -> String {
        self.status.lock().track.clone()
    }

    pub fn set_track(&self, track: &str) -> Result<Value> {
        if track != "stable" && track != "beta" {
            return Err(anyhow!("Unknown update channel."));
        }
        {
            let mut s = self.status.lock();
            if matches!(s.state.as_str(), "checking" | "downloading" | "installing") {
                return Err(anyhow!(
                    "Wait for the current update operation to finish before changing channels."
                ));
            }
            write_track(&self.user_data_dir, track);
            if s.state == "downloaded" {
                self.cancellation_epoch.fetch_add(1, Ordering::SeqCst);
                *self.downloaded_pkg_path.lock() = None;
            }
            s.track = track.to_string();
            s.state = "idle".to_string();
            s.available_version = None;
            s.progress = None;
            s.downloaded_at = None;
            s.checked_at = None;
            s.message = Some(track_message(track));
        }
        Ok(self.status_json())
    }

    pub fn cancel(&self) -> Value {
        self.cancellation_epoch.fetch_add(1, Ordering::SeqCst);
        *self.downloaded_pkg_path.lock() = None;
        {
            let mut s = self.status.lock();
            s.state = "idle".to_string();
            s.available_version = None;
            s.progress = None;
            s.downloaded_at = None;
            s.message = Some("Update canceled. Check for updates when you are ready.".to_string());
        }
        self.status_json()
    }

    pub fn set_server_updates(&self, updates: Vec<Value>, error: Option<String>) {
        let mut s = self.status.lock();
        s.server_updates = updates;
        s.server_update_message = error;
    }

    pub fn upsert_server_update(&self, record: Value, error: Option<String>) {
        let mut s = self.status.lock();
        if let Some(pid) = record.get("profileId").and_then(|v| v.as_str()) {
            if let Some(slot) = s
                .server_updates
                .iter_mut()
                .find(|entry| entry.get("profileId").and_then(|v| v.as_str()) == Some(pid))
            {
                *slot = record;
            } else {
                s.server_updates.push(record);
            }
        }
        s.server_update_message = error;
    }

    pub async fn check(&self, feed_url_override: Option<&str>) -> Value {
        let epoch = self.cancellation_epoch.load(Ordering::SeqCst);
        let track = {
            let mut s = self.status.lock();
            s.state = "checking".to_string();
            s.progress = None;
            s.message = Some("Checking for updates…".to_string());
            s.track.clone()
        };

        let feed_url = feed_url_override
            .map(String::from)
            .or_else(|| std::env::var("AGENTSDOCK_UPDATE_FEED_URL").ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| DEFAULT_RELEASES_ATOM_URL.to_string());

        let fetch_res = self.fetch_feed(&feed_url).await;
        if self.cancellation_epoch.load(Ordering::SeqCst) != epoch {
            return self.status_json();
        }

        let now = Utc::now().to_rfc3339();
        match fetch_res {
            Ok(feed_xml) => {
                let candidate = if track == "beta" {
                    newest_compatible_release_from_atom(&feed_xml)
                } else {
                    newest_stable_release_from_atom(&feed_xml)
                };
                let mut s = self.status.lock();
                s.checked_at = Some(now);
                match candidate {
                    Some(rel) if is_newer_version(&rel.version, &s.current_version) => {
                        if s.channel == "direct" {
                            s.channel = "development".to_string();
                        }
                        s.state = "available".to_string();
                        s.available_version = Some(rel.version.clone());
                        s.message = Some(format!(
                            "AgentsDock {} ({}) is available.",
                            rel.version, rel.track
                        ));
                    }
                    Some(rel) => {
                        s.state = "not-available".to_string();
                        s.available_version = None;
                        s.message = Some(format!(
                            "AgentsDock {} is up to date (latest {}: {}).",
                            s.current_version, track, rel.version
                        ));
                    }
                    None => {
                        s.state = "not-available".to_string();
                        s.available_version = None;
                        s.message = Some("No published releases found on the selected channel.".to_string());
                    }
                }
            }
            Err(err) => {
                let mut s = self.status.lock();
                s.checked_at = Some(now);
                s.state = "error".to_string();
                s.message = Some(format!("Update check failed: {err}"));
            }
        }
        self.status_json()
    }

    /// Downloads a verified `.pkg` artifact from the given URL (checking optional SHA-256)
    /// and prepares it for installation.
    pub async fn download_package(&self, url: &str, expected_sha256: Option<&str>) -> Result<PathBuf> {
        let epoch = self.cancellation_epoch.load(Ordering::SeqCst);
        {
            let mut s = self.status.lock();
            s.channel = "direct".to_string();
            s.state = "downloading".to_string();
            s.progress = Some(0.0);
            s.message = Some("Downloading AgentsDock update…".to_string());
        }
        match self.download_package_inner(url, expected_sha256, epoch).await {
            Ok(target) => Ok(target),
            Err(err) => {
                if self.cancellation_epoch.load(Ordering::SeqCst) == epoch {
                    let mut s = self.status.lock();
                    s.state = "error".to_string();
                    s.progress = None;
                    s.message = Some(format!("Update download failed: {err}"));
                }
                Err(err)
            }
        }
    }

    async fn download_package_inner(
        &self,
        url: &str,
        expected_sha256: Option<&str>,
        epoch: u64,
    ) -> Result<PathBuf> {
        let resp = self.http.get(url).send().await.context("downloading update package")?;
        if !resp.status().is_success() {
            return Err(anyhow!("Update package download failed ({})", resp.status()));
        }
        let total = resp.content_length().unwrap_or(0);
        let dir = self.user_data_dir.join("updates");
        std::fs::create_dir_all(&dir)?;
        let target = dir.join(format!("AgentsDock-update-{epoch}.pkg"));
        let mut file = tokio::fs::File::create(&target).await?;
        let mut hasher = Sha256::new();
        let mut downloaded: u64 = 0;
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            if self.cancellation_epoch.load(Ordering::SeqCst) != epoch {
                let _ = tokio::fs::remove_file(&target).await;
                return Err(anyhow!("Update download canceled"));
            }
            let bytes = chunk?;
            hasher.update(&bytes);
            file.write_all(&bytes).await?;
            downloaded += bytes.len() as u64;
            if total > 0 {
                self.status.lock().progress = Some((downloaded as f64 / total as f64) * 100.0);
            }
        }
        file.flush().await?;
        let digest = hex::encode(hasher.finalize());
        if let Some(exp) = expected_sha256 {
            let want = exp.trim().to_ascii_lowercase();
            if !want.is_empty() && digest != want {
                let _ = tokio::fs::remove_file(&target).await;
                return Err(anyhow!("Update package SHA-256 mismatch (expected {want}, got {digest})"));
            }
        }
        *self.downloaded_pkg_path.lock() = Some(target.clone());
        {
            let mut s = self.status.lock();
            s.channel = "direct".to_string();
            s.state = "downloaded".to_string();
            s.progress = Some(100.0);
            s.downloaded_at = Some(Utc::now().to_rfc3339());
            s.message = Some("Update verified and ready to install.".to_string());
        }
        Ok(target)
    }

    /// Launches a previously downloaded & verified macOS `.pkg` installer, or opens the
    /// release page if only version metadata is available.
    pub fn install(&self) -> Result<bool> {
        let pkg = self.downloaded_pkg_path.lock().clone();
        if let Some(path) = pkg {
            if path.exists() {
                self.status.lock().state = "installing".to_string();
                #[cfg(target_os = "macos")]
                {
                    std::process::Command::new("/usr/bin/open")
                        .arg(&path)
                        .spawn()
                        .context("launching macOS installer for update package")?;
                }
                return Ok(true);
            }
        }
        let (state_str, available) = {
            let s = self.status.lock();
            (s.state.clone(), s.available_version.clone())
        };
        if matches!(state_str.as_str(), "available" | "downloaded") {
            if let Some(ver) = available {
                let url = format!("https://github.com/ZhengyiLuo/AgentsDock/releases/tag/v{ver}");
                #[cfg(target_os = "macos")]
                {
                    let _ = std::process::Command::new("/usr/bin/open").arg(&url).spawn();
                }
                let _ = url;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn fetch_feed(&self, url: &str) -> Result<String> {
        let resp = self
            .http
            .get(url)
            .header("Accept", "application/atom+xml, application/xml, text/xml")
            .header("User-Agent", format!("AgentsDock-WebView/{CURRENT_VERSION}"))
            .send()
            .await
            .context("fetching releases feed")?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {}", resp.status()));
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > MAX_FEED_BYTES {
            return Err(anyhow!("Release feed exceeds {} bytes", MAX_FEED_BYTES));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn track_message(track: &str) -> String {
    if track == "beta" {
        "Subscribed to Beta releases (includes newer stable promotions).".to_string()
    } else {
        "Subscribed to Stable releases.".to_string()
    }
}

fn read_track(dir: &std::path::Path) -> String {
    let path = dir.join("update-track.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(parsed) = serde_json::from_str::<TrackFile>(&raw) {
            if parsed.track == "stable" || parsed.track == "beta" {
                return parsed.track;
            }
        }
    }
    "beta".to_string()
}

fn write_track(dir: &std::path::Path, track: &str) {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join("update-track.json");
    if let Ok(data) = serde_json::to_vec_pretty(&TrackFile {
        track: track.to_string(),
    }) {
        let _ = std::fs::write(path, data);
    }
}

/// Exact SemVer port of `electron/src/main/updater-feed.mjs`:
/// parses `X.Y.Z` or `X.Y.Z-beta.N` (no leading zeros).
pub fn parse_release_version(version: &str) -> Option<(u64, u64, u64, Option<u64>)> {
    let (core, beta) = match version.split_once("-beta.") {
        Some((c, b)) => {
            if b.is_empty() || b.starts_with('0') || !b.bytes().all(|ch| ch.is_ascii_digit()) {
                return None;
            }
            (c, Some(b.parse::<u64>().ok()?))
        }
        None => {
            if version.contains('-') {
                return None;
            }
            (version, None)
        }
    };
    let mut parts = core.split('.');
    let major = parse_canonical_u64(parts.next()?)?;
    let minor = parse_canonical_u64(parts.next()?)?;
    let patch = parse_canonical_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, beta))
}

fn parse_canonical_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse::<u64>().ok()
}

pub fn cmp_release_versions(
    a: (u64, u64, u64, Option<u64>),
    b: (u64, u64, u64, Option<u64>),
) -> std::cmp::Ordering {
    (a.0, a.1, a.2)
        .cmp(&(b.0, b.1, b.2))
        .then_with(|| match (a.3, b.3) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater, // stable outranks same-core beta
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(x), Some(y)) => x.cmp(&y),
        })
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let Some(c) = parse_release_version(candidate) else {
        return false;
    };
    let cur = if let Some(parsed) = parse_release_version(current) {
        parsed
    } else if let Some((core, _pre)) = current.split_once('-') {
        // Non-beta prereleases (e.g. `2.0.0-alpha.1`) rank below `2.0.0-beta.1` and `2.0.0`.
        let Some((maj, min, pat, _)) = parse_release_version(core) else {
            return true;
        };
        (maj, min, pat, Some(0))
    } else {
        return true;
    };
    cmp_release_versions(c, cur) == std::cmp::Ordering::Greater
}

fn extract_tag_versions(feed: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = "/releases/tag/";
    let mut rest = feed;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let end = after
            .find(|c: char| matches!(c, '"' | '\'' | '/' | '?' | '#' | '<' | '>' | ' '))
            .unwrap_or(after.len());
        let raw = after[..end].trim_start_matches('v');
        if !raw.is_empty() {
            out.push(raw.to_string());
        }
        rest = &after[end..];
    }
    out
}

pub fn newest_compatible_release_from_atom(feed: &str) -> Option<CompatibleRelease> {
    newest_release_from_atom(feed, false)
}

pub fn newest_stable_release_from_atom(feed: &str) -> Option<CompatibleRelease> {
    let mut best: Option<(String, (u64, u64, u64, Option<u64>))> = None;
    for ver in extract_tag_versions(feed) {
        let Some(parsed) = parse_release_version(&ver) else {
            continue;
        };
        if parsed.3.is_some() {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, b)| cmp_release_versions(parsed, *b) == std::cmp::Ordering::Greater)
        {
            best = Some((ver, parsed));
        }
    }
    best.map(|(version, _)| CompatibleRelease {
        version,
        track: "stable".to_string(),
    })
}

fn newest_release_from_atom(feed: &str, beta_only: bool) -> Option<CompatibleRelease> {
    let mut best: Option<(String, (u64, u64, u64, Option<u64>))> = None;
    for ver in extract_tag_versions(feed) {
        let Some(parsed) = parse_release_version(&ver) else {
            continue;
        };
        if beta_only && parsed.3.is_none() {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, b)| cmp_release_versions(parsed, *b) == std::cmp::Ordering::Greater)
        {
            best = Some((ver, parsed));
        }
    }
    best.map(|(version, parsed)| CompatibleRelease {
        version,
        track: if parsed.3.is_none() { "stable" } else { "beta" }.to_string(),
    })
}
