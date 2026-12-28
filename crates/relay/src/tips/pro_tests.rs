//! Pro tip page branding and goal, through the relay's real `router()`: every status the
//! routes answer, the public pages with and without Pro, goal counting from the webhooks
//! the relay already verifies, and the hourly sweep.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message as TMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::{Provider, TipConfig, sign_hex};
use crate::billing::store::Synced;
use crate::{AppState, Config, Db, now_ms, router};

const RZP: &str = "rzp-webhook-secret";
const KOFI: &str = "kofi-token-123";
const STRIPE: &str = "whsec_test_secret";
const DAY: i64 = 86_400_000;

struct World {
    base: String,
    st: AppState,
    http: reqwest::Client,
    blob_dir: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

async fn world(blobs: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let cfg = Config {
        public_url: base.clone(),
        tip_url: Some("https://tip.example".into()),
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let blob_dir = dir.path().join("blobs");
    let store: Option<Arc<dyn crate::blob::BlobStore>> =
        blobs.then(|| Arc::new(crate::blob::FsBlobStore::new(&blob_dir).unwrap()) as Arc<dyn crate::blob::BlobStore>);
    let st = AppState::new(cfg, db).with_blobs(store);
    let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    World { base, st, http: reqwest::Client::new(), blob_dir, _dir: dir }
}

fn provider(url: &str, secret: &str) -> Option<Provider> {
    Some(Provider { page_url: url.into(), secret: secret.into(), ..Provider::default() })
}

impl World {
    async fn install(&self) -> (String, String) {
        let v: Value = self.http.post(format!("{}/v1/installs", self.base)).send().await.unwrap().json().await.unwrap();
        let id = v["install_id"].as_str().unwrap().to_string();
        (format!("{id}.{}", v["install_secret"].as_str().unwrap()), id)
    }

    /// An install with an active subscription, straight in the database.
    async fn pro(&self, sub: &str) -> (String, String) {
        let (auth, id) = self.install().await;
        self.st.db.add_pro_sub(sub, "monthly", "h", "active", &id).unwrap();
        self.set_sub(sub, "active", now_ms() + 30 * DAY);
        (auth, id)
    }

    fn set_sub(&self, sub: &str, status: &str, end: i64) {
        let s = Synced { status: status.into(), current_end: Some(end), cancel_at_end: Some(false) };
        self.st.db.sync_pro_sub(None, sub, &s).unwrap();
    }

    async fn tip_page(&self, auth: &str, handle: &str) -> Value {
        let c = TipConfig {
            handle: handle.into(),
            display_name: "Nova <b>Plays</b>".into(),
            message: "Thanks!".into(),
            razorpay: provider("https://razorpay.me/@novaplays", RZP),
            kofi: provider("https://ko-fi.com/novaplays", KOFI),
            stripe: provider("https://buy.stripe.com/test_abc", STRIPE),
        };
        let res =
            self.http.put(format!("{}/v1/tips/config", self.base)).bearer_auth(auth).json(&c).send().await.unwrap();
        assert_eq!(res.status(), 200);
        res.json().await.unwrap()
    }

    async fn call(&self, method: reqwest::Method, path: &str, auth: Option<&str>, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.request(method, format!("{}{path}", self.base));
        if let Some(a) = auth {
            r = r.bearer_auth(a);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    async fn upload(&self, auth: &str, kind: &str, ct: &str, bytes: Vec<u8>) -> (u16, Value) {
        let res = self
            .http
            .put(format!("{}/v1/pro/tips/brand/{kind}", self.base))
            .bearer_auth(auth)
            .header("content-type", ct)
            .body(bytes)
            .send()
            .await
            .unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    async fn html(&self, path: &str, host: Option<&str>) -> (u16, String, reqwest::header::HeaderMap) {
        let mut r = self.http.get(format!("{}{path}", self.base));
        if let Some(h) = host {
            r = r.header("host", h);
        }
        let res = r.send().await.unwrap();
        let (s, h) = (res.status().as_u16(), res.headers().clone());
        (s, res.text().await.unwrap(), h)
    }

    async fn rzp(&self, install: &str, body: Value) -> u16 {
        let b = body.to_string();
        self.http
            .post(format!("{}/v1/tips/razorpay/{install}", self.base))
            .header("X-Razorpay-Signature", sign_hex(RZP, b.as_bytes()))
            .body(b)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn stripe(&self, install: &str, body: Value) -> u16 {
        let b = body.to_string();
        let t = now_ms() / 1000;
        let sig = sign_hex(STRIPE, format!("{t}.{b}").as_bytes());
        self.http
            .post(format!("{}/v1/tips/stripe/{install}", self.base))
            .header("Stripe-Signature", format!("t={t},v1={sig}"))
            .body(b)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn kofi(&self, install: &str, id: &str, amount: &str, currency: &str) -> u16 {
        let data = json!({ "verification_token": KOFI, "type": "Donation", "amount": amount, "currency": currency,
                           "kofi_transaction_id": id, "from_name": "K", "message": "" })
        .to_string();
        self.http
            .post(format!("{}/v1/tips/kofi/{install}", self.base))
            .form(&[("data", data.as_str())])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn raised(&self, auth: &str) -> (i64, i64) {
        let (s, v) = self.call(reqwest::Method::GET, "/v1/pro/tips/goal", Some(auth), None).await;
        assert_eq!(s, 200, "{v}");
        (v["raised"].as_i64().unwrap(), v["tips"].as_i64().unwrap())
    }
}

fn rzp_captured(id: &str, amount: i64, currency: &str) -> Value {
    json!({ "event": "payment.captured", "created_at": now_ms() / 1000, "payload": { "payment": { "entity": {
        "id": id, "amount": amount, "currency": currency, "notes": { "name": "Asha" } } } } })
}

fn rzp_refunded(id: &str) -> Value {
    json!({ "event": "refund.processed", "created_at": now_ms() / 1000, "payload": {
        "refund": { "entity": { "payment_id": id } },
        "payment": { "entity": { "id": id, "status": "refunded", "currency": "INR" } } } })
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 90, 255]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// A valid PNG header claiming a size it doesn't have (CRC fixed, so only the size is wrong).
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    let mut p = png(1, 1);
    p[16..20].copy_from_slice(&w.to_be_bytes());
    p[20..24].copy_from_slice(&h.to_be_bytes());
    let crc = crc32(&p[12..29]);
    p[29..33].copy_from_slice(&crc.to_be_bytes());
    p
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for b in data {
        c ^= u32::from(*b);
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

#[tokio::test]
async fn every_pro_tip_route_is_behind_the_gate() {
    let w = world(true).await;
    let (free, _) = w.install().await;
    use reqwest::Method as M;
    let routes = [
        (M::GET, "/v1/pro/tips/brand"),
        (M::PUT, "/v1/pro/tips/brand"),
        (M::DELETE, "/v1/pro/tips/brand"),
        (M::PUT, "/v1/pro/tips/brand/avatar"),
        (M::DELETE, "/v1/pro/tips/brand/banner"),
        (M::GET, "/v1/pro/tips/goal"),
        (M::PUT, "/v1/pro/tips/goal"),
        (M::DELETE, "/v1/pro/tips/goal"),
        (M::GET, "/v1/pro/tips/menu"),
        (M::PUT, "/v1/pro/tips/menu"),
        (M::GET, "/v1/pro/tips/creator"),
        (M::PUT, "/v1/pro/tips/creator"),
        (M::DELETE, "/v1/pro/tips/creator"),
    ];
    for (m, path) in routes {
        let body = (m == M::PUT && !path.contains("avatar")).then(|| json!({}));
        let (s, v) = w.call(m.clone(), path, None, body.clone()).await;
        assert_eq!((s, v["error"]["code"].as_str()), (401, Some("unauthorized")), "{m} {path}");
        let (s, v) = w.call(m.clone(), path, Some("nobody.nothing"), body.clone()).await;
        assert_eq!(s, 401, "{m} {path}: {v}");
        let (s, v) = w.call(m.clone(), path, Some(&free), body).await;
        assert_eq!((s, v["error"]["code"].as_str()), (402, Some("pro_required")), "{m} {path}");
        assert!(v["error"]["hint"].as_str().unwrap().contains("Settings › Pro"));
    }
}

#[tokio::test]
async fn status_says_branding_is_here_only_with_a_file_store() {
    let w = world(true).await;
    let (auth, _) = w.pro("sub_status").await;
    let (_, v) = w.call(reqwest::Method::GET, "/v1/pro/status", Some(&auth), None).await;
    assert_eq!(v["features"]["tip_brand"], true);
    assert_eq!(v["quotas"]["tip_images"]["limit"], 30);
    assert_eq!(v["quotas"]["tip_images"]["period"], "day");
    let none = world(false).await;
    let (auth, _) = none.pro("sub_status2").await;
    let (_, v) = none.call(reqwest::Method::GET, "/v1/pro/status", Some(&auth), None).await;
    assert_eq!(v["features"]["tip_brand"], false, "no store, no avatars: the panel stays hidden");
}

#[tokio::test]
async fn colours_save_fix_their_contrast_and_say_what_changed() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_colours").await;
    w.tip_page(&auth, "nova").await;
    use reqwest::Method as M;
    // Validation and body errors.
    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/brand",
            Some(&auth),
            Some(json!({ "accent": "red", "background": "#000", "text": "#fff" })),
        )
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid")));
    assert!(v["error"]["message"].as_str().unwrap().contains("accent"), "{v}");
    let (s, _) = w.call(M::PUT, "/v1/pro/tips/brand", Some(&auth), Some(json!({ "accent": "#fff" }))).await;
    assert_eq!(s, 400, "missing fields");
    let res = w.http.put(format!("{}/v1/pro/tips/brand", w.base)).bearer_auth(&auth).body("x").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "not JSON");
    let big = "x".repeat(300 * 1024);
    let res = w
        .http
        .put(format!("{}/v1/pro/tips/brand", w.base))
        .bearer_auth(&auth)
        .header("content-type", "application/json")
        .body(format!("{{\"accent\":\"{big}\"}}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Grey on grey: the text is lifted to 4.5:1 and the answer says so.
    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/brand",
            Some(&auth),
            Some(json!({ "accent": "#2B2B2B", "background": "#202020", "text": "#555555" })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["background"], "#202020", "the background stays as picked");
    assert_ne!(v["text"], "#555555");
    let changes = v["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{v}");
    assert_eq!(changes[0]["field"], "text");
    assert!(changes[0]["contrast_after"].as_f64().unwrap() >= 4.5);
    assert!(changes[1]["message"].as_str().unwrap().contains("accent"));
    assert_eq!(v["applied"], true);

    // Readable colours are kept exactly.
    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/brand",
            Some(&auth),
            Some(json!({ "accent": "#FFA424", "background": "#0a0b0d", "text": "#eef0f4" })),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!((v["accent"].as_str(), v["changes"].as_array().unwrap().len()), (Some("#ffa424"), 0));
    let (_, got) = w.call(M::GET, "/v1/pro/tips/brand", Some(&auth), None).await;
    assert_eq!(got["text"], "#eef0f4");

    // The public page uses them, with the same strict CSP.
    let (s, html, h) = w.html("/t/nova", None).await;
    assert_eq!(s, 200);
    assert!(html.contains("--accent:#ffa424") && html.contains("--bg:#0a0b0d"), "{html}");
    assert!(!html.contains("<script"), "script-free");
    let csp = h["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'") && csp.contains("img-src 'self' data:") && !csp.contains("script-src"));
    assert!(html.contains("Nova &lt;b&gt;Plays&lt;/b&gt;"), "still escaped");

    // Pro lapses: the page is the default look again (the colours are kept).
    w.set_sub("sub_colours", "halted", now_ms() + 30 * DAY);
    let (_, html, _) = w.html("/t/nova", None).await;
    assert!(html.contains("--accent:#3461f5") && !html.contains("#ffa424"), "default look without Pro");
    assert!(w.st.db.tip_brand(&id).unwrap().unwrap().colours.is_some(), "data kept");
    w.set_sub("sub_colours", "active", now_ms() + 30 * DAY);

    // DELETE: back to the default colours.
    let (s, _) = w.call(M::DELETE, "/v1/pro/tips/brand", Some(&auth), None).await;
    assert_eq!(s, 204);
    let (_, got) = w.call(M::GET, "/v1/pro/tips/brand", Some(&auth), None).await;
    assert_eq!(got["accent"], Value::Null);
}

#[tokio::test]
async fn avatars_and_banners_are_checked_reencoded_and_served_for_good() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_images").await;
    w.tip_page(&auth, "nova").await;
    // Unknown image, wrong declared type, wrong real type, too big, broken.
    assert_eq!(w.upload(&auth, "logo", "image/png", png(4, 4)).await.0, 404);
    let (s, v) = w.upload(&auth, "avatar", "image/gif", b"GIF89a".to_vec()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (415, Some("unsupported_type")));
    assert!(v["error"]["message"].as_str().unwrap().contains("PNG, JPEG or WebP"), "{v}");
    let (s, _) = w.upload(&auth, "avatar", "image/png", b"GIF89a\x01\x00\x01\x00\x00\x00".to_vec()).await;
    assert_eq!(s, 415, "a GIF sent as PNG");
    let (s, v) = w.upload(&auth, "avatar", "image/png", vec![0u8; 10_000_001]).await;
    assert_eq!((s, v["error"]["code"].as_str()), (413, Some("too_large")));
    assert_eq!(v["error"]["message"], "Avatars can be up to 10 MB.");
    let (s, v) = w.upload(&auth, "banner", "image/jpeg", vec![0u8; 10_000_001]).await;
    assert_eq!((s, v["error"]["message"].as_str()), (413, Some("Banners can be up to 10 MB.")));
    let used = || w.st.db.quota_used("sub_images", "tip_images", crate::quota::Period::Day).unwrap();
    let before = used();
    let mut broken = png(64, 64);
    broken.truncate(70);
    let (s, v) = w.upload(&auth, "avatar", "image/png", broken).await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("image_unreadable")));
    let (s, v) = w.upload(&auth, "avatar", "image/png", png_claiming(20_000, 20_000)).await;
    assert_eq!((s, v["error"]["code"].as_str()), (413, Some("too_large")), "too many pixels: {v}");
    assert_eq!(used(), before, "a refused image gives its upload back");
    let (s, _) = w.upload(&auth, "avatar", "image/png", Vec::new()).await;
    assert_eq!(s, 422, "an empty body");

    // A good one: stored as WebP by its hash, served immutable on both hosts.
    let (s, v) = w.upload(&auth, "avatar", "image/png; charset=binary", png(800, 800)).await;
    assert_eq!(s, 200, "{v}");
    let url = v["avatar_url"].as_str().unwrap().to_string();
    assert!(url.starts_with(&format!("{}/t/a/", w.base)) && url.ends_with(".webp"), "{url}");
    let res = w.http.get(&url).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-type"], "image/webp");
    assert_eq!(res.headers()["cache-control"], "public, max-age=31536000, immutable");
    let back = image::load_from_memory(&res.bytes().await.unwrap()).unwrap();
    assert_eq!((back.width(), back.height()), (512, 512));
    let path = url.trim_start_matches(&w.base).to_string();
    let on_tip = w.http.get(format!("{}{path}", w.base)).header("host", "tip.example").send().await.unwrap();
    assert_eq!(on_tip.status(), 200, "the tip host serves it too");
    assert_eq!(w.html("/t/a/nothex.webp", None).await.0, 404);
    assert_eq!(w.html(&format!("/t/a/{}.webp", "0".repeat(64)), None).await.0, 404);

    let (s, v) = w.upload(&auth, "banner", "image/png", png(3000, 1000)).await;
    assert_eq!(s, 200);
    assert!(v["banner_url"].is_string() && v["avatar_url"] == url.as_str());

    // The page shows both while Pro.
    let (_, html, _) = w.html("/nova", Some("tip.example")).await;
    assert!(html.contains(&path) && html.contains("class=banner"), "{html}");

    // Replacing the avatar removes the old file (nothing else uses it).
    let old_file = w.blob_dir.join(path.trim_start_matches('/'));
    assert!(old_file.exists());
    let (s, _) = w.upload(&auth, "avatar", "image/png", png(300, 300)).await;
    assert_eq!(s, 200);
    assert!(!old_file.exists(), "the replaced image is gone");
    // Removing it.
    let (s, _) = w.call(reqwest::Method::DELETE, "/v1/pro/tips/brand/avatar", Some(&auth), None).await;
    assert_eq!(s, 204);
    let b = w.st.db.tip_brand(&id).unwrap().unwrap();
    assert!(b.avatar.is_none() && b.banner.is_some());
    assert_eq!(w.call(reqwest::Method::DELETE, "/v1/pro/tips/brand/logo", Some(&auth), None).await.0, 404);

    // The daily quota: 429 with when it starts again.
    let sub = "sub_images";
    let used = w.st.db.quota_used(sub, "tip_images", crate::quota::Period::Day).unwrap();
    w.st.db.try_take(sub, "tip_images", crate::quota::Period::Day, 30 - used, 30).unwrap();
    let res = w
        .http
        .put(format!("{}/v1/pro/tips/brand/banner", w.base))
        .bearer_auth(&auth)
        .header("content-type", "image/png")
        .body(png(10, 10))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 429);
    assert!(res.headers().contains_key("x-quota-reset") && res.headers().contains_key("retry-after"));
    let v: Value = res.json().await.unwrap();
    assert_eq!(v["error"]["code"], "tip_image_quota");
}

#[tokio::test]
async fn without_a_file_store_uploads_say_storage_is_unavailable() {
    let w = world(false).await;
    let (auth, _) = w.pro("sub_nostore").await;
    let (s, v) = w.upload(&auth, "avatar", "image/png", png(4, 4)).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("storage_unavailable")));
    assert_eq!(w.html(&format!("/t/a/{}.webp", "a".repeat(64)), None).await.0, 503);
}

#[tokio::test]
async fn the_goal_counts_verified_tips_in_its_currency_and_refunds_come_off() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_goal").await;
    use reqwest::Method as M;
    let goal = json!({ "title": "New mic", "target": 1_000_000, "currency": "inr" });
    let (s, v) = w.call(M::PUT, "/v1/pro/tips/goal", Some(&auth), Some(goal.clone())).await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("no_tip_page")));
    w.tip_page(&auth, "nova").await;
    for (bad, what) in [
        (json!({ "title": "", "target": 100, "currency": "INR" }), "title"),
        (json!({ "title": "x".repeat(61), "target": 100, "currency": "INR" }), "title"),
        (json!({ "title": "Mic", "target": 0, "currency": "INR" }), "target"),
        (json!({ "title": "Mic", "target": 100, "currency": "RUPEES" }), "currency"),
        (json!({ "title": "Mic", "target": 100, "currency": "INR", "ends_at": now_ms() - 1 }), "ends_at"),
        (json!({ "title": "Mic", "target": 100, "currency": "INR", "ends_at": now_ms() + 400 * DAY }), "ends_at"),
    ] {
        let (s, v) = w.call(M::PUT, "/v1/pro/tips/goal", Some(&auth), Some(bad)).await;
        assert_eq!(s, 400, "{what}: {v}");
        assert!(v["error"]["message"].as_str().unwrap().contains(what.trim_end_matches("_at")), "{what}: {v}");
    }
    let (s, v) = w.call(M::GET, "/v1/pro/tips/goal", Some(&auth), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
    let (s, v) = w.call(M::PUT, "/v1/pro/tips/goal", Some(&auth), Some(goal)).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["currency"].as_str(), v["raised"].as_i64()), (Some("INR"), Some(0)));
    assert_eq!(v["page_url"], "https://tip.example/nova/goal");
    assert_eq!(v["overlay_url"], "https://tip.example/nova/goal?overlay=1");

    // ₹500 counts; a replay doesn't count twice; USD isn't counted.
    assert_eq!(w.rzp(&id, rzp_captured("pay_a", 50_000, "INR")).await, 200);
    assert_eq!(w.rzp(&id, rzp_captured("pay_a", 50_000, "INR")).await, 200);
    assert_eq!(w.rzp(&id, rzp_captured("pay_usd", 1_000, "USD")).await, 200);
    assert_eq!(w.raised(&auth).await, (50_000, 1));
    // Ko-fi's decimal amounts, in INR too.
    assert_eq!(w.kofi(&id, "kofi-goal-1", "250.50", "INR").await, 200);
    assert_eq!(w.raised(&auth).await, (75_050, 2));
    // Stripe in INR.
    let paid = json!({ "type": "checkout.session.completed", "livemode": true, "data": { "object": {
        "payment_status": "paid", "payment_intent": "pi_goal", "amount_total": 20_000, "currency": "inr" } } });
    assert_eq!(w.stripe(&id, paid).await, 200);
    assert_eq!(w.raised(&auth).await, (95_050, 3));
    // A full refund and a dispute come off (R-32).
    assert_eq!(w.rzp(&id, rzp_refunded("pay_a")).await, 200);
    assert_eq!(w.raised(&auth).await, (45_050, 2));
    let dispute = json!({ "type": "charge.dispute.created", "livemode": true, "data": { "object": {
        "payment_intent": "pi_goal", "status": "needs_response" } } });
    assert_eq!(w.stripe(&id, dispute).await, 200);
    assert_eq!(w.raised(&auth).await, (25_050, 1));
    // A refund that arrives before its payment: the payment is never counted.
    assert_eq!(w.rzp(&id, rzp_refunded("pay_early")).await, 200);
    assert_eq!(w.rzp(&id, rzp_captured("pay_early", 70_000, "INR")).await, 200);
    assert_eq!(w.raised(&auth).await, (25_050, 1));

    // The public page, on both hosts, script-free.
    let (s, html, h) = w.html("/t/nova/goal", None).await;
    assert_eq!(s, 200);
    assert!(html.contains("New mic") && html.contains("₹250.50") && html.contains("₹10,000"), "{html}");
    assert!(html.contains("aria-valuenow=2") && html.contains("width:2%"), "2% of the target");
    assert!(html.contains("Tips in other currencies aren't counted"));
    assert!(!html.contains("<script") && h["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
    let (s, tip_host, _) = w.html("/nova/goal", Some("tip.example")).await;
    assert_eq!(s, 200);
    assert!(tip_host.contains("href=\"../nova\""), "the tip button links back to the page");
    assert_eq!(w.html("/nova/goal", None).await.0, 404, "only on the tip host");
    // OBS variant: transparent, reloads itself, nothing but the goal.
    let (_, ov, _) = w.html("/t/nova/goal?overlay=1", None).await;
    assert!(ov.contains("background:transparent") && ov.contains("http-equiv=refresh content=30"), "{ov}");
    assert!(!ov.contains("class=fine") && !ov.contains("btn primary"));
    // The tip page shows the goal too, as a card (not a link away from the tip buttons).
    let (_, tip, _) = w.html("/t/nova", None).await;
    assert!(tip.contains("<div class=\"card goal rise d3\">") && tip.contains("New mic"), "{tip}");
    assert!(!tip.contains("href=\"nova/goal\""));
    // Recent tips: every currency, refunded and disputed ones gone, the early-refunded never in.
    assert!(tip.contains("<h2>Recent tips</h2>") && tip.contains("<b>Asha</b>"), "{tip}");
    assert!(tip.contains("₹250.50") && tip.contains("$10"), "{tip}");
    assert!(!tip.contains("₹500<") && !tip.contains("₹200<") && !tip.contains("₹700"), "{tip}");

    // Editing in the same currency keeps the total; another currency starts over.
    let (_, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/goal",
            Some(&auth),
            Some(json!({ "title": "Better mic", "target": 2_000_000, "currency": "INR" })),
        )
        .await;
    assert_eq!((v["raised"].as_i64(), v["title"].as_str()), (Some(25_050), Some("Better mic")));
    let (_, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/goal",
            Some(&auth),
            Some(json!({ "title": "Mic", "target": 50_000, "currency": "USD" })),
        )
        .await;
    assert_eq!(v["raised"], 0);
    assert_eq!(w.rzp(&id, rzp_captured("pay_usd2", 1_000, "USD")).await, 200);
    assert_eq!(w.raised(&auth).await, (1_000, 1));

    // Not Pro: the goal page is gone and tips stop counting; Pro again, it's back.
    w.set_sub("sub_goal", "halted", now_ms() + 30 * DAY);
    assert_eq!(w.html("/t/nova/goal", None).await.0, 404);
    assert_eq!(w.rzp(&id, rzp_captured("pay_usd3", 1_000, "USD")).await, 200);
    let (_, tip, _) = w.html("/t/nova", None).await;
    assert!(!tip.contains("/goal") && !tip.contains("card goal"), "no goal on the free page");
    assert!(!tip.contains("Recent tips"), "no recent tips on the free page");
    w.set_sub("sub_goal", "active", now_ms() + 30 * DAY);
    assert_eq!(w.raised(&auth).await, (1_000, 1), "the lapsed tip wasn't counted");

    // DELETE: gone.
    assert_eq!(w.call(M::DELETE, "/v1/pro/tips/goal", Some(&auth), None).await.0, 204);
    assert_eq!(w.call(M::GET, "/v1/pro/tips/goal", Some(&auth), None).await.0, 404);
    assert_eq!(w.html("/t/nova/goal", None).await.0, 404);
    let n: i64 = w.st.db.c().query_row("SELECT COUNT(*) FROM tip_goal_payments", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0, "its rows went with it");
}

#[tokio::test]
async fn the_sweep_drops_ended_goals_after_60_days_and_lapsed_branding_after_30() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_sweep").await;
    w.tip_page(&auth, "nova").await;
    let (s, v) = w.upload(&auth, "avatar", "image/png", png(40, 40)).await;
    assert_eq!(s, 200, "{v}");
    let file = w.blob_dir.join(v["avatar_url"].as_str().unwrap().trim_start_matches(&format!("{}/", w.base)));
    assert!(file.exists());
    let ends = now_ms() + DAY;
    let (s, _) = w
        .call(
            reqwest::Method::PUT,
            "/v1/pro/tips/goal",
            Some(&auth),
            Some(json!({ "title": "Mic", "target": 100, "currency": "INR", "ends_at": ends })),
        )
        .await;
    assert_eq!(s, 200);
    // Still Pro: nothing goes.
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_goal(&id).unwrap().is_some() && w.st.db.tip_brand(&id).unwrap().is_some());
    // The goal ended 61 days ago.
    w.st.db.c().execute("UPDATE tip_goals SET ends_at = ?1", [now_ms() - 61 * DAY]).unwrap();
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_goal(&id).unwrap().is_none(), "ended over 60 days ago");
    // Lapsed: marked first, kept 30 days, then deleted with its image.
    w.set_sub("sub_sweep", "halted", now_ms() + 30 * DAY);
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_brand(&id).unwrap().is_some(), "kept for 30 days");
    let marked: Option<i64> = w.st.db.c().query_row("SELECT lapsed_at FROM tip_brand", [], |r| r.get(0)).unwrap();
    assert!(marked.is_some());
    w.st.db.c().execute("UPDATE tip_brand SET lapsed_at = ?1", [now_ms() - 31 * DAY]).unwrap();
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_brand(&id).unwrap().is_none(), "gone after 30 days");
    assert!(!file.exists(), "its image too");
}

