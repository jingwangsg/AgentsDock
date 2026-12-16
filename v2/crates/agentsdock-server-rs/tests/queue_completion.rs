use agentsdock_proto::{Backend, Event};
use agentsdock_server_rs::{
    queue_ops::{router_with_state, QueueCoordinator, TurnRequest},
    store::ServerStore,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn normal_completion_drains_one_pending_turn_and_reconciles_the_client_queue() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("db.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "Queue".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |store, session, run, prompt| {
                let (cancel, _rx) = tokio::sync::oneshot::channel();
                store.register_active_run(&session.id, &run, cancel);
                let snapshot: Vec<_> = store
                    .list_queued(&session.id)
                    .unwrap()
                    .into_iter()
                    .map(|row| row.id)
                    .collect();
                started.send((run, prompt, snapshot)).unwrap();
            },
        )),
    );
    let _router = router_with_state(coordinator.clone());
    let send = |prompt| {
        coordinator.admit_turn(
            &sess.id,
            TurnRequest {
                prompt: String::from(prompt),
                ..Default::default()
            },
        )
    };
    assert_eq!(send("first").await.unwrap().status_code, 200);
    let (first, _, _) = launches.recv().await.unwrap();
    let second = send("second").await.unwrap().body["queued_id"].clone();
    let third = send("third").await.unwrap().body["queued_id"].clone();
    let mut events = store.subscribe_session(&sess.id);
    store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some(first.clone()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store.finish_active_run(&sess.id, &first);
    store.finish_active_run(&sess.id, &first);
    let (running, prompt, at_launch) =
        tokio::time::timeout(Duration::from_secs(2), launches.recv())
            .await
            .expect("queue did not start after completion")
            .unwrap();
    assert_eq!(prompt, "second");
    assert_eq!(
        json!(at_launch),
        json!([third]),
        "a snapshot at provider launch must agree with the published turn_started"
    );
    let event = loop {
        let ev = events.recv().await.unwrap();
        if ev.event_type == "turn_started" {
            break ev;
        }
    };
    assert_eq!(
        json!(event.queued_id),
        second,
        "the UI removes a queued row by its queued_id"
    );
    let queued = store.list_queued(&sess.id).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(json!(queued[0].id), third);
    assert_eq!(queued[0].position, 1);
    coordinator.stop_session_fenced(&sess.id).await.unwrap();
    store.finish_active_run(&sess.id, &running);
    assert!(launches.try_recv().is_err());
    assert_eq!(store.list_queued(&sess.id).unwrap()[0].paused, Some(true));
}

#[tokio::test]
async fn run_now_preserves_subagents_and_drains_the_follow_up_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ServerStore::open(dir.path().join("db").to_str().unwrap(), "test".into(), String::new()).unwrap());
    let (started, mut launches) = tokio::sync::mpsc::unbounded_channel();
    let coord = Arc::new(QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
        move |st, session, run, prompt| {
            let (cancel, rx) = tokio::sync::oneshot::channel();
            st.register_active_run(&session.id, &run, cancel);
            started.send((run, prompt, rx)).unwrap();
        },
    )));
    let _router = router_with_state(coord.clone());

    for (backend, name) in [
        (Backend::Cursor, "task"),
        (Backend::Claude, "Agent"),
        (Backend::Codex, "spawn_agent"),
        (Backend::Gemini, "invoke_subagent"),
        (Backend::Gemini, "acp:invoke_agent"),
    ] {
        let sid = store.create_session(None, "Workers".into(), backend, None, None, None, None).unwrap().id;
        let send = |text: &str| coord.admit_turn(&sid, TurnRequest { prompt: text.into(), ..Default::default() });
        send("parent").await.unwrap();
        let (run, _, mut cancel) = launches.recv().await.unwrap();
        let child = Event {
            run_id: Some(run.clone()), backend: Some(backend), event_type: "tool_started".into(),
            tool: Some(json!({"id":"worker", "name":name})), ..Default::default()
        };
        store.append_event(&sid, child.clone(), 4096).unwrap();
        if backend == Backend::Cursor {
            // A successful Task result acknowledges the launch, not the end of the worker.
            let mut receipt = child.clone();
            receipt.event_type = "tool_finished".into();
            receipt.exit_code = Some(0);
            receipt.output = Some(json!({"agentId":"a", "backgroundReason":"USER_REQUESTED"}).to_string());
            receipt.extra.insert("background_task_started".into(), json!("a"));
            store.append_event(&sid, receipt, 4096).unwrap();
            // A goal-control request withdraws its command on deferral, unlike an ordinary message.
            let (status, reason) = coord.force_send_command(&sid, "/goal clear".into()).await.unwrap_err();
            assert_eq!(status.as_u16(), 409);
            assert!(!reason.as_str().unwrap().contains("stay queued"));
            assert!(coord.list_queue(&sid).is_empty());
        }
        let queued = send("follow-up").await.unwrap();
        let id = queued.body["queued_id"].as_str().unwrap();
        for _ in 0..2 {
            let result = coord.run_queued_turn_now(&sid, id).await.unwrap();
            assert_eq!(result.body["interrupted"], false, "{backend:?}: {}", result.body);
            assert_eq!(result.body["deferred"], true);
            assert_eq!(store.active_run_id(&sid).as_ref(), Some(&run));
            assert!(matches!(cancel.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
            assert_eq!(store.list_queued(&sid).unwrap()[0].id, id);
            assert!(launches.try_recv().is_err());
        }
        store.append_event(&sid, Event {
            event_type: "turn_finished".into(), run_id: Some(run.clone()), ..Default::default()
        }, 4096).unwrap();
        store.finish_active_run(&sid, &run);
        let (next, prompt, next_cancel) = tokio::time::timeout(Duration::from_secs(2), launches.recv()).await.unwrap().unwrap();
        assert_eq!(prompt, "follow-up");
        assert!(coord.list_queue(&sid).is_empty());
        let events = store.load_all_events_asc(&sid).unwrap();
        assert_eq!(events.iter().filter(|e| e.event_type == "turn_started" && e.queued_id.as_deref() == Some(id)).count(), 1);
        assert!(!events.iter().any(|e| matches!(e.event_type.as_str(), "turn_stopped" | "turn_queue_run_now")));

        // A late event for the old run must not turn off ordinary Run now on the next one.
        store.append_event(&sid, child.clone(), 4096).unwrap();
        let q = send("replace ordinary work").await.unwrap();
        let res = coord.run_queued_turn_now(&sid, q.body["queued_id"].as_str().unwrap()).await.unwrap();
        assert_eq!(res.body["interrupted"], true);
        assert!(next_cancel.await.is_ok());
        let (replacement, _, stop_rx) = launches.recv().await.unwrap();
        assert_ne!(replacement, next);
        store.append_event(&sid, Event { run_id: Some(replacement), ..child }, 4096).unwrap();
        send("park on stop").await.unwrap();
        let stop = coord.stop_session_fenced(&sid).await.unwrap();
        assert_eq!(stop["paused_queued"], 1);
        assert!(stop_rx.await.is_ok(), "explicit Stop must still reach the parent");
        assert!(launches.try_recv().is_err());
    }
}

#[tokio::test]
async fn ordinary_codex_turn_steers_in_place_with_subagents_and_deduplicates_run_now() {
    use agentsdock_server_rs::codex_app_server::{set_active_codex_manager, CodexAppServerSupervisor};

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ServerStore::open(dir.path().join("db").to_str().unwrap(), "test".into(), String::new()).unwrap());
    let sid = store.create_session(None, "Codex".into(), Backend::Codex, None, None, None, None).unwrap().id;
    let coord = Arc::new(QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
        |st, s, run, _| st.register_active_run(&s.id, &run, tokio::sync::oneshot::channel().0),
    )));
    let _router = router_with_state(coord.clone());
    let send = |text: &str| coord.admit_turn(&sid, TurnRequest { prompt: text.into(), ..Default::default() });
    send("parent").await.unwrap();
    let run = store.active_run_id(&sid).unwrap();
    store.record_provider_session_id(&sid, Backend::Codex, "thread").unwrap();
    let cli = r#"
