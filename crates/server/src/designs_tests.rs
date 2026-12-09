//! `/api/v1/designs` over a real socket: every route, and every way it can be refused,
//! answers with the right status and our error shape (API.md §1, §4 Designs).

use std::io::Write;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::*;

struct Running {
    base: String,
    token: String,
    client: reqwest::Client,
    engine: Engine,
    _dir: tempfile::TempDir,
}

impl Running {
    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base)
    }
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client.get(self.url(path)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.client.post(self.url(path)).bearer_auth(&self.token).json(&body).send().await.unwrap()
    }
    async fn post_empty(&self, path: &str) -> reqwest::Response {
        self.client.post(self.url(path)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn put(&self, path: &str, body: Value) -> reqwest::Response {
        self.client.put(self.url(path)).bearer_auth(&self.token).json(&body).send().await.unwrap()
    }
    async fn delete(&self, path: &str) -> reqwest::Response {
        self.client.delete(self.url(path)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn upload(&self, bytes: Vec<u8>, field: &str) -> reqwest::Response {
        let form = reqwest::multipart::Form::new()
            .part(field.to_string(), reqwest::multipart::Part::bytes(bytes).file_name("shared.ferrodesign"));
        self.client.post(self.url("/designs/import")).bearer_auth(&self.token).multipart(form).send().await.unwrap()
    }
}

async fn start() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    // A known catalogue, never whatever web build happens to be next to this repo.
    engine.set_builtin_designs(crate::assets::parse_catalog(CATALOGUE.as_bytes())).await;
    Running {
        base: server.base_url(),
        token: server.sessions.desktop_token().to_string(),
        client: reqwest::Client::new(),
        engine,
        _dir: dir,
    }
}

const ALERT: &str = include_str!("../../core/fixtures/designs/alert-design.json");
const SCENE: &str = include_str!("../../core/fixtures/designs/scene-design.json");

/// A built-in alert design, a built-in scene with its mark, and a built-in widget design.
static CATALOGUE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let mut alert: Value = serde_json::from_str(ALERT).unwrap();
    alert["id"] = json!("builtin.molten");
    alert["built_in"] = json!(true);
    alert["branded"] = json!(true);
    let mut scene: Value = serde_json::from_str(SCENE).unwrap();
    scene["id"] = json!("builtin.brb");
    scene["built_in"] = json!(true);
    scene["branded"] = json!(true);
    scene["content"]["layers"].as_array_mut().unwrap().push(json!({
        "id": "spark", "kind": "layer", "x": 1840, "y": 1010, "w": 56, "h": 48, "config": { "type": "brand", "variant": "mark" }
    }));
    let mut widget: Value = serde_json::from_str(ALERT).unwrap();
    widget["id"] = json!("builtin.label-tag");
    widget["built_in"] = json!(true);
    widget["branded"] = json!(true);
    widget["kind"] = json!("widget");
    widget["content"] = json!({ "widget": "label", "w": 420, "h": 64,
        "config": { "source": "latest_follower", "template": "{value}", "theme": "molten" },
        "style": { "variant": "tag", "accent": "#33d4ff", "brand": "badge" } });
    json!({ "format": "ferrocast-designs", "version": 1, "designs": [alert, scene, widget, { "garbage": true }] })
        .to_string()
});

