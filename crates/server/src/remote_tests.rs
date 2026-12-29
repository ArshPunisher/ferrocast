//! The dashboard from anywhere end to end: a real relay, this engine and server, a phone's
//! requests and live socket through the relay's tunnel, the role checked on the PC as well
//! as on the relay, and the tunnel coming back after the connection drops.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferrocast_core::event::{Actor, Content, Event, EventKind, Millis, Platform};
use ferrocast_engine::{Engine, PlatformApps, RemoteHandler, RemoteRequest};
use ferrocast_relay::billing::store::Synced;
use ferrocast_secrets::Secrets;
use futures_util::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::routes::remote_scope::{self, Role};
use crate::{AppState, ServeOptions, auth, router, serve};

const PEPPER: &[u8] = b"server test pepper, 16+ bytes";

/// A TCP hop between the engine and the relay that can drop every connection at once.
#[derive(Clone, Default)]
struct Hop {
    conns: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Hop {
    async fn start(to: String) -> (Hop, String) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let hop = Hop::default();
        let conns = hop.conns.clone();
        tokio::spawn(async move {
            while let Ok((mut a, _)) = l.accept().await {
                let to = to.clone();
                let task = tokio::spawn(async move {
                    if let Ok(mut b) = tokio::net::TcpStream::connect(to.trim_start_matches("http://")).await {
                        let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                    }
                });
                conns.lock().unwrap().push(task);
            }
        });
        (hop, url)
    }

    fn cut(&self) {
        for t in self.conns.lock().unwrap().drain(..) {
            t.abort();
        }
    }
}

struct World {
    /// This PC's dashboard API.
    base: String,
    token: String,
    /// The relay, as the phone reaches it.
    relay: String,
    http: reqwest::Client,
    relay_db: Arc<ferrocast_relay::Db>,
    secrets: Arc<ferrocast_secrets::MemorySecrets>,
    engine: Engine,
    hop: Hop,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
}

async fn world() -> World {
    let rdir = tempfile::tempdir().unwrap();
    let rl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = format!("http://{}", rl.local_addr().unwrap());
    let cfg = ferrocast_relay::Config {
        public_url: relay.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: relay.clone(),
        kick_api_url: relay.clone(),
    };
    let state = ferrocast_relay::AppState::new(cfg, ferrocast_relay::Db::open(&rdir.path().join("r.db")).unwrap())
        .with_remote(ferrocast_relay::remote::RemoteConfig::new(Some(&relay), Some(PEPPER), None));
    let relay_db = state.db.clone();
    let rapp = ferrocast_relay::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(rl, rapp).await });
    let (hop, via) = Hop::start(relay.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
    let apps = PlatformApps { relay_url: Some(via), ..Default::default() };
    let engine = Engine::start_with(dir.path(), secrets.clone(), apps).await.unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    World {
        base: server.base_url(),
        token: server.sessions.desktop_token().to_string(),
        relay,
        http: reqwest::Client::new(),
        relay_db,
        secrets,
        engine,
        hop,
        _dirs: (dir, rdir),
    }
}