import json, sys
sent = False
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' not in msg: continue
    result = {}
    if msg['method'] == 'turn/start': result = {'turn': {'id':'parent-turn'}}
    if msg['method'] == 'test/reject':
        print(json.dumps({'id':pending, 'error':{'code':-32600,'message':'turn stopped'}}), flush=True)
    if msg['method'] == 'turn/steer':
        p = msg['params']
        assert p['expectedTurnId'] == 'parent-turn' and p['threadId'] == 'thread'
        if p['input'][0]['text'] == 'race':
            pending = msg['id']
            print(json.dumps({'method':'test/pending'}), flush=True)
            continue
        if p['input'][0]['text'] == 'declined':
            print(json.dumps({'id':msg['id'], 'error':{'code':-32600,'message':'no active turn'}}), flush=True)
            continue
        assert not sent and p['input'][0]['text'] == 'added'
        sent = True
        result = {'turnId':'parent-turn'}
    print(json.dumps({'id':msg['id'], 'result':result}), flush=True)
"#;
    let manager = CodexAppServerSupervisor::new("python3".into(), vec!["-c".into(), cli.into()], dir.path().into(), 2);
    manager.start().await.unwrap();
    manager.bind_thread_session("thread", &sid);
    manager.start_turn("thread", vec![], json!({})).await.unwrap();
    set_active_codex_manager(manager.clone());
    store.append_event(&sid, Event {
        event_type: "subagent_state".into(), run_id: Some(run.clone()),
        extra: [("subagent_status".into(), json!("running"))].into(), ..Default::default()
    }, 4096).unwrap();
    let queued = coord.admit_turn(&sid, TurnRequest {
        prompt: "added".into(), mode: Some("steer".into()), ..Default::default()
    }).await.unwrap();
    let id = queued.body["queued_id"].as_str().unwrap();
    let (first, duplicate) = tokio::join!(coord.run_queued_turn_now(&sid, id), coord.run_queued_turn_now(&sid, id));
    let first = first.unwrap();
    assert_eq!(first.body["native_steer"], true);
    assert_eq!(first.body["interrupted"], false);
    assert_eq!(first.body["event"]["type"], "turn_steered");
    assert_eq!(first.body["event"]["run_id"], run);
    assert_ne!(first.body["event"]["native_goal_steer"], true);
    assert_eq!(first.body, duplicate.unwrap().body);
    assert!(coord.list_queue(&sid).is_empty());

    send("first").await.unwrap();
    let declined = send("declined").await.unwrap();
    send("last").await.unwrap();
    let res = coord.run_queued_turn_now(&sid, declined.body["queued_id"].as_str().unwrap()).await;
    let body = res.unwrap().body;
    assert_eq!(body["deferred"], true);
    assert_eq!(body["interrupted"], false);
    assert_eq!(store.active_run_id(&sid), Some(run));
    assert_eq!(coord.list_queue(&sid).into_iter().map(|item| item.prompt).collect::<Vec<_>>(), ["first", "declined", "last"]);

    // Stop can finish while the selected message is out of the queue awaiting acknowledgement.
    let mut notifications = manager.subscribe_notifications();
    let raced = send("race").await.unwrap();
    let (result, ()) = tokio::join!(
        coord.run_queued_turn_now(&sid, raced.body["queued_id"].as_str().unwrap()),
        async {
            let note = tokio::time::timeout(Duration::from_secs(3), notifications.recv()).await.unwrap().unwrap();
            assert_eq!(note.method, "test/pending");
            coord.stop_session_fenced(&sid).await.unwrap();
            manager.request("test/reject", json!({})).await.unwrap();
        }
    );
    manager.close().await;
    assert_eq!(result.unwrap().body["deferred"], true);
    let paused = coord.list_queue(&sid);
    assert_eq!(paused.len(), 4);
    assert_eq!(paused[3].prompt, "race");
    assert!(paused.iter().all(|item| item.paused == Some(true)));
    assert!(!store.is_session_running(&sid));
}

