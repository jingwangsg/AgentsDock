use agentsdock_desktop_host::{ipc::dispatch_ipc, start_async};
use agentsdock_server_rs::files_api::serve_file_path;
use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::IntoResponse;
use axum::{routing::get, Router};
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;
use tokio::net::TcpListener;

async fn assert_range(response: reqwest::Response, file: &[u8], start: usize, end: usize) {
    assert_eq!(response.status(), 206);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    assert_eq!(headers[header::ACCEPT_RANGES], "bytes");
    assert_eq!(
        headers[header::CONTENT_RANGE],
        format!("bytes {start}-{end}/{}", file.len())
    );
    assert_eq!(response.content_length(), Some((end - start + 1) as u64));
    assert_eq!(response.bytes().await.unwrap().as_ref(), &file[start..=end]);
}

#[tokio::test]
async fn webkit_video_probes_share_bounded_reads_without_changing_range_responses() {
    let dir = tempfile::tempdir().unwrap();
    let file: Vec<_> = (0..2_159_822).map(|i| (i % 251) as u8).collect();
    let path = dir.path().join("clip.mp4");
    std::fs::write(&path, &file).unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let captured = reads.clone();
    let hub = Router::new().route(
        "/api/remote/one/api/sessions/:sid/files/:fid",
        get(
            move |Path((sid, fid)): Path<(String, String)>, method: Method, headers: HeaderMap| {
                let path = path.clone();
                let captured = captured.clone();
                async move {
                    if headers[header::AUTHORIZATION] != "Bearer test" {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if sid != "chat" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let mut response =
                        serve_file_path(&path, "clip.mp4", "video/mp4", &headers, method == Method::HEAD, true).await;
                    if fid == "private" {
                        response
                            .headers_mut()
                            .insert(header::CACHE_CONTROL, HeaderValue::from_static("immutable, no-store"));
                    }
                    if fid == "wrong-offset" {
                        response
                            .headers_mut()
                            .insert(header::CONTENT_RANGE, HeaderValue::from_static("bytes 1-65536/2159822"));
                    }
                    if response.status() == StatusCode::PARTIAL_CONTENT {
                        let length = response.headers()[header::CONTENT_LENGTH].to_str().unwrap();
                        captured.lock().push(length.parse::<usize>().unwrap());
                    }
                    response
                }
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });
    let (port, token, state, shutdown) = start_async(
        dir.path().join("profile"),
        dir.path().join("renderer"),
        Some(format!("http://{addr}/api/remote/one")),
        Some("test".into()),
    )
    .await
    .unwrap();
    let pid = state.active_profile_id();
    let base = format!("http://127.0.0.1:{port}/__bridge/media/file/{pid}");
    let client = reqwest::Client::new();
    let get = |suffix: &str, range: &str| {
        client
            .get(format!("{base}/{suffix}"))
            .header("X-AgentsDock-Bridge-Token", &token)
            .header(header::RANGE, range)
            .send()
    };
    let clip = "1/chat/clip";
    // WebKit starts both the visible thumbnail and the dialog, then reads MP4 atoms individually.
    let (thumbnail, preview) = tokio::join!(get(clip, "bytes=0-1"), get(clip, "bytes=0-1"));
    for result in [thumbnail, preview] {
        assert_range(result.unwrap(), &file, 0, 1).await;
    }
    for (start, end) in [
        (0, 7),
        (28, 35),
        (36, 43),
        (2_158_865, 2_158_872),
        (2_158_873, 2_158_880),
        (8, 27),
    ] {
        let response = get(clip, &format!("bytes={start}-{end}")).await.unwrap();
        assert_range(response, &file, start, end).await;
    }
    assert_eq!(reads.lock().len(), 2, "one upstream read per metadata region");
    assert!(
        reads.lock().iter().sum::<usize>() < file.len() / 4,
        "thumbnails must not fetch the whole video"
    );

    assert_range(
        get(clip, "bytes=2159780-2159900").await.unwrap(),
        &file,
        2_159_780,
        file.len() - 1,
    )
    .await;
    let past_end = get(clip, "bytes=2159822-2159830").await.unwrap();
    assert_eq!(past_end.status(), 416);
    assert_eq!(
        past_end.headers()[header::CONTENT_RANGE],
        format!("bytes */{}", file.len())
    );
    assert_eq!(past_end.content_length(), Some(0));
    assert_range(
        get(clip, "bytes=-7").await.unwrap(),
        &file,
        file.len() - 7,
        file.len() - 1,
    )
    .await;
    reads.lock().clear();
    for (start, end) in [
        (44, 255_935),
        (255_936, 448_749),
        (1_007_000, 1_058_730),
        (1_058_731, 1_110_901),
        (1_110_902, 1_162_445),
    ] {
        let response = get(clip, &format!("bytes={start}-{end}")).await.unwrap();
        assert_range(response, &file, start, end).await;
    }
    assert!(
        reads.lock().len() <= 2,
        "consecutive video frames must not cost one round trip each"
    );

    let untrusted = client.get(format!("{base}/{clip}")).header(header::RANGE, "bytes=0-1");
    assert_eq!(untrusted.send().await.unwrap().status(), 401);
    assert_eq!(get("1/other/clip", "bytes=0-1").await.unwrap().status(), 404);
    assert_eq!(get("1/chat/wrong-offset", "bytes=0-1").await.unwrap().status(), 502);
    assert_eq!(get(clip, "bytes=+0-1").await.unwrap().status(), 416);
    reads.lock().clear();
    for url in ["2/chat/clip", "1/chat/private", "1/chat/private"] {
        assert_range(get(url, "bytes=0-1").await.unwrap(), &file, 0, 1).await;
    }
    assert_eq!(reads.lock().len(), 3);
    state.copy_hub_token_to_remotes(&format!("http://{addr}"), "rotated");
    assert_eq!(get(clip, "bytes=0-1").await.unwrap().status(), 401);
    state
        .upsert_profile(Some(&pid), &json!({"accessToken": "test"}), false)
        .unwrap();
    assert_range(get(clip, "bytes=0-1").await.unwrap(), &file, 0, 1).await;
    assert_eq!(reads.lock().len(), 4, "profile edits must evict earlier media");
    shutdown.send(()).unwrap();
    server.abort();
}

#[tokio::test]
async fn attachment_previews_share_complete_reads_and_bound_text_without_caching_live_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample");
    let text_limit = 2 * 1024 * 1024;
    std::fs::write(&path, vec![b'x'; text_limit + 40]).unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let captured = reads.clone();
    let hub = Router::new().route(
        "/api/sessions/:sid/files/:fid",
        get(
            move |Path((sid, fid)): Path<(String, String)>, method: Method, headers: HeaderMap| {
                let path = path.clone();
                let captured = captured.clone();
                async move {
                    if headers[header::AUTHORIZATION] != "Bearer test" {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    captured.lock().push((fid.clone(), headers.get(header::RANGE).cloned()));
                    if sid != "chat" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    let mut response = serve_file_path(
                        &path,
                        &fid,
                        if fid.ends_with(".pdf") { "application/pdf" } else { "image/png" },
                        &headers,
                        method == Method::HEAD,
                        fid != "mutable",
                    )
                    .await;
                    if fid == "private" {
                        response.headers_mut().append(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    }
                    response
                }
            },
        ),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });
    let (port, token, state, shutdown) = start_async(
        dir.path().join("profile"),
        dir.path().join("renderer"),
        Some(format!("http://{addr}")),
        Some("test".into()),
    )
    .await
    .unwrap();
    let pid = state.active_profile_id();
    let base = format!("http://127.0.0.1:{port}/__bridge/media/file/{pid}");
    let client = reqwest::Client::new();
    let get = |suffix: &str| {
        client
            .get(format!("{base}/{suffix}"))
            .header("X-AgentsDock-Bridge-Token", &token)
            .send()
    };
    let image = "1/chat/plot.png";
    let (tile, dialog) = tokio::join!(get(image), get(image));
    for response in [tile, dialog, get(image).await] {
        let response = response.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
        assert_eq!(response.bytes().await.unwrap().len(), text_limit + 40);
    }
    assert_eq!(reads.lock().len(), 1, "one GET for grid, dialog and reopen");
    for _ in 0..2 {
        assert_eq!(get("1/chat/report.pdf").await.unwrap().status(), 200);
    }
    assert_eq!(reads.lock().len(), 2);
    assert_eq!(get("1/other/plot.png").await.unwrap().status(), 404);
    assert_eq!(get("2/chat/plot.png").await.unwrap().status(), 200);
    assert_eq!(client.get(format!("{base}/{image}")).send().await.unwrap().status(), 401);
    for id in ["private", "mutable"] {
        for _ in 0..2 {
            assert_eq!(get(&format!("1/chat/{id}")).await.unwrap().status(), 200);
        }
    }
    assert_eq!(reads.lock().len(), 8, "isolate chats, generations and non-cacheable files");
    reads.lock().clear();
    let args = [json!("chat"), json!({"id": "log", "filename": "log.txt", "size": text_limit + 40})];
    for _ in 0..2 {
        let preview = dispatch_ipc(&state, "files:read-text", &args).await.unwrap();
        assert_eq!(preview["size"], text_limit + 40);
        assert_eq!(preview["content"].as_str().unwrap().len(), text_limit);
        assert_eq!(preview["truncated"], true);
    }
    assert_eq!(*reads.lock(), vec![("log".to_owned(), Some(HeaderValue::from_static("bytes=0-2097151")))]);
    state.upsert_profile(Some(&pid), &json!({"accessToken": "rotated"}), false).unwrap();
    assert_eq!(get(image).await.unwrap().status(), 401);
    shutdown.send(()).unwrap();
    server.abort();
}

#[tokio::test]
async fn relaunch_reuses_only_complete_immutable_previews_for_the_same_authority() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.png");
    let size = 9 * 1024 * 1024;
    std::fs::write(&path, vec![b'x'; size]).unwrap();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let captured = reads.clone();
    let hub = Router::new().route(
        "/api/sessions/chat/files/:fid",
        get(move |Path(fid): Path<String>, headers: HeaderMap| {
            let path = path.clone();
            captured.lock().push(fid.clone());
            async move {
                if headers[header::AUTHORIZATION] != "Bearer test" {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                let mut response = serve_file_path(&path, &fid, "image/png", &headers, false, true).await;
                if fid == "private" {
                    response.headers_mut().append(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                }
                response
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, hub).await.unwrap() });
    let client = reqwest::Client::new();
    for (server_id, token, expected) in [
        ("one", "test", vec!["large", "video", "log", "private"]),
        ("one", "test", vec!["private"]),
        ("two", "test", vec!["large", "video", "log", "private"]),
        ("two", "changed", vec!["large"]),
    ] {
        let (port, bridge, state, shutdown) = start_async(
            dir.path().join("profile"),
            dir.path().join("renderer"),
            Some(format!("http://{addr}")),
            Some(token.into()),
        )
        .await
        .unwrap();
        let pid = state.active_profile_id();
        state.set_runtime_health(&pid, json!({"server_identity": server_id}));
        let get = |id: &str| {
            client
                .get(format!("http://127.0.0.1:{port}/__bridge/media/file/{pid}/1/chat/{id}"))
                .header("X-AgentsDock-Bridge-Token", &bridge)
        };
        let image = get("large").send().await.unwrap();
        if token == "test" {
            assert_eq!(image.headers()[header::CONTENT_TYPE], "image/png");
            assert_eq!(image.bytes().await.unwrap().len(), size);
            let range = get("video").header(header::RANGE, "bytes=8-11").send().await.unwrap();
            assert_eq!(range.status(), 206);
            assert_eq!(range.headers()[header::CONTENT_RANGE], format!("bytes 8-11/{size}"));
            assert_eq!(range.bytes().await.unwrap().as_ref(), b"xxxx");
            let args = [json!("chat"), json!({"id":"log", "size":size})];
            let text = dispatch_ipc(&state, "files:read-text", &args).await.unwrap();
            assert_eq!(text["size"], size);
            assert_eq!(text["truncated"], true);
            assert_eq!(get("private").header(header::RANGE, "bytes=0-1").send().await.unwrap().status(), 206);
        } else {
            assert_eq!(image.status(), 401);
        }
        assert_eq!(std::mem::take(&mut *reads.lock()), expected);
        shutdown.send(()).unwrap();
    }
    server.abort();
}
