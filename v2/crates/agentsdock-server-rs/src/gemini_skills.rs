//! Hub Antigravity skills discovery, deterministic gzipped tarball packaging,
//! bomb-safe atomic installation, and `/api/admin/antigravity-skills*` routes.
//! Mirrors `server/hub_antigravity_skills.py`.

use crate::store::ServerStore;
use anyhow::{anyhow, bail, Result};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

pub const SYNCED_DIR_NAME: &str = "hub-antigravity-skills";
pub const LOCAL_EXTRA_DIR_NAME: &str = "hub-antigravity-skills-local";
pub const MANIFEST_FILENAME: &str = "manifest.json";
pub const MAX_COMPRESSED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_UNCOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_SKILLS: usize = 512;
pub const MAX_FILES: usize = 8192;
pub const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_SKILLS_JSON_DEPTH: usize = 8;

const SKIP_DIR_NAMES: &[&str] = &[
    ".git", ".venv", "__pycache__", "node_modules", ".pytest_cache", ".mypy_cache", ".ruff_cache",
];
const SKIP_FILE_NAMES: &[&str] = &[".DS_Store"];
const SKIP_FILE_SUFFIXES: &[&str] = &[".pyc", ".pyo"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillsManifest {
    pub digest: Option<String>,
    pub count: usize,
    pub skills: Vec<String>,
    pub file_count: usize,
    pub synced_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SkillsBundle {
    pub digest: String,
    pub tarball: Vec<u8>,
    pub skill_names: Vec<String>,
    pub file_count: usize,
}

fn install_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn is_safe_skill_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && name != "."
        && name != ".."
        && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

pub fn is_valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a tar member path sits strictly inside `.agents/skills/<safe_skill_name>/...`.
pub fn validate_archive_member_path(raw: &str) -> Result<Vec<String>> {
    if raw.is_empty() || raw.contains('\0') || raw.contains('\\') || raw.starts_with('/') {
        bail!("Unsafe Antigravity skill archive path: {raw:?}");
    }
    let normalized = raw.trim_start_matches("./");
    let parts: Vec<String> = normalized.split('/').filter(|s| !s.is_empty()).map(ToString::to_string).collect();
    if parts.iter().any(|p| p.is_empty() || p == "." || p == "..") {
        bail!("Unsafe Antigravity skill archive path: {raw:?}");
    }
    if parts.len() < 3 || parts[0] != ".agents" || parts[1] != "skills" || !is_safe_skill_name(&parts[2]) {
        bail!("Archive path outside .agents/skills/<name>: {raw:?}");
    }
    Ok(parts)
}

fn resolve_path(raw: &str, base: &Path, home: &Path) -> Option<PathBuf> {
    let text = raw.trim();
    if text.is_empty() { return None; }
    let cand = if text == "~" {
        home.to_path_buf()
    } else if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        home.join(rest)
    } else {
        let p = Path::new(text);
        if p.is_absolute() { p.to_path_buf() } else { base.join(p) }
    };
    std::fs::canonicalize(cand).ok()
}

const MAX_NESTED_SKILL_DEPTH: usize = 3;

fn register_dir_skills_recursive(
    directory: &Path,
    skills: &mut BTreeMap<String, PathBuf>,
    native_names: &mut Option<&mut BTreeSet<String>>,
    include_only: Option<&HashSet<String>>,
    exclude: &HashSet<String>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    let Ok(resolved) = std::fs::canonicalize(directory) else { return; };
    if !resolved.is_dir() || !visited.insert(resolved.clone()) { return; }
    if resolved.join("SKILL.md").is_file() {
        let name = directory.file_name().and_then(|n| n.to_str()).filter(|n| is_safe_skill_name(n))
            .or_else(|| resolved.file_name().and_then(|n| n.to_str()))
            .unwrap_or("")
            .to_string();
        if is_safe_skill_name(&name)
            && include_only.map(|inc| inc.contains(&name)).unwrap_or(true)
            && !exclude.contains(&name)
            && skills.len() < MAX_SKILLS
        {
            skills.entry(name.clone()).or_insert(resolved.clone());
            if let Some(set) = native_names.as_deref_mut() { set.insert(name); }
        }
    }
    if depth >= MAX_NESTED_SKILL_DEPTH || skills.len() >= MAX_SKILLS { return; }
    let Ok(rd) = std::fs::read_dir(&resolved) else { return; };
    let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    children.sort();
    for child in children {
        if skills.len() >= MAX_SKILLS { break; }
        let Some(name) = child.file_name().and_then(|n| n.to_str()).map(ToString::to_string) else { continue };
        if name.starts_with('.') || SKIP_DIR_NAMES.contains(&name.as_str()) { continue; }
        let Ok(target) = std::fs::canonicalize(&child) else { continue };
        if !target.is_dir() { continue; }
        if target.join("SKILL.md").is_file() {
            if is_safe_skill_name(&name)
                && include_only.map(|inc| inc.contains(&name)).unwrap_or(true)
                && !exclude.contains(&name)
            {
                skills.entry(name.clone()).or_insert(target.clone());
                if let Some(set) = native_names.as_deref_mut() { set.insert(name); }
            }
        }
        register_dir_skills_recursive(&child, skills, native_names, include_only, exclude, visited, depth + 1);
    }
}

fn register_dir_skills(
    directory: &Path,
    skills: &mut BTreeMap<String, PathBuf>,
    mut native_names: Option<&mut BTreeSet<String>>,
    include_only: Option<&HashSet<String>>,
    exclude: &HashSet<String>,
) {
    let mut visited = HashSet::new();
    register_dir_skills_recursive(directory, skills, &mut native_names, include_only, exclude, &mut visited, 0);
}

fn load_skills_json(
    config_path: &Path,
    home: &Path,
    skills: &mut BTreeMap<String, PathBuf>,
    native_names: &mut BTreeSet<String>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth >= MAX_SKILLS_JSON_DEPTH { return; }
    let Ok(resolved) = std::fs::canonicalize(config_path) else { return; };
    if !visited.insert(resolved.clone()) || !resolved.is_file() { return; }
    let Ok(val) = std::fs::read_to_string(&resolved).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).ok_or(()) else { return; };
    let Some(obj) = val.as_object() else { return; };
    let base = resolved.parent().unwrap_or(home);
    if let Some(inherits) = obj.get("inherits").and_then(|v| v.as_array()) {
        for raw_parent in inherits {
            if let Some(p_raw) = raw_parent.as_str().or_else(|| raw_parent.get("path").and_then(|v| v.as_str())) {
                if let Some(pp) = resolve_path(p_raw, base, home) {
                    load_skills_json(&pp, home, skills, native_names, visited, depth + 1);
                }
            }
        }
    }
    if let Some(entries) = obj.get("entries").and_then(|v| v.as_array()) {
        for entry in entries {
            let Some(eobj) = entry.as_object() else { continue };
            let Some(target) = eobj.get("path").and_then(|v| v.as_str()).and_then(|p| resolve_path(p, base, home)) else { continue };
            let inc: Option<HashSet<String>> = eobj.get("include_only").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect());
            let exc: HashSet<String> = eobj.get("exclude").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect()).unwrap_or_default();
            register_dir_skills(&target, skills, Some(native_names), inc.as_ref(), &exc);
        }
    }
}