#[tokio::test]
async fn stale_disk_and_imported_sqlite_rows_do_not_replay_or_resurrect() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    let db = db.to_str().unwrap();
    let store = Arc::new(ServerStore::open(db, "test".into(), String::new()).unwrap());
    let sess = store
        .create_session(
            None,
            "Recovery".into(),
            Backend::Codex,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let row = |id: &str, prompt: &str| agentsdock_proto::QueuedTurn {
        id: id.into(),
        session_id: sess.id.clone(),
        prompt: prompt.into(),
        ..Default::default()
    };
    let consumed = row("q_taken", "already launched");
    let imported = row("q_imported", "requires user action");
    let explicit = row("q_manual", "run on request");
    let legacy_db = agentsdock_core::storage::LocalStore::open(db).unwrap();
    legacy_db
        .replace_queued_turns(
            "server",
            &sess.id,
            &[consumed.clone(), imported.clone(), explicit.clone()],
        )
        .unwrap();
    store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_started".into(),
                run_id: Some("done".into()),
                queued_id: Some(consumed.id.clone()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some("done".into()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    let disk = dir.path().join("queues").join(format!("{}.json", sess.id));
    std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
    std::fs::write(&disk, serde_json::to_vec(&vec![consumed]).unwrap()).unwrap();
    let new = || {
        Arc::new(
            QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
                |_, _, _, prompt| {
                    assert_eq!(
                        prompt, "run on request",
                        "replayed a completed or unapproved imported turn"
                    )
                },
            )),
        )
    };
    let recovered = new();
    let _router = router_with_state(recovered.clone());
    assert_eq!(recovered.recover_queued_turns_on_startup().await, 0);
    assert!(recovered.list_queue(&sess.id).is_empty());
    // No writable queue file: this is a migrated, SQLite-only session.
    std::fs::remove_file(&disk).unwrap();
    let migrated = new();
    let _router = router_with_state(migrated.clone());
    assert_eq!(migrated.recover_queued_turns_on_startup().await, 0);
    let visible = store.list_queued(&sess.id).unwrap();
    assert_eq!(visible.len(), 2);
    assert_eq!(visible[0].id, imported.id);
    assert_eq!(visible[0].paused, Some(true));
    assert_eq!(
        migrated
            .delete_queued_turn(&sess.id, &imported.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let started = migrated
        .run_queued_turn_now(&sess.id, &explicit.id)
        .await
        .unwrap();
    assert_eq!(started.body["event"]["queued_id"], explicit.id);
    let rebooted = new();
    let _router = router_with_state(rebooted.clone());
    assert!(store.list_queued(&sess.id).unwrap().is_empty());
    assert_eq!(rebooted.recover_queued_turns_on_startup().await, 0);
}

#[tokio::test]
async fn stop_waits_for_runner_emits_single_stop_and_allows_fresh_send_with_paused_queue() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("db.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "AGY Stop".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            },
        )),
    );
    let _router = router_with_state(coordinator.clone());

    // 1. Start first turn and queue a follow-up while busy.
    assert_eq!(
        coordinator
            .admit_turn(&sess.id, TurnRequest { prompt: "first".into(), ..Default::default() })
            .await
            .unwrap()
            .status_code,
        200
    );
    let (run1, _) = started_rx.recv().await.unwrap();
    let q_rcpt = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "queued-before-stop".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(q_rcpt.status_code, 202);
    let qid = q_rcpt.body["queued_id"].as_str().unwrap().to_string();

    // 2. Stop must wait for the runner's `turn_stopped`, emit `turn_queue_paused`,
    //    and NOT emit a duplicate `turn_stopped` with `run_id: None`.
    let stop_res = coordinator.stop_session_fenced(&sess.id).await.unwrap();
    assert_eq!(stop_res["ok"], true);
    assert_eq!(stop_res["stopped"], true);
    assert_eq!(stop_res["paused_queued"], 1);

    let evs = store.load_all_events_asc(&sess.id).unwrap();
    let stops: Vec<_> = evs.iter().filter(|e| e.event_type == "turn_stopped").collect();
    assert_eq!(stops.len(), 1, "expected exactly one turn_stopped, got {stops:?}");
    assert_eq!(stops[0].run_id.as_deref(), Some(run1.as_str()));
    assert!(
        evs.iter().any(|e| e.event_type == "turn_queue_paused"
            && e.extra.get("queued_ids").and_then(|v| v.as_array()).is_some_and(|a| a.iter().any(|x| x.as_str() == Some(&qid)))),
        "stop must emit turn_queue_paused with paused queued_ids"
    );

    // 3. A brand-new message sent while idle must start IMMEDIATELY (HTTP 200) instead
    //    of getting trapped behind the paused queued item!
    let fresh = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "fresh-after-stop".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(fresh.status_code, 200, "fresh send after stop must start immediately: {:?}", fresh.body);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt2, "fresh-after-stop");
    assert_ne!(run2, run1);

    // 4. Non-native Run Now interrupt must wait for `run2`'s `turn_stopped` BEFORE `run3`'s `turn_started`.
    let q_int = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "interrupt-me".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(q_int.status_code, 202);
    let q_int_id = q_int.body["queued_id"].as_str().unwrap().to_string();
    let run_now = coordinator.run_queued_turn_now(&sess.id, &q_int_id).await.unwrap();
    assert_eq!(run_now.status_code, 200);
    let (run3, prompt3) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt3, "interrupt-me");
    let evs_after = store.load_all_events_asc(&sess.id).unwrap();
    let stop2_seq = evs_after
        .iter()
        .find(|e| e.event_type == "turn_stopped" && e.run_id.as_deref() == Some(run2.as_str()))
        .expect("run2 must emit turn_stopped before run3 starts")
        .seq;
    let start3_seq = evs_after
        .iter()
        .find(|e| e.event_type == "turn_started" && e.run_id.as_deref() == Some(run3.as_str()))
        .expect("run3 must emit turn_started")
        .seq;
    assert!(
        stop2_seq < start3_seq,
        "old run turn_stopped ({stop2_seq}) must strictly precede new run turn_started ({start3_seq})"
    );
    assert!(
        store.get_session(&sess.id).unwrap().unwrap().running,
        "session must remain running after promoted turn starts"
    );
    let _ = coordinator.stop_session_fenced(&sess.id).await;
}

