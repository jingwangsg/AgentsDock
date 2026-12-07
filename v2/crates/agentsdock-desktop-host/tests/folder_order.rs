use agentsdock_desktop_host::{ipc::dispatch_ipc, start_async};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::{routing::get, Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::TcpListener;

#[tokio::test]
async fn bootstrap_and_live_updates_keep_folder_order_an_array() {
    let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = hub.local_addr().unwrap();
    let order = Arc::new(RwLock::new(Value::Null));
    let api_order = Arc::clone(&order);
    let pushes = get(|ws: WebSocketUpgrade| async {
        ws.protocols(["agentsdock-session-summaries-v3"])
            .on_upgrade(|mut socket| async move {
                // A fresh hub sends null on connect. Empty and nonempty arrays are subsequent shared orders.
                for order in [Value::Null, json!([]), json!(["Shared"])] {
                    let frame = json!({"type": "folder_order", "order": order});
                    socket.send(Message::Text(frame.to_string())).await.unwrap();
                }
            })
    });
    let routes = Router::new()
        .route(
            "/api/folders/order",
            get(move || {
                let value = api_order.read().unwrap().clone();
                async move { Json(json!({"order": value})) }
            }),
        )
        .route("/api/session-summaries/events", pushes.clone())
        .route("/api/events", pushes);
    let task = tokio::spawn(async move { axum::serve(hub, routes).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let renderer = tempfile::tempdir().unwrap();
    let (_, _, state, stop) = start_async(
        data.path().into(),
        renderer.path().into(),
        Some(format!("http://{addr}")),
        None,
    )
    .await
    .unwrap();
    let scope = json!({"profileId": state.active_profile_id()});
    dispatch_ipc(
        &state,
        "preferences:set-scoped",
        &[scope, json!("folderOrder"), json!(["Local"])],
    )
    .await
    .unwrap();
    let mut pushes = state.event_tx.subscribe();
    let boot = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    assert_eq!(boot["folderOrder"], json!(["Local"]));
    assert_eq!(boot["sharedFolderOrder"], false);
    tokio::time::timeout(Duration::from_secs(5), async {
        for expected in [json!([]), json!(["Shared"])] {
            loop {
                let event = pushes.recv().await.unwrap();
                if event.name == "server:folder-order" {
                    assert_eq!(event.payload["profileId"], boot["activeProfileId"]);
                    assert_eq!(
                        event.payload["profileGeneration"],
                        boot["profileGeneration"]
                    );
                    assert_eq!(event.payload["folderOrder"], expected);
                    assert_eq!(event.payload["sharedFolderOrder"], true);
                    break;
                }
            }
        }
    })
    .await
    .expect("the desktop host must forward both shared orders");
    *order.write().unwrap() = json!([]);
    let empty = dispatch_ipc(&state, "app:bootstrap", &[]).await.unwrap();
    assert_eq!(empty["folderOrder"], json!([]));
    assert_eq!(empty["sharedFolderOrder"], true);
    state.shutdown();
    let _ = stop.send(());
    task.abort();
}
