//! Sponsor Desk routes (`/api/v1/sponsors*`, Part 1).
//!
//! Managed strictly on this streaming PC (`at_this_pc` denies remote principals and non-loopback
//! LAN addresses; `remote_scope` leaves every Sponsor route outside all API key allowlists).

use std::net::{IpAddr, SocketAddr};

use axum::body::{Body as AxumBody, to_bytes};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use ferrocast_engine::{MAX_SPONSOR_IMAGE_BYTES, SponsorInput};
use serde_json::{Value, json};

use crate::AppState;
use crate::error::{ApiError, ApiResult};
use crate::extract::Body;
use crate::remote::RemotePrincipal;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/sponsors", get(list).post(create))
        .route("/sponsors/hide", post(hide))
        .route("/sponsors/reports", get(list_reports))
        .route("/sponsors/reports/{session_id}/{sponsor_id}", get(download_report))
        .route("/sponsors/{id}", put(update).delete(delete))
        .route("/sponsors/{id}/image", get(get_image))
        .route("/sponsors/{id}/show", post(show))
}

pub(crate) fn uploads() -> Router<AppState> {
    Router::new().route("/sponsors/{id}/image", put(upload_image)).layer(axum::extract::DefaultBodyLimit::disable())
}

fn check_at_this_pc(
    connect: &Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: &Option<Extension<RemotePrincipal>>,
    require_connect: bool,
) -> ApiResult<()> {
    if let Some(Extension(principal)) = remote {
        return Err(crate::remote::not_allowed(principal.role));
    }
    let loopback = |ip: IpAddr| match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    };
    let forbidden = match connect {
        Some(Extension(ConnectInfo(addr))) => !loopback(addr.ip()),
        None => require_connect,
    };
    if forbidden {
        return Err(ApiError::forbidden("Sponsor Desk is managed on this computer only.")
            .hint("Open Ferrocast on the streaming PC to manage sponsors or reports."));
    }
    Ok(())
}

fn at_this_pc(
    connect: &Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: &Option<Extension<RemotePrincipal>>,
) -> ApiResult<()> {
    check_at_this_pc(connect, remote, !cfg!(test))
}

async fn list(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    Ok(Json(json!(app.engine.sponsors_state())))
}

async fn create(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Body(input): Body<SponsorInput>,
) -> ApiResult<impl IntoResponse> {
    at_this_pc(&connect, &remote)?;
    let created = app.engine.sponsor_create(input).await?;
    Ok((StatusCode::CREATED, Json(json!(created))))
}

async fn update(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path(id): Path<String>,
    Body(input): Body<SponsorInput>,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    let updated = app.engine.sponsor_update(&id, input).await?;
    Ok(Json(json!(updated)))
}

async fn delete(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    at_this_pc(&connect, &remote)?;
    app.engine.sponsor_delete(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn upload_image(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: AxumBody,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    if let Some(len) =
        headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<usize>().ok())
        && len > MAX_SPONSOR_IMAGE_BYTES
    {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "Sponsor picture is over the 10 MB limit.",
        )
        .hint("Shrink the picture below 10 MB and upload again."));
    }
    let bytes = to_bytes(body, MAX_SPONSOR_IMAGE_BYTES).await.map_err(|_| {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", "Sponsor picture is over the 10 MB limit.")
            .hint("Shrink the picture below 10 MB and upload again.")
    })?;
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let updated = app.engine.sponsor_save_image(&id, content_type, bytes.to_vec()).await?;
    Ok(Json(json!(updated)))
}

