use crate::{providers, store::ServerStore};
use agentsdock_proto::Backend;
use axum::{
    extract::{Path, RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, sync::Mutex};

static UPDATE: Mutex<()> = Mutex::const_new(());

fn error(status: StatusCode, detail: impl ToString) -> Response {
    (status, Json(json!({ "detail": detail.to_string() }))).into_response()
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
        return error(
            S::CONFLICT,
            "A CLI update is already running on this server.",
        );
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

async fn run(backend: Backend) -> Response {
    use StatusCode as S;
    let (override_keys, installer): (&[&str], &str) = match backend {
        Backend::Claude => (
            &["CLAUDE_BIN"],
            "curl -fsSL https://claude.ai/install.sh | bash",
        ),
        Backend::Codex => (
            &["CODEX_BIN"],
            "curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh",
        ),
        Backend::Cursor => (
            &["CURSOR_BIN"],
            "curl -fsSL https://cursor.com/install | bash",
        ),
        Backend::Gemini => (
            &["AGY_BIN", "GEMINI_BIN"],
            "curl -fsSL https://antigravity.google/cli/install.sh | bash",
        ),
        Backend::OpenCode => unreachable!(),
    };
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return error(
            S::INTERNAL_SERVER_ERROR,
            "The server has no home directory for CLI updates.",
        );
    };
    let executable = providers::resolve_provider_binary(backend).map(PathBuf::from);
    let explicit = override_keys
        .iter()
        .find(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()));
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
        let versions = home.join(".local/share/cursor-agent/versions");
        let versions = versions.canonicalize().unwrap_or(versions);
        for name in ["agent", "cursor-agent"] {
            let path = home.join(".local/bin").join(name);
            if path.symlink_metadata().is_ok()
                && !path.canonicalize().is_ok_and(|p| p.starts_with(&versions))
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
            if explicit.is_none() && !path.canonicalize().is_ok_and(|p| p.starts_with(&versions)) {
                return error(S::CONFLICT, "Cannot identify the configured launcher as Cursor CLI. Set CURSOR_BIN to its executable.");
            }
        }
    }
    let mut cmd = Command::new("bash");
    cmd.args(["-o", "pipefail", "-c"]);
    let action = if let Some(ref exe) = executable {
        cmd.args(["exec 2>&1; exec \"$1\" update", "agentsdock-update"])
            .arg(exe);
        "update"
    } else {
        cmd.arg(format!("exec 2>&1; {installer}"));
        "install"
    };
    cmd.current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    cmd.env_remove("AGENTSDOCK_TOKEN")
        .env_remove("AGENTSDOCK_AGENT_TOKEN");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = match cmd.kill_on_drop(true).spawn() {
        Ok(child) => child,
        Err(e) => return error(S::INTERNAL_SERVER_ERROR, e),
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
    if !status.success() {
        return error(
            S::INTERNAL_SERVER_ERROR,
            format!("{} {action} failed ({status}). {output}", backend.as_str()),
        );
    }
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
