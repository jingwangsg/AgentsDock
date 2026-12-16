use super::{
    build_opencode_command, build_opencode_subprocess_env, new_opencode_enforced_agent_name,
    normalize_opencode_stream_record, OpenCodeCommandOptions,
};
use crate::process_guard::{
    configure_process_group, read_unbounded_line, StreamLineOutcome, DEFAULT_MAX_STREAM_LINE_BYTES,
};
use crate::providers::{existing_resume_id, resolve_permission_mode, resolve_provider_binary};
use crate::side_chat::{SideChatAnswer, SideChatDispatch};
use agentsdock_proto::{Backend, Session};
use anyhow::{bail, ensure, Context};
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};

struct OpenCodeProcess(Child);

impl OpenCodeProcess {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        configure_process_group(command);
        command.kill_on_drop(true).spawn().map(Self)
    }
}

impl Drop for OpenCodeProcess {
    fn drop(&mut self) {
        // A deleted or timed-out comment drops its future. kill_on_drop alone misses
        // OpenCode's server and any tool processes still in the run's group.
        #[cfg(unix)]
        if let Some(pid) = self.0.id() {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

// OpenCode can include the prompt and credentials in diagnostics. Keep them off the sidecar.
fn provider_failure<T>(_: T) -> (StatusCode, String) {
    (StatusCode::SERVICE_UNAVAILABLE, "OpenCode did not complete the Canvas comment.".into())
}

pub(crate) async fn run_canvas_comment(
    session: &Session,
    req: &SideChatDispatch,
    file: &Path,
    prompt: &str,
    edit: bool,
    paths: Vec<String>,
) -> Result<SideChatAnswer, (StatusCode, String)> {
    let unavailable = || (StatusCode::CONFLICT, "The original OpenCode conversation is unavailable.".into());
    if session.backend != Backend::OpenCode || req.session_id != session.id {
        return Err(unavailable());
    }
    // Inherited selections can predate the Canvas API's option validation.
    for value in [req.carrier.model.as_deref(), req.carrier.effort.as_deref()].into_iter().flatten() {
        if value.trim_start().starts_with('-') || value.chars().any(char::is_control) {
            return Err((StatusCode::BAD_REQUEST, "Invalid OpenCode model or variant.".into()));
        }
    }
    let parent = existing_resume_id(session).ok_or_else(unavailable)?;
    let cwd = session.cwd.as_deref().map(Path::new).filter(|path| path.is_absolute())
        .and_then(|path| path.canonicalize().ok()).filter(|path| path.is_dir()).ok_or_else(unavailable)?;
    if let Some(saved) = session.extra.get("opencode_session_cwd").and_then(Value::as_str) {
        if !Path::new(saved).is_absolute() || std::fs::canonicalize(saved).ok().as_ref() != Some(&cwd) {
            return Err(unavailable());
        }
    }
    let mode = if edit {
        crate::side_chat::check_canvas_edit(session)?;
        resolve_permission_mode(session)
    } else {
        "plan"
    };
    // OpenCode requires a separate grant outside cwd. Use the route's file, never a path in the prompt.
    let dir = file.parent().ok_or_else(unavailable)?;
    let expected = crate::canvas_api::canvas_dir_for_session(Path::new(""), &session.id).map_err(|_| unavailable())?;
    if !dir.ends_with(expected) || dir.parent().is_none_or(Path::is_symlink) || dir.is_symlink()
        || file.is_symlink() || !file.is_file() {
        return Err(unavailable());
    }
    let canvas_dir = dir.canonicalize().map_err(|_| unavailable())?;
    let canvas_dir = canvas_dir.to_str().filter(|s| !s.contains(['*', '?', '[', ']', '{', '}'])).ok_or_else(unavailable)?;
    let agent = matches!(mode, "plan" | "full_access").then(new_opencode_enforced_agent_name);
    let mut env = build_opencode_subprocess_env(
        std::env::vars().filter(|(key, _)| !key.starts_with("AGENTSDOCK")),
        mode, &[], !edit, agent.as_deref(),
    ).map_err(provider_failure)?;
    let mut config = env.get("OPENCODE_CONFIG_CONTENT").and_then(|s| serde_json::from_str::<Value>(s).ok());
    if let Some(name) = &agent {
        let config = config.as_mut().ok_or_else(|| provider_failure(()))?;
        let permissions = &mut config["agent"][name]["permission"];
        if !edit {
            // Plan denies built-in writers. Also exclude custom/MCP tools whose effects are unknown.
            permissions["*"] = json!("deny");
            for tool in ["read", "glob", "grep", "list"] { permissions[tool] = json!("allow"); }
        }
        permissions["external_directory"] = json!({ (format!("{canvas_dir}/*")): "allow" });
        env.insert("OPENCODE_CONFIG_CONTENT".into(), config.to_string());
    }
    let args = build_opencode_command(&OpenCodeCommandOptions {
        opencode_bin: resolve_provider_binary(Backend::OpenCode).ok_or_else(|| {
            (StatusCode::SERVICE_UNAVAILABLE, "OpenCode CLI is unavailable.".into())
        })?,
        workdir: Some(cwd.to_str().ok_or_else(unavailable)?.into()),
        resume_session_id: Some(parent.clone()),
        model: req.carrier.model.clone(),
        effort: req.carrier.effort.clone(),
        attachment_paths: paths,
        enforced_agent_name: agent,
        force_fork: true,
    }).map_err(|_| unavailable())?;

    // --fork creates a session before the first stream ID, and ignores --title.
    // Isolate the native export and fork so even a pre-event cancellation leaves
    // no child in the operator's database and never needs a guessed delete target.
    let mut temp = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = temp.tempdir().map_err(provider_failure)?;
    let database = dir.path().canonicalize().map_err(provider_failure)?.join("opencode.db");
    let command = |isolated: bool| {
        let mut command = Command::new(&args[0]);
        command.current_dir(&cwd).env_clear().envs(&env)
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        if isolated { command.env("OPENCODE_DB", &database); }
        command
    };
    let snapshot = tempfile::NamedTempFile::new_in(&dir).map_err(provider_failure)?;
    let mut export = OpenCodeProcess::spawn(command(false).args(["export", &parent])
        .stdout(snapshot.reopen().map_err(provider_failure)?)).map_err(provider_failure)?;
    let mut probe = OpenCodeProcess::spawn(command(true).args(["db", "path"]).stdout(Stdio::piped()))
        .map_err(provider_failure)?;
    let mut reported = String::new();
    let mut path = probe.0.stdout.take().unwrap().take(8192);
    let (exported, checked, _) = tokio::try_join!(
        export.0.wait(), probe.0.wait(), path.read_to_string(&mut reported),
    ).map_err(provider_failure)?;
    if !checked.success() || Path::new(reported.trim()) != database {
        return Err((StatusCode::SERVICE_UNAVAILABLE, "OpenCode cannot isolate Canvas comments.".into()));
    }
    if !exported.success() { return Err(unavailable()); }
    #[derive(Deserialize)]
    struct Export { info: SessionInfo }
    #[derive(Deserialize)]
    struct SessionInfo { id: String, directory: PathBuf }
    let source: Export = serde_json::from_reader(std::io::BufReader::new(snapshot.as_file()))
        .map_err(|_| unavailable())?;
    if source.info.id != parent || !source.info.directory.is_absolute()
        || source.info.directory.canonicalize().ok().as_ref() != Some(&cwd) {
        return Err(unavailable());
    }
    let mut import = OpenCodeProcess::spawn(command(true).arg("import").arg(snapshot.path()))
        .map_err(provider_failure)?;
    if !import.0.wait().await.map_err(provider_failure)?.success() { return Err(unavailable()); }
    drop(snapshot);

    let mut turn = command(true);
    if edit { turn.env("AGENTSDOCK_CANVAS_DIR", canvas_dir); }
    let mut run = OpenCodeProcess::spawn(turn.args(&args[1..]).arg("--thinking")
        .stdin(Stdio::piped()).stdout(Stdio::piped())).map_err(provider_failure)?;
    let mut stdin = run.0.stdin.take().unwrap();
    let stdout = run.0.stdout.take().unwrap();
    let mut secrets: Vec<_> = env.iter().filter(|(key, value)| value.len() >= 8 && (
        key.ends_with("_TOKEN") || key.ends_with("_API_KEY") || key.ends_with("_SECRET")
            || key.ends_with("_PASSWORD")
    )).map(|(_, value)| value.as_str()).collect();
    if let Some(providers) = config.as_ref().and_then(|c| c["provider"].as_object()) {
        secrets.extend(providers.values().filter_map(|p| p["options"]["apiKey"].as_str()).filter(|s| s.len() >= 8));
    }
    // Keep the group leader unreaped while a tool can still be holding stdout open.
    let (_, answer) = tokio::try_join!(
        async move { stdin.write_all(prompt.as_bytes()).await.map_err(provider_failure) },
        async { read_answer(stdout, req, &parent, &secrets).await.map_err(provider_failure) },
    )?;
    let status = run.0.wait().await.map_err(provider_failure)?;
    if !status.success() { return Err(provider_failure(status)); }
    Ok(SideChatAnswer {
        answer,
        context_note: "The chat's OpenCode conversation from when the message was sent.".into(),
        provider_turn_id: None,
    })
}

async fn read_answer(
    stdout: ChildStdout, req: &SideChatDispatch, parent: &str, secrets: &[&str],
) -> anyhow::Result<String> {
    let redact = |mut text: String| {
        for secret in secrets {
            if text.contains(secret) { text = text.replace(secret, "[redacted]"); }
        }
        text
    };
    let mut message_index = 0;
    let mut message = |text: &str| {
        if !text.trim().is_empty() {
            message_index += 1;
            (req.on_step)(json!({
                "id": format!("message-{message_index}"), "kind": "message", "status": "completed",
                "title": redact(text.to_owned()).chars().take(1000).collect::<String>(),
            }));
        }
    };
    let mut reader = BufReader::new(stdout);
    let mut fork = None;
    let mut answer = String::new();
    let mut pending_start = 0;
    let mut running = HashSet::new();
    let mut finished = false;
    loop {
        let line = match read_unbounded_line(&mut reader, DEFAULT_MAX_STREAM_LINE_BYTES).await? {
            StreamLineOutcome::Line(line) => line,
            StreamLineOutcome::Oversized { .. } => bail!("oversized OpenCode event"),
            StreamLineOutcome::Eof => break,
        };
        let Some(record) = normalize_opencode_stream_record(
            &req.session_id, &req.request_id, std::str::from_utf8(&line)?,
        )? else { continue };
        let id = record.provider_session_id.context("missing OpenCode fork ID")?;
        ensure!(id != parent && fork.as_ref().is_none_or(|prev| prev == &id), "unexpected OpenCode session");
        fork = Some(id);
        ensure!(!finished, "OpenCode event after stop");
        match record.step_finish_reason.as_deref() {
            Some("stop") => finished = true,
            Some("tool-calls") | None => {}
            _ => bail!("OpenCode did not finish"),
        }
        let Some(ev) = record.event else { continue };
        if ev.event_type == "assistant_text" {
            answer.push_str(ev.text.as_deref().unwrap_or_default());
            continue;
        }
        if !answer[pending_start..].trim().is_empty() {
            message(&answer[pending_start..]);
            answer.push_str("\n\n");
            pending_start = answer.len();
        }
        match ev.event_type.as_str() {
            "reasoning_summary" => message(ev.text.as_deref().unwrap_or_default()),
            "tool_started" | "tool_finished" | "tool_failed" | "tool_rejected" => {
                let name = ev.tool_name.as_deref().unwrap_or("tool");
                let kind = match name {
                    "bash" => "command",
                    "edit" | "write" | "patch" | "apply_patch" => "file_change",
                    "websearch" | "webfetch" => "web_search",
                    _ => "tool",
                };
                let status = match ev.event_type.as_str() {
                    "tool_started" => "running",
                    "tool_finished" => "completed",
                    _ => "failed",
                };
                let call = ev.tool_id.unwrap();
                if status == "running" { running.insert(call.clone()); } else { running.remove(&call); }
                let mut step = json!({
                    "id": redact(call), "kind": kind, "status": status,
                    "title": redact(name.to_owned()).chars().take(1000).collect::<String>(),
                });
                if let Some(output) = ev.output.filter(|s| !s.is_empty()) {
                    let output = redact(output);
                    let start = output.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
                    step["output"] = json!(&output[start..]);
                }
                (req.on_step)(step);
            }
            _ => bail!("OpenCode reported an error"),
        }
    }
    ensure!(finished && running.is_empty() && !answer[pending_start..].trim().is_empty(), "incomplete OpenCode reply");
    Ok(redact(answer))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::side_chat::carrier_descriptor_for_session;
    use agentsdock_proto::Backend;
    use serde_json::{json, Value};
    use std::{env, fs, os::unix::fs::PermissionsExt, process::Command, sync::Arc, time::Duration};
    use tokio::sync::mpsc;

    const CLI: &str = r#"#!/usr/bin/env python3
import json, os, signal, sys
args = sys.argv[1:]
assert not any(k.startswith("AGENTSDOCK_") and k != "AGENTSDOCK_CANVAS_DIR" for k in os.environ)
db = os.getenv("OPENCODE_DB")
if args[0] == "export":
    assert not db and len(args) == 2
    if args[1] == "ses_missing":
        print("Session not found: private diagnostic", file=sys.stderr)
        sys.exit(1)
    directory = "/" if args[1] == "ses_elsewhere" else os.getcwd()
    print(json.dumps({"info": {"id": args[1], "directory": directory}, "messages": ["tool result"]}))
    sys.exit(0)
assert db and os.stat(os.path.dirname(db)).st_mode & 0o077 == 0
if args == ["db", "path"]:
    print("real.db" if os.path.exists("ignore-isolation") else db)
    sys.exit(0)
if args[0] == "import":
    with open(args[1]) as src, open(db, "w") as dest:
        dest.write(src.read())
    sys.exit(0)
assert args[0] == "run" and json.load(open(db))["messages"] == ["tool result"]
prompt = sys.stdin.read()
config = json.loads(os.environ["OPENCODE_CONFIG_CONTENT"])
with open("runs", "a") as f:
    print(json.dumps([args, prompt, config, os.getpid(), db, os.getenv("AGENTSDOCK_CANVAS_DIR")]), file=f)
if prompt == "cancel-before-id":
    os.rename("runs", "before-id")
    signal.pause()
sid = {"parent": "ses_parent", "invalid": "../other"}.get(prompt, "ses_child")
def emit(kind, **part):
    print(json.dumps({"type": kind, "sessionID": sid, "part": part}), flush=True)
emit("step_start", type="step-start", sessionID=sid)
if prompt == "early":
    sys.exit(1)
if prompt == "switched":
    sid = "ses_unrelated"
if prompt == "error":
    print(json.dumps({"type": "error", "sessionID": sid, "error": {"message": "private diagnostic"}}))
    sys.exit(0)
emit("reasoning", type="reasoning", text="Checking the table")
if prompt == "multiple":
    emit("text", type="text", text="Initial observation.")
    emit("reasoning", type="reasoning", text="Rechecking")
    keys = [os.environ["FIXTURE_API_KEY"], config["provider"]["fixture"]["options"]["apiKey"]]
    emit("tool_use", type="tool", tool="write", callID="c0", state={"status": "error", "error": " ".join(keys)})
emit("tool_use", type="tool", tool="read", callID="c1", state={"status": "running"})
if prompt == "cancel":
    signal.pause()
if prompt != "unfinished":
    emit("tool_use", type="tool", tool="read", callID="c1", state={"status": "completed", "output": "2 rows"})
emit("step_finish", type="step-finish", reason="tool-calls")
emit("text", type="text", text="First line\n")
emit("text", type="text", text="第二行" * 1000)
if prompt != "partial":
    emit("step_finish", type="step-finish", reason="stop")
if prompt == "nonzero":
    sys.exit(2)
"#;

    // Run discovery in a private process; mutating HOME or OPENCODE_BIN in libtest would
    // redirect concurrent provider tests into this fixture.
    fn fixture(test: &str) -> Option<(Session, SideChatDispatch, mpsc::UnboundedReceiver<Value>)> {
        if env::var("CANVAS_OPENCODE_FIXTURE").as_deref() != Ok(test) {
            let dir = tempfile::tempdir().unwrap();
            let cli = dir.path().join("opencode");
            fs::write(&cli, CLI).unwrap();
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(env::current_exe().unwrap())
                .args(["--exact", &format!("opencode_runner::canvas::tests::{test}"), "--nocapture"])
                .current_dir(dir.path()).env_clear()
                .env("HOME", dir.path()).env("PATH", "/usr/bin:/bin")
                .env("CANVAS_OPENCODE_FIXTURE", test).env("OPENCODE_BIN", cli)
                .env("FIXTURE_API_KEY", "fixture-private-key")
                .env("OPENCODE_CONFIG_CONTENT", r#"{"permission":{"*":"allow"},"provider":{"fixture":{"options":{"apiKey":"fixture-inline-key"}}}}"#)
                .env("AGENTSDOCK_TOKEN", "private token").env("AGENTSDOCK_HELPER_SOCKET", "private socket")
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return None;
        }
        let cwd = env::current_dir().unwrap().to_str().unwrap().to_string();
        let session = Session {
            id: "chat".into(), backend: Backend::OpenCode, cwd: Some(cwd.clone()),
            model: Some("fixture/parent".into()), permission_mode: Some("full_access".into()),
            extra: [("opencode_session_id".into(), json!("ses_parent")), ("opencode_session_cwd".into(), json!(cwd))].into(),
            ..Default::default()
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let req = SideChatDispatch {
            session_id: session.id.clone(), side_chat_id: "thread".into(), request_id: "msg".into(),
            history: vec![], file_ids: vec![], question: "question".into(),
            carrier: carrier_descriptor_for_session(&session, false, Some("fixture/selected"), Some("high"), None),
            on_step: Arc::new(move |step| tx.send(step).unwrap()),
        };
        Some((session, req, rx))
    }

    #[tokio::test]
    #[ignore = "requires CANVAS_NATIVE_BIN pointing to an installed OpenCode CLI; uses only a loopback provider"]
    async fn local_native() {
        if let Ok(parent) = env::var("CANVAS_NATIVE_PARENT") {
            let (mut session, mut req, mut steps) = fixture("local_native").unwrap();
            session.extra.insert("opencode_session_id".into(), json!(parent));
            let file = env::current_dir().unwrap().parent().unwrap().join("canvases/chat/changed.canvas.tsx");
            req.file_ids = vec!["sample".into()];
            req.carrier.effort = None;
            let attachment = env::current_dir().unwrap().parent().unwrap().join("attached file.txt");
            let result = run_canvas_comment(&session, &req, &file, "ask fixture", false, vec![attachment.to_str().unwrap().into()]).await.unwrap();
            assert_eq!(result.answer, "native ask result");
            let first = steps.try_recv().unwrap();
            assert_eq!(first["title"], "read");
            assert_eq!(first["status"], "completed");
            assert!(first["output"].as_str().unwrap().contains("synthetic Canvas"));
            req.file_ids.clear();
            req.carrier.model = Some("fixture/editor".into());
            let result = run_canvas_comment(&session, &req, &file, "native ask result\n\nedit fixture", true, vec![]).await.unwrap();
            assert_eq!(result.answer, "native edit result");
            assert_eq!(steps.try_recv().unwrap()["title"], "read");
            let edited = steps.try_recv().unwrap();
            assert_eq!(edited["kind"], "file_change");
            assert_eq!(edited["status"], "completed");
            assert_eq!(fs::read_to_string("../canvases/chat/changed.canvas.tsx").unwrap().trim(), "from edit");
            return;
        }
        let bin = env::var("CANVAS_NATIVE_BIN").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir_all(dir.path().join("canvases/chat")).unwrap();
        fs::write(dir.path().join("canvases/chat/changed.canvas.tsx"), "synthetic Canvas").unwrap();
        fs::write(cwd.join("tool-source.txt"), "native tool result").unwrap();
        fs::write(dir.path().join("attached file.txt"), "private upload sample").unwrap();
        let status = Command::new("python3").arg("-c").arg(r#"
import os,sys,json,http.server,threading,subprocess
requests = []
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers.get("Content-Length"))))
        model = data["model"]
        msgs = data["messages"]
        tools = [t["function"]["name"] for t in data.get("tools", [])]
        n = requests.count(model)
        requests.append(model)
        if model != "parent":
            assert any("native tool result" in str(m) for m in msgs if m["role"] == "tool")
        if model == "selected":
            assert "private upload sample" in str(msgs)
            assert "read" in tools and set(tools) <= {"read","glob","grep","list"}, tools
        if model == "editor":
            assert "private upload sample" not in str(msgs)
            assert "write" in tools and "native ask result" in str(msgs)
        assert n < 3
        self.send_response(200)
        self.send_header("Content-Type","text/event-stream")
        self.end_headers()
        if not n or (n == 1 and model == "editor"):
            path = os.path.abspath("tool-source.txt" if model == "parent" else "../canvases/chat/changed.canvas.tsx")
            tool, args = ("write", {"filePath":path, "content":"from edit"}) if n else ("read", {"filePath":path})
            payload = {"role":"assistant","tool_calls":[{"index":0,"id":"call_"+model+str(n),"type":"function","function":{"name":tool,"arguments":json.dumps(args)}}]}
            reason = "tool_calls"
        else:
            payload = {"role":"assistant","content":{"parent":"parent ready","selected":"native ask result","editor":"native edit result"}[model]}
            reason = "stop"
        for delta,finish in [(payload,None),({},reason)]:
            event = {"id":"test","object":"chat.completion.chunk","created":0,"model":model,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")
server = http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
worker = threading.Thread(target=server.serve_forever)
worker.start()
try:
    base = "http://127.0.0.1:%s/v1" % server.server_port
    os.environ["OPENCODE_CONFIG_CONTENT"]=json.dumps({"enabled_providers":["fixture"],"autoupdate":False,"share":"disabled","model":"fixture/parent","provider":{"fixture":{"npm":"@ai-sdk/openai-compatible","name":"Fixture","options":{"baseURL":base,"apiKey":"local"},"models":{m:{"name":m} for m in ["parent","selected","editor"]}}}})
    def cli(*args):
        res = subprocess.run([os.environ["OPENCODE_BIN"],*args],input="fixture",text=True,capture_output=True,timeout=30,check=True)
        return res.stdout
    parent = json.loads(cli("run","--format","json","--title","parent","-m","fixture/parent").splitlines()[0])["sessionID"]
    prior = cli("export",parent)
    os.environ["CANVAS_NATIVE_PARENT"] = parent
    subprocess.run([sys.argv[1],"--ignored","--exact","opencode_runner::canvas::tests::local_native","--nocapture"],check=True,timeout=60)
    assert cli("export",parent) == prior
    assert [s["id"] for s in json.loads(cli("session","list","--format","json"))] == [parent]
    assert requests == ["parent","parent","selected","selected","editor","editor","editor"]
finally:
    server.shutdown()
    worker.join()
"#).arg(env::current_exe().unwrap()).env_clear().current_dir(&cwd)
            .env("HOME", dir.path()).env("PATH", "/usr/bin:/bin")
            .env("CANVAS_OPENCODE_FIXTURE", "local_native").env("OPENCODE_BIN",bin)
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1").env("OPENCODE_DISABLE_MODELS_FETCH", "1")
            .env("OPENCODE_MODELS_URL", "http://127.0.0.1:1")
            .env("HTTPS_PROXY","http://127.0.0.1:1").env("HTTP_PROXY","http://127.0.0.1:1")
            .env("NO_PROXY","127.0.0.1").env("OPENCODE_DISABLE_DEFAULT_PLUGINS", "1").status().unwrap();
        assert!(status.success());
    }

    fn report() -> PathBuf {
        let file = env::current_dir().unwrap().join("canvases/chat/report.canvas.tsx");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "fixture").unwrap();
        file
    }

    #[tokio::test]
    async fn complete_text_and_scrubbed_tool_steps() {
        let Some((session, req, mut steps)) = fixture("complete_text_and_scrubbed_tool_steps") else { return };
        let result = run_canvas_comment(&session, &req, &report(), "multiple", false, vec![]).await.unwrap();
        assert_eq!(result.answer, format!("Initial observation.\n\nFirst line\n{}", "第二行".repeat(1000)));
        assert_eq!(steps.try_recv().unwrap()["kind"], "message");
        assert_eq!(steps.try_recv().unwrap()["title"], "Initial observation.");
        assert_eq!(steps.try_recv().unwrap()["title"], "Rechecking");
        let failed = steps.try_recv().unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["kind"], "file_change");
        assert_eq!(failed["output"], "[redacted] [redacted]");
    }

    #[tokio::test]
    async fn fork_per_message() {
        let Some((mut session, mut req, mut steps)) = fixture("fork_per_message") else { return };
        let canvas = report();
        let dir = canvas.parent().unwrap();
        req.question = "Canvas comment on /elsewhere at revision 2.".into();
        let file = env::current_dir().unwrap().join("sample file.txt");
        fs::write(&file, "fixture").unwrap();
        let file = file.to_str().unwrap().to_string();
        req.file_ids.push("upload".into());
        let prompt = "Earlier answer\n\nFollow-up about the table";
        let answer = run_canvas_comment(&session, &req, &canvas, prompt, false, vec![file.clone()]).await.unwrap();
        assert_eq!(answer.answer, format!("First line\n{}", "第二行".repeat(1000)));
        assert!(answer.provider_turn_id.is_none());
        assert_eq!(steps.try_recv().unwrap()["title"], "Checking the table");
        let started = steps.try_recv().unwrap();
        let ended = steps.try_recv().unwrap();
        assert_eq!(started["status"], "running");
        assert_eq!(ended["id"], started["id"]);
        assert_eq!(ended["status"], "completed");
        assert_eq!(ended["output"], "2 rows");

        req.file_ids.clear();
        req.carrier.model = None;
        req.carrier.effort = None;
        run_canvas_comment(&session, &req, &canvas, "edit", true, vec![]).await.unwrap();
        session.extra.insert("opencode_permission_mode".into(), json!("default"));
        run_canvas_comment(&session, &req, &canvas, "default", true, vec![]).await.unwrap();
        let runs = fs::read_to_string("runs").unwrap();
        assert_eq!(runs.lines().count(), 3);
        for (i, line) in runs.lines().enumerate() {
            let record: Value = serde_json::from_str(line).unwrap();
            assert!(!Path::new(record[4].as_str().unwrap()).parent().unwrap().exists());
            let args: Vec<&str> = record[0].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
            assert!(args.windows(3).any(|a| a == ["-s", "ses_parent", "--fork"]));
            assert!(args.windows(2).any(|a| a == ["--dir", session.cwd.as_deref().unwrap()]));
            assert_eq!(record[2]["permission"]["*"], "allow");
            if i == 0 {
                assert!(record[5].is_null());
                assert_eq!(record[1], prompt);
                assert!(!args.contains(&prompt));
                assert!(args.windows(2).any(|a| a == ["--file", &file]));
                assert!(args.windows(2).any(|a| a == ["-m", "fixture/selected"]));
                assert!(args.windows(2).any(|a| a == ["--variant", "high"]));
            } else {
                assert!(!args.iter().any(|a| matches!(*a, "--file" | "-m" | "--variant")));
                assert_eq!(record[5], dir.to_str().unwrap());
            }
            if i == 2 {
                assert!(!args.contains(&"--agent"));
                assert!(record[2]["agent"].is_null());
            } else {
                let agent = args[args.iter().position(|a| *a == "--agent").unwrap() + 1];
                let policy = &record[2]["agent"][agent]["permission"];
                assert_eq!(policy["external_directory"], json!({ (format!("{}/*", dir.display())): "allow" }));
                for tool in super::super::OPENCODE_MUTATING_TOOLS {
                    assert_eq!(policy[*tool], if i == 0 { "deny" } else { "allow" });
                }
                if i == 0 {
                    assert_eq!(policy["task"], "deny");
                    assert_eq!(policy["skill"], "deny");
                    assert_eq!(policy["*"], "deny");
                    assert_eq!(policy["read"], "allow");
                }
            }
        }
    }

    #[tokio::test]
    async fn fail_closed() {
        let Some((session, req, mut steps)) = fixture("fail_closed") else { return };
        let canvas = report();
        let mut invalid = session.clone();
        invalid.extra.insert("opencode_permission_mode".into(), json!("plan"));
        assert_eq!(run_canvas_comment(&invalid, &req, &canvas, "edit", true, vec![]).await.unwrap_err().0, StatusCode::CONFLICT);
        invalid.extra.insert("opencode_session_cwd".into(), json!("/"));
        assert!(run_canvas_comment(&invalid, &req, &canvas, "ask", false, vec![]).await.is_err());
        invalid.extra.clear();
        assert!(run_canvas_comment(&invalid, &req, &canvas, "ask", false, vec![]).await.is_err());
        invalid.provider_session_id = Some("ses_missing".into());
        assert!(run_canvas_comment(&invalid, &req, &canvas, "ask", false, vec![]).await.is_err());
        invalid.provider_session_id = Some("ses_elsewhere".into());
        assert!(run_canvas_comment(&invalid, &req, &canvas, "ask", false, vec![]).await.is_err());
        let mut bad_flag = req.clone();
        bad_flag.carrier.model = Some("--agent".into());
        assert!(run_canvas_comment(&session, &bad_flag, &canvas, "ask", false, vec![]).await.is_err());
        let dir = env::current_dir().unwrap().join("canvases");
        fs::create_dir_all(dir.join("foreign")).unwrap();
        let foreign = dir.join("foreign/report.canvas.tsx");
        let link = dir.join("chat/link.canvas.tsx");
        fs::write(&foreign, "other").unwrap();
        std::os::unix::fs::symlink(&foreign, &link).unwrap();
        for file in [&foreign, &link] {
            assert!(run_canvas_comment(&session, &req, file, "edit", true, vec![]).await.is_err());
        }
        fs::write("ignore-isolation", "").unwrap();
        assert!(run_canvas_comment(&session, &req, &canvas, "ask", false, vec![]).await.is_err());
        fs::remove_file("ignore-isolation").unwrap();
        assert!(!Path::new("runs").exists());
        let failures = ["parent", "invalid", "early", "switched", "error", "partial", "nonzero", "unfinished"];
        for input in failures {
            let (_, message) = run_canvas_comment(&session, &req, &canvas, input, false, vec![]).await.unwrap_err();
            assert!(!message.contains("private"));
            if input == "switched" { assert!(steps.try_recv().is_err()); }
        }
        let runs = fs::read_to_string("runs").unwrap();
        assert_eq!(runs.lines().count(), failures.len());
        for line in runs.lines() {
            let record: Value = serde_json::from_str(line).unwrap();
            assert!(!Path::new(record[4].as_str().unwrap()).parent().unwrap().exists());
        }
    }

    #[tokio::test]
    async fn drop_reaps_child() {
        let Some((session, req, mut steps)) = fixture("drop_reaps_child") else { return };
        let canvas = report();
        for (prompt, log) in [("cancel-before-id", "before-id"), ("cancel", "runs")] {
            let mut run = Box::pin(run_canvas_comment(&session, &req, &canvas, prompt, false, vec![]));
            let ready = async {
                if prompt == "cancel-before-id" {
                    while !Path::new(log).exists() { tokio::task::yield_now().await; }
                    assert!(steps.try_recv().is_err());
                } else {
                    assert!(steps.recv().await.is_some());
                }
            };
            tokio::select! {
                result = &mut run => panic!("unexpected early completion: {result:?}"),
                step = tokio::time::timeout(Duration::from_secs(5), ready) => step.unwrap(),
            }
            drop(run);
            let record: Value = serde_json::from_str(&fs::read_to_string(log).unwrap()).unwrap();
            assert!(!Path::new(record[4].as_str().unwrap()).parent().unwrap().exists());
            let pid = nix::unistd::Pid::from_raw(record[3].as_i64().unwrap() as i32);
            tokio::time::timeout(Duration::from_secs(2), async {
                while nix::sys::signal::kill(pid, None) != Err(nix::errno::Errno::ESRCH) {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
        }
    }
}
