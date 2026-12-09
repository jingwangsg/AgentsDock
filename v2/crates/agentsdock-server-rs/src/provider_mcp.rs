//! Native Rust run-bound Provider Tool MCP broker, stdio MCP client, and Codex HTTP MCP registry.
//!
//! - [`ProviderToolBroker`] binds a per-run loopback TCP listener (`127.0.0.1:0`) with a random
//!   per-run secret, validates constant-time secrets + live active run ownership, executes
//!   capability-scoped AgentsDock helpers (`chats`, `jobs`, `publish`, `emergency`, `mail`, `team`)
//!   via [`crate::helper_cli::execute_helper_cli_with_io`], caches non-wait replays by call key,
//!   redacts authority paths/secrets, and closes strictly on `Drop`.
//! - [`run_provider_mcp_stdio`] implements `agentsdock-server-rs provider-mcp` (synchronous
//!   JSON-RPC 2.0 MCP over stdin/stdout) talking to `ProviderToolBroker` with zero Python dependency.
//!   Its wire protocol is also 100% compatible with `server/cursor_provider_mcp.py`.
//! - Codex Streamable-HTTP MCP helpers register per-turn run proofs & live `agent_cli_env` so
//!   `/api/agent/provider-tools/mcp` executes real helpers instead of stub responses.

use crate::auth_middleware::constant_time_eq_str;
use crate::helper_cli::execute_helper_cli_with_io;
use crate::store::ServerStore;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub const PROVIDER_MCP_SERVER_NAME: &str = "agentsdock_internal_provider_9f3a2c71";
pub const CODEX_PROVIDER_MCP_SERVER_NAME: &str = "_agentsdock_internal_provider_9f3a2c71";
pub const CODEX_PROVIDER_MCP_PATH: &str = "/api/agent/provider-tools/mcp";
pub const CODEX_PROVIDER_MCP_HEADER_NAME: &str = "X-AgentsDock-Provider-MCP";

pub const CURSOR_PLUGIN_NAME: &str = "agentsdock-internal-9f3a2c71";
pub const CURSOR_MCP_SERVER_KEY: &str = "provider";
pub const CURSOR_MCP_NAME: &str = "plugin-agentsdock-internal-9f3a2c71-provider";
pub const CURSOR_MCP_ALLOW: &str = "Mcp(plugin-agentsdock-internal-9f3a2c71-provider:run)";

pub const ENV_PROVIDER_MCP_PORT: &str = "AGENTSDOCK_PROVIDER_MCP_PORT";
pub const ENV_PROVIDER_MCP_SECRET: &str = "AGENTSDOCK_PROVIDER_MCP_SECRET";
pub const ENV_CURSOR_TOOL_PORT: &str = "AGENTSDOCK_CURSOR_TOOL_PORT";
pub const ENV_CURSOR_TOOL_SECRET: &str = "AGENTSDOCK_CURSOR_TOOL_SECRET";

pub const PROVIDER_TOOL_UNAVAILABLE_MSG: &str =
    "Provider tool unavailable or authorization expired. Do not resend an accepted message.";

const ALLOWED_HELPERS: &[&str] = &["ask_question", "chats", "emergency", "jobs", "mail", "publish", "team"];
const MAX_IPC_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_ARGUMENTS: usize = 64;
const MAX_ARGUMENT_BYTES: usize = 400 * 1024;
const MAX_STDIN_BYTES: usize = 400 * 1024;
const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_CONCURRENT_BROKER_CONNS: usize = 8;
const PROVIDER_TOOL_TIMEOUT_SECS: u64 = 90;
const ASK_QUESTION_TOOL_TIMEOUT_SECS: u64 = 620;

pub fn provider_tool_definition() -> Value {
    json!({
        "name": "run",
        "description": crate::session_titles::PROVIDER_MCP_TOOL_DESCRIPTION,
        "inputSchema": {
            "type": "object",
            "required": ["helper", "arguments"],
            "additionalProperties": false,
            "properties": {
                "helper": {
                    "type": "string",
                    "enum": ["ask_question", "chats", "emergency", "jobs", "mail", "publish", "team"]
                },
                "arguments": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "stdin": { "type": "string" }
            }
        }
    })
}

fn generate_hex_secret() -> String {
    let mut h = Sha256::new();
    h.update(Uuid::new_v4().as_bytes());
    h.update(Uuid::new_v4().as_bytes());
    h.update(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0).to_le_bytes());
    hex::encode(h.finalize())
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated]", &input[..end])
}

fn redact_output(raw: &str, env: &HashMap<String, String>, extra_secret: Option<&str>) -> String {
    let mut out = raw.to_string();
    if let Some(auth_path) = env.get("AGENTSDOCK_PROVIDER_AUTHORITY_FILE").filter(|s| !s.is_empty()) {
        out = out.replace(auth_path.as_str(), "<authority_file>");
    }
    if let Some(sock) = env.get("AGENTSDOCK_HELPER_SOCKET").filter(|s| !s.is_empty()) {
        out = out.replace(sock.as_str(), "<helper_socket>");
    }
    if let Some(sec) = extra_secret.filter(|s| !s.is_empty()) {
        out = out.replace(sec, "<redacted>");
    }
    truncate_utf8_bytes(out.trim(), MAX_OUTPUT_BYTES)
}

