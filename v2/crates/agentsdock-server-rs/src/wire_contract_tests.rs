//! Comprehensive Electron wire-contract tests verifying every P0 & P1
//! `agentsdock-server-rs` HTTP & WebSocket schema fix against Electron's strict parsers.

use crate::{
    codex_routes, group_chats_api, http_compat, interactive_shares, jobs_daemon, local_sessions,
    mailbox_cross_chat, pins_api, provider_shared, queue_ops, remote_servers_api, search_export,
    server_lifecycle, side_chat, store::ServerStore, team_hub_api, team_mail_hints,
};
use agentsdock_proto::{Backend, Event};
use axum::Router;
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn spawn_router(app: Router) -> (SocketAddr, String) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    (addr, format!("http://{addr}"))
}

fn sorted_keys(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v
        .as_object()
        .expect("expected JSON object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn is_64_lower_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_iso_rfc3339(s: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(s).is_ok()
}

fn is_bootstrap_proof_format(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("bootstrap_remote.") else {
        return false;
    };
    rest.len() == 43
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

async fn ws_connect(addr: SocketAddr, path: &str, extra_hdrs: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n{extra_hdrs}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut b).await.unwrap();
        buf.push(b[0]);
    }
    (s, String::from_utf8(buf).unwrap())
}

async fn ws_read(s: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut h = [0u8; 2];
    s.read_exact(&mut h).await.unwrap();
    let len = match h[1] & 0x7f {
        126 => {
            let mut e = [0u8; 2];
            s.read_exact(&mut e).await.unwrap();
            u16::from_be_bytes(e) as usize
        }
        127 => {
            let mut e = [0u8; 8];
            s.read_exact(&mut e).await.unwrap();
            u64::from_be_bytes(e) as usize
        }
        n => n as usize,
    };
    let mut p = vec![0u8; len];
    s.read_exact(&mut p).await.unwrap();
    (h[0] & 0x0f, p)
}