#[tokio::test]
async fn chat_reference_grants_route_injects_routes_block_and_health_advertises_gemini_cross_chat() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("db.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let health = store.health().unwrap();
    let cap = health.capabilities.get("cross_chat_handoffs_v1").expect("cross_chat_handoffs_v1");
    assert!(cap["version"].as_u64().unwrap_or(0) >= 7);
    assert_eq!(cap["features"]["durable_route_grants"], true);
    assert_eq!(cap["features"]["agent_cross_chat_routes"], true);
    assert_eq!(cap["features"]["agent_ambient_local_handoffs"], false);
    assert_eq!(cap["agent_routes"]["policy"], "default_deny");
    assert_eq!(cap["agent_routes"]["client_capability"], "agent_cross_chat_routes_v2");
    let targets = cap["supported_target_backends"].as_array().unwrap();
    assert!(targets.iter().any(|v| v.as_str() == Some("gemini")));

    let src = store
        .create_session(None, "AGY Source".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let dst = store
        .create_session(None, "Codex Target".into(), Backend::Codex, None, None, None, None)
        .unwrap();
    let mailbox = agentsdock_server_rs::mailbox_cross_chat::CrossChatMailbox::from_store(store.clone()).unwrap();
    let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |_, _, _, prompt| {
                let _ = prompt_tx.send(prompt);
            },
        )),
    );
    coordinator.set_mailbox(mailbox.clone());

    let prompt = "Ask @Codex Target to check status";
    let chip = agentsdock_proto::ChatReference {
        session_id: dst.id.clone(),
        display_title_snapshot: Some("Codex Target".into()),
        source_text_start: Some(4),
        source_text_end: Some(17),
        action: Some("route".into()),
        grant_intent: Some(true),
        ..Default::default()
    };
    let rcpt = coordinator
        .admit_turn(
            &src.id,
            TurnRequest {
                prompt: prompt.into(),
                chat_references: vec![chip],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rcpt.status_code, 200);
    let sent_prompt = prompt_rx.recv().await.unwrap();
    let routes = mailbox.list_routes(&src.id).unwrap();
    assert_eq!(routes.len(), 1);
    let rid = routes[0]["route_id"].as_str().unwrap();
    assert!(sent_prompt.contains("[AgentsDock chat reference routes]"), "prompt: {sent_prompt}");
    assert!(sent_prompt.contains(&format!("route_id={rid}")), "prompt: {sent_prompt}");
    // Reciprocal reply route should also exist on the target session.
    let back_routes = mailbox.list_routes(&dst.id).unwrap();
    assert_eq!(back_routes.len(), 1);
    assert_eq!(back_routes[0]["target_session_id"].as_str(), Some(src.id.as_str()));
}

