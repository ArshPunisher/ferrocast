//! Studio routes over a real socket: the happy paths and every error status (400, 401, 404,
//! 409, 415, 422, 207 for partial success), with a fake OBS from the testkit and fake
//! platforms. Nothing here can reach a real OBS: OBS is always pointed at a fake or at a
//! port nothing listens on.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ferrocast_connector::{CategoryHit, Connector, ConnectorError, StreamInfo};
use ferrocast_core::event::*;
use ferrocast_core::moderation::{Capabilities, ModeChange};
use ferrocast_engine::{Engine, PasswordChange};
use ferrocast_obs::ObsConfig;
use ferrocast_testkit::obs::{FakeObs, closed_port, start as start_obs};
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::{ServeOptions, serve};

#[derive(Debug, Default)]
struct Fake {
    platform: Option<Platform>,
    refuse: bool,
    said: Mutex<Vec<String>>,
}

#[async_trait]
impl Connector for Fake {
    fn platform(&self) -> Platform {
        self.platform.unwrap_or(Platform::Twitch)
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities { modes: vec![], can_ban: true, can_timeout: true, can_delete: true }
    }
    async fn send_chat(&self, text: &str, _: Option<&str>) -> ferrocast_connector::Result<()> {
        self.said.lock().unwrap().push(text.into());
        Ok(())
    }
    async fn delete_message(&self, _: &str) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn timeout(&self, _: &str, _: u32, _: Option<&str>) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn ban(&self, _: &str, _: Option<&str>) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn unban(&self, _: &str) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn set_mode(&self, _: ModeChange) -> ferrocast_connector::Result<()> {
        Ok(())
    }
    async fn update_stream_info(&self, info: &StreamInfo) -> ferrocast_connector::Result<Vec<String>> {
        if self.refuse {
            return Err(ConnectorError::RateLimited {
                platform: self.platform(),
                retry_after: std::time::Duration::from_secs(9),
            });
        }
        Ok(info.fields().into_iter().map(String::from).collect())
    }
    async fn search_categories(&self, q: &str) -> ferrocast_connector::Result<Vec<CategoryHit>> {
        Ok(vec![CategoryHit { id: "516575".into(), name: format!("{q}rant"), image_url: None }])
    }
}

struct Running {
    base: String,
    token: String,
    client: reqwest::Client,
    engine: Engine,
    _dir: tempfile::TempDir,
}

impl Running {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client.get(format!("{}/api/v1{path}", self.base)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn send(&self, method: reqwest::Method, path: &str, body: Value) -> reqwest::Response {
        self.client
            .request(method, format!("{}/api/v1{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.send(reqwest::Method::POST, path, body).await
    }
    async fn put(&self, path: &str, body: Value) -> reqwest::Response {
        self.send(reqwest::Method::PUT, path, body).await
    }
    async fn delete(&self, path: &str) -> reqwest::Response {
        self.client.delete(format!("{}/api/v1{path}", self.base)).bearer_auth(&self.token).send().await.unwrap()
    }
}

async fn start() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default())).await.unwrap();
    // Never a real OBS: closed until a test brings the fake.
    let port = closed_port().await;
    engine.save_obs(ObsConfig { host: "127.0.0.1".into(), port }, PasswordChange::Keep).await.unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    Running {
        base: server.base_url(),
        token: server.sessions.desktop_token().to_string(),
        client: reqwest::Client::new(),
        engine,
        _dir: dir,
    }
}

async fn fake_obs(r: &Running) -> ferrocast_testkit::obs::St {
    let st = FakeObs::studio();
    let port = start_obs(st.clone()).await;
    r.engine.save_obs(ObsConfig { host: "127.0.0.1".into(), port }, PasswordChange::Keep).await.unwrap();
    st
}

async fn code(res: reqwest::Response) -> (StatusCode, String) {
    let status = res.status();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    (status, v["error"]["code"].as_str().unwrap_or("<no error>").to_string())
}