#[derive(Debug)]
struct ValidatedToolCall {
    helper: String,
    arguments: Vec<String>,
    stdin: Option<String>,
}

fn validate_tool_arguments(value: &Value) -> std::result::Result<ValidatedToolCall, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "provider tool arguments must be a JSON object".to_string())?;
    let helper = obj
        .get("helper")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !ALLOWED_HELPERS.contains(&helper) {
        return Err(format!("unsupported AgentsDock helper '{helper}'"));
    }
    let raw_args = obj
        .get("arguments")
        .and_then(Value::as_array)
        .ok_or_else(|| "provider tool 'arguments' must be an array of strings".to_string())?;
    if raw_args.len() > MAX_ARGUMENTS {
        return Err(format!("provider tool arguments exceed limit ({MAX_ARGUMENTS})"));
    }
    let mut arguments = Vec::with_capacity(raw_args.len());
    for item in raw_args {
        let s = item
            .as_str()
            .ok_or_else(|| "every provider tool argument must be a string".to_string())?;
        if s.len() > MAX_ARGUMENT_BYTES {
            return Err("provider tool argument exceeds size limit".to_string());
        }
        if s == "--authority-file" || s.starts_with("--authority-file=") {
            return Err("--authority-file is managed by AgentsServer and cannot be overridden".to_string());
        }
        arguments.push(s.to_string());
    }
    let stdin = match obj.get("stdin") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.len() > MAX_STDIN_BYTES {
                return Err("provider tool stdin exceeds size limit".to_string());
            }
            Some(s.clone())
        }
        _ => return Err("provider tool 'stdin' must be a string".to_string()),
    };
    Ok(ValidatedToolCall {
        helper: helper.to_string(),
        arguments,
        stdin,
    })
}

/// Shared execution core for both TCP `ProviderToolBroker` (Gemini/Cursor) and
/// Streamable-HTTP `/api/agent/provider-tools/mcp` (Codex).
pub async fn execute_provider_tool_call(
    arguments_value: &Value,
    env: &HashMap<String, String>,
    replay_cache: &Arc<Mutex<HashMap<String, (String, bool)>>>,
    replay_key: &str,
    extra_secret: Option<&str>,
) -> (String, bool) {
    let call = match validate_tool_arguments(arguments_value) {
        Ok(c) => c,
        Err(msg) => return (msg, true),
    };
    let is_wait = call.helper == "ask_question"
        || (call.helper == "chats"
            && call.arguments.first().map(String::as_str) == Some("wait"));
    if !is_wait {
        if let Some(cached) = replay_cache.lock().get(replay_key).cloned() {
            return cached;
        }
    }

    let mut cli_args = Vec::with_capacity(call.arguments.len() + 1);
    cli_args.push(call.helper.clone());
    cli_args.extend(call.arguments.clone());
    let env_clone = env.clone();
    let stdin_owned = call.stdin.clone();

    let timeout_secs = if call.helper == "ask_question" {
        ASK_QUESTION_TOOL_TIMEOUT_SECS
    } else {
        PROVIDER_TOOL_TIMEOUT_SECS
    };
    let run_res = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        tokio::task::spawn_blocking(move || {
            // load-bearing: always pass explicit stdin bytes (empty when omitted) so in-process
            // MCP helper calls never block reading the server daemon's own stdin.
            let stdin_bytes = stdin_owned.as_deref().unwrap_or("").as_bytes();
            execute_helper_cli_with_io(&cli_args, &env_clone, Some(stdin_bytes))
        }),
    )
    .await;

    let (text, is_error) = match run_res {
        Ok(Ok(out)) => {
            let selected = if out.exit_code == 0 {
                if !out.stdout.trim().is_empty() {
                    out.stdout
                } else {
                    out.stderr
                }
            } else if !out.stderr.trim().is_empty() {
                out.stderr
            } else {
                out.stdout
            };
            let cleaned = redact_output(&selected, env, extra_secret);
            let final_text = if cleaned.is_empty() {
                if out.exit_code == 0 {
                    "AgentsDock helper completed.".to_string()
                } else {
                    "AgentsDock helper failed.".to_string()
                }
            } else {
                cleaned
            };
            (final_text, out.exit_code != 0)
        }
        Ok(Err(join_err)) => (format!("AgentsDock helper task failed: {join_err}"), true),
        Err(_) => ("AgentsDock helper timed out.".to_string(), true),
    };

    if !is_wait {
        let mut cache = replay_cache.lock();
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(replay_key.to_string(), (text.clone(), is_error));
    }
    (text, is_error)
}

/// Run-scoped loopback TCP broker for stdio MCP clients (`agentsdock-server-rs provider-mcp`
/// and `server/cursor_provider_mcp.py --mcp`). Automatically revokes itself on `Drop`.
pub struct ProviderToolBroker {
    port: u16,
    secret: String,
    closed: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl ProviderToolBroker {
    pub async fn start(
        store: Arc<ServerStore>,
        session_id: String,
        run_id: String,
        agent_cli_env: BTreeMap<String, String>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("bind loopback ProviderToolBroker")?;
        let port = listener.local_addr()?.port();
        let secret = generate_hex_secret();
        let closed = Arc::new(AtomicBool::new(false));
        let env_map: Arc<HashMap<String, String>> = Arc::new(agent_cli_env.into_iter().collect());
        let replay_cache = Arc::new(Mutex::new(HashMap::<String, (String, bool)>::new()));
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_BROKER_CONNS));