#[tokio::test]
async fn paused_head_never_deadlocks_subsequent_unpaused_queue_items() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("db.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "Mixed Queue".into(), Backend::Gemini, None, None, None, None)
        .unwrap();

    // Seed a mixed legacy queue on disk: [paused-head, unpaused-stuck] while session is idle.
    let queues_dir = dir.path().join("queues");
    std::fs::create_dir_all(&queues_dir).unwrap();
    let seeded = vec![
        agentsdock_proto::QueuedTurn {
            id: "q_paused_head".into(),
            session_id: sess.id.clone(),
            prompt: "parked-after-stop".into(),
            position: 1,
            mode: "queue".into(),
            created_at: "2026-12-07T10:14:54Z".into(),
            backend: Some(Backend::Gemini),
            paused: Some(true),
            pause_reason: Some("stopped".into()),
            ..Default::default()
        },
        agentsdock_proto::QueuedTurn {
            id: "q_stuck_unpaused".into(),
            session_id: sess.id.clone(),
            prompt: "stuck-unpaused".into(),
            position: 2,
            mode: "queue".into(),
            created_at: "2026-12-07T10:16:14Z".into(),
            backend: Some(Backend::Gemini),
            paused: None,
            pause_reason: None,
            ..Default::default()
        },
    ];
    std::fs::write(
        queues_dir.join(format!("{}.json", sess.id)),
        serde_json::to_vec(&seeded).unwrap(),
    )
    .unwrap();

    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |st, s, run_id, prompt| {
                let (cancel, _rx) = tokio::sync::oneshot::channel();
                st.register_active_run(&s.id, &run_id, cancel);
                let _ = started_tx.send((run_id, prompt));
            },
        )),
    );
    let _router = router_with_state(coordinator.clone());

    // 1. Sending a new message while idle with [paused, unpaused] must kick draining of the
    //    unpaused item rather than stranding all unpaused turns forever.
    let rcpt = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "go on".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(rcpt.status_code, 202);
    let (run1, prompt1) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt1, "stuck-unpaused");

    // Paused head must remain parked at position 1; "go on" must remain queued at position 2.
    let q_mid = coordinator.list_queue(&sess.id);
    assert_eq!(q_mid.len(), 2);
    assert_eq!(q_mid[0].id, "q_paused_head");
    assert_eq!(q_mid[0].paused, Some(true));
    assert_eq!(q_mid[1].prompt, "go on");

    // 2. Completing run1 must skip q_paused_head and drain "go on".
    store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some(run1.clone()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store.finish_active_run(&sess.id, &run1);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt2, "go on");

    // 3. Completing run2 leaves only q_paused_head parked; a fresh send starts immediately.
    store
        .append_event(
            &sess.id,
            Event {
                event_type: "turn_finished".into(),
                run_id: Some(run2.clone()),
                ..Default::default()
            },
            4096,
        )
        .unwrap();
    store.finish_active_run(&sess.id, &run2);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(started_rx.try_recv().is_err(), "paused head must NOT auto-run");
    assert!(!store.get_session(&sess.id).unwrap().unwrap().running);
    let fresh = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "fresh-after-drain".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(fresh.status_code, 200);
    let (_run3, prompt3) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt3, "fresh-after-drain");
    let q_final = coordinator.list_queue(&sess.id);
    assert_eq!(q_final.len(), 1);
    assert_eq!(q_final[0].id, "q_paused_head");
    assert_eq!(q_final[0].paused, Some(true));
}

#[tokio::test]
async fn agy_normal_send_stays_queued_until_explicit_run_now_or_completion() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("agy_queue.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "AGY Queue".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            },
        )),
    );
    let _router = router_with_state(coordinator.clone());

    // Start first turn.
    assert_eq!(
        coordinator
            .admit_turn(&sess.id, TurnRequest { prompt: "turn-1".into(), ..Default::default() })
            .await
            .unwrap()
            .status_code,
        200
    );
    let (run1, _) = started_rx.recv().await.unwrap();

    // Send a normal follow-up (no `mode: "steer"`, no Run Now): MUST stay queued, NOT jump the queue.
    let q_rcpt = coordinator
        .admit_turn(&sess.id, TurnRequest { prompt: "wait-in-line".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(q_rcpt.status_code, 202);
    let qid = q_rcpt.body["queued_id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(started_rx.try_recv().is_err(), "normal send must NOT auto-steer/interrupt active turn");
    let queued = coordinator.list_queue(&sess.id);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].id, qid);

    // Explicit Run Now ("插队") interrupts run1 and runs the queued message immediately.
    let promoted = coordinator.run_queued_turn_now(&sess.id, &qid).await.unwrap();
    assert_eq!(promoted.status_code, 200);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run2, run1);
    assert_eq!(prompt2, "wait-in-line");
    assert!(coordinator.list_queue(&sess.id).is_empty());
    let _ = coordinator.stop_session_fenced(&sess.id).await;
}

#[tokio::test]
async fn gemini_goal_put_and_delete_dispatch_real_goal_commands_via_queue_coordinator() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("agy_goal.sqlite3").to_str().unwrap(),
            "test".into(),
            "tok".into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "AGY Goal".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let coordinator = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into()).with_launcher(Arc::new(
            move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            },
        )),
    );
    let app = agentsdock_server_rs::gemini_history::router_with_queue(store.clone(), coordinator.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

    let cli = reqwest::Client::new();
    let url = format!("http://{addr}/api/sessions/{}/gemini/goal", sess.id);

    // 1. PUT /gemini/goal on an idle chat dispatches `/goal 达到 7/7` as a real turn.
    let put_res = cli
        .put(&url)
        .header("x-agentsdock-token", "tok")
        .json(&json!({ "objective": "达到 7/7" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status(), 200);
    let (run1, prompt1) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt1, "/goal 达到 7/7");

    // 2. DELETE /gemini/goal while running Force Sends `/goal clear` (stops run1 and launches `/goal clear`).
    let del_res = cli
        .delete(&url)
        .header("x-agentsdock-token", "tok")
        .send()
        .await
        .unwrap();
    assert_eq!(del_res.status(), 200);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run2, run1);
    assert_eq!(prompt2, "/goal clear");
    let _ = coordinator.stop_session_fenced(&sess.id).await;
}