#[tokio::test]
async fn pro_again_before_30_days_clears_the_lapse_mark() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_back").await;
    w.tip_page(&auth, "nova").await;
    let body = json!({ "accent": "#ffa424", "background": "#0a0b0d", "text": "#eef0f4" });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/brand", Some(&auth), Some(body)).await.0, 200);
    w.set_sub("sub_back", "halted", now_ms() + 30 * DAY);
    super::sweep(&w.st).await;
    w.st.db.c().execute("UPDATE tip_brand SET lapsed_at = ?1", [now_ms() - 20 * DAY]).unwrap();
    w.set_sub("sub_back", "active", now_ms() + 30 * DAY);
    super::sweep(&w.st).await;
    let marked: Option<i64> = w.st.db.c().query_row("SELECT lapsed_at FROM tip_brand", [], |r| r.get(0)).unwrap();
    assert_eq!(marked, None, "Pro again: the clock is reset");
    assert!(w.st.db.tip_brand(&id).unwrap().is_some());
}

// ── Paid Menu ────────────────────────────────────────────────────────────────────────

impl World {
    async fn link_items(&self, auth: &str, n: usize) -> Vec<Value> {
        let mut req = format!("{}/v1/link", self.base.replace("http", "ws")).into_client_request().unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {auth}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let mut out = Vec::new();
        while out.len() < n {
            let TMessage::Text(t) =
                tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap().unwrap().unwrap()
            else {
                continue;
            };
            out.push(serde_json::from_str::<Value>(&t).unwrap()["payload"].clone());
        }
        let more = tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                match ws.next().await {
                    Some(Ok(TMessage::Text(t))) => return t.to_string(),
                    Some(Ok(_)) => {}
                    end => return format!("the link closed: {end:?}"),
                }
            }
        })
        .await;
        assert!(more.is_err(), "unexpected extra queue item: {more:?}");
        out
    }

    async fn menu_tip_page(&self, auth: &str, handle: &str, razorpay_url: Option<&str>, stripe_url: Option<&str>) {
        let c = TipConfig {
            handle: handle.into(),
            display_name: "Nova <b>Plays</b>".into(),
            message: "Thanks!".into(),
            razorpay: razorpay_url.and_then(|u| provider(u, RZP)),
            kofi: provider("https://ko-fi.com/novaplays", KOFI),
            stripe: stripe_url.and_then(|u| provider(u, STRIPE)),
        };
        let res =
            self.http.put(format!("{}/v1/tips/config", self.base)).bearer_auth(auth).json(&c).send().await.unwrap();
        assert_eq!(res.status(), 200);
    }
}