        let closed_loop = Arc::clone(&closed);
        let secret_loop = secret.clone();
        let task = tokio::spawn(async move {
            while !closed_loop.load(Ordering::Acquire) {
                let Ok((stream, _addr)) = listener.accept().await else {
                    break;
                };
                if closed_loop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let store_c = Arc::clone(&store);
                let sid_c = session_id.clone();
                let rid_c = run_id.clone();
                let env_c = Arc::clone(&env_map);
                let cache_c = Arc::clone(&replay_cache);
                let closed_c = Arc::clone(&closed_loop);
                let sec_c = secret_loop.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_broker_connection(stream, store_c, sid_c, rid_c, env_c, cache_c, closed_c, sec_c).await;
                });
            }
        });

        Ok(Self { port, secret, closed, task })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.task.abort();
    }
}

impl Drop for ProviderToolBroker {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_broker_connection(
    stream: tokio::net::TcpStream,
    store: Arc<ServerStore>,
    session_id: String,
    run_id: String,
    env_map: Arc<HashMap<String, String>>,
    replay_cache: Arc<Mutex<HashMap<String, (String, bool)>>>,
    closed: Arc<AtomicBool>,
    secret: String,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = TokioBufReader::new(read_half);
    let mut line_buf = Vec::new();
    let read_res = tokio::time::timeout(Duration::from_secs(5), async {
        let mut total = 0usize;
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                total += take;
                if total > MAX_IPC_FRAME_BYTES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
                }
                line_buf.extend_from_slice(&chunk[..take]);
                reader.consume(take);
                break;
            }
            let len = chunk.len();
            total += len;
            if total > MAX_IPC_FRAME_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
            }
            line_buf.extend_from_slice(chunk);
            reader.consume(len);
        }
        Ok::<(), io::Error>(())
    })
    .await;

    let response = match read_res {
        Ok(Ok(())) if line_buf.ends_with(b"\n") && !closed.load(Ordering::Acquire) => {
            match serde_json::from_slice::<Value>(&line_buf) {
                Ok(req) => {
                    let req_secret = req.get("secret").and_then(Value::as_str).unwrap_or("");
                    if !constant_time_eq_str(req_secret, &secret) || closed.load(Ordering::Acquire) {
                        json!({ "error": "Provider tool unavailable or authorization expired." })
                    } else {
                        match req.get("method").and_then(Value::as_str).unwrap_or("") {
                            "definition" => json!({ "result": provider_tool_definition() }),
                            "mail_hint" => json!({ "result": {} }),
                            "call" => {
                                let key = req.get("key").and_then(Value::as_str).unwrap_or("");
                                if key.is_empty() || key.len() > 160 {
                                    json!({ "error": "Provider tool unavailable or authorization expired." })
                                } else if closed.load(Ordering::Acquire)
                                    || !store.is_run_active(&session_id, &run_id)
                                {
                                    json!({ "error": "Provider tool unavailable or authorization expired." })
                                } else {
                                    let args = req.get("arguments").unwrap_or(&Value::Null);
                                    let replay_key = format!("broker:{run_id}:{key}");
                                    let (text, is_error) = execute_provider_tool_call(
                                        args,
                                        &env_map,
                                        &replay_cache,
                                        &replay_key,
                                        Some(&secret),
                                    )
                                    .await;
                                    json!({
                                        "result": {
                                            "content": [{ "type": "text", "text": text }],
                                            "isError": is_error
                                        }
                                    })
                                }
                            }
                            _ => json!({ "error": "Provider tool unavailable or authorization expired." }),
                        }
                    }
                }
                Err(_) => json!({ "error": "Provider tool unavailable or authorization expired." }),
            }
        }
        _ => json!({ "error": "Provider tool unavailable or authorization expired." }),
    };

    if !closed.load(Ordering::Acquire) {
        if let Ok(mut encoded) = serde_json::to_vec(&response) {
            encoded.push(b'\n');
            if encoded.len() <= MAX_IPC_FRAME_BYTES {
                let _ = tokio::time::timeout(Duration::from_secs(5), write_half.write_all(&encoded)).await;
                let _ = tokio::time::timeout(Duration::from_secs(5), write_half.flush()).await;
            }
        }
    }
}

/// Build an ACP `mcpServers` entry that spawns `agentsdock-server-rs provider-mcp` (zero Python).
pub fn build_native_provider_mcp_server(port: u16, secret: &str) -> Value {
    let exe = std::env::current_exe()
        .unwrap_or_else(|_| PathBuf::from("agentsdock-server-rs"))
        .to_string_lossy()
        .into_owned();
    json!({
        "name": PROVIDER_MCP_SERVER_NAME,
        "command": exe,
        "args": ["provider-mcp"],
        "env": [
            { "name": ENV_PROVIDER_MCP_PORT, "value": port.to_string() },
            { "name": ENV_PROVIDER_MCP_SECRET, "value": secret },
        ],
    })
}