#[tokio::test]
async fn recurring_chat_job_defers_silently_when_chat_busy_without_piling_queue() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("jobs_busy.sqlite3").to_str().unwrap(),
            "test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "Stage 4".into(), Backend::Cursor, None, None, None, None)
        .unwrap();
    let coordinator = Arc::new(QueueCoordinator::new(store.clone(), dir.path().into()));
    let (job_tx, mut job_rx) = tokio::sync::mpsc::unbounded_channel();
    let jobs = Arc::new(agentsdock_server_rs::jobs_daemon::JobsStore::new(store.clone(), dir.path().into()));
    jobs.set_queue_coordinator(coordinator.clone());
    jobs.set_turn_launcher(Arc::new(move |st, s, rid, prompt, _job| {
        let (cancel, _rx) = tokio::sync::oneshot::channel();
        st.register_active_run(&s.id, &rid, cancel);
        let _ = job_tx.send((rid, prompt));
    }));

    let created = jobs
        .create_job(
            agentsdock_server_rs::jobs_daemon::CreateJobBody {
                id: None,
                session_id: Some(sess.id.clone()),
                title: "Overnight Stage 4".into(),
                prompt: "Overnight autonomous supervision tick".into(),
                cron_expression: None,
                rrule: None,
                interval_seconds: Some(60),
                timezone: Some("UTC".into()),
                enabled: Some(true),
                context_mode: Some("chat".into()),
                archive_successful_runs: Some(false),
                first_run_at: None,
                scheduled_run_at: None,
                schedule_kind: Some("interval".into()),
                loop_enabled: Some(true),
                max_runs: None,
                backend: None,
                model: None,
                effort: None,
                chat_references: Some(Vec::new()),
                chat_routes: None,
                team_references: Some(Vec::new()),
            },
            None,
        )
        .unwrap();

    // Mark session busy with an active turn.
    let (cancel1, _rx1) = tokio::sync::oneshot::channel();
    store.register_active_run(&sess.id, "run_busy_1", cancel1);

    // Three consecutive automatic ticks while busy must defer silently:
    // zero items pushed to QUEUED_TURNS, zero `job_queued` events, run_count stays 0.
    for _ in 0..3 {
        let res = jobs.run_job_now(&created.id, false).unwrap();
        assert!(res.deferred, "busy chat must defer automatic job tick");
        assert!(!res.queued, "automatic busy tick must not claim queued");
        assert!(res.run_id.is_none());
    }
    assert!(coordinator.list_queue(&sess.id).is_empty(), "recurring ticks must NEVER pile up in queue");
    assert_eq!(jobs.get_job(&created.id).unwrap().run_count, 0);
    let evs = store.load_all_events_asc(&sess.id).unwrap();
    assert!(!evs.iter().any(|e| e.event_type == "job_queued" || e.event_type == "job_deferred"));

    // Explicit Stop holds automatic ticks until the user sends a turn or runs manually.
    store.finish_active_run(&sess.id, "run_busy_1");
    store.set_scheduled_job_stop_hold(&sess.id);
    let held = jobs.run_job_now(&created.id, false).unwrap();
    assert!(held.deferred);
    assert_eq!(jobs.get_job(&created.id).unwrap().run_count, 0);

    // Clearing the stop hold allows the job to launch directly (still not piling into queue).
    store.clear_scheduled_job_stop_hold(&sess.id);
    let started = jobs.run_job_now(&created.id, false).unwrap();
    assert!(!started.deferred);
    assert!(started.run_id.is_some());
    let (_rid, prompt) = job_rx.recv().await.unwrap();
    assert_eq!(prompt, "Overnight autonomous supervision tick");
    assert!(coordinator.list_queue(&sess.id).is_empty());
    assert_eq!(jobs.get_job(&created.id).unwrap().run_count, 1);
}