/// Discover Hub skills across native Antigravity, peer CLIs, and synced upstream bundles.
pub fn discover_hub_skills(home: &Path, state_dir: &Path) -> (BTreeMap<String, PathBuf>, BTreeSet<String>) {
    let (mut skills, mut native, empty) = (BTreeMap::new(), BTreeSet::new(), HashSet::new());
    register_dir_skills(&home.join(".gemini/skills"), &mut skills, Some(&mut native), None, &empty);
    load_skills_json(&home.join(".gemini/config/skills.json"), home, &mut skills, &mut native, &mut HashSet::new(), 0);
    register_dir_skills(&home.join(".agents/skills"), &mut skills, Some(&mut native), None, &empty);

    let env_dir = |k: &str, fallback: PathBuf| -> PathBuf {
        std::env::var(k).ok().filter(|s| !s.trim().is_empty()).map(PathBuf::from).unwrap_or(fallback)
    };
    let claude = env_dir("CLAUDE_CONFIG_DIR", home.join(".claude"));
    let codex = env_dir("CODEX_HOME", home.join(".codex"));
    let xdg = env_dir("XDG_CONFIG_HOME", home.join(".config"));
    for root in [
        claude.join("skills"), codex.join("skills"), home.join(".cursor/skills"),
        xdg.join("opencode/skills"), state_dir.join(SYNCED_DIR_NAME).join(".agents/skills"),
    ] {
        register_dir_skills(&root, &mut skills, None, None, &empty);
    }
    (skills, native)
}