async fn code(res: reqwest::Response) -> (StatusCode, String, String) {
    let status = res.status();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    let message = v["error"]["message"].as_str().unwrap_or("").to_string();
    assert!(v["error"]["message"].is_string(), "{status}: not our error shape: {v}");
    (status, v["error"]["code"].as_str().unwrap_or("").to_string(), message)
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

fn manifest(version: u32) -> Vec<u8> {
    serde_json::to_vec(&json!({ "format": "ferrodesign", "version": version, "app_version": "x", "created_at": 0,
        "name": "Shared", "kind": "alert", "designs": 1, "files": {} }))
    .unwrap()
}

#[tokio::test]
async fn the_catalogue_reads_only_good_built_ins() {
    assert_eq!(crate::assets::parse_catalog(b"not json"), vec![]);
    assert_eq!(crate::assets::parse_catalog(br#"{"format":"other","version":1,"designs":[]}"#), vec![]);
    assert_eq!(crate::assets::parse_catalog(br#"{"format":"ferrocast-designs","version":9,"designs":[]}"#), vec![]);
    assert_eq!(crate::assets::parse_catalog(CATALOGUE.as_bytes()).len(), 3, "the garbage entry is skipped");

    let mut single: Value = serde_json::from_str(ALERT).unwrap();
    single["id"] = json!("builtin.sparky-peeks");
    single["built_in"] = json!(true);
    single["branded"] = json!(true);
    let single_bytes = serde_json::to_vec(&single).unwrap();
    let parsed_single = crate::assets::parse_default_alert(&single_bytes);
    assert_eq!(parsed_single.len(), 1);
    assert_eq!(parsed_single[0].id, "builtin.sparky-peeks");
    assert!(parsed_single[0].built_in);

    let env_bytes = serde_json::to_vec(&json!({
        "format": "ferrocast-designs",
        "version": 1,
        "designs": [single, { "garbage": true }]
    }))
    .unwrap();
    let parsed_env = crate::assets::parse_default_alert(&env_bytes);
    assert_eq!(parsed_env.len(), 1);
    assert_eq!(parsed_env[0].id, "builtin.sparky-peeks");

    let mut bad = serde_json::from_str::<Value>(ALERT).unwrap();
    bad["id"] = json!("user-custom");
    assert!(crate::assets::parse_default_alert(&serde_json::to_vec(&bad).unwrap()).is_empty());

    // Invalid/empty default-alert.json falls back cleanly to legacy designs/catalog.json.
    let fallback = crate::assets::parse_builtins_from_slices(Some(b"{not-json"), Some(CATALOGUE.as_bytes()));
    assert_eq!(fallback.len(), 3);
    assert_eq!(fallback[0].id, "builtin.molten");
}

#[tokio::test]
async fn listing_reading_and_auth() {
    let r = start().await;
    let res = r.client.get(r.url("/designs")).send().await.unwrap();
    assert_eq!(code(res).await.0, StatusCode::UNAUTHORIZED);
    let all: Value = r.get("/designs").await.json().await.unwrap();
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(all[0]["id"], "builtin.molten");
    assert_eq!(all[0]["branded"], true);
    let scenes: Value = r.get("/designs?kind=scene").await.json().await.unwrap();
    assert_eq!(scenes.as_array().unwrap().len(), 1);
    let (s, c, m) = code(r.get("/designs?kind=sticker").await).await;
    assert_eq!((s, c.as_str()), (StatusCode::BAD_REQUEST, "invalid"));
    assert!(m.starts_with("kind:"), "{m}");
    let one: Value = r.get("/designs/builtin.brb").await.json().await.unwrap();
    assert_eq!(one["kind"], "scene");
    assert_eq!(code(r.get("/designs/nope").await).await.0, StatusCode::NOT_FOUND);
    assert_eq!(code(r.get("/designs/builtin.nope").await).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn creating_and_editing_refuse_every_kind_of_bad_input() {
    let r = start().await;
    let mut body: Value = serde_json::from_str(ALERT).unwrap();
    body["built_in"] = json!(true);
    body["branded"] = json!(true);
    let res = r.post("/designs", body.clone()).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let made: Value = res.json().await.unwrap();
    assert_eq!((made["built_in"].clone(), made["branded"].clone()), (json!(false), json!(false)));
    let id = made["id"].as_str().unwrap().to_string();

    // 400: not JSON, a field of the wrong type, a field that fails a check (named).
    let res = r
        .client
        .post(r.url("/designs"))
        .bearer_auth(&r.token)
        .header("content-type", "application/json")
        .body("{nope")
        .send()
        .await
        .unwrap();
    assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST);
    let mut wrong = body.clone();
    wrong["content"]["events"]["tip"]["variations"][0]["look"]["frame"] = json!("iframe");
    assert_eq!(code(r.post("/designs", wrong).await).await.0, StatusCode::BAD_REQUEST);
    let mut bad = body.clone();
    bad["content"]["events"]["tip"]["variations"][0]["look"]["colors"]["highlight"] = json!("red;}");
    let (s, c, m) = code(r.post("/designs", bad).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::BAD_REQUEST, "invalid"));
    assert!(m.contains("look.colors.highlight"), "{m}");
    // 415: not JSON at all. 413: over the JSON limit.
    let res = r.client.post(r.url("/designs")).bearer_auth(&r.token).body("x").send().await.unwrap();
    assert_eq!(code(res).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let mut huge = body.clone();
    huge["description"] = json!("x".repeat(2 * 1024 * 1024));
    assert_eq!(code(r.post("/designs", huge).await).await.0, StatusCode::PAYLOAD_TOO_LARGE);

    // Edits.
    let mut edit = made.clone();
    edit["name"] = json!("Renamed");
    let saved: Value = r.put(&format!("/designs/{id}"), edit.clone()).await.json().await.unwrap();
    assert_eq!(saved["name"], "Renamed");
    let (s, c, _) = code(r.put("/designs/builtin.molten", edit.clone()).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "built_in"));
    assert_eq!(code(r.put("/designs/missing", edit.clone()).await).await.0, StatusCode::NOT_FOUND);
    let mut scene: Value = serde_json::from_str(SCENE).unwrap();
    scene["id"] = json!(id);
    assert_eq!(code(r.put(&format!("/designs/{id}"), scene).await).await.0, StatusCode::CONFLICT, "kind can't change");
    let mut forged = edit;
    forged["branded"] = json!(true);
    assert_eq!(code(r.put(&format!("/designs/{id}"), forged).await).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn duplicate_use_active_and_delete() {
    let r = start().await;
    let res = r.post_empty("/designs/builtin.molten/duplicate").await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let copy: Value = res.json().await.unwrap();
    assert_eq!(copy["name"], "Molten test copy");
    assert_eq!(copy["branded"], false);
    let named: Value =
        r.post("/designs/builtin.brb/duplicate", json!({ "name": "My BRB" })).await.json().await.unwrap();
    assert_eq!(named["name"], "My BRB");
    assert!(!named.to_string().contains("\"brand\""), "the mark layer is gone from the copy");
    assert_eq!(code(r.post_empty("/designs/nope/duplicate").await).await.0, StatusCode::NOT_FOUND);
    let res = r
        .client
        .post(r.url("/designs/builtin.molten/duplicate"))
        .bearer_auth(&r.token)
        .header("content-type", "application/json")
        .body("{bad")
        .send()
        .await
        .unwrap();
    assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST);

    // The alert design in use.
    let start: Value = r.get("/designs/active-alert").await.json().await.unwrap();
    assert_eq!(start["design_id"], "builtin.sparky-peeks", "a new install starts with Sparky peeks");
    let used: Value = r.post_empty("/designs/builtin.molten/use").await.json().await.unwrap();
    assert_eq!(used["alert_design"], "builtin.molten");
    let (s, c, m) = code(r.put("/designs/active-alert", json!({ "design_id": "builtin.brb" })).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::BAD_REQUEST, "invalid"));
    assert!(m.contains("pick an alert design"), "{m}");
    assert_eq!(
        code(r.put("/designs/active-alert", json!({ "design_id": "gone" })).await).await.0,
        StatusCode::NOT_FOUND
    );
    let cid = copy["id"].as_str().unwrap();
    let set: Value = r.put("/designs/active-alert", json!({ "design_id": cid })).await.json().await.unwrap();
    assert_eq!(set["design_id"], cid);
    let (s, c, _) = code(r.delete(&format!("/designs/{cid}")).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "in_use"));
    r.put("/designs/active-alert", json!({ "design_id": null })).await;
    assert_eq!(r.delete(&format!("/designs/{cid}")).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(code(r.delete(&format!("/designs/{cid}")).await).await.0, StatusCode::NOT_FOUND);
    let (s, c, _) = code(r.delete("/designs/builtin.molten").await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "built_in"));

    // Scenes become overlays; the mark of a built-in can't be edited away.
    let used: Value = r.post("/designs/builtin.brb/use", json!({})).await.json().await.unwrap();
    let overlay = used["overlays"][0].clone();
    assert_eq!(overlay["design"]["branded"], true);
    let mut widgets = overlay["widgets"].as_array().unwrap().clone();
    widgets.retain(|w| w["config"]["type"] != "brand");
    let edit = json!({ "name": overlay["name"], "width": 1920, "height": 1080, "widgets": widgets });
    let (s, c, _) = code(r.put(&format!("/overlays/{}", overlay["id"].as_str().unwrap()), edit).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "branding"));
    let (s, _, m) = code(r.post("/designs/builtin.label-tag/use", json!({})).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(m.starts_with("overlay_id:"), "{m}");
    assert_eq!(
        code(r.post("/designs/builtin.label-tag/use", json!({ "overlay_id": "nope" })).await).await.0,
        StatusCode::NOT_FOUND
    );
    let added: Value =
        r.post("/designs/builtin.label-tag/use", json!({ "overlay_id": overlay["id"] })).await.json().await.unwrap();
    let label = added["overlays"][0]["widgets"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(label["config"]["style"]["variant"], "tag");
    assert_eq!(code(r.post("/designs/builtin.brb/use", json!({ "scenes": 3 })).await).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_alerts_take_a_design_and_an_amount() {
    let r = start().await;
    let res = r.post("/test", json!({ "kind": "tip", "design_id": "builtin.molten", "amount": 1500 })).await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    assert_eq!(
        code(r.post("/test", json!({ "kind": "tip", "design_id": "gone" })).await).await.0,
        StatusCode::NOT_FOUND
    );
    let (s, _, m) = code(r.post("/test", json!({ "kind": "tip", "amount": 0 })).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(m.starts_with("amount:"), "{m}");
    assert_eq!(code(r.post("/test", json!({ "kind": "follow", "amount": 5 })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        code(r.post("/test", json!({ "kind": "tip", "design_id": "builtin.brb" })).await).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn test_alerts_say_which_platforms_work() {
    let r = start().await;
    // Facebook has no test alerts: the answer names what to send instead.
    let (s, c, m) = code(r.post("/test", json!({ "kind": "tip", "platform": "facebook" })).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::BAD_REQUEST, "invalid"));
    assert!(m.contains("facebook") && m.contains("twitch, youtube, kick or tips"), "{m}");
    let (s, _, m) = code(r.post("/test", json!({ "kind": "tip", "platform": "mixer" })).await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(m.contains("mixer") && m.contains("twitch, youtube, kick or tips"), "{m}");
    // The platforms that do work, including tips and YouTube jewels.
    for (kind, platform) in [("tip", "tips"), ("platform_gift", "youtube"), ("follow", "twitch")] {
        let res = r.post("/test", json!({ "kind": kind, "platform": platform })).await;
        assert_eq!(res.status(), StatusCode::ACCEPTED, "{kind} on {platform}");
    }
}

#[tokio::test]
async fn design_files_export_and_import_with_every_refusal() {
    let r = start().await;
    let (s, c, _) = code(r.post_empty("/designs/builtin.molten/export").await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "built_in"));
    assert_eq!(code(r.post_empty("/designs/nope/export").await).await.0, StatusCode::NOT_FOUND);
    let copy: Value = r.post_empty("/designs/builtin.molten/duplicate").await.json().await.unwrap();
    let res = r.post_empty(&format!("/designs/{}/export", copy["id"].as_str().unwrap())).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "application/zip");
    let disposition = res.headers()["content-disposition"].to_str().unwrap().to_string();
    assert!(disposition.contains("Molten-test-copy.ferrodesign"), "{disposition}");
    let file = res.bytes().await.unwrap().to_vec();

    let res = r.upload(file.clone(), "file").await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let report: Value = res.json().await.unwrap();
    assert_eq!(report["designs"][0]["origin"]["type"], "import");
    assert_ne!(report["designs"][0]["id"], copy["id"]);

    let design = serde_json::to_vec(&serde_json::from_str::<Value>(ALERT).unwrap()).unwrap();
    let cases: Vec<(Vec<u8>, StatusCode, &str)> = vec![
        (b"not a zip".to_vec(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_design_file"),
        (zip_of(&[("designs/1.json", &design)]), StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_design_file"),
        (
            zip_of(&[("manifest.json", &manifest(1)), ("designs/1.json", &design), ("run.js", b"alert(1)")]),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsafe_design_file",
        ),
        (
            zip_of(&[
                ("manifest.json", &manifest(1)),
                ("designs/1.json", &design),
                (&format!("media/{}.png", "0".repeat(64)), b"\x89PNG\r\n\x1a\n"),
            ]),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "damaged_design_file",
        ),
        (
            zip_of(&[("manifest.json", &manifest(3)), ("designs/1.json", &design)]),
            StatusCode::UNPROCESSABLE_ENTITY,
            "design_too_new",
        ),
        (
            zip_of(&[("manifest.json", &manifest(1)), ("designs/1.json", b"{\"schema\":1}")]),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_design",
        ),
    ];
    for (bytes, status, want) in cases {
        let (s, c, m) = code(r.upload(bytes, "file").await).await;
        assert_eq!((s, c.as_str()), (status, want), "{m}");
    }
    let (s, _, m) = code(r.upload(file.clone(), "other").await).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(m.contains("\"file\""), "{m}");
    assert_eq!(code(r.upload(Vec::new(), "file").await).await.0, StatusCode::BAD_REQUEST);
    let res = r
        .client
        .post(r.url("/designs/import"))
        .bearer_auth(&r.token)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    let (s, c, _) = code(res).await;
    assert_eq!((s, c.as_str()), (StatusCode::UNSUPPORTED_MEDIA_TYPE, "wrong_content_type"));
    let big = vec![0u8; ferrocast_store::designfile::MAX_FILE as usize + 1024];
    let (s, c, m) = code(r.upload(big, "file").await).await;
    assert_eq!((s, c.as_str()), (StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
    assert!(m.contains("100 MB"), "{m}");
    assert_eq!(r.engine.designs(None).await.unwrap().len(), 5, "3 built-ins, the copy and one import");
}

#[tokio::test]
async fn media_a_design_uses_cant_be_deleted() {
    let r = start().await;
    let form = reqwest::multipart::Form::new()
        .part("file", reqwest::multipart::Part::bytes(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec()).file_name("a.png"));
    let up: Value = r
        .client
        .post(r.url("/media"))
        .bearer_auth(&r.token)
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mid = up["id"].as_str().unwrap();
    let mut d: Value = serde_json::from_str(ALERT).unwrap();
    d["content"]["events"]["tip"]["variations"][0]["look"]["media"] = json!({ "kind": "image", "ref": mid });
    let made: Value = r.post("/designs", d).await.json().await.unwrap();
    let (s, c, m) = code(r.delete(&format!("/media/{mid}")).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "in_use"));
    assert!(m.contains(made["name"].as_str().unwrap()), "{m}");
}

/// The real catalogue from the web build (when it's next to this repo): every built-in the
/// web side ships must parse and pass the engine's own checks, so the two never drift.
#[tokio::test]
async fn the_web_catalogue_passes_the_engines_checks() {
    let dist = std::env::var("FERROCAST_WEB_DIST")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../ferrocast-web/dist"));
    let default_path = dist.join("overlays/designs/default-alert.json");
    let catalog_path = dist.join("overlays/designs/catalog.json");
    let (parsed, count) = if let Ok(bytes) = std::fs::read(&default_path) {
        let parsed = crate::assets::parse_default_alert(&bytes);
        let expected = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.get("designs").and_then(|d| d.as_array()).map(Vec::len))
            .unwrap_or(1);
        (parsed, expected)
    } else if let Ok(bytes) = std::fs::read(&catalog_path) {
        let raw: Value = serde_json::from_slice(&bytes).unwrap();
        let count = raw["designs"].as_array().map(Vec::len).unwrap_or(0);
        (crate::assets::parse_catalog(&bytes), count)
    } else {
        eprintln!("no web build at {}; skipped", dist.display());
        return;
    };
    assert_eq!(parsed.len(), count, "every built-in parses in Rust");
    for d in &parsed {
        d.validate().unwrap_or_else(|e| panic!("{}: {e}", d.id));
        assert!(d.id.starts_with("builtin.") && d.built_in && d.branded, "{}", d.id);
    }
    let r = start().await;
    r.engine.set_builtin_designs(parsed).await;
    assert_eq!(r.engine.builtin_designs().len(), count);
}

/// Uploads a tiny PNG and returns its library id.
async fn upload_png(r: &Running, name: &str) -> String {
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec()).file_name(name.to_string()),
    );
    let up: Value = r
        .client
        .post(r.url("/media"))
        .bearer_auth(&r.token)
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    up["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn media_an_overlay_layer_uses_cant_be_deleted() {
    let r = start().await;
    let ov: Value = r.post("/overlays", json!({ "name": "Main", "preset": "blank" })).await.json().await.unwrap();
    let oid = ov["id"].as_str().unwrap().to_string();
    for key in ["media", "alt_media", "poster"] {
        let mid = upload_png(&r, "a.png").await;
        let mut config = json!({ "type": "image", "media": upload_png(&r, "b.png").await });
        config[key] = json!(mid);
        let widgets = json!([{ "id": "l1", "kind": "layer", "x": 0, "y": 0, "w": 200, "h": 100, "config": config }]);
        let put = r
            .put(
                &format!("/overlays/{oid}"),
                json!({ "name": "Main", "width": 1920, "height": 1080, "widgets": widgets }),
            )
            .await;
        assert_eq!(put.status(), StatusCode::OK, "{key}");
        let (s, c, m) = code(r.delete(&format!("/media/{mid}")).await).await;
        assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "in_use"), "{key}: {m}");
        assert!(m.contains("Main"), "{key}: the message names the overlay: {m}");
        // Taking the layer out frees the file again.
        r.put(&format!("/overlays/{oid}"), json!({ "name": "Main", "width": 1920, "height": 1080, "widgets": [] }))
            .await;
        assert_eq!(r.delete(&format!("/media/{mid}")).await.status(), StatusCode::NO_CONTENT, "{key}");
    }
}

#[tokio::test]
async fn clone_platform_rule_and_schema_v2_routes_work_over_http() {
    let r = start().await;

    // Create an overlay whose Alerts widget explicitly references `follow`.
    let ov: Value = r.post("/overlays", json!({ "name": "Main", "preset": "alerts_only" })).await.json().await.unwrap();
    let mut widgets = ov["widgets"].as_array().unwrap().clone();
    widgets[0]["config"]["rule_ids"] = json!(["follow", "sub"]);
    r.put(
        &format!("/overlays/{}", ov["id"].as_str().unwrap()),
        json!({ "name": "Main", "width": 1920, "height": 1080, "widgets": widgets }),
    )
    .await;

    // Clone-on-write splits Kick off `follow` and appends `follow_kick` to the overlay.
    let res = r.post("/alert-rules/follow/clone-platform", json!({ "platform": "kick" })).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let cloned: Value = res.json().await.unwrap();
    assert_eq!(cloned["parent"]["platforms"], json!(["twitch"]));
    assert_eq!(cloned["created"]["id"], "follow_kick");
    assert_eq!(cloned["created"]["platforms"], json!(["kick"]));
    let updated_ov: Value = r.get(&format!("/overlays/{}", ov["id"].as_str().unwrap())).await.json().await.unwrap();
    assert_eq!(updated_ov["widgets"][0]["config"]["rule_ids"], json!(["follow", "sub", "follow_kick"]));

    // YouTube Jewels sample can be tested over POST /test.
    assert_eq!(
        r.post("/test", json!({ "kind": "platform_gift", "platform": "youtube" })).await.status(),
        StatusCode::ACCEPTED
    );

    // Designs stay schema 1 without 4.0 features and become schema 2 with `platform_events`.
    let d1_res = r.post("/designs", serde_json::from_str::<Value>(ALERT).unwrap()).await;
    assert_eq!(d1_res.status(), StatusCode::CREATED);
    let d1: Value = d1_res.json().await.unwrap();
    assert_eq!(d1["schema"], 1);

    let mut v2_body: Value = serde_json::from_str(ALERT).unwrap();
    v2_body["content"]["platform_events"] =
        json!({ "youtube": { "member": v2_body["content"]["events"]["sub"].clone() } });
    let d2_res = r.post("/designs", v2_body).await;
    assert_eq!(d2_res.status(), StatusCode::CREATED);
    let d2: Value = d2_res.json().await.unwrap();
    assert_eq!(d2["schema"], 2);
}

/// A rule split for a platform joins the Alerts widgets of saved designs too, in the same step, so
/// an overlay that follows the design keeps the new rule when it is refreshed from it.
#[tokio::test]
async fn clone_platform_rule_adds_the_new_rule_to_designs_alerts_widgets() {
    let r = start().await;
    let mut scene: Value = serde_json::from_str(SCENE).unwrap();
    scene["id"] = json!("with-alerts");
    scene["content"]["layers"].as_array_mut().unwrap().push(json!({
        "id": "alerts-1", "kind": "alerts", "x": 100, "y": 100, "w": 800, "h": 300,
        "config": { "theme": "molten", "rule_ids": ["follow", "sub"] }
    }));
    let made: Value = r.post("/designs", scene).await.json().await.unwrap();
    let design_id = made["id"].as_str().unwrap().to_string();

    let res = r.post("/alert-rules/follow/clone-platform", json!({ "platform": "kick" })).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let cloned: Value = res.json().await.unwrap();
    assert_eq!(cloned["created"]["id"], "follow_kick");
    assert_eq!(cloned["updated_design_ids"], json!([design_id]));

    let after: Value = r.get(&format!("/designs/{design_id}")).await.json().await.unwrap();
    let widget = after["content"]["layers"].as_array().unwrap().iter().find(|w| w["id"] == "alerts-1").unwrap();
    assert_eq!(widget["config"]["rule_ids"], json!(["follow", "sub", "follow_kick"]));
}

#[tokio::test]
async fn a_stale_design_save_is_refused_with_409_design_changed() {
    let r = start().await;
    let made: Value = r.post("/designs", serde_json::from_str::<Value>(ALERT).unwrap()).await.json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let base = made["updated_at"].as_i64().unwrap();

    // Another screen saves first.
    let mut b = made.clone();
    b["name"] = json!("From B");
    let res = r.put(&format!("/designs/{id}?base_updated_at={base}"), b).await;
    assert_eq!(res.status(), StatusCode::OK, "a matching precondition saves");
    let after_b: Value = res.json().await.unwrap();
    assert!(after_b["updated_at"].as_i64().unwrap() > base, "the revision moves on");

    // This screen still holds the old copy.
    let mut a = made.clone();
    a["name"] = json!("From A");
    let (s, c, m) = code(r.put(&format!("/designs/{id}?base_updated_at={base}"), a.clone()).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "design_changed"));
    assert_eq!(m, "This design changed in another screen. Reload to get the latest.");
    let kept: Value = r.get(&format!("/designs/{id}")).await.json().await.unwrap();
    assert_eq!(kept["name"], "From B", "nothing was written");
    assert_eq!(kept["updated_at"], after_b["updated_at"]);

    // Without a precondition the save lands, as before (old clients, plugins).
    let res = r.put(&format!("/designs/{id}"), a).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.json::<Value>().await.unwrap()["name"], "From A");
}

#[tokio::test]
async fn splitting_a_rule_per_platform_makes_a_save_from_before_the_split_stale() {
    let r = start().await;
    let mut scene: Value = serde_json::from_str(SCENE).unwrap();
    scene["id"] = json!("with-alerts");
    scene["content"]["layers"].as_array_mut().unwrap().push(json!({
        "id": "alerts-1", "kind": "alerts", "x": 100, "y": 100, "w": 800, "h": 300,
        "config": { "theme": "molten", "rule_ids": ["follow", "sub"] }
    }));
    let made: Value = r.post("/designs", scene).await.json().await.unwrap();
    let id = made["id"].as_str().unwrap().to_string();
    let base = made["updated_at"].as_i64().unwrap();

    // The Alerts screen splits the rule and the engine adds the new id to the design.
    assert_eq!(
        r.post("/alert-rules/follow/clone-platform", json!({ "platform": "kick" })).await.status(),
        StatusCode::CREATED
    );

    // The Designer's old copy has no `follow_kick`; saving it would drop that alert.
    let (s, c, _) = code(r.put(&format!("/designs/{id}?base_updated_at={base}"), made).await).await;
    assert_eq!((s, c.as_str()), (StatusCode::CONFLICT, "design_changed"));
    let after: Value = r.get(&format!("/designs/{id}")).await.json().await.unwrap();
    let widget = after["content"]["layers"].as_array().unwrap().iter().find(|w| w["id"] == "alerts-1").unwrap();
    assert_eq!(widget["config"]["rule_ids"], json!(["follow", "sub", "follow_kick"]));
}

#[test]
fn store_design_changed_error_maps_to_409_design_changed() {
    let api = crate::error::ApiError::from(ferrocast_store::StoreError::Changed("design"));
    assert_eq!(api.status, StatusCode::CONFLICT);
    assert_eq!(api.code, "design_changed");
    assert_eq!(api.message, "This design changed in another screen. Reload to get the latest.");
    assert_eq!(api.hint.as_deref(), Some("Your edits here are not saved. Reload, then make them again."));
}