impl World {
    /// The desktop dashboard calling this PC.
    async fn desk(&self, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}/api/v1{path}", self.base)).bearer_auth(&self.token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    /// A phone calling the relay.
    async fn phone(&self, method: Method, path: &str, token: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.relay)).bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    /// Registers the engine with the relay, gives it Pro, and has it remember that.
    async fn make_pro(&self) {
        let _ = self.desk(Method::GET, "/pro", None).await;
        let auth = self.secrets.get("relay-install").unwrap().expect("registered with the relay");
        let install = auth.split('.').next().unwrap().to_string();
        self.relay_db.add_pro_sub("sub_r", "monthly", "e", "created", &install).unwrap();
        let s = Synced {
            status: "active".into(),
            current_end: Some(ferrocast_relay::now_ms() + 30 * 86_400_000),
            cancel_at_end: None,
        };
        self.relay_db.sync_pro_sub(None, "sub_r", &s).unwrap();
        let (st, v) = self.desk(Method::POST, "/pro/refresh", Some(json!({}))).await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["features"]["remote"], true, "{v}");
    }

    /// A paired phone's token (made on this PC's Settings › Dashboard anywhere).
    async fn pair(&self, role: &str) -> String {
        let (s, v) = self.desk(Method::POST, "/pro/remote/codes", Some(json!({ "role": role, "name": "Phone" }))).await;
        assert_eq!(s, 201, "{v}");
        let res = self.http.post(format!("{}/r/v1/pair", self.relay)).json(&json!({ "code": v["code"] })).send().await;
        let v: Value = res.unwrap().json().await.unwrap();
        v["token"].as_str().expect("a token").to_string()
    }

    async fn pc_online(&self, token: &str, want: bool) {
        for _ in 0..500 {
            let (_, v) = self.phone(Method::GET, "/r/v1/me", token, None).await;
            if v["pc_online"].as_bool() == Some(want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the PC never became {}", if want { "online" } else { "offline" });
    }
}

async fn chat(engine: &Engine, id: &str, kind: EventKind) {
    engine.ingest(Event::live(Platform::Twitch, Some(id.into()), Millis(0), kind)).await;
}

fn actor(name: &str) -> Actor {
    let mut a = Actor::named(Platform::Twitch, name);
    a.id = Some(format!("{name}-id"));
    a
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn live(w: &World, token: &str) -> Ws {
    // The device token never goes in the URL: a single-use ticket does.
    let (s, t) = w.phone(Method::POST, "/r/v1/ticket", token, Some(json!({ "for": "live" }))).await;
    assert_eq!(s, 200, "{t}");
    let url = format!("{}/r/api/v1/live?ticket={}", w.relay.replacen("http", "ws", 1), t["ticket"].as_str().unwrap());
    tokio_tungstenite::connect_async(url).await.unwrap().0
}

/// The next frame of `ty` (frames of other types are skipped and returned too).
async fn until(ws: &mut Ws, ty: &str) -> (Value, Vec<Value>) {
    let mut skipped = Vec::new();
    loop {
        let m = tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("a frame").unwrap().unwrap();
        if let Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["type"] == ty {
                return (v, skipped);
            }
            skipped.push(v);
        }
    }
}

#[tokio::test]
async fn a_phone_reaches_this_pc_through_the_relay() {
    let w = world().await;
    w.make_pro().await;
    let owner = w.pair("owner").await;
    let moder = w.pair("mod").await;
    w.pc_online(&owner, true).await;

    // Through the tunnel, the real router answers.
    let (s, v) = w.phone(Method::GET, "/r/api/v1/status", &owner, None).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["connectors"].is_object(), "{v}");
    let (s, v) = w.phone(Method::GET, "/r/api/v1/chat", &moder, None).await;
    assert_eq!(s, 200, "{v}");
    // An owner can change a setting from the phone, but not LAN access.
    let (s, v) = w.phone(Method::PUT, "/r/api/v1/settings", &owner, Some(json!({ "theme": "light" }))).await;
    assert_eq!((s, v["theme"].as_str()), (200, Some("light")), "{v}");
    let lan = !json!(w.engine.settings())["lan_access"].as_bool().unwrap();
    let (s, v) = w.phone(Method::PUT, "/r/api/v1/settings", &owner, Some(json!({ "lan_access": lan }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");
    // Nor can it agree to automatic crash reports; going back to asking is fine.
    let (s, v) = w.phone(Method::PUT, "/r/api/v1/settings", &owner, Some(json!({ "crash_reports": "always" }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");
    assert_eq!(w.engine.settings().crash_reports, "ask");
    let (s, v) = w.phone(Method::PUT, "/r/api/v1/settings", &owner, Some(json!({ "crash_reports": "never" }))).await;
    assert_eq!((s, v["crash_reports"].as_str()), (200, Some("never")), "{v}");
    // Refused on the relay before reaching the PC.
    for (token, method, path) in [
        (&moder, Method::GET, "/r/api/v1/settings"),
        (&moder, Method::GET, "/r/api/v1/golive/quality-options"),
        (&moder, Method::PUT, "/r/api/v1/golive/destinations/kick/quality"),
        (&owner, Method::PUT, "/r/api/v1/golive/destinations/kick/quality"),
        (&owner, Method::GET, "/r/api/v1/accounts"),
        (&owner, Method::POST, "/r/api/v1/pro/remote/codes"),
        (&owner, Method::POST, "/r/api/v1/session/pair-code"),
    ] {
        let (s, v) = w.phone(method, path, token, Some(json!({}))).await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{path}: {v}");
    }
    // Paired owner phone can read Go live quality options (PC-only PUT stayed refused above).
    let (s, v) = w.phone(Method::GET, "/r/api/v1/golive/quality-options", &owner, None).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["destinations"].is_object(), "{v}");
    // Unknown routes are this PC's own 404.
    let (s, v) = w.phone(Method::GET, "/r/api/v1/nothing-here", &owner, None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("no_route")), "{v}");

    // Settings › Dashboard anywhere on the PC lists both, with the audit.
    let (s, v) = w.desk(Method::GET, "/pro/remote", None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["devices"].as_array().unwrap().len(), 2);
    assert_eq!(v["tunnel"]["state"], "connected");
    assert_eq!(v["available"], true);
    assert!(v["audit"].as_array().unwrap().iter().any(|a| a["action"] == "PUT /settings" && a["status"] == 200), "{v}");
    // The phone can't see it, the desktop can revoke.
    let id = v["devices"][0]["id"].as_str().unwrap().to_string();
    let (s, _) = w.desk(Method::DELETE, &format!("/pro/remote/devices/{id}"), None).await;
    assert_eq!(s, 204);
    let (s, v) = w.desk(Method::DELETE, "/pro/remote/devices/dv_nope", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    let (s, v) = w.desk(Method::POST, "/pro/remote/codes", Some(json!({ "role": "boss" }))).await;
    assert_eq!(s, 400, "{v}");
}

#[tokio::test]
async fn live_frames_by_role_and_the_tunnel_comes_back() {
    let w = world().await;
    w.make_pro().await;
    let owner = w.pair("owner").await;
    let moder = w.pair("mod").await;
    w.pc_online(&owner, true).await;
    let mut o = live(&w, &owner).await;
    let mut m = live(&w, &moder).await;
    let (first, _) = until(&mut o, "remote").await;
    assert_eq!(first["data"]["pc_online"], true);
    let (_, before) = until(&mut o, "status").await;
    assert!(before.iter().any(|f| f["type"] == "hello"), "{before:?}");
    let (hello, _) = until(&mut m, "hello").await;
    assert!(hello["data"]["seq"].is_u64());
    let (_, _) = until(&mut m, "status").await;

    // A follow reaches the owner only; chat reaches both.
    chat(&w.engine, "f1", EventKind::Follow { actor: actor("newfan") }).await;
    let kind = EventKind::ChatMessage {
        actor: actor("viewer"),
        content: Content::plain("hi"),
        reply_to: None,
        is_action: false,
    };
    chat(&w.engine, "c1", kind).await;
    let mut owner_kinds = Vec::new();
    while owner_kinds.len() < 2 {
        let (e, _) = until(&mut o, "event").await;
        owner_kinds.push(e["data"]["kind"]["type"].as_str().unwrap().to_string());
    }
    assert_eq!(owner_kinds, ["follow", "chat_message"]);
    let (e, skipped) = until(&mut m, "event").await;
    assert_eq!(e["data"]["kind"]["type"], "chat_message", "the mod never sees the follow");
    assert!(skipped.iter().all(|f| f["type"] != "event" && f["type"] != "queue"), "{skipped:?}");

    // The connection between the PC and the relay drops: phones hear it, and the PC
    // reconnects by itself (backoff) and phones get a fresh hello.
    w.hop.cut();
    let (gone, _) = until(&mut o, "remote").await;
    assert_eq!(gone["data"]["pc_online"], false);
    let (back, _) = until(&mut o, "remote").await;
    assert_eq!(back["data"]["pc_online"], true);
    let (_, _) = until(&mut o, "hello").await;
    let (resync, _) = until(&mut o, "resync").await;
    assert_eq!(resync["data"]["missed"], 0);
    let (s, _) = w.phone(Method::GET, "/r/api/v1/status", &owner, None).await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn without_pairing_or_pro_the_tunnel_stays_closed() {
    let w = world().await;
    // Listing (and removing) devices never needs Pro, so a lapsed streamer can still revoke.
    let (s, v) = w.desk(Method::GET, "/pro/remote", None).await;
    assert_eq!((s, v["available"].as_bool(), v["tunnel"]["state"].as_str()), (200, Some(false), Some("off")), "{v}");
    let (s, v) = w.desk(Method::POST, "/pro/remote/codes", Some(json!({ "role": "owner" }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (402, Some("pro_required")), "{v}");
    assert_eq!(w.engine.remote_tunnel_view().state, "off");
    w.make_pro().await;
    let (s, v) = w.desk(Method::GET, "/pro/remote", None).await;
    assert_eq!((s, v["available"].as_bool()), (200, Some(true)), "{v}");
    assert_eq!(v["devices"], json!([]));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(w.engine.remote_tunnel_view().state, "off", "nothing paired: no tunnel");
}

// ── The PC's own check, without the relay ────────────────────────────────────────────

async fn handler() -> (crate::remote::Handler, tempfile::TempDir) {
    let (h, _, dir) = handler_with_secrets().await;
    (h, dir)
}

async fn handler_with_secrets() -> (crate::remote::Handler, Arc<ferrocast_secrets::MemorySecrets>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
    let engine = Engine::start_with_secrets(dir.path(), secrets.clone()).await.unwrap();
    let state = AppState {
        engine: engine.clone(),
        sessions: Arc::new(auth::Sessions::new()),
        guard: auth::Guard { port: 47999, lan: false, dev_origins: vec![] },
        api_limiter: crate::rate_limit::ApiKeyRateLimiter::default(),
    };
    (crate::remote::Handler::new(router(state), engine, 47999), secrets, dir)
}

async fn ask(h: &crate::remote::Handler, role: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
    let r = RemoteRequest {
        method: method.into(),
        path: path.into(),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.as_bytes().to_vec(),
        device_id: "dv_test".into(),
        role: role.into(),
    };
    let res = h.handle(r).await;
    (res.status, serde_json::from_slice(&res.body).unwrap_or(Value::Null))
}

/// Custom alert code is installed on the PC only, like plugins: a paired phone may edit
/// everything else about a rule but cannot add or change its custom HTML or fields.
#[tokio::test]
async fn a_phone_cannot_add_or_change_custom_alert_code() {
    let (h, _dir) = handler().await;
    let (s, rules) = ask(&h, "owner", "GET", "/api/v1/alert-rules", "").await;
    assert_eq!(s, 200);
    let mut rule = rules[0].clone();
    let id = rule["id"].as_str().unwrap().to_string();
    // Unchanged custom parts (none) round-trip: a phone can still tune a rule.
    rule["variations"][0]["volume"] = json!(55);
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/alert-rules/{id}"), &rule.to_string()).await;
    assert_eq!(s, 200, "{v}");
    // Adding custom code is refused with a plain reason.
    for change in [
        json!({ "custom_enabled": true }),
        json!({ "html": "<p>{name}</p>" }),
        json!({ "fields": [{ "key": "tag", "label": "Tag", "type": "text", "default": "x" }] }),
    ] {
        let mut bad = rule.clone();
        for (k, val) in change.as_object().unwrap() {
            bad["variations"][0][k] = val.clone();
        }
        let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/alert-rules/{id}"), &bad.to_string()).await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{change}: {v}");
    }
    let mut create = rule.clone();
    create["id"] = json!("");
    create["variations"][0]["html"] = json!("<p>x</p>");
    let (s, v) = ask(&h, "owner", "POST", "/api/v1/alert-rules", &create.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    // `clone-platform` must enforce the same PC-only custom alert code guard on `body.rule`.
    for change in [
        json!({ "custom_enabled": true }),
        json!({ "html": "<p>{name}</p>" }),
        json!({ "fields": [{ "key": "tag", "label": "Tag", "type": "text", "default": "x" }] }),
    ] {
        let mut override_rule = rule.clone();
        for (k, val) in change.as_object().unwrap() {
            override_rule["variations"][0][k] = val.clone();
        }
        let body = json!({ "platform": "twitch", "rule": override_rule });
        let (s, v) =
            ask(&h, "owner", "POST", &format!("/api/v1/alert-rules/{id}/clone-platform"), &body.to_string()).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (403, Some("not_allowed_for_role")),
            "clone-platform {change}: {v}"
        );
    }
    // `clone-platform` without custom-code edits still succeeds for a paired phone.
    let mut ok_override = rule.clone();
    ok_override["variations"][0]["volume"] = json!(65);
    let (s, v) = ask(
        &h,
        "owner",
        "POST",
        &format!("/api/v1/alert-rules/{id}/clone-platform"),
        &json!({ "platform": "twitch", "rule": ok_override }).to_string(),
    )
    .await;
    assert_eq!(s, 201, "{v}");
}

fn sample_widget_custom(html: &str) -> Value {
    json!({
        "enabled": true,
        "html": html,
        "css": ".w { color: #eef0f4; }",
        "fields": [{ "key": "accent", "label": "Accent", "type": "color", "default": "#33d4ff" }],
        "field_values": { "accent": "#ffa424" }
    })
}

/// Custom widget code (`config.custom`) stays on the PC only, like custom alert code: a paired
/// phone may edit other fields on an overlay or design, but cannot create or change `config.custom`.
#[tokio::test]
async fn a_phone_cannot_add_or_change_widget_custom_code() {
    use ferrocast_core::design::{
        Design, DesignContent, MotionTag, Origin, OriginKind, Scene, StyleTag, Tags, ThemeContent, WidgetContent,
    };
    use ferrocast_core::overlay::{Overlay, Preset, Widget, WidgetKind};

    let (h, _dir) = handler().await;
    let engine = h.engine_for_tests();

    // PC sets up an overlay with one custom widget and one plain widget.
    let created = engine.create_overlay("Main", Preset::Blank).await.unwrap();
    let custom_w = Widget::new(
        "goal-custom",
        WidgetKind::Goal,
        (40, 40, 400, 120),
        json!({ "goal_id": "", "theme": "molten", "custom": sample_widget_custom("<div>{title}</div>") }),
    );
    let plain_w = Widget::new("chat-plain", WidgetKind::Chat, (40, 500, 400, 300), json!({ "theme": "daylight" }));
    let ov = engine.overlay(&created.id).await.unwrap();
    engine.update_overlay(Overlay { widgets: vec![custom_w.clone(), plain_w.clone()], ..ov }).await.unwrap();

    // Round-tripping unchanged `custom` while editing other fields passes.
    let (s, ov_json) = ask(&h, "owner", "GET", &format!("/api/v1/overlays/{}", created.id), "").await;
    assert_eq!(s, 200, "{ov_json}");
    let mut ok_edit = json!({
        "name": "Renamed",
        "width": 1920,
        "height": 1080,
        "widgets": ov_json["widgets"].clone(),
    });
    ok_edit["widgets"][0]["x"] = json!(100);
    ok_edit["widgets"][0]["config"]["theme"] = json!("arcade");
    ok_edit["widgets"][1]["config"]["custom"] = json!(null);
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/overlays/{}", created.id), &ok_edit.to_string()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["name"], "Renamed");

    // Creating or changing `config.custom` on an overlay widget is refused (403 not_allowed_for_role).
    for (label, mutator) in [
        (
            "enable_on_plain",
            Box::new(|w: &mut Value| w["widgets"][1]["config"]["custom"] = json!({ "enabled": true }))
                as Box<dyn FnOnce(&mut Value)>,
        ),
        (
            "disabled_with_html",
            Box::new(|w: &mut Value| {
                w["widgets"][1]["config"]["custom"] = json!({ "enabled": false, "html": "<p>x</p>" })
            }),
        ),
        ("change_html", Box::new(|w: &mut Value| w["widgets"][0]["config"]["custom"]["html"] = json!("<p>new</p>"))),
        (
            "change_css",
            Box::new(|w: &mut Value| w["widgets"][0]["config"]["custom"]["css"] = json!(".w { color: #fff; }")),
        ),
        ("change_enabled", Box::new(|w: &mut Value| w["widgets"][0]["config"]["custom"]["enabled"] = json!(false))),
        ("change_fields", Box::new(|w: &mut Value| w["widgets"][0]["config"]["custom"]["fields"] = json!([]))),
        (
            "change_field_values",
            Box::new(|w: &mut Value| {
                w["widgets"][0]["config"]["custom"]["field_values"] = json!({ "accent": "#ffffff" })
            }),
        ),
        (
            "strip_custom",
            Box::new(|w: &mut Value| {
                w["widgets"][0]["config"].as_object_mut().unwrap().remove("custom");
            }),
        ),
        ("null_custom", Box::new(|w: &mut Value| w["widgets"][0]["config"]["custom"] = json!(null))),
        ("change_kind", Box::new(|w: &mut Value| w["widgets"][0]["kind"] = json!("alerts"))),
        (
            "new_widget_with_custom",
            Box::new(|w: &mut Value| {
                w["widgets"].as_array_mut().unwrap().push(json!({
                    "id": "added", "kind": "label", "x": 10, "y": 10, "w": 200, "h": 60,
                    "config": { "source": "latest_follower", "custom": sample_widget_custom("<span>{value}</span>") }
                }));
            }),
        ),
    ] {
        let mut bad = ok_edit.clone();
        mutator(&mut bad);
        let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/overlays/{}", created.id), &bad.to_string()).await;
        assert_eq!(
            (s, v["error"]["code"].as_str(), v["error"]["message"].as_str()),
            (
                403,
                Some("not_allowed_for_role"),
                Some("Custom widget code can only be added or changed on the PC itself.")
            ),
            "{label}: {v}"
        );
    }

    // Scene, theme, and widget designs carry widget config too: POST with custom is refused.
    let base_design = |content: DesignContent| Design {
        schema: 1,
        id: String::new(),
        name: "Custom Design".into(),
        description: String::new(),
        tags: Tags { style: StyleTag::Minimal, motion: MotionTag::Still },
        pro: false,
        built_in: false,
        branded: false,
        origin: Origin { kind: OriginKind::Scratch, from: None, source: None },
        content,
        created_at: 0,
        updated_at: 0,
    };

    let scene_design = base_design(DesignContent::Scene(Scene {
        key: "in_game".into(),
        name: "In game".into(),
        width: 1920,
        height: 1080,
        background: None,
        layers: vec![custom_w.clone(), plain_w.clone()],
    }));
    let theme_design = base_design(DesignContent::Theme(ThemeContent {
        scenes: vec![Scene {
            key: "in_game".into(),
            name: "In game".into(),
            width: 1920,
            height: 1080,
            background: None,
            layers: vec![custom_w.clone(), plain_w.clone()],
        }],
        alert_design: None,
    }));
    let widget_design = base_design(DesignContent::Widget(WidgetContent {
        widget: WidgetKind::Goal,
        w: 400,
        h: 120,
        config: json!({ "goal_id": "", "custom": sample_widget_custom("<div>{title}</div>") }),
        style: json!({}),
    }));

    for (label, d) in [("scene", &scene_design), ("theme", &theme_design), ("widget", &widget_design)] {
        let (s, v) = ask(&h, "owner", "POST", "/api/v1/designs", &json!(d).to_string()).await;
        assert_eq!(
            (s, v["error"]["code"].as_str(), v["error"]["message"].as_str()),
            (
                403,
                Some("not_allowed_for_role"),
                Some("Custom widget code can only be added or changed on the PC itself.")
            ),
            "POST /designs ({label}): {v}"
        );
    }

    // PC creates those designs; phone may round-trip `custom` unchanged on PUT, not modify it.
    let saved_scene = engine.create_design(scene_design).await.unwrap();
    let saved_theme = engine.create_design(theme_design).await.unwrap();
    let saved_widget = engine.create_design(widget_design).await.unwrap();
    assert_eq!((saved_scene.schema, saved_theme.schema, saved_widget.schema), (5, 5, 5));

    let mut scene_ok = json!(saved_scene);
    scene_ok["name"] = json!("Scene Renamed");
    scene_ok["content"]["layers"][0]["x"] = json!(80);
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_scene.id), &scene_ok.to_string()).await;
    assert_eq!(s, 200, "{v}");

    let mut scene_bad = scene_ok.clone();
    scene_bad["content"]["layers"][0]["config"]["custom"]["html"] = json!("<p>hijack</p>");
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_scene.id), &scene_bad.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    let mut theme_ok = json!(saved_theme);
    theme_ok["name"] = json!("Theme Renamed");
    theme_ok["content"]["scenes"][0]["layers"][1]["x"] = json!(90);
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_theme.id), &theme_ok.to_string()).await;
    assert_eq!(s, 200, "{v}");

    let mut theme_bad = theme_ok.clone();
    theme_bad["content"]["scenes"][0]["layers"][1]["config"]["custom"] = json!({ "css": ".a { color: #fff; }" });
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_theme.id), &theme_bad.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    let mut widget_ok = json!(saved_widget);
    widget_ok["name"] = json!("Widget Renamed");
    widget_ok["content"]["style"]["accent"] = json!("#ff00aa");
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_widget.id), &widget_ok.to_string()).await;
    assert_eq!(s, 200, "{v}");

    let mut widget_bad = widget_ok.clone();
    widget_bad["content"]["config"]["custom"]["css"] = json!(".x { color: #000; }");
    let (s, v) =
        ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_widget.id), &widget_bad.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    // Duplicate widget id in PUT /overlays/{id} or adding a new scene with custom in a theme cannot bypass.
    let mut dup_bad = ok_edit.clone();
    dup_bad["widgets"].as_array_mut().unwrap().push(json!({
        "id": "goal-custom",
        "kind": "goal",
        "x": 40,
        "y": 40,
        "w": 400,
        "h": 120,
        "config": { "goal_id": "", "custom": sample_widget_custom("<div>{title}</div>") }
    }));
    dup_bad["widgets"].as_array_mut().unwrap().last_mut().unwrap()["config"]["custom"]["html"] = json!("<p>dup</p>");
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/overlays/{}", created.id), &dup_bad.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    let mut theme_new_scene = theme_ok.clone();
    theme_new_scene["content"]["scenes"].as_array_mut().unwrap().push(json!({
        "key": "brb",
        "name": "BRB",
        "width": 1920,
        "height": 1080,
        "background": null,
        "layers": [custom_w]
    }));
    let (s, v) =
        ask(&h, "owner", "PUT", &format!("/api/v1/designs/{}", saved_theme.id), &theme_new_scene.to_string()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    // Adding a plain widget and removing an existing widget from an overlay still works from a phone.
    let mut plain_add = ok_edit.clone();
    plain_add["widgets"].as_array_mut().unwrap().remove(0);
    plain_add["widgets"].as_array_mut().unwrap().push(json!({
        "id": "viewers-plain",
        "kind": "viewers",
        "x": 20,
        "y": 20,
        "w": 240,
        "h": 80,
        "config": { "platforms": ["twitch"], "theme": "molten" }
    }));
    let (s, v) = ask(&h, "owner", "PUT", &format!("/api/v1/overlays/{}", created.id), &plain_add.to_string()).await;
    assert_eq!(s, 200, "{v}");
}