fn stripe_paid(intent: &str, amount: i64, currency: &str, code: Option<&str>, msg: &str) -> Value {
    let mut obj = json!({
        "payment_status": "paid",
        "payment_intent": intent,
        "amount_total": amount,
        "currency": currency,
        "custom_fields": [
            { "key": "yourname", "text": { "value": "Bjork" } },
            { "key": "message", "text": { "value": msg } },
        ],
    });
    if let Some(c) = code {
        obj.as_object_mut().unwrap().insert("client_reference_id".into(), json!(c));
    }
    json!({ "type": "checkout.session.completed", "livemode": true, "data": { "object": obj } })
}

fn rzp_menu_captured(id: &str, amount: i64, currency: &str, item: Option<&str>, msg: &str) -> Value {
    let mut notes = json!({ "name": "Asha\u{202E}", "message": msg });
    if let Some(c) = item {
        notes.as_object_mut().unwrap().insert("item".into(), json!(c));
    }
    json!({
        "event": "payment.captured",
        "created_at": now_ms() / 1000,
        "payload": { "payment": { "entity": {
            "id": id, "amount": amount, "currency": currency, "invoice_id": null, "notes": notes
        } } }
    })
}

#[tokio::test]
async fn paid_menu_editing_validation_and_code_non_reuse() {
    let w = world(true).await;
    let (auth, _) = w.pro("sub_menu_edit").await;
    use reqwest::Method as M;

    // Empty at first.
    let (s, v) = w.call(M::GET, "/v1/pro/tips/menu", Some(&auth), None).await;
    assert_eq!(s, 200);
    assert_eq!(v["items"], json!([]));
    assert_eq!(v["updated_at"], Value::Null);

    // Non-JSON / oversized body.
    let res = w.http.put(format!("{}/v1/pro/tips/menu", w.base)).bearer_auth(&auth).body("x").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let big = "x".repeat(300 * 1024);
    let res = w
        .http
        .put(format!("{}/v1/pro/tips/menu", w.base))
        .bearer_auth(&auth)
        .header("content-type", "application/json")
        .body(format!(
            "{{\"items\":[{{\"kind\":\"ask\",\"title\":\"{big}\",\"amount\":100,\"currency\":\"INR\",\"on\":true}}]}}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Over 20 items, bad fields, text/float/negative/huge amounts, unknown/duplicate codes.
    let over: Vec<Value> = (0..21)
        .map(|i| json!({ "kind": "sound", "title": format!("S{i}"), "amount": 100, "currency": "INR", "on": true }))
        .collect();
    assert_eq!(w.call(M::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": over }))).await.0, 400);

    for bad in [
        json!({ "kind": "tip", "title": "X", "amount": 100, "currency": "INR", "on": true }),
        json!({ "kind": "ask", "title": "\u{202E}\u{200B} ", "amount": 100, "currency": "INR", "on": true }),
        json!({ "kind": "ask", "title": "x".repeat(61), "amount": 100, "currency": "INR", "on": true }),
        json!({ "kind": "ask", "title": "X", "amount": 100, "currency": "INR", "ask": "a".repeat(81), "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": 100, "currency": "INR", "ask": "why", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": 0, "currency": "INR", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": -50, "currency": "INR", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": "100", "currency": "INR", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": 100.5, "currency": "INR", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": 1_000_000_000_001_i64, "currency": "INR", "on": true }),
        json!({ "kind": "sound", "title": "X", "amount": 100, "currency": "RUPEES", "on": true }),
        json!({ "code": "M99", "kind": "sound", "title": "X", "amount": 100, "currency": "INR", "on": true }),
    ] {
        let (s, v) = w.call(M::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": [bad] }))).await;
        assert_eq!(s, 400, "{v}");
    }

    // Save 2 items: M1, M2, cleaning invisible characters.
    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "kind": "ask", "title": "  Play\u{202E} duo ", "amount": 20_000, "currency": "inr", "ask": " Your\u{200B} ID ", "on": true },
                { "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"][0]["code"], "M1");
    assert_eq!(v["items"][0]["title"], "Play duo");
    assert_eq!(v["items"][0]["currency"], "INR");
    assert_eq!(v["items"][0]["ask"], "Your ID");
    assert_eq!(v["items"][1]["code"], "M2");
    assert_eq!(v["items"][1]["ask"], Value::Null);

    // Duplicate code in same PUT is refused.
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "code": "M1", "kind": "ask", "title": "A", "amount": 100, "currency": "INR", "on": true },
                { "code": "M1", "kind": "ask", "title": "B", "amount": 100, "currency": "INR", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 400);

    // Reorder M2 before M1 and add a third (gets M3); delete M2, add another (gets M4).
    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "code": "M2", "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY", "on": true },
                { "code": "M1", "kind": "ask", "title": "Play duo", "amount": 20_000, "currency": "INR", "ask": "", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"][0]["code"], "M2");
    assert_eq!(v["items"][1]["code"], "M1");

    let (s, v) = w
        .call(
            M::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "code": "M1", "kind": "ask", "title": "Play duo", "amount": 20_000, "currency": "INR", "ask": "ID", "on": true },
                { "kind": "sound", "title": "Bell", "amount": 1_500, "currency": "KWD", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["items"][1]["code"], "M3", "deleted M2 is never reused");
    // Resurrecting deleted M2 is refused.
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "code": "M2", "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn paid_menu_tip_page_cards_sheets_links_and_hostile_escaping() {
    let w = world(true).await;
    let (auth, _) = w.pro("sub_menu_page").await;
    w.menu_tip_page(
        &auth,
        "nova",
        Some("https://pages.razorpay.com/pl_nova/view?utm=stream"),
        Some("https://buy.stripe.com/test_abc?locale=en"),
    )
    .await;
    let goal = json!({ "title": "New mic", "target": 100_000, "currency": "INR" });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/goal", Some(&auth), Some(goal)).await.0, 200);

    let (s, _) = w
        .call(
            reqwest::Method::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "kind": "ask", "title": "<script>alert(1)</script> & \"duo\"", "amount": 20_000, "currency": "INR", "ask": "Your <b>Discord</b> & ID", "on": true },
                { "kind": "sound", "title": "Airhorn", "amount": 500, "currency": "JPY", "on": true },
                { "kind": "sound", "title": "Chime", "amount": 1_500, "currency": "KWD", "on": true },
                { "kind": "sound", "title": "PausedItem", "amount": 10_000, "currency": "INR", "on": false },
            ] })),
        )
        .await;
    assert_eq!(s, 200);

    // Light palette (default look) first, then dark branded palette.
    let (s, light_html, _) = w.html("/t/nova", None).await;
    assert_eq!(s, 200);
    assert!(light_html.contains("<meta name=color-scheme content=\"only light\">"));
    assert!(light_html.contains("<h2 id=menu-h>Menu</h2>") && light_html.contains("Request"));

    let dark = json!({ "accent": "#ffa424", "background": "#0a0b0d", "text": "#eef0f4" });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/brand", Some(&auth), Some(dark)).await.0, 200);

    let (s, html, hdrs) = w.html("/t/nova", None).await;
    assert_eq!(s, 200);
    assert_eq!(
        hdrs["content-security-policy"],
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    assert!(!html.contains("<script"), "zero scripts: {html}");
    assert!(html.contains("<meta name=color-scheme content=\"only dark\">"));

    // Menu card sits under the goal card.
    let goal_pos = html.find("class=\"card goal").unwrap();
    let menu_pos = html.find("class=\"card menu").unwrap();
    assert!(menu_pos > goal_pos, "menu must appear under the goal");

    // Cards and sheets, hostile HTML escaped, off item hidden, words and lines checked.
    assert!(html.contains("<h2 id=menu-h>Menu</h2>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; &quot;duo&quot;"));
    assert!(html.contains("Your &lt;b&gt;Discord&lt;/b&gt; &amp; ID"));
    assert!(html.contains("₹200") && html.contains("¥500") && html.contains("KWD 1.500"));
    assert!(!html.contains("PausedItem"), "on:false item is hidden");
    assert!(
        html.contains("popovertarget=\"sheet-M1\"") && html.contains("id=\"sheet-M1\" class=sheet popover role=dialog")
    );
    assert!(html.contains("<p class=sheet-note>The streamer may say no.</p>"), "a sound's message shows on stream");
    assert!(html.contains("Your message is private. The streamer may say no."), "an ask's doesn't");
    assert!(html.contains("Request"));

    // Links carry existing query params + menu parameters; Ko-fi has no button in menu sheets.
    // Only where the page charges in the item's currency: ¥500 on a rupee page would ask for ₹500.
    let (_, menu) = w.call(reqwest::Method::GET, "/v1/pro/tips/menu", Some(&auth), None).await;
    assert_eq!(menu["pages"], json!({ "razorpay": "INR", "stripe": null }), "Stripe's isn't known until it is set");
    let rzp = |code: &str, amount: &str| {
        format!("https://pages.razorpay.com/pl_nova/view?utm=stream&amp;item={code}&amp;amount={amount}\"")
    };
    let st = |code: &str, amount: &str| {
        format!(
            "https://buy.stripe.com/test_abc?locale=en&amp;client_reference_id={code}&amp;prefilled_amount={amount}\""
        )
    };
    let all =
        [rzp("M1", "200"), st("M1", "20000"), rzp("M2", "500"), st("M2", "500"), rzp("M3", "1.500"), st("M3", "1500")];
    for (pages, shown) in [
        (None, vec![0]),
        (Some(json!({ "razorpay": "inr", "stripe": "INR" })), vec![0, 1]),
        (Some(json!({ "razorpay": "JPY", "stripe": "KWD" })), vec![2, 5]),
        (Some(json!({ "razorpay": "KWD", "stripe": "JPY" })), vec![3, 4]),
        (Some(json!({ "razorpay": null, "stripe": null })), vec![]),
    ] {
        if let Some(p) = &pages {
            let body = json!({ "items": menu["items"], "pages": p });
            assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(body)).await.0, 200);
        }
        let (_, html, _) = w.html("/t/nova", None).await;
        let found: Vec<usize> = (0..all.len()).filter(|n| html.contains(&all[*n])).collect();
        assert_eq!(found, shown, "{pages:?}");
    }
    // Saving items alone keeps them; a bad one is refused.
    let (_, v) =
        w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": menu["items"] }))).await;
    assert_eq!(v["pages"], json!({ "razorpay": null, "stripe": null }));
    let bad = json!({ "items": menu["items"], "pages": { "stripe": "rupees" } });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(bad)).await.0, 400);
    let step = json!({ "items": [{ "kind": "sound", "title": "C", "amount": 1_505, "currency": "KWD", "on": true }] });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(step)).await.0, 400);
    let menu_slice = &html[menu_pos..html.find("<aside class=\"support").unwrap()];
    assert!(!menu_slice.contains("ko-fi.com"), "Ko-fi has no menu button");

    // Copy bans: no Buy, Order, Shop, em dash, or AI in visible page text.
    let body_html = html.split("<body>").nth(1).unwrap().replace("https://buy.stripe.com", "https://stripe.example");
    assert!(!body_html.contains('\u{2014}'), "no em dash: {body_html}");
    let lower = body_html.to_ascii_lowercase();
    for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        assert!(!matches!(word, "buy" | "order" | "shop" | "ai"), "banned word {word} in {body_html}");
    }

    // razorpay.me / rzp.io and Ko-fi only: no menu buttons -> "Not available".
    for rzp in ["https://razorpay.me/@nova", "https://rzp.io/l/nova"] {
        w.menu_tip_page(&auth, "nova", Some(rzp), None).await;
        let (_, html, _) = w.html("/t/nova", None).await;
        let m_pos = html.find("class=\"card menu").unwrap();
        let s_pos = html.find("<aside class=\"support").unwrap();
        let m_html = &html[m_pos..s_pos];
        assert!(m_html.contains("Not available"), "{rzp}: {m_html}");
        assert!(!m_html.contains(rzp) && !m_html.contains("ko-fi.com"), "{rzp}: {m_html}");
    }
}

