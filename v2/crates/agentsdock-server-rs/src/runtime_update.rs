use crate::{providers, runtime_catalog, store::ServerStore};
use agentsdock_proto::Backend;
use axum::{
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path as StdPath, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex};

pub const CLI_UPDATE_RUNNING_DETAIL: &str = "A CLI update is already running on this server.";

static UPDATE: Mutex<()> = Mutex::const_new(());

fn error(status: StatusCode, detail: impl ToString) -> Response {
    (status, Json(json!({ "detail": detail.to_string() }))).into_response()
}

/// Whether `executable` resolves inside the directory owned by the backend's official installer.
pub fn runtime_cli_installer_owns(
    backend: Backend,
    env: &HashMap<String, String>,
    executable: Option<&StdPath>,
) -> bool {
    let Some(exe) = executable else { return false };
    let home = env
        .get("HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let resolved_exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    if backend == Backend::Gemini {
        let target = home.join(".local/bin/agy");
        let resolved_target = target.canonicalize().unwrap_or(target);
        return resolved_exe == resolved_target;
    }
    let root = match backend {
        Backend::Cursor => home.join(".local/share/cursor-agent/versions"),
        Backend::Codex => env
            .get("CODEX_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"))
            .join("packages/standalone"),
        Backend::Claude => env
            .get("XDG_DATA_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("claude/versions"),
        Backend::Gemini | Backend::OpenCode => return false,
    };
    let resolved_root = root.canonicalize().unwrap_or(root);
    resolved_exe.starts_with(&resolved_root)
}

fn is_unmanaged_native_binary(
    backend: Backend,
    env: &HashMap<String, String>,
    executable: &StdPath,
) -> bool {
    if !matches!(backend, Backend::Claude | Backend::Codex) {
        return false;
    }
    if runtime_cli_installer_owns(backend, env, Some(executable)) {
        return false;
    }
    let real = executable.canonicalize().unwrap_or_else(|_| executable.to_path_buf());
    if real
        .components()
        .any(|c| matches!(c.as_os_str().to_str(), Some("node_modules" | "Caskroom")))
    {
        return false;
    }
    let Ok(mut f) = fs::File::open(&real) else { return false };
    let mut magic = [0u8; 2];
    match f.read_exact(&mut magic) {
        Ok(()) => &magic != b"#!",
        Err(_) => false,
    }
}

fn should_scrub_update_env_key(key: &str) -> bool {
    key.starts_with("ZENITH")
        || key.starts_with("CLAUDECODE")
        || matches!(
            key,
            "AGENTSDOCK_TOKEN"
                | "AGENTSDOCK_AGENT_TOKEN"
                | "AGENTSDOCK_PUBLISH_TOKEN"
                | "AGENTSDOCK_PROVIDER_AUTHORITY_FILE"
                | "AGENTSDOCK_GEMINI_INFERENCE_KEY"
        )
}

fn scrub_update_command_env(cmd: &mut Command) {
    for (k, _) in std::env::vars() {
        if should_scrub_update_env_key(&k) {
            cmd.env_remove(&k);
        }
    }
}

