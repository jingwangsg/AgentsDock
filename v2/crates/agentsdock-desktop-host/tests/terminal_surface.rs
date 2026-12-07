use agentsdock_desktop_host::{ipc::dispatch_ipc, start_async};
use agentsdock_server_rs::{RunningServer, ServerOptions};
use serde_json::json;
use std::time::Duration;

#[tokio::test]
async fn standalone_terminal_accepts_keyboard_input_on_an_authenticated_hub() {
    // This client does not emulate xterm's device-attribute replies during fish startup.
    std::env::set_var("SHELL", "/bin/sh");
    let hub_dir = tempfile::tempdir().unwrap();
    let server = RunningServer::start(ServerOptions {
        bind_http: "127.0.0.1:0".parse().unwrap(),
        bind_quic: "127.0.0.1:0".parse().unwrap(),
        state_dir: hub_dir.path().into(),
        auth_token: "terminal-test-token".into(),
        server_name: "Terminal fixture".into(),
    })
    .await
    .unwrap();
    let data = tempfile::tempdir().unwrap();
    let renderer = tempfile::tempdir().unwrap();
    let (_, _, state, stop) = start_async(
        data.path().into(),
        renderer.path().into(),
        Some(format!("http://{}", server.http_addr)),
        Some("terminal-test-token".into()),
    )
    .await
    .unwrap();
    let surface = dispatch_ipc(
        &state,
        "surfaces:create",
        &[json!({"kind": "terminal", "cwd": hub_dir.path()})],
    )
    .await
    .unwrap();
    let id = surface["id"].as_str().unwrap();
    let profile = json!(state.active_profile_id());
    let mut events = state.event_tx.subscribe();
    dispatch_ipc(
        &state,
        "terminal:connect",
        &[
            profile.clone(),
            json!(0),
            json!(id),
            json!({"columns": 87, "rows": 29}),
        ],
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.name == "terminal:data" && event.payload["sessionId"] == id {
                break;
            }
            if event.name == "terminal:state" {
                assert_ne!(event.payload["state"], "error", "{}", event.payload);
            }
        }
    })
    .await
    .expect("the terminal should produce output from its shell");
    dispatch_ipc(
        &state,
        "terminal:write",
        &[
            profile.clone(),
            json!(0),
            json!(id),
            json!("printf 'PTYSURFACE%s\\n' CONNECTED\r"),
        ],
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut output = String::new();
        while !output.contains("PTYSURFACECONNECTED") {
            let event = events.recv().await.unwrap();
            if event.name == "terminal:data" && event.payload["sessionId"] == id {
                output.push_str(event.payload["data"].as_str().unwrap());
            }
        }
    })
    .await
    .expect("the standalone PTY should execute the command and return its output");
    dispatch_ipc(
        &state,
        "terminal:disconnect",
        &[profile, json!(0), json!(id)],
    )
    .await
    .unwrap();
    dispatch_ipc(&state, "surfaces:remove", &[json!(id)])
        .await
        .unwrap();
    let _ = stop.send(());
    server.shutdown();
}