#[tokio::test]
async fn paid_menu_matching_currencies_price_changes_retries_and_privacy() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_menu_match").await;
    w.menu_tip_page(
        &auth,
        "nova",
        Some("https://pages.razorpay.com/pl_nova/view"),
        Some("https://buy.stripe.com/test_abc"),
    )
    .await;

    let (_, v) = w
        .call(
            reqwest::Method::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "kind": "ask", "title": "<b>Pick</b> game", "amount": 20_000, "currency": "INR", "ask": "Game ID", "on": true },
                { "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY", "on": true },
                { "kind": "sound", "title": "Chime", "amount": 1_500, "currency": "KWD", "on": true },
                { "kind": "sound", "title": "UGX Drum", "amount": 5_000, "currency": "UGX", "on": true },
            ] })),
        )
        .await;
    assert_eq!(v["items"].as_array().unwrap().len(), 4);

    // 1. Signed notices with & without code; below, at, above price; other currency; hostile/bad amounts; Ko-fi; Payment Link.
    assert_eq!(w.stripe(&id, stripe_paid("pi_plain", 20_000, "inr", None, "just a tip")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_below", 19_999, "inr", Some("M1"), "too low")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_cur", 20_000, "usd", Some("M1"), "wrong cur")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_bad_code", 20_000, "inr", Some("M99"), "unknown")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_at", 20_000, "inr", Some("M1"), "Steam: secret_id_1")).await, 200);
    assert_eq!(
        w.rzp(&id, rzp_menu_captured("pay_above", 25_000, "INR", Some("M1"), "Discord: secret_id_2")).await,
        200
    );
    assert_eq!(w.rzp(&id, rzp_menu_captured("pay_jpy", 500, "JPY", Some("M2"), "loud!")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_kwd", 1_500, "kwd", Some("M3"), "kwd sound")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_ugx", 500_000, "ugx", Some("M4"), "ugx hundredths")).await, 200);

    // Hostile/non-integer amounts and Ko-fi/payment_link never match a menu item and never crash.
    let bad_amt = json!({ "type": "checkout.session.completed", "livemode": true, "data": { "object": {
        "payment_status": "paid", "payment_intent": "pi_str_amt", "amount_total": "20000", "currency": "inr",
        "client_reference_id": "M1", "custom_fields": [{ "key": "message", "text": { "value": "text amt" } }] } } });
    assert_eq!(w.stripe(&id, bad_amt).await, 200);
    let float_amt = json!({ "type": "checkout.session.completed", "livemode": true, "data": { "object": {
        "payment_status": "paid", "payment_intent": "pi_flt_amt", "amount_total": 200.5, "currency": "inr",
        "client_reference_id": "M1" } } });
    assert_eq!(w.stripe(&id, float_amt).await, 200);
    let neg_amt = stripe_paid("pi_neg", -20_000, "inr", Some("M1"), "neg");
    assert_eq!(w.stripe(&id, neg_amt).await, 200);
    let kofi_data = json!({ "verification_token": KOFI, "type": "Donation", "amount": "500.00", "currency": "INR",
        "kofi_transaction_id": "kofi_m1", "from_name": "K", "message": "M1" })
    .to_string();
    assert_eq!(
        w.http
            .post(format!("{}/v1/tips/kofi/{id}", w.base))
            .form(&[("data", kofi_data.as_str())])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // Forged signature rejected.
    let body = stripe_paid("pi_forged", 20_000, "inr", Some("M1"), "forged").to_string();
    let res = w
        .http
        .post(format!("{}/v1/tips/stripe/{id}", w.base))
        .header("Stripe-Signature", "t=1,v1=00")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    // Same notice twice -> only 1 delivered.
    assert_eq!(w.stripe(&id, stripe_paid("pi_at", 20_000, "inr", Some("M1"), "Steam: secret_id_1")).await, 200);

    let items = w.link_items(&auth, 13).await;
    let by_id = |pid: &str| items.iter().find(|i| i["payment_id"] == pid).unwrap().clone();
    for plain in ["pi_plain", "pi_below", "pi_cur", "pi_bad_code", "pi_str_amt", "pi_flt_amt", "pi_neg", "kofi_m1"] {
        let p = by_id(plain);
        assert!(p.get("menu").is_none(), "{plain} must stay plain: {p}");
        // Paid with the Ask's (or an unknown) code: not a request, but its words stay private.
        let coded = !["pi_plain", "kofi_m1"].contains(&plain);
        assert_eq!(p["private"].as_bool().unwrap_or(false), coded, "{plain}: {p}");
    }
    let ask_st = by_id("pi_at");
    assert_eq!(
        ask_st["menu"],
        json!({ "code": "M1", "kind": "ask", "title": "<b>Pick</b> game", "amount": 20_000, "currency": "INR" })
    );
    assert_eq!(ask_st["private"], true);
    assert_eq!(ask_st["message"], "Steam: secret_id_1");

    let ask_rzp = by_id("pay_above");
    assert_eq!(ask_rzp["name"], "Asha");
    assert_eq!(ask_rzp["menu"]["code"], "M1");
    assert_eq!(ask_rzp["private"], true);

    let snd_jpy = by_id("pay_jpy");
    assert_eq!(
        snd_jpy["menu"],
        json!({ "code": "M2", "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY" })
    );
    assert!(snd_jpy.get("private").is_none());

    assert_eq!(by_id("pi_kwd")["menu"]["code"], "M3");
    assert_eq!(by_id("pi_ugx")["menu"]["code"], "M4");

    // Recent tips: Ask's private message is NEVER stored or rendered; Sound's message IS shown!
    let recent = w.st.db.recent_tips(&id, now_ms()).unwrap();
    let (_, tip_html, _) = w.html("/t/nova", None).await;
    assert!(!tip_html.contains("secret_id_1") && !tip_html.contains("secret_id_2"), "Ask message never in Recent tips");
    let public = ["just a tip", "M1", "loud!", "kwd sound", "ugx hundredths", ""];
    assert!(recent.iter().all(|r| public.contains(&r.message.as_str())), "{recent:?}");
    assert!(tip_html.contains("loud!"), "sound message stays in Recent tips");

    // Cloud alert payload: Ask's message is NEVER in EventKind::Tip!
    let ev = crate::cloud::ingest::tip_event(&ask_st).unwrap();
    match ev.kind {
        ferrocast_core::event::EventKind::Tip { message, .. } => assert_eq!(message, None),
        other => panic!("expected Tip, got {other:?}"),
    }
    let ev_snd = crate::cloud::ingest::tip_event(&snd_jpy).unwrap();
    match ev_snd.kind {
        ferrocast_core::event::EventKind::Tip { message, .. } => assert_eq!(message.as_deref(), Some("loud!")),
        other => panic!("expected Tip, got {other:?}"),
    }

    // Failed queue -> unsee -> retry gets the exact same menu match; two concurrent notices both succeed.
    w.st.db
        .c()
        .execute("CREATE TRIGGER fail_queue_once BEFORE INSERT ON queue BEGIN SELECT RAISE(ABORT, 'busy'); END;", [])
        .unwrap();
    assert_eq!(w.stripe(&id, stripe_paid("pi_retry", 20_000, "inr", Some("M1"), "retry_secret")).await, 503);
    w.st.db.c().execute("DROP TRIGGER fail_queue_once", []).unwrap();
    let (r1, r2, r3) = tokio::join!(
        w.stripe(&id, stripe_paid("pi_retry", 20_000, "inr", Some("M1"), "retry_secret")),
        w.stripe(&id, stripe_paid("pi_conc_1", 20_000, "inr", Some("M1"), "c1")),
        w.stripe(&id, stripe_paid("pi_conc_2", 20_000, "inr", Some("M1"), "c2")),
    );
    assert_eq!((r1, r2, r3), (200, 200, 200));
    let retried = w.link_items(&auth, 16).await;
    assert_eq!(retried.iter().find(|i| i["payment_id"] == "pi_retry").unwrap()["menu"]["code"], "M1");
    assert_eq!(retried.iter().find(|i| i["payment_id"] == "pi_conc_1").unwrap()["menu"]["code"], "M1");
    assert_eq!(retried.iter().find(|i| i["payment_id"] == "pi_conc_2").unwrap()["menu"]["code"], "M1");

    // A menu that can't be read right now: the provider is asked to send it again, and it matches.
    w.st.db.c().execute("ALTER TABLE tip_menu RENAME TO tip_menu_away", []).unwrap();
    assert_eq!(w.stripe(&id, stripe_paid("pi_busy", 20_000, "inr", Some("M1"), "busy")).await, 503);
    w.st.db.c().execute("ALTER TABLE tip_menu_away RENAME TO tip_menu", []).unwrap();
    assert_eq!(w.stripe(&id, stripe_paid("pi_busy", 20_000, "inr", Some("M1"), "busy")).await, 200);

    // Price change during checkout: old price valid for 15 minutes, rejected after 15 minutes.
    let (s, _) = w
        .call(
            reqwest::Method::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "code": "M1", "kind": "ask", "title": "<b>Pick</b> game", "amount": 50_000, "currency": "INR", "ask": "Game ID", "on": true },
                { "code": "M2", "kind": "sound", "title": "Horn", "amount": 500, "currency": "JPY", "on": false },
            ] })),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_grace_ok", 20_000, "inr", Some("M1"), "in grace")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_grace_low", 19_999, "inr", Some("M1"), "below old")).await, 200);
    // Switched off M2 and deleted M3 -> plain tips.
    assert_eq!(w.rzp(&id, rzp_menu_captured("pay_off_m2", 500, "JPY", Some("M2"), "off")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_del_m3", 1_500, "kwd", Some("M3"), "deleted")).await, 200);
    // Expire grace window in DB -> old price no longer matches, new price does.
    let raw: String =
        w.st.db.c().query_row("SELECT items FROM tip_menu WHERE install_id = ?1", [&id], |r| r.get(0)).unwrap();
    let mut stored: Value = serde_json::from_str(&raw).unwrap();
    stored["items"][0]["prev_prices"][0]["until"] = json!(now_ms() - 1);
    w.st.db
        .c()
        .execute("UPDATE tip_menu SET items = ?2 WHERE install_id = ?1", rusqlite::params![&id, stored.to_string()])
        .unwrap();
    assert_eq!(w.stripe(&id, stripe_paid("pi_grace_exp", 20_000, "inr", Some("M1"), "expired")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_new_price", 50_000, "inr", Some("M1"), "new price")).await, 200);

    // Razorpay payment_link.paid can't carry a menu even if notes has item.
    let mut c_plink = TipConfig {
        handle: "nova".into(),
        display_name: "Nova <b>Plays</b>".into(),
        message: "Thanks!".into(),
        razorpay: provider("https://pages.razorpay.com/pl_nova/view", RZP),
        kofi: None,
        stripe: provider("https://buy.stripe.com/test_abc", STRIPE),
    };
    c_plink.razorpay.as_mut().unwrap().page_id = Some("plink_tips".into());
    assert_eq!(
        w.http
            .put(format!("{}/v1/tips/config", w.base))
            .bearer_auth(&auth)
            .json(&c_plink)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let plink_paid = json!({
        "event": "payment_link.paid",
        "created_at": now_ms() / 1000,
        "payload": {
            "payment_link": { "entity": { "id": "plink_tips" } },
            "payment": { "entity": { "id": "pay_plink_m1", "amount": 20_000, "currency": "INR", "notes": { "item": "M1", "name": "Asha", "message": "via link" } } }
        }
    });
    assert_eq!(w.rzp(&id, plink_paid).await, 200);

    // Cross-install isolation: another streamer's M1 or payment_id never affects this install.
    let (auth_other, id_other) = w.pro("sub_menu_other").await;
    w.menu_tip_page(&auth_other, "other", None, Some("https://buy.stripe.com/test_other")).await;
    assert_eq!(
        w.call(
            reqwest::Method::PUT,
            "/v1/pro/tips/menu",
            Some(&auth_other),
            Some(json!({ "items": [{ "kind": "sound", "title": "Other", "amount": 100, "currency": "INR", "on": true }] })),
        ).await.0,
        200
    );
    assert_eq!(w.stripe(&id_other, stripe_paid("pi_at", 100, "inr", Some("M1"), "other")).await, 200);
    let other_items = w.link_items(&auth_other, 1).await;
    assert_eq!(other_items[0]["menu"]["title"], "Other");

    let after = w.link_items(&auth, 24).await;
    let find_after = |pid: &str| after.iter().find(|i| i["payment_id"] == pid).unwrap().clone();
    assert_eq!(find_after("pi_busy")["menu"]["code"], "M1");
    assert_eq!(find_after("pi_grace_ok")["menu"]["amount"], 20_000);
    assert!(find_after("pi_grace_low").get("menu").is_none());
    assert!(find_after("pay_off_m2").get("menu").is_none() && find_after("pay_off_m2").get("private").is_none());
    assert!(find_after("pi_del_m3").get("menu").is_none());
    assert_eq!(find_after("pi_del_m3")["private"], true, "a removed item's kind is unknown, so its words stay private");
    assert_eq!(find_after("pi_grace_exp")["private"], true);
    assert!(find_after("pi_grace_exp").get("menu").is_none());
    assert_eq!(find_after("pi_new_price")["menu"]["amount"], 50_000);
    assert!(find_after("pay_plink_m1").get("menu").is_none());
    let (_, menu) = w.call(reqwest::Method::GET, "/v1/pro/tips/menu", Some(&auth), None).await;
    let body = json!({ "items": menu["items"], "pages": { "razorpay": "INR", "stripe": "INR" } });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(body)).await.0, 200);
    let (_, html, _) = w.html("/t/nova", None).await;
    assert!(!html.contains("item=M1") && html.contains("client_reference_id=M1"), "a link-only Razorpay has no menu");
}

#[tokio::test]
async fn paid_menu_refunds_disputes_pro_ending_and_cloud_mode() {
    let w = world(true).await;
    let (auth, id) = w.pro("sub_menu_ref").await;
    w.menu_tip_page(
        &auth,
        "nova",
        Some("https://pages.razorpay.com/pl_nova/view"),
        Some("https://buy.stripe.com/test_abc"),
    )
    .await;
    let goal = json!({ "title": "Goal", "target": 100_000, "currency": "INR" });
    assert_eq!(w.call(reqwest::Method::PUT, "/v1/pro/tips/goal", Some(&auth), Some(goal)).await.0, 200);
    let (s, _) = w
        .call(
            reqwest::Method::PUT,
            "/v1/pro/tips/menu",
            Some(&auth),
            Some(json!({ "items": [
                { "kind": "ask", "title": "Play duo", "amount": 20_000, "currency": "INR", "ask": "ID", "on": true },
            ] })),
        )
        .await;
    assert_eq!(s, 200);

    // One plain tip and two menu requests (Stripe + Razorpay).
    assert_eq!(w.stripe(&id, stripe_paid("pi_plain", 20_000, "inr", None, "plain")).await, 200);
    assert_eq!(w.stripe(&id, stripe_paid("pi_menu", 20_000, "inr", Some("M1"), "id1")).await, 200);
    assert_eq!(w.rzp(&id, rzp_menu_captured("pay_menu", 20_000, "INR", Some("M1"), "id2")).await, 200);
    assert_eq!(w.raised(&auth).await, (60_000, 3));

    // Partial refunds reach an install with a menu (its PC knows which were requests); goal stays.
    let st_partial = |pi: &str, amt: i64, evt: &str| {
        json!({
            "id": evt, "type": "charge.refunded", "livemode": true,
            "data": { "object": { "payment_intent": pi, "refunded": false, "amount_refunded": amt, "currency": "inr" } }
        })
    };
    assert_eq!(w.stripe(&id, st_partial("pi_plain", 5_000, "evt_plain")).await, 200);
    assert_eq!(w.stripe(&id, st_partial("pi_menu", 5_000, "evt_p1")).await, 200);
    assert_eq!(w.stripe(&id, st_partial("pi_menu", 5_000, "evt_p1")).await, 200, "replay deduped");
    assert_eq!(w.stripe(&id, st_partial("pi_menu", 10_000, "evt_p2")).await, 200, "second partial arrives");

    let rzp_partial = |pid: &str, rid: &str, amt: i64| {
        json!({
            "event": "refund.processed", "created_at": now_ms() / 1000,
            "payload": {
                "refund": { "entity": { "id": rid, "payment_id": pid, "amount": amt, "currency": "INR", "status": "processed" } },
                "payment": { "entity": { "id": pid, "status": "captured", "amount_refunded": amt, "currency": "INR" } }
            }
        })
    };
    assert_eq!(w.rzp(&id, rzp_partial("pay_menu", "rfnd_1", 5_000)).await, 200);
    assert_eq!(w.raised(&auth).await, (60_000, 3), "partial refunds keep goal & recent");

    // Pro ends: edits refused (402), page hides Menu, sweep doesn't delete tip_menu,
    // new M1 tip becomes plain, AND refunds/disputes for open menu requests STILL go through!
    w.set_sub("sub_menu_ref", "halted", now_ms() + 30 * DAY);
    assert_eq!(w.call(reqwest::Method::GET, "/v1/pro/tips/menu", Some(&auth), None).await.0, 402);
    assert_eq!(
        w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": [] }))).await.0,
        402
    );
    let (_, html, _) = w.html("/t/nova", None).await;
    assert!(!html.contains("Menu") && !html.contains("sheet-M1"), "menu hidden without Pro");
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_menu(&id).unwrap().is_some(), "a fresh lapse deletes nothing");

    assert_eq!(w.stripe(&id, stripe_paid("pi_lapsed", 20_000, "inr", Some("M1"), "while lapsed")).await, 200);
    // Full refund and dispute after Pro ended still reach the PC.
    let st_full = json!({ "type": "charge.refunded", "livemode": true, "data": { "object": { "payment_intent": "pi_menu", "refunded": true } } });
    assert_eq!(w.stripe(&id, st_full).await, 200);
    let rzp_disp = json!({ "event": "payment.dispute.created", "created_at": now_ms() / 1000,
        "payload": { "dispute": { "entity": { "payment_id": "pay_menu" } } } });
    assert_eq!(w.rzp(&id, rzp_disp).await, 200);

    let items = w.link_items(&auth, 10).await;
    let partials: Vec<_> =
        items.iter().filter(|i| i["status"] == "partially_refunded" && i["payment_id"] != "pi_plain").collect();
    assert_eq!(partials.len(), 3, "{items:?}");
    assert_eq!(partials[0]["total_refunded_minor"], 5_000);
    assert_eq!(partials[1]["total_refunded_minor"], 10_000);
    assert_eq!(partials[2]["amount_minor"], 5_000);
    assert_eq!(partials[2]["refund_id"], "rfnd_1");
    assert!(items.iter().any(|i| i["payment_id"] == "pi_menu" && i["status"] == "refunded"));
    assert!(items.iter().any(|i| i["payment_id"] == "pay_menu" && i["status"] == "disputed"));
    let lapsed = items.iter().find(|i| i["payment_id"] == "pi_lapsed").unwrap();
    assert!(lapsed.get("menu").is_none() && lapsed["private"] == true, "{lapsed}");

    // Pro returns: menu is back intact.
    w.set_sub("sub_menu_ref", "active", now_ms() + 30 * DAY);
    let (s, v) = w.call(reqwest::Method::GET, "/v1/pro/tips/menu", Some(&auth), None).await;
    assert_eq!(s, 200);
    assert_eq!(v["items"][0]["code"], "M1");

    // It is kept as long as branding and goals: 30 days without Pro, then it goes.
    super::sweep(&w.st).await;
    w.set_sub("sub_menu_ref", "halted", now_ms() + 30 * DAY);
    super::sweep(&w.st).await;
    let lapse = |at: i64| {
        w.st.db
            .c()
            .execute("UPDATE tip_menu SET lapsed_at = ?1 WHERE install_id = ?2", rusqlite::params![at, &id])
            .unwrap()
    };
    assert_eq!(lapse(now_ms() - super::LAPSED_KEEP_MS + DAY), 1);
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_menu(&id).unwrap().is_some());
    lapse(now_ms() - super::LAPSED_KEEP_MS - 1);
    super::sweep(&w.st).await;
    assert!(w.st.db.tip_menu(&id).unwrap().unwrap().items.is_empty());
    // An old link still pays: a plain tip with private words. A late partial refund still arrives.
    assert_eq!(w.stripe(&id, stripe_paid("pi_old_link", 20_000, "inr", Some("M1"), "old id")).await, 200);
    assert_eq!(w.stripe(&id, st_partial("pi_menu", 12_000, "evt_late")).await, 200);
    let late = w.link_items(&auth, 12).await;
    let old = late.iter().find(|i| i["payment_id"] == "pi_old_link").unwrap();
    assert!(old.get("menu").is_none() && old["private"] == true, "{old}");
    assert!(late.iter().any(|i| i["total_refunded_minor"] == 12_000));
    // Back on Pro: codes go on from where they were.
    w.set_sub("sub_menu_ref", "active", now_ms() + 30 * DAY);
    let item = json!({ "kind": "ask", "title": "New", "amount": 100, "currency": "INR", "ask": "ID", "on": true });
    let (_, v) = w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": [item] }))).await;
    assert_eq!(v["items"][0]["code"], "M2");
    // A new kind is a new item, so an Ask being paid for can't turn into a public Sound.
    let sound = json!({ "code": "M2", "kind": "sound", "title": "New", "amount": 100, "currency": "INR", "on": true });
    let (_, v) =
        w.call(reqwest::Method::PUT, "/v1/pro/tips/menu", Some(&auth), Some(json!({ "items": [sound] }))).await;
    assert_eq!(v["items"][0]["code"], "M3");

    // Cloud mode install: menu hidden on page and never matches webhooks.
    let (_, cloud_id) = w.pro("sub_cloud_menu").await;
    w.st.db
        .c()
        .execute(
            "INSERT INTO accounts(id, email, created_at, last_seen_at) VALUES ('acc_1', 'cloud@example.com', 1, 1)",
            [],
        )
        .unwrap();
    w.st.db
        .c()
        .execute(
            "INSERT INTO cloud_accounts(account_id, enabled_at, last_active_at, install_id) VALUES ('acc_1', 1, 1, ?1)",
            [&cloud_id],
        )
        .unwrap();
    let cfg = TipConfig {
        handle: "cloudnova".into(),
        display_name: "CloudNova".into(),
        message: String::new(),
        razorpay: provider("https://pages.razorpay.com/pl_cloud/view", RZP),
        kofi: None,
        stripe: provider("https://buy.stripe.com/test_cloud", STRIPE),
    };
    let j = serde_json::to_string(&cfg).unwrap();
    w.st.db.set_tip_config(&cloud_id, "cloudnova", &j, super::HANDLE_HOLD_MS, super::HANDLE_CHANGES_PER_DAY).unwrap();
    w.st.db.c().execute(
        "INSERT INTO tip_menu(install_id, items, updated_at) VALUES (?1, ?2, 1)",
        rusqlite::params![&cloud_id, json!({
            "last_code": 1,
            "items": [{ "code": "M1", "kind": "ask", "title": "Duo", "amount": 20_000, "currency": "INR", "ask": "ID", "on": true }]
        }).to_string()],
    ).unwrap();
    let (_, cloud_html, _) = w.html("/t/cloudnova", None).await;
    assert!(!cloud_html.contains("Menu") && !cloud_html.contains("sheet-M1"), "menu hidden in cloud mode");
    // Verify queue_tip skips menu in cloud mode (and leaves recent_tips with message intact).
    assert_eq!(w.stripe(&cloud_id, stripe_paid("pi_cloud_1", 20_000, "inr", Some("M1"), "cloud msg")).await, 200);
    let recent = w.st.db.recent_tips(&cloud_id, now_ms()).unwrap();
    assert_eq!(recent[0].message, "", "a plain tip in cloud mode, and its words stay private");
}