async fn cursor_about_identifies_cli(executable: &StdPath) -> bool {
    let mut cmd = Command::new(executable);
    cmd.arg("about")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    scrub_update_command_env(&mut cmd);
    let Ok(output) = tokio::time::timeout(Duration::from_secs(5), cmd.output()).await else {
        return false;
    };
    let Ok(out) = output else { return false };
    if !out.status.success() {
        return false;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    combined.to_ascii_lowercase().contains("about cursor cli")
}

fn resolve_update_binary(backend: Backend) -> Option<PathBuf> {
    if backend == Backend::Gemini {
        // Strictly AGY_BIN / agy — NEVER fall back to GEMINI_BIN!
        return runtime_catalog::resolve_catalog_binary("gemini").map(PathBuf::from);
    }
    providers::resolve_provider_binary(backend).map(PathBuf::from)
}

struct MovedAsideLauncher {
    original: PathBuf,
    backup: PathBuf,
}

impl MovedAsideLauncher {
    fn move_aside(launcher: &StdPath, bin_name: &str) -> std::io::Result<Self> {
        let backup = launcher.with_file_name(format!(".{bin_name}.moved-aside-by-agentsdock"));
        fs::rename(launcher, &backup)?;
        Ok(Self {
            original: launcher.to_path_buf(),
            backup,
        })
    }

    fn finish(self, installer_now_owns_binary: bool) {
        if installer_now_owns_binary {
            let _ = fs::remove_file(&self.backup);
        } else {
            let _ = fs::rename(&self.backup, &self.original);
        }
    }
}

pub(crate) async fn update(
    State(store): State<Arc<ServerStore>>,
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    use StatusCode as S;
    if headers.keys().any(|name| {
        matches!(name.as_str(), "origin" | "cookie") || name.as_str().starts_with("sec-fetch-")
    }) {
        return error(S::FORBIDDEN, "forbidden");
    }
    if !store.has_auth_token() {
        return error(
            S::SERVICE_UNAVAILABLE,
            "CLI updates require authenticated AgentsServer mode.",
        );
    }
    let mut tokens = headers
        .get_all("x-agentsdock-token")
        .iter()
        .chain(headers.get_all("x-zenithdock-token").iter());
    let token = tokens.next().and_then(|v| v.to_str().ok());
    if headers.contains_key("authorization")
        || query.is_some()
        || tokens.next().is_some()
        || !store.authorize_token(token)
    {
        return error(S::UNAUTHORIZED, "unauthorized");
    }
    let backend = match name.as_str() {
        "claude" => Backend::Claude,
        "codex" => Backend::Codex,
        "cursor" => Backend::Cursor,
        "gemini" => Backend::Gemini,
        _ => return error(S::UNPROCESSABLE_ENTITY, "Unsupported CLI."),
    };
    let Ok(guard) = UPDATE.try_lock() else {
        return error(S::CONFLICT, CLI_UPDATE_RUNNING_DETAIL);
    };
    // An HTTP disconnect must not release the lock while the package manager is still writing.
    tokio::spawn(async move {
        let _guard = guard;
        let response = run(backend).await;
        ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
    })
    .await
    .unwrap_or_else(|_| error(S::INTERNAL_SERVER_ERROR, "The CLI update task stopped."))
}

fn is_transient_cli_update_error(output: &str) -> bool {
    let lowered = output.to_ascii_lowercase();
    [
        "curl: (22)",
        "curl: (28)",
        "curl: (35)",
        "curl: (52)",
        "curl: (56)",
        "curl: (7)",
        "exit status: 22",
        "returned error: 404",
        "returned error: 429",
        "returned error: 500",
        "returned error: 502",
        "returned error: 503",
        "returned error: 504",
        "connection reset",
        "timed out",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
}

async fn run(backend: Backend) -> Response {
    use StatusCode as S;
    if backend == Backend::Gemini
        && std::env::var("GEMINI_BIN").is_ok_and(|v| !v.trim().is_empty())
    {
        return error(
            S::CONFLICT,
            "GEMINI_BIN is no longer supported; use AGY_BIN for Antigravity CLI.",
        );
    }
    let (override_key, installer): (&str, &str) = match backend {
        Backend::Claude => ("CLAUDE_BIN", "curl -fsSL https://claude.ai/install.sh | bash"),
        Backend::Codex => (
            "CODEX_BIN",
            "curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh",
        ),
        Backend::Cursor => ("CURSOR_BIN", "curl -fsSL https://cursor.com/install | bash"),
        Backend::Gemini => ("AGY_BIN", "curl -fsSL https://antigravity.google/cli/install.sh | bash"),
        Backend::OpenCode => unreachable!(),
    };
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return error(
            S::INTERNAL_SERVER_ERROR,
            "The server has no home directory for CLI updates.",
        );
    };
    // Cross-process / cross-host lock on shared $HOME covering the entire remote updater
    // lifetime (survives HTTP client timeouts, disconnects, and cancellations).
    let lock_dir = home.join(".cache").join("agentsdock-update");
    if let Err(e) = fs::create_dir_all(&lock_dir) {
        return error(
            S::INTERNAL_SERVER_ERROR,
            format!("Could not create CLI update lock directory: {e}"),
        );
    }
    let lock_path = lock_dir.join("cli-update.lock");
    let home_lock = match fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) => {
            return error(
                S::INTERNAL_SERVER_ERROR,
                format!("Could not open CLI update lock file: {e}"),
            );
        }
    };
    match home_lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return error(S::CONFLICT, CLI_UPDATE_RUNNING_DETAIL);
        }
        Err(std::fs::TryLockError::Error(e)) => {
            return error(
                S::INTERNAL_SERVER_ERROR,
                format!("Could not lock CLI update lock file: {e}"),
            );
        }
    }
    let _home_lock_guard = home_lock;
    let env_map: HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| !should_scrub_update_env_key(k))
        .collect();
    let executable = resolve_update_binary(backend);
    let explicit = std::env::var(override_key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|_| override_key);
    if let Some(key) = explicit {
        // Chat discovery can fall back from a missing override. Updating that fallback would change the wrong CLI.
        let configured = providers::resolve_candidate_bins(key, &[]).map(PathBuf::from);
        if configured.is_none() || configured != executable {
            return error(
                S::CONFLICT,
                format!("Check {key}: it does not resolve to the CLI used by this server."),
            );
        }
    }
    if backend == Backend::Cursor {
        for name in ["agent", "cursor-agent"] {
            let path = home.join(".local/bin").join(name);
            if path.symlink_metadata().is_ok()
                && !runtime_cli_installer_owns(Backend::Cursor, &env_map, Some(&path))
            {
                return error(
                    S::CONFLICT,
                    format!(
                        "Cursor would replace {}. Check the existing launcher before updating.",
                        path.display()
                    ),
                );
            }
        }
        if let Some(path) = &executable {
            if explicit.is_none()
                && !runtime_cli_installer_owns(Backend::Cursor, &env_map, Some(path))
                && !cursor_about_identifies_cli(path).await
            {
                return error(
                    S::CONFLICT,
                    "Cannot identify the configured launcher as Cursor CLI. Set CURSOR_BIN to its executable.",
                );
            }
        }
    }

    let unmanaged = explicit.is_none()
        && executable
            .as_deref()
            .is_some_and(|exe| is_unmanaged_native_binary(backend, &env_map, exe));

    let mut moved_aside: Option<MovedAsideLauncher> = None;
    if unmanaged && matches!(backend, Backend::Claude | Backend::Codex) {
        let bin_name = backend.as_str();
        let launcher = home.join(".local/bin").join(bin_name);
        if executable.as_deref() == Some(launcher.as_path()) {
            match MovedAsideLauncher::move_aside(&launcher, bin_name) {
                Ok(m) => moved_aside = Some(m),
                Err(e) => {
                    return error(
                        S::INTERNAL_SERVER_ERROR,
                        format!("Could not prepare unmanaged {bin_name} launcher for replacement: {e}"),
                    );
                }
            }
        }
    }

    let retry_delays_secs = [2u64, 5u64];
    let action = if executable.as_ref().filter(|_| !unmanaged).is_some() {
        "update"
    } else {
        "install"
    };
    // Keep the standalone server usable on hosts without a Python interpreter.
    let npm_codex = backend == Backend::Codex && executable.as_deref()
        .and_then(|exe| exe.canonicalize().ok())
        .is_some_and(|path| path.ends_with("lib/node_modules/@openai/codex/bin/codex.js"));
    let vendor_managed = matches!(backend, Backend::Claude | Backend::Codex)
        && env_map.get(override_key).is_none_or(|v| v.trim().is_empty() || v == backend.as_str())
        && runtime_cli_installer_owns(backend, &env_map, executable.as_deref());
    let cache_helper = if cfg!(unix) && (npm_codex || vendor_managed) {
        tempfile::NamedTempFile::new().ok().filter(|helper|
            fs::write(helper.path(), include_bytes!("../../../../server/runtime_cli_cache.py")).is_ok())
    } else {
        None
    };
    let mut attempt = 0usize;
    let (status, output) = loop {
        let mut cmd = Command::new("bash");
        cmd.args(["-o", "pipefail", "-c"]);
        if let Some(ref exe) = executable.as_ref().filter(|_| !unmanaged) {
            if let Some(ref helper) = cache_helper {
                cmd.args(["exec 2>&1; if command -v python3 >/dev/null; then exec python3 \"$2\" \"$3\" \"$1\"; fi; exec \"$1\" update", "agentsdock-update"])
                    .arg(exe).arg(helper.path()).arg(backend.as_str());
            } else {
                cmd.args(["exec 2>&1; exec \"$1\" update", "agentsdock-update"]).arg(exe);
            }
        } else {
            cmd.arg(format!("exec 2>&1; {installer}"));
        }
        cmd.current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        scrub_update_command_env(&mut cmd);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }
        let mut child = match cmd.kill_on_drop(true).spawn() {
            Ok(child) => child,
            Err(e) => {
                if let Some(m) = moved_aside {
                    m.finish(false);
                }
                return error(S::INTERNAL_SERVER_ERROR, e);
            }
        };
        let mut stdout = child.stdout.take().unwrap();
        let mut tail = Vec::new();
        let result = tokio::time::timeout(Duration::from_secs(600), async {
            let mut chunk = [0; 4096];
            loop {
                let n = stdout.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() > 4096 {
                    tail.drain(..tail.len() - 4096);
                }
            }
            child.wait().await
        })
        .await;
        let status = match result {
            Ok(Ok(status)) => status,
            other => {
                #[cfg(unix)]
                if let Some(pid) = child.id() {
                    use nix::{
                        sys::signal::{killpg, Signal},
                        unistd::Pid,
                    };
                    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
                }
                let _ = child.kill().await;
                if let Some(m) = moved_aside {
                    m.finish(false);
                }
                return error(
                    S::INTERNAL_SERVER_ERROR,
                    match other {
                        Ok(Err(e)) => e.to_string(),
                        _ => "The CLI update did not finish within 10 minutes.".into(),
                    },
                );
            }
        };
        let text = String::from_utf8_lossy(&tail);
        let mut lines: Vec<_> = text.trim().lines().rev().take(5).collect();
        lines.reverse();
        let output = lines.join("\n");
        if !status.success()
            && attempt < retry_delays_secs.len()
            && is_transient_cli_update_error(&output)
        {
            let delay = retry_delays_secs[attempt];
            attempt += 1;
            tracing::warn!(
                backend = backend.as_str(),
                attempt,
                delay_secs = delay,
                "Transient CLI update download error; retrying"
            );
            tokio::time::sleep(Duration::from_secs(delay)).await;
            continue;
        }
        break (status, output);
    };

    let post_exe = resolve_update_binary(backend);
    let post_owned = runtime_cli_installer_owns(backend, &env_map, post_exe.as_deref());
    if let Some(m) = moved_aside {
        m.finish(post_owned);
    }

    if !status.success() {
        return error(
            S::INTERNAL_SERVER_ERROR,
            format!("{} {action} failed ({status}). {output}", backend.as_str()),
        );
    }
    if action == "install" {
        let Some(ref installed) = post_exe else {
            return error(
                S::INTERNAL_SERVER_ERROR,
                format!(
                    "{} install finished, but the server still cannot find the CLI on PATH.",
                    backend.as_str()
                ),
            );
        };
        if !post_owned {
            return error(
                S::INTERNAL_SERVER_ERROR,
                format!(
                    "{} install finished, but the server still resolves {} instead of the CLI it installed.",
                    backend.as_str(),
                    installed.display()
                ),
            );
        }
    }
    runtime_catalog::invalidate_catalog_cache();
    let diagnostic = tokio::task::spawn_blocking(move || {
        providers::refresh_provider(backend);
        providers::runtime_diagnostic_for(backend.as_str(), &chrono::Utc::now().to_rfc3339())
    })
    .await;
    match diagnostic {
        Ok(d) if d["installed"] == true && d["version"].is_string() => {
            Json(json!({"action": action, "output": output, "diagnostic": d})).into_response()
        }
        _ => error(
            S::INTERNAL_SERVER_ERROR,
            format!(
                "{} {action} finished but the server could not verify the CLI version.",
                backend.as_str()
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    static TEST_UPDATE_LOCK: Mutex<()> = Mutex::const_new(());

    #[test]
    fn runtime_cli_installer_owns_verifies_all_four_backends() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut env = HashMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());

        let claude_ok = home.join(".local/share/claude/versions/2.1.0");
        let codex_ok = home.join(".codex/packages/standalone/current/bin/codex");
        let cursor_ok = home.join(".local/share/cursor-agent/versions/2026/cursor-agent");
        let agy_ok = home.join(".local/bin/agy");
        let foreign = home.join("custom/bin/cli");
        for p in [&claude_ok, &codex_ok, &cursor_ok, &agy_ok, &foreign] {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b"\x7fELF").unwrap();
        }

        assert!(runtime_cli_installer_owns(Backend::Claude, &env, Some(&claude_ok)));
        assert!(!runtime_cli_installer_owns(Backend::Claude, &env, Some(&foreign)));
        assert!(runtime_cli_installer_owns(Backend::Codex, &env, Some(&codex_ok)));
        assert!(!runtime_cli_installer_owns(Backend::Codex, &env, Some(&foreign)));
        assert!(runtime_cli_installer_owns(Backend::Cursor, &env, Some(&cursor_ok)));
        assert!(!runtime_cli_installer_owns(Backend::Cursor, &env, Some(&foreign)));
        assert!(runtime_cli_installer_owns(Backend::Gemini, &env, Some(&agy_ok)));
        assert!(!runtime_cli_installer_owns(Backend::Gemini, &env, Some(&foreign)));
    }

    #[test]
    fn unmanaged_native_binary_detection_and_swap_for_claude_and_codex() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut env = HashMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());

        let local_bin = home.join(".local/bin");
        fs::create_dir_all(&local_bin).unwrap();
        for (backend, name) in [(Backend::Claude, "claude"), (Backend::Codex, "codex")] {
            let native = local_bin.join(name);
            fs::write(&native, b"\xcf\xfa\xed\xfe binary").unwrap();
            assert!(is_unmanaged_native_binary(backend, &env, &native));

            // Move aside & restore on failed install
            let moved = MovedAsideLauncher::move_aside(&native, name).unwrap();
            assert!(!native.exists());
            moved.finish(false);
            assert!(native.exists());

            // Move aside & delete backup when installer owns new binary
            let moved2 = MovedAsideLauncher::move_aside(&native, name).unwrap();
            let backup_path = moved2.backup.clone();
            moved2.finish(true);
            assert!(!backup_path.exists());
        }

        // Script shim (#!) and node_modules are NOT unmanaged native binaries.
        let shim = local_bin.join("claude-shim");
        fs::write(&shim, b"#!/bin/sh\nexec claude\n").unwrap();
        assert!(!is_unmanaged_native_binary(Backend::Claude, &env, &shim));
    }

    #[test]
    fn scrub_env_keys_removes_legacy_zenith_publish_and_authority_tokens() {
        for key in [
            "AGENTSDOCK_TOKEN",
            "AGENTSDOCK_AGENT_TOKEN",
            "AGENTSDOCK_PUBLISH_TOKEN",
            "AGENTSDOCK_PROVIDER_AUTHORITY_FILE",
            "AGENTSDOCK_GEMINI_INFERENCE_KEY",
            "ZENITHDOCK_TOKEN",
            "ZENITHBOT_AGENT_TOKEN",
            "CLAUDECODE_SESSION",
        ] {
            assert!(should_scrub_update_env_key(key), "{key} must be scrubbed");
        }
        assert!(!should_scrub_update_env_key("PATH"));
        assert!(!should_scrub_update_env_key("HOME"));
    }

    #[tokio::test]
    async fn gemini_bin_rejected_and_lock_contention_returns_exact_409_detail() {
        let _test_guard = TEST_UPDATE_LOCK.lock().await;
        std::env::set_var("GEMINI_BIN", "/usr/local/bin/gemini");
        let resp = run(Backend::Gemini).await;
        std::env::remove_var("GEMINI_BIN");
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert!(body["detail"].as_str().unwrap().contains("GEMINI_BIN"));

        // Holding UPDATE lock must yield exact 409 detail.
        let _hold = UPDATE.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("u.sqlite3");
        let store = Arc::new(ServerStore::open_isolated(db.to_str().unwrap(), "srv".into(), "tok".into()).unwrap());
        let mut h = HeaderMap::new();
        h.insert("x-agentsdock-token", "tok".parse().unwrap());
        let contended = update(State(store), Path("claude".into()), RawQuery(None), h).await;
        assert_eq!(contended.status(), StatusCode::CONFLICT);
        let cbody: serde_json::Value =
            serde_json::from_slice(&to_bytes(contended.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(cbody["detail"], CLI_UPDATE_RUNNING_DETAIL);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cursor_about_fallback_recognizes_cursor_cli() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good-cursor");
        fs::write(&good, "#!/bin/sh\necho 'About Cursor CLI'\n").unwrap();
        fs::set_permissions(&good, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(cursor_about_identifies_cli(&good).await);

        let bad = dir.path().join("other-tool");
        fs::write(&bad, "#!/bin/sh\necho 'Something else'\n").unwrap();
        fs::set_permissions(&bad, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!cursor_about_identifies_cli(&bad).await);
    }

    #[test]
    fn transient_cli_update_error_classifier_matches_codex_curl_404() {
        assert!(is_transient_cli_update_error(
            "curl: (22) The requested URL returned error: 404\nError: `sh -c ...` failed with status exit status: 22"
        ));
        assert!(is_transient_cli_update_error("curl: (56) Recv failure: Connection reset by peer"));
        assert!(!is_transient_cli_update_error("Could not detect the Codex installation method"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shared_home_file_lock_blocks_concurrent_host_updates_even_across_processes() {
        use axum::body::to_bytes;
        use std::os::unix::fs::PermissionsExt;

        struct EnvRestore {
            prev_home: Option<std::ffi::OsString>,
            prev_claude: Option<std::ffi::OsString>,
        }
        impl Drop for EnvRestore {
            fn drop(&mut self) {
                if let Some(h) = &self.prev_home {
                    std::env::set_var("HOME", h);
                } else {
                    std::env::remove_var("HOME");
                }
                if let Some(c) = &self.prev_claude {
                    std::env::set_var("CLAUDE_BIN", c);
                } else {
                    std::env::remove_var("CLAUDE_BIN");
                }
            }
        }

        let _test_guard = TEST_UPDATE_LOCK.lock().await;
        let guard = UPDATE.lock().await;
        let fake_home = tempfile::tempdir().unwrap();
        let _restore = EnvRestore {
            prev_home: std::env::var_os("HOME"),
            prev_claude: std::env::var_os("CLAUDE_BIN"),
        };
        let lock_dir = fake_home.path().join(".cache").join("agentsdock-update");
        fs::create_dir_all(&lock_dir).unwrap();
        let lock_path = lock_dir.join("cli-update.lock");
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock_file.try_lock().unwrap();

        std::env::set_var("HOME", fake_home.path());
        let resp = run(Backend::Claude).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(body["detail"], CLI_UPDATE_RUNNING_DETAIL);
        drop(lock_file);

        // Case 2 (R1-12): Client HTTP timeout/disconnect/cancellation drops the `update()` future,
        // yet the detached remote updater keeps holding `$HOME/.cache/agentsdock-update/cli-update.lock`
        // until the CLI subprocess exits so a second host sharing `$HOME` gets 409/WouldBlock.
        let fake_claude = fake_home.path().join("fake-claude");
        fs::write(
            &fake_claude,
            "#!/bin/sh\nif [ \"$1\" = \"update\" ]; then sleep 0.35; fi\necho '1.0.0'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("CLAUDE_BIN", &fake_claude);

        let db = fake_home.path().join("u2.sqlite3");
        let store = Arc::new(
            ServerStore::open_isolated(db.to_str().unwrap(), "srv".into(), "tok".into()).unwrap(),
        );
        let mut headers = HeaderMap::new();
        headers.insert("x-agentsdock-token", "tok".parse().unwrap());

        drop(guard);
        let timed_out = tokio::time::timeout(
            Duration::from_millis(80),
            update(
                State(store.clone()),
                Path("claude".into()),
                RawQuery(None),
                headers.clone(),
            ),
        )
        .await;
        assert!(timed_out.is_err(), "client request must time out and drop its future");

        // Poll briefly until the spawned task holds the OS file lock on shared $HOME.
        let probe = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let mut saw_lock = false;
        for _ in 0..20 {
            if matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                saw_lock = true;
                break;
            }
            let _ = probe.unlock();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            saw_lock,
            "detached updater must hold shared-$HOME cli-update.lock after client timeout/disconnect"
        );

        let second = update(State(store), Path("claude".into()), RawQuery(None), headers).await;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let sbody: serde_json::Value =
            serde_json::from_slice(&to_bytes(second.into_body(), 1024 * 64).await.unwrap()).unwrap();
        assert_eq!(sbody["detail"], CLI_UPDATE_RUNNING_DETAIL);

        // Wait for the detached updater to finish and confirm the shared-$HOME file lock releases.
        let _finished = UPDATE.lock().await;
        assert!(
            probe.try_lock().is_ok(),
            "shared-$HOME cli-update.lock must release once updater finishes"
        );
        let _ = probe.unlock();
    }
}