/// Write a mode-0600 temporary `--mcp-config` JSON file for Claude CLI pointing to `ProviderToolBroker`.
/// Dropping the returned `NamedTempFile` cleans up the file when the turn finishes.
pub fn write_claude_provider_mcp_config(port: u16, secret: &str) -> Result<tempfile::NamedTempFile> {
    let exe = std::env::current_exe()
        .unwrap_or_else(|_| PathBuf::from("agentsdock-server-rs"))
        .to_string_lossy()
        .into_owned();
    let cfg = json!({
        "mcpServers": {
            PROVIDER_MCP_SERVER_NAME: {
                "type": "stdio",
                "command": exe,
                "args": ["provider-mcp"],
                "env": {
                    ENV_PROVIDER_MCP_PORT: port.to_string(),
                    ENV_PROVIDER_MCP_SECRET: secret,
                }
            }
        }
    });
    let mut file = tempfile::Builder::new()
        .prefix("agentsdock-claude-mcp-")
        .suffix(".json")
        .tempfile()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(&serde_json::to_vec(&cfg)?)?;
    file.flush()?;
    Ok(file)
}

/// Ephemeral per-run Cursor config & plugin profile (`server/docs/CURSOR_PROVIDER_MCP.md`).
/// Never writes to native login, config, or history; never adds `--force` or `--approve-mcps`.
/// Dropping cleans up the temporary directory automatically.
pub struct CursorRuntimeProfile {
    _temp: tempfile::TempDir,
    config_dir: PathBuf,
    plugin_dir: PathBuf,
}

impl CursorRuntimeProfile {
    pub fn config_dir(&self) -> &std::path::Path {
        &self.config_dir
    }

    pub fn extra_args(&self) -> Vec<String> {
        vec![
            "--disable-project-configs".into(),
            "--plugin-dir".into(),
            self.plugin_dir.to_string_lossy().into_owned(),
        ]
    }

    pub fn prepare(
        env: &BTreeMap<String, String>,
        cwd: &std::path::Path,
        broker_port: u16,
        broker_secret: &str,
    ) -> Result<Self> {
        let original = cursor_config_root(env);
        let base = read_cursor_json_config(&original.join("cli-config.json"))?;
        let canonical_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let project_root = resolve_cursor_git_root(&canonical_cwd, env)
            .unwrap_or_else(|| canonical_cwd.clone());
        let rel = canonical_cwd
            .strip_prefix(&project_root)
            .map_err(|_| anyhow!("Cursor workspace root does not contain cwd"))?;
        let mut roots = vec![project_root.clone()];
        for comp in rel.components() {
            if let std::path::Component::Normal(part) = comp {
                let next = roots.last().unwrap().join(part);
                roots.push(next);
            }
        }
        let mut projects = Vec::with_capacity(roots.len());
        for root in &roots {
            let cfg = read_cursor_json_config(&root.join(".cursor").join("cli.json"))?;
            if cfg.keys().any(|k| k != "permissions") {
                return Err(anyhow!(
                    "Unsupported Cursor project configuration; internal tools were not enabled"
                ));
            }
            projects.push(cfg);
        }
        let merged = merge_cursor_permission_snapshot(&base, &projects)?;

        let temp = tempfile::Builder::new()
            .prefix("agentsdock-cursor-")
            .tempdir()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let config_dir = temp.path().join("config");
        std::fs::create_dir_all(&config_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o700));
        }
        // Ensure native chats dir exists so Cursor history stays in the user's native profile.
        let native_chats = original.join("chats");
        std::fs::create_dir_all(&native_chats)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&native_chats, std::fs::Permissions::from_mode(0o700));
        }
        let mut child_count = 0usize;
        for entry in std::fs::read_dir(&original)? {
            let entry = entry?;
            child_count += 1;
            if child_count > 1024 {
                return Err(anyhow!("Cursor configuration directory exceeds limit"));
            }
            let name = entry.file_name();
            if name == "cli-config.json" {
                continue;
            }
            let src = entry.path();
            let dst = config_dir.join(&name);
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&src, &dst)?;
            }
            #[cfg(windows)]
            {
                if src.is_dir() {
                    std::os::windows::fs::symlink_dir(&src, &dst)?;
                } else {
                    std::os::windows::fs::symlink_file(&src, &dst)?;
                }
            }
        }
        let config_file = config_dir.join("cli-config.json");
        std::fs::write(&config_file, serde_json::to_vec(&Value::Object(merged))?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o600));
        }

        let plugin_dir = temp.path().join(CURSOR_PLUGIN_NAME);
        let manifest_dir = plugin_dir.join(".cursor-plugin");
        std::fs::create_dir_all(&manifest_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&manifest_dir, std::fs::Permissions::from_mode(0o700));
        }
        std::fs::write(
            manifest_dir.join("plugin.json"),
            serde_json::to_vec(&json!({ "name": CURSOR_PLUGIN_NAME, "version": "1.0.0" }))?,
        )?;

        let exe = std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("agentsdock-server-rs"))
            .to_string_lossy()
            .into_owned();
        let mcp_json = plugin_dir.join("mcp.json");
        std::fs::write(
            &mcp_json,
            serde_json::to_vec(&json!({
                "mcpServers": {
                    CURSOR_MCP_SERVER_KEY: {
                        "command": exe,
                        "args": ["provider-mcp"],
                        "env": {
                            ENV_CURSOR_TOOL_PORT: broker_port.to_string(),
                            ENV_CURSOR_TOOL_SECRET: broker_secret,
                        }
                    }
                }
            }))?,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&mcp_json, std::fs::Permissions::from_mode(0o600));
        }

        Ok(Self {
            _temp: temp,
            config_dir,
            plugin_dir,
        })
    }
}

