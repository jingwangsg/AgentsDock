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
