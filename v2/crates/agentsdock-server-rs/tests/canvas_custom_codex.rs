#![cfg(unix)]

use agentsdock_proto::Backend;
use agentsdock_server_rs::{canvas_api, files_api::FilesStore, http_compat, store::ServerStore};
use axum::{routing::get, Json, Router};
use serde_json::{json, Value};
use std::{env, fs, os::unix::fs::PermissionsExt, sync::Arc, time::Duration};

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[tokio::test]
async fn custom_codex_canvas_inherits_the_original_endpoint_but_not_the_parent_model_or_effort() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // This binary owns its environment; neither discovery nor the RPC fixture uses a real login.
    for key in ["AGENTSDOCK_HUB_PROVIDER_AUTH", "AGENTSDOCK_CODEX_USE_APP_SERVER", "AGENTSDOCK_MOCK_PROVIDER",
                "AGENTSDOCK_CONFIG_ENV_FILE", "AGENTS_SERVER_CONFIG_DIR", "CURSOR_BIN", "CLAUDE_BIN", "AGY_BIN", "OPENCODE_BIN"] {
        env::remove_var(key);
    }
    for key in ["HOME", "CODEX_HOME"] { env::set_var(key, root); }
    env::set_var("PATH", format!("{}:/usr/bin:/bin", root.display()));
    env::set_var("OPENAI_API_KEY", "ordinary-fixture");
    let exe = root.join("codex");
    fs::write(&exe, r#"#!/usr/bin/env python3
import json, os, sys
if '--version' in sys.argv:
    print('codex-cli 0.178.0')
    sys.exit()
if 'debug' in sys.argv:
    print('{"models":[{"slug":"ordinary","default_reasoning_level":"high"}]}')
    sys.exit()
assert 'app-server' in sys.argv and 'first-fixture' not in str(sys.argv)
assert os.getenv('AGENTSDOCK_CODEX_PROVIDER_API_KEY') == 'first-fixture'
assert not os.getenv('OPENAI_API_KEY')
for line in sys.stdin:
    m = json.loads(line)
    if 'id' not in m: continue
    p, method, res = m.get('params', {}), m['method'], {}
    if method == 'config/read':
        res = {'config': {'cli_auth_credentials_store':'ephemeral','model_provider':'agentsdock_custom',
          'shell_environment_policy':{'exclude':['EXISTING']}, 'model_providers':{'agentsdock_custom':{
          'base_url':os.environ['FIXTURE_ENDPOINT'],'env_key':'AGENTSDOCK_CODEX_PROVIDER_API_KEY','requires_openai_auth':False}}}}
    if method == 'thread/fork':
        res = {'thread':{'id':'branch','modelProvider':'agentsdock_custom'},'modelProvider':'agentsdock_custom'}
        with open('fork.json','w') as f: json.dump(p,f)
    if method == 'turn/start':
        res = {'turn':{'id':'turn'}}
        with open('turn.json','w') as f: json.dump(p,f)
    print(json.dumps(dict(id=m['id'],result=res)),flush=True)
    if method == 'turn/start':
        print('{"method":"item/completed","params":{"threadId":"branch","item":{"type":"agentMessage","text":"Reviewed"}}}',flush=True)
        print('{"method":"turn/completed","params":{"threadId":"branch","turn":{"id":"turn","status":"completed"}}}',flush=True)
"#).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    env::set_var("CODEX_BIN", &exe);
    let refreshed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let endpoint = serve(Router::new().route("/models", get(move || {
        let next = refreshed.swap(true, std::sync::atomic::Ordering::SeqCst);
        async move {
            let mut rows = vec![json!({"id":"parent","reasoning_efforts":["high"]}),
                json!({"id":"review","reasoning_efforts":["low"],"reasoning_summary_supported":true}),
                json!({"id":"non-chat","type":"embedding"})];
            if next { rows.push(json!({"id":"new-review"})); }
            Json(json!({"data":rows}))
        }
    }))).await;
    env::set_var("FIXTURE_ENDPOINT", &endpoint);
    let store = Arc::new(ServerStore::open_isolated(root.join("db").to_str().unwrap(), "test".into(), "test".into()).unwrap());
    let base = serve(http_compat::build_router(store.clone())).await;
    let provider = format!("{base}/api/admin/codex/provider");
    let sessions = format!("{base}/api/sessions");
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-agentsdock-token", "test".parse().unwrap());
    let client = reqwest::Client::builder().default_headers(headers).build().unwrap();
    let create = json!({"backend":"codex","codex_provider":"custom","title":"Canvas","cwd":root,"model":"parent","effort":"high"});
    let saved = json!({"base_url":endpoint,"api_key":"first-fixture","model":"endpoint-default"});
    client.put(&provider).json(&saved).send().await.unwrap().error_for_status().unwrap();
    client.get(format!("{provider}/models")).send().await.unwrap().error_for_status().unwrap();
    let created: Value = client.post(&sessions).json(&create).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(created["session"]["codex_provider"], "custom");
    assert!(!created.to_string().contains("first-fixture"));
    let options = &created["session"]["codex_provider_catalog"];
    assert_eq!(options["model_efforts"]["review"][0]["value"], "low");
    assert!(!options.to_string().contains("non-chat"));
    let catalog: Value = client.get(format!("{base}/api/runtime/catalog")).send().await.unwrap().json().await.unwrap();
    assert_eq!(catalog["backends"]["codex"]["custom_provider"]["models"], options["models"]);
    let id = created["id"].as_str().unwrap();
    store.record_provider_session_id(id, Backend::Codex, "original").unwrap();
    let canvas = canvas_api::provision_session_canvas_dir(root, id).unwrap();
    fs::write(canvas.join("report.canvas.tsx"), "export default function Report() { return <h2/> }").unwrap();
    let image = root.join("photo.png");
    fs::write(&image, b"image").unwrap();
    let (file, _) = FilesStore::from_store(store.clone()).register_file_from_disk(id, &image, None, None, "upload", None, None).unwrap();
    let parent = store.get_session(id).unwrap().unwrap();
    let forked = store.fork_session(id, None, None).unwrap();
    assert_eq!(forked.codex_provider_catalog, parent.codex_provider_catalog);
    assert_eq!(forked.extra["codex_provider_revision"], parent.extra["codex_provider_revision"]);
    let svc = Arc::new(canvas_api::CanvasService::from_store(store.clone()));
    let mut updates = svc.subscribe();
    let url = format!("{}/api/sessions/{id}/canvases/report/comments", serve(canvas_api::router_with_state(svc)).await);
    let mut post = url.clone();
    let mut first = json!({"anchor":{"tag":"h2"}, "mode":"ask", "revision":1, "body":"Review",
        "side_chat":true, "file_ids":[file.id], "model":"review", "effort":"high"});
    assert_eq!(client.post(&url).json(&first).send().await.unwrap().status(), 400);
    first["effort"] = json!("low");
    for patch in [json!({"codex_provider":"default"}), json!({"provider_session_id":"other"})] {
        assert_eq!(client.patch(format!("{sessions}/{id}")).json(&patch).send().await.unwrap().status(), 409);
    }
    client.put(&provider).json(&json!({"base_url":endpoint,"api_key":"replacement","model":"new"}))
        .send().await.unwrap().error_for_status().unwrap();
    let other: Value = client.post(&sessions).json(&json!({"backend":"codex","codex_provider":"custom","cwd":root}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let other_id = other["id"].as_str().unwrap();
    let other_before = store.get_session(other_id).unwrap().unwrap();
    let updated: Value = client.get(format!("{provider}/models?session_id={id}")).send().await.unwrap()
        .error_for_status().unwrap().json().await.unwrap();
    assert!(updated["models"].as_array().unwrap().iter().any(|row| row["value"] == "new-review"));
    let new_parent = store.get_session(id).unwrap().unwrap();
    assert_eq!(new_parent.codex_provider_catalog.as_ref().unwrap()["models"], updated["models"]);
    assert_eq!(new_parent.updated_at, parent.updated_at);
    assert!(new_parent.global_lsn > parent.global_lsn);
    let tested: Value = client.post(format!("{provider}/test"))
        .json(&json!({"session_id":id, "model":"new-review", "credential_id":options["credential_id"]}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(tested["compatibility"], "unsupported");
    let parent = store.get_session(id).unwrap().unwrap();
    assert_eq!(parent.codex_provider_catalog.as_ref().unwrap()["model_capabilities"]["new-review"]["compatibility"], "unsupported");
    assert_eq!(store.get_session(&forked.id).unwrap().unwrap().codex_provider_catalog, parent.codex_provider_catalog);
    assert_eq!(store.get_session(other_id).unwrap().unwrap(), other_before);
    let mut blocked = first.clone();
    blocked["model"] = json!("new-review");
    blocked["effort"] = Value::Null;
    assert_eq!(client.post(&url).json(&blocked).send().await.unwrap().status(), 400);
    for (index, body) in [
        first,
        json!({"mode":"edit", "revision":1, "body":"Apply", "side_chat":true, "model":"manual/other"}),
        json!({"mode":"ask", "revision":1, "body":"Again", "side_chat":true, "model":null}),
    ].into_iter().enumerate() {
        if index == 1 { client.delete(&provider).send().await.unwrap().error_for_status().unwrap(); }
        let ack: Value = client.post(&post).json(&body).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        post = format!("{url}/{}/messages", ack["thread"]["id"].as_str().unwrap());
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                updates.recv().await.unwrap();
                let history: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
                let reply = &history["threads"][0]["messages"][index]["reply"];
                if reply["status"] == "running" { continue; }
                assert_eq!(reply["text"], "Reviewed");
                assert!(!history.to_string().contains("first-fixture"));
                break;
            }
        }).await.unwrap();
        let fork: Value = serde_json::from_slice(&fs::read(root.join("fork.json")).unwrap()).unwrap();
        let turn: Value = serde_json::from_slice(&fs::read(root.join("turn.json")).unwrap()).unwrap();
        assert_eq!(fork["threadId"], "original");
        assert_eq!(fork["ephemeral"], true);
        assert_eq!(fork["excludeTurns"], true);
        assert_eq!(fork["modelProvider"], "agentsdock_custom");
        assert_eq!(fork["sandbox"], if index == 1 { "danger-full-access" } else { "read-only" });
        assert_eq!(turn["threadId"], "branch");
        assert_eq!(turn["model"], ["review","manual/other","endpoint-default"][index]);
        assert_eq!(turn["summary"], if index == 0 { "auto" } else { "none" });
        assert_eq!(turn["collaborationMode"]["settings"]["reasoning_effort"], if index == 0 { json!("low") } else { Value::Null });
        assert_eq!(turn["input"][1]["type"] == "localImage", index == 0);
        assert_eq!(turn["input"][0]["text"].as_str().unwrap().contains("Your answer:\nReviewed"), index > 0);
        assert!(!format!("{fork}{turn}").contains("first-fixture"));
    }
    assert_eq!(store.get_session(id).unwrap().unwrap(), parent);
    assert!(client.post(&sessions).json(&create).send().await.unwrap().status().is_client_error());
}