#[tokio::test]
async fn the_pc_refuses_what_a_role_may_not_do_even_if_the_relay_let_it_through() {
    let (h, _dir) = handler().await;
    for (method, path) in [
        ("GET", "/api/v1/accounts"),
        ("POST", "/api/v1/accounts/twitch/connect"),
        ("POST", "/api/v1/session/pair-code"),
        ("GET", "/api/v1/pro"),
        ("POST", "/api/v1/pro/remote/codes"),
        ("GET", "/api/v1/pro/backups/key"),
        ("PUT", "/api/v1/tips"),
        ("GET", "/api/v1/discord"),
        ("PUT", "/api/v1/obs"),
        ("POST", "/api/v1/export"),
        ("POST", "/api/v1/import"),
        ("POST", "/api/v1/media"),
        ("POST", "/api/v1/backups/b1/restore"),
        ("POST", "/api/v1/updates/install"),
        ("GET", "/api/v1/live"),
        ("GET", "/api/v1/mod/%2e%2e/accounts"),
    ] {
        let (s, v) = ask(&h, "owner", method, path, "{}").await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "owner {method} {path}");
    }
    for (method, path) in [
        ("GET", "/api/v1/settings"),
        ("POST", "/api/v1/chat/send"),
        ("PUT", "/api/v1/mod/filters"),
        ("GET", "/api/v1/events"),
        ("GET", "/api/v1/queue"),
        ("POST", "/api/v1/test"),
        ("PUT", "/api/v1/viewers/twitch/1/note"),
    ] {
        let (s, v) = ask(&h, "mod", method, path, "{}").await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "mod {method} {path}");
    }
    // Allowed ones reach the routes (no session token needed through the tunnel).
    assert_eq!(ask(&h, "mod", "GET", "/api/v1/chat", "").await.0, 200);
    assert_eq!(ask(&h, "mod", "GET", "/api/v1/mod/panic", "").await.0, 200);
    assert_eq!(ask(&h, "mod", "GET", "/api/v1/status", "").await.0, 200);
    assert_eq!(ask(&h, "owner", "GET", "/api/v1/settings", "").await.0, 200);
    let (s, v) = ask(&h, "owner", "GET", "/api/v1/settings?x=1", "").await;
    assert_eq!(s, 200, "{v}");
    // Outside /api/v1, an unknown role: refused.
    assert_eq!(ask(&h, "owner", "GET", "/app/", "").await.0, 404);
    assert_eq!(ask(&h, "owner", "GET", "/o/abc/", "").await.0, 404);
    assert_eq!(ask(&h, "admin", "GET", "/api/v1/status", "").await.0, 403);
    // Live frames: mods get chat, not a tip or the queue.
    assert!(h.live_allowed("mod", r#"{"v":1,"type":"event","data":{"kind":{"type":"chat_message"}}}"#));
    assert!(!h.live_allowed("mod", r#"{"v":1,"type":"event","data":{"kind":{"type":"tip"}}}"#));
    assert!(!h.live_allowed("mod", r#"{"v":1,"type":"queue","data":{}}"#));
    assert!(h.live_allowed("owner", r#"{"v":1,"type":"queue","data":{}}"#));
    assert!(!h.live_allowed("admin", r#"{"v":1,"type":"hello","data":{}}"#));
}

#[tokio::test]
async fn a_request_from_the_network_cant_pretend_to_be_a_phone() {
    // Without the tunnel's extension, the session token rules apply as always.
    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default())).await.unwrap();
    let server = serve(engine, ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    let res = reqwest::Client::new()
        .get(format!("{}/api/v1/status", server.base_url()))
        .header("x-ferrocast-role", "owner")
        .header("authorization", "Bearer fcr_dv_x.y")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 401);
}

#[test]
fn the_relay_and_the_pc_have_the_same_rules() {
    use ferrocast_relay::remote::scope as relay;
    assert_eq!(remote_scope::MOD_ALLOWED, relay::MOD_ALLOWED);
    assert_eq!(remote_scope::PRODUCER_ALLOWED, relay::PRODUCER_ALLOWED);
    assert_eq!(remote_scope::OWNER_DENIED, relay::OWNER_DENIED);
    assert_eq!(remote_scope::OWNER_ALLOWED, relay::OWNER_ALLOWED);
    assert_eq!(remote_scope::MOD_EVENT_KINDS, relay::MOD_EVENT_KINDS);
    assert_eq!(remote_scope::MOD_FRAMES, relay::MOD_FRAMES);
    assert_eq!(remote_scope::PRODUCER_FRAMES, relay::PRODUCER_FRAMES);
    let paths = [
        "/status",
        "/chat",
        "/mod/ban",
        "/mod/held/e1/drop",
        "/viewers/twitch/1",
        "/settings",
        "/accounts",
        "/pro/remote",
        "/pro/history",
        "/pro/history/email",
        "/pro/bot",
        "/pro/bot/enabled",
        "/pro/bot/twitch",
        "/pro/bot/twitch/connect",
        "/pro/bot/config",
        "/tips",
        "/tips/brand",
        "/tips/brand/avatar",
        "/pro/tips/domain",
        "/pro/tips/domainx",
        "/media",
        "/media/m1",
        "/a/../b",
        "/x%2fy",
        "/designs/d1/export",
        "/live",
        "/obs",
        "/obs/detect",
        "/session/pair",
        "/diagnostics/preview",
        "/diagnostics/report",
        "/diagnostics/report.zip",
        "/diagnostics/pending-report",
        "/diagnostics/pending-report/send",
        "/stream-reports",
        "/stream-reports/asked",
        "/stream-reports/choice",
        "/store/catalog",
        "/store/installed",
        "/store/install",
        "/producer",
        "/producer/show",
        "/producer/scene",
        "/producer/sounds/s1",
        "/producer/oops",
        "/producer/brb",
        "/producer/replay",
        "/producer/marker",
        "/producer/alerts/pause",
        "/producer/alerts/resume",
        "/producer/alerts/skip",
        "/producer/alerts/again",
        "/producer/cue",
        "/producer/chat",
        "/producer/watch",
        "/producer/seat",
        "/producer/private",
    ];
    for path in paths {
        for method in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
            for (ours, theirs) in [
                (Role::Owner, relay::Role::Owner),
                (Role::Mod, relay::Role::Mod),
                (Role::Producer, relay::Role::Producer),
            ] {
                assert_eq!(
                    remote_scope::allowed(ours, method, path),
                    relay::allowed(theirs, method, path),
                    "{ours} {method} {path}"
                );
            }
        }
    }
}

/// The relay never lets more requests wait on a PC than the PC answers at once (else they'd
/// wait there past the phone's timeout). Checked when the tests compile.
const _RELAY_QUEUE_FITS_THE_PC: () =
    assert!(ferrocast_relay::remote::MAX_IN_FLIGHT <= ferrocast_engine::REMOTE_IN_FLIGHT);

#[tokio::test]
async fn stream_reports_routes_and_live_frame_refuse_owner_mod_and_producer_phones() {
    use ferrocast_relay::remote::scope as relay;

    let frame = json!({ "v": 1, "type": "stream_reports", "data": { "ask": true } }).to_string();
    for (ours, theirs) in
        [(Role::Owner, relay::Role::Owner), (Role::Mod, relay::Role::Mod), (Role::Producer, relay::Role::Producer)]
    {
        assert!(!remote_scope::live_frame_allowed(ours, &frame), "{ours} got stream_reports frame");
        assert!(!relay::live_frame_allowed(theirs, &frame), "relay {theirs:?} got stream_reports frame");
        for (method, path) in
            [("GET", "/stream-reports"), ("POST", "/stream-reports/asked"), ("PUT", "/stream-reports/choice")]
        {
            assert!(!remote_scope::allowed(ours, method, path), "{ours} allowed {method} {path}");
            assert!(!relay::allowed(theirs, method, path), "relay {theirs:?} allowed {method} {path}");
        }
    }

    let (h, _dir) = handler().await;
    for role in ["owner", "mod", "producer"] {
        assert_eq!(ask(&h, role, "GET", "/api/v1/stream-reports", "").await.0, 403, "{role} GET");
        assert_eq!(ask(&h, role, "POST", "/api/v1/stream-reports/asked", "{}").await.0, 403, "{role} asked");
        assert_eq!(
            ask(&h, role, "PUT", "/api/v1/stream-reports/choice", r#"{"choice":"on"}"#).await.0,
            403,
            "{role} choice"
        );
    }
}

#[test]
fn media_ranges_are_cut_to_fit_one_answer() {
    use crate::remote::{RANGE_CHUNK, clamp_range};
    assert_eq!(clamp_range("bytes=0-"), format!("bytes=0-{}", RANGE_CHUNK - 1));
    assert_eq!(clamp_range("bytes=100-"), format!("bytes=100-{}", 100 + RANGE_CHUNK - 1));
    assert_eq!(clamp_range("bytes=0-99"), "bytes=0-99");
    assert_eq!(clamp_range("bytes=0-99999999"), format!("bytes=0-{}", RANGE_CHUNK - 1));
    assert_eq!(clamp_range("bytes=-500"), "bytes=-500");
    assert_eq!(clamp_range("bytes=-99999999"), format!("bytes=-{RANGE_CHUNK}"));
    assert_eq!(clamp_range("bytes=0-1,5-9"), "bytes=0-1,5-9", "several ranges: the route refuses");
    assert_eq!(clamp_range("items=1-2"), "items=1-2");
}

#[tokio::test]
async fn a_phone_streams_a_big_video_in_parts() {
    let (h, _dir) = handler().await;
    let mut data = vec![0u8; 10 * 1024 * 1024];
    data[4..8].copy_from_slice(b"ftyp");
    let media = h
        .engine_for_tests()
        .db(move |s| Ok(ferrocast_store::repo::media::save(s, "clip.mp4", &data).expect("saved")))
        .await
        .unwrap();
    let get = |range: Option<&str>| RemoteRequest {
        method: "GET".into(),
        path: format!("/api/v1/media/{}", media.id),
        headers: range.map(|r| vec![("range".to_string(), r.to_string())]).unwrap_or_default(),
        body: Vec::new(),
        device_id: "dv_test".into(),
        role: "owner".into(),
    };
    // A video's first ask (`bytes=0-`) gets the first 4 MB, with what it needs to ask on.
    let res = h.handle(get(Some("bytes=0-"))).await;
    assert_eq!(res.status, 206);
    assert_eq!(res.body.len() as u64, crate::remote::RANGE_CHUNK);
    let header = |n: &str| res.headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    assert_eq!(
        header("content-range"),
        Some(format!("bytes 0-{}/{}", crate::remote::RANGE_CHUNK - 1, 10 * 1024 * 1024))
    );
    assert_eq!(header("accept-ranges").as_deref(), Some("bytes"));
    assert_eq!(header("content-type").as_deref(), Some("video/mp4"));
    // The last part.
    let res = h.handle(get(Some("bytes=10000000-"))).await;
    assert_eq!((res.status, res.body.len()), (206, 10 * 1024 * 1024 - 10_000_000));
    // The whole file at once is too big for one answer: a clear 413, not a broken page.
    let res = h.handle(get(None)).await;
    assert_eq!(res.status, 413);
    let v: Value = serde_json::from_slice(&res.body).unwrap();
    assert_eq!(v["error"]["code"], "too_large");
}

#[tokio::test]
async fn a_phone_may_look_at_and_switch_the_cloud_bot_but_never_connect_it() {
    let (h, _dir) = handler().await;
    // An owner's phone reaches the two routes (the PC then asks the relay: no relay here, so
    // not 403 but the engine's own answer).
    for (method, path, body) in
        [("GET", "/api/v1/pro/bot", ""), ("PUT", "/api/v1/pro/bot/enabled", r#"{"enabled":false}"#)]
    {
        let (s, v) = ask(&h, "owner", method, path, body).await;
        assert_ne!(v["error"]["code"].as_str(), Some("not_allowed_for_role"), "owner {method} {path}: {s} {v}");
    }
    // Connecting, disconnecting and the rest of /pro stay on the PC.
    for (method, path) in [
        ("POST", "/api/v1/pro/bot/twitch/connect"),
        ("POST", "/api/v1/pro/bot/kick/connect"),
        ("DELETE", "/api/v1/pro/bot/twitch"),
        ("PUT", "/api/v1/pro/bot"),
        ("GET", "/api/v1/pro/bot/enabled"),
        ("PUT", "/api/v1/pro/bot/config"),
    ] {
        let (s, v) = ask(&h, "owner", method, path, "{}").await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "owner {method} {path}");
    }
    // A mod: nothing.
    for (method, path) in [("GET", "/api/v1/pro/bot"), ("PUT", "/api/v1/pro/bot/enabled")] {
        let (s, v) = ask(&h, "mod", method, path, r#"{"enabled":true}"#).await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "mod {method} {path}");
    }
    use ferrocast_relay::remote::scope as relay;
    assert!(relay::allowed(relay::Role::Owner, "GET", "/pro/bot"));
    assert!(relay::allowed(relay::Role::Owner, "PUT", "/pro/bot/enabled"));
    assert!(!relay::allowed(relay::Role::Owner, "POST", "/pro/bot/twitch/connect"));
    assert!(!relay::allowed(relay::Role::Mod, "GET", "/pro/bot"));
}

#[tokio::test]
async fn a_phone_may_look_at_the_tip_address_but_never_change_it() {
    let (h, _dir) = handler().await;
    let (s, v) = ask(&h, "owner", "GET", "/api/v1/pro/tips/domain", "").await;
    assert_ne!(v["error"]["code"].as_str(), Some("not_allowed_for_role"), "owner GET: {s} {v}");
    for (role, method) in [("owner", "PUT"), ("owner", "DELETE"), ("mod", "GET"), ("mod", "PUT")] {
        let (s, v) = ask(&h, role, method, "/api/v1/pro/tips/domain", r#"{"hostname":"tips.x.com"}"#).await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{role} {method}");
    }
    use ferrocast_relay::remote::scope as relay;
    assert!(relay::allowed(relay::Role::Owner, "GET", "/pro/tips/domain"));
    assert!(!relay::allowed(relay::Role::Owner, "PUT", "/pro/tips/domain"));
    assert!(!relay::allowed(relay::Role::Owner, "DELETE", "/pro/tips/domain"));
    assert!(!relay::allowed(relay::Role::Mod, "GET", "/pro/tips/domain"));
}

#[tokio::test]
async fn remote_owner_and_mod_are_refused_diagnostics_end_to_end() {
    let (h, _dir) = handler().await;
    for role in ["owner", "mod"] {
        for (method, path, body) in [
            ("GET", "/api/v1/diagnostics/preview", ""),
            ("POST", "/api/v1/diagnostics/report", r#"{"folder":"/tmp"}"#),
            ("POST", "/api/v1/diagnostics/report.zip", "{}"),
            ("GET", "/api/v1/diagnostics/pending-report", ""),
            ("POST", "/api/v1/diagnostics/pending-report/send", "{}"),
            ("DELETE", "/api/v1/diagnostics/pending-report", ""),
        ] {
            let (s, v) = ask(&h, role, method, path, body).await;
            assert_eq!(
                (s, v["error"]["code"].as_str()),
                (403, Some("not_allowed_for_role")),
                "expected 403 not_allowed_for_role for {role} {method} {path}: {v}"
            );
        }
    }
}

#[tokio::test]
async fn phone_owner_reads_requests_and_toggles_done_while_mod_and_menu_edits_stay_blocked() {
    let (h, _dir) = handler().await;
    let engine = h.engine_for_tests();
    let p = serde_json::json!({
        "provider": "stripe",
        "status": "captured",
        "payment_id": "pi_phone_1",
        "amount_minor": 20_000,
        "digits": 2,
        "currency": "INR",
        "name": "Asha",
        "message": "Private Discord: asha#1234",
        "at": 1_700_000_000_000i64,
        "private": true,
        "menu": { "code": "M1", "kind": "ask", "title": "Review VOD", "amount": 20_000, "currency": "INR" }
    });
    engine.ingest_tip_notice(&p).await.unwrap();

    // Owner phone can read requests and mark done/open.
    let (s, v) = ask(&h, "owner", "GET", "/api/v1/tips/requests", "").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["requests"][0]["message"], "Private Discord: asha#1234");
    let (s, v) = ask(&h, "owner", "POST", "/api/v1/tips/requests/stripe/pi_phone_1/done", "{}").await;
    assert_eq!((s, v["state"].as_str()), (200, Some("done")), "{v}");
    let (s, v) = ask(&h, "owner", "POST", "/api/v1/tips/requests/stripe/pi_phone_1/open", "{}").await;
    assert_eq!((s, v["state"].as_str()), (200, Some("open")), "{v}");

    // Owner phone can read menu route (gets 402/502 from engine, NOT 403) and is blocked from PUT /tips/menu.
    let (s, v) = ask(&h, "owner", "GET", "/api/v1/tips/menu", "").await;
    assert_ne!(v["error"]["code"].as_str(), Some("not_allowed_for_role"), "owner GET /tips/menu: {s} {v}");
    let (s, v) = ask(&h, "owner", "PUT", "/api/v1/tips/menu", r#"{"items":[]}"#).await;
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "{v}");

    // Mod phone is blocked from ALL Paid Menu routes and never sees private words.
    for (method, path, body) in [
        ("GET", "/api/v1/tips/menu", ""),
        ("PUT", "/api/v1/tips/menu", r#"{"items":[]}"#),
        ("GET", "/api/v1/tips/requests", ""),
        ("POST", "/api/v1/tips/requests/stripe/pi_phone_1/done", "{}"),
        ("POST", "/api/v1/tips/requests/stripe/pi_phone_1/open", "{}"),
    ] {
        let (s, v) = ask(&h, "mod", method, path, body).await;
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "mod {method} {path}: {v}");
    }

    // `tip_requests` live frame is visible to owner phone, NEVER to mod phone.
    let frame = serde_json::json!({ "v": 1, "type": "tip_requests", "data": { "open_count": 1 } }).to_string();
    assert!(remote_scope::live_frame_allowed(Role::Owner, &frame));
    assert!(!remote_scope::live_frame_allowed(Role::Mod, &frame));
}

// ── Producer Seat end-to-end, scope sweep, Watch, P5 privacy, P7 conflict & lifecycle ─

mod producer_seat_tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ferrocast_engine::producer::{Watch, WatchNo};
    use ferrocast_engine::studio_host::{
        OopsDone, OopsNo, OopsNow, PreviewRect, StudioAct, StudioHost, StudioSettings, StudioStatus,
    };
    use ferrocast_relay::remote::scope as relay_scope;

    use super::*;

    /// The app's own loop may end the seat first, so the picture can stop a moment after a tick.
    async fn stopped(watch: &FakeWatch, why: &str) {
        for _ in 0..1_000 {
            if !watch.watching() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{why}");
    }

    #[derive(Debug)]
    struct FakeWatch {
        watching: AtomicBool,
        blank_log: Mutex<Vec<bool>>,
        timeline: Arc<Mutex<Vec<String>>>,
        stops: std::sync::atomic::AtomicUsize,
        /// When set, a start waits here (the two sides connecting).
        hold: Mutex<Option<Arc<tokio::sync::Notify>>>,
        starting: tokio::sync::Notify,
    }

    impl FakeWatch {
        fn new() -> Self {
            Self::with_timeline(Arc::new(Mutex::new(Vec::new())))
        }

        fn with_timeline(timeline: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                watching: AtomicBool::new(false),
                blank_log: Mutex::new(Vec::new()),
                timeline,
                stops: std::sync::atomic::AtomicUsize::new(0),
                hold: Mutex::new(None),
                starting: tokio::sync::Notify::new(),
            }
        }

        fn blanks(&self) -> Vec<bool> {
            self.blank_log.lock().unwrap().clone()
        }

        fn stop_count(&self) -> usize {
            self.stops.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Watch for FakeWatch {
        async fn start(&self, offer: String) -> Result<String, WatchNo> {
            if offer.contains("bad") {
                return Err(WatchNo::InvalidOffer("Bad SDP offer.".into()));
            }
            let hold = self.hold.lock().unwrap().clone();
            if let Some(hold) = hold {
                self.starting.notify_one();
                hold.notified().await;
            }
            self.watching.store(true, Ordering::SeqCst);
            Ok(format!("answer-for:{offer}"))
        }

        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.watching.store(false, Ordering::SeqCst);
        }

        fn blank(&self, blank: bool) {
            self.blank_log.lock().unwrap().push(blank);
            self.timeline.lock().unwrap().push(format!("blank:{blank}"));
        }

        fn watching(&self) -> bool {
            self.watching.load(Ordering::SeqCst)
        }
    }

    #[derive(Debug)]
    struct StudioInnerState {
        scenes: Vec<String>,
        current: String,
        sounds: Vec<(String, f32, bool, bool)>,
        levels: serde_json::Map<String, Value>,
        replay_active: bool,
        replay_file: String,
        streaming: bool,
        oops_ready: bool,
        sources: Vec<Value>,
        /// (a scene, the scene shown inside it)
        nested: Vec<(String, String)>,
        /// Studio Mode's preview
        preview: Option<String>,
        slow_sound: bool,
        /// A rename says it began (0), then waits (1).
        rename_gate: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
        switched_log: Vec<String>,
        timeline: Arc<Mutex<Vec<String>>>,
    }

    #[derive(Debug)]
    struct FakeStudio {
        st: Mutex<StudioInnerState>,
    }

    impl FakeStudio {
        fn new() -> Self {
            Self::with_timeline(Arc::new(Mutex::new(Vec::new())))
        }

        fn with_timeline(timeline: Arc<Mutex<Vec<String>>>) -> Self {
            let mut levels = serde_json::Map::new();
            levels.insert("Mic".into(), json!({ "peak": [-12.0, -12.0] }));
            levels.insert("Music".into(), json!({ "peak": [-18.0, -18.0] }));
            levels.insert("SecretMic".into(), json!({ "peak": [-6.0, -6.0] }));
            Self {
                st: Mutex::new(StudioInnerState {
                    scenes: vec!["Main".into(), "Game".into(), "BRB".into(), "SecretDesk".into(), "AutoScreen".into()],
                    current: "Main".into(),
                    sounds: vec![
                        ("Mic".into(), 0.0, false, true),
                        ("Music".into(), -6.0, false, true),
                        ("SecretMic".into(), 0.0, false, false),
                    ],
                    levels,
                    replay_active: true,
                    replay_file: "/Users/streamer/Movies/secret_replay_file.mp4".into(),
                    streaming: false,
                    oops_ready: true,
                    sources: vec![json!({
                        "kind": "screen_capture",
                        "name": "FullScreenSource",
                        "scenes": ["AutoScreen"],
                        "capture": 0
                    })],
                    nested: Vec::new(),
                    preview: None,
                    slow_sound: false,
                    rename_gate: None,
                    switched_log: Vec::new(),
                    timeline,
                }),
            }
        }

        fn set_scene(&self, scene: &str) {
            self.st.lock().unwrap().current = scene.to_string();
        }

        fn set_sound_db(&self, name: &str, volume_db: f32) {
            let mut st = self.st.lock().unwrap();
            if let Some(row) = st.sounds.iter_mut().find(|r| r.0 == name) {
                row.1 = volume_db;
            }
        }

        fn set_streaming(&self, on: bool) {
            self.st.lock().unwrap().streaming = on;
        }

        fn act_now(&self, act: StudioAct) -> Result<Value, String> {
            let mut st = self.st.lock().unwrap();
            match act {
                StudioAct::Scenes => Ok(json!({
                    "scenes": st.scenes.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>(),
                    "current": st.current,
                    "preview": st.preview,
                })),
                StudioAct::TransitionNow { .. } => {
                    let scene = st.preview.clone().ok_or("Studio Mode is off")?;
                    st.current = scene.clone();
                    st.timeline.lock().unwrap().push(format!("switch:{scene}"));
                    Ok(Value::Null)
                }
                // As the desktop's: scenes, mixer and what is shown in the scene on air, in one read.
                StudioAct::WatchSnapshot => {
                    let mut items = serde_json::Map::new();
                    items.insert(st.current.clone(), json!([]));
                    if let Some((_, inside)) = st.nested.iter().find(|(s, _)| *s == st.current) {
                        items.insert(inside.clone(), json!([]));
                    }
                    Ok(json!({
                        "scenes": {
                            "scenes": st.scenes.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>(),
                            "current": st.current,
                        },
                        "audio": st.sounds.iter().map(|(n, vol, muted, global_main)| {
                            json!({ "name": n, "volume_db": *vol, "muted": *muted, "global_main": *global_main })
                        }).collect::<Vec<_>>(),
                        "items": items,
                    }))
                }
                StudioAct::Items { scene } => Ok(Value::Array(
                    st.nested
                        .iter()
                        .filter(|(s, _)| *s == scene)
                        .map(|(_, inside)| json!({ "kind": "scene", "name": inside, "visible": true }))
                        .collect(),
                )),
                StudioAct::Rename { name, new_name } => {
                    if st.scenes.contains(&new_name) {
                        return Err(format!("{new_name} is taken"));
                    }
                    for s in st.scenes.iter_mut().filter(|s| **s == name) {
                        *s = new_name.clone();
                    }
                    Ok(Value::Null)
                }
                StudioAct::DuplicateScene { name, .. } => {
                    st.scenes.push(name);
                    Ok(Value::Null)
                }
                StudioAct::SetCurrent { scene } => {
                    if !st.scenes.contains(&scene) {
                        return Err(format!("No scene named {scene}"));
                    }
                    st.current = scene.clone();
                    st.switched_log.push(scene.clone());
                    st.timeline.lock().unwrap().push(format!("switch:{scene}"));
                    Ok(Value::Null)
                }
                StudioAct::Audio { .. } => Ok(Value::Array(
                    st.sounds
                        .iter()
                        .map(|(n, vol, muted, global_main)| {
                            json!({ "name": n, "volume_db": *vol, "muted": *muted, "global_main": *global_main })
                        })
                        .collect(),
                )),
                StudioAct::AudioByName { name } => st
                    .sounds
                    .iter()
                    .find(|r| r.0 == name)
                    .map(|(n, vol, muted, global_main)| {
                        json!({ "name": n, "volume_db": *vol, "muted": *muted, "global_main": *global_main })
                    })
                    .ok_or_else(|| format!("No sound named {name}")),
                StudioAct::SetAudio { name, change } => {
                    let Some(row) = st.sounds.iter_mut().find(|r| r.0 == name) else {
                        return Err(format!("No sound named {name}"));
                    };
                    if let Some(v) = change.volume_db {
                        row.1 = v;
                    }
                    if let Some(m) = change.muted {
                        row.2 = m;
                    }
                    Ok(Value::Null)
                }
                StudioAct::Sources => Ok(Value::Array(st.sources.clone())),
                StudioAct::Update { name, settings } => {
                    for s in st.sources.iter_mut().filter(|s| s["name"] == name.as_str()) {
                        s["capture"] = settings["capture"].clone();
                    }
                    st.timeline.lock().unwrap().push(format!("update:{name}"));
                    Ok(Value::Null)
                }
                StudioAct::Levels { names, .. } => {
                    let mut m = serde_json::Map::new();
                    for n in names {
                        if let Some(v) = st.levels.get(&n) {
                            m.insert(n, v.clone());
                        }
                    }
                    Ok(Value::Object(m))
                }
                _ => Ok(Value::Null),
            }
        }
    }

    fn linear_to_db(vol: f64) -> f32 {
        if vol <= 0.0 { -100.0 } else { (20.0 * vol.log10()).clamp(-100.0, 26.0) as f32 }
    }

    #[async_trait::async_trait]
    impl StudioHost for FakeStudio {
        async fn status(&self) -> StudioStatus {
            StudioStatus { available: true, running: true, ..Default::default() }
        }
        async fn start(&self) -> Result<StudioStatus, String> {
            Ok(self.status().await)
        }
        async fn stop(&self) -> Result<StudioStatus, String> {
            Ok(Default::default())
        }
        async fn kinds(&self) -> Result<Value, String> {
            Ok(json!([]))
        }
        async fn options(&self, _kind: String) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn preview(&self, _rect: Option<PreviewRect>) -> Result<(), String> {
            Ok(())
        }
        async fn defaults(&self, _kind: String) -> Result<Value, String> {
            Ok(json!({}))
        }
        async fn act(&self, act: StudioAct) -> Result<Value, String> {
            if matches!(act, StudioAct::Rename { .. }) {
                let gate = self.st.lock().unwrap().rename_gate.clone();
                if let Some(gate) = gate {
                    gate.0.notify_one();
                    gate.1.notified().await;
                }
            }
            // The app's own hop to its main thread: others get their turn before and after.
            let slow = matches!(act, StudioAct::SetAudio { .. }) && self.st.lock().unwrap().slow_sound;
            for _ in 0..if slow { 20 } else { 0 } {
                tokio::task::yield_now().await;
            }
            let out = self.act_now(act);
            for _ in 0..if slow { 20 } else { 0 } {
                tokio::task::yield_now().await;
            }
            out
        }
        async fn settings(&self) -> StudioSettings {
            StudioSettings::default()
        }
        async fn set_settings(&self, _s: StudioSettings) -> Result<Option<String>, String> {
            Ok(None)
        }
        async fn stats(&self) -> Result<Value, String> {
            let st = self.st.lock().unwrap();
            Ok(json!({ "replay": { "active": st.replay_active, "last": st.replay_file } }))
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
            Ok(json!({ "active": self.st.lock().unwrap().streaming }))
        }
        async fn replay_save(&self) -> Result<Value, String> {
            Ok(json!({ "file": self.st.lock().unwrap().replay_file }))
        }
        fn oops(&self) -> Result<OopsDone, OopsNo> {
            let st = self.st.lock().unwrap();
            if !st.streaming {
                return Err(OopsNo::NotLive);
            }
            if !st.oops_ready {
                return Err(OopsNo::NotArmed);
            }
            Ok(OopsDone { cut_ms: 8_000, back_ms: 0 })
        }
        fn oops_state(&self) -> Option<OopsNow> {
            Some(OopsNow { ready: self.st.lock().unwrap().oops_ready, back_ms: 0, why_not_ready: None })
        }
        async fn obs_collections(&self) -> Result<Value, String> {
            Ok(json!([]))
        }
        async fn import_obs(&self, _id: String) -> Result<Value, String> {
            Ok(Value::Null)
        }
    }

    fn concrete_path(rel_path: &str) -> String {
        rel_path
            .split('/')
            .map(|s| if s.starts_with('{') && s.ends_with('}') { "id123" } else { s })
            .collect::<Vec<_>>()
            .join("/")
    }

    fn is_producer_contract_route(method: &str, rel_path: &str) -> bool {
        matches!(
            (method, rel_path),
            ("GET", "/producer/show")
                | ("POST", "/producer/scene")
                | ("PUT", "/producer/sounds/{id}")
                | ("POST", "/producer/oops")
                | ("POST", "/producer/brb")
                | ("POST", "/producer/replay")
                | ("POST", "/producer/marker")
                | ("POST", "/producer/alerts/pause")
                | ("POST", "/producer/alerts/resume")
                | ("POST", "/producer/alerts/skip")
                | ("POST", "/producer/alerts/again")
                | ("POST", "/producer/cue")
                | ("GET", "/producer/chat")
                | ("POST", "/producer/watch")
                | ("DELETE", "/producer/watch")
        )
    }

    #[tokio::test]
    async fn every_server_route_is_checked_against_producer_owner_and_mod_on_both_sides() {
        let (h, _dir) = handler().await;

        let mut routes: Vec<(&str, &str)> = crate::spec::all_rest_routes().map(|r| (r.method, r.rel_path)).collect();
        routes.push(("GET", "/live"));

        for &(method, template) in &routes {
            let probe = concrete_path(template);
            let allowed_p = is_producer_contract_route(method, template);

            // Both relay and PC scope tables match exact contract allowlist.
            assert_eq!(
                relay_scope::allowed(relay_scope::Role::Producer, method, &probe),
                allowed_p,
                "relay {method} {probe}"
            );
            assert_eq!(remote_scope::allowed(Role::Producer, method, &probe), allowed_p, "pc {method} {probe}");

            if !allowed_p {
                let (s, v) = ask(&h, "producer", method, &format!("/api/v1{probe}"), "{}").await;
                assert_eq!(
                    (s, v["error"]["code"].as_str()),
                    (403, Some("not_allowed_for_role")),
                    "producer must get 403 on {method} {probe}: {v}"
                );
            }

            // Owner & Mod phones must get 403 on EVERYTHING under /producer.
            if template.starts_with("/producer") {
                for role in ["owner", "mod"] {
                    let r_enum = if role == "owner" { Role::Owner } else { Role::Mod };
                    let rr_enum = if role == "owner" { relay_scope::Role::Owner } else { relay_scope::Role::Mod };
                    assert!(!remote_scope::allowed(r_enum, method, &probe));
                    assert!(!relay_scope::allowed(rr_enum, method, &probe));
                    let (s, v) = ask(&h, role, method, &format!("/api/v1{probe}"), "{}").await;
                    assert_eq!(
                        (s, v["error"]["code"].as_str()),
                        (403, Some("not_allowed_for_role")),
                        "{role} {method} {probe}"
                    );
                }
            }

            // Wrong methods & path-traversal / encoded-slash / double-slash / trailing-slash attacks.
            for other_method in ["GET", "POST", "PUT", "DELETE", "PATCH"] {
                if !is_producer_contract_route(other_method, template) {
                    assert!(!relay_scope::allowed(relay_scope::Role::Producer, other_method, &probe));
                    assert!(!remote_scope::allowed(Role::Producer, other_method, &probe));
                    let (s, v) = ask(&h, "producer", other_method, &format!("/api/v1{probe}"), "{}").await;
                    assert_eq!(
                        (s, v["error"]["code"].as_str()),
                        (403, Some("not_allowed_for_role")),
                        "producer {other_method} {probe}: {v}"
                    );
                }
            }
            for odd in [
                format!("{probe}/"),
                probe.replacen('/', "//", 1),
                format!("/producer/..{}", probe),
                probe.replace('/', "%2f"),
            ] {
                assert!(!relay_scope::allowed(relay_scope::Role::Producer, method, &odd), "relay odd {odd}");
                assert!(!remote_scope::allowed(Role::Producer, method, &odd), "pc odd {odd}");
                let (s, v) = ask(&h, "producer", method, &format!("/api/v1{odd}"), "{}").await;
                assert_eq!((s, v["error"]["code"].as_str()), (403, Some("not_allowed_for_role")), "odd {method} {odd}");
            }
        }
    }

    #[tokio::test]
    async fn producer_answers_and_frames_contain_no_secrets_paths_private_names_destinations_or_tips() {
        let (h, secrets, _dir) = handler_with_secrets().await;
        let engine = h.engine_for_tests().clone();
        let studio = Arc::new(FakeStudio::new());
        engine.set_studio_host(studio.clone());

        // Populate sensitive secrets, OBS password, destination key, tips, chat, and paths.
        secrets.set("obs-password", "obs_super_secret_pw").unwrap();
        let _ = engine
            .save_obs(
                ferrocast_obs::ObsConfig { host: "127.0.0.1".into(), port: 4455 },
                ferrocast_engine::PasswordChange::Set("obs_super_secret_pw".into()),
            )
            .await;
        let _ = engine
            .save_discord(
                json!({ "webhook_url": "https://discord.com/api/webhooks/123/DISCORD_SECRET_KEY" })
                    .as_object()
                    .unwrap(),
            )
            .await;
        engine
            .add_golive_destination(
                "SecretDestName",
                "rtmp://secret.example/live",
                "live_SECRETSTREAMKEY999",
                ferrocast_engine::golive::Canvas::Main,
            )
            .await
            .unwrap();
        let _ = engine.patch_scenes_config(&json!({ "brb_scene": "SecretDesk" }).as_object().unwrap().clone()).await;

        // Mark `SecretDesk` & `SecretMic` private; `AutoScreen` started private by P5.
        engine.producer_set_private(vec!["SecretDesk".into()], vec!["SecretMic".into()]).await.unwrap();

        let mut live_rx = engine.subscribe_live();
        // Feed a private tip AND a public chat line.
        engine
            .ingest_tip_notice(&json!({
                "provider": "stripe",
                "status": "captured",
                "payment_id": "pi_secret_1",
                "amount_minor": 50_000,
                "digits": 2,
                "currency": "USD",
                "name": "Tipper",
                "message": "SECRET_TIP_PRIVATE_NOTE_XYZ",
                "at": 1_700_000_000_000i64,
                "private": true,
            }))
            .await
            .unwrap();
        let mut chatter = Actor::named(Platform::Twitch, "Chatter");
        chatter.color = Some("#ff00aa".into());
        engine
            .submit(Event {
                id: "ev_chat_pub".into(),
                seq: 0,
                platform: Platform::Twitch,
                channel: None,
                source_id: Some("msg_1".into()),
                occurred_at: Millis(ferrocast_engine::now().0),
                received_at: Millis(ferrocast_engine::now().0),
                origin: ferrocast_core::event::Origin::Live,
                kind: EventKind::ChatMessage {
                    actor: chatter,
                    content: Content::plain("hello stream!"),
                    reply_to: None,
                    is_action: false,
                },
                raw: None,
                item_title: None,
            })
            .await
            .unwrap();

        // Both are kept in turn, a moment later: once the chat line is there, so is the tip.
        for _ in 0..1_000 {
            if !engine.producer_chat().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Verify AutoScreen automatically started as private per P5.
        let seat = engine.producer_seat().await.unwrap();
        assert!(seat.private.scenes.contains(&"AutoScreen".to_string()), "{:?}", seat.private);
        assert!(seat.private.scenes.contains(&"SecretDesk".to_string()));

        // Call every P endpoint.
        studio.set_streaming(true);
        let (_, show) = ask(&h, "producer", "GET", "/api/v1/producer/show", "").await;
        let scene_names: Vec<&str> =
            show["scenes"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert!(!scene_names.contains(&"SecretDesk") && !scene_names.contains(&"AutoScreen"), "{show}");
        let sound_names: Vec<&str> =
            show["sounds"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(sound_names, vec!["Mic", "Music"]);

        let mic_id = show["sounds"][0]["id"].as_str().unwrap().to_string();
        let game_id = show["scenes"].as_array().unwrap().iter().find(|s| s["name"] == "Game").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Volume > 1.0 refused; valid changes succeed and never exceed 0 dB.
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":1.5}"#).await.0,
            400
        );
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":-0.1}"#).await.0,
            400
        );
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":0.5,"muted":false}"#)
                .await
                .0,
            204
        );
        assert_eq!(
            ask(&h, "producer", "POST", "/api/v1/producer/scene", &json!({ "id": game_id }).to_string()).await.0,
            204
        );

        // Private / missing scenes and sounds answer identically (404 not_found).
        let (s_miss, v_miss) = ask(&h, "producer", "POST", "/api/v1/producer/scene", r#"{"id":"nonexistent"}"#).await;
        assert_eq!((s_miss, v_miss["error"]["code"].as_str()), (404, Some("not_found")));
        let (_, v_priv_snd) =
            ask(&h, "producer", "PUT", "/api/v1/producer/sounds/not_found_id", r#"{"muted":false}"#).await;
        assert_eq!(v_priv_snd["error"]["code"], "not_found");

        let oops = ask(&h, "producer", "POST", "/api/v1/producer/oops", "").await;
        let brb = ask(&h, "producer", "POST", "/api/v1/producer/brb", r#"{"on":true}"#).await;
        let replay = ask(&h, "producer", "POST", "/api/v1/producer/replay", "").await;
        let marker = ask(&h, "producer", "POST", "/api/v1/producer/marker", "").await;
        let apause = ask(&h, "producer", "POST", "/api/v1/producer/alerts/pause", "").await;
        let aagain = ask(&h, "producer", "POST", "/api/v1/producer/alerts/again", "").await;
        let aresume = ask(&h, "producer", "POST", "/api/v1/producer/alerts/resume", "").await;
        let askip = ask(&h, "producer", "POST", "/api/v1/producer/alerts/skip", "").await;
        let cue = ask(&h, "producer", "POST", "/api/v1/producer/cue", r#"{"cue":"mic"}"#).await;
        let chat = ask(&h, "producer", "GET", "/api/v1/producer/chat", "").await;
        assert_eq!(oops.0, 200);
        assert_eq!((brb.0, brb.1["on"].as_bool()), (200, Some(true)));
        assert_eq!((replay.0, replay.1["saved"].as_bool()), (200, Some(true)));
        assert_eq!(marker.0, 201);
        assert_eq!(apause.0, 200);
        assert_eq!(aagain.0, 200);
        assert_eq!(aresume.0, 200);
        assert_eq!(askip.0, 200);
        assert_eq!(cue.0, 204);
        assert_eq!(chat.0, 200);
        assert_eq!(chat.1.as_array().unwrap().len(), 1);
        assert_eq!(
            chat.1[0],
            json!({ "platform": "twitch", "name": "Chatter", "colour": "#ff00aa", "text": "hello stream!" })
        );

        // Search EVERY serialized response and emitted producer live frame for secrets/paths/private strings.
        let mut corpus = String::new();
        for v in [&show, &v_miss, &oops.1, &brb.1, &replay.1, &marker.1, &apause.1, &aagain.1, &chat.1] {
            corpus.push_str(&v.to_string());
        }
        while let Ok(f) = live_rx.try_recv() {
            if f.text.contains("\"producer\"")
                || f.text.contains("\"producer_levels\"")
                || f.text.contains("\"producer_chat\"")
            {
                corpus.push_str(&f.text);
            }
        }
        for forbidden in [
            "obs_super_secret_pw",
            "DISCORD_SECRET_KEY",
            "SecretDestName",
            "live_SECRETSTREAMKEY999",
            "SECRET_TIP_PRIVATE_NOTE_XYZ",
            "/Users/streamer/Movies/secret_replay_file.mp4",
            "secret_replay_file.mp4",
            "SecretDesk",
            "AutoScreen",
            "SecretMic",
        ] {
            assert!(!corpus.contains(forbidden), "leaked `{forbidden}` in producer output: {corpus}");
        }

        // Private scene on air yields on_air: null.
        studio.set_scene("SecretDesk");
        let (_, show_priv) = ask(&h, "producer", "GET", "/api/v1/producer/show", "").await;
        assert!(show_priv["on_air"].is_null(), "private scene must produce on_air: null, got {show_priv}");
    }

    #[tokio::test]
    async fn producer_watch_requires_provider_blanks_on_private_and_stops_on_remove() {
        let w = world().await;
        w.make_pro().await;
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let studio = Arc::new(FakeStudio::with_timeline(timeline.clone()));
        w.engine.set_studio_host(studio.clone());
        let _ = w.patch_scenes_or_priv(&w.engine, vec!["SecretDesk".into()], vec!["SecretMic".into()]).await;

        // Before Watch is set: POST and DELETE /producer/watch both return 503 picture_unavailable.
        let (s, link) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 201, "{link}");
        let code = link["url"].as_str().unwrap().split("#pair=").nth(1).unwrap().to_string();
        let res = w.http.post(format!("{}/r/v1/pair", w.relay)).json(&json!({ "code": code })).send().await.unwrap();
        let tok = res.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
        w.pc_online(&tok, true).await;

        let (s, v) = w.phone(Method::POST, "/r/api/v1/producer/watch", &tok, Some(json!({ "offer": "v=0\r\n" }))).await;
        assert_eq!((s, v["error"]["code"].as_str()), (503, Some("picture_unavailable")));
        let (s, v) = w.phone(Method::DELETE, "/r/api/v1/producer/watch", &tok, None).await;
        assert_eq!((s, v["error"]["code"].as_str()), (503, Some("picture_unavailable")));

        // Attach Watch provider; configure private BRB scene; verify blank(true) BEFORE switch & blank(false) after leaving.
        let watch = Arc::new(FakeWatch::with_timeline(timeline.clone()));
        set_watch_like_the_app(&w.engine, watch.clone());
        w.engine.patch_scenes_config(&json!({ "brb_scene": "SecretDesk" }).as_object().unwrap().clone()).await.unwrap();

        let (s, ans) =
            w.phone(Method::POST, "/r/api/v1/producer/watch", &tok, Some(json!({ "offer": "offer1" }))).await;
        assert_eq!((s, ans["answer"].as_str()), (200, Some("answer-for:offer1")));
        assert!(watch.watching());

        let (_, seat) = w.desk(Method::GET, "/producer/seat", None).await;
        assert_eq!(seat["person"]["watching"], true);

        timeline.lock().unwrap().clear();
        // Producer turns BRB on onto private SecretDesk -> blank(true) fires BEFORE switch!
        let (s, _) = w.phone(Method::POST, "/r/api/v1/producer/brb", &tok, Some(json!({ "on": true }))).await;
        assert_eq!(s, 200);
        assert_eq!(watch.blanks().last(), Some(&true));
        {
            let log = timeline.lock().unwrap();
            let b_idx = log.iter().position(|e| e == "blank:true").expect("blank(true) missing");
            let s_idx = log.iter().position(|e| e == "switch:SecretDesk").expect("switch:SecretDesk missing");
            assert!(b_idx < s_idx, "expected blank(true) before switch:SecretDesk, got {log:?}");
        }

        timeline.lock().unwrap().clear();
        // Leave private scene -> switch completes BEFORE blank(false).
        let (_, show) = w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await;
        let main_id = show["scenes"].as_array().unwrap().iter().find(|s| s["name"] == "Main").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let (s, _) = w.phone(Method::POST, "/r/api/v1/producer/scene", &tok, Some(json!({ "id": main_id }))).await;
        assert_eq!(s, 204);
        assert_eq!(watch.blanks().last(), Some(&false));
        {
            let log = timeline.lock().unwrap();
            let s_idx = log.iter().position(|e| e == "switch:Main").expect("switch:Main missing");
            let b_idx = log.iter().position(|e| e == "blank:false").expect("blank(false) missing");
            assert!(s_idx < b_idx, "expected switch:Main before blank(false), got {log:?}");
        }

        // Streamer switches onto private SecretDesk directly -> engine sees it and calls blank(true).
        studio.set_scene("SecretDesk");
        w.engine.producer_tick().await;
        assert_eq!(watch.blanks().last(), Some(&true));

        // The streamer puts a private scene on air: blank before the switch, also when it is only
        // shown inside a public one.
        for (scene, nested) in [("SecretDesk", None), ("Game", Some(("Game", "SecretDesk")))] {
            studio.set_scene("Main");
            studio.st.lock().unwrap().nested = nested.into_iter().map(|(a, b)| (a.into(), b.into())).collect();
            w.engine.producer_tick().await;
            assert_eq!(watch.blanks().last(), Some(&false), "{scene}");
            timeline.lock().unwrap().clear();
            w.engine.studio_act(StudioAct::SetCurrent { scene: scene.into() }).await.unwrap();
            assert_eq!(*timeline.lock().unwrap(), ["blank:true".to_string(), format!("switch:{scene}")]);
            w.engine.producer_tick().await;
            assert_eq!(watch.blanks().last(), Some(&true), "{scene} stays blank");
        }
        studio.st.lock().unwrap().nested.clear();

        // A private scene stays private under a new name, and so does a copy of it.
        w.engine.studio_act(StudioAct::Rename { name: "SecretDesk".into(), new_name: "Renamed".into() }).await.unwrap();
        w.engine
            .studio_act(StudioAct::DuplicateScene { scene: "Renamed".into(), name: "Copied".into() })
            .await
            .unwrap();
        let (_, show) = w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await;
        let names: Vec<&str> = show["scenes"].as_array().unwrap().iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(names, ["Main", "Game", "BRB"], "{show}");

        // DELETE /producer/watch stops video.
        let (s, _) = w.phone(Method::DELETE, "/r/api/v1/producer/watch", &tok, None).await;
        assert_eq!(s, 204);
        assert!(!watch.watching());
        let stops_before = watch.stop_count();

        // Start watching again, open live socket, then DELETE /producer/seat cuts WS, refuses next call & calls stop().
        let (s, _) = w.phone(Method::POST, "/r/api/v1/producer/watch", &tok, Some(json!({ "offer": "offer2" }))).await;
        assert_eq!(s, 200);
        let (_, tkt) = w.phone(Method::POST, "/r/v1/ticket", &tok, Some(json!({ "for": "live" }))).await;
        let ws_url =
            format!("{}/r/api/v1/live?ticket={}", w.relay.replacen("http", "ws", 1), tkt["ticket"].as_str().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();

        let (s, _) = w.desk(Method::DELETE, "/producer/seat", None).await;
        assert_eq!(s, 204);
        assert!(!watch.watching());
        assert!(watch.stop_count() > stops_before, "removing seat must call Watch::stop()");
        // Next call immediately fails with 401.
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 401);
        // Live socket closes with CLOSE_REVOKED (4401).
        let close_code = loop {
            match tokio::time::timeout(Duration::from_secs(3), ws.next()).await.unwrap() {
                Some(Ok(Message::Close(c))) => break c.map(|f| u16::from(f.code)),
                Some(Ok(_)) => continue,
                _ => break None,
            }
        };
        assert_eq!(close_code, Some(4401));
    }

    impl World {
        async fn patch_scenes_or_priv(
            &self,
            engine: &Engine,
            scenes: Vec<String>,
            sounds: Vec<String>,
        ) -> ferrocast_engine::producer::ProducerPrivate {
            engine.producer_set_private(scenes, sounds).await.unwrap()
        }
    }

    #[derive(Default)]
    struct CaptureLines {
        lines: Mutex<Vec<String>>,
    }

    struct CaptureSub {
        out: Arc<CaptureLines>,
    }

    struct LineVisitor<'a>(&'a mut String);
    impl tracing::field::Visit for LineVisitor<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.0.push_str(&format!("{}={:?};", field.name(), value));
        }
    }

    impl tracing::Subscriber for CaptureSub {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::INFO
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut s = format!("{}:", event.metadata().target());
            event.record(&mut LineVisitor(&mut s));
            self.out.lines.lock().unwrap().push(s);
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    /// The app does this on its main thread, where there is no async runtime.
    fn set_watch_like_the_app(engine: &ferrocast_engine::Engine, watch: Arc<FakeWatch>) {
        let engine = engine.clone();
        std::thread::spawn(move || engine.set_watch(watch)).join().unwrap();
    }

    /// Studio Mode: the scene in the preview now decides, not the one seen at the last look.
    #[tokio::test]
    async fn a_private_preview_is_blank_before_it_goes_on_air() {
        let w = world().await;
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let studio = Arc::new(FakeStudio::with_timeline(timeline.clone()));
        let watch = Arc::new(FakeWatch::with_timeline(timeline.clone()));
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());
        let _ = w.patch_scenes_or_priv(&w.engine, vec!["SecretDesk".into()], vec![]).await;
        studio.st.lock().unwrap().preview = Some("Game".into());
        w.engine.producer_watch_start(None, "offer").await.unwrap();
        w.engine.producer_tick().await;
        timeline.lock().unwrap().clear();

        w.engine.studio_act(StudioAct::TransitionNow { quick: None }).await.unwrap();
        assert_eq!(*timeline.lock().unwrap(), ["switch:Game"], "a public scene never blanks");

        studio.st.lock().unwrap().preview = Some("SecretDesk".into());
        w.engine.studio_act(StudioAct::TransitionNow { quick: None }).await.unwrap();
        assert_eq!(*timeline.lock().unwrap(), ["switch:Game", "blank:true", "switch:SecretDesk"]);
        w.engine.producer_tick().await;
        assert_eq!(watch.blanks().last(), Some(&true));
    }

    /// The browser asks for the picture again while the first try still connects: the first one
    /// failing must not switch off the blanking of the second.
    #[tokio::test]
    async fn a_given_up_picture_leaves_the_next_one_guarded() {
        let w = world().await;
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let studio = Arc::new(FakeStudio::with_timeline(timeline.clone()));
        let watch = Arc::new(FakeWatch::with_timeline(timeline.clone()));
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());
        let _ = w.patch_scenes_or_priv(&w.engine, vec!["SecretDesk".into()], vec![]).await;
        let hold = Arc::new(tokio::sync::Notify::new());
        *watch.hold.lock().unwrap() = Some(hold.clone());
        let engine = w.engine.clone();
        let second = tokio::spawn(async move { engine.producer_watch_start(None, "offer").await });
        watch.starting.notified().await;
        assert!(w.engine.producer_watch_start(None, "bad").await.is_err());
        hold.notify_one();
        second.await.unwrap().unwrap();
        timeline.lock().unwrap().clear();
        w.engine.studio_act(StudioAct::SetCurrent { scene: "SecretDesk".into() }).await.unwrap();
        assert_eq!(*timeline.lock().unwrap(), ["blank:true", "switch:SecretDesk"]);
    }

    /// A window's capture turned into the whole screen: blank before it shows, and its scene is
    /// private from then on.
    #[tokio::test]
    async fn a_capture_turned_into_the_whole_screen_is_never_seen() {
        let w = world().await;
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let studio = Arc::new(FakeStudio::with_timeline(timeline.clone()));
        let watch = Arc::new(FakeWatch::with_timeline(timeline.clone()));
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());
        studio.st.lock().unwrap().sources.push(json!({
            "kind": "screen_capture", "name": "Window", "scenes": ["Main"], "capture": 1
        }));
        w.engine.producer_watch_start(None, "offer").await.unwrap();
        assert_eq!(watch.blanks().last(), Some(&false));
        timeline.lock().unwrap().clear();
        let whole = StudioAct::Update { name: "Window".into(), settings: json!({ "capture": 0 }) };
        w.engine.studio_act(whole).await.unwrap();
        w.engine.producer_tick().await;
        assert_eq!(*timeline.lock().unwrap(), ["blank:true", "update:Window"]);
        let show = w.engine.producer_show().await.unwrap();
        assert!(show.scenes.iter().all(|s| s.name != "Main"), "{:?}", show.scenes);
    }

    /// What the streamer moved just before the friend pressed "Be right back" stays theirs, also
    /// above 0 dB.
    #[tokio::test]
    async fn be_right_back_keeps_what_the_streamer_just_moved() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        w.engine.set_studio_host(studio.clone());
        let show = w.engine.producer_show().await.unwrap();
        let mic = show.sounds.iter().find(|s| s.name == "Mic").unwrap().id.clone();
        studio.set_sound_db("Mic", 6.0);
        let _ = w.engine.producer_brb(true).await;
        let err = w.engine.producer_set_sound(&mic, Some(0.5), None).await.unwrap_err();
        assert!(matches!(err, ferrocast_engine::EngineError::Refused { status: 409, .. }), "{err:?}");
        let shown = w.engine.producer_show().await.unwrap();
        assert!(shown.sounds.iter().all(|s| s.volume <= 1.0));
    }

    /// A friend's page asking for the show all the time must not keep the seat's end from being
    /// noticed.
    #[tokio::test]
    async fn asking_for_the_show_never_outlives_the_stream() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        let watch = Arc::new(FakeWatch::new());
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());
        studio.set_streaming(true);
        w.engine.producer_watch_start(None, "offer").await.unwrap();
        w.engine.producer_tick().await;
        studio.set_streaming(false);
        for _ in 0..40 {
            w.engine.producer_show().await.unwrap();
            if !watch.watching() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the picture went on after the stream ended");
    }

    /// A rename that didn't happen leaves the private list as it was.
    #[tokio::test]
    async fn a_failed_rename_hides_nothing_else() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        w.engine.set_studio_host(studio.clone());
        let _ = w.patch_scenes_or_priv(&w.engine, vec!["SecretDesk".into()], vec![]).await;
        let rename = StudioAct::Rename { name: "SecretDesk".into(), new_name: "Main".into() };
        assert!(w.engine.studio_act(rename).await.is_err());
        let show = w.engine.producer_show().await.unwrap();
        assert_eq!(show.scenes.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Main", "Game", "BRB"]);
    }

    /// The streamer ticks a name as private while a rename to it is still running and then fails:
    /// their tick stays.
    #[tokio::test]
    async fn a_failed_rename_keeps_what_the_streamer_hid_meanwhile() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        w.engine.set_studio_host(studio.clone());
        let _ = w.patch_scenes_or_priv(&w.engine, vec!["SecretDesk".into()], vec![]).await;
        let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        studio.st.lock().unwrap().rename_gate = Some(gate.clone());
        let engine = w.engine.clone();
        let rename = tokio::spawn(async move {
            engine.studio_act(StudioAct::Rename { name: "SecretDesk".into(), new_name: "Main".into() }).await
        });
        gate.0.notified().await;
        w.engine.producer_set_private(vec!["SecretDesk".into(), "Main".into()], vec![]).await.unwrap();
        gate.1.notify_one();
        assert!(rename.await.unwrap().is_err());
        let show = w.engine.producer_show().await.unwrap();
        assert!(show.scenes.iter().all(|s| s.name != "Main"), "{:?}", show.scenes);
        assert!(show.scenes.iter().any(|s| s.name == "Game"));
    }

    /// The seat is removed while the friend's picture is still connecting: it never starts.
    #[tokio::test]
    async fn a_seat_removed_while_the_picture_connects_ends_it() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        let watch = Arc::new(FakeWatch::new());
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());
        let hold = Arc::new(tokio::sync::Notify::new());
        *watch.hold.lock().unwrap() = Some(hold.clone());
        let engine = w.engine.clone();
        let start = tokio::spawn(async move { engine.producer_watch_start(Some("dv_friend"), "offer").await });
        watch.starting.notified().await;
        w.engine.producer_delete_seat().await.unwrap();
        hold.notify_one();
        let err = start.await.unwrap().unwrap_err();
        assert!(matches!(err, ferrocast_engine::EngineError::Refused { status: 401, .. }), "{err:?}");
        assert!(!watch.watching());
    }

    /// A friend dragging a fader while the Studio is being read is never taken for the streamer.
    #[tokio::test]
    async fn dragging_a_fader_never_locks_the_friend_out() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        w.engine.set_studio_host(studio.clone());
        let show = w.engine.producer_show().await.unwrap();
        let mic = show.sounds.iter().find(|s| s.name == "Mic").unwrap().id.clone();
        studio.st.lock().unwrap().slow_sound = true;
        for step in 1..=7 {
            let volume = 1.0 - f64::from(step) * 0.1;
            let ticks = async {
                for _ in 0..12 {
                    w.engine.producer_tick().await;
                    tokio::task::yield_now().await;
                }
            };
            let (moved, ()) = tokio::join!(w.engine.producer_set_sound(&mic, Some(volume), None), ticks);
            moved.unwrap_or_else(|e| panic!("step {step}: {e:?}"));
        }
        // The streamer's own move still counts.
        studio.set_sound_db("Mic", -20.0);
        assert!(w.engine.producer_set_sound(&mic, Some(0.9), None).await.is_err());
    }

    /// The app keeps the relay's feature list in a struct of its own: one missing there hides a
    /// finished Pro panel in the app.
    #[tokio::test]
    async fn the_app_knows_every_pro_feature_of_the_relay() {
        let w = world().await;
        let (s, app) = w.desk(Method::GET, "/pro", None).await;
        assert_eq!(s, 200, "{app}");
        let install = w.secrets.get("relay-install").unwrap().expect("registered with the relay");
        let res = w.http.get(format!("{}/v1/pro/status", w.relay)).bearer_auth(install).send().await.unwrap();
        let relay: Value = res.json().await.unwrap();
        assert!(relay["features"].is_object(), "{relay}");
        assert_eq!(app["features"], relay["features"]);
    }

    #[tokio::test]
    async fn the_streamer_hears_who_joined_and_a_restart_neither_locks_the_seat_nor_keeps_it() {
        let w = world().await;
        w.make_pro().await;
        let studio = Arc::new(FakeStudio::new());
        w.engine.set_studio_host(studio.clone());
        let pair = async |link: &Value| -> String {
            let code = link["url"].as_str().unwrap().split("#pair=").nth(1).unwrap();
            let res = w.http.post(format!("{}/r/v1/pair", w.relay)).json(&json!({ "code": code })).send().await;
            res.unwrap().json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string()
        };

        // The first call of whoever joined tells the streamer's dashboard, without it asking.
        let (s, link) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 201, "{link}");
        assert!(link["url"].as_str().unwrap().contains("/app/producer.html#pair="), "{link}");
        let tok = pair(&link).await;
        w.pc_online(&tok, true).await;
        let mut live = w.engine.subscribe_live();
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 200);
        let told = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let v: Value = serde_json::from_str(&live.recv().await.unwrap().text).unwrap();
                if v["type"] == "producer_seat" {
                    return v;
                }
            }
        })
        .await
        .expect("the dashboard is told");
        assert_eq!(told["data"]["person"]["name"], "Sam", "{told}");
        assert!(told["data"]["link"].is_null(), "a used link is gone: {told}");

        // Started again while Sam is in: the seat is known again, and still ends with the stream.
        w.engine.producer_forget_for_tests();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        studio.set_streaming(true);
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 200);
        for _ in 0..50 {
            if w.engine.producer_person_for_tests().as_deref() == Some("Sam") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(w.engine.producer_person_for_tests().as_deref(), Some("Sam"));
        // Somebody in is never put out without asking.
        let (s, v) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Alex" }))).await;
        assert_eq!((s, v["error"]["code"].as_str()), (409, Some("seat_taken")));
        w.engine.producer_tick().await;
        studio.set_streaming(false);
        w.engine.producer_tick().await;
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 401);

        // Started again with an unused link: its address is lost, so a new one takes its place.
        let (s, old) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 201, "{old}");
        let (s, _) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 409, "a link the streamer can still see is only replaced when asked");
        w.engine.producer_forget_for_tests();
        let (s, new) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 201, "{new}");
        assert_ne!(old["url"], new["url"]);
    }

    #[tokio::test]
    async fn producer_rate_limits_exempt_oops_brb_mute_and_pc_logs_name_never_chat_text() {
        let (h, _dir) = handler().await;
        let engine = h.engine_for_tests().clone();
        let studio = Arc::new(FakeStudio::new());
        engine.set_studio_host(studio.clone());
        studio.set_streaming(true);
        engine.patch_scenes_config(&json!({ "brb_scene": "BRB" }).as_object().unwrap().clone()).await.unwrap();
        engine
            .submit(Event {
                id: "ev_chat_log_test".into(),
                seq: 0,
                platform: Platform::Twitch,
                channel: None,
                source_id: Some("msg_log".into()),
                occurred_at: Millis(ferrocast_engine::now().0),
                received_at: Millis(ferrocast_engine::now().0),
                origin: ferrocast_core::event::Origin::Live,
                kind: EventKind::ChatMessage {
                    actor: Actor::named(Platform::Twitch, "Viewer"),
                    content: Content::plain("NEVER_LOG_THIS_CHAT_TEXT_42"),
                    reply_to: None,
                    is_action: false,
                },
                raw: None,
                item_title: None,
            })
            .await
            .unwrap();

        let cap = Arc::new(CaptureLines::default());
        let _guard = tracing::subscriber::set_default(CaptureSub { out: cap.clone() });

        let (_, show) = ask(&h, "producer", "GET", "/api/v1/producer/show", "").await;
        let mic_id = show["sounds"][0]["id"].as_str().unwrap().to_string();
        let game_id = show["scenes"].as_array().unwrap().iter().find(|s| s["name"] == "Game").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 8 fader/scene changes in 1s pass; 9th is refused with 429.
        for i in 0..8 {
            if i % 2 == 0 {
                assert_eq!(
                    ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":0.5}"#)
                        .await
                        .0,
                    204
                );
            } else {
                assert_eq!(
                    ask(&h, "producer", "POST", "/api/v1/producer/scene", &json!({ "id": game_id }).to_string())
                        .await
                        .0,
                    204
                );
            }
        }
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":0.6}"#).await.0,
            429
        );
        assert_eq!(
            ask(&h, "producer", "POST", "/api/v1/producer/scene", &json!({ "id": game_id }).to_string()).await.0,
            429
        );

        // Oops, BRB, and mute-only are NEVER refused for rate on PC (even 20 times in a row).
        for i in 0..20 {
            assert_eq!(ask(&h, "producer", "POST", "/api/v1/producer/oops", "").await.0, 200);
            assert_eq!(
                ask(&h, "producer", "POST", "/api/v1/producer/brb", &json!({ "on": i % 2 == 0 }).to_string()).await.0,
                200
            );
            assert_eq!(
                ask(
                    &h,
                    "producer",
                    "PUT",
                    &format!("/api/v1/producer/sounds/{mic_id}"),
                    &json!({ "muted": i % 2 == 0 }).to_string()
                )
                .await
                .0,
                204
            );
        }
        assert_eq!(ask(&h, "producer", "GET", "/api/v1/producer/chat", "").await.0, 200);

        let logs: Vec<String> =
            cap.lines.lock().unwrap().iter().filter(|l| l.contains("producer request")).cloned().collect();
        assert!(!logs.is_empty(), "expected producer tracing::info! entries");
        assert!(logs.iter().all(|l| l.contains("producer=") && !l.contains("NEVER_LOG_THIS_CHAT_TEXT_42")), "{logs:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn streamer_conflict_p7_refuses_for_three_seconds_and_allows_other_faders() {
        let (h, _dir) = handler().await;
        let engine = h.engine_for_tests().clone();
        let studio = Arc::new(FakeStudio::new());
        engine.set_studio_host(studio.clone());

        // Establish initial baseline for Mic, Music, and scenes.
        let (_, show) = ask(&h, "producer", "GET", "/api/v1/producer/show", "").await;
        let mic_id = show["sounds"].as_array().unwrap().iter().find(|s| s["name"] == "Mic").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let music_id = show["sounds"].as_array().unwrap().iter().find(|s| s["name"] == "Music").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let game_id = show["scenes"].as_array().unwrap().iter().find(|s| s["name"] == "Game").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Streamer moves Mic fader at t=0; producer moving Mic at the same moment gets 409 streamer_busy,
        // while moving Music (different fader) succeeds.
        studio.set_sound_db("Mic", linear_to_db(0.3));
        let (s, v) =
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":0.8}"#).await;
        assert_eq!((s, v["error"]["code"].as_str()), (409, Some("streamer_busy")));
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{music_id}"), r#"{"volume":0.7}"#).await.0,
            204
        );

        // Streamer switches scene at t=0; producer switching scene at same moment gets 409 streamer_busy.
        studio.set_scene("Game");
        let (s, v) = ask(&h, "producer", "POST", "/api/v1/producer/scene", &json!({ "id": game_id }).to_string()).await;
        assert_eq!((s, v["error"]["code"].as_str()), (409, Some("streamer_busy")));

        // Advancing virtual clock past 3s (zero sleeps!) unblocks both the same fader and scene choice.
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(
            ask(&h, "producer", "PUT", &format!("/api/v1/producer/sounds/{mic_id}"), r#"{"volume":0.8}"#).await.0,
            204
        );
        assert_eq!(
            ask(&h, "producer", "POST", "/api/v1/producer/scene", &json!({ "id": game_id }).to_string()).await.0,
            204
        );
    }

    #[tokio::test]
    async fn seat_lifecycle_without_pro_pro_ending_live_and_stream_end_and_eight_hours() {
        let w = world().await;
        let studio = Arc::new(FakeStudio::new());
        let watch = Arc::new(FakeWatch::new());
        w.engine.set_studio_host(studio.clone());
        set_watch_like_the_app(&w.engine, watch.clone());

        // Without Pro: 402 pro_required.
        let (s, v) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!((s, v["error"]["code"].as_str()), (402, Some("pro_required")));

        // Give Pro, start live stream, create seat, join & start watching.
        w.make_pro().await;
        studio.set_streaming(true);
        w.engine.producer_tick().await;
        let (s, link) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam" }))).await;
        assert_eq!(s, 201, "{link}");
        let code = link["url"].as_str().unwrap().split("#pair=").nth(1).unwrap().to_string();
        let res = w.http.post(format!("{}/r/v1/pair", w.relay)).json(&json!({ "code": code })).send().await.unwrap();
        let tok = res.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
        w.pc_online(&tok, true).await;
        assert_eq!(w.phone(Method::POST, "/r/api/v1/producer/watch", &tok, Some(json!({ "offer": "o" }))).await.0, 200);
        assert!(watch.watching());

        // Pro ends while LIVE: seat & Watch stay active until the stream ends (P11).
        w.relay_db
            .sync_pro_sub(
                None,
                "sub_r",
                &Synced {
                    status: "halted".into(),
                    current_end: Some(ferrocast_relay::now_ms() - 10_000),
                    cancel_at_end: None,
                },
            )
            .unwrap();
        let (_, _) = w.desk(Method::POST, "/pro/refresh", Some(json!({}))).await;
        assert!(!w.engine.is_pro().await);
        w.engine.producer_tick().await;
        let (_, seat_live) = w.desk(Method::GET, "/producer/seat", None).await;
        assert!(seat_live["person"].is_object(), "seat stays while live even after Pro ends: {seat_live}");
        assert!(watch.watching());
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 200);

        // Stream ends -> PC removes seat automatically and calls Watch::stop().
        studio.set_streaming(false);
        w.engine.producer_tick().await;
        stopped(&watch, "stream ending must stop Watch").await;
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok, None).await.0, 401);

        // Re-enable Pro offline, create seat, join, watch, then Pro ends while NOT live -> stops Watch & removes seat.
        w.relay_db
            .sync_pro_sub(
                None,
                "sub_r",
                &Synced {
                    status: "active".into(),
                    current_end: Some(ferrocast_relay::now_ms() + 86_400_000),
                    cancel_at_end: None,
                },
            )
            .unwrap();
        let _ = w.desk(Method::POST, "/pro/refresh", Some(json!({}))).await;
        let (s, link2) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "Sam2" }))).await;
        assert_eq!(s, 201);
        let code2 = link2["url"].as_str().unwrap().split("#pair=").nth(1).unwrap().to_string();
        let tok2 = w
            .http
            .post(format!("{}/r/v1/pair", w.relay))
            .json(&json!({ "code": code2 }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        w.pc_online(&tok2, true).await;
        assert_eq!(
            w.phone(Method::POST, "/r/api/v1/producer/watch", &tok2, Some(json!({ "offer": "o2" }))).await.0,
            200
        );
        assert!(watch.watching());

        // Real Engine -> Tunnel -> Relay -> Producer WS delivers only hello/producer/producer_chat/producer_levels
        // and drops owner/mod events such as tips.
        let (_, prod_tkt) = w.phone(Method::POST, "/r/v1/ticket", &tok2, Some(json!({ "for": "live" }))).await;
        let prod_ws_url = format!(
            "{}/r/api/v1/live?ticket={}",
            w.relay.replacen("http", "ws", 1),
            prod_tkt["ticket"].as_str().unwrap()
        );
        let (mut prod_ws, _) = tokio_tungstenite::connect_async(prod_ws_url).await.unwrap();
        let f1: Value = serde_json::from_str(&prod_ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        let f2: Value = serde_json::from_str(&prod_ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        assert_eq!(f1["type"], "hello");
        assert_eq!(f2["type"], "producer");
        w.engine
            .submit(Event {
                id: "ev_live_chat_1".into(),
                seq: 0,
                platform: Platform::Twitch,
                channel: None,
                source_id: Some("msg_live_1".into()),
                occurred_at: Millis(ferrocast_engine::now().0),
                received_at: Millis(ferrocast_engine::now().0),
                origin: ferrocast_core::event::Origin::Live,
                kind: EventKind::ChatMessage {
                    actor: Actor::named(Platform::Twitch, "LiveChatter"),
                    content: Content::plain("hi producer!"),
                    reply_to: None,
                    is_action: false,
                },
                raw: None,
                item_title: None,
            })
            .await
            .unwrap();
        let saw_chat = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(Ok(Message::Text(txt))) = prod_ws.next().await {
                    let val: Value = serde_json::from_str(&txt).unwrap();
                    if val["type"] == "producer_chat" {
                        return val;
                    }
                    assert!(
                        matches!(
                            val["type"].as_str(),
                            Some("hello" | "producer" | "producer_levels" | "producer_chat")
                        ),
                        "unexpected frame for producer: {val}"
                    );
                }
            }
        })
        .await
        .expect("producer_chat arrives over real tunnel");
        assert_eq!(
            saw_chat["data"],
            json!({ "platform": "twitch", "name": "LiveChatter", "colour": null, "text": "hi producer!" })
        );

        w.relay_db
            .sync_pro_sub(
                None,
                "sub_r",
                &Synced {
                    status: "halted".into(),
                    current_end: Some(ferrocast_relay::now_ms() - 10_000),
                    cancel_at_end: None,
                },
            )
            .unwrap();
        let _ = w.desk(Method::POST, "/pro/refresh", Some(json!({}))).await;
        w.engine.producer_tick().await;
        stopped(&watch, "Pro ending outside stream must stop Watch").await;
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok2, None).await.0, 401);

        // Fresh seat on stream -> ending stream removes it and calls Watch::stop().
        w.relay_db
            .sync_pro_sub(
                None,
                "sub_r",
                &Synced {
                    status: "active".into(),
                    current_end: Some(ferrocast_relay::now_ms() + 30 * 86_400_000),
                    cancel_at_end: None,
                },
            )
            .unwrap();
        let _ = w.desk(Method::POST, "/pro/refresh", Some(json!({}))).await;
        studio.set_streaming(true);
        w.engine.producer_tick().await;
        let (s, link3) = w.desk(Method::POST, "/producer/seat", Some(json!({ "name": "LiveEnd" }))).await;
        assert_eq!(s, 201);
        let code3 = link3["url"].as_str().unwrap().split("#pair=").nth(1).unwrap().to_string();
        let tok3 = w
            .http
            .post(format!("{}/r/v1/pair", w.relay))
            .json(&json!({ "code": code3 }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();
        w.pc_online(&tok3, true).await;
        assert_eq!(
            w.phone(Method::POST, "/r/api/v1/producer/watch", &tok3, Some(json!({ "offer": "o3" }))).await.0,
            200
        );
        assert!(watch.watching());
        studio.set_streaming(false);
        w.engine.producer_tick().await;
        stopped(&watch, "stream ending must stop Watch").await;
        assert_eq!(w.phone(Method::GET, "/r/api/v1/producer/show", &tok3, None).await.0, 401);
    }
}