fn cursor_config_root(env: &BTreeMap<String, String>) -> PathBuf {
    let home = env
        .get("HOME")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    if let Some(explicit) = env.get("CURSOR_CONFIG_DIR").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(rest) = explicit.strip_prefix("~/") {
            return home.join(rest);
        }
        return PathBuf::from(explicit);
    }
    if let Some(xdg) = env.get("XDG_CONFIG_HOME").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("cursor");
    }
    home.join(".cursor")
}

fn read_cursor_json_config(path: &std::path::Path) -> Result<Map<String, Value>> {
    use std::io::Read;
    let file = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_IPC_FRAME_BYTES as u64 {
        return Err(anyhow!("Cursor configuration must be a bounded regular file"));
    }
    let mut buf = Vec::new();
    file.take((MAX_IPC_FRAME_BYTES + 1) as u64).read_to_end(&mut buf)?;
    if buf.len() > MAX_IPC_FRAME_BYTES {
        return Err(anyhow!("Cursor configuration exceeds limit"));
    }
    let parsed: Value = serde_json::from_slice(&buf)?;
    parsed
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("Cursor configuration must be a JSON object"))
}

fn resolve_cursor_git_root(cwd: &std::path::Path, env: &BTreeMap<String, String>) -> Option<PathBuf> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["-C", &cwd.to_string_lossy(), "rev-parse", "--show-toplevel"])
        .env_clear()
        .envs(env);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(std::fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed)))
}

fn dedup_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn merge_cursor_permission_snapshot(
    base: &Map<String, Value>,
    projects: &[Map<String, Value>],
) -> Result<Map<String, Value>> {
    let mut result = base.clone();
    let mut allow: Vec<String> = vec!["Shell(ls)".into()];
    let mut denies: Vec<String> = Vec::new();
    for cfg in std::iter::once(base).chain(projects.iter()) {
        if let Some(supplied_val) = cfg.get("permissions") {
            let supplied = supplied_val
                .as_object()
                .ok_or_else(|| anyhow!("Unsupported Cursor permission configuration"))?;
            if supplied.keys().any(|k| k != "allow" && k != "deny") {
                return Err(anyhow!("Unsupported Cursor permission configuration"));
            }
            if let Some(a_val) = supplied.get("allow") {
                let arr = a_val
                    .as_array()
                    .ok_or_else(|| anyhow!("Invalid Cursor permission list"))?;
                let mut parsed = Vec::with_capacity(arr.len());
                for v in arr {
                    let s = v.as_str().ok_or_else(|| anyhow!("Invalid Cursor permission list"))?;
                    parsed.push(s.to_string());
                }
                allow = parsed;
            }
            if let Some(d_val) = supplied.get("deny") {
                let arr = d_val
                    .as_array()
                    .ok_or_else(|| anyhow!("Invalid Cursor permission list"))?;
                for v in arr {
                    let s = v.as_str().ok_or_else(|| anyhow!("Invalid Cursor permission list"))?;
                    denies.push(s.to_string());
                }
            }
        }
    }
    allow.push(CURSOR_MCP_ALLOW.into());
    result.insert(
        "permissions".into(),
        json!({
            "allow": dedup_strings(allow),
            "deny": dedup_strings(denies),
        }),
    );
    result.entry("version".to_string()).or_insert_with(|| json!(1));
    result
        .entry("editor".to_string())
        .or_insert_with(|| json!({ "vimMode": false }));
    Ok(result)
}

fn env_first(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn stdio_broker_request(port: u16, secret: &str, payload: Value) -> Result<Value> {
    let mut obj = payload
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("broker payload must be an object"))?;
    obj.insert("secret".into(), Value::String(secret.to_string()));
    let mut data = serde_json::to_vec(&Value::Object(obj))?;
    data.push(b'\n');
    if data.len() > MAX_IPC_FRAME_BYTES {
        return Err(anyhow!("provider request exceeds limit"));
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(630)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(&data)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 || n > MAX_IPC_FRAME_BYTES || !line.ends_with('\n') {
        return Err(anyhow!("invalid provider response"));
    }
    let resp: Value = serde_json::from_str(&line)?;
    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        return Err(anyhow!("{err}"));
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| anyhow!("missing provider result"))
}

/// Synchronous stdio JSON-RPC 2.0 MCP server (`agentsdock-server-rs provider-mcp`).
pub fn run_provider_mcp_stdio() -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let port = env_first(&[ENV_PROVIDER_MCP_PORT, ENV_CURSOR_TOOL_PORT, "AGENTSDOCK_CURSOR_MCP_PORT"])
        .and_then(|s| s.parse::<u16>().ok());
    let secret = env_first(&[ENV_PROVIDER_MCP_SECRET, ENV_CURSOR_TOOL_SECRET, "AGENTSDOCK_CURSOR_MCP_SECRET"]);
    run_provider_mcp_stdio_with_io(stdin.lock(), stdout.lock(), port, secret.as_deref())
}

