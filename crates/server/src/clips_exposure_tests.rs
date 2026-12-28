//! Clips are this PC's own: a device on the network holding a paired session can't reach them,
//! and a clip served with the session in its address is never kept by a cache.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use reqwest::StatusCode;
use serde_json::Value;
use tower::ServiceExt;

use super::*;

async fn rig() -> (Router, Arc<Sessions>, ferrocast_engine::Engine, tempfile::TempDir, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let clips = tempfile::tempdir().unwrap();
    let engine = ferrocast_engine::Engine::start_with_memory_secrets(data.path()).await.unwrap();
    engine.set_clips_folder_for_test(Some(clips.path().to_path_buf()));
    let sessions = Arc::new(Sessions::new());
    let app = router(AppState {
        engine: engine.clone(),
        sessions: sessions.clone(),
        guard: auth::Guard { port: 47820, lan: true, dev_origins: vec![] },
        api_limiter: crate::rate_limit::ApiKeyRateLimiter::default(),
    });
    (app, sessions, engine, data, clips)
}

fn call(
    app: &Router,
    method: &str,
    uri: &str,
    peer: &str,
    token: &str,
) -> impl std::future::Future<Output = axum::http::Response<Body>> {
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "192.168.1.9:47820")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
    let app = app.clone();
    async move { app.oneshot(req).await.unwrap() }
}

#[tokio::test]
async fn a_device_on_the_network_cannot_reach_the_clips() {
    let (app, sessions, engine, _d, clips) = rig().await;
    std::fs::write(clips.path().join("Game.mp4"), b"video").unwrap();
    let code = sessions.new_code();
    let paired = sessions.pair(&code).unwrap_or_else(|_| panic!("pairing"));
    let routes =
        [("GET", "/api/v1/clips"), ("DELETE", "/api/v1/clips/Game.mp4"), ("GET", "/api/v1/clips/Game.mp4/file")];
    for (m, p) in routes {
        let r = call(&app, m, p, "192.168.1.20:50000", &paired).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{m} {p} from the network");
    }
    assert!(clips.path().join("Game.mp4").exists(), "the clip was taken by the network call");
    // From this PC the same calls get through.
    for (m, p) in routes {
        let r = call(&app, m, p, "127.0.0.1:50000", &paired).await;
        assert_ne!(r.status(), StatusCode::FORBIDDEN, "{m} {p} from this PC");
    }
    engine.shutdown();
}

#[tokio::test]
async fn a_clip_file_is_never_cached() {
    let (app, sessions, engine, _d, clips) = rig().await;
    std::fs::write(clips.path().join("Game.mp4"), b"video bytes").unwrap();
    let r = call(&app, "GET", "/api/v1/clips/Game.mp4/file", "127.0.0.1:50000", sessions.desktop_token()).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers().get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    engine.shutdown();
}

#[tokio::test]
async fn a_device_on_the_network_cannot_reach_the_reels() {
    let (app, sessions, _engine, _d, _clips) = rig().await;
    let code = sessions.new_code();
    let paired = sessions.pair(&code).unwrap_or_else(|_| panic!("pairing"));
    for (m, p) in [
        ("GET", "/api/v1/reels"),
        ("POST", "/api/v1/reels"),
        ("POST", "/api/v1/reels/find"),
        ("GET", "/api/v1/reels/abc"),
        ("DELETE", "/api/v1/reels/abc"),
        ("GET", "/api/v1/reels/abc/proxy/main"),
        ("GET", "/api/v1/reels/media"),
        ("POST", "/api/v1/reels/media"),
        ("GET", "/api/v1/reels/media/a.png"),
        ("DELETE", "/api/v1/reels/media/a.png"),
        ("POST", "/api/v1/clips/a.mp4/show"),
        ("POST", "/api/v1/reels/packs/essentials"),
        ("GET", "/api/v1/reels/packs/essentials/file/fonts/a.ttf"),
        ("PUT", "/api/v1/reels/styles"),
    ] {
        let r = call(&app, m, p, "192.168.1.20:50000", &paired).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{m} {p} from the network");
    }
}

/// A file goes in, comes back by range with locked-down headers, and nothing half-made is left.
#[tokio::test]
async fn an_added_file_is_checked_and_served_safely() {
    let (app, sessions, _engine, data, _clips) = rig().await;
    let token = sessions.pair(&sessions.new_code()).unwrap_or_else(|_| panic!("pairing"));
    let send = |bytes: &[u8], name: &str| {
        let mut body =
            format!("--b\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n").into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n--b--\r\n");
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/reels/media")
            .header("host", "127.0.0.1:47820")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "multipart/form-data; boundary=b")
            .body(Body::from(body))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo("127.0.0.1:50000".parse::<std::net::SocketAddr>().unwrap()));
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap() }
    };
    let page = send(b"<html><script>alert(1)</script></html>", "cat.png").await;
    assert!(page.status().is_client_error(), "a page named .png was taken: {}", page.status());

    // A font needs no FFmpeg to be read.
    let font = include_bytes!("../../engine/assets/reels/Anton.ttf");
    let r = send(font, "../../My Anton.ttf").await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let made: Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 65536).await.unwrap()).unwrap();
    let id = made["id"].as_str().unwrap();
    assert!(!id.contains('/') && !id.contains(".."), "{id}");
    let got = call_here(&app, "GET", &format!("/api/v1/reels/media/{id}"), &token).await;
    assert_eq!(got.status(), StatusCode::OK);
    assert_eq!(got.headers()["x-content-type-options"], "nosniff");
    assert!(got.headers()["content-security-policy"].to_str().unwrap().contains("sandbox"));
    assert_eq!(got.headers()["content-type"], "font/ttf");
    let tmp: Vec<_> = std::fs::read_dir(data.path().join("tmp")).unwrap().flatten().map(|f| f.path()).collect();
    assert!(tmp.is_empty(), "left behind: {tmp:?}");

    for bad in
        ["/api/v1/reels/media/..%2F..%2Fferrocast.db", "/api/v1/reels/packs/essentials/file/..%2F..%2Fferrocast.db"]
    {
        let r = call_here(&app, "GET", bad, &token).await;
        assert!(r.status().is_client_error(), "{bad}: {}", r.status());
    }
}

async fn call_here(app: &Router, method: &str, uri: &str, token: &str) -> axum::http::Response<Body> {
    let mut req = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:47820")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo("127.0.0.1:50000".parse::<std::net::SocketAddr>().unwrap()));
    app.clone().oneshot(req).await.unwrap()
}