async fn body(res: reqwest::Response) -> (StatusCode, Value) {
    let s = res.status();
    (s, res.json().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn every_studio_route_needs_the_session() {
    let r = start().await;
    for path in [
        "/counters",
        "/quotes",
        "/modules",
        "/stream-info",
        "/show",
        "/show/preflight",
        "/obs/scenes",
        "/obs/stream",
        "/moments/lane",
        "/moments/markers/export",
    ] {
        let res = r.client.get(format!("{}/api/v1{path}", r.base)).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn counters_routes_and_their_errors() {
    let r = start().await;
    let (s, c) = body(r.post("/counters", json!({ "name": "Boss Deaths", "value": 3 })).await).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(
        (c["name"].as_str(), c["value"].as_i64(), c["command"].as_str()),
        (Some("boss_deaths"), Some(3), Some("!boss_deaths"))
    );
    assert_eq!(
        code(r.post("/counters", json!({ "name": "boss deaths" })).await).await,
        (StatusCode::CONFLICT, "conflict".into())
    );
    assert_eq!(code(r.post("/counters", json!({ "name": "!!" })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.post("/counters", json!({ "name": "x", "command": 5 })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        code(r.post("/counters", json!({ "name": "y", "reply": "{bad" })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let no_json =
        r.client.post(format!("{}/api/v1/counters", r.base)).bearer_auth(&r.token).body("{}").send().await.unwrap();
    assert_eq!(code(no_json).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let (s, v) = body(r.post("/counters/boss_deaths/change", json!({ "op": "add", "amount": 2 })).await).await;
    assert_eq!((s, v["value"].as_i64()), (StatusCode::OK, Some(5)));
    let (_, v) = body(r.post("/counters/boss_deaths/change", json!({ "op": "reset" })).await).await;
    assert_eq!(v["value"], 0);
    assert_eq!(
        code(r.post("/counters/boss_deaths/change", json!({ "op": "explode" })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/counters/boss_deaths/change", json!({ "op": "set" })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/counters/boss_deaths/change", json!({ "op": "add", "amount": 9_000_000_000_i64 })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/counters/ghost/change", json!({ "op": "add" })).await).await,
        (StatusCode::NOT_FOUND, "counter_not_found".into())
    );
    let (s, v) = body(r.put("/counters/boss_deaths", json!({ "enabled": false, "value": 7 })).await).await;
    assert_eq!((s, v["enabled"].as_bool(), v["value"].as_i64()), (StatusCode::OK, Some(false), Some(7)));
    assert_eq!(code(r.put("/counters/boss_deaths", json!({ "enabled": "no" })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.put("/counters/ghost", json!({})).await).await.0, StatusCode::NOT_FOUND);
    let (_, list) = body(r.get("/counters").await).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(r.delete("/counters/boss_deaths").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(code(r.delete("/counters/boss_deaths").await).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn quotes_and_modules_routes() {
    let r = start().await;
    let (s, q) = body(r.post("/quotes", json!({ "text": "gg no re" })).await).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(q["added_by"], "Dashboard");
    let id = q["id"].as_i64().unwrap();
    assert_eq!(code(r.post("/quotes", json!({ "text": "  " })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.post("/quotes", json!({ "text": "x".repeat(401) })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.post("/quotes", json!({})).await).await.0, StatusCode::BAD_REQUEST);
    let (s, e) = body(r.put(&format!("/quotes/{id}"), json!({ "text": "edited" })).await).await;
    assert_eq!((s, e["text"].as_str()), (StatusCode::OK, Some("edited")));
    assert_eq!(code(r.put("/quotes/abc", json!({ "text": "x" })).await).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        code(r.put("/quotes/999", json!({ "text": "x" })).await).await,
        (StatusCode::NOT_FOUND, "quote_not_found".into())
    );
    let (_, list) = body(r.get("/quotes").await).await;
    assert_eq!(list[0]["text"], "edited");
    assert_eq!(r.delete(&format!("/quotes/{id}")).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(code(r.delete(&format!("/quotes/{id}")).await).await.0, StatusCode::NOT_FOUND);
    let (_, m) = body(r.get("/modules").await).await;
    assert_eq!(m["eight_ball"]["enabled"], true);
    assert_eq!(m["roulette"]["enabled"], false);
    let (s, m) = body(r.put("/modules", json!({ "roulette": { "enabled": true, "win_percent": 30 } })).await).await;
    assert_eq!((s, m["roulette"]["win_percent"].as_u64()), (StatusCode::OK, Some(30)));
    assert_eq!(m["eight_ball"]["enabled"], true, "other modules kept");
    assert_eq!(
        code(r.put("/modules", json!({ "roulette": { "win_percent": 150 } })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(code(r.put("/modules", json!({ "dice": "off" })).await).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn stream_info_answers_200_207_or_422_with_each_platforms_result() {
    let r = start().await;
    let info = json!({ "info": { "title": "Ranked" } });
    assert_eq!(
        code(r.post("/stream-info/apply", info.clone()).await).await,
        (StatusCode::UNPROCESSABLE_ENTITY, "no_platforms".into())
    );
    r.engine.register_connector(Arc::new(Fake { platform: Some(Platform::Twitch), ..Default::default() }));
    let (s, v) = body(r.post("/stream-info/apply", info.clone()).await).await;
    assert_eq!((s, v["ok"].as_u64()), (StatusCode::OK, Some(1)));
    r.engine.register_connector(Arc::new(Fake { platform: Some(Platform::Kick), refuse: true, ..Default::default() }));
    let (s, v) = body(r.post("/stream-info/apply", info.clone()).await).await;
    assert_eq!(s, StatusCode::MULTI_STATUS);
    let kick = v["results"].as_array().unwrap().iter().find(|x| x["platform"] == "kick").unwrap();
    assert_eq!(kick["error"]["code"], "rate_limited");
    assert!(kick["error"]["hint"].is_string());
    let (s, v) =
        body(r.post("/stream-info/apply", json!({ "info": { "title": "x" }, "platforms": ["kick"] })).await).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["error"]["code"], "stream_info_failed");
    assert_eq!(v["results"][0]["platform"], "kick", "the details come with the error");
    assert_eq!(code(r.post("/stream-info/apply", json!({ "info": {} })).await).await.0, StatusCode::BAD_REQUEST);
    // A platform's own fields: checked like the rest, named by platform; unknown platforms refused.
    let (s, v) = body(
        r.post("/stream-info/apply", json!({ "info": { "title": "x", "per": { "youtube": { "title": "" } } } })).await,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"]["message"].as_str().unwrap().starts_with("per.youtube.title:"), "{v}");
    assert_eq!(
        code(r.post("/stream-info/apply", json!({ "info": { "title": "x", "per": { "tiktok": {} } } })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/stream-info/apply", json!({ "info": { "title": "x".repeat(141) } })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/stream-info/apply", json!({ "info": { "title": "x" }, "platforms": ["tiktok"] })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/stream-info/apply", json!({ "info": { "tags": ["no spaces please"] } })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, view) = body(r.get("/stream-info").await).await;
    assert_eq!(view["history"].as_array().unwrap().len(), 3, "every push is remembered");
    assert_eq!(view["platforms"].as_array().unwrap().len(), 3);
    // Categories
    let (s, v) = body(r.get("/stream-info/categories?platform=twitch&q=valo").await).await;
    assert_eq!((s, v["items"][0]["name"].as_str()), (StatusCode::OK, Some("valorant")));
    assert_eq!(code(r.get("/stream-info/categories?platform=twitch").await).await.0, StatusCode::BAD_REQUEST);
    // What each platform would show for a typed one (the fake finds "valorant" for "valo",
    // which isn't every word typed, so it says there's none).
    let (s, v) = body(r.get("/stream-info/categories/as?q=valo").await).await;
    assert_eq!(s, StatusCode::OK);
    let tw = v["items"].as_array().unwrap().iter().find(|x| x["platform"] == "twitch").unwrap().clone();
    assert!(tw["name"].is_null() && tw["note"].as_str().unwrap().contains("no category called"), "{tw}");
    assert_eq!(code(r.get("/stream-info/categories/as?q=").await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.get("/stream-info/categories?platform=nope&q=x").await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        code(r.get("/stream-info/categories?platform=youtube&q=x").await).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Presets
    let p = json!({ "name": "Ranked", "info": { "title": "Ranked night" } });
    let (s, saved) = body(r.post("/stream-info/presets", p.clone()).await).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(code(r.post("/stream-info/presets", p).await).await.0, StatusCode::CONFLICT);
    assert_eq!(
        code(r.post("/stream-info/presets", json!({ "name": "", "info": { "title": "x" } })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let id = saved["id"].as_str().unwrap();
    let (s, up) = body(
        r.put(&format!("/stream-info/presets/{id}"), json!({ "name": "Ranked 2", "info": { "title": "y" } })).await,
    )
    .await;
    assert_eq!((s, up["name"].as_str()), (StatusCode::OK, Some("Ranked 2")));
    assert_eq!(
        code(r.put("/stream-info/presets/ghost", json!({ "name": "z", "info": { "title": "y" } })).await).await,
        (StatusCode::NOT_FOUND, "preset_not_found".into())
    );
    assert_eq!(r.delete(&format!("/stream-info/presets/{id}")).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(code(r.delete(&format!("/stream-info/presets/{id}")).await).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn show_routes_with_obs_closed_then_open() {
    let r = start().await;
    let (_, pf) = body(r.get("/show/preflight").await).await;
    assert_eq!(pf["ready"], false);
    assert_eq!(pf["checks"][0]["id"], "obs");
    // Neither the Studio nor OBS: the Studio is what to start.
    assert_eq!(pf["checks"][0]["fix"]["href"], "#/studio/golive");
    assert_eq!(
        code(r.post("/show/start", json!({})).await).await,
        (StatusCode::UNPROCESSABLE_ENTITY, "preflight_failed".into())
    );
    assert_eq!(
        code(r.post("/show/preflight/fix", json!({ "action": "unmute:Mic" })).await).await,
        (StatusCode::CONFLICT, "studio_stopped".into())
    );
    assert_eq!(code(r.put("/show/config", json!({ "countdown_s": 3 })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.put("/show/config", json!({ "countdown_s": "soon" })).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        code(r.post("/show/countdown/skip", json!({})).await).await,
        (StatusCode::NOT_FOUND, "no_countdown".into())
    );
    let obs = fake_obs(&r).await;
    let (s, cfg) = body(
        r.put(
            "/show/config",
            json!({ "starting_scene": "Starting Soon", "live_scene": "Gameplay", "countdown_s": 60, "discord": false }),
        )
        .await,
    )
    .await;
    assert_eq!((s, cfg["countdown_s"].as_u64()), (StatusCode::OK, Some(60)));
    assert_eq!(
        code(r.post("/show/preflight/fix", json!({ "action": "launch" })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let (s, run) = body(r.post("/show/start", json!({ "force": true })).await).await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(run["show"]["phase"], "countdown");
    assert_eq!(obs.lock().unwrap().current, "Starting Soon");
    assert_eq!(code(r.post("/show/start", json!({ "force": true })).await).await.0, StatusCode::CONFLICT);
    let (_, cur) = body(r.get("/show").await).await;
    assert!(cur["show"]["countdown_ends_at"].is_i64());
    let (_, c) = body(r.post("/show/countdown/cancel", json!({})).await).await;
    assert_eq!(c["show"]["phase"], "starting");
    let (_, l) = body(r.post("/show/live-scene", json!({})).await).await;
    assert_eq!(l["show"]["phase"], "live");
    assert_eq!(obs.lock().unwrap().current, "Gameplay");
    let (s, end) = body(r.post("/show/end", json!({})).await).await;
    assert_eq!((s, end["show"]["phase"].as_str()), (StatusCode::OK, Some("ended")));
}

/// `POST /show/end`: no body (older callers) keeps the `stop_delay_s` wait; `{ now: true }` stops the
/// stream at once, also on a show already ending (it isn't ended twice); a wrong body is a 400.
#[tokio::test]
async fn ending_a_show_now_stops_the_stream_at_once() {
    let r = start().await;
    let obs = fake_obs(&r).await;
    let cfg = json!({ "start_stream": true, "stop_stream": true, "stop_delay_s": 30, "discord": false, "recap_message": null });
    assert_eq!(r.put("/show/config", cfg).await.status(), StatusCode::OK);
    let bare =
        || async { r.client.post(format!("{}/api/v1/show/end", r.base)).bearer_auth(&r.token).send().await.unwrap() };
    let stop_step =
        |v: &Value| v["show"]["steps"].as_array().unwrap().iter().find(|s| s["id"] == "stop_stream").cloned();
    // No body: as before, the stop waits.
    assert_eq!(r.post("/show/start", json!({ "force": true })).await.status(), StatusCode::CREATED);
    assert!(obs.lock().unwrap().streaming);
    let (s, v) = body(bare().await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(stop_step(&v).unwrap()["status"], "waiting");
    assert!(obs.lock().unwrap().streaming, "still on air");
    // Stop now, on the show that is ending: done at once, one ending (its steps aren't repeated).
    let (s, v) = body(r.post("/show/end", json!({ "now": true })).await).await;
    assert_eq!((s, stop_step(&v).unwrap()["status"].as_str()), (StatusCode::OK, Some("done")));
    assert_eq!(v["show"]["phase"], "ended");
    assert!(!obs.lock().unwrap().streaming);
    // A show running: now ends it and stops it in one go.
    assert_eq!(r.post("/show/start", json!({ "force": true })).await.status(), StatusCode::CREATED);
    assert!(obs.lock().unwrap().streaming);
    let (_, v) = body(r.post("/show/end", json!({ "now": true })).await).await;
    assert_eq!(stop_step(&v).unwrap()["status"], "done");
    assert!(!obs.lock().unwrap().streaming);
    // An empty object is the default; a wrong body is a 400, not a stop.
    assert_eq!(r.post("/show/start", json!({ "force": true })).await.status(), StatusCode::CREATED);
    let (_, v) = body(r.post("/show/end", json!({})).await).await;
    assert_eq!(stop_step(&v).unwrap()["status"], "waiting");
    assert_eq!(code(r.post("/show/end", json!({ "now": "yes" })).await).await.0, StatusCode::BAD_REQUEST);
    assert!(obs.lock().unwrap().streaming);
}

#[tokio::test]
async fn obs_helper_routes_and_their_errors() {
    let r = start().await;
    assert_eq!(code(r.get("/obs/scenes").await).await, (StatusCode::UNPROCESSABLE_ENTITY, "obs_unreachable".into()));
    // Clips use the Studio's replay buffer, else OBS's: with neither, start the Studio.
    assert_eq!(
        code(r.post("/obs/replay/save", json!({})).await).await,
        (StatusCode::CONFLICT, "studio_stopped".into())
    );
    let (_, h) = body(r.get("/obs/health").await).await;
    assert!(h["health"].is_null());
    let obs = fake_obs(&r).await;
    let (s, scenes) = body(r.get("/obs/scenes").await).await;
    assert_eq!((s, scenes["current"].as_str()), (StatusCode::OK, Some("Starting Soon")));
    let (_, inputs) = body(r.get("/obs/inputs").await).await;
    assert!(inputs.as_array().unwrap().iter().any(|i| i["name"] == "Mic"));
    assert_eq!(r.post("/obs/scene", json!({ "scene": "BRB" })).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(obs.lock().unwrap().current, "BRB");
    assert_eq!(
        code(r.post("/obs/scene", json!({ "scene": "Nope" })).await).await,
        (StatusCode::UNPROCESSABLE_ENTITY, "obs_refused".into())
    );
    assert_eq!(code(r.post("/obs/scene", json!({})).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(
        r.post("/obs/source", json!({ "scene": "Gameplay", "item_id": 2, "visible": false })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        code(r.post("/obs/source", json!({ "scene": "Gameplay", "item_id": 99, "visible": false })).await).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        r.post("/obs/input/mute", json!({ "input": "Mic", "muted": true })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert!(obs.lock().unwrap().inputs[0].muted);
    let (s, v) = body(r.post("/obs/replay/save", json!({})).await).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(v["error"]["message"].as_str().unwrap().contains("replay buffer isn't running"));
    assert!(v["error"]["hint"].is_string());
    obs.lock().unwrap().replay_active = true;
    let (s, clip) = body(r.post("/obs/replay/save", json!({ "label": "Ace" })).await).await;
    assert_eq!((s, clip["marker"]["kind"].as_str()), (StatusCode::CREATED, Some("clip")));
    assert_eq!(
        code(r.post("/obs/replay/save", json!({ "label": "x".repeat(201) })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        code(r.post("/obs/brb", json!({ "on": true })).await).await,
        (StatusCode::UNPROCESSABLE_ENTITY, "no_brb_scene".into())
    );
    let (s, _) =
        body(r.put("/obs/switcher", json!({ "brb_scene": "BRB", "hotkeys": ["Gameplay", "BRB"] })).await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        code(r.put("/obs/switcher", json!({ "hotkeys": ["a","b","c","d","e","f","g","h","i","j"] })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let (s, b) = body(r.post("/obs/brb", json!({ "on": true })).await).await;
    assert_eq!((s, b["scene"].as_str()), (StatusCode::OK, Some("BRB")));
    let (s, h) = body(r.post("/obs/health", json!({})).await).await;
    assert_eq!(s, StatusCode::OK);
    assert!(h["health"]["disk_gb"].as_f64().unwrap() > 0.0);
    // Start and stop streaming.
    let (s, b) = body(r.get("/obs/stream").await).await;
    assert_eq!((s, b["streaming"].as_bool()), (StatusCode::OK, Some(false)));
    let (s, b) = body(r.post("/obs/stream", json!({ "on": true })).await).await;
    assert_eq!((s, b["streaming"].as_bool()), (StatusCode::OK, Some(true)));
    assert!(obs.lock().unwrap().streaming);
    let (s, b) = body(r.post("/obs/stream", json!({ "on": false })).await).await;
    assert_eq!((s, b["streaming"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(code(r.post("/obs/stream", json!({})).await).await.0, StatusCode::BAD_REQUEST);
    obs.lock().unwrap().stream_unconfigured = true;
    let res = r.post("/obs/stream", json!({ "on": true })).await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn moments_routes_lane_markers_and_exports() {
    let r = start().await;
    r.engine.patch_settings(json!({ "currency": "INR" }).as_object().unwrap()).await.unwrap();
    let tip = Event::live(
        Platform::Tips,
        Some("t1".into()),
        Millis(0),
        EventKind::Tip {
            actor: Actor::named(Platform::Tips, "Asha"),
            money: ferrocast_core::money::Money::new(100_000, "INR"),
            message: None,
            provider: TipProvider::Razorpay,
            payment_ref: "t1".into(),
            status: PaymentStatus::Captured,
        },
    );
    r.engine.ingest(tip).await;
    let (_, lane) = body(r.get("/moments/lane").await).await;
    let id = lane[0]["id"].as_str().unwrap().to_string();
    assert_eq!(lane[0]["title"], "Asha tipped ₹1,000");
    assert_eq!(r.post(&format!("/moments/lane/{id}/dismiss"), json!({})).await.status(), StatusCode::OK);
    assert_eq!(
        code(r.post(&format!("/moments/lane/{id}/dismiss"), json!({})).await).await,
        (StatusCode::NOT_FOUND, "lane_item_not_found".into())
    );
    assert_eq!(r.post("/moments/lane/dismiss-all", json!({})).await.status(), StatusCode::OK);
    let (s, m) = body(r.post("/moments/markers", json!({ "label": "Funny bit" })).await).await;
    assert_eq!((s, m["kind"].as_str()), (StatusCode::CREATED, Some("manual")));
    assert_eq!(
        code(r.post("/moments/markers", json!({ "label": "x".repeat(201) })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    let (_, list) = body(r.get("/moments/markers?since=0").await).await;
    assert_eq!(list.as_array().unwrap().len(), 2, "the big tip and the manual one");
    assert_eq!(code(r.get("/moments/markers?since=abc").await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.get("/moments/markers?since=99999999999999").await).await.0, StatusCode::BAD_REQUEST);
    let csv = r.get("/moments/markers/export?format=csv&since=0").await;
    assert_eq!(csv.status(), StatusCode::OK);
    assert!(csv.headers()["content-type"].to_str().unwrap().starts_with("text/csv"));
    assert!(csv.headers()["content-disposition"].to_str().unwrap().contains(".csv"));
    let text = csv.text().await.unwrap();
    assert!(text.starts_with("timecode,offset_seconds,kind,label"));
    assert!(text.contains("Funny bit"));
    let txt = r.get("/moments/markers/export?format=txt&since=0").await;
    assert!(txt.text().await.unwrap().contains("Funny bit"));
    assert_eq!(code(r.get("/moments/markers/export?format=pdf").await).await.0, StatusCode::BAD_REQUEST);
    let mid = m["id"].as_i64().unwrap();
    assert_eq!(r.delete(&format!("/moments/markers/{mid}")).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        code(r.delete(&format!("/moments/markers/{mid}")).await).await,
        (StatusCode::NOT_FOUND, "marker_not_found".into())
    );
    assert_eq!(code(r.delete("/moments/markers/x").await).await.0, StatusCode::NOT_FOUND);
    let (s, cfg) = body(r.put("/moments/config", json!({ "big_tip": 1000, "first_chatters": false })).await).await;
    assert_eq!((s, cfg["big_tip"].as_i64()), (StatusCode::OK, Some(1000)));
    assert_eq!(code(r.put("/moments/config", json!({ "volume": 500 })).await).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn smoke_every_studio_screen_loads() {
    let r = start().await;
    for path in [
        "/counters",
        "/quotes",
        "/modules",
        "/stream-info",
        "/show",
        "/show/config",
        "/show/preflight",
        "/obs/health",
        "/obs/switcher",
        "/moments/config",
        "/moments/lane",
        "/moments/markers",
    ] {
        let res = r.get(path).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        let _: Value = res.json().await.unwrap();
    }
}

#[tokio::test]
async fn the_studio_engine_needs_the_desktop_app() {
    let r = start().await;
    let (s, v) = body(r.get("/studio/engine").await).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["available"], false);
    assert!(v["detail"].as_str().is_some_and(|d| d.contains("Ferrocast app")), "{v}");
    for res in [
        r.post("/studio/engine/start", json!({})).await,
        r.get("/studio/engine/kinds").await,
        r.put("/studio/engine/preview", json!({ "rect": { "x": 0, "y": 0, "w": 640, "h": 360 } })).await,
        r.get("/studio/engine/kinds/color_source_v3/defaults").await,
        r.get("/studio/engine/sources").await,
        r.get("/studio/engine/stream").await,
        r.post("/studio/engine/stream", json!({ "on": false })).await,
        r.get("/studio/engine/sources/Back/settings").await,
        r.get("/studio/engine/sources/Back/options").await,
        r.put("/studio/engine/sources/Back/settings", json!({ "settings": { "color": 1 } })).await,
        r.get("/studio/engine/scenes").await,
        r.post("/studio/engine/scenes", json!({ "name": "Gameplay" })).await,
        r.delete("/studio/engine/scenes/Gameplay").await,
        r.post("/studio/engine/scenes/Gameplay/duplicate", json!({ "name": "Gameplay 2" })).await,
        r.post("/studio/engine/scenes/Gameplay/move", json!({ "to": 0 })).await,
        r.post("/studio/engine/scenes/Just%20chatting/current", json!({})).await,
        r.get("/studio/engine/scenes/Gameplay/items").await,
        r.post("/studio/engine/scenes/Gameplay/items", json!({ "kind": "color_source", "name": "Back" })).await,
        r.post("/studio/engine/scenes/Gameplay/items", json!({ "existing": "Back" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "lock" })).await,
        r.get("/studio/engine/scenes/Gameplay/audio").await,
        r.put("/studio/engine/transition", json!({ "kind": "fade_transition", "ms": 300 })).await,
        r.post("/studio/engine/sources/Back/rename", json!({ "name": "Front" })).await,
        r.put("/studio/engine/sources/Mic/audio", json!({ "volume_db": -6.0, "muted": true, "monitor": "only_me" }))
            .await,
        r.get("/studio/engine/sources/Mic/filters").await,
        r.post("/studio/engine/sources/Mic/filters", json!({ "kind": "noise_gate_filter", "name": "Gate" })).await,
        r.delete("/studio/engine/sources/Mic/filters/Gate").await,
        r.post("/studio/engine/sources/Mic/filters/Gate/edit", json!({ "do": "disable" })).await,
        r.get("/studio/engine/sources/Mic/filters/Gate/settings").await,
        r.put("/studio/engine/sources/Mic/filters/Gate/settings", json!({ "settings": {} })).await,
        r.get("/studio/engine/sources/Mic/filters/Gate/options").await,
        r.put("/studio/engine/channels/3", json!({ "kind": "coreaudio_input_capture", "name": "Mic" })).await,
        r.delete("/studio/engine/channels/3").await,
        r.post("/studio/engine/levels", json!({ "names": ["Mic"] })).await,
        r.get("/studio/engine/settings").await,
        r.put("/studio/engine/settings", json!({ "video_kbps": 4500 })).await,
        r.get("/studio/engine/stats").await,
        r.post("/studio/engine/record", json!({ "on": true })).await,
        r.post("/studio/engine/record/pause", json!({ "on": true })).await,
        r.get("/studio/engine/monitoring").await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "flip_h" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "blend_multiply" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "duplicate" })).await,
        r.post("/studio/engine/sources/Mic/paste-filters", json!({ "from": "Cam" })).await,
        r.post("/studio/engine/sources/Alerts/web", json!({ "do": "interact" })).await,
        r.get("/studio/engine/obs-collections").await,
        r.post("/studio/engine/obs-collections/preview", json!({ "id": "Untitled" })).await,
        r.get("/studio/engine/streamlabs-collections").await,
        r.post("/studio/engine/streamlabs-collections/preview", json!({ "id": "sl-1" })).await,
        r.post("/studio/engine/sources/Gameplay/screenshot", json!({})).await,
        r.put(
            "/studio/engine/scenes/Gameplay/transition",
            json!({ "transition": { "kind": "cut_transition", "ms": 0 } }),
        )
        .await,
        r.put("/studio/engine/scenes/Gameplay/transition", json!({ "transition": null })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "scale_lanczos" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "stream_only" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "recording_only" })).await,
        r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "stream_and_recording" })).await,
        r.post("/studio/engine/obs-collections/import", json!({ "id": "Untitled" })).await,
        r.put("/studio/engine/scenes/Gameplay/items/3/box", json!({ "x": 10, "y": 20, "w": 640, "h": 360 })).await,
        r.put(
            "/studio/engine/scenes/Gameplay/items/boxes",
            json!({ "items": [{ "id": 3, "x": 10, "y": 20, "w": 640, "h": 360 }, { "id": 4, "x": 0, "y": 0, "w": 50, "h": 50 }] }),
        )
        .await,
        r.put("/studio/engine/preview/selection", json!({ "scene": "Gameplay", "id": 3 })).await,
        r.put("/studio/engine/preview/selection", json!({ "scene": "Gameplay", "id": 3, "also": [4, 5] })).await,
        r.post("/studio/engine/scenes/Gameplay/items", json!({ "group": "Cam + frame", "items": [3, 4] })).await,
        r.get("/studio/engine/scenes/Gameplay/thumbnail?w=256").await,
        r.put("/studio/engine/scenes/Gameplay/items/3/crop", json!({ "left": 10, "top": 0, "right": 0, "bottom": 20 }))
            .await,
        r.put("/studio/engine/preview/selection", json!({ "scene": null, "id": null })).await,
        r.put("/studio/engine/preview/selection", json!({ "scene": "Gameplay", "id": null, "frames": true })).await,
        r.put("/studio/engine/scenes/Gameplay/items/3/order", json!({ "to": 0 })).await,
        r.put(
            "/studio/engine/preview",
            json!({ "rect": { "x": 0, "y": 0, "w": 800, "h": 500, "canvas": { "x": 80, "y": 50, "w": 640, "h": 360 } } }),
        )
        .await,
        r.post("/studio/engine/pick-file", json!({ "kind": "file", "filter": "Images (*.png)" })).await,
        r.get("/studio/engine/screen-access").await,
        r.post("/studio/engine/screen-access/fix", json!({})).await,
        r.post("/studio/engine/restart", json!({})).await,
        r.post("/studio/engine/projectors", json!({ "what": "multiview" })).await,
        r.delete("/studio/engine/projectors").await,
        r.get("/studio/engine/screens").await,
        r.get("/studio/engine/captions").await,
        r.get("/studio/engine/apps").await,
        r.get("/studio/engine/vertical/follow").await,
        r.put("/studio/engine/vertical/follow", json!({ "scene": "Vertical", "item": 1 })).await,
        r.put("/studio/engine/captions", json!({ "on": true, "source": "Mic" })).await,
        r.put("/studio/engine/captions", json!({ "ask": true })).await,
        r.get("/studio/engine/scenes/Gameplay/items/3/transform").await,
        r.post("/studio/engine/undo", json!({})).await,
        r.put("/studio/engine/studio-mode", json!({ "on": true })).await,
        r.put("/studio/engine/studio-mode/preview", json!({ "scene": "Gameplay" })).await,
        r.post("/studio/engine/studio-mode/transition", json!({})).await,
        r.put("/studio/engine/quick-transitions", json!({ "list": [{ "kind": "cut_transition", "ms": 0 }] })).await,
        r.get("/studio/engine/transitions/obs_stinger_transition/settings").await,
        r.put("/studio/engine/transitions/obs_stinger_transition/settings", json!({ "settings": { "path": "/a.webm" } }))
            .await,
        r.post("/studio/engine/redo", json!({})).await,
        r.put("/studio/engine/preview/cursor", json!({ "cursor": "nwse-resize" })).await,
        r.post("/studio/engine/sources/Camera/record", json!({ "on": true })).await,
        r.put("/studio/engine/scenes/Gameplay/items/3/transform", json!({ "x": 0, "y": 0, "rotation": 0, "scale_x": 1, "scale_y": 1, "alignment": 5, "bounds": "none", "bounds_alignment": 0, "bounds_width": 0, "bounds_height": 0, "crop_left": 0, "crop_top": 0, "crop_right": 0, "crop_bottom": 0 })).await,
    ] {
        assert_eq!(code(res).await, (StatusCode::UNPROCESSABLE_ENTITY, "studio_unavailable".into()));
    }
    // Bad input is refused before anything else.
    let long = "a".repeat(101);
    for bad in ["%0A", long.as_str()] {
        let res = r.post(&format!("/studio/engine/sources/{bad}/record"), json!({ "on": true })).await;
        assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    for bad in ["", "url(x.png), auto", "MOVE", &"a".repeat(33)] {
        let res = r.put("/studio/engine/preview/cursor", json!({ "cursor": bad })).await;
        assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST, "{bad}");
    }
    // Speech models: listed without the desktop app; an unknown one is a 404 (no download
    // is started in tests).
    let list: Value = r.get("/speech/models").await.json().await.unwrap();
    assert_eq!(list.as_array().map(Vec::len), Some(2), "{list}");
    assert_eq!(list[0]["state"], "missing");
    // The transcript: an empty list at first; a long query or a future start is a 400.
    let found: Value = r.get("/transcript?q=giveaway").await.json().await.unwrap();
    assert_eq!(found, json!([]));
    assert_eq!(code(r.get(&format!("/transcript?q={}", "x".repeat(201))).await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.get("/transcript?since=99999999999999").await).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(code(r.get("/transcript?since=soon").await).await.0, StatusCode::BAD_REQUEST);
    for bad in ["huge", "..%2Fetc"] {
        assert_eq!(
            code(r.post(&format!("/speech/models/{bad}"), json!({})).await).await.0,
            StatusCode::NOT_FOUND,
            "{bad}"
        );
    }
    for body in [json!({ "on": true }), json!({ "on": true, "source": " " }), json!({ "on": true, "source": "a\nb" })] {
        let res = r.put("/studio/engine/captions", body.clone()).await;
        assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(code(r.put("/studio/engine/captions", json!({ "on": "yes" })).await).await.0, StatusCode::BAD_REQUEST);
    for body in [
        json!({ "scene": "Vertical" }),
        json!({ "item": 1 }),
        json!({ "scene": "", "item": 1 }),
        json!({ "scene": "V", "item": -2 }),
        json!({ "scene": "V", "item": 1, "speed": 9 }),
    ] {
        let res = r.put("/studio/engine/vertical/follow", body.clone()).await;
        assert_eq!(code(res).await.0, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(code(r.get("/studio/engine/kinds/..%2Fx/options").await).await.0, StatusCode::BAD_REQUEST);
    let bad = r.put("/studio/engine/preview", json!({ "rect": { "x": 0, "y": 0, "w": 0, "h": 360 } })).await;
    assert_eq!(code(bad).await.0, StatusCode::BAD_REQUEST);
    for (bad, what) in [
        (
            r.post("/studio/engine/scenes/Gameplay/items", json!({ "kind": "color_source", "name": "" })).await,
            "empty name",
        ),
        (r.post("/studio/engine/scenes/Gameplay/items", json!({ "fit": true })).await, "nothing to add"),
        (r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "explode" })).await, "unknown edit"),
        (r.post("/studio/engine/scenes/Gameplay/items/x/edit", json!({ "do": "lock" })).await, "id not a number"),
        (r.put("/studio/engine/scenes/Gameplay/items/3/order", json!({ "to": 20000 })).await, "place too far"),
        (r.put("/studio/engine/scenes/Gameplay/items/3/order", json!({ "to": -1 })).await, "place below 0"),
        (r.put("/studio/engine/preview/selection", json!({ "scene": "Gameplay", "id": null })).await, "scene alone"),
        (
            r.put("/studio/engine/preview", json!({ "rect": { "x": 0, "y": 0, "w": 800, "h": 500, "canvas": { "x": 0, "y": 0, "w": 0, "h": 360 } } }))
                .await,
            "canvas 0 wide",
        ),
        (r.put("/studio/engine/sources/Mic/audio", json!({ "volume_db": 99 })).await, "too loud"),
        (r.put("/studio/engine/sources/Mic/audio", json!({ "monitor": "everyone" })).await, "unknown monitor"),
        (r.put("/studio/engine/transition", json!({ "kind": "fade_transition", "ms": 999999 })).await, "too long"),
        (r.put("/studio/engine/channels/9", json!({ "kind": "x", "name": "Mic" })).await, "channel 9"),
        (r.post("/studio/engine/sources/Mic/filters/Gate/edit", json!({ "do": "lock" })).await, "filters don't lock"),
        (r.put("/studio/engine/settings", json!({ "video_kbps": 1 })).await, "bitrate too low"),
        (r.put("/studio/engine/settings", json!({ "fps": "sixty" })).await, "fps not a number"),
        (r.post("/studio/engine/record", json!({})).await, "record without on"),
        (r.post("/studio/engine/sources/Mic/paste-filters", json!({ "from": "Mic" })).await, "paste onto itself"),
        (r.post("/studio/engine/sources/Alerts/web", json!({ "do": "click" })).await, "unknown web act"),
        (r.post("/studio/engine/obs-collections/preview", json!({ "id": "../x" })).await, "preview id with path"),
        (r.post("/studio/engine/obs-collections/import", json!({ "id": "../x" })).await, "id with a path"),
        (r.post("/studio/engine/streamlabs-collections/preview", json!({ "id": "../x" })).await, "sl preview path"),
        (
            r.put("/studio/engine/scenes/Gameplay/items/3/box", json!({ "x": 0, "y": 0, "w": 0, "h": 360 })).await,
            "no width",
        ),
        (r.put("/studio/engine/scenes/Gameplay/items/3/box", json!({ "x": 0, "y": 0 })).await, "no size"),
        (r.put("/studio/engine/scenes/Gameplay/items/boxes", json!({ "items": [] })).await, "no boxes"),
        (
            r.put(
                "/studio/engine/scenes/Gameplay/items/boxes",
                json!({ "items": [{ "id": 3, "x": 0, "y": 0, "w": 0, "h": 5 }] }),
            )
            .await,
            "a box with no width",
        ),
        (
            r.put(
                "/studio/engine/scenes/Gameplay/items/boxes",
                json!({ "items": [{ "id": 3, "x": 0, "y": 0, "w": 5, "h": 5 }, { "id": 3, "x": 1, "y": 1, "w": 5, "h": 5 }] }),
            )
            .await,
            "the same item twice",
        ),
        (r.post("/studio/engine/scenes/Gameplay/items", json!({ "group": "G", "items": [] })).await, "group of nothing"),
        (r.get("/studio/engine/scenes/Gameplay/thumbnail?w=10").await, "thumbnail too small"),
        (r.get("/studio/engine/scenes/Gameplay/thumbnail?w=5000").await, "thumbnail too big"),
        (
            r.put("/studio/engine/scenes/Gameplay/items/3/crop", json!({ "left": -1, "top": 0, "right": 0, "bottom": 0 }))
                .await,
            "negative crop",
        ),
        (r.put("/studio/engine/scenes/Gameplay/items/3/crop", json!({ "left": 5 })).await, "half a crop"),
        (r.put("/studio/engine/preview/selection", json!({ "scene": "Gameplay" })).await, "scene without id"),
        (r.post("/studio/engine/pick-file", json!({ "kind": "run" })).await, "unknown dialog"),
        (r.post("/studio/engine/projectors", json!({ "what": "source" })).await, "source without a name"),
        (r.post("/studio/engine/projectors", json!({ "what": "wall" })).await, "unknown projector"),
        (r.put("/studio/engine/scenes/Gameplay/items/3/transform", json!({ "x": 0 })).await, "half a transform"),
        (r.get("/studio/engine/transitions/boom/settings").await, "not a transition"),
        (
            r.post("/studio/engine/studio-mode/transition", json!({ "quick": { "kind": "boom", "ms": 0 } })).await,
            "bad quick",
        ),
        (
            r.put(
                "/studio/engine/scenes/Gameplay/transition",
                json!({ "transition": { "kind": "fade_transition", "ms": 99999 } }),
            )
            .await,
            "scene transition too long",
        ),
        (
            r.put(
                "/studio/engine/scenes/Gameplay/transition",
                json!({ "transition": { "kind": "x_transition", "ms": 1 } }),
            )
            .await,
            "unknown scene transition",
        ),
        (r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "blend_glow" })).await, "unknown blend"),
        (
            r.post("/studio/engine/scenes/Gameplay/items/3/edit", json!({ "do": "both" })).await,
            "a word for where an item shows that isn't one",
        ),
    ] {
        assert_eq!(code(bad).await.0, StatusCode::BAD_REQUEST, "{what}");
    }
}

/// A Studio whose edit queue is never needed: levels come straight from "the engine", and say
/// which window they were read over.
#[derive(Debug)]
struct LevelsStudio;

#[async_trait]
impl ferrocast_engine::studio_host::StudioHost for LevelsStudio {
    async fn status(&self) -> ferrocast_engine::studio_host::StudioStatus {
        ferrocast_engine::studio_host::StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({}))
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
        // The Studio's queue: waits far longer than any poll, so a handler that used it would time out.
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok(json!({}))
    }
    async fn settings(&self) -> ferrocast_engine::studio_host::StudioSettings {
        ferrocast_engine::studio_host::StudioSettings::default()
    }
    async fn set_settings(&self, _s: ferrocast_engine::studio_host::StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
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
        Ok(Value::Null)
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
        Ok(Value::Null)
    }
    async fn preview_obs(&self, id: String) -> Result<Value, String> {
        match id.as_str() {
            "Untitled" => Ok(json!({
                "source": "obs",
                "id": "Untitled",
                "name": "Untitled",
                "scenes": 2,
                "sources": 4,
                "web_pages": 1,
                "scene_names": ["Main", "BRB"],
                "truncated_scenes": 0,
                "device_resets": [],
                "skipped": [],
                "skipped_total": 0,
                "missing": []
            })),
            "broken" => Err("OBS's scene collection \"broken\" couldn't be read because the JSON is damaged.".into()),
            _ => Err(format!("OBS's scene collection \"{id}\" isn't there any more.")),
        }
    }
    async fn preview_streamlabs(&self, id: String) -> Result<Value, String> {
        match id.as_str() {
            "sl-main" => Ok(json!({
                "source": "streamlabs",
                "id": "sl-main",
                "name": "SL Main",
                "scenes": 1,
                "sources": 2,
                "web_pages": 1,
                "scene_names": ["Live"],
                "truncated_scenes": 0,
                "device_resets": [],
                "skipped": [],
                "skipped_total": 0,
                "missing": []
            })),
            _ => Err("That Streamlabs scene collection isn't there any more.".into()),
        }
    }
    fn levels_now(&self, names: &[String], fast: bool) -> Option<Value> {
        Some(json!({ names[0].clone(): { "peak": [if fast { -6.0 } else { -20.0 }, -6.0] } }))
    }
    fn levels_vertical_now(&self, names: &[String], fast: bool) -> Option<Value> {
        Some(json!({ names[0].clone(): { "peak": [if fast { -16.0 } else { -30.0 }, -16.0] } }))
    }
}

#[tokio::test]
async fn levels_use_the_slow_window_unless_fast_is_asked_and_never_wait_for_the_queue() {
    let r = start().await;
    r.engine.set_studio_host(Arc::new(LevelsStudio));
    let ask = |req: Value| async {
        let t0 = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            r.send(reqwest::Method::POST, "/studio/engine/levels", req),
        )
        .await
        .expect("levels waited for the Studio queue");
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        body(res).await
    };
    let (s, v) = ask(json!({ "names": ["Mic"] })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-20.0)), "no window: the 300 ms one");
    let (s, v) = ask(json!({ "names": ["Mic"], "window": "slow" })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-20.0)));
    let (s, v) = ask(json!({ "names": ["Mic"], "window": "fast" })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-6.0)), "fast: the short window");
    let (s, v) = ask(json!({ "names": ["Mic"], "window": "bogus" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("window"), "{v}");
}

/// `canvas: "vertical"` reads the sound as the vertical canvas's mix hears it, again straight from
/// the engine; main (or nothing) is as before; anything else is a 400 that says so.
#[tokio::test]
async fn levels_can_be_read_for_the_vertical_canvas() {
    let r = start().await;
    r.engine.set_studio_host(Arc::new(LevelsStudio));
    let ask = |req: Value| async { body(r.send(reqwest::Method::POST, "/studio/engine/levels", req).await).await };
    let (s, v) = ask(json!({ "names": ["Mic"], "canvas": "vertical" })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-30.0)));
    let (s, v) = ask(json!({ "names": ["Mic"], "canvas": "vertical", "window": "fast" })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-16.0)));
    let (s, v) = ask(json!({ "names": ["Mic"], "canvas": "main" })).await;
    assert_eq!((s, v["Mic"]["peak"][0].as_f64()), (StatusCode::OK, Some(-20.0)));
    let (s, _) = ask(json!({ "names": ["Mic"], "canvas": "tall" })).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "an unknown canvas");
}

/// The mixer's list and a fader move carry the canvas to the Studio; the vertical canvas takes
/// only a volume and a mute, and a canvas that is neither is refused with its words.
#[tokio::test]
async fn the_mixer_routes_carry_the_canvas() {
    use ferrocast_engine::studio_host::{AudioCanvas, StudioAct};
    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host.clone());
    assert_eq!(r.get("/studio/engine/scenes/Tall/audio").await.status(), StatusCode::OK);
    assert_eq!(r.get("/studio/engine/scenes/Tall/audio?canvas=vertical").await.status(), StatusCode::OK);
    let res = r.get("/studio/engine/scenes/Tall/audio?canvas=sideways").await;
    let (s, v) = body(res).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(v["error"]["message"].as_str().unwrap_or("").contains("canvas"), "{v}");
    assert_eq!(
        r.put("/studio/engine/sources/Mic/audio", json!({ "canvas": "vertical", "volume_db": -6.0, "muted": true }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        r.put("/studio/engine/sources/Mic/audio", json!({ "volume_db": -3.0 })).await.status(),
        StatusCode::NO_CONTENT
    );
    for bad in [
        json!({ "canvas": "vertical", "balance": 0.2 }),
        json!({ "canvas": "vertical", "tracks": [2] }),
        json!({ "canvas": "vertical", "monitor": "only_me" }),
        json!({ "canvas": "sideways", "volume_db": 0 }),
        json!({ "canvas": "vertical", "volume_db": 99 }),
    ] {
        let res = r.put("/studio/engine/sources/Mic/audio", bad.clone()).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let acts = host.acts.lock().unwrap().clone();
    let canvases: Vec<AudioCanvas> = acts
        .iter()
        .filter_map(|a| match a {
            StudioAct::Audio { canvas, .. } => Some(*canvas),
            StudioAct::SetAudio { change, .. } => Some(change.canvas),
            _ => None,
        })
        .collect();
    assert_eq!(
        canvases,
        [AudioCanvas::Main, AudioCanvas::Vertical, AudioCanvas::Vertical, AudioCanvas::Main],
        "main when nothing is said; refused asks never reach the Studio"
    );
}

/// `vertical_linked` rides on the vertical canvas's PUT: refused on the main one and with a value
/// when it links, and the audio list's rows say it. The shortcut-only `everywhere` is never taken.
#[tokio::test]
async fn the_mixer_routes_carry_the_vertical_link() {
    use ferrocast_engine::studio_host::{AudioCanvas, StudioAct};
    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host.clone());
    let put = |b: Value| r.put("/studio/engine/sources/Mic/audio", b);
    assert_eq!(put(json!({ "canvas": "vertical", "vertical_linked": true })).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(put(json!({ "canvas": "vertical", "vertical_linked": false })).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        put(json!({ "canvas": "vertical", "vertical_linked": false, "volume_db": -9.0 })).await.status(),
        StatusCode::NO_CONTENT
    );
    for bad in [
        json!({ "vertical_linked": true }),
        json!({ "canvas": "main", "vertical_linked": false }),
        json!({ "canvas": "vertical", "vertical_linked": true, "muted": true }),
        json!({ "canvas": "vertical", "vertical_linked": "yes" }),
    ] {
        let (s, v) = body(put(bad.clone()).await).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}: {v}");
    }
    assert_eq!(put(json!({ "muted": true, "everywhere": true })).await.status(), StatusCode::NO_CONTENT);
    let acts = host.acts.lock().unwrap().clone();
    let links: Vec<(AudioCanvas, Option<bool>, bool)> = acts
        .iter()
        .filter_map(|a| match a {
            StudioAct::SetAudio { change, .. } => Some((change.canvas, change.vertical_linked, change.everywhere)),
            _ => None,
        })
        .collect();
    assert_eq!(
        links,
        [
            (AudioCanvas::Vertical, Some(true), false),
            (AudioCanvas::Vertical, Some(false), false),
            (AudioCanvas::Vertical, Some(false), false),
            (AudioCanvas::Main, None, false),
        ],
        "refused asks never reach the Studio, and a body can't ask for everywhere"
    );
}

/// "Everywhere" is per picture (3.8.3): the channel PUT takes a switch for each picture (both on
/// when left out), the audio PUT changes them, and DELETE can take a sound off one picture.
#[tokio::test]
async fn the_channel_routes_carry_the_pictures_a_sound_plays_everywhere_on() {
    use ferrocast_engine::studio_host::{AudioCanvas, StudioAct};
    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host.clone());
    let dev = |extra: Value| {
        let mut b = json!({ "kind": "coreaudio_input_capture", "name": "Mic" });
        b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        b
    };
    assert_eq!(r.put("/studio/engine/channels/3", dev(json!({}))).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        r.put("/studio/engine/channels/4", dev(json!({ "global_main": true, "global_vertical": false })))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(r.delete("/studio/engine/channels/4?canvas=vertical").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(r.delete("/studio/engine/channels/4").await.status(), StatusCode::NO_CONTENT);
    for bad in [
        r.put("/studio/engine/channels/3", dev(json!({ "global_main": false, "global_vertical": false }))).await,
        r.put("/studio/engine/channels/3", dev(json!({ "global_main": "yes" }))).await,
        r.delete("/studio/engine/channels/3?canvas=sideways").await,
    ] {
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    }
    let put = |b: Value| r.put("/studio/engine/sources/Mic/audio", b);
    assert_eq!(put(json!({ "global_vertical": true })).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(put(json!({ "canvas": "vertical", "global_main": true })).await.status(), StatusCode::BAD_REQUEST);
    let acts = host.acts.lock().unwrap().clone();
    let channels: Vec<_> = acts
        .iter()
        .filter_map(|a| match a {
            StudioAct::SetChannel { channel, device, global_main, global_vertical, canvas } => {
                Some((*channel, device.is_some(), *global_main, *global_vertical, *canvas))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        channels,
        [
            (3, true, None, None, None),
            (4, true, Some(true), Some(false), None),
            (4, false, None, None, Some(AudioCanvas::Vertical)),
            (4, false, None, None, None),
        ],
        "both pictures when nothing is said; refused asks never reach the Studio"
    );
    assert!(
        acts.iter().any(|a| matches!(a, StudioAct::SetAudio { change, .. } if change.global_vertical == Some(true)))
    );
}

#[derive(Debug, Default)]
struct ItemFilterHost {
    acts: std::sync::Mutex<Vec<ferrocast_engine::studio_host::StudioAct>>,
}

#[async_trait]
impl ferrocast_engine::studio_host::StudioHost for ItemFilterHost {
    async fn status(&self) -> ferrocast_engine::studio_host::StudioStatus {
        ferrocast_engine::studio_host::StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({}))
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
    async fn settings(&self) -> ferrocast_engine::studio_host::StudioSettings {
        ferrocast_engine::studio_host::StudioSettings::default()
    }
    async fn set_settings(&self, _s: ferrocast_engine::studio_host::StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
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
        Ok(Value::Null)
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
        Ok(Value::Null)
    }
    async fn preview_obs(&self, id: String) -> Result<Value, String> {
        match id.as_str() {
            "Untitled" => Ok(json!({
                "source": "obs",
                "id": "Untitled",
                "name": "Untitled",
                "scenes": 2,
                "sources": 4,
                "web_pages": 1,
                "scene_names": ["Main", "BRB"],
                "truncated_scenes": 0,
                "device_resets": [],
                "skipped": [],
                "skipped_total": 0,
                "missing": []
            })),
            "broken" => Err("OBS's scene collection \"broken\" couldn't be read because the JSON is damaged.".into()),
            _ => Err(format!("OBS's scene collection \"{id}\" isn't there any more.")),
        }
    }
    async fn preview_streamlabs(&self, id: String) -> Result<Value, String> {
        match id.as_str() {
            "sl-main" => Ok(json!({
                "source": "streamlabs",
                "id": "sl-main",
                "name": "SL Main",
                "scenes": 1,
                "sources": 2,
                "web_pages": 1,
                "scene_names": ["Live"],
                "truncated_scenes": 0,
                "device_resets": [],
                "skipped": [],
                "skipped_total": 0,
                "missing": []
            })),
            _ => Err("That Streamlabs scene collection isn't there any more.".into()),
        }
    }
    async fn act(&self, act: ferrocast_engine::studio_host::StudioAct) -> Result<Value, String> {
        self.acts.lock().unwrap().push(act.clone());
        match act {
            ferrocast_engine::studio_host::StudioAct::Filters { .. } => {
                Ok(json!([{ "name": "Round", "kind": "ferrocast_rounded_corners", "enabled": true, "scope": "item" }]))
            }
            ferrocast_engine::studio_host::StudioAct::SetItemFilterScope { own, .. } => {
                Ok(json!({ "id": 3, "name": "Cam", "own_filters": own }))
            }
            ferrocast_engine::studio_host::StudioAct::FilterSettings { .. } => Ok(json!({ "radius": 12 })),
            ferrocast_engine::studio_host::StudioAct::FilterOptions { .. } => Ok(json!([])),
            ferrocast_engine::studio_host::StudioAct::SourcePicture { .. } => Ok(json!({ "image": null })),
            _ => Ok(Value::Null),
        }
    }
}

#[tokio::test]
async fn item_filter_routes_forward_item_target_and_validate_queries() {
    use ferrocast_engine::studio_host::{FilterEdit, ItemTarget, StudioAct};

    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host.clone());

    assert_eq!(r.get("/studio/engine/scenes/Vertical/items/3/filters").await.status(), StatusCode::OK);
    assert_eq!(
        r.post(
            "/studio/engine/scenes/Vertical/items/3/filters",
            json!({ "kind": "ferrocast_rounded_corners", "name": "Round" })
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        r.put("/studio/engine/scenes/Vertical/items/3/filters/scope", json!({ "own": true })).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.post("/studio/engine/scenes/Vertical/items/3/filters/Round/edit", json!({ "do": "disable" })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(r.get("/studio/engine/scenes/Vertical/items/3/filters/Round/settings").await.status(), StatusCode::OK);
    assert_eq!(
        r.put("/studio/engine/scenes/Vertical/items/3/filters/Round/settings", json!({ "settings": { "radius": 8 } }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(r.get("/studio/engine/scenes/Vertical/items/3/filters/Round/options").await.status(), StatusCode::OK);
    assert_eq!(
        r.post("/studio/engine/scenes/Vertical/items/3/paste-filters", json!({ "from": "Cam" })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(r.delete("/studio/engine/scenes/Vertical/items/3/filters/Round").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        r.get("/studio/engine/scenes/Vertical/items/3/picture?w=256&filters=true").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.get("/studio/engine/sources/Cam/picture?w=256&filters=true&scene=Vertical&item=3").await.status(),
        StatusCode::OK
    );

    // Unpaired scene/item query params must be rejected with 400.
    assert_eq!(
        r.get("/studio/engine/sources/Cam/picture?w=256&filters=true&scene=Vertical").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        r.get("/studio/engine/sources/Cam/picture?w=256&filters=true&item=3").await.status(),
        StatusCode::BAD_REQUEST
    );

    let acts = host.acts.lock().unwrap().clone();
    let expected = Some(ItemTarget { scene: "Vertical".into(), id: 3 });
    assert!(matches!(&acts[0], StudioAct::Filters { item, .. } if item == &expected));
    assert!(matches!(&acts[2], StudioAct::SetItemFilterScope { scene, id: 3, own: true } if scene == "Vertical"));
    assert!(matches!(&acts[3], StudioAct::EditFilter { edit: FilterEdit::Disable, item, .. } if item == &expected));
    assert!(matches!(&acts[10], StudioAct::SourcePicture { filters: true, item, .. } if item == &expected));
}

#[tokio::test]
async fn headless_overlay_pack_routes_preview_import_and_undo() {
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    let r = start().await;

    // Headless library listing works even with no desktop StudioHost attached.
    let list_res = r.get("/studio/engine/library/collections").await;
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_body: Value = list_res.json().await.unwrap();
    assert_eq!(list_body["current"], "untitled");

    let cfg = json!({
        "schemaVersion": 2,
        "nodeType": "RootNode",
        "data": {
            "scenes": {
                "data": {
                    "items": [
                        {
                            "name": "Starter",
                            "sceneId": "s1",
                            "slots": {
                                "data": {
                                    "items": [
                                        {
                                            "id": "w1",
                                            "name": "Chat Widget",
                                            "sceneNodeType": "item",
                                            "x": 0.02,
                                            "y": 0.4,
                                            "scaleX": 1.0 / 1920.0,
                                            "scaleY": 1.0 / 1080.0,
                                            "content": { "nodeType": "WidgetNode", "data": { "type": "ChatBox" } }
                                        }
                                    ]
                                }
                            }
                        }
                    ]
                }
            }
        }
    });
    let mut zw = ZipWriter::new(Cursor::new(Vec::new()));
    zw.start_file("config.json", SimpleFileOptions::default()).unwrap();
    zw.write_all(&serde_json::to_vec(&cfg).unwrap()).unwrap();
    let zip_bytes = zw.finish().unwrap().into_inner();

    let form = reqwest::multipart::Form::new()
        .part("file", reqwest::multipart::Part::bytes(zip_bytes).file_name("RoutePack.overlay"));
    let prev_res = r
        .client
        .post(format!("{}/api/v1/studio/engine/library/collections/overlay/preview", r.base))
        .bearer_auth(&r.token)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(prev_res.status(), StatusCode::OK);
    let preview: Value = prev_res.json().await.unwrap();
    let preview_id = preview["preview_id"].as_str().unwrap().to_string();
    assert_eq!(preview["suggested_name"], "RoutePack");

    let imp_res =
        r.post("/studio/engine/library/collections/overlay/import", json!({ "preview_id": preview_id })).await;
    assert_eq!(imp_res.status(), StatusCode::CREATED);
    let imported: Value = imp_res.json().await.unwrap();
    let undo_token = imported["undo_token"].as_str().unwrap().to_string();
    assert_eq!(imported["overlays_created"].as_array().map(Vec::len), Some(1));

    let after_list: Value = r.get("/studio/engine/library/collections").await.json().await.unwrap();
    assert_eq!(after_list["current"], imported["id"]);

    let undo_res = r.post("/studio/engine/library/collections/overlay/undo", json!({ "undo_token": undo_token })).await;
    assert_eq!(undo_res.status(), StatusCode::OK);
    let restored_list: Value = r.get("/studio/engine/library/collections").await.json().await.unwrap();
    assert_eq!(restored_list["current"], "untitled");

    // Bad upload type returns 415.
    let bad_form = reqwest::multipart::Form::new()
        .part("file", reqwest::multipart::Part::bytes(b"not a zip".to_vec()).file_name("broken.overlay"));
    let bad_res = r
        .client
        .post(format!("{}/api/v1/studio/engine/library/collections/overlay/preview", r.base))
        .bearer_auth(&r.token)
        .multipart(bad_form)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// A Studio that keeps performance mode (the preview paused) and nothing else.
#[derive(Debug, Default)]
struct PausedHost {
    paused: std::sync::atomic::AtomicBool,
    acts: Mutex<Vec<ferrocast_engine::studio_host::StudioAct>>,
}

#[async_trait]
impl ferrocast_engine::studio_host::StudioHost for PausedHost {
    async fn status(&self) -> ferrocast_engine::studio_host::StudioStatus {
        ferrocast_engine::studio_host::StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn options(&self, _kind: String) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn preview(&self, _rect: Option<ferrocast_engine::studio_host::PreviewRect>) -> Result<(), String> {
        Ok(())
    }
    async fn set_preview_paused(&self, paused: bool) -> Result<(), String> {
        self.paused.store(paused, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn preview_paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn defaults(&self, _kind: String) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn act(&self, act: ferrocast_engine::studio_host::StudioAct) -> Result<Value, String> {
        use ferrocast_engine::studio_host::StudioAct as A;
        let out = match &act {
            A::CopySource { .. } => json!({ "item": { "name": "Cam" }, "sources": [{ "name": "Cam" }] }),
            A::CopyFilters { name, .. } => json!({ "filters": [{ "name": "Gate" }], "from": name }),
            A::PasteSource { .. } => json!({ "item": { "id": 9 }, "notes": ["a note"] }),
            A::PasteFilterClip { .. } => json!({ "notes": [] }),
            _ => Value::Null,
        };
        self.acts.lock().unwrap().push(act);
        Ok(out)
    }
    async fn settings(&self) -> ferrocast_engine::studio_host::StudioSettings {
        ferrocast_engine::studio_host::StudioSettings::default()
    }
    async fn set_settings(&self, _s: ferrocast_engine::studio_host::StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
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
        Ok(Value::Null)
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
        Ok(Value::Null)
    }
}

#[tokio::test]
async fn performance_mode_pauses_the_preview_and_says_so_without_the_desktop_app() {
    let r = start().await;
    // No desktop app: the same plain 422 as every other Studio route.
    for res in [
        r.get("/studio/engine/preview/pause").await,
        r.put("/studio/engine/preview/pause", json!({ "paused": true })).await,
    ] {
        assert_eq!(code(res).await, (StatusCode::UNPROCESSABLE_ENTITY, "studio_unavailable".into()));
    }
    let host = Arc::new(PausedHost::default());
    r.engine.set_studio_host(host.clone());
    let (s, v) = body(r.get("/studio/engine/preview/pause").await).await;
    assert_eq!((s, v["paused"].as_bool()), (StatusCode::OK, Some(false)), "{v}");
    for (ask, now) in [(true, true), (true, true), (false, false), (false, false)] {
        let (s, v) = body(r.put("/studio/engine/preview/pause", json!({ "paused": ask })).await).await;
        assert_eq!((s, v["paused"].as_bool()), (StatusCode::OK, Some(now)), "{v}");
    }
    // A body that isn't `{ paused: bool }` is a 400 with a plain message, and changes nothing.
    r.put("/studio/engine/preview/pause", json!({ "paused": true })).await;
    for bad in [json!({}), json!({ "paused": "yes" }), json!({ "paused": null })] {
        let res = r.put("/studio/engine/preview/pause", bad.clone()).await;
        assert!(res.status().is_client_error(), "{bad}");
    }
    assert!(host.paused.load(std::sync::atomic::Ordering::SeqCst));
    // It never touched the scenes, the stream or a recording.
    assert!(host.acts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn copy_and_paste_over_the_api_with_every_error() {
    let r = start().await;
    // Nothing copied: a typed 404 with what to do, with or without the desktop app.
    let res = r.get("/studio/engine/clipboard").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["error"]["code"], "clipboard_empty", "{v}");
    assert!(v["error"]["hint"].as_str().is_some_and(|h| h.contains("Copy")), "{v}");
    for res in [
        r.post("/studio/engine/clipboard/source", json!({ "scene": "Main", "id": 1 })).await,
        r.post("/studio/engine/clipboard/filters", json!({ "name": "Mic" })).await,
    ] {
        assert_eq!(code(res).await, (StatusCode::UNPROCESSABLE_ENTITY, "studio_unavailable".into()));
    }
    assert_eq!(
        code(r.post("/studio/engine/clipboard/paste/source", json!({ "scene": "Main" })).await).await,
        (StatusCode::NOT_FOUND, "clipboard_empty".into()),
        "an empty clipboard is its own 404, before the app is asked"
    );
    let host = Arc::new(PausedHost::default());
    r.engine.set_studio_host(host.clone());
    // Bodies that aren't what the route takes: 400, nothing copied.
    for (path, bad) in [
        ("/studio/engine/clipboard/source", json!({})),
        ("/studio/engine/clipboard/source", json!({ "scene": "Main", "id": "one" })),
        ("/studio/engine/clipboard/filters", json!({ "name": 3 })),
        ("/studio/engine/clipboard/paste/source", json!({})),
    ] {
        assert!(r.post(path, bad.clone()).await.status().is_client_error(), "{path} {bad}");
    }
    assert_eq!(
        code(r.post("/studio/engine/clipboard/source", json!({ "scene": "", "id": 1 })).await).await.0,
        StatusCode::BAD_REQUEST
    );
    // Copy a source, read it back, paste it twice.
    let (s, v) = body(r.post("/studio/engine/clipboard/source", json!({ "scene": "Main", "id": 1 })).await).await;
    assert_eq!((s, v["kind"].as_str(), v["count"].as_u64()), (StatusCode::OK, Some("source"), Some(1)), "{v}");
    let (s, v) = body(r.get("/studio/engine/clipboard").await).await;
    assert_eq!((s, v["name"].as_str()), (StatusCode::OK, Some("Cam")), "{v}");
    for _ in 0..2 {
        let (s, v) = body(r.post("/studio/engine/clipboard/paste/source", json!({ "scene": "Two" })).await).await;
        assert_eq!((s, v["notes"][0].as_str()), (StatusCode::OK, Some("a note")), "{v}");
    }
    // Filters in the clipboard are not a source: a 400 that says so.
    let (s, v) = body(r.post("/studio/engine/clipboard/filters", json!({ "name": "Mic" })).await).await;
    assert_eq!((s, v["kind"].as_str()), (StatusCode::OK, Some("filters")), "{v}");
    let res = r.post("/studio/engine/clipboard/paste/source", json!({ "scene": "Two" })).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let (s, v) = body(
        r.post("/studio/engine/clipboard/paste/filters", json!({ "name": "", "item": { "scene": "Main", "id": 2 } }))
            .await,
    )
    .await;
    assert_eq!((s, v["notes"].is_array()), (StatusCode::OK, true), "{v}");
    // Clearing empties it (twice is fine); a session is needed for all of it.
    for _ in 0..2 {
        assert_eq!(r.delete("/studio/engine/clipboard").await.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(r.get("/studio/engine/clipboard").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        r.client.get(format!("{}/api/v1/studio/engine/clipboard", r.base)).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn import_preview_routes_validate_and_forward() {
    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host);

    let obs_ok = r.post("/studio/engine/obs-collections/preview", json!({ "id": "Untitled" })).await;
    assert_eq!(obs_ok.status(), StatusCode::OK);
    let body: Value = obs_ok.json().await.unwrap();
    assert_eq!(body["scenes"], 2);
    assert_eq!(body["web_pages"], 1);

    let sl_ok = r.post("/studio/engine/streamlabs-collections/preview", json!({ "id": "sl-main" })).await;
    assert_eq!(sl_ok.status(), StatusCode::OK);
    let sl_body: Value = sl_ok.json().await.unwrap();
    assert_eq!(sl_body["source"], "streamlabs");

    assert_eq!(
        r.post("/studio/engine/obs-collections/preview", json!({ "id": "../bad" })).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        r.post("/studio/engine/obs-collections/preview", json!({ "id": "missing" })).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        r.post("/studio/engine/obs-collections/preview", json!({ "id": "broken" })).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        r.post("/studio/engine/streamlabs-collections/preview", json!({ "id": "missing" })).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[derive(Debug, Default)]
struct BenchRouteHost {
    live: std::sync::atomic::AtomicBool,
    settings: std::sync::Mutex<ferrocast_engine::studio_host::StudioSettings>,
}

#[async_trait]
impl ferrocast_engine::studio_host::StudioHost for BenchRouteHost {
    async fn status(&self) -> ferrocast_engine::studio_host::StudioStatus {
        ferrocast_engine::studio_host::StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({ "encoders": [] }))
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
        Ok(Value::Null)
    }
    async fn settings(&self) -> ferrocast_engine::studio_host::StudioSettings {
        self.settings.lock().unwrap().clone()
    }
    async fn set_settings(&self, s: ferrocast_engine::studio_host::StudioSettings) -> Result<Option<String>, String> {
        *self.settings.lock().unwrap() = s;
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(json!({
            "engine": { "cpu": 10.0, "fps": 60, "frame_ms": 2.0, "lagged": 0, "skipped": 0, "frames": 600, "memory_mb": 100 },
            "canvas": { "width": 1920, "height": 1080, "fps": 60 },
            "stream": { "active": self.live.load(std::sync::atomic::Ordering::Relaxed), "dropped": 0, "reconnecting": false, "bytes": 0, "frames": 0, "error": null },
            "record": { "active": false }
        }))
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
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
        Ok(Value::Null)
    }
    async fn stream_stop(&self) -> Result<(), String> {
        Ok(())
    }
    async fn stream_stats(&self) -> Result<Value, String> {
        if self.live.load(std::sync::atomic::Ordering::Relaxed) {
            Ok(json!({ "active": true }))
        } else {
            Ok(Value::Null)
        }
    }
    async fn obs_collections(&self) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn import_obs(&self, _id: String) -> Result<Value, String> {
        Ok(Value::Null)
    }
}

#[tokio::test]
async fn auto_config_benchmark_and_rollback_routes_enforce_guards_and_state_machine() {
    let r = start().await;
    let host = Arc::new(BenchRouteHost::default());
    host.settings.lock().unwrap().video_kbps = 3200;
    r.engine.set_studio_host(host.clone());
    r.engine.set_auto_config_timing_for_test(ferrocast_engine::studio::encoder_bench::BenchTiming::fast_test());

    let (s, v) = body(r.get("/studio/engine/auto-config").await).await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("idle")));

    assert_eq!(
        r.post("/studio/engine/auto-config/benchmark", json!({ "mode": "bad" })).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        r.post("/studio/engine/auto-config/benchmark", json!({ "fps_preference": 45 })).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Refuses 409 when live.
    host.live.store(true, std::sync::atomic::Ordering::Relaxed);
    let (s, v) = body(
        r.post(
            "/studio/engine/auto-config/benchmark",
            json!({ "mode": "stream", "fps_preference": 60, "include_upload": false }),
        )
        .await,
    )
    .await;
    assert_eq!((s, v["error"]["code"].as_str()), (StatusCode::CONFLICT, Some("studio_busy")));
    host.live.store(false, std::sync::atomic::Ordering::Relaxed);

    // Apply -> Keep / Undo HTTP lifecycle.
    let (s, v) = body(
        r.post("/studio/engine/auto-config/apply", json!({ "encoder": "hardware", "fps": 60, "video_kbps": 6000 }))
            .await,
    )
    .await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("applied")), "{v}");
    assert_eq!(host.settings.lock().unwrap().video_kbps, 6000);

    let (s, v) = body(r.post("/studio/engine/auto-config/undo", json!({})).await).await;
    assert_eq!((s, v["state"].as_str()), (StatusCode::OK, Some("rolled_back")), "{v}");
    assert_eq!(host.settings.lock().unwrap().video_kbps, 3200);

    // Keep when nothing is applied -> 409 conflict.
    assert_eq!(r.post("/studio/engine/auto-config/keep", json!({})).await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn named_transition_and_matrix_routes_validate_and_forward() {
    let r = start().await;
    // Without desktop app: clean 422 studio_unavailable.
    assert_eq!(
        code(r.post("/studio/engine/transitions", json!({ "name": "Cut", "kind": "cut_transition", "ms": 0 })).await)
            .await,
        (StatusCode::UNPROCESSABLE_ENTITY, "studio_unavailable".into())
    );
    let host = Arc::new(PausedHost::default());
    r.engine.set_studio_host(host.clone());

    // Invalid inputs rejected with 400 before reaching host.
    for (res, msg) in [
        (
            r.post("/studio/engine/transitions", json!({ "name": " ", "kind": "fade_transition", "ms": 300 })).await,
            "empty name",
        ),
        (r.post("/studio/engine/transitions", json!({ "name": "Bad", "kind": "laser", "ms": 300 })).await, "bad kind"),
        (r.put("/studio/engine/transitions/Fade", json!({ "ms": 99999 })).await, "bad ms"),
        (
            r.put("/studio/engine/transition-matrix", json!({ "from": null, "to": null, "transition": "Fade" })).await,
            "any->any",
        ),
    ] {
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{msg}");
    }
    assert!(host.acts.lock().unwrap().is_empty());

    // Valid CRUD & matrix routes forward exact StudioAct values.
    assert_eq!(
        r.post(
            "/studio/engine/transitions",
            json!({ "name": "Swipe Fast", "kind": "swipe_transition", "ms": 250, "settings": { "direction": "left" } })
        )
        .await
        .status(),
        StatusCode::CREATED
    );
    assert_eq!(r.put("/studio/engine/transitions/Swipe%20Fast", json!({ "ms": 400 })).await.status(), StatusCode::OK);
    assert_eq!(
        r.post("/studio/engine/transitions/Swipe%20Fast/rename", json!({ "name": "Quick Swipe" })).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.post("/studio/engine/transitions/Quick%20Swipe/duplicate", json!({})).await.status(),
        StatusCode::CREATED
    );
    assert_eq!(
        r.put("/studio/engine/transitions/Quick%20Swipe/default", json!({})).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        r.put("/studio/engine/transition-matrix", json!({ "from": "Main", "to": "BRB", "transition": "Quick Swipe" }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(r.delete("/studio/engine/transitions/Quick%20Swipe%202").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(host.acts.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn l1_ws_live_snapshot_emits_auto_config_when_non_idle() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let r = start().await;
    let host = Arc::new(BenchRouteHost::default());
    r.engine.set_studio_host(host);
    r.engine.set_auto_config_timing_for_test(ferrocast_engine::studio::encoder_bench::BenchTiming::fast_test());

    let ws_base = r.base.replace("http://", "ws://");
    let (mut ws_idle, _) =
        tokio_tungstenite::connect_async(format!("{ws_base}/api/v1/live?session={}", r.token)).await.unwrap();
    let mut idle_frames = Vec::new();
    for _ in 0..3 {
        let msg = tokio::time::timeout(std::time::Duration::from_millis(400), ws_idle.next()).await;
        let Ok(Some(Ok(Message::Text(text)))) = msg else { break };
        idle_frames.push(serde_json::from_str::<Value>(&text).unwrap());
    }
    assert!(
        idle_frames.iter().all(|f| f["type"] != "auto_config"),
        "idle reconnect emitted auto_config: {idle_frames:?}"
    );
    drop(ws_idle);

    let res = r
        .post("/studio/engine/auto-config/apply", json!({ "encoder": "hardware", "fps": 60, "video_kbps": 6500 }))
        .await;
    assert_eq!(res.status(), StatusCode::OK);

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("{ws_base}/api/v1/live?session={}", r.token)).await.unwrap();

    let mut frames = Vec::new();
    for _ in 0..6 {
        let msg = tokio::time::timeout(std::time::Duration::from_millis(400), ws.next()).await;
        let Ok(Some(Ok(Message::Text(text)))) = msg else { break };
        frames.push(serde_json::from_str::<Value>(&text).unwrap());
    }
    let ac = frames.iter().find(|f| f["type"] == "auto_config").unwrap_or_else(|| {
        panic!("expected initial auto_config frame when non-idle, got: {frames:?}");
    });
    assert_eq!(ac["data"]["state"], "applied");
    assert_eq!(ac["data"]["applied"]["video_kbps"], 6500);
}

#[tokio::test]
async fn screenshot_route_accepts_optional_item_and_rejects_unpaired() {
    use ferrocast_engine::studio_host::{ItemTarget, StudioAct};

    let r = start().await;
    let host = Arc::new(ItemFilterHost::default());
    r.engine.set_studio_host(host.clone());

    // Existing callers passing empty `{}` keep working with `item: None`.
    assert_eq!(r.post("/studio/engine/sources/Gameplay/screenshot", json!({})).await.status(), StatusCode::OK);
    // POST with JSON `{ scene, item }` and query string `?scene=...&item=...` both work compatibly.
    assert_eq!(
        r.post("/studio/engine/sources/Cam/screenshot", json!({ "scene": "Main", "item": 5 })).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.post("/studio/engine/sources/Cam/screenshot?scene=Vertical&item=3", json!({})).await.status(),
        StatusCode::OK
    );
    assert_eq!(r.post("/studio/engine/scenes/Vertical/items/3/screenshot", json!({})).await.status(), StatusCode::OK);

    // Unpaired or conflicting scene/item must be rejected with 400 BAD_REQUEST.
    assert_eq!(
        r.post("/studio/engine/sources/Cam/screenshot?scene=Vertical", json!({})).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        r.post("/studio/engine/sources/Cam/screenshot", json!({ "item": 3 })).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        r.post("/studio/engine/sources/Cam/screenshot?scene=Main&item=3", json!({ "scene": "Other", "item": 3 }),)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );

    let acts = host.acts.lock().unwrap().clone();
    assert_eq!(
        acts,
        vec![
            StudioAct::Screenshot { name: "Gameplay".into(), item: None },
            StudioAct::Screenshot { name: "Cam".into(), item: Some(ItemTarget { scene: "Main".into(), id: 5 }) },
            StudioAct::Screenshot { name: "Cam".into(), item: Some(ItemTarget { scene: "Vertical".into(), id: 3 }) },
            StudioAct::Screenshot { name: String::new(), item: Some(ItemTarget { scene: "Vertical".into(), id: 3 }) },
        ]
    );
}

#[tokio::test]
async fn screen_and_source_still_routes_forward_fresh_query_param() {
    use ferrocast_engine::studio_host::StudioAct;

    let r = start().await;
    let host = Arc::new(PausedHost::default());
    r.engine.set_studio_host(host.clone());

    assert_eq!(r.get("/studio/engine/screens/1/still").await.status(), StatusCode::OK);
    assert_eq!(r.get("/studio/engine/screens/2/still?window=true&w=160&fresh=1").await.status(), StatusCode::OK);
    assert_eq!(r.get("/studio/engine/screens/3/still?fresh=true").await.status(), StatusCode::OK);
    assert_eq!(
        r.get("/studio/engine/still?kind=av_capture_input_v2&key=device&value=cam1").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.get("/studio/engine/still?kind=av_capture_input_v2&key=device&value=cam1&w=180&fresh=1").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.get("/studio/engine/still?kind=av_capture_input_v2&key=device&value=cam1&fresh=true").await.status(),
        StatusCode::OK
    );
    assert_eq!(
        r.get("/studio/engine/still?kind=av_capture_input_v2&key=device&value=cam1&fresh=0").await.status(),
        StatusCode::OK
    );

    let acts = host.acts.lock().unwrap().clone();
    assert_eq!(
        acts,
        vec![
            StudioAct::ScreenStill { id: 1, window: false, width: 240, fresh: false },
            StudioAct::ScreenStill { id: 2, window: true, width: 160, fresh: true },
            StudioAct::ScreenStill { id: 3, window: false, width: 240, fresh: true },
            StudioAct::SourceStill {
                kind: "av_capture_input_v2".into(),
                key: "device".into(),
                value: json!("cam1"),
                width: 240,
                fresh: false,
            },
            StudioAct::SourceStill {
                kind: "av_capture_input_v2".into(),
                key: "device".into(),
                value: json!("cam1"),
                width: 180,
                fresh: true,
            },
            StudioAct::SourceStill {
                kind: "av_capture_input_v2".into(),
                key: "device".into(),
                value: json!("cam1"),
                width: 240,
                fresh: true,
            },
            StudioAct::SourceStill {
                kind: "av_capture_input_v2".into(),
                key: "device".into(),
                value: json!("cam1"),
                width: 240,
                fresh: false,
            },
        ]
    );
}

#[tokio::test]
async fn live_alert_silence_accepts_quiet_and_muted_mic_alerts_and_rejects_others() {
    let r = start().await;
    assert_eq!(
        r.post("/studio/engine/live-alerts/silence", json!({ "id": "mic:quiet:KREO" })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        r.post("/studio/engine/live-alerts/silence", json!({ "id": "mic:muted:KREO" })).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        r.post("/studio/engine/live-alerts/silence", json!({ "id": "camera:Cam:black" })).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[derive(Debug)]
struct DropRouteHost {
    data: std::path::PathBuf,
    streaming: std::sync::atomic::AtomicBool,
    held_collection_id: Mutex<String>,
    held_profile_id: Mutex<String>,
    hold_next_save: std::sync::atomic::AtomicBool,
    panic_on_shelf: std::sync::atomic::AtomicBool,
    swapped: Arc<tokio::sync::Notify>,
    release_save: Arc<tokio::sync::Notify>,
    finished_or_aborted: Arc<tokio::sync::Notify>,
}

struct RouteOpGuard {
    done: Arc<tokio::sync::Notify>,
}

impl Drop for RouteOpGuard {
    fn drop(&mut self) {
        self.done.notify_one();
    }
}

impl DropRouteHost {
    fn new(data: &std::path::Path) -> Self {
        Self {
            data: data.to_path_buf(),
            streaming: std::sync::atomic::AtomicBool::new(false),
            held_collection_id: Mutex::new("untitled".into()),
            held_profile_id: Mutex::new("untitled".into()),
            hold_next_save: std::sync::atomic::AtomicBool::new(false),
            panic_on_shelf: std::sync::atomic::AtomicBool::new(false),
            swapped: Arc::new(tokio::sync::Notify::new()),
            release_save: Arc::new(tokio::sync::Notify::new()),
            finished_or_aborted: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

#[async_trait]
impl ferrocast_engine::studio_host::StudioHost for DropRouteHost {
    async fn status(&self) -> ferrocast_engine::studio_host::StudioStatus {
        ferrocast_engine::studio_host::StudioStatus { available: true, running: true, ..Default::default() }
    }
    async fn start(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(self.status().await)
    }
    async fn stop(&self) -> Result<ferrocast_engine::studio_host::StudioStatus, String> {
        Ok(Default::default())
    }
    async fn kinds(&self) -> Result<Value, String> {
        Ok(json!({}))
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
    async fn act(&self, act: ferrocast_engine::studio_host::StudioAct) -> Result<Value, String> {
        match act {
            ferrocast_engine::studio_host::StudioAct::Scenes => Ok(json!({
                "scenes": [{ "name": "Main" }],
                "current": "Main",
                "collection_id": self.held_collection_id.lock().unwrap().clone(),
            })),
            _ => Ok(Value::Null),
        }
    }
    async fn settings(&self) -> ferrocast_engine::studio_host::StudioSettings {
        Default::default()
    }
    async fn set_settings(&self, _s: ferrocast_engine::studio_host::StudioSettings) -> Result<Option<String>, String> {
        Ok(None)
    }
    async fn stats(&self) -> Result<Value, String> {
        Ok(json!({}))
    }
    async fn record(&self, _on: bool) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn record_pause(&self, _on: bool) -> Result<(), String> {
        Ok(())
    }
    async fn monitoring(&self) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn stream_start(&self, _s: String, _k: String, _t: Vec<(u32, u32, u32)>) -> Result<Value, String> {
        Ok(Value::Null)
    }
    async fn stream_stop(&self) -> Result<(), String> {
        Ok(())
    }
    async fn stream_stats(&self) -> Result<Value, String> {
        Ok(json!({ "active": self.streaming.load(std::sync::atomic::Ordering::SeqCst) }))
    }
    async fn obs_collections(&self) -> Result<Value, String> {
        Ok(json!([]))
    }
    async fn import_obs(&self, _id: String) -> Result<Value, String> {
        Err("n/a".into())
    }
    async fn shelf(&self, kind: String, act: ferrocast_engine::studio_host::ShelfAct) -> Result<Value, String> {
        use ferrocast_engine::studio_host::ShelfAct;
        use ferrocast_store::studio_library as lib;
        match act {
            ShelfAct::List => lib::headless_shelf_list(&self.data, &kind),
            ShelfAct::Export { id } => lib::headless_shelf_export(&self.data, &kind, &id),
            mutating => {
                let _guard = RouteOpGuard { done: self.finished_or_aborted.clone() };
                if self.panic_on_shelf.load(std::sync::atomic::Ordering::SeqCst) {
                    panic!("simulated panic in shelf route");
                }
                let hold = self.hold_next_save.swap(false, std::sync::atomic::Ordering::SeqCst);
                match mutating {
                    ShelfAct::Switch { id } => {
                        if kind == "profiles" {
                            *self.held_profile_id.lock().unwrap() = id.clone();
                        } else {
                            *self.held_collection_id.lock().unwrap() = id.clone();
                        }
                        if hold {
                            self.swapped.notify_one();
                            self.release_save.notified().await;
                        }
                        lib::headless_shelf_switch(&self.data, &kind, &id)
                    }
                    ShelfAct::New { name, copy } => {
                        let loaded = lib::load(&self.data);
                        let kind_enum = lib::Kind::parse(&kind).ok_or("bad kind")?;
                        let id = loaded.shelf(kind_enum).new_id(&name);
                        if kind == "profiles" {
                            *self.held_profile_id.lock().unwrap() = id.clone();
                        } else {
                            *self.held_collection_id.lock().unwrap() = id.clone();
                        }
                        if hold {
                            self.swapped.notify_one();
                            self.release_save.notified().await;
                        }
                        lib::headless_shelf_new(&self.data, &kind, &name, copy)
                    }
                    ShelfAct::Rename { id, name } => {
                        if hold {
                            self.swapped.notify_one();
                            self.release_save.notified().await;
                        }
                        lib::headless_shelf_rename(&self.data, &kind, &id, &name)
                    }
                    ShelfAct::Remove { id } => {
                        if hold {
                            self.swapped.notify_one();
                            self.release_save.notified().await;
                        }
                        lib::headless_shelf_remove(&self.data, &kind, &id)
                    }
                    ShelfAct::Import { name, doc } => {
                        let loaded = lib::load(&self.data);
                        let unique = loaded.collections.free_name(&name);
                        let id = loaded.collections.new_id(&unique);
                        *self.held_collection_id.lock().unwrap() = id;
                        if hold {
                            self.swapped.notify_one();
                            self.release_save.notified().await;
                        }
                        let (saved_id, prev, saved_name) = lib::import_collection_doc(&self.data, &name, doc)?;
                        Ok(json!({ "id": saved_id, "previous_id": prev, "name": saved_name }))
                    }
                    ShelfAct::List | ShelfAct::Export { .. } => unreachable!(),
                }
            }
        }
    }
}

fn shelf_http_req(
    method: axum::http::Method,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> axum::http::Request<axum::body::Body> {
    let builder = axum::http::Request::builder()
        .method(method)
        .uri(format!("/api/v1{path}"))
        .header(axum::http::header::HOST, "127.0.0.1:47820")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        Some(v) => builder
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(v.to_string()))
            .unwrap(),
        None => builder.body(axum::body::Body::empty()).unwrap(),
    }
}

async fn read_router_json(router: &axum::Router, token: &str, path: &str) -> (StatusCode, Value) {
    use tower::ServiceExt;
    let res = router.clone().oneshot(shelf_http_req(axum::http::Method::GET, path, token, None)).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn http_shelf_mutations_complete_when_request_dropped_and_panic_maps_to_500() {
    use ferrocast_store::studio_library as lib;
    use tower::ServiceExt;

    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default())).await.unwrap();
    let mut initial = lib::load(dir.path());
    initial.collections.list.push(lib::Entry { id: "blue-b".into(), name: "Blue B".into() });
    initial.profiles.list.push(lib::Entry { id: "pro-b".into(), name: "Pro B".into() });
    lib::save(dir.path(), &initial);
    assert!(ferrocast_store::durable::flush_saves(std::time::Duration::from_secs(5)));

    let host = Arc::new(DropRouteHost::new(dir.path()));
    engine.set_studio_host(host.clone());

    let sessions = Arc::new(crate::Sessions::new());
    let token = sessions.desktop_token().to_string();
    let state = crate::AppState {
        engine: engine.clone(),
        sessions,
        guard: crate::auth::Guard { port: 47820, lan: false, dev_origins: vec![] },
        api_limiter: crate::rate_limit::ApiKeyRateLimiter::default(),
    };
    let router = crate::router(state);

    let drop_mid_request = |method: axum::http::Method, path: &str, body: Option<Value>| {
        let router = router.clone();
        let host = host.clone();
        let token = token.clone();
        let path = path.to_string();
        async move {
            host.hold_next_save.store(true, std::sync::atomic::Ordering::SeqCst);
            let req = shelf_http_req(method, &path, &token, body);
            let mut fut = Box::pin(router.oneshot(req));
            tokio::select! {
                biased;
                _ = &mut fut => panic!("HTTP handler returned before drop barrier"),
                _ = host.swapped.notified() => {}
            }
            drop(fut);
            host.release_save.notify_one();
            host.finished_or_aborted.notified().await;
        }
    };

    // 1. PUT /library/collections/current dropped mid-switch keeps library current == scenes collection_id.
    drop_mid_request(
        axum::http::Method::PUT,
        "/studio/engine/library/collections/current",
        Some(json!({ "id": "blue-b" })),
    )
    .await;
    let (_, cols) = read_router_json(&router, &token, "/studio/engine/library/collections").await;
    let (_, scenes) = read_router_json(&router, &token, "/studio/engine/scenes").await;
    assert_eq!(cols["current"], "blue-b");
    assert_eq!(scenes["collection_id"], "blue-b");

    // 2. Alternating back to untitled dropped mid-switch also agrees.
    drop_mid_request(
        axum::http::Method::PUT,
        "/studio/engine/library/collections/current",
        Some(json!({ "id": "untitled" })),
    )
    .await;
    let (_, cols) = read_router_json(&router, &token, "/studio/engine/library/collections").await;
    let (_, scenes) = read_router_json(&router, &token, "/studio/engine/scenes").await;
    assert_eq!(cols["current"], "untitled");
    assert_eq!(scenes["collection_id"], "untitled");

    // 3. Profile switch, New, Duplicate, Rename, Remove, and Import dropped mid-request.
    drop_mid_request(
        axum::http::Method::PUT,
        "/studio/engine/library/profiles/current",
        Some(json!({ "id": "pro-b" })),
    )
    .await;
    let (_, profs) = read_router_json(&router, &token, "/studio/engine/library/profiles").await;
    assert_eq!(profs["current"], "pro-b");
    assert_eq!(*host.held_profile_id.lock().unwrap(), "pro-b");

    drop_mid_request(
        axum::http::Method::POST,
        "/studio/engine/library/collections",
        Some(json!({ "name": "Created", "copy": false })),
    )
    .await;
    drop_mid_request(
        axum::http::Method::POST,
        "/studio/engine/library/collections",
        Some(json!({ "name": "Duplicated", "copy": true })),
    )
    .await;
    drop_mid_request(
        axum::http::Method::POST,
        "/studio/engine/library/collections/blue-b/rename",
        Some(json!({ "name": "Blue Renamed" })),
    )
    .await;
    drop_mid_request(axum::http::Method::DELETE, "/studio/engine/library/collections/blue-b", None).await;
    drop_mid_request(
        axum::http::Method::POST,
        "/studio/engine/library/collections/import",
        Some(json!({ "name": "Imported", "doc": { "sources": [] } })),
    )
    .await;
    let (_, cols) = read_router_json(&router, &token, "/studio/engine/library/collections").await;
    let (_, scenes) = read_router_json(&router, &token, "/studio/engine/scenes").await;
    assert_eq!(cols["current"], "imported");
    assert_eq!(scenes["collection_id"], "imported");
    assert!(cols["list"].as_array().unwrap().iter().all(|e| e["id"] != "blue-b"));

    // 4. Refuse while live still returns 409 studio_busy.
    host.streaming.store(true, std::sync::atomic::Ordering::SeqCst);
    let busy_res = router
        .clone()
        .oneshot(shelf_http_req(
            axum::http::Method::PUT,
            "/studio/engine/library/collections/current",
            &token,
            Some(json!({ "id": "untitled" })),
        ))
        .await
        .unwrap();
    assert_eq!(busy_res.status(), StatusCode::CONFLICT);
    host.streaming.store(false, std::sync::atomic::Ordering::SeqCst);

    // 5. JoinError from a panicked shelf task returns a clear HTTP 500.
    host.panic_on_shelf.store(true, std::sync::atomic::Ordering::SeqCst);
    let err_res = router
        .clone()
        .oneshot(shelf_http_req(
            axum::http::Method::PUT,
            "/studio/engine/library/collections/current",
            &token,
            Some(json!({ "id": "untitled" })),
        ))
        .await
        .unwrap();
    assert_eq!(err_res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let err_bytes = axum::body::to_bytes(err_res.into_body(), 1024 * 1024).await.unwrap();
    let err_json: Value = serde_json::from_slice(&err_bytes).unwrap();
    assert_eq!(err_json["error"]["code"], "internal");
}

#[test]
fn loudness_body_rejects_missing_unknown_and_wrong_typed_fields() {
    use super::LoudnessBody;

    let missing: LoudnessBody = serde_json::from_value(json!({})).unwrap();
    assert_eq!(missing.target_lufs, None);

    assert!(serde_json::from_value::<LoudnessBody>(json!({ "target_lufs": -14, "extra": 1 })).is_err());
    assert!(serde_json::from_value::<LoudnessBody>(json!({ "target_lufs": "loud" })).is_err());

    let set: LoudnessBody = serde_json::from_value(json!({ "target_lufs": -14 })).unwrap();
    assert_eq!(set.target_lufs, Some(Some(-14.0)));

    let off: LoudnessBody = serde_json::from_value(json!({ "target_lufs": null })).unwrap();
    assert_eq!(off.target_lufs, Some(None));
}