#[tokio::test]
async fn stop_timeout_keeps_active_run_fenced_and_hub_proxied_delete_gemini_goal_clears_cleanly() {
    use agentsdock_server_rs::remote_proxy::{router_with_state as proxy_router, RemoteProxyState};
    use agentsdock_server_rs::remote_servers_api::{router_with_manager as admin_router, RemoteServerManager, ADMIN_PATH, PROXY_PREFIX};

    // 1. Remote server with a Gemini session and short stop_timeout to exercise stop-timeout safety.
    let rem_dir = tempfile::tempdir().unwrap();
    let rem_tok = "remote-goal-secret-0123456789abcdef01";
    let rem_store = Arc::new(
        ServerStore::open(
            rem_dir.path().join("rem.sqlite3").to_str().unwrap(),
            "remote".into(),
            rem_tok.into(),
        )
        .unwrap(),
    );
    let sess = rem_store
        .create_session(None, "AGY Remote Goal".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let _ = rem_store.record_provider_session_id(
        &sess.id,
        Backend::Gemini,
        "75440685-4cb6-4a15-b34f-2db9353280f8",
    );
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let release_stuck = Arc::new(tokio::sync::Notify::new());
    let release_for_launcher = Arc::clone(&release_stuck);
    let first_run = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_for_launcher = Arc::clone(&first_run);
    let rem_coord = Arc::new(
        QueueCoordinator::new(rem_store.clone(), rem_dir.path().into())
            .with_stop_timeout(Duration::from_millis(80))
            .with_launcher(Arc::new(move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let is_first = first_for_launcher.swap(false, std::sync::atomic::Ordering::SeqCst);
                let release = Arc::clone(&release_for_launcher);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    if is_first {
                        // Simulate a turn stuck in pre-turn I/O past the first stop timeout.
                        release.notified().await;
                    }
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            })),
    );
    let rem_app = agentsdock_server_rs::gemini_history::router_with_queue(rem_store.clone(), rem_coord.clone());
    let rem_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rem_addr = rem_l.local_addr().unwrap();
    let rem_srv = tokio::spawn(async move { let _ = axum::serve(rem_l, rem_app).await; });

    // 2. Hub server proxying `/api/remote/:id/*` to the remote server.
    let hub_dir = tempfile::tempdir().unwrap();
    let hub_tok = "hub-goal-secret-0123456789abcdef0123";
    let hub_store = Arc::new(
        ServerStore::open_isolated(
            hub_dir.path().join("hub.sqlite3").to_str().unwrap(),
            "hub".into(),
            hub_tok.into(),
        )
        .unwrap(),
    );
    let mgr = RemoteServerManager::new(hub_store, hub_dir.path().to_path_buf());
    let proxy_state = RemoteProxyState::new(mgr.clone());
    let hub_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_l.local_addr().unwrap();
    let hub_srv = tokio::spawn(async move {
        let _ = axum::serve(hub_l, admin_router(mgr).merge(proxy_router(proxy_state))).await;
    });

    let cli = reqwest::Client::new();
    let reg: serde_json::Value = cli
        .post(format!("http://{hub_addr}{ADMIN_PATH}"))
        .header("X-AgentsDock-Token", hub_tok)
        .json(&json!({
            "ssh_host": format!("http://{rem_addr}"),
            "install_dir": "~/.agentsdock-server",
            "remote_port": 7850,
            "token": rem_tok,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let remote_id = reg["id"].as_str().unwrap();
    let goal_url = format!("http://{hub_addr}{PROXY_PREFIX}/{remote_id}/api/sessions/{}/gemini/goal", sess.id);

    // Start run1 via Hub-proxied PUT /gemini/goal.
    let put_resp = cli
        .put(&goal_url)
        .header("X-AgentsDock-Token", hub_tok)
        .json(&json!({ "objective": "达到 7/7" }))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), 200);
    let (run1, prompt1) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt1, "/goal 达到 7/7");

    // First DELETE /gemini/goal hits the 80ms stop timeout while run1 is still stuck:
    // - must return 409 Conflict (truthful failure, NOT false 200 accepted)
    // - must withdraw the queued `/goal clear` so it does not linger
    // - must keep run1 registered in `active_runs` so a second DELETE CANNOT launch a colliding run!
    let del1 = cli
        .delete(&goal_url)
        .header("X-AgentsDock-Token", hub_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(del1.status(), 409, "timed-out goal clear must return 409 instead of fake 200");
    assert!(rem_coord.list_queue(&sess.id).is_empty(), "failed force_send_command must withdraw queued /goal clear");
    assert!(rem_store.is_session_running(&sess.id), "run1 must remain registered in active_runs until it actually exits");

    // Second DELETE /gemini/goal while run1 is STILL alive must STILL see run1 (409, ZERO colliding run!).
    let del2 = cli
        .delete(&goal_url)
        .header("X-AgentsDock-Token", hub_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(del2.status(), 409, "second DELETE while run1 is still exiting must NOT spawn a colliding run");
    assert!(started_rx.try_recv().is_err(), "no second turn may start while run1 is still alive");

    // Now let run1 finish cleanly; active_runs clears, and a third DELETE through the Hub proxy succeeds!
    release_stuck.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while rem_store.is_session_running(&sess.id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let del3 = cli
        .delete(&goal_url)
        .header("X-AgentsDock-Token", hub_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(del3.status(), 200);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run2, run1);
    assert_eq!(prompt2, "/goal clear");

    let _ = rem_coord.stop_session_fenced(&sess.id).await;
    hub_srv.abort();
    rem_srv.abort();
}

#[tokio::test]
async fn cancelled_stop_and_force_send_never_leak_stop_fence_or_strand_goal_clear_behind_queue() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("stop_fence_cancel.sqlite3").to_str().unwrap(),
            "test".into(),
            "tok".into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "AGY Fence".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let _ = store.record_provider_session_id(
        &sess.id,
        Backend::Gemini,
        "22222222-2222-4222-8222-222222222222",
    );

    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let release_first = Arc::new(tokio::sync::Notify::new());
    let release_bg = Arc::clone(&release_first);
    let first_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_bg = Arc::clone(&first_flag);

    let coord = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into())
            .with_stop_timeout(Duration::from_secs(10))
            .with_launcher(Arc::new(move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let is_first = first_bg.swap(false, std::sync::atomic::Ordering::SeqCst);
                let release = Arc::clone(&release_bg);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    if is_first {
                        release.notified().await;
                    }
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            })),
    );
    let _q_router = router_with_state(coord.clone());

    // 1. Start run1 (`go on`), then start `stop_session_fenced` and ABORT the request mid-await
    //    (simulating HTTP disconnect / proxy timeout while run1 is still stopping).
    coord
        .admit_turn(&sess.id, TurnRequest { prompt: "go on".into(), ..Default::default() })
        .await
        .unwrap();
    let (run1, prompt1) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt1, "go on");

    let coord_stop = coord.clone();
    let sid_stop = sess.id.clone();
    let stop_handle = tokio::spawn(async move { coord_stop.stop_session_fenced(&sid_stop).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    stop_handle.abort();
    let _ = stop_handle.await;

    // 2. While run1 is still exiting, enqueue a normal follow-up (`q_follow`) AND start a
    //    `force_send_command("/goal clear")` that is ALSO aborted mid-await (client disconnect).
    //    The cancelled `/goal clear` must be withdrawn automatically (turn_unqueued), leaving only `q_follow`.
    let follow_receipt = coord
        .admit_turn(&sess.id, TurnRequest { prompt: "follow up".into(), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(follow_receipt.status_code, 202);

    let coord_clear = coord.clone();
    let sid_clear = sess.id.clone();
    let clear_handle = tokio::spawn(async move {
        coord_clear.force_send_command(&sid_clear, "/goal clear".into()).await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    clear_handle.abort();
    let _ = clear_handle.await;

    let q_after_abort = coord.list_queue(&sess.id);
    assert_eq!(q_after_abort.len(), 1, "cancelled /goal clear must be withdrawn from queue: {q_after_abort:?}");
    assert_eq!(q_after_abort[0].prompt, "follow up");
    let evs = store.load_all_events_asc(&sess.id).unwrap();
    assert!(evs.iter().any(|e| e.event_type == "turn_unqueued"), "cancelled /goal clear must emit turn_unqueued");

    // 3. Let run1 finish; stop_fences must NOT be leaked, so clicking Clear while idle with
    //    unpaused `q_follow` in the queue must launch `/goal clear` directly (NOT `follow up`!).
    release_first.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.is_session_running(&sess.id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let app = agentsdock_server_rs::gemini_history::router_with_queue(store.clone(), coord.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let srv = tokio::spawn(async move { let _ = axum::serve(l, app).await; });

    let del = reqwest::Client::new()
        .delete(format!("http://{addr}/api/sessions/{}/gemini/goal", sess.id))
        .header("x-agentsdock-token", "tok")
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), 200, "idle Clear after cancelled Stop must succeed (no leaked stop_fence)");

    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run2, run1);
    assert_eq!(prompt2, "/goal clear", "idle Clear must run /goal clear directly instead of kicking queued `follow up`");
    // `follow up` remains intact in the queue until `/goal clear` completes.
    let q_remaining = coord.list_queue(&sess.id);
    assert_eq!(q_remaining.len(), 1);
    assert_eq!(q_remaining[0].prompt, "follow up");

    let _ = coord.stop_session_fenced(&sess.id).await;
    srv.abort();
}

#[tokio::test]
async fn run_now_while_explicit_stop_fence_is_active_defers_immediately_and_succeeds_after_stop() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("run_now_stop_fence.sqlite3").to_str().unwrap(),
            "test".into(),
            "tok".into(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "Cursor Stop".into(), Backend::Cursor, None, None, None, None)
        .unwrap();

    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let release_first = Arc::new(tokio::sync::Notify::new());
    let release_bg = Arc::clone(&release_first);
    let first_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_bg = Arc::clone(&first_flag);

    let coord = Arc::new(
        QueueCoordinator::new(store.clone(), dir.path().into())
            .with_stop_timeout(Duration::from_secs(10))
            .with_launcher(Arc::new(move |st, s, rid, prompt| {
                let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
                let completion = st.register_active_run_with_completion(&s.id, &rid, cancel_tx);
                let is_first = first_bg.swap(false, std::sync::atomic::Ordering::SeqCst);
                let release = Arc::clone(&release_bg);
                let _ = started_tx.send((rid.clone(), prompt));
                tokio::spawn(async move {
                    let _completion = completion;
                    let _ = cancel_rx.await;
                    if is_first {
                        release.notified().await;
                    }
                    let _ = st.append_event(
                        &s.id,
                        Event {
                            event_type: "turn_stopped".into(),
                            run_id: Some(rid.clone()),
                            message: Some("Stopped by user".into()),
                            ..Default::default()
                        },
                        4096,
                    );
                    st.finish_active_run(&s.id, &rid);
                });
            })),
    );
    let _q_router = router_with_state(coord.clone());

    coord
        .admit_turn(&sess.id, TurnRequest { prompt: "first".into(), ..Default::default() })
        .await
        .unwrap();
    let (run1, _) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let queued = coord
        .admit_turn(&sess.id, TurnRequest { prompt: "follow up".into(), ..Default::default() })
        .await
        .unwrap();
    let qid = queued.body["queued_id"].as_str().unwrap().to_string();

    // Start explicit Stop, which pauses `qid` and waits for `run1` to exit under `stop_fences`.
    let coord_stop = coord.clone();
    let sid_stop = sess.id.clone();
    let stop_handle = tokio::spawn(async move { coord_stop.stop_session_fenced(&sid_stop).await });
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if coord.list_queue(&sess.id).iter().any(|t| t.id == qid && t.paused == Some(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Clicking Run now while Stop is still finishing must defer immediately (not block for stop_timeout).
    let deferred = tokio::time::timeout(
        Duration::from_secs(1),
        coord.run_queued_turn_now(&sess.id, &qid),
    )
    .await
    .expect("Run now must not block on stop_timeout while stop_fences is active")
    .unwrap();
    assert_eq!(deferred.body["ok"], false);
    assert_eq!(deferred.body["deferred"], true);
    assert!(
        deferred.body["message"].as_str().is_some_and(|m| m.contains("Stop is still finishing")),
        "expected clear Stop-in-progress message, got: {}",
        deferred.body
    );

    // Once Stop finishes, retrying Run now starts the paused queued turn immediately.
    release_first.notify_one();
    let stop_res = stop_handle.await.unwrap().unwrap();
    assert_eq!(stop_res["stopped"], true);

    let promoted = coord.run_queued_turn_now(&sess.id, &qid).await.unwrap();
    assert_eq!(promoted.body["ok"], true);
    let (run2, prompt2) = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(run2, run1);
    assert_eq!(prompt2, "follow up");
    assert!(coord.list_queue(&sess.id).is_empty());

    let _ = coord.stop_session_fenced(&sess.id).await;
}

#[tokio::test]
async fn stop_on_already_idle_session_returns_stopped_true_without_duplicate_event() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        ServerStore::open(
            dir.path().join("db.sqlite3").to_str().unwrap(),
            "idle-stop-test".into(),
            String::new(),
        )
        .unwrap(),
    );
    let sess = store
        .create_session(None, "Idle Stop".into(), Backend::Gemini, None, None, None, None)
        .unwrap();
    let coord = Arc::new(QueueCoordinator::new(store.clone(), dir.path().to_path_buf()));

    let stop_res = coord.stop_session_fenced(&sess.id).await.unwrap();
    assert_eq!(stop_res["ok"], true);
    assert_eq!(stop_res["stopped"], true);
    assert_eq!(stop_res["pending"], false);
    assert_eq!(stop_res["was_running"], false);

    let evs = store.load_all_events_asc(&sess.id).unwrap();
    assert!(
        !evs.iter().any(|e| e.event_type == "turn_stopped"),
        "stopping an already-idle session must not append a synthetic turn_stopped event: {evs:?}"
    );
}
