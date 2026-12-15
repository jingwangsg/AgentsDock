//! Private cache for immutable session attachments, never live workspace files.
use super::MediaWindow;
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const DIRECTORY: &str = "preview-cache-v1";
const MAX_ENTRY: usize = 128 * 1024 * 1024;
const MAX_METADATA: usize = 64 * 1024;
// SHA-256, one line of JSON metadata, then the unmodified response body.
const FRAMING: usize = 32 + 1;

#[derive(Clone)]
pub(super) struct Preview {
    pub headers: HeaderMap,
    pub bytes: Bytes,
    pub total: u64,
    pub expires: SystemTime,
}

impl MediaWindow {
    pub(super) fn cache_path(&self, root: &Path) -> Option<PathBuf> {
        let source = &self.source;
        let identity = source
            .server_identity
            .as_deref()
            .filter(|s| !s.is_empty())?;
        // A profile generation is local to one process. Only the same validated
        // endpoint and credentials may recover its windows after a relaunch.
        let key = serde_json::to_vec(&(
            &source.server_url,
            identity,
            source.token_hash,
            &source.path,
            self.range,
        ))
        .ok()?;
        let owner = hex::encode(Sha256::digest(&source.profile_id));
        let name = format!("{owner}-{}.preview", hex::encode(Sha256::digest(key)));
        Some(root.join(DIRECTORY).join(name))
    }
}

pub(super) fn purge(root: &Path, profile_id: &str) {
    let prefix = hex::encode(Sha256::digest(profile_id));
    if let Ok(entries) = fs::read_dir(root.join(DIRECTORY)) {
        for item in entries.flatten() {
            if item.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(item.path());
            }
        }
    }
}

pub(super) fn expiration(headers: &HeaderMap) -> Option<SystemTime> {
    let mut immutable = false;
    let mut seconds = 31_536_000;
    for value in headers.get_all("cache-control") {
        for directive in value.to_str().ok()?.split(',') {
            let (name, arg) = directive.split_once('=').unwrap_or((directive, ""));
            match name.trim().to_ascii_lowercase().as_str() {
                "no-store" | "no-cache" => return None,
                "immutable" => immutable = true,
                "max-age" => seconds = seconds.min(arg.trim().trim_matches('"').parse().ok()?),
                _ => {}
            }
        }
    }
    (immutable && seconds > 0).then(|| SystemTime::now() + Duration::from_secs(seconds))
}

impl Preview {
    // Metadata and body must belong to this exact file/range even on a damaged cache.
    fn checksum(path: &Path, metadata: &[u8], bytes: &[u8]) -> [u8; 32] {
        Sha256::new()
            .chain_update(path.file_name().unwrap().as_encoded_bytes())
            .chain_update(metadata)
            .chain_update(bytes)
            .finalize()
            .into()
    }

    pub(super) fn read(path: &Path) -> Result<Self> {
        let mut file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(
            (FRAMING as u64..=(MAX_ENTRY + MAX_METADATA + FRAMING) as u64).contains(&size),
            "invalid preview size"
        );
        let mut raw = vec![0; size as usize];
        file.read_exact(&mut raw)?;
        let (digest, rest) = raw.split_at(32);
        let split = rest
            .iter()
            .take(MAX_METADATA + 1)
            .position(|c| *c == b'\n')
            .context("missing metadata")?;
        let metadata = &rest[..split];
        ensure!(
            digest == Self::checksum(path, metadata, &rest[split + 1..]),
            "invalid preview"
        );
        let (expires, total, fields): (SystemTime, u64, Vec<(String, Vec<u8>)>) =
            serde_json::from_slice(metadata)?;
        ensure!(expires > SystemTime::now(), "expired preview");
        let mut headers = HeaderMap::new();
        for (key, value) in fields {
            headers.append(
                HeaderName::from_bytes(key.as_bytes())?,
                HeaderValue::from_bytes(&value)?,
            );
        }
        let _ = file.set_modified(SystemTime::now());
        Ok(Self {
            headers,
            total,
            expires,
            bytes: Bytes::from(raw).slice(FRAMING + split..),
        })
    }

    pub(super) fn write(&self, path: &Path) -> Result<()> {
        if self.bytes.len() > MAX_ENTRY {
            return Ok(());
        }
        let fields: Vec<_> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_bytes()))
            .collect();
        let metadata = serde_json::to_vec(&(self.expires, self.total, fields))?;
        ensure!(metadata.len() <= MAX_METADATA, "oversize metadata");
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&Self::checksum(path, &metadata, &self.bytes))?;
        file.write_all(&metadata)?;
        file.write_all(b"\n")?;
        file.write_all(&self.bytes)?;
        file.persist(path)?;
        trim(dir, 512 * 1024 * 1024, 512)
    }
}

fn trim(dir: &Path, budget: u64, count: usize) -> Result<()> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)?.flatten() {
        if let Ok(info) = item.metadata() {
            if info.is_file() {
                entries.push((info.modified()?, info.len(), item.path()));
            }
        }
    }
    entries.sort_unstable_by_key(|item| std::cmp::Reverse(item.0));
    let mut bytes = 0;
    for (index, (_, size, path)) in entries.into_iter().enumerate() {
        bytes += size;
        if index >= count || bytes > budget {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_revalidation_overrides_immutable() {
        for directive in ["no-store", "NO-CACHE", "max-age=0", "max-age=invalid"] {
            let mut headers = HeaderMap::new();
            headers.append(
                "cache-control",
                HeaderValue::from_static("private, immutable"),
            );
            headers.append("cache-control", HeaderValue::from_static(directive));
            assert!(expiration(&headers).is_none());
        }
    }

    #[test]
    fn damaged_entries_miss_and_eviction_keeps_recent_data_within_both_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.preview");
        let entry = Preview {
            headers: HeaderMap::new(),
            bytes: Bytes::from_static(b"clip"),
            total: 4,
            expires: SystemTime::now() + Duration::from_secs(60),
        };
        entry.write(&path).unwrap();
        assert_eq!(Preview::read(&path).unwrap().bytes, entry.bytes);
        let mut raw = fs::read(&path).unwrap();
        *raw.last_mut().unwrap() ^= 1;
        fs::write(&path, raw).unwrap();
        assert!(Preview::read(&path).is_err());
        fs::File::open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let recent = dir.path().join("new.preview");
        fs::write(&recent, b"new").unwrap();
        trim(dir.path(), 1024, 1).unwrap();
        assert!(!path.exists() && recent.exists());
        trim(dir.path(), 2, 1).unwrap();
        assert!(!recent.exists());
    }
}