#[tokio::test]
async fn creator_page_validation_errors_roundtrip_and_delete_all_off() {
    let w = world(false).await;
    let (auth, _id) = w.pro("sub_cp_1").await;
    use reqwest::Method as M;

    // Initial GET: all off.
    let (s, v) = w.call(M::GET, "/v1/pro/tips/creator", Some(&auth), None).await;
    assert_eq!(s, 200);
    assert_eq!(
        v,
        json!({
            "live": false,
            "next": { "on": false, "at": null, "title": "" },
            "work": { "on": false, "text": "", "contact": null },
            "links": { "on": false, "items": [] }
        })
    );

    // Wrong Content-Type -> 415 unsupported_type; oversized body -> 413 too_large.
    let res = w
        .http
        .put(format!("{}/v1/pro/tips/creator", w.base))
        .bearer_auth(&auth)
        .header("content-type", "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 415);
    let err: Value = res.json().await.unwrap();
    assert_eq!(err["error"]["code"], "unsupported_type");

    let big = vec![b' '; crate::BODY_LIMIT + 16];
    let res = w
        .http
        .put(format!("{}/v1/pro/tips/creator", w.base))
        .bearer_auth(&auth)
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 413);
    let err: Value = res.json().await.unwrap();
    assert_eq!(err["error"]["code"], "too_large");

    // Bad validation cases -> 400 invalid with one plain sentence.
    for bad in [
        json!({ "next": { "on": true, "at": null, "title": "Live soon" } }),
        json!({ "next": { "on": true, "at": "2026-02-29T10:00:00Z", "title": "Leap?" } }),
        json!({ "next": { "on": false, "at": null, "title": "a".repeat(81) } }),
        json!({ "work": { "on": true, "text": "", "contact": null } }),
        json!({ "work": { "on": false, "text": "b".repeat(601), "contact": null } }),
        json!({ "work": { "on": true, "text": "Deals", "contact": "http://bad.example" } }),
        json!({ "links": { "on": true, "items": [{ "platform": "twitch", "url": "https://evil.com/twitch" }] } }),
        json!({ "links": { "on": true, "items": [{ "platform": "unknown", "url": "https://twitch.tv/a" }] } }),
        json!({
            "links": {
                "on": true,
                "items": (0..7).map(|i| json!({ "platform": "x", "url": format!("https://x.com/u{i}") })).collect::<Vec<_>>()
            }
        }),
    ] {
        let (s, ev) = w.call(M::PUT, "/v1/pro/tips/creator", Some(&auth), Some(bad.clone())).await;
        assert_eq!(s, 400, "{bad}: {ev}");
        assert_eq!(ev["error"]["code"], "invalid", "{ev}");
        let msg = ev["error"]["message"].as_str().unwrap();
        assert!(msg.ends_with('.'), "plain sentence expected: {msg}");
    }

    // Valid PUT persists and DELETE clears everything back to all off.
    let valid = json!({
        "live": true,
        "next": { "on": true, "at": "2096-12-30T20:00:00+05:30", "title": "Year-end stream" },
        "work": { "on": true, "text": "Sponsor friendly.", "contact": "deals@creator.example" },
        "links": { "on": true, "items": [{ "platform": "twitch", "url": "https://twitch.tv/nova" }] }
    });
    let (s, saved) = w.call(M::PUT, "/v1/pro/tips/creator", Some(&auth), Some(valid.clone())).await;
    assert_eq!(s, 200, "{saved}");
    assert_eq!(saved, valid);

    let (s, fetched) = w.call(M::GET, "/v1/pro/tips/creator", Some(&auth), None).await;
    assert_eq!(s, 200);
    assert_eq!(fetched, valid);

    let res = w.http.delete(format!("{}/v1/pro/tips/creator", w.base)).bearer_auth(&auth).send().await.unwrap();
    assert_eq!(res.status(), 204);

    let (s, after_del) = w.call(M::GET, "/v1/pro/tips/creator", Some(&auth), None).await;
    assert_eq!(s, 200);
    assert_eq!(
        after_del,
        json!({
            "live": false,
            "next": { "on": false, "at": null, "title": "" },
            "work": { "on": false, "text": "", "contact": null },
            "links": { "on": false, "items": [] }
        })
    );
}