pub fn run_provider_mcp_stdio_with_io<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    port: Option<u16>,
    secret: Option<&str>,
) -> i32 {
    let connection_id = Uuid::new_v4().simple().to_string();
    let mut line = String::new();
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(0) => return 0,
            Ok(n) => n,
            Err(_) => return 1,
        };
        if n > MAX_IPC_FRAME_BYTES {
            return 1;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let Some(req_id) = msg.get("id").cloned() else {
            // Notification (e.g. notifications/initialized) — no reply.
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        let mut error_obj: Option<Value> = None;
        let mut result_obj: Option<Value> = None;

        match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("2024-11-05");
                result_obj = Some(json!({
                    "protocolVersion": proto,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": PROVIDER_MCP_SERVER_NAME, "version": "1" }
                }));
            }
            "ping" => {
                result_obj = Some(json!({}));
            }
            "tools/list" => match (port, secret) {
                (Some(p), Some(sec)) => match stdio_broker_request(p, sec, json!({ "method": "definition" })) {
                    Ok(def) => result_obj = Some(json!({ "tools": [def] })),
                    Err(_) => {
                        result_obj = Some(json!({ "tools": [provider_tool_definition()] }));
                    }
                },
                _ => {
                    result_obj = Some(json!({ "tools": [provider_tool_definition()] }));
                }
            },
            "tools/call" if params.get("name").and_then(Value::as_str) == Some("run") => {
                let id_str = match &req_id {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let call_key = format!("{connection_id}:{id_str}");
                let call_args = params.get("arguments").cloned().unwrap_or(Value::Null);
                let res = match (port, secret) {
                    (Some(p), Some(sec)) => stdio_broker_request(
                        p,
                        sec,
                        json!({
                            "method": "call",
                            "arguments": call_args,
                            "key": call_key,
                        }),
                    ),
                    _ => Err(anyhow!("missing broker configuration")),
                };
                match res {
                    Ok(v) => result_obj = Some(v),
                    Err(_) => {
                        result_obj = Some(json!({
                            "content": [{ "type": "text", "text": PROVIDER_TOOL_UNAVAILABLE_MSG }],
                            "isError": true
                        }));
                    }
                }
            }
            _ => {
                error_obj = Some(json!({ "code": -32601, "message": "Method not found" }));
            }
        }

        let mut reply = Map::new();
        reply.insert("jsonrpc".into(), json!("2.0"));
        reply.insert("id".into(), req_id);
        if let Some(err) = error_obj {
            reply.insert("error".into(), err);
        } else if let Some(res) = result_obj {
            reply.insert("result".into(), res);
        }
        if let Ok(encoded) = serde_json::to_string(&Value::Object(reply)) {
            if writeln!(writer, "{encoded}").is_err() || writer.flush().is_err() {
                return 0;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Process-scoped Codex Streamable-HTTP MCP registry (`/api/agent/provider-tools/mcp`)
// ---------------------------------------------------------------------------

struct CodexActiveRunEntry {
    session_id: String,
    proof: String,
    env: HashMap<String, String>,
    replay_cache: Arc<Mutex<HashMap<String, (String, bool)>>>,
}

fn codex_process_secrets() -> &'static (String, String, [u8; 32]) {
    static SECRETS: OnceLock<(String, String, [u8; 32])> = OnceLock::new();
    SECRETS.get_or_init(|| {
        let instance_id = Uuid::new_v4().simple().to_string();
        let header_secret = generate_hex_secret();
        let mut h = Sha256::new();
        h.update(Uuid::new_v4().as_bytes());
        h.update(Uuid::new_v4().as_bytes());
        let proof_key: [u8; 32] = h.finalize().into();
        (instance_id, header_secret, proof_key)
    })
}

fn codex_active_runs() -> &'static Mutex<HashMap<(String, String), Arc<CodexActiveRunEntry>>> {
    static RUNS: OnceLock<Mutex<HashMap<(String, String), Arc<CodexActiveRunEntry>>>> = OnceLock::new();
    RUNS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn codex_provider_mcp_header_secret() -> &'static str {
    &codex_process_secrets().1
}

/// Build the dotted Codex `config` overrides registering `_agentsdock_internal_provider_9f3a2c71`.
pub fn codex_provider_mcp_config(server_origin: &str) -> Map<String, Value> {
    let origin = server_origin.trim_end_matches('/');
    let prefix = format!("mcp_servers.{CODEX_PROVIDER_MCP_SERVER_NAME}");
    let mut cfg = Map::new();
    cfg.insert(format!("{prefix}.url"), json!(format!("{origin}{CODEX_PROVIDER_MCP_PATH}")));
    cfg.insert(
        format!("{prefix}.http_headers"),
        json!({ CODEX_PROVIDER_MCP_HEADER_NAME: codex_provider_mcp_header_secret() }),
    );
    cfg.insert(format!("{prefix}.required"), json!(false));
    cfg.insert(format!("{prefix}.default_tools_approval_mode"), json!("approve"));
    cfg.insert(format!("{prefix}.supports_parallel_tool_calls"), json!(false));
    cfg.insert(format!("{prefix}.startup_timeout_sec"), json!(10));
    cfg.insert(format!("{prefix}.tool_timeout_sec"), json!(ASK_QUESTION_TOOL_TIMEOUT_SECS + 5));
    cfg
}

pub fn codex_provider_mcp_run_proof(session_id: &str, thread_id: &str, run_id: &str) -> String {
    let (instance_id, _, proof_key) = codex_process_secrets();
    let payload = json!([
        "agentsdock-provider-mcp-v1",
        instance_id,
        session_id,
        thread_id,
        run_id,
    ])
    .to_string();
    let mut h = Sha256::new();
    h.update(proof_key);
    h.update(b"\0");
    h.update(payload.as_bytes());
    hex::encode(h.finalize())
}

pub struct CodexMcpRunGuard {
    key: (String, String),
}

impl Drop for CodexMcpRunGuard {
    fn drop(&mut self) {
        codex_active_runs().lock().remove(&self.key);
    }
}

pub fn register_codex_mcp_run(
    session_id: &str,
    thread_id: &str,
    run_id: &str,
    agent_cli_env: &BTreeMap<String, String>,
) -> (String, CodexMcpRunGuard) {
    let proof = codex_provider_mcp_run_proof(session_id, thread_id, run_id);
    let key = (thread_id.to_string(), run_id.to_string());
    let entry = Arc::new(CodexActiveRunEntry {
        session_id: session_id.to_string(),
        proof: proof.clone(),
        env: agent_cli_env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        replay_cache: Arc::new(Mutex::new(HashMap::new())),
    });
    codex_active_runs().lock().insert(key.clone(), entry);
    (proof, CodexMcpRunGuard { key })
}

/// Verify live Codex run metadata + proof and execute the requested helper.
pub async fn execute_codex_mcp_call(
    store: &ServerStore,
    thread_id: &str,
    run_id: &str,
    proof: &str,
    call_id: &str,
    arguments: &Value,
) -> std::result::Result<(String, bool), &'static str> {
    let entry = {
        codex_active_runs()
            .lock()
            .get(&(thread_id.to_string(), run_id.to_string()))
            .cloned()
    }
    .ok_or(PROVIDER_TOOL_UNAVAILABLE_MSG)?;
    if !constant_time_eq_str(&entry.proof, proof) || !store.is_run_active(&entry.session_id, run_id) {
        return Err(PROVIDER_TOOL_UNAVAILABLE_MSG);
    }
    let replay_key = format!("codex:{run_id}:{call_id}");
    Ok(execute_provider_tool_call(arguments, &entry.env, &entry.replay_cache, &replay_key, None).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_authority::{
        build_agent_cli_env, registry_for_store, router_with_registry, AgentScope, MintCapabilityRequest,
    };
    use crate::files_api;
    use agentsdock_proto::Backend;
    use axum::Router;
    use std::io::Cursor;
    use std::net::SocketAddr;
    use tempfile::TempDir;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn broker_and_stdio_mcp_publish_entry_json_and_expire_on_drop() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("srv.sqlite3");
        let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "test".into(), "tok".into()).unwrap());
        let sess = store
            .create_session(Some("sess_mcp".into()), "MCP".into(), Backend::Gemini, None, Some(tmp.path().to_string_lossy().into()), None, None)
            .unwrap();
        let (cancel_tx, _cancel_rx) = oneshot::channel();
        store.register_active_run(&sess.id, "run_mcp_1", cancel_tx);

        let reg = registry_for_store(&store);
        let app = Router::new()
            .merge(router_with_registry(store.clone(), reg.clone()))
            .merge(files_api::router_with_state_dir(store.clone(), tmp.path().to_path_buf()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });

        let origin = format!("http://{addr}");
        let mut req = MintCapabilityRequest::new(&sess.id, "run_mcp_1", [AgentScope::Publish, AgentScope::Artifacts]);
        req.server_origin = Some(origin.clone());
        let (minted, _lease) = reg.mint_leased(req).unwrap();
        let env_map = build_agent_cli_env(&sess.id, &origin, &minted.authority_file, tmp.path(), &[AgentScope::Publish, AgentScope::Artifacts]);

        let sample = tmp.path().join("installer.pkg");
        std::fs::write(&sample, b"PKG_PAYLOAD_12345").unwrap();

        let broker = ProviderToolBroker::start(store.clone(), sess.id.clone(), "run_mcp_1".into(), env_map)
            .await
            .unwrap();
        let port = broker.port();
        let secret = broker.secret().to_string();

        let entry_json = json!({ "path": sample.to_string_lossy(), "title": "Installer PKG" }).to_string();
        let input_lines = format!(
            "{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{
                    "name":"run",
                    "arguments":{
                        "helper":"publish",
                        "arguments":["--entry-json", entry_json]
                    }
                }
            }),
        );
        let secret_for_io = secret.clone();
        let out_bytes = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let code = run_provider_mcp_stdio_with_io(Cursor::new(input_lines.into_bytes()), &mut out, Some(port), Some(&secret_for_io));
            assert_eq!(code, 0);
            out
        })
        .await
        .unwrap();

        let lines: Vec<Value> = String::from_utf8(out_bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3); // initialize, tools/list, tools/call (notification skipped)
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], PROVIDER_MCP_SERVER_NAME);
        assert_eq!(lines[1]["result"]["tools"][0]["name"], "run");
        assert_eq!(lines[2]["result"]["isError"], false);

        let receipt: Value = serde_json::from_str(lines[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["ok"], true);
        let artifact_id = receipt["receipts"][0]["artifact_id"].as_str().unwrap();
        assert!(artifact_id.starts_with("art_"));

        // Verify the published artifact is stored as an `artifact_created` event AND downloadable via GET /api/sessions/:id/files/:file_id!
        let events = store.load_session_events_by_types(&sess.id, &["artifact_created"]).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].extra["artifact"]["title"], "Installer PKG");
        let dl = reqwest::Client::new()
            .get(format!("{origin}/api/sessions/{}/files/{artifact_id}", sess.id))
            .header("X-AgentsDock-Token", "tok")
            .send()
            .await
            .unwrap();
        assert_eq!(dl.status(), axum::http::StatusCode::OK);
        assert_eq!(dl.bytes().await.unwrap().as_ref(), b"PKG_PAYLOAD_12345");

        // Drop broker -> subsequent call MUST return PROVIDER_TOOL_UNAVAILABLE_MSG with isError: true.
        drop(broker);
        let after_drop_input = format!(
            "{}\n",
            json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params":{"name":"run","arguments":{"helper":"publish","arguments":[sample.to_string_lossy()]}}
            })
        );
        let out_after = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            let _ = run_provider_mcp_stdio_with_io(Cursor::new(after_drop_input.into_bytes()), &mut out, Some(port), Some(&secret));
            out
        })
        .await
        .unwrap();
        let after_val: Value = serde_json::from_slice(&out_after).unwrap();
        assert_eq!(after_val["result"]["isError"], true);
        assert_eq!(after_val["result"]["content"][0]["text"], PROVIDER_TOOL_UNAVAILABLE_MSG);

        store.finish_active_run(&sess.id, "run_mcp_1");
        srv.abort();
    }

    #[test]
    fn cursor_runtime_profile_preserves_denies_symlinks_and_cleans_up() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let native_cursor = home.join(".cursor");
        std::fs::create_dir_all(&native_cursor).unwrap();
        std::fs::write(native_cursor.join("auth.json"), b"{\"token\":\"keep\"}").unwrap();
        std::fs::write(
            native_cursor.join("cli-config.json"),
            serde_json::to_vec(&json!({
                "version": 1,
                "permissions": {
                    "allow": ["Shell(git)"],
                    "deny": ["Shell(rm -rf /)"]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let project = tmp.path().join("repo");
        let nested = project.join("sub");
        std::fs::create_dir_all(project.join(".cursor")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(
            project.join(".cursor").join("cli.json"),
            serde_json::to_vec(&json!({
                "permissions": {
                    "allow": ["Read(*)"],
                    "deny": ["Shell(curl)"]
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut env = BTreeMap::new();
        env.insert("HOME".into(), home.to_string_lossy().into_owned());
        env.insert("CURSOR_CONFIG_DIR".into(), native_cursor.to_string_lossy().into_owned());
        env.insert("PATH".into(), std::env::var("PATH").unwrap_or_default());

        let profile = CursorRuntimeProfile::prepare(&env, &project, 43210, "sec-123").unwrap();
        let cfg_dir = profile.config_dir().to_path_buf();
        let args = profile.extra_args();
        assert_eq!(args[0], "--disable-project-configs");
        assert_eq!(args[1], "--plugin-dir");
        assert!(!args.iter().any(|a| a == "--force" || a == "--approve-mcps"));

        assert!(cfg_dir.join("auth.json").symlink_metadata().unwrap().file_type().is_symlink());
        assert!(cfg_dir.join("chats").symlink_metadata().unwrap().file_type().is_symlink());
        let merged: Value = serde_json::from_slice(&std::fs::read(cfg_dir.join("cli-config.json")).unwrap()).unwrap();
        let allow: Vec<&str> = merged["permissions"]["allow"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let deny: Vec<&str> = merged["permissions"]["deny"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(allow.contains(&"Read(*)"));
        assert!(allow.contains(&CURSOR_MCP_ALLOW));
        assert!(deny.contains(&"Shell(rm -rf /)"));
        assert!(deny.contains(&"Shell(curl)"));

        let plugin_dir = std::path::Path::new(&args[2]);
        let mcp_cfg: Value = serde_json::from_slice(&std::fs::read(plugin_dir.join("mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp_cfg["mcpServers"][CURSOR_MCP_SERVER_KEY]["args"], json!(["provider-mcp"]));
        assert_eq!(mcp_cfg["mcpServers"][CURSOR_MCP_SERVER_KEY]["env"][ENV_CURSOR_TOOL_PORT], json!("43210"));
        assert_eq!(mcp_cfg["mcpServers"][CURSOR_MCP_SERVER_KEY]["env"][ENV_CURSOR_TOOL_SECRET], json!("sec-123"));

        drop(profile);
        assert!(!cfg_dir.exists(), "temp profile must be cleaned up on Drop");
    }
}