async fn ws_send_masked_text(s: &mut TcpStream, text: &str) {
    let bytes = text.as_bytes();
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = vec![0x81];
    if bytes.len() < 126 {
        frame.push(0x80 | (bytes.len() as u8));
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (i, b) in bytes.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    s.write_all(&frame).await.unwrap();
}

#[tokio::test]
async fn p0_1_team_hub_electron_strict_wire_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "team-hub-wire-contract-admin-token-0123456789";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("th.sqlite3").to_str().unwrap(),
            "WireHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let mgr = team_hub_api::TeamHubManager::new(store.clone(), dir.path().to_path_buf());
    let (_, base) = spawn_router(team_hub_api::router_with_manager(mgr.clone())).await;
    let c = reqwest::Client::new();

    // 1. POST /api/admin/team-hub/host/enable -> TeamHubHostRoleResponse + parseTeamHubDiscovery
    let enable: Value = c
        .post(format!("{base}/api/admin/team-hub/host/enable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "request_id": "req-enable-1", "transport": "loopback" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enable["phase"], "complete");
    assert_eq!(enable["request_id"], "req-enable-1");
    assert_eq!(enable["operation"], "enable");
    assert_eq!(enable["server_identity"], store.server_identity());
    assert!(enable["server_instance_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(enable["server_name"], "WireHub");
    assert_eq!(enable["reconnect_required"], false);
    assert!(enable["message"].as_str().is_some());
    assert_eq!(enable["team_hub"]["available"], true);
    assert_eq!(enable["team_hub"]["designated_host"], true);
    assert_eq!(enable["team_hub"]["transport"], "loopback");
    assert!(enable["team_hub"]["hub_url"].is_null());
    assert_eq!(
        enable["team_hub"]["routes"],
        json!([{ "transport": "loopback", "hub_url": null }])
    );

    // 2. GET /api/team-hub/v1/health -> parseHealth strict payload
    let health: Value = c
        .get(format!("{base}/api/team-hub/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["service"], "agentsdock-team-hub");
    assert_eq!(health["api_version"], 1);
    assert_eq!(health["schema_version"], 23);
    assert_eq!(health["bootstrapped"], false);
    assert_eq!(health["bootstrap_required"], true);
    assert!(health["instance_id"].as_str().is_some_and(|s| !s.is_empty()));
    let hub_id = health["hub_id"].as_str().unwrap().to_string();
    let tm = &health["capabilities"]["team_messages"];
    assert_eq!(tm["available"], true);
    assert_eq!(tm["version"], 1);
    assert_eq!(tm["max_title_bytes"], 256);
    assert_eq!(tm["max_body_bytes"], 262144);
    assert_eq!(tm["max_recipients"], 64);
    assert_eq!(tm["max_page_limit"], 100);
    assert_eq!(tm["attachments"]["max_files_per_message"], 10);
    assert_eq!(tm["attachments"]["max_bytes_per_file"], 52428800);
    assert_eq!(tm["attachments"]["max_bytes_per_message"], 104857600);
    assert_eq!(tm["attachments"]["chunk_bytes"], 1048576);
    assert_eq!(tm["attachments"]["retention_days"], 30);
    assert_eq!(tm["skills"]["max_slug_bytes"], 64);
    assert_eq!(tm["skills"]["max_summary_bytes"], 512);
    assert_eq!(tm["skills"]["max_tags"], 16);
    assert_eq!(tm["skills"]["max_tag_bytes"], 32);
    assert_eq!(tm["skills"]["max_change_note_bytes"], 512);

    // 3. POST /api/admin/team-hub/bootstrap-proof -> EXACT 7 keys + regex (explicit Bearer-only auth!)
    let bp: Value = c
        .post(format!("{base}/api/admin/team-hub/bootstrap-proof"))
        .bearer_auth(tok)
        .json(&json!({
            "request_id": "req-bp-1",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": mgr.server_instance_id(),
            "expected_hub_id": hub_id,
            "expected_hub_url": "http://127.0.0.1:7850/api/team-hub",
            "recipient_email": "admin@example.com",
            "display_name": "Admin",
            "device_label": "MacBook",
            "tailnet_login": "admin@tailnet"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sorted_keys(&bp),
        vec![
            "bootstrap_proof",
            "expires_at",
            "hub_id",
            "request_id",
            "server_identity",
            "server_instance_id",
            "tailnet_login"
        ]
    );
    let proof = bp["bootstrap_proof"].as_str().unwrap().to_string();
    assert!(is_bootstrap_proof_format(&proof), "bad proof format: {proof}");
    assert!(is_iso_rfc3339(bp["expires_at"].as_str().unwrap()));

    // 4. Auth endpoints: bootstrap/redeem, sessions/refresh, GET /v1/session
    let auth: Value = c
        .post(format!("{base}/api/team-hub/v1/bootstrap/redeem"))
        .json(&json!({
            "bootstrap_proof": proof,
            "email": "admin@example.com",
            "display_name": "Admin",
            "team_name": "Core Team",
            "device_label": "MacBook"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for bundle in [&auth] {
        assert_eq!(bundle["token_type"], "Bearer");
        assert!(is_iso_rfc3339(bundle["access_expires_at"].as_str().unwrap()));
        assert!(is_iso_rfc3339(bundle["refresh_expires_at"].as_str().unwrap()));
        assert!(bundle["session"]["id"].as_str().is_some());
        assert_eq!(bundle["session"]["device_label"], "MacBook");
        assert!(is_iso_rfc3339(bundle["session"]["expires_at"].as_str().unwrap()));
        assert_eq!(bundle["principal"]["email"], "admin@example.com");
        assert_eq!(bundle["principal"]["display_name"], "Admin");
        assert!(!bundle["teams"].as_array().unwrap().is_empty());
    }
    let access_tok = auth["access_token"].as_str().unwrap().to_string();
    let refresh_tok = auth["refresh_token"].as_str().unwrap().to_string();
    let tid = auth["teams"][0]["id"].as_str().unwrap().to_string();

    let me: Value = c
        .get(format!("{base}/api/team-hub/v1/session"))
        .bearer_auth(&access_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(me["session"]["id"].as_str().is_some());
    assert!(is_iso_rfc3339(me["session"]["expires_at"].as_str().unwrap()));
    assert_eq!(me["principal"]["email"], "admin@example.com");
    assert_eq!(me["teams"][0]["id"], tid);

    let refreshed: Value = c
        .post(format!("{base}/api/team-hub/v1/sessions/refresh"))
        .json(&json!({ "refresh_token": refresh_tok }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refreshed["token_type"], "Bearer");
    assert!(is_iso_rfc3339(refreshed["access_expires_at"].as_str().unwrap()));
    assert!(is_iso_rfc3339(refreshed["refresh_expires_at"].as_str().unwrap()));
    let access_tok = refreshed["access_token"].as_str().unwrap().to_string();

    // 5. Invitations with `invitee_email` + redeem
    let inv: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/invitations"))
        .bearer_auth(&access_tok)
        .json(&json!({ "invitee_email": "teammate@example.com", "role": "member" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(inv["invitation"]["id"].as_str().is_some());
    assert_eq!(inv["invitation"]["invitee_email"], "teammate@example.com");
    assert!(inv["token"].as_str().is_some());
    let redeemed: Value = c
        .post(format!("{base}/api/team-hub/v1/invitations/redeem"))
        .json(&json!({
            "token": inv["token"],
            "email": "teammate@example.com",
            "display_name": "Teammate",
            "device_label": "Linux"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(redeemed["token_type"], "Bearer");
    assert_eq!(redeemed["principal"]["email"], "teammate@example.com");
    assert!(!redeemed["teams"].as_array().unwrap().is_empty());

    // 6. Channels accepting `{ kind, visibility, display_name }` with derived slug
    let chan: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/channels"))
        .bearer_auth(&access_tok)
        .json(&json!({
            "kind": "board",
            "visibility": "team",
            "display_name": "Release Ops"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(chan["channel"]["display_name"], "Release Ops");
    assert_eq!(chan["channel"]["slug"], "release-ops");
    assert_eq!(chan["channel"]["kind"], "board");
    assert_eq!(chan["channel"]["visibility"], "team");
    assert!(chan["channel"]["permissions"].is_object());

    // Enroll a server node so network directory + structured recipients can resolve it
    let _ = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/nodes"))
        .bearer_auth(&access_tok)
        .json(&json!({ "server_identity": "srv_alpha", "server_name": "Alpha" }))
        .send()
        .await
        .unwrap();

    // 7. Messages: BOTH Vec<String> AND Vec<{kind, id?}> recipients + strict TeamMessage fields
    let m1: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages"))
        .bearer_auth(&access_tok)
        .json(&json!({
            "kind": "mail",
            "title": "String recipients",
            "body": "hello world",
            "recipients": ["srv_alpha"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msg1 = &m1["message"];
    let mid1 = msg1["id"].as_str().unwrap().to_string();
    assert!(msg1["sequence"].as_i64().unwrap() >= 1);
    assert_eq!(msg1["body_format"], "markdown");
    assert_eq!(msg1["body_bytes"], 11);
    assert!(is_64_lower_hex(msg1["body_sha256"].as_str().unwrap()));
    assert!(msg1["sender"].is_object());
    assert!(msg1["recipients"].is_array());
    assert!(msg1["attachments"].is_array());
    assert!(msg1.get("in_reply_to_message_id").is_some());
    assert!(msg1.get("skill").is_some());
    assert!(msg1["provenance"].is_object());
    assert!(is_iso_rfc3339(msg1["created_at"].as_str().unwrap()));

    let m2: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages"))
        .bearer_auth(&access_tok)
        .json(&json!({
            "kind": "mail",
            "title": "Structured recipients",
            "body": "reply body",
            "in_reply_to_message_id": mid1,
            "recipients": [{ "kind": "server", "id": "srv_alpha" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(m2["message"]["in_reply_to_message_id"], mid1);

    // 8. Thread endpoint
    let thr: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid1}/thread"))
        .bearer_auth(&access_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(thr["team_id"], tid);
    assert_eq!(thr["anchor_message_id"], mid1);
    assert_eq!(thr["root_message_id"], mid1);
    assert!(thr["messages"].as_array().unwrap().len() >= 1);
    assert!(thr.get("next_after_sequence").is_some());
    assert!(thr["has_more"].is_boolean());
    assert!(thr["truncated"].is_boolean());

    // 9. Bulletin: optional title + GET pagination fields
    let bp_post: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/bulletin"))
        .bearer_auth(&access_tok)
        .json(&json!({ "body": "bulletin without title" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_obj = &bp_post["post"];
    assert!(post_obj["sequence"].as_i64().unwrap() >= 1);
    assert!(post_obj["author"].is_object());
    assert_eq!(post_obj["body_format"], "markdown");
    assert!(post_obj.get("thread_root_post_id").is_some());
    assert!(post_obj.get("reply_to_post_id").is_some());
    assert!(is_iso_rfc3339(post_obj["created_at"].as_str().unwrap()));

    let blt_list: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/bulletin"))
        .bearer_auth(&access_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!blt_list["posts"].as_array().unwrap().is_empty());
    assert!(blt_list.get("next_after_sequence").is_some());
    assert!(blt_list["has_more"].is_boolean());

    // 10. Network directory
    let dir_res: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network"))
        .bearer_auth(&access_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(dir_res["network"].is_object());
    assert!(dir_res["servers"].is_array());
    assert!(dir_res["agents"].is_array());
    assert!(dir_res.get("next_after_server_id").is_some());
    assert!(dir_res["has_more"].is_boolean());

    // 11. Attachments: Electron field names + legacy aliases + GET hides storage_path + 206 Range
    let payload = b"0123456789abcdef";
    let payload_sha = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(payload))
    };
    let att_init: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments"))
        .bearer_auth(&access_tok)
        .json(&json!({
            "file_name": "report.txt",
            "media_type": "text/plain",
            "byte_size": payload.len(),
            "sha256": payload_sha
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(att_init["chunk_bytes"], 1048576);
    assert_eq!(att_init["attachment"]["file_name"], "report.txt");
    assert_eq!(att_init["attachment"]["media_type"], "text/plain");
    assert_eq!(att_init["attachment"]["byte_size"], payload.len());
    assert!(att_init["attachment"].get("storage_path").is_none());
    let aid = att_init["attachment"]["id"].as_str().unwrap().to_string();

    // Legacy alias style also accepted
    let att_legacy = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments"))
        .bearer_auth(&access_tok)
        .json(&json!({ "filename": "legacy.bin", "content_type": "application/octet-stream", "size": 4 }))
        .send()
        .await
        .unwrap();
    assert!(att_legacy.status().is_success());

    // Upload content and inspect GET metadata + 206 Partial Content Range
    let up = c
        .put(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}/content"))
        .bearer_auth(&access_tok)
        .body(payload.to_vec())
        .send()
        .await
        .unwrap();
    assert!(up.status().is_success());

    let att_get: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}"))
        .bearer_auth(&access_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(att_get["attachment"]["id"], aid);
    assert_eq!(att_get["attachment"]["state"], "ready");
    assert!(att_get["attachment"].get("storage_path").is_none());

    let ranged = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments/{aid}/content"))
        .bearer_auth(&access_tok)
        .header("Range", "bytes=2-5")
        .send()
        .await
        .unwrap();
    assert_eq!(ranged.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        ranged.headers().get("content-range").unwrap().to_str().unwrap(),
        "bytes 2-5/16"
    );
    assert_eq!(ranged.bytes().await.unwrap().as_ref(), b"2345");

    // 12. Skills pin/archive: false must NOT invert to true
    let sk: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills"))
        .bearer_auth(&access_tok)
        .json(&json!({ "slug": "deploy-check", "title": "Deploy Check", "body": "steps" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sid = sk["skill"]["id"]
        .as_str()
        .or_else(|| sk["id"].as_str())
        .unwrap()
        .to_string();

    let pin_on: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{sid}/pin"))
        .bearer_auth(&access_tok)
        .json(&json!({ "pinned": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&pin_on), vec!["skill"]);
    assert_eq!(pin_on["skill"]["pinned"], true);

    let pin_off: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{sid}/pin"))
        .bearer_auth(&access_tok)
        .json(&json!({ "pinned": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&pin_off), vec!["skill"]);
    assert_eq!(pin_off["skill"]["pinned"], false);

    let arch_on: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{sid}/archive"))
        .bearer_auth(&access_tok)
        .json(&json!({ "archived": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&arch_on), vec!["skill"]);
    assert_eq!(arch_on["skill"]["archived"], true);

    let arch_off: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{sid}/archive"))
        .bearer_auth(&access_tok)
        .json(&json!({ "archived": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&arch_off), vec!["skill"]);
    assert_eq!(arch_off["skill"]["archived"], false);

    // 13. POST /api/admin/team-hub/host/disable -> TeamHubHostRoleResponse
    let disable: Value = c
        .post(format!("{base}/api/admin/team-hub/host/disable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "request_id": "req-disable-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(disable["phase"], "complete");
    assert_eq!(disable["request_id"], "req-disable-1");
    assert_eq!(disable["operation"], "disable");
    assert_eq!(disable["reconnect_required"], false);
    assert_eq!(disable["team_hub"]["available"], false);
    assert_eq!(disable["team_hub"]["designated_host"], false);
}

#[tokio::test]
async fn p0_2_team_mail_hints_cursors_and_routes_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "hints-contract-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("h.sqlite3").to_str().unwrap(),
            "Hints".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "MailChat".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let broker = team_mail_hints::RuntimeMailHintsBroker::from_store(store.clone());
    broker.publish_mail_hint("team_1");
    broker.publish_bulletin_hint("team_1");

    let (addr, base) = spawn_router(team_mail_hints::router_with_broker(broker.clone())).await;
    let c = reqwest::Client::new();

    // Grant a route and verify GET /api/sessions/:id/agent-team-mail-routes
    let grant_resp = c
        .post(format!("{base}/api/sessions/{}/agent-team-mail-routes", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "team_id": "team_1",
            "target_id": "srv_alpha",
            "display_name": "Alpha Server"
        }))
        .send()
        .await
        .unwrap();
    assert!(grant_resp.status().is_success());

    let routes: Value = c
        .get(format!("{base}/api/sessions/{}/agent-team-mail-routes", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r0 = &routes["routes"][0];
    assert_eq!(r0["available"], true);
    assert!(r0["unavailable_reason"].is_null());

    // v1 WS cursor: EXACT 6 keys (no query string + 3-key JSON handshake frame)
    let (mut s1, hdr1) = ws_connect(
        addr,
        "/api/team-mail-hints/events",
        &format!(
            "Sec-WebSocket-Protocol: {}\r\nAuthorization: Bearer {tok}\r\n",
            team_mail_hints::MAIL_HINTS_PROTOCOL_V1
        ),
    )
    .await;
    assert!(hdr1.contains("101"));
    ws_send_masked_text(
        &mut s1,
        &json!({ "version": 1, "team_id": "team_1", "previous_cursor": null }).to_string(),
    )
    .await;
    let (_, raw1) = ws_read(&mut s1).await;
    let frame1: Value = serde_json::from_slice(&raw1).unwrap();
    assert_eq!(
        sorted_keys(&frame1["cursor"]),
        vec![
            "arrival_id",
            "recipient_server_id",
            "reset",
            "team_id",
            "through_sequence",
            "version"
        ]
    );
    assert_eq!(frame1["cursor"]["version"], 1);
    assert_eq!(frame1["cursor"]["through_sequence"], 1);

    // v2 WS cursor: EXACT 3 outer keys (NO outer team_id) + 6-key mail + 8-key bulletin
    let (mut s2, hdr2) = ws_connect(
        addr,
        "/api/team-mail-hints/events",
        &format!(
            "Sec-WebSocket-Protocol: {}\r\nAuthorization: Bearer {tok}\r\n",
            team_mail_hints::MAIL_HINTS_PROTOCOL_V2
        ),
    )
    .await;
    assert!(hdr2.contains("101"));
    ws_send_masked_text(
        &mut s2,
        &json!({ "version": 2, "team_id": "team_1", "previous_cursor": null }).to_string(),
    )
    .await;
    let (_, raw2) = ws_read(&mut s2).await;
    let frame2: Value = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(
        sorted_keys(&frame2["cursor"]),
        vec!["bulletin", "mail", "version"]
    );
    assert_eq!(frame2["cursor"]["version"], 2);
    assert!(frame2["cursor"].get("team_id").is_none());
    assert_eq!(
        sorted_keys(&frame2["cursor"]["mail"]),
        vec![
            "arrival_id",
            "recipient_server_id",
            "reset",
            "team_id",
            "through_sequence",
            "version"
        ]
    );
    assert_eq!(
        sorted_keys(&frame2["cursor"]["bulletin"]),
        vec![
            "change_id",
            "change_kind",
            "message_id",
            "message_version",
            "reset",
            "team_id",
            "through_sequence",
            "version"
        ]
    );
    assert_eq!(frame2["cursor"]["bulletin"]["through_sequence"], 1);
}

#[tokio::test]
async fn p0_3_mailbox_inbox_and_handoff_routes_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "mailbox-contract-token-0123456789";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("mb.sqlite3").to_str().unwrap(),
            "Mailbox".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let src = store
        .create_session(None, "Sender Chat".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let dst = store
        .create_session(None, "Receiver Chat".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let mb = mailbox_cross_chat::CrossChatMailbox::from_store(store.clone()).unwrap();
    let (_, base) = spawn_router(mailbox_cross_chat::router_with_mailbox(mb.clone())).await;
    let c = reqwest::Client::new();

    // Create handoff route: revision as string + target object
    let created: Value = c
        .post(format!("{base}/api/sessions/{}/agent-handoff-routes", src.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "target_session_id": dst.id, "alias": "receiver", "actions": ["instruction"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let r0 = &created["route"];
    let route_id = r0["route_id"].as_str().unwrap().to_string();
    let pair_id = r0["pair_id"].as_str().unwrap().to_string();
    let rev_str = r0["revision"].as_str().expect("revision must serialize as string").to_string();
    assert_eq!(r0["target"]["session_id"], dst.id);
    assert_eq!(r0["target"]["title"], "Receiver Chat");
    assert_eq!(r0["target"]["backend"], "codex");
    assert_eq!(r0["target"]["archived"], false);
    assert_eq!(r0["target"]["available"], true);
    assert!(r0["target"]["unavailable_reason"].is_null());

    // PATCH accepts string expected_revision AND integer expected_revision
    let patched1: Value = c
        .patch(format!("{base}/api/sessions/{}/agent-handoff-routes/{route_id}", src.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "alias": "receiver-v2", "expected_revision": rev_str }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rev2_num: u64 = patched1["route"]["revision"].as_str().unwrap().parse().unwrap();
    let patched2 = c
        .patch(format!("{base}/api/sessions/{}/agent-handoff-routes/{route_id}", src.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "alias": "receiver-v3", "expected_revision": rev2_num }))
        .send()
        .await
        .unwrap();
    assert!(patched2.status().is_success());

    // Deliver a message into dst inbox and verify parseChatInboxPage schema
    mb.store_mailbox_envelope(&src.id, &dst.id, &pair_id, "run_mb_1", "hello inbox", None)
        .unwrap();
    let inbox: Value = c
        .get(format!("{base}/api/sessions/{}/inbox", dst.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let msg = &inbox["messages"][0];
    assert_eq!(msg["source_title"], "Sender Chat");
    assert_eq!(msg["conversation_mode"], "async_route_v1");
    assert_eq!(msg["delivery_mode"], "mailbox");
    assert!(matches!(msg["state"].as_str(), Some("unread" | "read" | "handled")));
    assert_eq!(msg["body_chars"], 11);
    assert!(msg["message_revision"].is_number() || msg["message_revision"].is_string());
    assert!(is_64_lower_hex(msg["body_sha256"].as_str().unwrap()));
    assert!(is_iso_rfc3339(msg["created_at"].as_str().unwrap()));
    assert!(is_iso_rfc3339(msg["received_at"].as_str().unwrap()));
    assert!(msg.get("reply_to_message_id").is_some());
    assert_eq!(inbox["senders"][0]["source_title"], "Sender Chat");

    // DELETE route requires expected_revision (revoke_requires_revision: true)
    let del_missing = c
        .delete(format!("{base}/api/sessions/{}/agent-handoff-routes/{route_id}", src.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(del_missing.status(), reqwest::StatusCode::BAD_REQUEST);
    let rev3_num = patched2
        .json::<Value>()
        .await
        .unwrap()["route"]["revision"]
        .as_str()
        .unwrap()
        .to_string();
    // DELETE route returns { ok: true, deleted: true, route_id }
    let del: Value = c
        .delete(format!(
            "{base}/api/sessions/{}/agent-handoff-routes/{route_id}?expected_revision={rev3_num}",
            src.id
        ))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(del["ok"], true);
    assert_eq!(del["deleted"], true);
    assert_eq!(del["route_id"], route_id);
}

#[tokio::test]
async fn p0_4_group_chats_wire_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "group-contract-token-0123456789";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("gc.sqlite3").to_str().unwrap(),
            "Groups".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let s1 = store
        .create_session(None, "Agent A".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let s2 = store
        .create_session(None, "Agent B".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let mgr = group_chats_api::GroupChatManager::open(store.clone(), dir.path().to_path_buf()).unwrap();
    let (_, base) = spawn_router(group_chats_api::router_with_manager(mgr)).await;
    let c = reqwest::Client::new();

    let created: Value = c
        .post(format!("{base}/api/group-chats"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "title": "Wire Squad",
            "members": [{ "session_id": s1.id }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let grp = &created["group"];
    let gid = grp["id"].as_str().unwrap().to_string();
    assert!(grp["active_members"].is_object());
    assert!(grp["pending_cancellations"].is_array());
    assert!(grp["members"][0]["key"].as_str().is_some());
    assert!(grp["members"][0]["server_identity"].as_str().is_some());

    // POST /members includes "events"
    let added: Value = c
        .post(format!("{base}/api/group-chats/{gid}/members"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "members": [{ "session_id": s2.id }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(added["events"].is_array());
    let ev = &added["events"][0];
    assert_eq!(ev["id"], ev["event_id"]);
    assert_eq!(ev["group_id"], gid);
    assert!(ev.get("sender_kind").is_some());
    assert!(ev.get("sender_server_name").is_some());
    assert!(ev.get("sender_backend").is_some());
    assert!(ev.get("dispatch_id").is_some());
    assert!(ev.get("client_request_id").is_some());
    assert!(ev["metadata"].is_object());

    // POST /messages includes "added_members" & "deduplicated"
    let sent: Value = c
        .post(format!("{base}/api/group-chats/{gid}/messages"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "text": "hello squad", "client_request_id": "req-gc-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sent["added_members"].is_array());
    assert_eq!(sent["deduplicated"], false);

    // POST /stop includes "cancelled_count" & "event"
    let stopped: Value = c
        .post(format!("{base}/api/group-chats/{gid}/stop"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stopped["cancelled_count"].is_u64());
    assert!(stopped["event"].is_object());

    // POST /members/remove includes "event"
    let removed: Value = c
        .post(format!("{base}/api/group-chats/{gid}/members/remove"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "session_id": s2.id }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(removed["event"].is_object());
}

async fn delegation_server(dir: &std::path::Path, name: &str, token: &str) -> (SocketAddr, String, Arc<ServerStore>) {
    let store = Arc::new(ServerStore::open_isolated(
        dir.join(name).join("state.sqlite3").to_str().unwrap(), name.into(), token.into(),
    ).unwrap());
    let (addr, url) = spawn_router(http_compat::build_router(store.clone())).await;
    (addr, url, store)
}

async fn register_hop(client: &reqwest::Client, base: &str, token: &str, peer: &str, peer_token: &str) -> String {
    let remote: Value = client.post(format!("{base}/api/admin/remote-servers"))
        .header("X-AgentsDock-Token", token)
        .json(&json!({"ssh_host":peer,"remote_port":7850,"install_dir":"~/.agentsdock","token":peer_token}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    remote["id"].as_str().unwrap().to_owned()
}

const MAC_TOKEN: &str = "mac-client-0123456789abcdef0123456789";
const VM_TOKEN: &str = "vm-server-0123456789abcdef0123456789";

#[tokio::test]
async fn delegated_hub_resolves_flat_remote_http_and_ws_only_while_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, mac, _) = delegation_server(dir.path(), "mac", MAC_TOKEN).await;
    let (_, vm, vm_store) = delegation_server(dir.path(), "vm", VM_TOKEN).await;
    let peer_token = "peer-server-0123456789abcdef0123456789";
    let (_, peer, peer_store) = delegation_server(dir.path(), "peer", peer_token).await;
    let c = reqwest::Client::new();
    let vm_id = register_hop(&c, &mac, MAC_TOKEN, &vm, VM_TOKEN).await;
    let peer_id = register_hop(&c, &vm, VM_TOKEN, &peer, peer_token).await;
    let setting = format!("{mac}/api/admin/remote-servers/delegated-hub");
    let base = format!("{mac}/api/remote/{peer_id}");
    for proxy in [false, true] {
        c.put(&setting).header("X-AgentsDock-Token", MAC_TOKEN)
            .json(&json!({"remote_id":vm_id,"proxy_remotes":proxy})).send().await.unwrap().error_for_status().unwrap();
        let h = c.get(format!("{base}/api/health")).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap();
        if !proxy {
            assert_eq!(h.status(), 404);
            continue;
        }
        assert_eq!(h.status(), 200);
        assert_eq!(h.json::<Value>().await.unwrap()["server_identity"], peer_store.server_identity());
    }
    let direct: Value = c.get(format!("{mac}/api/remote/{vm_id}/api/health")).header("X-AgentsDock-Token", MAC_TOKEN)
        .send().await.unwrap().json().await.unwrap();
    assert_eq!(direct["server_identity"], vm_store.server_identity());
    assert_eq!(c.get(format!("{base}/api/health")).send().await.unwrap().status(), 401);
    let created: Value = c.post(format!("{base}/api/group-chats")).header("X-AgentsDock-Token", MAC_TOKEN)
        .json(&json!({"title":"Downstream"})).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    let gid = created["group"]["id"].as_str().unwrap();
    let (mut stream, _) = ws_connect(addr, &format!("/api/remote/{peer_id}/api/group-chats/{gid}/events"),
        &format!("X-AgentsDock-Token: {MAC_TOKEN}\r\n")).await;
    let (op, msg) = tokio::time::timeout(std::time::Duration::from_secs(5), ws_read(&mut stream)).await.unwrap();
    assert_eq!(op, 1);
    assert_eq!(serde_json::from_slice::<Value>(&msg).unwrap()["server_identity"],peer_store.server_identity());
    c.delete(&setting).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().error_for_status().unwrap();
    assert_eq!(c.get(format!("{base}/api/health")).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().status(),404);
}

#[tokio::test]
async fn delegated_hub_groups_share_writes_replay_and_restore_local_groups() {
    let dir = tempfile::tempdir().unwrap();
    let (addr, mac, mac_store) = delegation_server(dir.path(), "mac", MAC_TOKEN).await;
    let (_, vm, vm_store) = delegation_server(dir.path(), "vm", VM_TOKEN).await;
    let c = reqwest::Client::new();
    let vm_id = register_hop(&c, &mac, MAC_TOKEN, &vm, VM_TOKEN).await;
    let setting = format!("{mac}/api/admin/remote-servers/delegated-hub");
    let groups = format!("{mac}/api/group-chats");
    c.post(&groups).header("X-AgentsDock-Token", MAC_TOKEN).json(&json!({"title":"Local"}))
        .send().await.unwrap().error_for_status().unwrap();
    c.put(&setting).header("X-AgentsDock-Token", MAC_TOKEN).json(&json!({"remote_id":vm_id}))
        .send().await.unwrap().error_for_status().unwrap();
    assert_eq!(c.get(&groups).send().await.unwrap().status(), 401);
    let created: Value = c.post(&groups).header("X-AgentsDock-Token", MAC_TOKEN).json(&json!({"title":"Shared"}))
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(created["group"]["home_server_identity"], vm_store.server_identity());
    let gid = created["group"]["id"].as_str().unwrap();
    let remote = format!("{vm}/api/group-chats/{gid}");
    c.post(format!("{remote}/messages")).header("X-AgentsDock-Token", VM_TOKEN).json(&json!({"text":"From VM"}))
        .send().await.unwrap().error_for_status().unwrap();
    let listing: Value = c.get(&groups).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().json().await.unwrap();
    assert_eq!(listing["server_identity"],mac_store.server_identity());
    assert_eq!(listing["groups"].as_array().unwrap().len(),1);
    assert_eq!(listing["groups"][0]["id"],gid);
    let (mut stream, _) = ws_connect(addr, &format!("/api/group-chats/{gid}/events?after=0"),
        &format!("X-AgentsDock-Token: {MAC_TOKEN}\r\n")).await;
    let (op, msg) = tokio::time::timeout(std::time::Duration::from_secs(5), ws_read(&mut stream)).await.unwrap();
    assert_eq!(op, 1);
    assert_eq!(serde_json::from_slice::<Value>(&msg).unwrap()["event"]["text"],"From VM");
    c.patch(format!("{groups}/{gid}")).header("X-AgentsDock-Token",MAC_TOKEN)
        .json(&json!({"title":"Updated"})).send().await.unwrap().error_for_status().unwrap();
    let after: Value = c.get(remote).header("X-AgentsDock-Token", VM_TOKEN).send().await.unwrap().json().await.unwrap();
    assert_eq!(after["group"]["title"],"Updated");
    c.delete(&setting).header("X-AgentsDock-Token",MAC_TOKEN).send().await.unwrap().error_for_status().unwrap();
    let local: Value = c.get(groups).header("X-AgentsDock-Token",MAC_TOKEN).send().await.unwrap().json().await.unwrap();
    assert_eq!(local["groups"].as_array().unwrap().len(),1);
    assert_eq!(local["groups"][0]["title"],"Local");
}

#[tokio::test]
async fn delegated_hub_offline_never_creates_local_groups() {
    let dir = tempfile::tempdir().unwrap();
    let (_, mac, _) = delegation_server(dir.path(), "mac", MAC_TOKEN).await;
    let c = reqwest::Client::new();
    let offline = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let vm = format!("http://{}", offline.local_addr().unwrap());
    let vm_id = register_hop(&c, &mac, MAC_TOKEN, &vm, VM_TOKEN).await;
    let setting = format!("{mac}/api/admin/remote-servers/delegated-hub");
    c.put(&setting).header("X-AgentsDock-Token", MAC_TOKEN).json(&json!({"remote_id":vm_id}))
        .send().await.unwrap().error_for_status().unwrap();
    drop(offline);
    let groups = format!("{mac}/api/group-chats");
    let list: Value = c.get(&groups).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().json().await.unwrap();
    assert_eq!(list["delegated_hub_offline"], true);
    assert_eq!(list["groups"], json!([]));
    let write = c.post(&groups).header("X-AgentsDock-Token", MAC_TOKEN)
        .json(&json!({"title":"Must not fork"})).send().await.unwrap();
    assert_eq!(write.status(), 502);
    c.delete(setting).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().error_for_status().unwrap();
    let local: Value = c.get(groups).header("X-AgentsDock-Token", MAC_TOKEN).send().await.unwrap().json().await.unwrap();
    assert_eq!(local["groups"], json!([]));
}

#[tokio::test]
async fn p0_5_remote_servers_delegated_hub_and_update_all_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "remote-contract-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("rs.sqlite3").to_str().unwrap(),
            "LocalHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let mgr = remote_servers_api::RemoteServerManager::new(store.clone(), dir.path().to_path_buf());
    // Default delegated_hub_status has provider_auth_mode: null (never "synced")
    let init_status = mgr.delegated_hub_status();
    assert!(init_status["provider_auth_mode"].is_null());

    let (_, base) = spawn_router(remote_servers_api::router_with_manager(mgr.clone())).await;
    let c = reqwest::Client::new();

    // Register a direct HTTP remote so we can test delegated-hub + update-all
    let peer_dir = tempfile::tempdir().unwrap();
    let peer_store = Arc::new(
        ServerStore::open(
            peer_dir.path().join("p.sqlite3").to_str().unwrap(),
            "Peer".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let (_, peer_base) = spawn_router(http_compat::build_router(peer_store.clone())).await;

    let reg: Value = c
        .post(format!("{base}/api/admin/remote-servers"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "name": "Peer Remote",
            "ssh_host": peer_base,
            "install_dir": "~/.agentsdock",
            "remote_port": 7850,
            "token": tok,
            "peer_server_identity": peer_store.server_identity()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rid = reg["id"].as_str().unwrap().to_string();

    // PUT /api/admin/remote-servers/delegated-hub -> returns auth_sync & provider_auth_mode != "synced"
    let put_dh: Value = c
        .put(format!("{base}/api/admin/remote-servers/delegated-hub"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "remote_id": rid, "sync_auth": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(put_dh.get("auth_sync").is_some());
    assert_eq!(put_dh["delegated_hub"]["provider_auth_mode"], "remote");

    // POST /api/admin/remote-servers/delegated-hub/sync-auth -> exact fields
    let sync: Value = c
        .post(format!("{base}/api/admin/remote-servers/delegated-hub/sync-auth"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sync["remote_id"], rid);
    assert_eq!(sync["remote_name"], "Peer Remote");
    assert!(sync["synced"].is_array());
    assert!(sync["skipped"].is_array());
    assert!(sync["promoted_standalone_hub"].is_boolean());

    // POST /api/admin/remote-servers/update-all with an active hub run -> hub entry uses "id": null
    let sess = store
        .create_session(None, "ActiveRun".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let (tx, _rx) = tokio::sync::oneshot::channel();
    store.register_active_run(&sess.id, "run_upd_1", tx);
    let upd: Value = c
        .post(format!("{base}/api/admin/remote-servers/update-all"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "force": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let running = upd["running"].as_array().unwrap();
    assert!(running.iter().any(|r| r["id"].is_null() && r["running"] == 1));
}

#[tokio::test]
async fn p0_6_codex_provider_wire_api_models_and_test_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "codex-contract-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("cx.sqlite3").to_str().unwrap(),
            "CodexSrv".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let (_, base) = spawn_router(codex_routes::router_with_config(
        store,
        dir.path().to_path_buf(),
        crate::codex_app_server::active_codex_manager(),
    ))
    .await;
    let c = reqwest::Client::new();

    // Mock OpenAI-compatible upstream returning /v1/models and /v1/responses
    let mock_upstream = Router::new()
        .route(
            "/v1/models",
            axum::routing::get(|| async {
                axum::Json(json!({ "data": [{ "id": "gpt-5.4-codex" }] }))
            }),
        )
        .route(
            "/v1/responses",
            axum::routing::post(|| async { axum::Json(json!({ "id": "resp_1", "output": [] })) }),
        );
    let (_, mock_base) = spawn_router(mock_upstream).await;

    // GET / PUT /api/admin/codex/provider -> wire_api: "responses"
    let g: Value = c
        .get(format!("{base}/api/admin/codex/provider"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(g["wire_api"], "responses");

    let p: Value = c
        .put(format!("{base}/api/admin/codex/provider"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "base_url": format!("{mock_base}/v1"),
            "api_key": "sk-test-1234567890",
            "model": "gpt-5.4-codex"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p["wire_api"], "responses");

    // GET /api/admin/codex/provider/models -> { ok: true, models: [{ value, label, id }], efforts: [...] }
    let m: Value = c
        .get(format!("{base}/api/admin/codex/provider/models"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(m["ok"], true);
    assert!(m["efforts"].is_array());
    let first = &m["models"][0];
    assert_eq!(first["value"], "gpt-5.4-codex");
    assert_eq!(first["label"], "gpt-5.4-codex");
    assert_eq!(first["id"], "gpt-5.4-codex");

    // POST /api/admin/codex/provider/test -> valid Electron status union + ok == (status == "ready")
    let t: Value = c
        .post(format!("{base}/api/admin/codex/provider/test"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "model": "gpt-5.4-codex" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t["status"], "ready");
    assert_eq!(t["ok"], true);

    // DELETE /api/admin/codex/provider -> still includes wire_api: "responses"
    let d: Value = c
        .delete(format!("{base}/api/admin/codex/provider"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(d["wire_api"], "responses");
}

#[tokio::test]
async fn p0_7_and_p0_8_local_sessions_and_side_questions_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "local-side-contract-token-0123456789";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("ls.sqlite3").to_str().unwrap(),
            "LocalSide".into(),
            tok.into(),
        )
        .unwrap(),
    );

    // P0 #7a: LocalSessionCandidate.cwd serializes explicit null when None
    let cand = local_sessions::LocalSessionCandidate {
        backend: "claude".into(),
        provider_session_id: "sess_no_cwd".into(),
        label: "No CWD".into(),
        cwd: None,
        updated_at: Utc::now().to_rfc3339(),
        transcript_path: None,
    };
    let cand_json = serde_json::to_value(&cand).unwrap();
    assert!(cand_json.as_object().unwrap().contains_key("cwd"));
    assert!(cand_json["cwd"].is_null());

    // P0 #7b & #7c: bulk-import with 0 messages -> ok: false; reload-history -> removed: []
    let roots = local_sessions::LocalSessionRoots {
        claude_projects: dir.path().join("claude"),
        codex_sessions: dir.path().join("codex"),
        codex_session_index: dir.path().join("codex/session_index.jsonl"),
        cursor_chats: dir.path().join("cursor"),
        gemini_conversations: dir.path().join("gemini"),
    };
    let ls_state = Arc::new(local_sessions::LocalSessionsState::new(
        store.clone(),
        dir.path().to_path_buf(),
        roots,
    ));
    let (_, ls_base) = spawn_router(local_sessions::router_with_state(ls_state)).await;
    let c = reqwest::Client::new();

    let bulk: Value = c
        .post(format!("{ls_base}/api/sessions/bulk-import"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "items": [{ "backend": "claude", "provider_session_id": "nonexistent_transcript" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bulk["results"][0]["ok"], false);
    assert_eq!(bulk["results"][0]["imported"], 0);

    let sess = store
        .create_session(None, "ReloadTest".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let reload: Value = c
        .post(format!("{ls_base}/api/sessions/{}/history/reload", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reload["removed"], json!([]));

    // P0 #8: POST /api/sessions/:id/side-questions -> HTTP 200 & parseSideQuestionAnswer contract
    let sc_svc = Arc::new(
        side_chat::SideChatService::new(store.clone(), &dir.path().join("side.sqlite3")).unwrap(),
    );
    sc_svc.set_executor(Arc::new(|_req| {
        Box::pin(async {
            Ok(side_chat::SideChatAnswer {
                answer: "42 is the answer.".into(),
                context_note: String::new(),
                provider_turn_id: None,
            })
        })
    }));
    let (_, sc_base) = spawn_router(side_chat::router_with_state(sc_svc)).await;
    let sq_resp = c
        .post(format!("{sc_base}/api/sessions/{}/side-questions", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "request_id": "sq_req_12345678",
            "question": "What is the answer?"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sq_resp.status(), reqwest::StatusCode::OK);
    let sq: Value = sq_resp.json().await.unwrap();
    assert_eq!(sq["request_id"], "sq_req_12345678");
    assert_eq!(sq["session_id"], sess.id);
    assert_eq!(sq["backend"], "claude");
    assert_eq!(sq["answer"], "42 is the answer.");
    // Electron parseSideQuestionAnswer rejects context_note === null (must be string or omitted)
    assert!(sq.get("context_note").map_or(true, Value::is_string));
}

#[tokio::test]
async fn p1_9_health_capabilities_electron_contract() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "health-caps-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("hc.sqlite3").to_str().unwrap(),
            "CapsHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let (_, base) = spawn_router(http_compat::build_router(store)).await;
    let c = reqwest::Client::new();

    let h: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let caps = &h["capabilities"];

    // local_session_import_v1 + _cursor_v1 + _gemini_v1
    let lsi = &caps["local_session_import_v1"];
    assert_eq!(lsi["required"], false);
    assert!(lsi["message"].is_string()); // strict typeof === 'string' in local-session-import.ts
    assert!(lsi["action"].is_null());
    assert_eq!(lsi["max_batch_items"], 50);
    assert_eq!(lsi["max_list_items"], 200);
    assert_eq!(caps["local_session_import_cursor_v1"]["history_mode"], "initial_text_snapshot");
    assert_eq!(caps["local_session_import_gemini_v1"]["history_mode"], "initial_text_snapshot");

    // team_mail_hints_v1 exact 6 keys & team_mail_hints_v2 exact 7 keys
    assert_eq!(
        sorted_keys(&caps["team_mail_hints_v1"]),
        vec![
            "enabled",
            "mailbox",
            "mailbox_coverage",
            "version",
            "websocket_path",
            "websocket_protocol"
        ]
    );
    assert_eq!(caps["team_mail_hints_v1"]["version"], 1);
    assert_eq!(
        sorted_keys(&caps["team_mail_hints_v2"]),
        vec![
            "bulletin_coverage",
            "enabled",
            "mailbox",
            "mailbox_coverage",
            "version",
            "websocket_path",
            "websocket_protocol"
        ]
    );
    assert_eq!(caps["team_mail_hints_v2"]["version"], 2);

    // team_hub_v1 + team_hub_host_control_v1
    let th = &caps["team_hub_v1"];
    for k in [
        "designated_host",
        "base_path",
        "hub_id",
        "host_server_identity",
        "message",
        "action",
        "transport",
        "hub_url",
        "routes",
    ] {
        assert!(th.get(k).is_some(), "missing team_hub_v1.{k}");
    }
    assert_eq!(caps["team_hub_host_control_v1"]["available"], true);

    // remote_servers_v1 (delegated_hub must be null or object, NEVER boolean)
    let rs = &caps["remote_servers_v1"];
    assert_eq!(rs["required"], false);
    assert_eq!(rs["ssh_available"], true);
    assert_eq!(rs["update_all_hub_first"], true);
    assert!(rs["delegated_hub"].is_null() || rs["delegated_hub"].is_object());

    // server_restart
    let sr = &caps["server_restart"];
    assert_eq!(sr["force_restart"], true);
    assert_eq!(sr["force_confirmation_required"], true);
    assert!(sr.get("blocker_snapshot").is_some());

    // local_provider_commands_v1, subagent_limit_v1.backends, port_forwarding_v1.path_template
    assert_eq!(caps["provider_commands_v1"]["available"], true);
    assert_eq!(caps["local_provider_commands_v1"]["available"], true);
    let backends: BTreeSet<&str> = caps["subagent_limit_v1"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(backends.contains("codex") && backends.contains("claude"));
    assert_eq!(
        caps["port_forwarding_v1"]["path_template"],
        "/api/sessions/{session_id}/ports/{port}/tunnel/ws"
    );
}

#[tokio::test]
async fn p1_10_to_16_jobs_provider_search_lifecycle_pins_shares_queue_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "p1-rest-contract-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("p1.sqlite3").to_str().unwrap(),
            "P1Server".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "P1 Chat".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let ev1 = store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_started".into(),
                prompt: Some("Find needle in haystack".into()),
                run_id: Some("run_p1".into()),
                ts: Utc::now().to_rfc3339(),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    let _ = store.append_event(
        &sess.id,
        Event {
            event_type: "subagent_state".into(),
            subagent_id: Some("sub_1".into()),
            text: Some("working".into()),
            run_id: Some("run_p1".into()),
            ts: Utc::now().to_rfc3339(),
            ..Default::default()
        },
        4096,
    );

    let c = reqwest::Client::new();

    // P1 #10: jobs_daemon (/runs, /trace, PATCH next_run_at & schedule_kind, "once" mapping)
    let jobs_st = Arc::new(jobs_daemon::JobsStore::new(store.clone(), dir.path().to_path_buf()));
    let (_, jbase) = spawn_router(jobs_daemon::router_with_state(jobs_st)).await;
    let jc: Value = c
        .post(format!("{jbase}/api/sessions/{}/jobs", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "title": "OneShot",
            "prompt": "ping",
            "schedule_kind": "once",
            "interval_seconds": 60
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jid = jc["job"]["id"].as_str().unwrap().to_string();
    assert_ne!(jc["job"]["schedule_kind"], "once");
    assert!(matches!(
        jc["job"]["schedule_kind"].as_str(),
        Some("interval" | "cron" | "rrule")
    ));

    let jp: Value = c
        .patch(format!("{jbase}/api/sessions/{}/jobs/{jid}", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "schedule_kind": "interval",
            "interval_seconds": 120,
            "next_run_at": "2030-01-01T00:00:00Z"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jp["job"]["next_run_at_iso"], "2030-01-01T00:00:00+00:00");
    assert!(jp["job"]["next_run_at"].as_f64().is_some());

    let jruns: Value = c
        .get(format!("{jbase}/api/sessions/{}/jobs/{jid}/runs", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(jruns.get("total").and_then(Value::as_u64).is_some());
    assert!(jruns.get("next_before").is_some());
    assert!(jruns.get("timeline_group_id").is_some());

    let jtrace: Value = c
        .get(format!("{jbase}/api/sessions/{}/runs/run_p1/trace", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(jtrace.get("next_after").is_some());

    // P1 #11: provider_shared (/subagents + provider_usage_changed WS event session_id)
    let (_, pbase) = spawn_router(provider_shared::router(store.clone())).await;
    let subs: Value = c
        .get(format!("{pbase}/api/sessions/{}/subagents", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(subs["subagents"].is_array());
    assert_eq!(subs["count"], 1);
    assert!(subs["latest_seq"].as_i64().unwrap() >= 1);
    assert!(subs["items"].is_array());

    let usage_ev = provider_shared::build_provider_usage_changed_event_for_session(
        Some(&sess.id),
        "claude",
        &json!({ "status": "available" }),
    );
    assert_eq!(usage_ev["session_id"], sess.id);

    // P1 #12: search_export (timeline-index landmarks timestamp/preview + /api/chats/search server_identity)
    let (_, sbase) = spawn_router(search_export::router(store.clone())).await;
    let tidx: Value = c
        .get(format!("{sbase}/api/sessions/{}/timeline-index", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let lm = &tidx["landmarks"][0];
    assert!(lm["timestamp"].as_str().is_some());
    assert!(lm["preview"].as_str().is_some());

    let srch: Value = c
        .get(format!("{sbase}/api/chats/search?q=needle"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(srch["server_identity"], store.server_identity());

    // P1 #13: server_lifecycle (public_update & blocker_snapshot v2 fields)
    let lc_mgr = server_lifecycle::ServerLifecycleManager::new(
        store.clone(),
        dir.path().to_path_buf(),
        Some("launchd".into()),
        None,
        None,
    );
    let snap = lc_mgr.blocker_snapshot();
    assert_eq!(snap["version"], 2);
    for k in [
        "active_count",
        "restart_blocking_queued_count",
        "provider_background_count",
        "tmux_server_in_service_cgroup",
        "tmux_server_cgroup_unknown",
        "server_maintenance_count",
        "mutation_count",
        "deleting_session_count",
        "codex_goals_reconfiguring",
        "has_forceable_blockers",
        "has_safety_blockers",
        "has_blockers",
        "force_restart_available",
    ] {
        assert!(snap.get(k).is_some(), "missing blocker_snapshot.{k}");
    }
    let (_, lc_base) = spawn_router(server_lifecycle::router_with_manager(lc_mgr)).await;
    let upd: Value = c
        .get(format!("{lc_base}/api/admin/update"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for k in [
        "track",
        "latest_version",
        "update_available",
        "when_idle",
        "cancelable",
        "blocker_counts",
    ] {
        assert!(upd.get(k).is_some(), "missing public_update.{k}");
    }
    assert!(upd["blocker_counts"]["active_runs"].is_u64());
    assert!(upd["blocker_counts"]["queued_turns"].is_u64());
    assert!(upd["blocker_counts"]["provider_background_tasks"].is_u64());
    assert!(upd["blocker_counts"]["in_flight_server_changes"].is_u64());

    // P1 #14: pins_api always serializes title as string ("" when None)
    let pins_st = Arc::new(pins_api::PinsStore::new(store.clone(), dir.path().to_path_buf()));
    let (_, pin_base) = spawn_router(pins_api::router_with_state(pins_st)).await;
    let put_pin: Value = c
        .put(format!("{pin_base}/api/sessions/{}/pins", sess.id))
        .header("X-AgentsDock-Token", tok)
        .header("If-Match", "\"0\"")
        .json(&json!({
            "pins": [{
                "id": format!("message:{}", ev1.id),
                "sessionId": sess.id,
                "kind": "message",
                "eventId": ev1.id,
                "createdAt": 1700000000000i64
            }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_pin["pins"][0]["title"], "");

    // P1 #15: interactive_shares returns url: null when base_url is omitted
    let is_svc = Arc::new(
        interactive_shares::InteractiveShareService::new(
            store.clone(),
            &dir.path().join("ishares"),
            None,
            1024,
        )
        .unwrap(),
    );
    let (_, is_base) = spawn_router(interactive_shares::router_with_state(is_svc)).await;
    let created_share = c
        .post(format!("{is_base}/api/admin/interactive-chat-shares"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "session_id": sess.id,
            "confirmed_interactive": true,
            "title": "No Base URL"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_share.status(), reqwest::StatusCode::CREATED);
    let share_json: Value = created_share.json().await.unwrap();
    assert!(share_json["url"].is_null());

    // P1 #16: queue_ops stop_session_fenced sets pause_reason = "stopped"
    let noop: queue_ops::TurnLauncher = Arc::new(|st, s, rid, _| {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        st.register_active_run(&s.id, &rid, tx);
    });
    let q_coord = Arc::new(
        queue_ops::QueueCoordinator::new(store.clone(), dir.path().to_path_buf())
            .with_launcher(noop),
    );
    let (_, q_base) = spawn_router(queue_ops::router_with_state(q_coord.clone())).await;
    let _ = c
        .post(format!("{q_base}/api/sessions/{}/turns", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "prompt": "turn 1" }))
        .send()
        .await
        .unwrap();
    let _ = c
        .post(format!("{q_base}/api/sessions/{}/turns", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "prompt": "turn 2 queued" }))
        .send()
        .await
        .unwrap();
    let _ = c
        .post(format!("{q_base}/api/sessions/{}/stop", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap();
    let q_list: Value = c
        .get(format!("{q_base}/api/sessions/{}/queue", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q_list["queued_turns"][0]["pause_reason"], "stopped");
}

#[tokio::test]
async fn wave2_1_live_health_reflects_team_hub_enable_rename_disable_and_fences() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-health-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_health.sqlite3").to_str().unwrap(),
            "InitialHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let (_, base) = spawn_router(http_compat::build_router(store.clone())).await;
    let c = reqwest::Client::new();

    // Before enable: /api/health reports Team Hub disabled and host control can_enable=true, can_disable=false.
    let h0: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h0["server_name"], "InitialHub");
    assert_eq!(h0["capabilities"]["team_hub_v1"]["available"], false);
    assert_eq!(h0["capabilities"]["team_hub_v1"]["designated_host"], false);
    assert!(h0["capabilities"]["team_hub_v1"]["hub_id"].is_null());
    assert_eq!(h0["capabilities"]["team_hub_host_control_v1"]["enabled"], false);
    assert_eq!(h0["capabilities"]["team_hub_host_control_v1"]["can_enable"], true);
    assert_eq!(h0["capabilities"]["team_hub_host_control_v1"]["can_disable"], false);
    let inst_id = h0["server_instance_id"].as_str().unwrap().to_string();

    // Fix #9: require_existing_host=true while disabled returns 409 WITHOUT enabling!
    let req_existing = c
        .post(format!("{base}/api/admin/team-hub/host/enable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "require_existing_host": true,
            "server_name": "ShouldNotApply",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": inst_id,
            "confirmed": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(req_existing.status(), reqwest::StatusCode::CONFLICT);

    // Fix #9: mismatched server_identity, server_instance_id, or confirmed=false -> 409.
    for bad_body in [
        json!({ "expected_server_identity": "srv_wrong", "expected_server_instance_id": inst_id, "confirmed": true }),
        json!({ "expected_server_identity": store.server_identity(), "expected_server_instance_id": "boot_wrong", "confirmed": true }),
        json!({ "expected_server_identity": store.server_identity(), "expected_server_instance_id": inst_id, "confirmed": false }),
    ] {
        let resp = c
            .post(format!("{base}/api/admin/team-hub/host/enable"))
            .header("X-AgentsDock-Token", tok)
            .json(&bad_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
    }

    // Confirm host is still disabled and server_name unchanged in /api/health.
    let h_still_off: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h_still_off["capabilities"]["team_hub_v1"]["available"], false);
    assert_eq!(h_still_off["server_name"], "InitialHub");

    // Fix #1: enable host with valid fence + new server_name -> /api/health updates live!
    let enabled: Value = c
        .post(format!("{base}/api/admin/team-hub/host/enable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "request_id": "req-w2-en-1",
            "transport": "loopback",
            "server_name": "LiveHostAlpha",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": inst_id,
            "confirmed": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enabled["operation"], "enable");
    let expected_hub_id = crate::team_hub_db::compute_hub_id(store.server_identity());

    let h1: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h1["server_name"], "LiveHostAlpha");
    assert_eq!(h1["capabilities"]["team_hub_v1"]["available"], true);
    assert_eq!(h1["capabilities"]["team_hub_v1"]["designated_host"], true);
    assert_eq!(h1["capabilities"]["team_hub_v1"]["base_path"], "/api/team-hub");
    assert_eq!(h1["capabilities"]["team_hub_v1"]["hub_id"], expected_hub_id);
    assert_eq!(h1["capabilities"]["team_hub_v1"]["host_server_identity"], store.server_identity());
    assert_eq!(
        h1["capabilities"]["team_hub_v1"]["routes"],
        json!([{ "transport": "loopback", "hub_url": null }])
    );
    assert_eq!(h1["capabilities"]["team_hub_host_control_v1"]["enabled"], true);
    assert_eq!(h1["capabilities"]["team_hub_host_control_v1"]["can_enable"], false);
    assert_eq!(h1["capabilities"]["team_hub_host_control_v1"]["can_disable"], true);

    // Fix #2: bootstrap-proof expiry must be <= 360s (Electron's 6-minute upper bound).
    let now_ts = chrono::Utc::now().timestamp();
    let bp: Value = c
        .post(format!("{base}/api/admin/team-hub/bootstrap-proof"))
        .bearer_auth(tok)
        .json(&json!({
            "request_id": "req-w2-bp-1",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": inst_id,
            "expected_hub_id": expected_hub_id,
            "expected_hub_url": "http://127.0.0.1:7850/api/team-hub",
            "recipient_email": "owner@example.com",
            "display_name": "Owner",
            "device_label": "Mac"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let exp_dt = chrono::DateTime::parse_from_rfc3339(bp["expires_at"].as_str().unwrap()).unwrap();
    let delta = exp_dt.timestamp() - now_ts;
    assert!(
        (240..=360).contains(&delta),
        "bootstrap proof TTL must be ~300s and <= 360s, got {delta}s"
    );

    // Rename existing host while enabled updates server_name in /api/health.
    let renamed: Value = c
        .post(format!("{base}/api/admin/team-hub/host/enable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "require_existing_host": true,
            "server_name": "RenamedHostBeta",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": inst_id,
            "confirmed": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(renamed["operation"], "rename");
    let h2: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h2["server_name"], "RenamedHostBeta");

    // Disable host -> /api/health reflects disabled state immediately.
    let dis = c
        .post(format!("{base}/api/admin/team-hub/host/disable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": inst_id,
            "confirmed": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dis.status(), reqwest::StatusCode::OK);
    let h3: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h3["capabilities"]["team_hub_v1"]["available"], false);
    assert_eq!(h3["capabilities"]["team_hub_v1"]["designated_host"], false);
    assert!(h3["capabilities"]["team_hub_v1"]["hub_id"].is_null());
    assert_eq!(h3["capabilities"]["team_hub_host_control_v1"]["enabled"], false);
    assert_eq!(h3["capabilities"]["team_hub_host_control_v1"]["can_enable"], true);
    assert_eq!(h3["capabilities"]["team_hub_host_control_v1"]["can_disable"], false);
}

#[tokio::test]
async fn wave2_2_team_hub_cross_team_403_role_auth_guest_invite_and_atomic_tx() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-authz-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_authz.sqlite3").to_str().unwrap(),
            "AuthzHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let mgr = team_hub_api::TeamHubManager::new(store.clone(), dir.path().to_path_buf());
    mgr.enable(Some("loopback".into()), None).unwrap();
    let db = mgr.team_hub_db().unwrap();

    // Create two isolated teams on the same Team Hub.
    let (_owner_a, tid_a, sid_a) = db
        .bootstrap_direct_owner("a@example.com", "Owner A", "Team A", "MacA", &crate::team_hub_db::sha256_hex(b"ra"))
        .unwrap();
    let (owner_b, _tid_b, sid_b) = db
        .bootstrap_direct_owner("b@example.com", "Owner B", "Team B", "MacB", &crate::team_hub_db::sha256_hex(b"rb"))
        .unwrap();
    let (jwt_a, _, _) = mgr.signer.mint(&_owner_a, &sid_a, 300);
    let (jwt_b, _, _) = mgr.signer.mint(&owner_b, &sid_b, 300);

    let (_, base) = spawn_router(team_hub_api::router_with_manager(mgr.clone())).await;
    let c = reqwest::Client::new();

    // Cross-team access by Owner B against Team A must return HTTP 403 everywhere!
    for url in [
        format!("{base}/api/team-hub/v1/teams/{tid_a}/network"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/network/messages"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/network/bulletin"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/network/skills"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/members"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/nodes"),
        format!("{base}/api/team-hub/v1/teams/{tid_a}/audit"),
    ] {
        let r = c.get(&url).bearer_auth(&jwt_b).send().await.unwrap();
        assert_eq!(r.status(), reqwest::StatusCode::FORBIDDEN, "expected 403 for cross-team GET {url}");
    }
    let r_post = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid_a}/network/messages"))
        .bearer_auth(&jwt_b)
        .json(&json!({ "body": "intrusion" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_post.status(), reqwest::StatusCode::FORBIDDEN);

    // Owner A invites a regular member -> member cannot call privileged admin/owner routes!
    let inv_mem: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid_a}/invitations"))
        .bearer_auth(&jwt_a)
        .json(&json!({ "invitee_email": "mem@example.com", "role": "member" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mem_auth: Value = c
        .post(format!("{base}/api/team-hub/v1/invitations/redeem"))
        .json(&json!({
            "token": inv_mem["token"],
            "email": "mem@example.com",
            "display_name": "Regular Member",
            "device_label": "Linux"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jwt_mem = mem_auth["access_token"].as_str().unwrap().to_string();
    let mem_pid = mem_auth["principal_id"].as_str().unwrap().to_string();

    // Member CAN read team network, CANNOT create invites / view audit / list nodes / update members.
    assert_eq!(
        c.get(format!("{base}/api/team-hub/v1/teams/{tid_a}/network"))
            .bearer_auth(&jwt_mem)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        c.post(format!("{base}/api/team-hub/v1/teams/{tid_a}/invitations"))
            .bearer_auth(&jwt_mem)
            .json(&json!({ "invitee_email": "x@example.com", "role": "member" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        c.get(format!("{base}/api/team-hub/v1/teams/{tid_a}/audit"))
            .bearer_auth(&jwt_mem)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        c.get(format!("{base}/api/team-hub/v1/teams/{tid_a}/nodes"))
            .bearer_auth(&jwt_mem)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert_eq!(
        c.patch(format!("{base}/api/team-hub/v1/teams/{tid_a}/members/{mem_pid}"))
            .bearer_auth(&jwt_mem)
            .json(&json!({ "role": "admin" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );

    // Owner A promotes member to admin; admin CANNOT invite an owner, CAN invite a guest!
    let promoted: Value = c
        .patch(format!("{base}/api/team-hub/v1/teams/{tid_a}/members/{mem_pid}"))
        .bearer_auth(&jwt_a)
        .json(&json!({ "role": "admin" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(promoted["member"]["role"], "admin");

    assert_eq!(
        c.post(format!("{base}/api/team-hub/v1/teams/{tid_a}/invitations"))
            .bearer_auth(&jwt_mem)
            .json(&json!({ "invitee_email": "badowner@example.com", "role": "owner" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );

    // Guest invitation + redeem succeeds (guest role allowed by CHECK constraint).
    let inv_guest: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid_a}/invitations"))
        .bearer_auth(&jwt_mem)
        .json(&json!({ "invitee_email": "guest@example.com", "role": "guest" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inv_guest["invitation"]["role"], "guest");
    let guest_redeem = c
        .post(format!("{base}/api/team-hub/v1/invitations/redeem"))
        .json(&json!({
            "token": inv_guest["token"],
            "email": "guest@example.com",
            "display_name": "Guest User",
            "device_label": "Browser"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(guest_redeem.status(), reqwest::StatusCode::OK);
    let guest_auth: Value = guest_redeem.json().await.unwrap();
    assert_eq!(guest_auth["teams"][0]["role"], "guest");

    // Atomic transaction rollback test on redeem_invitation: force a CHECK violation via invalid role
    // and prove neither redeemed_at nor principals was mutated!
    let bad_tok_hash = crate::team_hub_db::sha256_hex(b"bad-role-invite-token");
    let inv_bad_id = db
        .create_invitation(&tid_a, &_owner_a, "invalid_role_boom", Some("boom@example.com"), &bad_tok_hash, 3600)
        .unwrap();
    let principals_before: i64 = db
        .unified_db()
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM principals", [], |r| r.get(0)))
        .unwrap();
    let err = db.redeem_invitation(
        &bad_tok_hash,
        "Orphan Candidate",
        "boom@example.com",
        "Dev",
        &crate::team_hub_db::sha256_hex(b"r_boom"),
    );
    assert!(err.is_err(), "invalid role must fail CHECK constraint");
    let principals_after: i64 = db
        .unified_db()
        .read(|conn| conn.query_row("SELECT COUNT(*) FROM principals", [], |r| r.get(0)))
        .unwrap();
    let redeemed_at: Option<i64> = db
        .unified_db()
        .read(|conn| {
            conn.query_row(
                "SELECT redeemed_at FROM invitations WHERE id=?1",
                rusqlite::params![inv_bad_id],
                |r| r.get(0),
            )
        })
        .unwrap();
    assert_eq!(principals_before, principals_after, "failed redeem must not leave orphan principals");
    assert!(redeemed_at.is_none(), "failed redeem must not burn redeemed_at");

    // Pre-existing DB migration test: old memberships CHECK without 'guest' migrates cleanly on open.
    let legacy_path = dir.path().join("legacy_hub.sqlite3");
    {
        let conn = rusqlite::Connection::open(&legacy_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE principals (id TEXT PRIMARY KEY, kind TEXT NOT NULL, display_name TEXT NOT NULL, email TEXT, status TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL);
             CREATE TABLE teams (id TEXT PRIMARY KEY, name TEXT NOT NULL, owner_principal_id TEXT NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE memberships (id TEXT PRIMARY KEY, team_id TEXT NOT NULL, principal_id TEXT NOT NULL, role TEXT NOT NULL CHECK(role IN ('owner','admin','member','node')), status TEXT NOT NULL DEFAULT 'active', created_at INTEGER NOT NULL, UNIQUE(team_id, principal_id));",
        )
        .unwrap();
    }
    let migrated_db = crate::team_hub_db::TeamHubDb::open(&legacy_path).unwrap();
    let (own, ltid, _) = migrated_db
        .bootstrap_direct_owner("l@example.com", "Legacy", "LegacyTeam", "Mac", &crate::team_hub_db::sha256_hex(b"lr1"))
        .unwrap();
    let ghash = crate::team_hub_db::sha256_hex(b"legacy-guest-tok");
    migrated_db
        .create_invitation(&ltid, &own, "guest", Some("lg@example.com"), &ghash, 3600)
        .unwrap();
    assert!(
        migrated_db
            .redeem_invitation(&ghash, "Legacy Guest", "lg@example.com", "Web", &crate::team_hub_db::sha256_hex(b"lr2"))
            .is_ok(),
        "migrated memberships table must allow guest role"
    );
}

#[tokio::test]
async fn wave2_3_team_hub_strict_records_and_all_new_routes() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-strict-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_strict.sqlite3").to_str().unwrap(),
            "StrictHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let mgr = team_hub_api::TeamHubManager::new(store.clone(), dir.path().to_path_buf());
    mgr.enable(Some("loopback".into()), None).unwrap();
    let db = mgr.team_hub_db().unwrap();
    let (owner_id, tid, sid) = db
        .bootstrap_direct_owner("strict@example.com", "Strict Owner", "Strict Team", "Mac", &crate::team_hub_db::sha256_hex(b"sr1"))
        .unwrap();
    let (jwt, _, _) = mgr.signer.mint(&owner_id, &sid, 300);
    let (_, base) = spawn_router(team_hub_api::router_with_manager(mgr)).await;
    let c = reqwest::Client::new();

    // 1. Attachment declaration: EXACT 2 keys ["attachment", "chunk_bytes"]
    let att_decl: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/attachments"))
        .bearer_auth(&jwt)
        .json(&json!({
            "file_name": "strict.txt",
            "media_type": "text/plain",
            "byte_size": 5,
            "sha256": crate::team_hub_db::sha256_hex(b"hello")
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&att_decl), vec!["attachment", "chunk_bytes"]);
    assert_eq!(att_decl["chunk_bytes"], 1_048_576);

    // 2. Post a message to a server recipient, then test GET list (feed & inbox), GET single, receipts, POST+GET revisions
    let posted: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages"))
        .bearer_auth(&jwt)
        .json(&json!({
            "title": "Deploy v1",
            "body": "Initial deployment notes",
            "recipients": [{ "kind": "server", "id": "srv_target_1" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mid = posted["message"]["id"].as_str().unwrap().to_string();

    // GET /network/messages?box=feed -> exact TeamMessagePage with preview & no delivery
    let feed_page: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages?box=feed"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sorted_keys(&feed_page),
        vec!["address", "box", "has_more", "messages", "next_after_sequence"]
    );
    assert_eq!(feed_page["box"], "feed");
    assert!(feed_page["address"].is_null());
    assert_eq!(feed_page["messages"][0]["preview"], "Initial deployment notes");
    assert!(feed_page["messages"][0].get("body").is_none());
    assert!(feed_page["messages"][0].get("delivery").is_none());

    // GET /network/messages?box=inbox&address_kind=server&address_id=srv_target_1 -> exact inbox shape with delivery
    let inbox_page: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages?box=inbox&address_kind=server&address_id=srv_target_1"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(inbox_page["box"], "inbox");
    assert_eq!(inbox_page["address"], json!({ "kind": "server", "id": "srv_target_1" }));
    assert_eq!(inbox_page["messages"].as_array().unwrap().len(), 1);
    assert_eq!(inbox_page["messages"][0]["delivery"]["kind"], "server");
    assert_eq!(inbox_page["messages"][0]["delivery"]["id"], "srv_target_1");

    // GET /network/messages/:mid -> exact {"message": ...}
    let single: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid}"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&single), vec!["message"]);
    assert_eq!(single["message"]["id"], mid);
    assert_eq!(single["message"]["body"], "Initial deployment notes");

    // POST /network/messages/:mid/receipts -> exact {"message_id", "recipients"}
    let rcpt: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid}/receipts"))
        .bearer_auth(&jwt)
        .json(&json!({ "state": "read", "idempotency_key": "idem-rcpt-1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&rcpt), vec!["message_id", "recipients"]);
    assert_eq!(rcpt["message_id"], mid);
    assert_eq!(rcpt["recipients"][0]["state"], "read");
    assert!(rcpt["recipients"][0]["read_at"].is_string());

    // POST /network/messages/:mid/revisions -> exact {"message": ...} (NOT {"version": N})
    let revised: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid}/revisions"))
        .bearer_auth(&jwt)
        .json(&json!({ "body": "Revised deployment notes v2", "body_format": "markdown" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&revised), vec!["message"]);
    assert_eq!(revised["message"]["body"], "Revised deployment notes v2");

    // GET /network/messages/:mid/revisions -> exact {"message_id", "versions"}
    let hist: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid}/revisions"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&hist), vec!["message_id", "versions"]);
    assert_eq!(hist["versions"][0]["version"], 1);
    assert_eq!(hist["versions"][0]["preview"], "Revised deployment notes v2");
    assert!(hist["versions"][0].get("body").is_none());

    let hist_v1: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages/{mid}/revisions?version=1"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hist_v1["versions"][0]["body"], "Revised deployment notes v2");
    assert!(hist_v1["versions"][0].get("preview").is_none());

    // 3. Skills: GET list formatted via format_team_skill, GET :sid, GET :sid/versions, GET :sid/versions/:ver, strict pin/archive
    let sk1: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills"))
        .bearer_auth(&jwt)
        .json(&json!({ "slug": "rollout-check", "title": "Rollout Check", "body": "step 1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let skill_id = sk1["id"].as_str().unwrap().to_string();
    let _sk2: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills"))
        .bearer_auth(&jwt)
        .json(&json!({ "slug": "rollout-check", "title": "Rollout Check v2", "body": "step 1 and step 2" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let sk_list: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&sk_list), vec!["skills"]);
    let sk_item = &sk_list["skills"][0];
    assert_eq!(sk_item["version"], 2);
    assert_eq!(sk_item["versions_count"], 2);
    assert!(is_iso_rfc3339(sk_item["created_at"].as_str().unwrap()));
    assert!(is_iso_rfc3339(sk_item["updated_at"].as_str().unwrap()));
    assert!(sk_item["current"].is_object());
    assert!(sk_item["permissions"].is_object());

    let sk_detail: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{skill_id}"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&sk_detail), vec!["skill"]);
    assert_eq!(sk_detail["skill"]["body"], "step 1 and step 2");
    assert_eq!(sk_detail["skill"]["body_format"], "markdown");
    assert_eq!(sk_detail["skill"]["body_bytes"], "step 1 and step 2".len());

    let sk_vers: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{skill_id}/versions"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&sk_vers), vec!["skill_id", "versions"]);
    assert_eq!(sk_vers["versions"].as_array().unwrap().len(), 2);

    let sk_v1: Value = c
        .get(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{skill_id}/versions/1"))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&sk_v1), vec!["skill_id", "version"]);
    assert_eq!(sk_v1["version"]["version"], 1);
    assert_eq!(sk_v1["version"]["body"], "step 1");
    assert_eq!(sk_v1["version"]["body_format"], "markdown");

    let pin_resp: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{skill_id}/pin"))
        .bearer_auth(&jwt)
        .json(&json!({ "pinned": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&pin_resp), vec!["skill"]);
    assert_eq!(pin_resp["skill"]["pinned"], true);

    let arch_resp: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/skills/{skill_id}/archive"))
        .bearer_auth(&jwt)
        .json(&json!({ "archived": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sorted_keys(&arch_resp), vec!["skill"]);
    assert_eq!(arch_resp["skill"]["archived"], true);
}

#[tokio::test]
async fn wave2_4_team_hub_publishes_live_hints_with_unified_hub_id() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-hints-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_hints.sqlite3").to_str().unwrap(),
            "HintsHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let (addr, base) = spawn_router(http_compat::build_router(store.clone())).await;
    let c = reqwest::Client::new();

    // Enable host and bootstrap a real team through the HTTP API.
    let en: Value = c
        .post(format!("{base}/api/admin/team-hub/host/enable"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "transport": "loopback" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hub_id = en["hub_id"].as_str().unwrap().to_string();
    assert_eq!(hub_id, crate::team_hub_db::compute_hub_id(store.server_identity()));

    let bp: Value = c
        .post(format!("{base}/api/admin/team-hub/bootstrap-proof"))
        .bearer_auth(tok)
        .json(&json!({
            "request_id": "req-hints-bp-1",
            "expected_server_identity": store.server_identity(),
            "expected_server_instance_id": en["server_instance_id"],
            "expected_hub_id": hub_id,
            "expected_hub_url": en["hub_url"],
            "recipient_email": "h@example.com",
            "display_name": "Hints Owner",
            "device_label": "Mac"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let auth: Value = c
        .post(format!("{base}/api/team-hub/v1/bootstrap/redeem"))
        .json(&json!({
            "bootstrap_proof": bp["bootstrap_proof"],
            "team_name": "Live Hints Team"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jwt = auth["access_token"].as_str().unwrap().to_string();
    let tid = auth["team_id"].as_str().unwrap().to_string();

    // /api/health reports identical hub_id and real active team_id across team_hub_v1 and team_mail_hints_v1/v2.
    let h: Value = c
        .get(format!("{base}/api/health"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["capabilities"]["team_hub_v1"]["hub_id"], hub_id);
    assert_eq!(h["capabilities"]["team_mail_hints_v1"]["mailbox"]["hub_id"], hub_id);
    assert_eq!(h["capabilities"]["team_mail_hints_v2"]["mailbox"]["hub_id"], hub_id);
    assert_eq!(h["capabilities"]["team_mail_hints_v2"]["mailbox"]["team_id"], tid);

    // Subscribe to WS /api/team-mail-hints/events (v2) on real team_id.
    let (mut ws, _) = ws_connect(
        addr,
        "/api/team-mail-hints/events",
        &format!(
            "X-AgentsDock-Token: {tok}\r\nSec-WebSocket-Protocol: {}\r\n",
            team_mail_hints::MAIL_HINTS_PROTOCOL_V2
        ),
    )
    .await;
    ws_send_masked_text(
        &mut ws,
        &json!({ "version": 2, "team_id": tid, "previous_cursor": null }).to_string(),
    )
    .await;
    let (_, snap_raw) = ws_read(&mut ws).await;
    let snap: Value = serde_json::from_slice(&snap_raw).unwrap();
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["hub_id"], hub_id);
    assert_eq!(snap["cursor"]["mail"]["team_id"], tid);

    // Posting Team Mail pushes a live mail arrival hint over WS!
    let msg: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/messages"))
        .bearer_auth(&jwt)
        .json(&json!({ "body": "live hint mail" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mid = msg["message"]["id"].as_str().unwrap().to_string();
    let (_, mail_hint_raw) = ws_read(&mut ws).await;
    let mail_hint: Value = serde_json::from_slice(&mail_hint_raw).unwrap();
    assert_eq!(mail_hint["type"], "hint");
    assert_eq!(mail_hint["hub_id"], hub_id);
    assert_eq!(mail_hint["cursor"]["mail"]["through_sequence"], 1);
    assert_eq!(mail_hint["cursor"]["mail"]["arrival_id"], mid);

    // Posting a Team Bulletin pushes a live bulletin hint over WS!
    let blt: Value = c
        .post(format!("{base}/api/team-hub/v1/teams/{tid}/network/bulletin"))
        .bearer_auth(&jwt)
        .json(&json!({ "body": "live bulletin announcement" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let post_id = blt["post"]["id"].as_str().unwrap().to_string();
    let (_, blt_hint_raw) = ws_read(&mut ws).await;
    let blt_hint: Value = serde_json::from_slice(&blt_hint_raw).unwrap();
    assert_eq!(blt_hint["type"], "hint");
    assert_eq!(blt_hint["cursor"]["bulletin"]["through_sequence"], 1);
    assert_eq!(blt_hint["cursor"]["bulletin"]["message_id"], post_id);
}

#[tokio::test]
async fn wave2_5_group_chats_utf8_truncation_dedup_join_and_removed_active_members() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-groups-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_groups.sqlite3").to_str().unwrap(),
            "GroupsHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let s1 = store
        .create_session(Some("g_sess_1".into()), "Alpha".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let s2 = store
        .create_session(Some("g_sess_2".into()), "Beta".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let mgr = group_chats_api::GroupChatManager::open(store.clone(), dir.path().to_path_buf()).unwrap();
    let (_, base) = spawn_router(group_chats_api::router_with_manager(mgr.clone())).await;
    let c = reqwest::Client::new();

    let created: Value = c
        .post(format!("{base}/api/group-chats"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "title": "Init", "members": [{ "session_id": s1.id }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let gid = created["group"]["id"].as_str().unwrap().to_string();

    // Multi-byte Chinese title (>160 UTF-8 bytes) and folder (>240 UTF-8 bytes) must NOT panic!
    let long_cn_title = "中".repeat(70); // 210 bytes
    let long_cn_folder = "文".repeat(90); // 270 bytes
    let patched: Value = c
        .patch(format!("{base}/api/group-chats/{gid}"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "title": long_cn_title, "folder": long_cn_folder }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let t_out = patched["group"]["title"].as_str().unwrap();
    let f_out = patched["group"]["folder"].as_str().unwrap();
    assert!(t_out.len() <= 160 && !t_out.is_empty());
    assert!(f_out.len() <= 240 && !f_out.is_empty());

    // Add new member s2 -> increments latest_seq, emits group_event broadcast, returns 1 added & 1 event.
    let mut rx = mgr.subscribe(&gid);
    let add1: Value = c
        .post(format!("{base}/api/group-chats/{gid}/members"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "members": [{ "session_id": s2.id }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(add1["added"].as_array().unwrap().len(), 1);
    assert_eq!(add1["events"].as_array().unwrap().len(), 1);
    let seq_after_add1 = add1["group"]["latest_seq"].as_i64().unwrap();
    let bcast = rx.try_recv().unwrap();
    assert_eq!(bcast["type"], "group_event");
    assert_eq!(bcast["event"]["type"], "group_member_joined");
    let _ = rx.try_recv(); // drain group_state

    // Re-adding already-active s2 must NOT bump latest_seq, create duplicate join event, or broadcast!
    let add_dup: Value = c
        .post(format!("{base}/api/group-chats/{gid}/members"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "members": [{ "session_id": s2.id }] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(add_dup["added"].as_array().unwrap().is_empty());
    assert!(add_dup["events"].as_array().unwrap().is_empty());
    assert_eq!(add_dup["group"]["latest_seq"].as_i64().unwrap(), seq_after_add1);
    assert!(rx.try_recv().is_err(), "duplicate member add must not broadcast events");

    // Send a message so both s1 and s2 have pending dispatches in active_members.
    let sent: Value = c
        .post(format!("{base}/api/group-chats/{gid}/messages"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "text": "hello active members" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2_mid = sent["group"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["session_id"] == s2.id)
        .unwrap()["membership_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        sent["group"]["active_members"].get(&s2_mid).is_some(),
        "s2 should be in active_members while dispatch is pending"
    );

    // Removing s2 cancels its dispatch and excludes it from projected active_members immediately!
    let rem: Value = c
        .post(format!("{base}/api/group-chats/{gid}/members/remove"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "session_id": s2.id }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        rem["group"]["active_members"].get(&s2_mid).is_none(),
        "removed member must be excluded from active_members"
    );
}

#[tokio::test]
async fn wave2_6_jobs_daemon_null_clearing_and_schedule_kind_inference() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-jobs-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_jobs.sqlite3").to_str().unwrap(),
            "JobsHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "JobSess".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let jstore = Arc::new(jobs_daemon::JobsStore::new(store.clone(), dir.path().to_path_buf()));
    let (_, base) = spawn_router(jobs_daemon::router_with_state(jstore)).await;
    let c = reqwest::Client::new();

    // Create a cron job.
    let created: Value = c
        .post(format!("{base}/api/sessions/{}/jobs", sess.id))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({
            "title": "Cron Job",
            "prompt": "run checks",
            "cron_expression": "*/5 * * * *"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jid = created["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["job"]["schedule_kind"], "cron");
    assert_eq!(created["job"]["cron_expression"], "*/5 * * * *");

    // PATCH omitting cron_expression preserves it.
    let p1: Value = c
        .patch(format!("{base}/api/jobs/{jid}"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "title": "Cron Job Renamed" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p1["job"]["cron_expression"], "*/5 * * * *");
    assert_eq!(p1["job"]["schedule_kind"], "cron");

    // PATCH with explicit cron_expression: null + interval_seconds: 300 clears cron and updates schedule_kind!
    let p2: Value = c
        .patch(format!("{base}/api/jobs/{jid}"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "cron_expression": null, "interval_seconds": 300 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(p2["job"]["cron_expression"].is_null());
    assert_eq!(p2["job"]["interval_seconds"], 300);
    assert_eq!(p2["job"]["schedule_kind"], "interval");

    // PATCH setting new cron_expression updates schedule_kind back to "cron" (not stuck on "interval")!
    let p3: Value = c
        .patch(format!("{base}/api/jobs/{jid}"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "cron_expression": "0 9 * * *", "interval_seconds": null }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(p3["job"]["cron_expression"], "0 9 * * *");
    assert!(p3["job"]["interval_seconds"].is_null());
    assert_eq!(p3["job"]["schedule_kind"], "cron");

    // PATCH clearing cron and setting rrule switches schedule_kind to "rrule"!
    let p4: Value = c
        .patch(format!("{base}/api/jobs/{jid}"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "cron_expression": null, "rrule": "FREQ=DAILY;BYHOUR=9;BYMINUTE=0" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(p4["job"]["cron_expression"].is_null());
    assert_eq!(p4["job"]["schedule_kind"], "rrule");
}

#[tokio::test]
async fn wave2_7_side_chat_sync_request_tracked_and_aborted_on_delete() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-side-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_side.sqlite3").to_str().unwrap(),
            "SideHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "SideSess".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let svc = Arc::new(
        side_chat::SideChatService::new(store.clone(), &dir.path().join("w2_side_chat.sqlite3")).unwrap(),
    );
    let started = Arc::new(tokio::sync::Notify::new());
    let aborted = Arc::new(AtomicBool::new(false));
    let started_c = started.clone();
    let aborted_c = aborted.clone();
    svc.set_executor(Arc::new(move |_req| {
        let s = started_c.clone();
        let a = aborted_c.clone();
        Box::pin(async move {
            struct AbortFlag(Arc<AtomicBool>);
            impl Drop for AbortFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _flag = AbortFlag(a);
            s.notify_one();
            std::future::pending::<()>().await;
            unreachable!()
        })
    }));
    let (_, base) = spawn_router(side_chat::router_with_state(svc)).await;
    let c = reqwest::Client::new();

    let post_url = format!("{base}/api/sessions/{}/side-questions", sess.id);
    let c_post = c.clone();
    let post_task = tokio::spawn(async move {
        c_post
            .post(post_url)
            .header("X-AgentsDock-Token", tok)
            .json(&json!({ "request_id": "sync_cancel_req_1", "question": "Long running question?" }))
            .send()
            .await
            .unwrap()
            .status()
    });

    // Wait until executor is actively running.
    started.notified().await;
    let snap_running: Value = c
        .get(format!("{base}/api/sessions/{}/side-chat", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snap_running["running"], true);
    assert_eq!(snap_running["exchanges"][0]["request_id"], "sync_cancel_req_1");
    assert_eq!(snap_running["exchanges"][0]["status"], "running");

    // DELETE /api/sessions/:id/side-questions/:request_id must actually abort the running task!
    let cancel_resp = c
        .delete(format!("{base}/api/sessions/{}/side-questions/sync_cancel_req_1", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), reqwest::StatusCode::OK);

    let post_status = tokio::time::timeout(std::time::Duration::from_secs(3), post_task)
        .await
        .expect("in-flight sync side-question did not terminate after DELETE cancel")
        .unwrap();
    assert_eq!(post_status, reqwest::StatusCode::CONFLICT);
    assert!(aborted.load(Ordering::SeqCst), "executor future was not aborted");

    let snap_after: Value = c
        .get(format!("{base}/api/sessions/{}/side-chat", sess.id))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snap_after["running"], false);
    assert_eq!(snap_after["exchanges"][0]["status"], "cancelled");
}

#[tokio::test]
async fn wave2_8_secure_peer_active_connection_id_string_revision_and_peer_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let tok = "wave2-peer-token-0123456789abcdef";
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("w2_peer.sqlite3").to_str().unwrap(),
            "PeerHub".into(),
            tok.into(),
        )
        .unwrap(),
    );
    let mgr = crate::secure_peer_api::SecurePeerManager::new(store.clone(), dir.path().to_path_buf());
    let (_, base) = spawn_router(crate::secure_peer_api::router_with_manager(mgr)).await;
    let c = reqwest::Client::new();
    let prefix = crate::secure_peer_api::SECURE_PEERS_PREFIX;

    // Initially active_connection_id is null.
    let st0: Value = c
        .get(format!("{base}{prefix}/status"))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(st0.get("active_connection_id").is_some_and(Value::is_null));
    let inst_id = st0["server_instance_id"].as_str().unwrap().to_string();

    // Create, approve, activate pairing.
    let p: Value = c
        .post(format!("{base}{prefix}/pairings"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "host": "10.0.0.9", "port": 8445, "display_name": "PeerZ" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pid = p["pairing"]["pairing_id"].as_str().unwrap().to_string();
    let appr: Value = c
        .post(format!("{base}{prefix}/pairings/{pid}/approve"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "team_id": "team_z" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conn_id = appr["connections"][0]["connection_id"].as_str().unwrap().to_string();
    let peer_id = appr["connections"][0]["peer_id"].as_str().unwrap().to_string();

    let act: Value = c
        .post(format!("{base}{prefix}/pairings/{pid}/activate"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "expected_connection_id": conn_id }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(act["active_connection_id"], conn_id);

    // GET /peers returns status="approved" and connection_id=conn_id on PeerRecord.
    let peers_res: Value = c
        .get(format!(
            "{base}{prefix}/peers?expected_server_identity={}&expected_server_instance_id={}&team_id=team_z",
            store.server_identity(),
            inst_id
        ))
        .header("X-AgentsDock-Token", tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(peers_res["peers"][0]["status"], "approved");
    assert_eq!(peers_res["peers"][0]["connection_id"], conn_id);

    // Publish a route and revoke it passing STRING expected_revision ("1")!
    let rt: Value = c
        .post(format!("{base}{prefix}/routes"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "connection_id": conn_id, "chat_id": "c_z", "alias": "zops", "display_title": "Z Ops" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rid = rt["route"]["route_id"].as_str().unwrap().to_string();
    // Mismatched string revision -> 409
    assert_eq!(
        c.post(format!("{base}{prefix}/routes/{rid}/revoke"))
            .header("X-AgentsDock-Token", tok)
            .json(&json!({ "expected_revision": "99" }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::CONFLICT
    );
    // Matching string revision -> 200
    let rev_ok: Value = c
        .post(format!("{base}{prefix}/routes/{rid}/revoke"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({ "expected_revision": "1" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rev_ok["route"]["revoked"], true);

    // Revoke peer -> returns {"peer": ..., "status": ...} with peer.status="revoked" and active_connection_id=null.
    let revoked_peer: Value = c
        .post(format!("{base}{prefix}/peers/{peer_id}/revoke"))
        .header("X-AgentsDock-Token", tok)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(revoked_peer["peer"]["peer_id"], peer_id);
    assert_eq!(revoked_peer["peer"]["status"], "revoked");
    assert_eq!(revoked_peer["peer"]["revoked"], true);
    assert_eq!(revoked_peer["peer"]["connection_id"], conn_id);
    assert!(revoked_peer["status"]["active_connection_id"].is_null());
}

#[tokio::test]
async fn embedded_canvas_runtime_serves_assets_without_runtime_dir() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("canvas_embedded.sqlite3");
    let store = Arc::new(
        ServerStore::open(db.to_str().unwrap(), "hub".into(), "tok-canvas".into()).unwrap(),
    );
    let sess = store
        .create_session(None, "Canvas".into(), Backend::Codex, None, None, None, None)
        .unwrap();

    // 1. runtime_dir = None uses embedded assets, real sha256 runtime_version, and available = true.
    let cap_none = crate::canvas_api::capability(None);
    assert!(cap_none.available);
    let ver_none = cap_none.runtime_version.as_deref().unwrap_or("");
    assert!(is_64_lower_hex(ver_none), "expected 64-hex sha256, got: {ver_none}");
    assert_eq!(crate::canvas_api::runtime_version(None).as_deref(), Some(ver_none));

    // 2. Empty on-disk runtime_dir missing files also falls back cleanly to embedded assets.
    let empty_rt = dir.path().join("empty_runtime");
    std::fs::create_dir_all(&empty_rt).unwrap();
    let cap_empty = crate::canvas_api::capability(Some(&empty_rt));
    assert!(cap_empty.available);
    assert_eq!(cap_empty.runtime_version.as_deref(), Some(ver_none));

    // 3. Session AUTHORING.md & sdk.d.ts seeding uses full embedded assets.
    let seeded_dir = crate::canvas_api::provision_session_canvas_dir_with_runtime(
        dir.path(),
        &sess.id,
        None,
    )
    .unwrap();
    let authoring = std::fs::read_to_string(seeded_dir.join("AUTHORING.md")).unwrap();
    let sdk_dts = std::fs::read_to_string(seeded_dir.join("sdk.d.ts")).unwrap();
    assert!(authoring.len() > 500 && authoring.contains("@zed/canvas"), "expected full embedded AUTHORING.md");
    assert!(sdk_dts.len() > 500 && sdk_dts.contains("useCanvasState") && sdk_dts.contains("CanvasTheme"), "expected full embedded sdk.d.ts");

    // 4. HTTP /api/canvas-runtime/:asset returns 200 OK even with runtime_dir: None.
    let svc = Arc::new(crate::canvas_api::CanvasService::new(
        store.clone(),
        dir.path().to_path_buf(),
        None,
    ));
    let (_, base) = spawn_router(crate::canvas_api::router_with_state(svc)).await;
    let client = reqwest::Client::new();

    for (asset, expected_ct) in [
        ("vendor.js", "application/javascript"),
        ("shell.html", "text/html; charset=utf-8"),
        ("vendor.js.LEGAL.txt", "text/plain; charset=utf-8"),
    ] {
        let resp = client
            .get(format!("{base}/api/canvas-runtime/{asset}"))
            .header("X-AgentsDock-Token", "tok-canvas")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "asset={asset}");
        assert_eq!(
            resp.headers().get("content-type").unwrap().to_str().unwrap(),
            expected_ct
        );
        let body = resp.bytes().await.unwrap();
        assert!(!body.is_empty(), "asset={asset} should be non-empty");
    }
}

#[tokio::test]
async fn ephemeral_reasoning_stream_and_provider_runtime_never_persist_to_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ephemeral.sqlite3");
    let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "hub".into(), "".into()).unwrap());
    let sess = store
        .create_session(None, "Reasoning".into(), Backend::Codex, None, None, None, None)
        .unwrap();

    let mut sess_rx = store.subscribe_session(&sess.id);
    let mut wire_rx = store.subscribe_wire_events();

    // 1. reasoning_delta accumulates into ephemeral reasoning_summary_stream snapshots (not SQLite).
    assert!(store
        .emit_runner_event(
            &sess.id,
            Event {
                event_type: "reasoning_delta".into(),
                run_id: Some("run_r1".into()),
                item_id: Some("rs_1".into()),
                backend: Some(Backend::Codex),
                text: Some("Checking ".into()),
                reasoning_after_seq: Some(0),
                ..Default::default()
            },
            4096,
        )
        .unwrap()
        .is_none());
    let snap1 = sess_rx.recv().await.unwrap();
    assert_eq!(snap1.event_type, "reasoning_summary_stream");
    assert_eq!(snap1.seq, 0);
    assert_eq!(snap1.extra["items"][0]["text"], "Checking ");
    assert_eq!(snap1.extra["items"][0]["backend"], "codex");
    assert_eq!(snap1.extra["items"][0]["phase"], "summary");
    assert!(is_iso_rfc3339(snap1.extra["items"][0]["ts"].as_str().unwrap()));
    let rev1 = snap1.extra["revision"].as_u64().unwrap();
    let wire1 = wire_rx.recv().await.unwrap();
    assert_eq!(wire1.event_type, "reasoning_summary_stream");
    assert_eq!(wire1.seq, 0);

    assert!(store
        .emit_runner_event(
            &sess.id,
            Event {
                event_type: "reasoning_delta".into(),
                run_id: Some("run_r1".into()),
                item_id: Some("rs_1".into()),
                backend: Some(Backend::Codex),
                text: Some("files...".into()),
                reasoning_after_seq: Some(0),
                ..Default::default()
            },
            4096,
        )
        .unwrap()
        .is_none());
    let snap2 = sess_rx.recv().await.unwrap();
    assert_eq!(snap2.event_type, "reasoning_summary_stream");
    assert_eq!(snap2.extra["items"][0]["text"], "Checking files...");
    assert!(snap2.extra["revision"].as_u64().unwrap() > rev1);
    let _ = wire_rx.recv().await.unwrap();

    // 2. ephemeral: true (e.g. Codex provider_runtime_changed) broadcasts over WS, never persists.
    let mut rt_ev = Event {
        event_type: "provider_runtime_changed".into(),
        run_id: Some("run_r1".into()),
        backend: Some(Backend::Codex),
        ..Default::default()
    };
    rt_ev.extra.insert("ephemeral".into(), json!(true));
    rt_ev.extra.insert("runtime".into(), json!("context_usage"));
    rt_ev.extra.insert("context_used_tokens".into(), json!(1234));
    assert!(store.emit_runner_event(&sess.id, rt_ev.clone(), 4096).unwrap().is_none());
    let ws_rt = sess_rx.recv().await.unwrap();
    assert_eq!(ws_rt.event_type, "provider_runtime_changed");
    assert_eq!(ws_rt.seq, 0);
    assert_eq!(ws_rt.extra["context_used_tokens"], 1234);
    let _ = wire_rx.recv().await.unwrap();

    // Even direct store.append_event (e.g. Codex providers.rs loop) must never persist ephemeral rows.
    let _ = store.append_event(&sess.id, rt_ev, 4096).unwrap();
    let _ = sess_rx.recv().await.unwrap();
    let _ = wire_rx.recv().await.unwrap();

    // 3. reasoning_summary persists to SQLite and clears the active stream item.
    let written = store
        .emit_runner_event(
            &sess.id,
            Event {
                event_type: "reasoning_summary".into(),
                run_id: Some("run_r1".into()),
                item_id: Some("rs_1".into()),
                backend: Some(Backend::Codex),
                phase: Some("summary".into()),
                text: Some("Checking files...".into()),
                reasoning_after_seq: Some(0),
                ..Default::default()
            },
            4096,
        )
        .unwrap()
        .expect("reasoning_summary must persist");
    assert_eq!(written.seq, 1);
    let ws_sum = sess_rx.recv().await.unwrap();
    assert_eq!(ws_sum.event_type, "reasoning_summary");
    let ws_cleared = sess_rx.recv().await.unwrap();
    assert_eq!(ws_cleared.event_type, "reasoning_summary_stream");
    assert_eq!(ws_cleared.extra["items"].as_array().unwrap().len(), 0);
    let _ = wire_rx.recv().await.unwrap();
    let _ = wire_rx.recv().await.unwrap();

    // 4. reasoning_done never persists and broadcasts updated empty snapshot.
    assert!(store
        .emit_runner_event(
            &sess.id,
            Event {
                event_type: "reasoning_done".into(),
                run_id: Some("run_r1".into()),
                item_id: Some("rs_1".into()),
                backend: Some(Backend::Codex),
                ..Default::default()
            },
            4096,
        )
        .unwrap()
        .is_none());
    let ws_done = sess_rx.recv().await.unwrap();
    assert_eq!(ws_done.event_type, "reasoning_summary_stream");
    assert_eq!(ws_done.extra["items"].as_array().unwrap().len(), 0);

    // SQLite must contain ONLY the durable reasoning_summary event.
    let persisted = store.load_events_page(&sess.id, 0, None, 100).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].event_type, "reasoning_summary");
    assert_eq!(persisted[0].text.as_deref(), Some("Checking files..."));
}

#[tokio::test]
async fn sanitize_session_events_for_read_and_get_session_coalesce_legacy_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sanitize_read.sqlite3");
    let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "hub".into(), "tok-s".into()).unwrap());
    let sess = store
        .create_session(None, "Legacy Codex".into(), Backend::Codex, None, None, None, None)
        .unwrap();

    // Seed legacy persisted events directly into SQLite (bypassing the new ephemeral guard).
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "turn_started".into(),
                run_id: Some("r1".into()),
                prompt: Some("hi".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    // Covered reasoning_delta + reasoning_summary + reasoning_done -> keep only reasoning_summary
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("rs_covered".into()),
                text: Some("step 1 ".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_summary".into(),
                run_id: Some("r1".into()),
                item_id: Some("rs_covered".into()),
                phase: Some("summary".into()),
                text: Some("step 1 complete".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_done".into(),
                run_id: Some("r1".into()),
                item_id: Some("rs_covered".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    // Orphan reasoning_delta pair -> coalesce into one reasoning_summary (phase: "summary")
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("rs_orphan".into()),
                text: Some("orphan ".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_delta".into(),
                run_id: Some("r1".into()),
                item_id: Some("rs_orphan".into()),
                text: Some("thought".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    // Fragmented Codex assistant_text delta: true chunks including whitespace chunk
    let mut last_chunk_seq = 0i64;
    for chunk in ["恢", "复", " ", "后的"] {
        let written = store
            .append_event_raw_for_test(
                &sess.id,
                Event {
                    event_type: "assistant_text".into(),
                    run_id: Some("r1".into()),
                    item_id: Some("msg_1".into()),
                    delta: Some(true),
                    text: Some(chunk.into()),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
        last_chunk_seq = written.seq;
    }
    // Tool boundary + second block with same fallback item_id must NOT merge across tool boundary
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "tool_started".into(),
                run_id: Some("r1".into()),
                tool_name: Some("bash".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "assistant_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("msg_1".into()),
                delta: Some(true),
                text: Some("after tool".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    // reasoning_text counted as thought in timeline-index
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_text".into(),
                run_id: Some("r1".into()),
                item_id: Some("rt_1".into()),
                phase: Some("reasoning".into()),
                text: Some("deep trace".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();

    let (_, base) = spawn_router(http_compat::build_router(store.clone())).await;
    let client = reqwest::Client::new();

    for query in ["limit=200", "after=0&limit=200", "after=1&limit=200"] {
        let resp: Value = client
            .get(format!("{base}/api/sessions/{}?{query}", sess.id))
            .header("X-AgentsDock-Token", "tok-s")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let evs = resp["events"].as_array().unwrap();
        assert!(
            !evs.iter().any(|e| e["type"] == "reasoning_done" || e["type"] == "reasoning_delta"),
            "query={query} leaked raw reasoning_delta/done: {evs:?}"
        );
        let summaries: Vec<&Value> = evs.iter().filter(|e| e["type"] == "reasoning_summary").collect();
        assert_eq!(summaries.len(), 2, "query={query}");
        assert_eq!(summaries[0]["text"], "step 1 complete");
        assert_eq!(summaries[1]["text"], "orphan thought");
        assert_eq!(summaries[1]["phase"], "summary");

        let assistant: Vec<&Value> = evs.iter().filter(|e| e["type"] == "assistant_text").collect();
        assert_eq!(assistant.len(), 2, "query={query} should keep two blocks separated by tool_started");
        assert_eq!(assistant[0]["text"], "恢复 后的");
        assert_eq!(assistant[0]["merged_through_seq"], last_chunk_seq);
        assert_eq!(assistant[1]["text"], "after tool");
    }

    // Timeline index counts reasoning_summary + reasoning_text (never reasoning_done)
    let idx: Value = client
        .get(format!("{base}/api/sessions/{}/timeline-index", sess.id))
        .header("X-AgentsDock-Token", "tok-s")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(idx["landmarks"][0]["meta"], "1 tool · 3 thoughts");
}

#[tokio::test]
async fn queue_ops_injects_attached_files_into_provider_prompt_preserving_display_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("attach_prompt.sqlite3");
    let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "hub".into(), "".into()).unwrap());
    let sess = store
        .create_session(None, "Attachments".into(), Backend::Claude, None, None, None, None)
        .unwrap();
    let other = store
        .create_session(None, "Other".into(), Backend::Claude, None, None, None, None)
        .unwrap();

    store
        .upsert_file(&agentsdock_proto::AgentFile {
            id: "file_local_1".into(),
            session_id: sess.id.clone(),
            name: "report.png".into(),
            size: 128,
            mime_type: "image/png".into(),
            created_at: Utc::now().to_rfc3339(),
            path: Some("/tmp/uploads/report.png".into()),
            ..Default::default()
        })
        .unwrap();
    store
        .upsert_file(&agentsdock_proto::AgentFile {
            id: "file_foreign_2".into(),
            session_id: other.id.clone(),
            name: "secret.txt".into(),
            size: 32,
            mime_type: "text/plain".into(),
            created_at: Utc::now().to_rfc3339(),
            path: Some("/tmp/uploads/secret.txt".into()),
            ..Default::default()
        })
        .unwrap();

    let captured_prompts = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured_prompts);
    let coord = Arc::new(
        queue_ops::QueueCoordinator::new(store.clone(), dir.path().to_path_buf()).with_launcher(
            Arc::new(move |_st, _s, _rid, prompt| {
                cap_clone.lock().push(prompt);
            }),
        ),
    );
    let (_, base) = spawn_router(queue_ops::router_with_state(coord)).await;
    let client = reqwest::Client::new();

    let resp: Value = client
        .post(format!("{base}/api/sessions/{}/turns", sess.id))
        .json(&json!({
            "prompt": "Analyze this chart",
            "display_prompt": "Analyze this chart (UI)",
            "file_ids": ["file_local_1", "file_foreign_2"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(resp["event"]["prompt"], "Analyze this chart");
    assert_eq!(resp["event"]["display_prompt"], "Analyze this chart (UI)");
    assert!(!resp["event"]["prompt"].as_str().unwrap().contains("[Attached files]"));

    let launched = captured_prompts.lock().clone();
    assert_eq!(launched.len(), 1);
    assert_eq!(
        launched[0],
        "Analyze this chart\n\n[Attached files]\n- /tmp/uploads/report.png (report.png, image/png)\nUse these local paths directly when needed."
    );
    assert!(!launched[0].contains("secret.txt"));

    // Idempotency: already-annotated prompts are not double-injected.
    let once = queue_ops::inject_attached_files_into_prompt(
        &store,
        &sess.id,
        &launched[0],
        &["file_local_1".into()],
    );
    assert_eq!(once, launched[0]);
}

#[tokio::test]
async fn paged_delta_read_and_ws_catchup_preserve_trailing_seq_for_legacy_and_modern_clients() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("delta_paging.sqlite3");
    let store = Arc::new(ServerStore::open(db.to_str().unwrap(), "hub".into(), "tok-d".into()).unwrap());
    let sess = store
        .create_session(None, "Streaming Gemini".into(), Backend::Gemini, None, None, None, None)
        .unwrap();

    // seq 1: turn_started, seq 2: reasoning_summary, seq 3..=69: 67 assistant_text delta chunks (still running)
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "turn_started".into(),
                run_id: Some("r_stream".into()),
                prompt: Some("Diagnose".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "reasoning_summary".into(),
                run_id: Some("r_stream".into()),
                item_id: Some("thought-1".into()),
                phase: Some("summary".into()),
                text: Some("Inspecting".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    let mut expected_full = String::new();
    for idx in 0..67usize {
        let chunk = if idx == 38 {
            "fa6cf`（`15:54:19 UTC` 完成）\n     - `4fe7".to_string()
        } else {
            format!("[chunk-{idx:02}]")
        };
        expected_full.push_str(&chunk);
        store
            .append_event_raw_for_test(
                &sess.id,
                Event {
                    event_type: "assistant_text".into(),
                    run_id: Some("r_stream".into()),
                    item_id: Some("gemini-text-36".into()),
                    delta: Some(true),
                    text: Some(chunk),
                    ..Default::default()
                },
                4096,
            )
            .unwrap();
    }

    let (addr, base) = spawn_router(http_compat::build_router(store.clone())).await;
    let client = reqwest::Client::new();

    // Partial forward warming page (limit=40 after seq 1): covers seq 2..=41 (1 reasoning + 39 deltas),
    // leaving 28 deltas omitted after. The trailing delta chunk (seq 41) stays unmerged so legacy
    // clients reading events.last().seq advance cleanly to after=41 instead of looping back to 3.
    let page1: Value = client
        .get(format!("{base}/api/sessions/{}?after=1&limit=40&tail=false&visible=true", sess.id))
        .header("X-AgentsDock-Token", "tok-d")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page1["events_omitted_after"], 28);
    let evs1 = page1["events"].as_array().unwrap();
    assert_eq!(evs1.last().unwrap()["seq"], 41);
    assert_eq!(evs1.len(), 3, "expected reasoning(2) + coalesced(3..=40) + trailing(41)");
    assert_eq!(evs1[1]["seq"], 3);
    assert_eq!(evs1[1]["merged_through_seq"], 40);

    // Second page starting strictly after seq 41 receives seq 42..=69 with zero overlap.
    let page2: Value = client
        .get(format!("{base}/api/sessions/{}?after=41&limit=40&tail=false&visible=true", sess.id))
        .header("X-AgentsDock-Token", "tok-d")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page2["events_omitted_after"], 0);
    let evs2 = page2["events"].as_array().unwrap();
    assert_eq!(evs2[0]["seq"], 42);
    assert_eq!(evs2[0]["merged_through_seq"], 68);
    assert_eq!(evs2.last().unwrap()["seq"], 69);

    let reassembled: String = evs1
        .iter()
        .chain(evs2.iter())
        .filter(|e| e["type"] == "assistant_text")
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert_eq!(reassembled, expected_full);

    // Mid-stream WS catchup also ends with seq=69 so legacy WS reconnect cursors stay at 69.
    let ws_url = format!("ws://{addr}/api/sessions/{}/events?after=1&visible=true", sess.id);
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req.headers_mut().insert("Authorization", "Bearer tok-d".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let mut ws_seqs = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(std::time::Duration::from_millis(250), ws.next()).await {
        if let tokio_tungstenite::tungstenite::Message::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if let Some(seq) = v["seq"].as_i64() {
                    ws_seqs.push(seq);
                }
            }
        }
    }
    assert_eq!(ws_seqs.last().copied(), Some(69));

    // Once turn_finished lands at seq 70, the completed delta run coalesces into one event again.
    store
        .append_event_raw_for_test(
            &sess.id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some("r_stream".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    let done: Value = client
        .get(format!("{base}/api/sessions/{}?limit=200&tail=true&visible=true", sess.id))
        .header("X-AgentsDock-Token", "tok-d")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let done_assistant: Vec<&Value> = done["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "assistant_text")
        .collect();
    assert_eq!(done_assistant.len(), 1);
    assert_eq!(done_assistant[0]["merged_through_seq"], 69);
    assert_eq!(done_assistant[0]["text"], expected_full);
}
