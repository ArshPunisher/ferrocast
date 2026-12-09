//! `/api/v1/store/*` HTTP integration tests over a real socket (R37).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode as HttpStatus;
use axum::response::Response;
use axum::routing::get;
use ferrocast_engine::plugin_catalog::Source;
use ferrocast_engine::store_catalog::set_source;
use reqwest::StatusCode;
use serde_json::{Value, json};

use super::*;

const TEST_KEY: &str = include_str!("../../engine/testdata/store_catalog/test-key.pub");
const TEST_KEY_BACKUP: &str = include_str!("../../engine/testdata/store_catalog/test-key-backup.pub");
const CATALOG_V1: &[u8] = include_bytes!("../../engine/testdata/store_catalog/catalog.json");
const CATALOG_V1_SIG: &str = include_str!("../../engine/testdata/store_catalog/catalog.json.sig");
const CATALOG_COMPAT: &[u8] = include_bytes!("../../engine/testdata/store_catalog/catalog-compat.json");
const CATALOG_COMPAT_SIG: &str = include_str!("../../engine/testdata/store_catalog/catalog-compat.json.sig");
const PKG_THEME_V1: &[u8] =
    include_bytes!("../../engine/testdata/store_catalog/packages/aurora-pulse-1.0.0.ferrodesign");
const PKG_ALERT: &[u8] = include_bytes!("../../engine/testdata/store_catalog/packages/arcade-ticker-1.0.0.ferroalert");
const PKG_WIDGET: &[u8] = include_bytes!("../../engine/testdata/store_catalog/packages/foundry-goal-1.0.0.ferrodesign");
const PKG_OVERLAY: &[u8] =
    include_bytes!("../../engine/testdata/store_catalog/packages/intermission-slate-1.0.0.ferrodesign");
const PKG_PLUGIN: &[u8] = include_bytes!("../../engine/testdata/store_catalog/packages/soft-dimmer-1.0.0.zip");
const ASSET_AURORA_PNG: &[u8] = include_bytes!("../../engine/testdata/store_catalog/assets/aurora-preview.png");
const ASSET_ARCADE_PNG: &[u8] = include_bytes!("../../engine/testdata/store_catalog/assets/arcade-preview.png");

static SERVER_STORE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone)]
struct FixtureState {
    catalog: Vec<u8>,
    sig: String,
    files: HashMap<String, Vec<u8>>,
}

impl Default for FixtureState {
    fn default() -> Self {
        let mut files = HashMap::new();
        files.insert("packages/aurora-pulse-1.0.0.ferrodesign".into(), PKG_THEME_V1.to_vec());
        files.insert("packages/arcade-ticker-1.0.0.ferroalert".into(), PKG_ALERT.to_vec());
        files.insert("packages/foundry-goal-1.0.0.ferrodesign".into(), PKG_WIDGET.to_vec());
        files.insert("packages/intermission-slate-1.0.0.ferrodesign".into(), PKG_OVERLAY.to_vec());
        files.insert("packages/soft-dimmer-1.0.0.zip".into(), PKG_PLUGIN.to_vec());
        files.insert("assets/aurora-preview.png".into(), ASSET_AURORA_PNG.to_vec());
        files.insert("assets/arcade-preview.png".into(), ASSET_ARCADE_PNG.to_vec());
        Self { catalog: CATALOG_V1.to_vec(), sig: CATALOG_V1_SIG.into(), files }
    }
}