fn collect_skill_files(skill_name: &str, src_root: &Path) -> Vec<(String, PathBuf, u32)> {
    let mut out = Vec::new();
    let Ok(canon) = std::fs::canonicalize(src_root) else { return out; };
    let mut stack = vec![(canon.clone(), format!(".agents/skills/{skill_name}"), HashSet::from([canon]))];
    while let Some((dir, prefix, anc)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else { continue };
            if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') || name.contains('\0') {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if meta.is_dir() {
                if SKIP_DIR_NAMES.contains(&name) { continue; }
                if let Ok(c) = std::fs::canonicalize(&path) {
                    if !anc.contains(&c) {
                        let mut next = anc.clone();
                        next.insert(c);
                        subdirs.push((path, format!("{prefix}/{name}"), next));
                    }
                }
            } else if meta.is_file() {
                if SKIP_FILE_NAMES.contains(&name) || SKIP_FILE_SUFFIXES.iter().any(|s| name.ends_with(s)) { continue; }
                let mut mode = 0o644u32;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) != 0 { mode = 0o755; }
                }
                out.push((format!("{prefix}/{name}"), path, mode));
            }
        }
        for sub in subdirs.into_iter().rev() { stack.push(sub); }
    }
    out
}

fn write_tar_header(buf: &mut Vec<u8>, name: &str, size: usize, mode: u32, typeflag: u8) {
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    hdr[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
    hdr[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    hdr[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = typeflag;
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let chksum: u32 = hdr.iter().map(|&b| b as u32).sum();
    hdr[148..156].copy_from_slice(format!("{chksum:06o}\0 ").as_bytes());
    buf.extend_from_slice(&hdr);
}

fn append_tar_entry(buf: &mut Vec<u8>, arcname: &str, mode: u32, data: &[u8]) {
    if arcname.len() > 100 {
        let rec = format!("path={arcname}\n");
        let mut total_len = rec.len() + 2;
        loop {
            let cand = format!("{total_len} {rec}");
            if cand.len() == total_len {
                write_tar_header(buf, "PaxHeaders", cand.len(), 0o644, b'x');
                buf.extend_from_slice(cand.as_bytes());
                buf.resize(buf.len() + ((512 - (cand.len() % 512)) % 512), 0);
                break;
            }
            total_len = cand.len();
        }
    }
    write_tar_header(buf, arcname, data.len(), mode, b'0');
    buf.extend_from_slice(data);
    buf.resize(buf.len() + ((512 - (data.len() % 512)) % 512), 0);
}

fn gzip_compress(raw: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
    enc.write_all(raw)?;
    Ok(enc.finish()?)
}

fn gzip_decompress_safe(compressed: &[u8], max_out: usize) -> Result<Vec<u8>> {
    let mut dec = GzDecoder::new(compressed);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = dec
            .read(&mut chunk)
            .map_err(|_| anyhow!("Invalid Antigravity skills archive: gzip decompression failed"))?;
        if n == 0 {
            break;
        }
        if out.len() + n > max_out {
            bail!("Antigravity skills archive exceeds uncompressed size limit.");
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

fn parse_octal(bytes: &[u8]) -> Result<u64> {
    let s = std::str::from_utf8(bytes).map_err(|_| anyhow!("Invalid tar octal"))?.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() { Ok(0) } else { u64::from_str_radix(s, 8).map_err(|_| anyhow!("Invalid tar octal: {s}")) }
}

fn parse_pax_headers(data: &[u8]) -> HashMap<String, String> {
    let (mut map, mut pos) = (HashMap::new(), 0usize);
    while pos < data.len() {
        let Some(sp) = data[pos..].iter().position(|&b| b == b' ') else { break };
        let Ok(len) = std::str::from_utf8(&data[pos..pos + sp]).ok().and_then(|s| s.parse::<usize>().ok()).ok_or(()) else { break };
        if len == 0 || pos + len > data.len() { break; }
        let body = String::from_utf8_lossy(&data[pos + sp + 1..pos + len]);
        if let Some((k, v)) = body.trim_end_matches('\n').split_once('=') {
            map.insert(k.to_string(), v.to_string());
        }
        pos += len;
    }
    map
}

fn decode_tar_entries(raw: &[u8]) -> Result<Vec<(String, u32, Vec<u8>)>> {
    let (mut entries, mut pos) = (Vec::new(), 0usize);
    let (mut pax_next, mut gnu_long) = (HashMap::new(), None::<String>);
    while pos + 512 <= raw.len() {
        let hdr = &raw[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) { break; }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let base_name = std::str::from_utf8(&hdr[..name_end]).map_err(|_| anyhow!("Invalid UTF-8 tar name"))?;
        let pfx_end = hdr[345..500].iter().position(|&b| b == 0).unwrap_or(155);
        let prefix = std::str::from_utf8(&hdr[345..345 + pfx_end]).unwrap_or("");
        let mode = parse_octal(&hdr[100..108])? as u32;
        let size = parse_octal(&hdr[124..136])? as usize;
        let tf = hdr[156];
        if pos + size > raw.len() { bail!("Truncated Antigravity skills tar archive."); }
        let data = &raw[pos..pos + size];
        pos = pos.saturating_add((size + 511) & !511);
        if tf == b'x' || tf == b'g' { pax_next.extend(parse_pax_headers(data)); continue; }
        if tf == b'L' { gnu_long = Some(String::from_utf8_lossy(data).trim_end_matches('\0').to_string()); continue; }
        let full = pax_next.remove("path").or_else(|| gnu_long.take())
            .unwrap_or_else(|| if prefix.is_empty() { base_name.to_string() } else { format!("{prefix}/{base_name}") });
        pax_next.clear();
        if tf == b'5' { continue; }
        if tf != b'0' && tf != 0 { bail!("Unsupported non-regular entry in Antigravity skills archive: {full:?}"); }
        entries.push((full, if (mode & 0o111) != 0 { 0o755 } else { 0o644 }, data.to_vec()));
    }
    Ok(entries)
}

fn compute_canonical_digest(entries: &[(String, u32, Vec<u8>)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = Sha256::new();
    for (arcname, mode, data) in sorted {
        let file_sha = hex::encode(Sha256::digest(&data));
        hasher.update(format!("{arcname}\0{mode:o}\0{file_sha}\n").as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Package discovered Hub skills into a deterministic gzipped tarball matching Python's digest.
pub fn build_skills_bundle(home: &Path, state_dir: &Path) -> Result<SkillsBundle> {
    let (skills, _) = discover_hub_skills(home, state_dir);
    let (mut entries, mut total_bytes, mut included) = (Vec::new(), 0usize, BTreeSet::new());
    for (skill_name, root) in &skills {
        for (arcname, path, mode) in collect_skill_files(skill_name, root) {
            if entries.len() >= MAX_FILES { break; }
            let Ok(data) = std::fs::read(&path) else { continue };
            if data.len() > MAX_FILE_BYTES || total_bytes + data.len() > MAX_UNCOMPRESSED_BYTES { continue; }
            total_bytes += data.len();
            if arcname == format!(".agents/skills/{skill_name}/SKILL.md") { included.insert(skill_name.clone()); }
            entries.push((arcname, mode, data));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let digest = compute_canonical_digest(&entries);
    let mut tar_raw = Vec::new();
    for (a, m, d) in &entries { append_tar_entry(&mut tar_raw, a, *m, d); }
    tar_raw.resize(tar_raw.len() + 1024, 0);
    let tarball = gzip_compress(&tar_raw)?;
    if tarball.len() > MAX_COMPRESSED_BYTES { bail!("Antigravity skills bundle exceeds {MAX_COMPRESSED_BYTES} bytes."); }
    Ok(SkillsBundle { digest, tarball, skill_names: included.into_iter().collect(), file_count: entries.len() })
}

fn atomic_swap_directory(staging: &Path, target: &Path) -> Result<()> {
    let backup = target.with_file_name(format!(".{}.old-{}", target.file_name().and_then(|n| n.to_str()).unwrap_or("skills"), Uuid::new_v4().simple()));
    let mut moved_old = false;
    let res = (|| -> Result<()> {
        if target.exists() { std::fs::rename(target, &backup)?; moved_old = true; }
        std::fs::rename(staging, target)?;
        Ok(())
    })();
    if res.is_err() && moved_old && !target.exists() && backup.exists() { let _ = std::fs::rename(&backup, target); }
    if backup.exists() { let _ = std::fs::remove_dir_all(&backup); }
    res
}

/// Validate and atomically install a Hub skills tarball into `state_dir/hub-antigravity-skills`.
pub fn install_skills_bundle(state_dir: &Path, payload: &[u8], expected_digest: Option<&str>) -> Result<SkillsManifest> {
    if payload.len() > MAX_COMPRESSED_BYTES { bail!("Antigravity skills payload exceeds {MAX_COMPRESSED_BYTES} bytes."); }
    if let Some(d) = expected_digest {
        if !is_valid_digest(d) { bail!("Invalid Antigravity skills digest header."); }
    }
    let raw_tar = gzip_decompress_safe(payload, MAX_UNCOMPRESSED_BYTES + 16 * 1024 * 1024)?;
    let decoded = decode_tar_entries(&raw_tar)?;

    let (mut validated, mut seen, mut all_skills, mut with_md, mut total_bytes) =
        (Vec::new(), HashSet::new(), BTreeSet::new(), BTreeSet::new(), 0usize);
    for (raw_name, mode, data) in decoded {
        let parts = validate_archive_member_path(&raw_name)?;
        if parts.len() < 4 { bail!("Archive file must sit inside a skill directory: {raw_name:?}"); }
        let key = parts.join("/");
        if !seen.insert(key.clone()) { bail!("Duplicate entry in Antigravity skills archive: {key:?}"); }
        if data.len() > MAX_FILE_BYTES { bail!("Skill file exceeds size limit: {key:?}"); }
        if validated.len() >= MAX_FILES { bail!("Antigravity skills archive exceeds file count limit."); }
        total_bytes += data.len();
        if total_bytes > MAX_UNCOMPRESSED_BYTES { bail!("Antigravity skills archive exceeds uncompressed size limit."); }
        all_skills.insert(parts[2].clone());
        if all_skills.len() > MAX_SKILLS { bail!("Antigravity skills archive exceeds skill count limit."); }
        if parts.len() == 4 && parts[3] == "SKILL.md" { with_md.insert(parts[2].clone()); }
        validated.push((parts, key, mode, data));
    }

    let digest_in: Vec<(String, u32, Vec<u8>)> = validated.iter().map(|(_, k, m, d)| (k.clone(), *m, d.clone())).collect();
    let digest = compute_canonical_digest(&digest_in);
    if let Some(exp) = expected_digest {
        if digest != exp { bail!("Antigravity skills digest mismatch."); }
    }

    let manifest = SkillsManifest {
        digest: Some(digest),
        count: with_md.len(),
        skills: with_md.into_iter().collect(),
        file_count: validated.len(),
        synced_at: Some(Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
    };

    std::fs::create_dir_all(state_dir)?;
    let target = state_dir.join(SYNCED_DIR_NAME);
    let _guard = install_lock().lock();
    let staging = state_dir.join(format!(".{SYNCED_DIR_NAME}-stage-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> Result<()> {
        std::fs::create_dir_all(staging.join(".agents/skills"))?;
        for (parts, _, mode, data) in &validated {
            let mut dest = staging.clone();
            for p in parts { dest.push(p); }
            if let Some(parent) = dest.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(&dest, data)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(*mode));
            }
        }
        std::fs::write(staging.join(MANIFEST_FILENAME), format!("{}\n", serde_json::to_string_pretty(&manifest)?))?;
        atomic_swap_directory(&staging, &target)?;
        Ok(())
    })();
    if write_res.is_err() { let _ = std::fs::remove_dir_all(&staging); }
    write_res?;
    Ok(manifest)
}

pub fn synced_skills_status(state_dir: &Path) -> SkillsManifest {
    let empty = SkillsManifest { digest: None, count: 0, skills: Vec::new(), file_count: 0, synced_at: None };
    let target = state_dir.join(SYNCED_DIR_NAME);
    let mp = target.join(MANIFEST_FILENAME);
    if !target.join(".agents/skills").is_dir() || !mp.is_file() { return empty; }
    let Ok(mut m) = std::fs::read_to_string(&mp).ok().and_then(|t| serde_json::from_str::<SkillsManifest>(&t).ok()).ok_or(()) else {
        return empty;
    };
    if !m.digest.as_deref().map(is_valid_digest).unwrap_or(false) { m.digest = None; }
    m.count = m.skills.len();
    m
}

fn materialize_extra_skills(state_dir: &Path, extra_skills: &BTreeMap<String, PathBuf>) -> Option<PathBuf> {
    let target = state_dir.join(LOCAL_EXTRA_DIR_NAME);
    if extra_skills.is_empty() {
        if target.exists() {
            let _guard = install_lock().lock();
            let _ = std::fs::remove_dir_all(&target);
        }
        return None;
    }
    let (mut entries, mut total_bytes, mut included) = (Vec::new(), 0usize, BTreeSet::new());
    for (skill_name, root) in extra_skills {
        for (arcname, path, mode) in collect_skill_files(skill_name, root) {
            if entries.len() >= MAX_FILES { break; }
            let Ok(data) = std::fs::read(&path) else { continue };
            if data.len() > MAX_FILE_BYTES || total_bytes + data.len() > MAX_UNCOMPRESSED_BYTES { continue; }
            total_bytes += data.len();
            if arcname == format!(".agents/skills/{skill_name}/SKILL.md") { included.insert(skill_name.clone()); }
            entries.push((arcname, mode, data));
        }
    }
    if included.is_empty() { return None; }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let digest = compute_canonical_digest(&entries);
    let mp = target.join(MANIFEST_FILENAME);
    let _guard = install_lock().lock();
    if target.join(".agents/skills").is_dir() && mp.is_file() {
        if let Ok(existing) = std::fs::read_to_string(&mp).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).ok_or(()) {
            if existing.get("digest").and_then(|v| v.as_str()) == Some(digest.as_str()) {
                return std::fs::canonicalize(&target).ok();
            }
        }
    }
    let _ = std::fs::create_dir_all(state_dir);
    let staging = state_dir.join(format!(".{LOCAL_EXTRA_DIR_NAME}-stage-{}", Uuid::new_v4().simple()));
    let res = (|| -> Result<()> {
        std::fs::create_dir_all(staging.join(".agents/skills"))?;
        for (arcname, mode, data) in &entries {
            let parts = validate_archive_member_path(arcname)?;
            let mut dest = staging.clone();
            for p in &parts { dest.push(p); }
            if let Some(parent) = dest.parent() { std::fs::create_dir_all(parent)?; }
            std::fs::write(&dest, data)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(*mode));
            }
        }
        let skill_list: Vec<String> = included.into_iter().collect();
        let manifest_json = serde_json::json!({ "digest": digest, "skills": skill_list });
        std::fs::write(staging.join(MANIFEST_FILENAME), format!("{}\n", serde_json::to_string_pretty(&manifest_json)?))?;
        atomic_swap_directory(&staging, &target)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        return None;
    }
    std::fs::canonicalize(&target).ok()
}

/// Return `additionalDirectories` roots giving `agy acp` access to synced Hub skills and
/// (on the local Hub) non-native peer CLI skills (`~/.claude/skills`, `~/.codex/skills`,
/// `~/.cursor/skills`, `~/.config/opencode/skills`), mirroring `server/hub_antigravity_skills.py`.
pub fn runtime_skill_directories_for(home: Option<&Path>, state_dir: &Path, is_remote: bool) -> Vec<String> {
    let mut dirs = Vec::new();
    let synced = state_dir.join(SYNCED_DIR_NAME);
    let synced_status = synced_skills_status(state_dir);
    if synced_status.count > 0 && synced.join(".agents/skills").is_dir() {
        if let Ok(c) = std::fs::canonicalize(&synced) {
            dirs.push(c.to_string_lossy().to_string());
        }
    }
    if !is_remote {
        if let Some(h) = home {
            let (all_skills, native_names) = discover_hub_skills(h, state_dir);
            let synced_names: HashSet<&str> = synced_status.skills.iter().map(String::as_str).collect();
            let extra: BTreeMap<String, PathBuf> = all_skills
                .into_iter()
                .filter(|(name, _)| !native_names.contains(name) && !synced_names.contains(name.as_str()))
                .collect();
            if let Some(extra_dir) = materialize_extra_skills(state_dir, &extra) {
                let s = extra_dir.to_string_lossy().to_string();
                if !dirs.contains(&s) { dirs.push(s); }
            }
        }
    }
    dirs
}

/// Return `additionalDirectories` roots giving `agy acp` access to synced Hub skills.
pub fn runtime_skill_directories(state_dir: &Path) -> Vec<String> {
    runtime_skill_directories_for(None, state_dir, true)
}

#[derive(Clone)]
struct SkillsRouteState {
    store: Arc<ServerStore>,
    state_dir: PathBuf,
}

fn default_state_dir() -> PathBuf {
    for key in ["AGENTSDOCK_STATE_DIR", "ZENITHDOCK_STATE_DIR"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() { return PathBuf::from(v.trim()); }
        }
    }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp")).join(".agentsdock")
}

fn json_err(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
              (header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
     serde_json::json!({ "detail": detail.into() }).to_string()).into_response()
}

fn require_native_admin(store: &ServerStore, headers: &HeaderMap) -> Result<(), Response> {
    if headers.contains_key(header::ORIGIN) || headers.contains_key(header::COOKIE)
        || headers.keys().any(|k| k.as_str().starts_with("sec-fetch-"))
    {
        return Err(json_err(StatusCode::FORBIDDEN, "forbidden"));
    }
    if !store.has_auth_token() {
        return Err(json_err(StatusCode::SERVICE_UNAVAILABLE, "This administrative control requires authenticated AgentsServer mode"));
    }
    let a = headers.get_all("x-agentsdock-token").iter().count();
    let z = headers.get_all("x-zenithdock-token").iter().count();
    if a + z != 1 || headers.contains_key(header::AUTHORIZATION) {
        return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let tok = headers.get("x-agentsdock-token").or_else(|| headers.get("x-zenithdock-token")).and_then(|v| v.to_str().ok());
    if !store.authorize_token(tok) { return Err(json_err(StatusCode::UNAUTHORIZED, "unauthorized")); }
    Ok(())
}

async fn get_status_handler(State(st): State<SkillsRouteState>, headers: HeaderMap) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let dir = st.state_dir.clone();
    let status = tokio::task::spawn_blocking(move || synced_skills_status(&dir)).await
        .unwrap_or(SkillsManifest { digest: None, count: 0, skills: Vec::new(), file_count: 0, synced_at: None });
    (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(status)).into_response()
}

async fn put_skills_handler(State(st): State<SkillsRouteState>, headers: HeaderMap, body: Body) -> Response {
    if let Err(r) = require_native_admin(&st.store, &headers) { return r; }
    let expected = headers.get("x-agentsdock-skills-digest").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()).map(ToString::to_string);
    let Ok(bytes) = axum::body::to_bytes(body, MAX_COMPRESSED_BYTES).await else {
        return json_err(StatusCode::PAYLOAD_TOO_LARGE, format!("Antigravity skills payload exceeds {MAX_COMPRESSED_BYTES} bytes."));
    };
    let dir = st.state_dir.clone();
    match tokio::task::spawn_blocking(move || install_skills_bundle(&dir, &bytes, expected.as_deref())).await {
        Ok(Ok(m)) => (StatusCode::OK, [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))], Json(m)).into_response(),
        Ok(Err(e)) => json_err(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not install Antigravity skills: {e}")),
    }
}

pub fn router(store: Arc<ServerStore>) -> Router {
    router_with_state_dir(store, default_state_dir())
}

pub fn router_with_state_dir(store: Arc<ServerStore>, state_dir: PathBuf) -> Router {
    Router::new()
        .route("/api/admin/antigravity-skills/status", get(get_status_handler))
        .route("/api/admin/antigravity-skills", get(get_status_handler).put(put_skills_handler))
        .with_state(SkillsRouteState { store, state_dir })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_name_and_path_validation() {
        assert!(is_safe_skill_name("my-skill_1.0"));
        assert!(!is_safe_skill_name("..") && !is_safe_skill_name(".hidden") && !is_safe_skill_name("bad/name"));
        assert!(validate_archive_member_path(".agents/skills/demo/SKILL.md").is_ok());
        assert!(validate_archive_member_path(".agents/skills/../etc/passwd").is_err());
        assert!(validate_archive_member_path("/etc/passwd").is_err());
    }

    #[tokio::test]
    async fn build_install_and_admin_routes_roundtrip() {
        let (src_home, src_state, dst_state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let skill_dir = src_home.path().join(".gemini/skills/demo-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), b"# Demo Skill\n").unwrap();
        std::fs::write(skill_dir.join("helper.sh"), b"#!/bin/sh\necho hi\n").unwrap();

        let bundle = build_skills_bundle(src_home.path(), src_state.path()).unwrap();
        assert_eq!(bundle.skill_names, vec!["demo-skill".to_string()]);
        assert!(is_valid_digest(&bundle.digest));

        let store = Arc::new(ServerStore::open(dst_state.path().join("srv.sqlite3").to_str().unwrap(), "test".into(), "secret".into()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dst_dir = dst_state.path().to_path_buf();
        tokio::spawn(async move { let _ = axum::serve(listener, router_with_state_dir(store, dst_dir)).await; });

        let cli = reqwest::Client::new();
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(cli.get(format!("{base}/api/admin/antigravity-skills/status")).send().await.unwrap().status(), 401);
        assert_eq!(cli.get(format!("{base}/api/admin/antigravity-skills/status")).header("x-agentsdock-token", "secret").header("origin", "https://evil.example").send().await.unwrap().status(), 403);
        assert_eq!(cli.put(format!("{base}/api/admin/antigravity-skills")).header("x-agentsdock-token", "secret").header("x-agentsdock-skills-digest", "0".repeat(64)).body(bundle.tarball.clone()).send().await.unwrap().status(), 400);

        assert_eq!(cli.put(format!("{base}/api/admin/antigravity-skills")).header("x-agentsdock-token", "secret").header("x-agentsdock-skills-digest", &bundle.digest).body(bundle.tarball).send().await.unwrap().status(), 200);
        let status: SkillsManifest = cli.get(format!("{base}/api/admin/antigravity-skills/status")).header("x-agentsdock-token", "secret").send().await.unwrap().json().await.unwrap();
        assert_eq!(status.digest.as_deref(), Some(bundle.digest.as_str()));
        assert_eq!(status.skills, vec!["demo-skill".to_string()]);
        assert_eq!(runtime_skill_directories(dst_state.path()).len(), 1);
    }

    #[test]
    fn runtime_skill_directories_materializes_local_peer_and_nested_skills_on_hub() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();

        // Native Antigravity skill + nested peer skill under ~/.claude/skills/engineering/tools/visualize
        let native = home.path().join(".gemini/skills/native-one");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("SKILL.md"), b"---\nname: native-one\ndescription: native\n---\n").unwrap();

        let peer = home.path().join(".cursor/skills/cursor-only");
        std::fs::create_dir_all(&peer).unwrap();
        std::fs::write(peer.join("SKILL.md"), b"---\nname: cursor-only\ndescription: from cursor\n---\n").unwrap();

        let nested = home.path().join(".gemini/skills/engineering/tools/nested-viz");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("SKILL.md"), b"---\nname: nested-viz\ndescription: nested\n---\n").unwrap();

        let (discovered, native_set) = discover_hub_skills(home.path(), state.path());
        assert!(discovered.contains_key("native-one") && native_set.contains("native-one"));
        assert!(discovered.contains_key("nested-viz") && native_set.contains("nested-viz"));
        assert!(discovered.contains_key("cursor-only") && !native_set.contains("cursor-only"));

        // Local hub materializes only non-native peer skills into hub-antigravity-skills-local.
        let dirs = runtime_skill_directories_for(Some(home.path()), state.path(), false);
        assert_eq!(dirs.len(), 1);
        let extra_root = PathBuf::from(&dirs[0]);
        assert!(extra_root.join(".agents/skills/cursor-only/SKILL.md").is_file());
        assert!(!extra_root.join(".agents/skills/native-one").exists());

        // Remote mode ignores local peer materialization and only returns synced hub-antigravity-skills.
        let remote_dirs = runtime_skill_directories_for(Some(home.path()), state.path(), true);
        assert!(remote_dirs.is_empty());
    }
}
