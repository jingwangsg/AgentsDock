#![cfg(unix)]

use agentsdock_proto::Backend;
use agentsdock_server_rs::{canvas_api, files_api::FilesStore, store::ServerStore};
use serde_json::{json, Value};
use std::{env, fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

#[tokio::test]
async fn canvas_options_reach_the_native_claude_fork_without_changing_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // A dedicated test binary keeps discovery and the fork on the same disposable CLI.
    for key in [
        "AGENTSDOCK_HUB_PROVIDER_AUTH", "AGENTSDOCK_CONFIG_ENV_FILE", "AGENTS_SERVER_CONFIG_DIR",
        "AGENTSDOCK_GEMINI_INFERENCE_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "CODEX_BIN", "CURSOR_BIN",
        "AGY_BIN", "OPENCODE_BIN",
    ] {
        env::remove_var(key);
    }
    for key in ["HOME", "CODEX_HOME", "PATH"] { env::set_var(key, root); }
    let cli = root.join("claude");
    fs::write(&cli, r#"#!/bin/sh
set -eu
case "$1" in
  --version) echo '1.0.0' ;;
  --help) echo "  --model <model> 'fixture-model'"; echo '  --effort <level> (low, high)' ;;
  -p) printf '%s\n' "$@" > args; /bin/cat > prompt; echo '{"type":"result","result":"Checked"}' ;;
  *) exit 1 ;;
esac
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    env::set_var("CLAUDE_BIN", cli);

    let store = Arc::new(ServerStore::open_isolated(root.join("db").to_str().unwrap(), "test".into(), "test".into()).unwrap());
    let session = store.create_session(None, "Canvas".into(), Backend::Claude, None, Some(root.to_string_lossy().into_owned()),
        Some("parent-model".into()), Some("low".into())).unwrap();
    let id = &session.id;
    store.patch_session(id, &json!({"provider_session_id":"parent-thread"})).unwrap();
    let canvas_dir = canvas_api::provision_session_canvas_dir(root, id).unwrap();
    fs::write(canvas_dir.join("report.canvas.tsx"), "export default function Report() { return <h2/> }").unwrap();
    let source = root.join("sample.txt");
    fs::write(&source, "sample").unwrap();
    let (file, _) = FilesStore::from_store(store.clone()).register_file_from_disk(id, &source, None, None, "upload", None, None).unwrap();
    let parent = store.get_session(id).unwrap().unwrap();
    let svc = Arc::new(canvas_api::CanvasService::from_store(store.clone()));
    let mut updates = svc.subscribe();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/sessions/{id}/canvases/report/comments", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, canvas_api::router_with_state(svc)).await.unwrap() });
    let client = reqwest::Client::new();
    let mut post = url.clone();
    for (index, body) in [
        json!({"anchor":{"tag":"h2","text":"[Attached files]"}, "mode":"ask", "body":"", "revision":1,
               "side_chat":true, "model":"fixture-model", "effort":"high", "file_ids":[file.id]}),
        json!({"mode":"edit", "body":"Make the heading larger.", "revision":1, "side_chat":true, "model":null, "effort":null}),
    ].into_iter().enumerate() {
        let ack: Value = client.post(&post).header("x-agentsdock-token", "test").json(&body)
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        post = format!("{url}/{}/messages", ack["thread"]["id"].as_str().unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                updates.recv().await.unwrap();
                let saved: Value = client.get(&url).header("x-agentsdock-token", "test")
                    .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
                let reply = &saved["threads"][0]["messages"][index]["reply"];
                if reply["status"] == "running" { continue; }
                assert_eq!(reply["text"], "Checked");
                break;
            }
        }).await.unwrap();
        let argv = fs::read_to_string(root.join("args")).unwrap();
        let prompt = fs::read_to_string(root.join("prompt")).unwrap();
        assert!(argv.contains("--resume\nparent-thread\n--fork-session\n"));
        assert!(argv.contains("--no-session-persistence\n"));
        assert_eq!(prompt.contains(file.path.as_deref().unwrap()), index == 0);
        if index == 0 {
            assert!(argv.contains("--tools\nRead\n") && argv.contains("--permission-mode\ndontAsk\n"));
            assert!(argv.contains("--model\nfixture-model\n") && argv.contains("--effort\nhigh\n"));
        } else {
            assert!(prompt.contains("[Attached files: sample.txt]"));
            assert!(!argv.contains("--model\n") && !argv.contains("--effort\n"));
            assert!(argv.contains("--permission-mode\nbypassPermissions\n"));
        }
    }
    assert_eq!(store.get_session(id).unwrap().unwrap(), parent);
}