async fn get_image(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    at_this_pc(&connect, &remote)?;
    let (mime, bytes) = app.engine.sponsor_image(&id).await?;
    let mut res = (StatusCode::OK, bytes).into_response();
    if let Ok(ct) = HeaderValue::from_str(&mime) {
        res.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; sandbox"));
    res.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok(res)
}

async fn show(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    let view = app.engine.sponsor_show(&id).await?;
    Ok(Json(json!(view)))
}

async fn hide(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    let view = app.engine.sponsor_hide().await?;
    Ok(Json(json!(view)))
}

async fn list_reports(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
) -> ApiResult<Json<Value>> {
    at_this_pc(&connect, &remote)?;
    let reports = app.engine.sponsor_reports().await?;
    Ok(Json(json!(reports)))
}

async fn download_report(
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    remote: Option<Extension<RemotePrincipal>>,
    State(app): State<AppState>,
    Path((session_id, sponsor_id)): Path<(String, String)>,
) -> ApiResult<impl IntoResponse> {
    at_this_pc(&connect, &remote)?;
    let (filename, html) = app.engine.sponsor_report_html(&session_id, &sponsor_id).await?;
    let mut res = (StatusCode::OK, html).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        res.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    res.headers_mut().insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    res.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; img-src data:; style-src 'unsafe-inline'"),
    );
    res.headers_mut().insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok(res)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, header};
    use ferrocast_core::api_keys::ApiKeyScope;
    use ferrocast_engine::studio_host::{SponsorLayerSpec, StudioHost, StudioSettings, StudioStatus};
    use ferrocast_engine::{Engine, RemoteRequest};
    use ferrocast_secrets::MemorySecrets;
    use ferrocast_store::repo::sponsors::{self as store_sponsors, PlatformViewerSample, ShowingCheckpoint};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::auth::{Guard, Sessions};
    use crate::rate_limit::ApiKeyRateLimiter;
    use crate::routes::remote_scope::{self, Role};
    use crate::{AppState, remote, router};

    #[derive(Debug, Default)]
    struct FakeOwnStudio {
        running: bool,
        layers: Mutex<Vec<Option<SponsorLayerSpec>>>,
        oops_cov: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl StudioHost for FakeOwnStudio {
        async fn status(&self) -> StudioStatus {
            StudioStatus {
                available: true,
                running: self.running,
                renderer: Some("ferrocast".into()),
                ..Default::default()
            }
        }
        async fn start(&self) -> Result<StudioStatus, String> {
            Ok(self.status().await)
        }
        async fn stop(&self) -> Result<StudioStatus, String> {
            Ok(self.status().await)
        }
        async fn kinds(&self) -> Result<Value, String> {
            Ok(json!([]))
        }
        async fn options(&self, _kind: String) -> Result<Value, String> {
            Ok(json!([]))
        }
        async fn preview(&self, _rect: Option<ferrocast_engine::studio_host::PreviewRect>) -> Result<(), String> {
            Ok(())
        }
        async fn defaults(&self, _kind: String) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn act(&self, _act: ferrocast_engine::studio_host::StudioAct) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn settings(&self) -> StudioSettings {
            StudioSettings::default()
        }
        async fn set_settings(&self, _s: StudioSettings) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn stats(&self) -> Result<Value, String> {
            Ok(Value::Null)
        }
        async fn record(&self, _on: bool) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn record_pause(&self, _on: bool) -> Result<(), String> {
            Ok(())
        }
        async fn monitoring(&self) -> Result<Value, String> {
            Ok(json!({ "devices": [] }))
        }
        async fn stream_start(
            &self,
            _server: String,
            _key: String,
            _tracks: Vec<(u32, u32, u32)>,
        ) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn stream_stop(&self) -> Result<(), String> {
            Ok(())
        }
        async fn stream_stats(&self) -> Result<Value, String> {
            Ok(Value::Null)
        }
        async fn obs_collections(&self) -> Result<Value, String> {
            Ok(json!([]))
        }
        async fn import_obs(&self, _id: String) -> Result<Value, String> {
            Ok(json!({}))
        }
        fn oops_covering(&self) -> bool {
            self.oops_cov.load(std::sync::atomic::Ordering::Acquire)
        }
        async fn set_sponsor_layer(&self, layer: Option<SponsorLayerSpec>) -> Result<(), String> {
            self.layers.lock().unwrap().push(layer);
            Ok(())
        }
        async fn sponsor_screenshot_jpeg(&self) -> Result<Vec<u8>, String> {
            Ok(b"\xff\xd8\xff\xe0fake-program-shot".to_vec())
        }
    }

    async fn setup() -> (tempfile::TempDir, Engine, Arc<Sessions>, Router) {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        let sessions = Arc::new(Sessions::new());
        let state = AppState {
            engine: engine.clone(),
            sessions: sessions.clone(),
            guard: Guard { port: 47820, lan: false, dev_origins: Vec::new() },
            api_limiter: ApiKeyRateLimiter::default(),
        };
        let app = router(state);
        (dir, engine, sessions, app)
    }

    async fn req_raw(
        app: &Router,
        token: &str,
        method: Method,
        path: &str,
        ct: Option<&str>,
        body: Vec<u8>,
        remote_ip: Option<IpAddr>,
    ) -> (u16, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header(header::HOST, "127.0.0.1:47820")
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        if let Some(c) = ct {
            builder = builder.header(header::CONTENT_TYPE, c);
        }
        let mut req = builder.body(AxumBody::from(body)).unwrap();
        if let Some(ip) = remote_ip {
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new(ip, 55555)));
        }
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), 20 * 1024 * 1024).await.unwrap().to_vec();
        (status, headers, bytes)
    }

    async fn req_json(app: &Router, token: &str, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let (ct, bytes) = match body {
            Some(v) => (Some("application/json"), serde_json::to_vec(&v).unwrap()),
            None => (None, Vec::new()),
        };
        let (status, _, out) = req_raw(app, token, method, path, ct, bytes, None).await;
        let v = if out.is_empty() { Value::Null } else { serde_json::from_slice(&out).unwrap_or(Value::Null) };
        (status, v)
    }

    fn sample_png() -> Vec<u8> {
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 31,
            21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 191, 79, 227, 63, 0, 7, 138, 2, 229, 50, 95,
            22, 191, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ]
    }

    #[tokio::test]
    async fn crud_validation_image_upload_and_obs_mode_not_ready() {
        let (_dir, _engine, sessions, app) = setup().await;
        let tok = sessions.desktop_token().to_string();

        // Empty list initially.
        let (st, v) = req_json(&app, &tok, Method::GET, "/sponsors", None).await;
        assert_eq!(st, 200);
        assert_eq!(v["sponsors"], json!([]));

        // Validation errors get 400 invalid_input and plain one-sentence message.
        for bad in [
            json!({ "name": "   " }),
            json!({ "name": "a".repeat(61) }),
            json!({ "name": "Ok\nCtrl" }),
            json!({ "name": "Acme", "label": "free_text" }),
            json!({ "name": "Acme", "language": "xx" }),
            json!({ "name": "Acme", "position": "center" }),
            json!({ "name": "Acme", "size": "huge" }),
            json!({ "name": "Acme", "every_min": 4 }),
            json!({ "name": "Acme", "every_min": 181 }),
            json!({ "name": "Acme", "show_s": 4 }),
            json!({ "name": "Acme", "show_s": 121 }),
        ] {
            let (st, err) = req_json(&app, &tok, Method::POST, "/sponsors", Some(bad)).await;
            assert_eq!(st, 400, "{err}");
            assert_eq!(err["error"]["code"], "invalid_input");
        }

        // Valid create returns 201.
        let (st, created) = req_json(
            &app,
            &tok,
            Method::POST,
            "/sponsors",
            Some(json!({
                "name": "Acme Fuel",
                "label": "paid_partnership",
                "language": "fr",
                "position": "top_left",
                "size": "large",
                "every_min": 15,
                "show_s": 25,
                "enabled": true
            })),
        )
        .await;
        assert_eq!(st, 201, "{created}");
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["has_image"], false);
        assert_eq!(created["image_version"], 0);
        assert_eq!(created["place"], Value::Null);

        // Dragged by hand: kept as it is, and brought inside when it was let go outside.
        let put = |place: Value| json!({ "name": "Acme Fuel", "place": place });
        let path = format!("/sponsors/{id}");
        for (sent, kept) in [
            (json!({ "x": 0.25, "y": 0.1, "w": 0.3 }), json!({ "x": 0.25, "y": 0.1, "w": 0.3 })),
            (json!({ "x": 3, "y": -1, "w": 9 }), json!({ "x": 0.4, "y": 0.0, "w": 0.6 })),
        ] {
            let (st, saved) = req_json(&app, &tok, Method::PUT, &path, Some(put(sent))).await;
            assert_eq!((st, &saved["place"]), (200, &kept));
            let (_, list) = req_json(&app, &tok, Method::GET, "/sponsors", None).await;
            assert_eq!(list["sponsors"][0]["place"], kept);
        }
        let (st, _) = req_json(&app, &tok, Method::PUT, &path, Some(put(json!({ "x": "left" })))).await;
        assert!((400..500).contains(&st), "{st}");
        let (st, _) = req_json(&app, &tok, Method::PUT, &path, Some(put(Value::Null))).await;
        let (_, list) = req_json(&app, &tok, Method::GET, "/sponsors", None).await;
        assert_eq!((st, &list["sponsors"][0]["name"]), (200, &json!("Acme Fuel")));
        assert_eq!(list["sponsors"][0]["place"], Value::Null, "back in its corner");

        // OBS mode (no own Studio host attached): showing answers 409 not_ready!
        let (st, err) = req_json(&app, &tok, Method::POST, &format!("/sponsors/{id}/show"), Some(json!({}))).await;
        assert_eq!((st, err["error"]["code"].as_str()), (409, Some("not_ready")));

        // Image upload errors: 413 oversize, 415 unsupported, 422 corrupt.
        let big = vec![0u8; ferrocast_engine::MAX_SPONSOR_IMAGE_BYTES + 1];
        let (st, _, raw) =
            req_raw(&app, &tok, Method::PUT, &format!("/sponsors/{id}/image"), Some("image/png"), big, None).await;
        let err: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!((st, err["error"]["code"].as_str()), (413, Some("too_large")));

        let (st, _, raw) = req_raw(
            &app,
            &tok,
            Method::PUT,
            &format!("/sponsors/{id}/image"),
            Some("image/gif"),
            b"GIF89a...".to_vec(),
            None,
        )
        .await;
        let err: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!((st, err["error"]["code"].as_str()), (415, Some("unsupported_type")));

        let (st, _, raw) = req_raw(
            &app,
            &tok,
            Method::PUT,
            &format!("/sponsors/{id}/image"),
            Some("image/png"),
            b"\x89PNG\r\n\x1a\nbroken".to_vec(),
            None,
        )
        .await;
        let err: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!((st, err["error"]["code"].as_str()), (422, Some("image_unreadable")));

        // Valid PNG upload succeeds and bumps image_version; GET serves it with nosniff.
        let png = sample_png();
        let (st, _, raw) =
            req_raw(&app, &tok, Method::PUT, &format!("/sponsors/{id}/image"), Some("image/png"), png.clone(), None)
                .await;
        let uploaded: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(st, 200, "{uploaded}");
        assert_eq!(uploaded["has_image"], true);
        assert_eq!(uploaded["image_version"], 1);

        let (st, hdrs, img_bytes) =
            req_raw(&app, &tok, Method::GET, &format!("/sponsors/{id}/image"), None, Vec::new(), None).await;
        assert_eq!(st, 200);
        assert_eq!(img_bytes, png);
        assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(hdrs.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");

        // Enforce MAX_SPONSORS = 20 limit cleanly.
        for i in 1..20 {
            let (st, _) =
                req_json(&app, &tok, Method::POST, "/sponsors", Some(json!({ "name": format!("Sponsor {i}") }))).await;
            assert_eq!(st, 201);
        }
        let (st, err) = req_json(&app, &tok, Method::POST, "/sponsors", Some(json!({ "name": "Sponsor 21" }))).await;
        assert_eq!((st, err["error"]["code"].as_str()), (409, Some("limit_reached")));

        // DELETE removes sponsor and returns 204.
        let (st, _) = req_json(&app, &tok, Method::DELETE, &format!("/sponsors/{id}"), None).await;
        assert_eq!(st, 204);
    }

    #[tokio::test]
    async fn studio_show_hide_live_frame_and_html_report_download() {
        let (_dir, engine, sessions, app) = setup().await;
        let tok = sessions.desktop_token().to_string();
        let studio = Arc::new(FakeOwnStudio { running: true, ..Default::default() });
        engine.set_studio_host(studio.clone());

        let (st, created) = req_json(
            &app,
            &tok,
            Method::POST,
            "/sponsors",
            Some(json!({ "name": "Brand <One> & Co", "label": "ad", "language": "de", "show_s": 20 })),
        )
        .await;
        assert_eq!(st, 201);
        let id = created["id"].as_str().unwrap().to_string();

        // Studio running without image -> 409 not_ready.
        let (st, err) = req_json(&app, &tok, Method::POST, &format!("/sponsors/{id}/show"), Some(json!({}))).await;
        assert_eq!((st, err["error"]["code"].as_str()), (409, Some("not_ready")));

        // Upload image -> show succeeds, sets studio layer with German "Werbung", emits live frame!
        let mut live_rx = engine.subscribe_live();
        let (st, _, _) =
            req_raw(&app, &tok, Method::PUT, &format!("/sponsors/{id}/image"), Some("image/png"), sample_png(), None)
                .await;
        assert_eq!(st, 200);

        let (st, state) = req_json(&app, &tok, Method::POST, &format!("/sponsors/{id}/show"), Some(json!({}))).await;
        assert_eq!(st, 200);
        assert_eq!(state["showing"]["id"], id);
        {
            let layers = studio.layers.lock().unwrap();
            let last = layers.last().unwrap().as_ref().unwrap();
            assert_eq!(last.disclosure_label, "Werbung");
        }

        // Verify "sponsors" live frame arrived.
        let mut saw_show_frame = false;
        while let Ok(frame) = live_rx.try_recv() {
            if frame.text.contains("\"type\":\"sponsors\"") && frame.text.contains(&format!("\"id\":\"{id}\"")) {
                saw_show_frame = true;
            }
        }
        assert!(saw_show_frame, "sponsors live frame must emit on show");

        // Hide clears studio layer immediately and emits updated live frame.
        let (st, hidden) = req_json(&app, &tok, Method::POST, "/sponsors/hide", Some(json!({}))).await;
        assert_eq!(st, 200);
        assert!(hidden["showing"].is_null());
        assert!(studio.layers.lock().unwrap().last().unwrap().is_none());

        // Populate a session report with screenshot and verify list + HTML download.
        let mut secs = BTreeMap::new();
        secs.insert("twitch".to_string(), 60);
        let mut viewers = BTreeMap::new();
        viewers.insert("twitch".to_string(), PlatformViewerSample { sum: 240, samples: 2 });
        let secs_c = secs.clone();
        let viewers_c = viewers.clone();
        let id_c = id.clone();
        engine
            .db(move |s| {
                store_sponsors::upsert_showing(
                    s,
                    &ShowingCheckpoint {
                        id: "sh_r1".into(),
                        session_id: "sess_r1".into(),
                        session_started_at: 1_735_344_000_000,
                        sponsor_id: id_c.clone(),
                        sponsor_name: "Brand <One> & Co".into(),
                        sponsor_label: "ad".into(),
                        sponsor_language: "de".into(),
                        started_at: 1_735_344_010_000,
                        ended_at: Some(1_735_344_070_000),
                        manual: false,
                        planned_s: 20,
                        seconds: secs_c.clone(),
                        viewers: viewers_c.clone(),
                        finalized: true,
                        clear_screenshot: false,
                    },
                )?;
                store_sponsors::save_showing_screenshot(s, "sh_r1", "image/jpeg", b"\xff\xd8\xff\xe0shot")?;
                store_sponsors::upsert_session(
                    s,
                    "sess_r1",
                    &id_c,
                    "Brand <One> & Co",
                    "ad",
                    "de",
                    1_735_344_000_000,
                    Some(1_735_344_900_000),
                    1,
                    2,
                    &secs_c,
                    &viewers_c,
                )
            })
            .await
            .unwrap();

        let (st, reports) = req_json(&app, &tok, Method::GET, "/sponsors/reports", None).await;
        assert_eq!(st, 200);
        assert_eq!(reports.as_array().unwrap().len(), 1);
        assert_eq!(reports[0]["shown"], 1);
        assert_eq!(reports[0]["planned"], 2);
        assert_eq!(reports[0]["seconds"]["twitch"], 60);

        let (st, hdrs, html_bytes) =
            req_raw(&app, &tok, Method::GET, &format!("/sponsors/reports/sess_r1/{id}"), None, Vec::new(), None).await;
        assert_eq!(st, 200);
        assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "text/html; charset=utf-8");
        assert!(
            hdrs.get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("attachment; filename=\"sponsor-report-")
        );
        let html = String::from_utf8(html_bytes).unwrap();
        assert!(html.contains("Brand &lt;One&gt; &amp; Co"));
        assert!(html.contains("Measured by Ferrocast on the streamer&#39;s computer"));
        assert!(html.contains("Reported by Twitch / YouTube / Kick"));
        assert!(html.contains("data:image/jpeg;base64,"));
        assert!(!html.to_ascii_lowercase().contains("verified"));
        assert!(!html.to_ascii_lowercase().contains("guaranteed"));
    }

    #[tokio::test]
    async fn pc_only_blocks_phones_mods_producers_lan_and_api_keys() {
        let (_dir, engine, sessions, app) = setup().await;
        let tok = sessions.desktop_token().to_string();
        let handler = remote::handler(app.clone(), engine.clone(), 47820);

        let endpoints = [
            ("GET", "/api/v1/sponsors", Vec::new()),
            ("POST", "/api/v1/sponsors", br#"{"name":"Acme"}"#.to_vec()),
            ("PUT", "/api/v1/sponsors/s1", br#"{"name":"Acme"}"#.to_vec()),
            ("DELETE", "/api/v1/sponsors/s1", Vec::new()),
            ("PUT", "/api/v1/sponsors/s1/image", sample_png()),
            ("GET", "/api/v1/sponsors/s1/image", Vec::new()),
            ("POST", "/api/v1/sponsors/s1/show", b"{}".to_vec()),
            ("POST", "/api/v1/sponsors/hide", b"{}".to_vec()),
            ("GET", "/api/v1/sponsors/reports", Vec::new()),
            ("GET", "/api/v1/sponsors/reports/s1/sp1", Vec::new()),
        ];

        for role in ["owner", "mod", "producer"] {
            for (method, path, body) in &endpoints {
                let res = handler
                    .handle(RemoteRequest {
                        device_id: "dev-1".into(),
                        role: role.into(),
                        method: (*method).into(),
                        path: (*path).into(),
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: body.clone(),
                    })
                    .await;
                let v: Value = serde_json::from_slice(&res.body).unwrap_or(Value::Null);
                assert_eq!(
                    (res.status, v["error"]["code"].as_str()),
                    (403, Some("not_allowed_for_role")),
                    "role={role} {method} {path}: {v}"
                );
            }
        }

        // Non-loopback LAN client is denied 403 forbidden.
        let (st, _, raw) = req_raw(
            &app,
            &tok,
            Method::GET,
            "/sponsors",
            None,
            Vec::new(),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55))),
        )
        .await;
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!((st, v["error"]["code"].as_str()), (403, Some("forbidden")));

        // API keys with EVERY scope are denied all Sponsor Desk endpoints & live frames.
        for scope in ApiKeyScope::ALL {
            for (method, path, _) in &endpoints {
                let rel = path.strip_prefix("/api/v1").unwrap();
                assert!(
                    !remote_scope::api_key_allowed(&[scope], method, rel),
                    "api key scope {scope:?} must not reach {method} {rel}"
                );
            }
            let sponsor_frame = json!({ "v": 1, "type": "sponsors", "data": {} }).to_string();
            assert!(!remote_scope::api_key_live_frame_allowed(&[scope], &sponsor_frame));
        }

        let sponsor_frame = json!({ "v": 1, "type": "sponsors", "data": {} }).to_string();
        assert!(!remote_scope::live_frame_allowed(Role::Mod, &sponsor_frame));
        assert!(!remote_scope::live_frame_allowed(Role::Producer, &sponsor_frame));
    }

    #[test]
    fn unknown_address_refuses_outside_tests() {
        assert!(
            super::check_at_this_pc(&None, &None, true).is_err(),
            "unknown ConnectInfo must refuse outside #[cfg(test)]"
        );
        let lo = Some(super::Extension(super::ConnectInfo(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 55555))));
        assert!(super::check_at_this_pc(&lo, &None, true).is_ok());
    }
}
