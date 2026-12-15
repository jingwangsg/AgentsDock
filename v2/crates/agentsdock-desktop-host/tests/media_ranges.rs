use agentsdock_desktop_host::start_async;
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