async fn wait_live(st: &AppState, install: &str, want: bool) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while st.creator_live.is_live(install) != want {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the live state arrives");
}

#[tokio::test]
async fn creator_page_public_rendering_live_link_looks_security_and_byte_for_byte_baseline() {
    let w = world(true).await;
    let (free_auth, free_id) = w.install().await;
    let (pro_auth, pro_id) = w.pro("sub_cp_page").await;
    use reqwest::Method as M;

    // Free and Pro pages without Creator Page must stay byte-for-byte identical.
    w.tip_page(&free_auth, "alice").await;
    let (s, free_html, _) = w.html("/t/alice", None).await;
    assert_eq!(s, 200);
    // Grant Pro to the same install and verify the page hasn't changed by a single byte.
    w.st.db.add_pro_sub("sub_cp_free_same", "monthly", "h", "active", &free_id).unwrap();
    w.set_sub("sub_cp_free_same", "active", now_ms() + 30 * DAY);
    let (s, same_pro_html, _) = w.html("/t/alice", None).await;
    assert_eq!(s, 200);
    assert_eq!(same_pro_html, free_html, "upgrading to Pro with Creator Page off must stay byte-for-byte identical");

    w.tip_page(&pro_auth, "alice2").await;
    // Set Pro page display_name/message identically to free page by comparing Pro before vs after all-off/DELETE/lapse!
    let (_s, base_headers) = {
        let (s, _, h) = w.html("/t/alice2", None).await;
        assert_eq!(s, 200);
        (s, h)
    };
    let (_, baseline_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(
        base_headers.get("content-security-policy").unwrap().to_str().unwrap(),
        "default-src 'none'; style-src 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    assert!(!baseline_html.contains("Live now"));
    assert!(!baseline_html.contains("Next stream"));
    assert!(!baseline_html.contains("Work with me"));
    assert!(!baseline_html.contains(".live-bar"));

    // 1) All toggles off with hidden content stored -> byte-for-byte identical!
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/creator",
            Some(&pro_auth),
            Some(json!({
                "live": false,
                "next": { "on": false, "at": "2096-12-30T20:00:00+05:30", "title": "Hidden" },
                "work": { "on": false, "text": "Hidden", "contact": "secret@creator.example" },
                "links": { "on": false, "items": [{ "platform": "twitch", "url": "https://twitch.tv/hidden" }] }
            })),
        )
        .await;
    assert_eq!(s, 200);
    let (_, all_off_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(all_off_html, baseline_html, "all-off creator page must stay byte-for-byte identical");

    // 2) Live ON without active PC /v1/link -> byte-for-byte identical (never says Live now wrongly!).
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/creator",
            Some(&pro_auth),
            Some(json!({
                "live": true,
                "next": { "on": false, "at": null, "title": "" },
                "work": { "on": false, "text": "", "contact": null },
                "links": { "on": false, "items": [] }
            })),
        )
        .await;
    assert_eq!(s, 200);
    let (_, no_link_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(no_link_html, baseline_html, "live:true without PC /v1/link must stay byte-for-byte identical");

    // 3) Connect `/v1/link`, send live:true/false, verify disabled links stay hidden, then drop socket.
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/creator",
            Some(&pro_auth),
            Some(json!({
                "live": true,
                "next": { "on": false, "at": null, "title": "" },
                "work": { "on": false, "text": "", "contact": null },
                "links": { "on": false, "items": [{ "platform": "twitch", "url": "https://twitch.tv/hidden" }] }
            })),
        )
        .await;
    assert_eq!(s, 200);

    let mut req = format!("{}/v1/link", w.base.replace("http", "ws")).into_client_request().unwrap();
    req.headers_mut().insert("authorization", format!("Bearer {pro_auth}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    ws.send(TMessage::text(json!({ "type": "live", "live": true }).to_string())).await.unwrap();
    wait_live(&w.st, &pro_id, true).await;
    let (_, live_html, _) = w.html("/t/alice2", None).await;
    assert!(live_html.contains("Live now"), "{live_html}");
    assert!(!live_html.contains("https://twitch.tv/hidden"), "links.on is false so disabled links must stay hidden");

    // Toggle live off over the same link.
    ws.send(TMessage::text(json!({ "type": "live", "live": false }).to_string())).await.unwrap();
    wait_live(&w.st, &pro_id, false).await;
    let (_, paused_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(paused_html, baseline_html);

    // Enable live again, turn links ON, then close the link -> Live now vanishes immediately.
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/creator",
            Some(&pro_auth),
            Some(json!({
                "live": true,
                "next": { "on": true, "at": "2096-12-30T20:00:00+05:30", "title": "<script>alert(1)</script> & Chill" },
                "work": { "on": true, "text": "Reach <b>me</b> here", "contact": "https://agency.example/brief" },
                "links": {
                    "on": true,
                    "items": [
                        { "platform": "twitch", "url": "https://twitch.tv/alice2" },
                        { "platform": "youtube", "url": "https://youtube.com/@alice2" }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(s, 200);
    ws.send(TMessage::text(json!({ "type": "live", "live": true }).to_string())).await.unwrap();
    wait_live(&w.st, &pro_id, true).await;

    let (s, full_html, full_headers) = w.html("/t/alice2", None).await;
    assert_eq!(s, 200);
    assert_eq!(
        full_headers.get("content-security-policy").unwrap(),
        base_headers.get("content-security-policy").unwrap()
    );
    assert_eq!(full_headers.get("referrer-policy").unwrap(), "no-referrer");
    assert_eq!(full_headers.get("x-content-type-options").unwrap(), "nosniff");
    assert!(full_html.contains("Live now"), "live banner active");
    assert!(full_html.contains("30 Dec 2096, 14:30 UTC"), "shows UTC time: {full_html}");
    assert!(full_html.contains("30 Dec 2096, 20:00 UTC+05:30"), "shows streamer zone time: {full_html}");
    assert!(full_html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; Chill"), "escaped title: {full_html}");
    assert!(full_html.contains("Reach &lt;b&gt;me&lt;/b&gt; here"), "escaped work text: {full_html}");
    assert!(!full_html.contains("<script"), "C7: never emit script tags");
    assert!(
        full_html.contains("href=\"https://agency.example/brief\" target=\"_blank\" rel=\"noopener noreferrer\""),
        "C6 direct sponsor contact link"
    );
    assert!(
        full_html.contains("href=\"https://twitch.tv/alice2\" target=\"_blank\" rel=\"noopener noreferrer\""),
        "C6 direct social link"
    );
    assert!(!full_html.contains("viewers"), "C4a: no public viewer numbers");
    assert!(full_html.contains("@media (max-width:600px)"), "mobile 375px CSS included");

    // Tip host serves the same Creator Page.
    let (s, tip_host_html, _) = w.html("/alice2", Some("tip.example")).await;
    assert_eq!(s, 200);
    assert_eq!(tip_host_html, full_html);

    // Solo tip page (no About/goal/menu/recent) also stays byte-for-byte identical when Creator Page is off,
    // and keeps Live now + upgrades to 2-column stack when cards turn on.
    let (solo_auth, _) = w.pro("sub_cp_solo").await;
    let solo_cfg = TipConfig {
        handle: "solonova".into(),
        display_name: "SoloNova".into(),
        message: String::new(),
        razorpay: provider("https://razorpay.me/@solonova", RZP),
        kofi: None,
        stripe: None,
    };
    assert_eq!(
        w.http
            .put(format!("{}/v1/tips/config", w.base))
            .bearer_auth(&solo_auth)
            .json(&solo_cfg)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let (_, solo_base, _) = w.html("/t/solonova", None).await;
    assert!(solo_base.contains("cols solo"));
    let (s, _) = w
        .call(
            M::PUT,
            "/v1/pro/tips/creator",
            Some(&solo_auth),
            Some(json!({
                "live": false,
                "next": { "on": false, "at": null, "title": "" },
                "work": { "on": false, "text": "", "contact": null },
                "links": { "on": false, "items": [] }
            })),
        )
        .await;
    assert_eq!(s, 200);
    let (_, solo_off, _) = w.html("/t/solonova", None).await;
    assert_eq!(solo_off, solo_base, "solo page with Creator Page off must stay byte-for-byte identical");

    // Close the WS link -> Live now disappears while Next stream, Work with me & Links remain.
    ws.close(None).await.unwrap();
    while let Some(Ok(_)) = ws.next().await {}
    let (_, after_drop_html, _) = w.html("/t/alice2", None).await;
    assert!(!after_drop_html.contains("Live now"), "Live now goes away when link drops");
    assert!(after_drop_html.contains("Next stream"));
    assert!(after_drop_html.contains("Work with me"));
    assert!(after_drop_html.contains("Links"));

    // Verified custom domain renders the same Creator Page (and keeps byte-for-byte baseline when Pro ends).
    w.st.db
        .c()
        .execute(
            "INSERT INTO tip_domains(install_id, sub_id, hostname, cf_id, status, ssl_status, verification_json, created_at, updated_at, checked_at, claimed_at, live_at, proven_at, proof_misses, lapsed_at)
             VALUES (?1, 'sub_cp_page', 'tips.custom.example', 'cf_1', 'active', 'active', '{}', 1, 1, 1, 1, 1, 1, 0, NULL)",
            [&pro_id],
        )
        .unwrap();
    let (cs, custom_html, _) = w.html("/", Some("tips.custom.example")).await;
    assert_eq!(cs, 200);
    assert_eq!(custom_html, after_drop_html);

    // All four looks (default light, custom light, orange accent, custom dark) render cleanly without losing Creator Page content.
    let looks = [
        (None, "only light"),
        (Some(json!({ "accent": "#0055cc", "background": "#faf8f5", "text": "#14161b" })), "only light"),
        (Some(json!({ "accent": "#ff5a1f", "background": "#fffdfb", "text": "#151821" })), "only light"),
        (Some(json!({ "accent": "#ff5a1f", "background": "#0c0e12", "text": "#ecedf1" })), "only dark"),
    ];
    for (brand, scheme) in looks {
        match brand {
            None => {
                let res =
                    w.http.delete(format!("{}/v1/pro/tips/brand", w.base)).bearer_auth(&pro_auth).send().await.unwrap();
                assert_eq!(res.status(), 204);
            }
            Some(c) => {
                let (s, _) = w.call(M::PUT, "/v1/pro/tips/brand", Some(&pro_auth), Some(c)).await;
                assert_eq!(s, 200);
            }
        }
        let (s, look_html, _) = w.html("/t/alice2", None).await;
        assert_eq!(s, 200);
        assert!(look_html.contains(&format!("content=\"{scheme}\"")), "{scheme}: {look_html}");
        assert!(look_html.contains("Next stream") && look_html.contains("Work with me") && look_html.contains("Links"));
    }

    // Pro ends: Creator Page parts disappear and the tip page returns byte-for-byte to baseline!
    let res = w.http.delete(format!("{}/v1/pro/tips/brand", w.base)).bearer_auth(&pro_auth).send().await.unwrap();
    assert_eq!(res.status(), 204);
    w.set_sub("sub_cp_page", "cancelled", 1);
    let (s, ended_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(s, 200, "tip page stays when Pro ends");
    assert_eq!(ended_html, baseline_html, "ended Pro hides all Creator Page parts byte-for-byte");

    // Restoring Pro restores Creator Page right back until 30-day sweep; DELETE puts all off.
    w.set_sub("sub_cp_page", "active", now_ms() + 86_400_000);
    let res = w.http.delete(format!("{}/v1/pro/tips/creator", w.base)).bearer_auth(&pro_auth).send().await.unwrap();
    assert_eq!(res.status(), 204);
    let (_, deleted_html, _) = w.html("/t/alice2", None).await;
    assert_eq!(deleted_html, baseline_html, "DELETE puts everything off byte-for-byte");
}

#[test]
fn taking_the_tip_page_down_forgets_the_contact_details() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    for with_page in [false, true] {
        let cfg = super::creator::CreatorPage {
            work: super::creator::WorkWithMe { on: true, text: String::new(), contact: Some("a@b.example".into()) },
            ..Default::default()
        };
        db.save_creator_page("i1", &cfg, 1).unwrap();
        if with_page {
            db.c()
                .execute("INSERT INTO tip_pages (install_id, handle, config) VALUES ('i1', 'nova', '{}')", [])
                .unwrap();
        }
        assert_eq!(db.delete_tip_config("i1").unwrap(), with_page);
        assert_eq!(db.creator_page("i1").unwrap(), super::creator::CreatorPage::default());
    }
}
