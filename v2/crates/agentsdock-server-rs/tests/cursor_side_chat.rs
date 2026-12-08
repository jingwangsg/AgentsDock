//! End-to-end boundary regressions for native Cursor Side Chat:
//! - Hub provider auth relay (`AGENTSDOCK_HUB_PROVIDER_AUTH=1` -> `CURSOR_AUTH_TOKEN` + memory store)
//! - Active WAL writer on parent `store.db` (read-only online backup copy without disturbing main turn)
//! - `CursorStreamNormalizer` `turn_finished` early break (child keeps stdout open after `result`)
//! - Interim narration flushed into steps, thinking + tool step formatting, token redaction
//! - Cleanup of copied `store.db` dir and project `agent-transcripts/<copy_id>` dir
//! - Follow-up history injection, Hub auth denial -> `side_question_http_503`, and cancellation

#[cfg(unix)]
mod unix_cursor_side_chat {
    use agentsdock_proto::Backend;
    use agentsdock_server_rs::cursor_runner::{
        cursor_session_dir, cursor_transcript_dir,
    };
    use agentsdock_server_rs::hub_provider_auth;
    use agentsdock_server_rs::side_chat::{router_with_state, SideChatService};
    use agentsdock_server_rs::store::ServerStore;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn make_jwt(claims: &Value) -> String {
        fn b64url(input: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::new();
            let mut i = 0;
            while i + 3 <= input.len() {
                let n = ((input[i] as u32) << 16)
                    | ((input[i + 1] as u32) << 8)
                    | (input[i + 2] as u32);
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push(TABLE[((n >> 6) & 63) as usize] as char);
                out.push(TABLE[(n & 63) as usize] as char);
                i += 3;
            }
            let rem = input.len() - i;
            if rem == 1 {
                let n = (input[i] as u32) << 16;
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
            } else if rem == 2 {
                let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
                out.push(TABLE[((n >> 18) & 63) as usize] as char);
                out.push(TABLE[((n >> 12) & 63) as usize] as char);
                out.push(TABLE[((n >> 6) & 63) as usize] as char);
            }
            out
        }
        format!(
            "{}.{}.sig",
            b64url(br#"{"alg":"none"}"#),
            b64url(&serde_json::to_vec(claims).unwrap())
        )
    }

    fn spawn_mock_hub_relay(
        install_dir: &Path,
        cursor_token: String,
        deny: Arc<AtomicBool>,
    ) -> (PathBuf, std::thread::JoinHandle<()>) {
        let sock = hub_provider_auth::socket_path(install_dir);
        let dir = sock.parent().unwrap().to_path_buf();
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut conn) = stream else { break };
                let mut rdr = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                if rdr.read_line(&mut line).is_err() || line.trim().is_empty() {
                    continue;
                }
                if line.trim() == "\"__stop__\"" {
                    break;
                }
                let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                let resp = if deny.load(Ordering::Acquire) {
                    json!({})
                } else if req[0].as_str() == Some("cursor") {
                    json!({ "accessToken": cursor_token })
                } else {
                    json!({})
                };
                let mut bytes = serde_json::to_vec(&resp).unwrap();
                bytes.push(b'\n');
                let _ = conn.write_all(&bytes);
                let _ = conn.flush();
            }
        });
        (dir, handle)
    }

    async fn poll_until_idle(
        client: &reqwest::Client,
        base: &str,
        session_id: &str,
        token: &str,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let snap: Value = client
                .get(format!("{base}/api/sessions/{session_id}/side-chat"))
                .header("x-agentsdock-token", token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if snap["running"] == json!(false) {
                return snap;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "side chat stayed running too long: {snap}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn cursor_side_chat_uses_hub_auth_breaks_on_turn_finished_and_cleans_up() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_test_writer()
            .try_init();
        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("install");
        let work_dir = dir.path().join("workspace");
        let cursor_cfg = dir.path().join("cursor-cfg");
        let cursor_data = dir.path().join("cursor-data");
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&cursor_cfg).unwrap();
        std::fs::create_dir_all(&cursor_data).unwrap();
        let work_canon = std::fs::canonicalize(&work_dir)
            .unwrap()
            .to_string_lossy()
            .to_string();

        let future_exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
            + 3600.0;
        let cursor_token = make_jwt(&json!({ "sub": "cursor-hub-user", "exp": future_exp }));
        let deny = Arc::new(AtomicBool::new(false));
        let (sock_dir, _relay) =
            spawn_mock_hub_relay(&install_dir, cursor_token.clone(), deny.clone());

        // Populate parent Cursor store.db in WAL mode with an active concurrent write tx.
        let parent_id = "8ec3569b-e86d-4b50-98e9-9556d181ac69";
        let parent_dir = cursor_session_dir(&cursor_cfg, &work_canon, parent_id);
        std::fs::create_dir_all(&parent_dir).unwrap();
        let parent_db = parent_dir.join("store.db");
        let live_writer = Connection::open(&parent_db).unwrap();
        live_writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        let meta_hex = hex::encode(
            serde_json::to_vec(&json!({"agentId": parent_id, "latestRootBlobId": "root_1"}))
                .unwrap(),
        );
        live_writer
            .execute("INSERT INTO meta (key, value) VALUES ('0', ?1)", [&meta_hex])
            .unwrap();
        live_writer
            .execute("INSERT INTO blobs (id, data) VALUES ('root_1', X'010203')", [])
            .unwrap();
        std::fs::write(
            parent_dir.join("meta.json"),
            json!({"cwd": &work_canon}).to_string(),
        )
        .unwrap();
        live_writer
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO blobs (id, data) VALUES ('inflight', X'FF');")
            .unwrap();

        // Fake cursor-agent script that requires CURSOR_AUTH_TOKEN, writes a transcript file,
        // emits Cursor NDJSON events, and then sleeps 30s keeping stdout open after `result`.
        let fake_bin = dir.path().join("fake-cursor-agent");
        let last_prompt_file = dir.path().join("last_prompt.txt");
        let last_copy_id_file = dir.path().join("last_copy_id.txt");
        let hang_mode_file = dir.path().join("hang_mode");
        let script = format!(
            r#"#!/bin/sh
set -eu
prompt=$(cat)
printf '%s' "$prompt" > "{last_prompt}"
if [ "${{CURSOR_AUTH_TOKEN:-}}" != "{expected_tok}" ] || [ "${{AGENT_CLI_CREDENTIAL_STORE:-}}" != "memory" ] || [ -n "${{CURSOR_API_KEY:-}}" ]; then
  echo "Error: Authentication required. Please run 'agent login' first, or set CURSOR_API_KEY environment variable." >&2
  exit 1
fi
copy_id=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then
    copy_id="$arg"
  fi
  prev="$arg"
done
printf '%s' "$copy_id" > "{last_copy}"
# Verify copy store.db exists on disk
if [ ! -f "{cfg_chats}/$copy_id/store.db" ]; then
  echo "Missing copied store.db for $copy_id" >&2
  exit 2
fi
# Simulate Cursor CLI creating a project transcript dir for the copied session
tdir="{transcript_parent}/$copy_id"
mkdir -p "$tdir"
printf '{{"role":"user"}}\n' > "$tdir/transcript.jsonl"
if [ -f "{hang_flag}" ]; then
  printf '{{"type":"system","subtype":"init","session_id":"%s","model":"gemini-4-neon-xhigh"}}\n' "$copy_id"
  sleep 30
  exit 0
fi
printf '{{"type":"system","subtype":"init","session_id":"%s","model":"gemini-4-neon-xhigh"}}\n' "$copy_id"
printf '{{"type":"thinking","subtype":"delta","session_id":"%s","text":"Inspecting Stage 3 run"}}\n' "$copy_id"
printf '{{"type":"thinking","subtype":"completed","session_id":"%s"}}\n' "$copy_id"
printf '{{"type":"assistant","session_id":"%s","message":{{"content":[{{"type":"text","text":"Checking cluster status..."}}]}}}}\n' "$copy_id"
printf '{{"type":"tool_call","subtype":"started","call_id":"call_1","tool_call":{{"shellToolCall":{{"args":{{"command":"squeue -u jing"}}}}}}}}\n'
printf '{{"type":"tool_call","subtype":"completed","call_id":"call_1","tool_call":{{"shellToolCall":{{"args":{{"command":"squeue -u jing"}},"result":{{"success":{{"stdout":"step=12000 token={expected_tok}","exitCode":0}}}}}}}}}}\n'
printf '{{"type":"assistant","session_id":"%s","message":{{"content":[{{"type":"text","text":"Stage 3 is running at step 12000 (leak={expected_tok})."}}]}}}}\n' "$copy_id"
printf '{{"type":"result","subtype":"success","is_error":false,"session_id":"%s","result":"fallback-result","exitCode":0}}\n' "$copy_id"
# Stay open after result just like real Cursor CLI can.
sleep 30
"#,
            last_prompt = last_prompt_file.display(),
            last_copy = last_copy_id_file.display(),
            expected_tok = cursor_token,
            cfg_chats = parent_dir.parent().unwrap().display(),
            transcript_parent = cursor_transcript_dir(&cursor_data, &work_canon, "placeholder")
                .parent()
                .unwrap()
                .display(),
            hang_flag = hang_mode_file.display(),
        );
        std::fs::write(&fake_bin, script).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Isolated process env for this integration test binary.
        std::env::set_var("AGENTSDOCK_HUB_PROVIDER_AUTH", "1");
        std::env::set_var("AGENTS_SERVER_CONFIG_DIR", &install_dir);
        std::env::set_var("CURSOR_BIN", &fake_bin);
        std::env::set_var("CURSOR_CONFIG_DIR", &cursor_cfg);
        std::env::set_var("CURSOR_DATA_DIR", &cursor_data);
        std::env::set_var("CURSOR_API_KEY", "stale-key-must-be-scrubbed");
        hub_provider_auth::clear_caches();

        let store = Arc::new(
            ServerStore::open(
                dir.path().join("store.sqlite3").to_str().unwrap(),
                "test".into(),
                "secret-tok".into(),
            )
            .unwrap(),
        );
        let sess = store
            .create_session(
                None,
                "Stage 3 1128".into(),
                Backend::Cursor,
                None,
                Some(work_canon.clone()),
                Some("gemini-4-neon-xhigh".into()),
                None,
            )
            .unwrap();
        let sess = store
            .patch_session(
                &sess.id,
                &json!({
                    "provider_session_id": parent_id,
                    "cursor_session_id": parent_id,
                }),
            )
            .unwrap();

        let svc = Arc::new(
            SideChatService::new(store.clone(), &dir.path().join("side_chats.sqlite3")).unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router_with_state(svc)).await;
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // 1. Read initial side chat snapshot
        let init: Value = client
            .get(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sc_id = init["side_chat_id"].as_str().unwrap().to_string();

        // 2. Submit first question while parent store.db has an active WAL write transaction.
        let t0 = std::time::Instant::now();
        let resp = client
            .post(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok")
            .json(&json!({
                "request_id": "req_cursor_1",
                "question": "进度如何",
                "side_chat_id": sc_id,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::ACCEPTED);

        let snap1 = poll_until_idle(&client, &base, &sess.id, "secret-tok").await;
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "side chat should break immediately on turn_finished instead of waiting for 30s sleep"
        );
        let ex1 = &snap1["exchanges"][0];
        assert_eq!(ex1["status"], "completed", "exchange failed: {ex1}");
        let answer1 = ex1["answer"].as_str().unwrap();
        assert!(answer1.contains("Stage 3 is running at step 12000"));
        assert!(!answer1.contains(&cursor_token), "hub token leaked in answer");
        assert!(answer1.contains("[REDACTED]"));
        assert!(
            !answer1.contains("Checking cluster status..."),
            "interim assistant narration should be flushed into steps, not concatenated into answer"
        );
        let steps = ex1["steps"].as_array().unwrap();
        assert!(steps.iter().any(|s| s["title"] == "Inspecting Stage 3 run"));
        assert!(steps.iter().any(|s| s["title"] == "Checking cluster status..."));
        let cmd_step = steps
            .iter()
            .find(|s| s["kind"] == "command" && s["title"] == "squeue -u jing")
            .expect("missing formatted shell command step");
        assert_eq!(cmd_step["status"], "completed");
        assert!(
            !cmd_step["output"]
                .as_str()
                .unwrap_or("")
                .contains(&cursor_token),
            "hub token leaked in step output"
        );

        // Verify temporary copy and project transcript dirs were cleaned up.
        let copy1 = std::fs::read_to_string(&last_copy_id_file).unwrap();
        assert!(!copy1.is_empty());
        assert!(!cursor_session_dir(&cursor_cfg, &work_canon, &copy1).exists());
        assert!(!cursor_transcript_dir(&cursor_data, &work_canon, &copy1).exists());

        // 3. Follow-up question carries prior Q&A in stdin prompt.
        let resp2 = client
            .post(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok")
            .json(&json!({
                "request_id": "req_cursor_2",
                "question": "loss 怎么样",
                "side_chat_id": sc_id,
                "after_request_id": "req_cursor_1",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), reqwest::StatusCode::ACCEPTED);
        let snap2 = poll_until_idle(&client, &base, &sess.id, "secret-tok").await;
        assert_eq!(snap2["exchanges"][1]["status"], "completed");
        let prompt2 = std::fs::read_to_string(&last_prompt_file).unwrap();
        assert!(prompt2.contains("Earlier question in this side chat:\n进度如何"));
        assert!(prompt2.contains("Stage 3 is running at step 12000"));
        assert!(prompt2.contains("Question:\nloss 怎么样"));

        // 4. Hub auth denial returns side_question_http_503 and cleans up copy dir.
        deny.store(true, Ordering::Release);
        hub_provider_auth::clear_caches();
        let resp3 = client
            .post(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok")
            .json(&json!({
                "request_id": "req_cursor_3",
                "question": "should fail on hub denial",
                "side_chat_id": sc_id,
                "after_request_id": "req_cursor_2",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp3.status(), reqwest::StatusCode::ACCEPTED);
        let snap3 = poll_until_idle(&client, &base, &sess.id, "secret-tok").await;
        assert_eq!(snap3["exchanges"][2]["status"], "failed");
        assert_eq!(snap3["exchanges"][2]["error"], "side_question_http_503");

        // 5. Cancellation aborts running side chat and removes copy dir + transcript dir.
        deny.store(false, Ordering::Release);
        std::fs::write(&hang_mode_file, b"1").unwrap();
        let resp4 = client
            .post(format!("{base}/api/sessions/{}/side-chat", sess.id))
            .header("x-agentsdock-token", "secret-tok")
            .json(&json!({
                "request_id": "req_cursor_4",
                "question": "cancel me",
                "side_chat_id": sc_id,
                "after_request_id": "req_cursor_3",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp4.status(), reqwest::StatusCode::ACCEPTED);
        tokio::time::sleep(Duration::from_millis(250)).await;
        let cancel_resp = client
            .delete(format!(
                "{base}/api/sessions/{}/side-chat/requests/req_cursor_4",
                sess.id
            ))
            .header("x-agentsdock-token", "secret-tok")
            .send()
            .await
            .unwrap();
        assert_eq!(cancel_resp.status(), reqwest::StatusCode::OK);
        let snap4: Value = cancel_resp.json().await.unwrap();
        assert_eq!(snap4["exchanges"][3]["status"], "cancelled");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let copy4 = std::fs::read_to_string(&last_copy_id_file).unwrap();
        assert!(!cursor_session_dir(&cursor_cfg, &work_canon, &copy4).exists());
        assert!(!cursor_transcript_dir(&cursor_data, &work_canon, &copy4).exists());

        // Parent WAL writer remained undisturbed and commits cleanly.
        live_writer.execute_batch("COMMIT;").unwrap();
        let _ = std::fs::remove_dir_all(&sock_dir);
    }
}