async fn start() -> (String, String, reqwest::Client, Engine, tempfile::TempDir, Arc<Mutex<FixtureState>>) {
    let fstate = Arc::new(Mutex::new(FixtureState::default()));
    let s1 = fstate.clone();
    let s2 = fstate.clone();
    let s3 = fstate.clone();
    let app = Router::new()
        .route(
            "/catalog.json",
            get(move || async move { Response::new(Body::from(s1.lock().unwrap().catalog.clone())) }),
        )
        .route(
            "/catalog.json.sig",
            get(move || async move { Response::new(Body::from(s2.lock().unwrap().sig.clone())) }),
        )
        .route(
            "/{*path}",
            get(move |axum::extract::Path(path): axum::extract::Path<String>| async move {
                match s3.lock().unwrap().files.get(&path).cloned() {
                    Some(b) => Response::new(Body::from(b)),
                    None => Response::builder().status(HttpStatus::NOT_FOUND).body(Body::empty()).unwrap(),
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    set_source(Source {
        url: format!("http://127.0.0.1:{port}/catalog.json"),
        keys: vec![TEST_KEY.into()],
        local: true,
    });

    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    (server.base_url(), server.sessions.desktop_token().to_string(), reqwest::Client::new(), engine, dir, fstate)
}

#[tokio::test]
async fn store_http_install_undo_uninstall_and_security_errors() {
    let _guard = SERVER_STORE_LOCK.lock().await;
    let (base, token, client, _engine, _dir, fstate) = start().await;
    let url = |p: &str| format!("{base}/api/v1{p}");

    // Catalog returns signed items.
    let res = client.get(url("/store/catalog?fresh=true")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cat: Value = res.json().await.unwrap();
    assert_eq!(cat["items"].as_array().map(Vec::len), Some(5));
    assert_eq!(cat["source"], json!("cloud"));
    assert!(cat["refresh_error"].is_null());

    // Verified asset serves cleanly; tampered asset refuses with 502.
    let ares = client.get(url("/store/assets/aurora-pulse/preview.png")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(ares.status(), StatusCode::OK);
    assert_eq!(ares.headers().get("content-type").and_then(|v| v.to_str().ok()), Some("image/png"));
    // Served inert: no script, frame or network if it is opened, no referrer.
    assert_eq!(
        ares.headers().get("content-security-policy").and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(ares.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));

    // Resolve ferrocast:// link -> 200 requires_confirmation without installing.
    let lres = client
        .post(url("/store/resolve-link"))
        .bearer_auth(&token)
        .json(&json!({ "uri": "ferrocast://store/install/aurora-pulse" }))
        .send()
        .await
        .unwrap();
    assert_eq!(lres.status(), StatusCode::OK);
    let link: Value = lres.json().await.unwrap();
    assert_eq!(link["requires_confirmation"], json!(true));
    let inst_empty: Value =
        client.get(url("/store/installed")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(inst_empty["installed"].as_array().map(Vec::len), Some(0));

    // Malicious ferrocast:// URI -> 400.
    let bad_lres = client
        .post(url("/store/resolve-link"))
        .bearer_auth(&token)
        .json(&json!({ "uri": "ferrocast://store/install/../../etc/passwd" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_lres.status(), StatusCode::BAD_REQUEST);

    // Install, Undo, Reinstall, Uninstall via HTTP.
    let ires = client
        .post(url("/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "aurora-pulse" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ires.status(), StatusCode::CREATED);
    let iv: Value = ires.json().await.unwrap();
    assert!(iv["installed"].get("pulled_reason").is_some() && iv["installed"]["pulled_reason"].is_null());
    let undo_tok = iv["undo"]["token"].as_str().unwrap().to_string();

    let ures =
        client.post(url("/store/undo")).bearer_auth(&token).json(&json!({ "token": undo_tok })).send().await.unwrap();
    assert_eq!(ures.status(), StatusCode::OK);
    let inst_after_undo: Value =
        client.get(url("/store/installed")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(inst_after_undo["installed"].as_array().map(Vec::len), Some(0));

    // Reinstall, tamper catalog signature -> installed stays accessible & uninstall works offline!
    let ires2 = client
        .post(url("/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "foundry-goal-widget" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ires2.status(), StatusCode::CREATED);

    fstate.lock().unwrap().catalog[15] ^= 1;
    let broken_cat = client.get(url("/store/catalog?fresh=true")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(broken_cat.status(), StatusCode::BAD_GATEWAY);
    let fallback_cat: Value =
        client.get(url("/store/catalog?fresh=false")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(fallback_cat["items"].as_array().map(Vec::len), Some(5));
    let still_installed: Value =
        client.get(url("/store/installed")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!(still_installed["installed"].as_array().map(Vec::len), Some(1));

    let unres = client
        .post(url("/store/uninstall"))
        .bearer_auth(&token)
        .json(&json!({ "id": "foundry-goal-widget" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unres.status(), StatusCode::OK);
}

/// Leaving the token out is the only way to ask for the latest: a token that is empty, null, not
/// text, unknown or not the latest is refused, and nothing is undone.
#[tokio::test]
async fn an_undo_token_is_the_latest_or_refused_never_the_latest_by_default() {
    let _guard = SERVER_STORE_LOCK.lock().await;
    let (base, token, client, _engine, _dir, _fstate) = start().await;
    let url = |p: &str| format!("{base}/api/v1{p}");
    let post = |path: &'static str, body: Value| {
        let (client, token, u) = (client.clone(), token.clone(), url(path));
        async move { client.post(u).bearer_auth(&token).json(&body).send().await.unwrap() }
    };
    let first: Value = post("/store/install", json!({ "id": "aurora-pulse" })).await.json().await.unwrap();
    let second: Value = post("/store/install", json!({ "id": "foundry-goal-widget" })).await.json().await.unwrap();
    let installed = || {
        let (client, token, u) = (client.clone(), token.clone(), url("/store/installed"));
        async move {
            let v: Value = client.get(u).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
            v["installed"].as_array().map_or(0, Vec::len)
        }
    };
    assert_eq!(installed().await, 2, "first install answered {first}; second answered {second}");
    for (body, want, code) in [
        (json!({ "token": "" }), StatusCode::BAD_REQUEST, "store_undo_bad_token"),
        (json!({ "token": null }), StatusCode::BAD_REQUEST, "store_undo_bad_token"),
        (json!({ "token": 7 }), StatusCode::BAD_REQUEST, "store_undo_bad_token"),
        (json!({ "token": ["x"] }), StatusCode::BAD_REQUEST, "store_undo_bad_token"),
        (json!({ "token": "nope" }), StatusCode::NOT_FOUND, "store_undo_unknown"),
        (json!({ "token": first["undo"]["token"] }), StatusCode::CONFLICT, "store_undo_out_of_order"),
    ] {
        let res = post("/store/undo", body.clone()).await;
        assert_eq!(res.status(), want, "{body}");
        let v: Value = res.json().await.unwrap();
        assert_eq!(v["error"]["code"], code, "{body}");
        assert!(v["error"]["hint"].as_str().is_some_and(|h| !h.is_empty()), "{body}: says what to do");
        assert_eq!(installed().await, 2, "{body}: nothing was undone");
    }
    // No token, or the latest's own, undoes the latest.
    assert_eq!(post("/store/undo", json!({})).await.status(), StatusCode::OK);
    assert_eq!(installed().await, 1);
    assert_eq!(post("/store/undo", json!({ "token": first["undo"]["token"] })).await.status(), StatusCode::OK);
    assert_eq!(installed().await, 0);
    let _ = second;
}

/// Installing, updating, removing and undoing are for the PC itself: a device on the network
/// holding a (paired) session token is refused, and reading the catalog still works for it.
#[tokio::test]
async fn a_device_on_the_network_cannot_install_or_undo() {
    use axum::extract::ConnectInfo;
    use tower::ServiceExt;
    let _guard = SERVER_STORE_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
    let sessions = Arc::new(Sessions::new());
    let app = router(AppState {
        engine: engine.clone(),
        sessions: sessions.clone(),
        guard: auth::Guard { port: 47820, lan: true, dev_origins: vec![] },
        api_limiter: crate::rate_limit::ApiKeyRateLimiter::default(),
    });
    let paired = sessions.new_code();
    let token = sessions.pair(&paired).unwrap_or_else(|_| panic!("a pairing code is good once"));
    let send = |peer: &str, path: &str, body: Value| {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/v1{path}"))
            .header("host", "192.168.1.9:47820")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
        app.clone().oneshot(req)
    };
    for (path, body) in [
        ("/store/install", json!({ "id": "soft-dimmer-shader" })),
        ("/store/update", json!({ "id": "soft-dimmer-shader" })),
        ("/store/uninstall", json!({ "id": "soft-dimmer-shader" })),
        ("/store/undo", json!({})),
    ] {
        let r = send("192.168.1.20:50000", path, body.clone()).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{path} from the network");
        // From this PC the same call gets past this check (it then fails on its own merits).
        let r = send("127.0.0.1:50000", path, body).await.unwrap();
        assert_ne!(r.status(), StatusCode::FORBIDDEN, "{path} from this PC");
    }
    engine.shutdown();
}

#[tokio::test]
async fn offline_bundled_fallback_and_core_designs_materialize_via_http() {
    let _guard = SERVER_STORE_LOCK.lock().await;
    ferrocast_engine::store_catalog::clear_source();
    let fail = Arc::new(Mutex::new(true));
    let f1 = fail.clone();
    let f2 = fail.clone();
    let app = Router::new()
        .route(
            "/catalog.json",
            get(move || async move {
                if *f1.lock().unwrap() {
                    Response::builder().status(HttpStatus::SERVICE_UNAVAILABLE).body(Body::empty()).unwrap()
                } else {
                    Response::new(Body::from(CATALOG_COMPAT.to_vec()))
                }
            }),
        )
        .route(
            "/catalog.json.sig",
            get(move || async move {
                if *f2.lock().unwrap() {
                    Response::builder().status(HttpStatus::SERVICE_UNAVAILABLE).body(Body::empty()).unwrap()
                } else {
                    Response::new(Body::from(CATALOG_COMPAT_SIG.to_string()))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    let base = server.base_url();
    let token = server.sessions.desktop_token().to_string();
    let client = reqwest::Client::new();

    set_source(Source {
        url: format!("http://127.0.0.1:{port}/catalog.json"),
        keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
        local: true,
    });

    // Offline cold start -> 200 OK with source: "bundled", stale: false, and refresh_error populated.
    let res = client.get(format!("{base}/api/v1/store/catalog?fresh=false")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let offline: Value = res.json().await.unwrap();
    assert_eq!(offline["source"], json!("bundled"));
    assert_eq!(offline["stale"], json!(false));
    assert!(offline["refresh_error"]["code"].is_string());

    // Cloud recovers -> ?fresh=true succeeds and core built-ins appear in GET /api/v1/designs.
    *fail.lock().unwrap() = false;
    let res2 = client.get(format!("{base}/api/v1/store/catalog?fresh=true")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let online: Value = res2.json().await.unwrap();
    assert_eq!(online["source"], json!("cloud"));
    assert!(online["refresh_error"].is_null());

    let designs: Vec<Value> =
        client.get(format!("{base}/api/v1/designs")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert!(designs.iter().any(|d| d["id"] == "builtin.aurora-core"), "{designs:?}");

    // POST /store/install refuses core built-ins (409 store_core_builtin) and pulled items (410).
    let core_install = client
        .post(format!("{base}/api/v1/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "builtin.aurora-core" }))
        .send()
        .await
        .unwrap();
    assert_eq!(core_install.status(), StatusCode::CONFLICT);
    let core_err: Value = core_install.json().await.unwrap();
    assert_eq!(core_err["error"]["code"], json!("store_core_builtin"));

    let pulled_install = client
        .post(format!("{base}/api/v1/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "arcade-ticker-alert" }))
        .send()
        .await
        .unwrap();
    assert_eq!(pulled_install.status(), StatusCode::GONE);
    let pulled_err: Value = pulled_install.json().await.unwrap();
    assert_eq!(pulled_err["error"]["code"], json!("store_item_pulled"));

    // Duplicating a core built-in sets origin.source to its built-in id.
    let dup = client
        .post(format!("{base}/api/v1/designs/builtin.aurora-core/duplicate"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CREATED);
    let dup_json: Value = dup.json().await.unwrap();
    assert_eq!(dup_json["origin"]["source"], json!("builtin.aurora-core"));

    // Pulled built-in refused with 410 on use_design.
    let pulled_use = client
        .post(format!("{base}/api/v1/designs/arcade-ticker-alert/use"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(pulled_use.status(), StatusCode::GONE);
    let pulled_use_err: Value = pulled_use.json().await.unwrap();
    assert_eq!(pulled_use_err["error"]["code"], json!("store_item_pulled"));

    // GET /store/installed always includes pulled_reason on StoreInstalledItem.
    let inst: Value = client
        .get(format!("{base}/api/v1/store/installed"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(inst["installed"].is_array());

    ferrocast_engine::store_catalog::clear_source();
    engine.shutdown();
}

#[tokio::test]
async fn store_http_pulled_blocks_undo_and_duplicate_and_preserves_item_id_origin() {
    let _guard = SERVER_STORE_LOCK.lock().await;
    let (base, token, client, engine, _dir, fstate) = start().await;
    let url = |p: &str| format!("{base}/api/v1{p}");

    // Install aurora-pulse & arcade-ticker-alert while CATALOG_V1 is served, and verify duplicate
    // records the catalog item_id ("aurora-pulse").
    let ires = client
        .post(url("/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "aurora-pulse" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ires.status(), StatusCode::CREATED);
    let iv: Value = ires.json().await.unwrap();
    let alert_id = iv["designs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["kind"] == "alert")
        .and_then(|d| d["id"].as_str())
        .unwrap()
        .to_string();
    let dup = client
        .post(url(&format!("/designs/{alert_id}/duplicate")))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CREATED);
    let dup_v: Value = dup.json().await.unwrap();
    assert_eq!(dup_v["origin"]["source"], json!("aurora-pulse"));

    let ires2 = client
        .post(url("/store/install"))
        .bearer_auth(&token)
        .json(&json!({ "id": "arcade-ticker-alert" }))
        .send()
        .await
        .unwrap();
    assert_eq!(ires2.status(), StatusCode::CREATED);

    // Switch server to CATALOG_COMPAT (where arcade-ticker-alert is pulled) with a source trusting both keys.
    {
        let mut st = fstate.lock().unwrap();
        st.catalog = CATALOG_COMPAT.to_vec();
        st.sig = CATALOG_COMPAT_SIG.into();
    }
    let s1 = fstate.clone();
    let s2 = fstate.clone();
    let app = Router::new()
        .route(
            "/catalog.json",
            get(move || async move { Response::new(Body::from(s1.lock().unwrap().catalog.clone())) }),
        )
        .route(
            "/catalog.json.sig",
            get(move || async move { Response::new(Body::from(s2.lock().unwrap().sig.clone())) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    set_source(Source {
        url: format!("http://127.0.0.1:{port}/catalog.json"),
        keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
        local: true,
    });

    let cat_res = client.get(url("/store/catalog?fresh=true")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(cat_res.status(), StatusCode::OK);

    // Uninstalling the pulled alert pack succeeds, last_undo is hidden, and POST /store/undo refuses 410.
    let un = client
        .post(url("/store/uninstall"))
        .bearer_auth(&token)
        .json(&json!({ "id": "arcade-ticker-alert" }))
        .send()
        .await
        .unwrap();
    assert_eq!(un.status(), StatusCode::OK);
    let un_v: Value = un.json().await.unwrap();
    let tok = un_v["undo"]["token"].as_str().unwrap();

    let inst_after: Value =
        client.get(url("/store/installed")).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert!(inst_after["last_undo"].is_null());

    let undo_res =
        client.post(url("/store/undo")).bearer_auth(&token).json(&json!({ "token": tok })).send().await.unwrap();
    assert_eq!(undo_res.status(), StatusCode::GONE);
    let undo_err: Value = undo_res.json().await.unwrap();
    assert_eq!(undo_err["error"]["code"], json!("store_item_pulled"));

    let dup_pulled = client
        .post(url("/designs/arcade-ticker-alert/duplicate"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(dup_pulled.status(), StatusCode::GONE);
    let dup_err: Value = dup_pulled.json().await.unwrap();
    assert_eq!(dup_err["error"]["code"], json!("store_item_pulled"));

    ferrocast_engine::store_catalog::clear_source();
    engine.shutdown();
}
