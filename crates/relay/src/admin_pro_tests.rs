//! The Control Center's Pro tabs and the app's codes, sales and prices, through real
//! requests against fake Razorpay and fake Paddle (plans and prices are made there, never at
//! the real ones).

use ferrocast_testkit::paddle::{self, FakePaddle};
use ferrocast_testkit::razorpay::{FakeRazorpay, KEY_ID, KEY_SECRET};
use serde_json::{Value, json};

use crate::admin::AdminConfig;
use crate::billing::BillingConfig;
use crate::billing::access::Plan;
use crate::billing::paddle::PaddleConfig;
use crate::{AppState, Config, Db, now_ms, router};

/// 64 hex characters, built in pieces so it never looks like a real secret.
fn token() -> String {
    ["fedcba9876543210"; 4].concat()
}
const ADMIN: &str = "Owner@Example.com";
const EMAIL_KEY: &str = "email-key-for-tests-0123456789abcdef";

struct T {
    base: String,
    rzp: FakeRazorpay,
    /// Fake Paddle, when the relay has Paddle set up.
    pdl: Option<FakePaddle>,
    st: AppState,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

async fn start(open: bool) -> T {
    start_with(open, false).await
}

/// A relay with Razorpay, and with Paddle too when `with_paddle`.
async fn start_with(open: bool, with_paddle: bool) -> T {
    let rzp = FakeRazorpay::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let cfg = Config {
        public_url: base.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let billing = BillingConfig {
        key_id: Some(KEY_ID.into()),
        key_secret: Some(KEY_SECRET.into()),
        webhook_secret: Some("whsec-test-0123456789abcdef".into()),
        email_key: Some(EMAIL_KEY.into()),
        plan_monthly: Some(rzp.add_plan("monthly", 39_900)),
        plan_yearly: Some(rzp.add_plan("yearly", 399_900)),
        api_url: rzp.base.clone(),
        sales_open: open,
    };
    let mut st = AppState::new(cfg, db).with_billing(billing);
    let pdl = if with_paddle {
        let pdl = FakePaddle::start().await;
        st = st.with_paddle(PaddleConfig {
            env: Some("sandbox".into()),
            api_key: Some(paddle::API_KEY.into()),
            webhook_secret: Some(paddle::WEBHOOK_SECRET.into()),
            client_token: Some(paddle::CLIENT_TOKEN.into()),
            product_id: Some(paddle::PRODUCT_ID.into()),
            price_monthly: Some(pdl.add_price("month", "USD", 1_300)),
            price_yearly: Some(pdl.add_price("year", "USD", 12_900)),
            checkout_url: Some("https://ferrocast.example/checkout/".into()),
            api_url: Some(pdl.base.clone()),
        });
        Some(pdl)
    } else {
        None
    };
    let st = st.with_admin(AdminConfig::new(Some(&token()), None));
    let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    T { base, rzp, pdl, st, http: reqwest::Client::new(), _dir: dir }
}

impl T {
    async fn admin(&self, method: &str, path: &str, body: Option<Value>, email: Option<&str>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut r = self.http.request(m, format!("{}/admin/v1{path}", self.base)).bearer_auth(token());
        if let Some(e) = email {
            r = r.header("x-admin-email", e);
        }
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }
    async fn get(&self, path: &str) -> Value {
        let (s, v) = self.admin("GET", path, None, None).await;
        assert_eq!(s, 200, "{path}: {v}");
        v
    }
    async fn write(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        self.admin(method, path, Some(body), Some(ADMIN)).await
    }
    /// A new install: (auth, install id).
    async fn install(&self) -> (String, String) {
        let v: Value = self.http.post(format!("{}/v1/installs", self.base)).send().await.unwrap().json().await.unwrap();
        let id = v["install_id"].as_str().unwrap().to_string();
        (format!("{id}.{}", v["install_secret"].as_str().unwrap()), id)
    }
    async fn app(&self, path: &str, auth: &str, body: Value) -> (u16, Value) {
        let res = self.http.post(format!("{}{path}", self.base)).bearer_auth(auth).json(&body).send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }
    async fn status(&self, auth: &str) -> Value {
        self.http
            .get(format!("{}/v1/pro/status", self.base))
            .bearer_auth(auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    fn plan_amount(&self, sub: &str) -> i64 {
        let s = self.rzp.subscription(sub).unwrap();
        let plan = s["plan_id"].as_str().unwrap().to_string();
        self.rzp.state.lock().unwrap().plans[&plan]["item"]["amount"].as_i64().unwrap()
    }
}

#[tokio::test]
async fn writes_need_the_admin_email_and_everything_needs_the_token() {
    let t = start(true).await;
    let (_, install) = t.install().await;
    let body = json!({ "install_id": install, "days": 7 });
    let (s, v) = t.admin("POST", "/grants", Some(body.clone()), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("admin_email_required")), "{v}");
    let (s, _) = t.admin("POST", "/grants", Some(body.clone()), Some("not-an-email")).await;
    assert_eq!(s, 400);
    let res = t.http.get(format!("{}/admin/v1/users", t.base)).send().await.unwrap();
    assert_eq!(res.status(), 401);
    let res = t
        .http
        .get(format!("{}/admin/v1/codes", t.base))
        .bearer_auth(token())
        .header("cf-ray", "x")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 403);
    // Reads don't need the email.
    t.get("/users").await;
    // A bad query is a 400 with the error shape.
    let (s, v) = t.admin("GET", "/subscriptions?status=weird", None, None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("bad_query")));
    let (s, v) = t.admin("GET", "/users/sub_nope", None, None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn give_pro_list_it_revoke_it_and_audit_it() {
    let t = start(true).await;
    let (auth, install) = t.install().await;
    let (s, v) = t.write("POST", "/grants", json!({ "install_id": install, "days": 14, "note": "Giveaway" })).await;
    assert_eq!(s, 201, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("comp_"));
    assert_eq!(t.status(&auth).await["pro"], true);
    let (s, v) = t.write("POST", "/grants", json!({ "install_id": "nobody", "days": 14 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("unknown_install")));
    for bad in [
        json!({ "install_id": install, "days": 0 }),
        json!({ "install_id": install, "days": 91 }),
        json!({ "email": "a@b.co", "days": 3 }),
    ] {
        assert_eq!(t.write("POST", "/grants", bad.clone()).await.0, 422, "{bad}");
    }
    let grants = t.get("/grants").await;
    assert_eq!(grants[0]["id"], id.as_str());
    assert_eq!(grants[0]["source"], "admin");
    assert_eq!(grants[0]["created_by"], "owner@example.com", "lower-cased");
    assert_eq!(grants[0]["note"], "Giveaway");
    assert!(grants[0]["install"].as_str().unwrap().ends_with('…'), "masked");
    assert!(!grants.to_string().contains(&install), "never the raw install id");
    let users = t.get(&format!("/users?q={install}")).await;
    assert_eq!(users["total"], 1, "an install id finds its subscriber");
    assert_eq!(users["items"][0]["source"], "grant");
    assert_eq!(users["items"][0]["email"], Value::Null);
    let detail = t.get(&format!("/users/{id}")).await;
    assert_eq!(detail["entitlements"][0]["source"], "admin");
    assert_eq!(detail["subscriptions"], json!([]));
    let (s, v) = t.write("POST", &format!("/grants/{id}/revoke"), json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(t.status(&auth).await["pro"], false);
    let (s, v) = t.write("POST", &format!("/entitlements/{id}/revoke"), json!({})).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_ended")));
    assert_eq!(t.write("POST", "/grants/sub_real/revoke", json!({})).await.0, 404);
    let audit = t.get("/audit").await;
    let actions: Vec<&str> = audit.as_array().unwrap().iter().filter_map(|a| a["action"].as_str()).collect();
    assert_eq!(actions, ["grant.revoke", "grant.create"]);
}

#[tokio::test]
async fn grant_codes_are_redeemed_in_the_app_and_labelled() {
    let t = start(false).await;
    let (s, v) =
        t.write("POST", "/codes", json!({ "kind": "grant", "days": 10, "code": "friends-1", "max_uses": 1 })).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["code"], "FRIENDS-1");
    assert_eq!(t.write("POST", "/codes", json!({ "kind": "grant", "days": 10, "code": "FRIENDS-1" })).await.0, 409);
    let (s, made) = t.write("POST", "/codes", json!({ "kind": "grant", "days": 3, "prefix": "FC-" })).await;
    assert_eq!(s, 201);
    assert!(made["code"].as_str().unwrap().starts_with("FC-"));
    let (a1, _) = t.install().await;
    let (a2, _) = t.install().await;
    let (s, v) = t.app("/v1/pro/redeem", &a1, json!({ "code": " friends-1 " })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["pro"].as_bool(), v["redeemed"]["days"].as_i64()), (Some(true), Some(10)));
    let (s, v) = t.app("/v1/pro/redeem", &a1, json!({ "code": "FRIENDS-1" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("code_used_up")), "max_uses reached first");
    let (s, v) = t.app("/v1/pro/redeem", &a2, json!({ "code": "NOPE-NOPE" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("code_not_found")));
    let (s, _) = t.write("POST", "/codes/FRIENDS-1/disable", json!({})).await;
    assert_eq!(s, 200);
    let codes = t.get("/codes").await;
    let c = codes.as_array().unwrap().iter().find(|c| c["code"] == "FRIENDS-1").unwrap();
    assert_eq!((c["used"].as_i64(), c["active"].as_bool()), (Some(1), Some(false)));
    let grants = t.get("/grants").await;
    assert_eq!((grants[0]["source"].as_str(), grants[0]["code"].as_str()), (Some("code"), Some("FRIENDS-1")));
    for bad in [
        json!({ "kind": "grant" }),
        json!({ "kind": "discount", "percent_off": 95 }),
        json!({ "kind": "x", "days": 3 }),
        json!({ "kind": "grant", "days": 3, "until": "2001-01-01" }),
        json!({ "kind": "grant", "days": 3, "code": "a b" }),
    ] {
        assert_eq!(t.write("POST", "/codes", bad.clone()).await.0, 422, "{bad}");
    }
}

#[tokio::test]
async fn a_discount_code_makes_a_cheaper_plan_and_the_buyer_keeps_it() {
    let t = start(true).await;
    let (s, v) = t
        .write(
            "POST",
            "/codes",
            json!({ "kind": "discount", "percent_off": 30, "period": "monthly", "code": "SAVE30" }),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(t.rzp.count("POST", "/v1/plans"), 1, "its plan is made up front");
    let (auth, _) = t.install().await;
    let (s, v) = t.app("/v1/pro/redeem", &auth, json!({ "code": "save30" })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["kind"], "discount");
    assert_eq!(v["prices"]["monthly"], json!({ "list": 39_900, "amount": 27_900, "code_applies": true }));
    assert_eq!(v["prices"]["yearly"]["code_applies"], false);
    let (s, v) =
        t.app("/v1/pro/checkout", &auth, json!({ "plan": "yearly", "email": "a@b.co", "code": "SAVE30" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("code_not_for_plan")));
    let (s, v) =
        t.app("/v1/pro/checkout", &auth, json!({ "plan": "monthly", "email": "a@b.co", "code": "SAVE30" })).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        (v["amount"].as_i64(), v["list_amount"].as_i64(), v["code_applied"].as_bool()),
        (Some(27_900), Some(39_900), Some(true))
    );
    let sub = v["subscription_id"].as_str().unwrap().to_string();
    assert_eq!(t.plan_amount(&sub), 27_900, "Razorpay bills the discounted plan on every renewal");
    assert_eq!(t.rzp.count("POST", "/v1/plans"), 1, "the plan is reused");
    let subs = t.get("/subscriptions?status=created").await;
    assert_eq!((subs[0]["amount"].as_i64(), subs[0]["code"].as_str()), (Some(27_900), Some("SAVE30")));
    // A grant code at checkout is pointed to redeem instead.
    t.write("POST", "/codes", json!({ "kind": "grant", "days": 3, "code": "FREEBIE" })).await;
    let (b2, _) = t.install().await;
    let (s, v) =
        t.app("/v1/pro/checkout", &b2, json!({ "plan": "monthly", "email": "a@b.co", "code": "FREEBIE" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("grant_code")));
}

#[tokio::test]
async fn a_new_price_is_for_new_buyers_and_sales_lower_it_for_a_while() {
    let t = start(true).await;
    let (a1, _) = t.install().await;
    let (_, v) = t.app("/v1/pro/checkout", &a1, json!({ "plan": "monthly", "email": "a@b.co" })).await;
    let old_sub = v["subscription_id"].as_str().unwrap().to_string();
    assert_eq!(t.plan_amount(&old_sub), 39_900);
    let (s, v) = t.write("PUT", "/prices/pro/monthly/INR", json!({ "amount": 24_900, "expected_amount": 10 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("price_changed")));
    let (s, v) =
        t.write("PUT", "/prices/pro/monthly/INR", json!({ "amount": 24_900, "expected_amount": 39_900 })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["gateway_ready"], true);
    assert_eq!(t.write("PUT", "/prices/pro/weekly/INR", json!({ "amount": 100 })).await.0, 404);
    assert_eq!(t.write("PUT", "/prices/pro/monthly/INR", json!({ "amount": 1_500_000 })).await.0, 422);
    assert_eq!(t.plan_amount(&old_sub), 39_900, "the earlier buyer's plan is untouched");
    let (a2, _) = t.install().await;
    let (_, v) = t.app("/v1/pro/checkout", &a2, json!({ "plan": "monthly", "email": "a@b.co" })).await;
    assert_eq!(v["amount"], 24_900);
    let pricing = t.get("/pricing").await;
    assert_eq!(
        (pricing["prices"][0]["amount"].as_i64(), pricing["prices"][0]["default"].as_bool()),
        (Some(24_900), Some(false))
    );
    assert_eq!(pricing["history"][0]["created_by"], "owner@example.com");

    // A sale: 20% off monthly from now for a day.
    let ends = now_ms() + 86_400_000;
    let sale = json!({ "name": "Diwali", "headline": "20% off", "discounts": { "pro_monthly": 20 }, "currencies": ["INR"],
                       "starts_at": null, "ends_at": ends, "show_countdown": true, "show_banner": false, "theme": "festive" });
    let (s, v) = t.write("POST", "/sales", sale.clone()).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!((v["state"].as_str(), v["amounts"]["pro_monthly"].as_i64()), (Some("live"), Some(19_900)));
    let sale_id = v["id"].as_str().unwrap().to_string();
    let (s, v) = t.write("POST", "/sales", sale.clone()).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("sale_overlap")));
    let st = t.status(&a1).await;
    assert_eq!(st["prices"]["monthly"], 19_900);
    assert_eq!(st["sale"]["was"]["monthly"], 24_900);
    assert_eq!(st["sale"]["name"], "Diwali");
    let (a3, _) = t.install().await;
    let (_, v) = t.app("/v1/pro/checkout", &a3, json!({ "plan": "monthly", "email": "a@b.co" })).await;
    assert_eq!((v["amount"].as_i64(), v["sale"].as_str()), (Some(19_900), Some(sale_id.as_str())));
    // The website's prices: CORS for the site only, cached a minute.
    let res = t
        .http
        .get(format!("{}/v1/pro/prices", t.base))
        .header("origin", "https://ferrocast.clearcraftlabs.com")
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["access-control-allow-origin"], "https://ferrocast.clearcraftlabs.com");
    // Private since Paddle: the answer names the visitor's country, so a shared cache (Cloudflare)
    // must not hand one visitor's answer to another.
    assert_eq!(res.headers()["cache-control"], "private, max-age=60");
    let p: Value = res.json().await.unwrap();
    assert_eq!(p["prices"]["monthly"], 19_900);
    assert_eq!(p["sale"]["ends_at"], ends);
    let res =
        t.http.get(format!("{}/v1/pro/prices", t.base)).header("origin", "https://evil.example").send().await.unwrap();
    assert!(res.headers().get("access-control-allow-origin").is_none());
    // Edit, stop, and it's over.
    let mut edit = sale.clone();
    edit["discounts"] = json!({ "pro_monthly": 40 });
    let (s, v) = t.write("PUT", &format!("/sales/{sale_id}"), edit.clone()).await;
    assert_eq!((s, v["amounts"]["pro_monthly"].as_i64()), (200, Some(14_900)));
    let (s, v) = t.write("POST", &format!("/sales/{sale_id}/stop"), json!({})).await;
    assert_eq!((s, v["state"].as_str()), (200, Some("stopped")));
    assert_eq!(t.write("PUT", &format!("/sales/{sale_id}"), edit).await.0, 409);
    assert_eq!(t.status(&a1).await["sale"], Value::Null);
    for bad in [
        json!({ "name": "" , "discounts": { "pro_monthly": 20 } }),
        json!({ "name": "x", "discounts": {} }),
        json!({ "name": "x", "discounts": { "pro_monthly": 20 }, "currencies": ["EUR"] }),
        json!({ "name": "x", "discounts": { "pro_monthly": 20 }, "ends_at": 5 }),
        json!({ "name": "x", "discounts": { "pro_monthly": 20 }, "theme": "neon" }),
    ] {
        assert_eq!(t.write("POST", "/sales", bad.clone()).await.0, 422, "{bad}");
    }
    let audit = t.get("/audit?limit=10").await;
    assert!(audit.as_array().unwrap().iter().any(|a| a["action"] == "price.set" && a["detail"]["was"] == 39_900));
}

#[tokio::test]
async fn payments_and_refunds_show_for_paid_subscribers() {
    let t = start(true).await;
    let (auth, install) = t.install().await;
    let (_, v) = t.app("/v1/pro/checkout", &auth, json!({ "plan": "monthly", "email": "a@b.co" })).await;
    let sub = v["subscription_id"].as_str().unwrap().to_string();
    t.rzp.activate(&sub, 30);
    t.st.db
        .record_pro_charge(
            "evt_1",
            &sub,
            Some(("pay_T1", 39_900)),
            &crate::billing::store::Synced {
                status: "active".into(),
                current_end: Some(now_ms() + 86_400_000),
                cancel_at_end: None,
            },
        )
        .unwrap();
    t.st.db.put_refunds("pay_T1", &[("rfnd_T1".into(), 5_000, "processed".into(), now_ms())]).unwrap();
    let p = t.get("/payments?days=7").await;
    assert_eq!(p["payments"][0]["payment_id"], "pay_T1");
    assert_eq!((p["payments"][0]["refunded"].as_i64(), p["payments"][0]["email"].clone()), (Some(5_000), Value::Null));
    assert_eq!(
        p["totals"][0],
        json!({ "currency": "INR", "payments": 1, "gross": 39_900, "tax": 0, "refunded": 5_000, "net": 34_900 })
    );
    assert_eq!(t.get("/payments?refunded_only=true").await["payments"].as_array().unwrap().len(), 1);
    let d = t.get(&format!("/users/{sub}")).await;
    assert_eq!(d["subscription"]["source"], "paid");
    assert_eq!(d["refunds"][0]["amount"], 5_000);
    assert_eq!(d["installs"][0]["current"], true);
    assert!(!d.to_string().contains(&install), "install ids stay masked");
    let subs = t.get("/subscriptions").await;
    assert_eq!(subs[0]["gateway_subscription_id"], sub.as_str());
    // A paid install can't be given a free grant or redeem one.
    let (s, v) = t.write("POST", "/grants", json!({ "install_id": install, "days": 5 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("has_subscription")));
    t.write("POST", "/codes", json!({ "kind": "grant", "days": 3, "code": "FREEBIE" })).await;
    let (s, v) = t.app("/v1/pro/redeem", &auth, json!({ "code": "FREEBIE" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")));
}

#[test]
fn times_read_and_write_in_utc() {
    use super::{iso, time_in};
    assert_eq!(iso(0), "1970-01-01T00:00:00Z");
    assert_eq!(iso(1_792_281_600_000), "2026-10-18T00:00:00Z");
    assert_eq!(time_in(&json!("2026-10-18"), true), Ok(Some(1_792_367_999_000)), "through the end of the day");
    assert_eq!(time_in(&json!("2026-10-18T00:00:00.000Z"), false), Ok(Some(1_792_281_600_000)));
    assert_eq!(time_in(&json!(null), false), Ok(None));
    assert!(time_in(&json!("2026-10-18"), false).is_err());
    assert!(time_in(&json!("soon"), true).is_err());
}

/// An install can get Pro forever too (owner, 9 Nov); days given later don't shorten it.
#[tokio::test]
async fn give_an_install_pro_forever() {
    let t = start(true).await;
    let (auth, install) = t.install().await;
    let (s, v) = t.write("POST", "/grants", json!({ "install_id": install, "forever": true })).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!((v["forever"].as_bool(), v["ends_at"].as_str()), (Some(true), Some("9999-12-31T23:59:59Z")));
    assert_eq!(t.status(&auth).await["pro"], true);
    let (_, v) = t.write("POST", "/grants", json!({ "install_id": install, "days": 5 })).await;
    assert_eq!((v["forever"].as_bool(), v["extended"].as_bool()), (Some(true), Some(true)));
    let grants = t.get("/grants").await;
    assert_eq!((grants[0]["forever"].as_bool(), grants[0]["active"].as_bool()), (Some(true), Some(true)));
    assert_eq!(grants[0]["history"][0]["days"], 0, "forever is written as 0 days");
}

// ── Paddle (US$, buyers outside India) ───────────────────────────────────────────────

impl T {
    fn paddle(&self) -> &FakePaddle {
        self.pdl.as_ref().expect("this relay has Paddle")
    }
}

#[tokio::test]
async fn pricing_shows_both_currencies_and_a_usd_price_is_made_at_paddle_first() {
    let t = start_with(true, true).await;
    let p = t.get("/pricing").await;
    assert_eq!(p["gateways"], json!({ "INR": true, "USD": true }));
    let stats = crate::admin::collect(&t.st, now_ms()).unwrap();
    assert_eq!(
        (stats["billing"]["paddle_env"].as_str(), stats["billing"]["paddle_ready"].as_bool()),
        (Some("sandbox"), Some(true))
    );
    let rows = p["prices"].as_array().unwrap();
    let row = |i: usize| {
        let r = &rows[i];
        (
            r["period"].as_str().unwrap(),
            r["currency"].as_str().unwrap(),
            r["gateway"].as_str().unwrap(),
            r["amount"].as_i64().unwrap(),
            r["gateway_ready"].as_bool().unwrap(),
        )
    };
    assert_eq!(rows.len(), 4);
    assert_eq!(row(0), ("monthly", "INR", "razorpay", 39_900, true));
    assert_eq!(row(1), ("yearly", "INR", "razorpay", 399_900, true));
    assert_eq!(row(2), ("monthly", "USD", "paddle", 1_300, true), "US$13 a month, the configured Paddle price");
    assert_eq!(row(3), ("yearly", "USD", "paddle", 12_900, true), "US$129 a year");

    let made = t.paddle().count("POST", "/prices");
    let (s, v) = t.write("PUT", "/prices/pro/monthly/USD", json!({ "amount": 1_500, "expected_amount": 10 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("price_changed")), "{v}");
    let (s, v) = t.write("PUT", "/prices/pro/monthly/usd", json!({ "amount": 1_500, "expected_amount": 1_300 })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        (v["currency"].as_str(), v["gateway"].as_str(), v["amount"].as_i64()),
        (Some("USD"), Some("paddle"), Some(1_500))
    );
    assert_eq!(v["gateway_ready"], true, "Paddle's price for the new amount exists");
    assert_eq!(t.paddle().count("POST", "/prices"), made + 1, "one new Paddle price");
    assert!(t.st.db.paddle_price(Plan::Monthly, "USD", 1_500).unwrap().is_some());
    let p = t.get("/pricing").await;
    assert_eq!((p["prices"][2]["amount"].as_i64(), p["prices"][2]["default"].as_bool()), (Some(1_500), Some(false)));
    assert_eq!(p["prices"][0]["amount"], 39_900, "INR is untouched");
    assert_eq!(p["history"][0]["currency"], "USD", "history has the real currency");
    assert_eq!(p["history"][0]["amount"], 1_500);
    // The same amount again: nothing changes, nothing is made.
    let (s, _) = t.write("PUT", "/prices/pro/monthly/USD", json!({ "amount": 1_500 })).await;
    assert_eq!(s, 200);
    assert_eq!(t.paddle().count("POST", "/prices"), made + 1);
    // US$1 to US$500 only.
    for bad in [99, 50_001] {
        let (s, v) = t.write("PUT", "/prices/pro/yearly/USD", json!({ "amount": bad })).await;
        assert_eq!((s, v["error"]["code"].as_str()), (422, Some("invalid_amount")), "{bad}: {v}");
    }
    assert_eq!(t.write("PUT", "/prices/pro/yearly/EUR", json!({ "amount": 1_000 })).await.0, 404);
    assert_eq!(
        t.write("PUT", "/prices/pro/monthly/INR", json!({ "amount": 1_500_000 })).await.0,
        422,
        "INR's cap stays"
    );
    // Paddle down: 502, and the price is not saved.
    t.paddle().fail_under("/prices", Some(500));
    let (s, v) = t.write("PUT", "/prices/pro/monthly/USD", json!({ "amount": 1_700 })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(t.get("/pricing").await["prices"][2]["amount"], 1_500);
    t.paddle().fail_under("/prices", None);
    // Audited with its currency.
    let audit = t.get("/audit?limit=10").await;
    assert!(audit.as_array().unwrap().iter().any(|a| a["action"] == "price.set"
        && a["target"] == "pro_monthly:USD"
        && a["detail"]["currency"] == "USD"
        && a["detail"]["was"] == 1_300));
}

// A price saved while another admin's request is still waiting on Paddle must not be overwritten
// by the older request: the check and the save are one step (CodeRabbit: admin_pro.rs, put_price).
#[tokio::test]
async fn a_price_saved_meanwhile_is_never_overwritten_by_a_slower_request() {
    let t = start_with(true, true).await;
    t.paddle().hold_prices(true);
    let base = t.base.clone();
    let http = t.http.clone();
    let slow = tokio::spawn(async move {
        let res = http
            .put(format!("{base}/admin/v1/prices/pro/monthly/USD"))
            .bearer_auth(token())
            .header("x-admin-email", ADMIN)
            .json(&json!({ "amount": 1_500, "expected_amount": 1_300 }))
            .send()
            .await
            .unwrap();
        let s = res.status().as_u16();
        (s, res.json::<Value>().await.unwrap())
    });
    // The slow request has passed its check and is waiting for Paddle to make the price.
    for _ in 0..200 {
        if t.paddle().count("POST", "/prices") > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(t.paddle().count("POST", "/prices") > 0, "the slow request reached Paddle");
    // Another admin saves US$16 in the meantime.
    t.st.db.set_price_in(Plan::Monthly, "USD", 1_600, "other@example.com", crate::now_ms()).unwrap();
    t.paddle().hold_prices(false);
    let (s, v) = slow.await.unwrap();
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("price_changed")), "{v}");
    assert_eq!(t.st.db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_600, "the newer price stands");
    // Without an expected amount there is nothing to compare: the last write wins, as before.
    let (s, v) = t.write("PUT", "/prices/pro/monthly/USD", json!({ "amount": 1_700 })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(t.st.db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_700);
}

#[tokio::test]
async fn a_usd_price_can_be_saved_while_paddle_is_not_set_up_and_says_so() {
    let t = start(true).await;
    let p = t.get("/pricing").await;
    assert_eq!(p["gateways"], json!({ "INR": true, "USD": false }));
    assert_eq!(p["prices"][2]["gateway_ready"], false, "no Paddle price is configured");
    let (s, v) = t.write("PUT", "/prices/pro/monthly/USD", json!({ "amount": 1_400 })).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["gateway_ready"], false, "its Paddle price is made at the first checkout");
}

#[tokio::test]
async fn a_sale_in_both_currencies_makes_razorpay_plans_and_paddle_prices() {
    let t = start_with(true, true).await;
    let ends = now_ms() + 86_400_000;
    let sale = json!({ "name": "Diwali", "headline": "30% off", "discounts": { "pro_monthly": 30 },
                       "prices_by_currency": { "USD": { "pro_yearly": 9_900 } }, "currencies": ["INR", "USD"],
                       "starts_at": null, "ends_at": ends, "show_countdown": true, "show_banner": false, "theme": "festive" });
    let made = t.paddle().count("POST", "/prices");
    let (s, v) = t.write("POST", "/sales", sale.clone()).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["currencies"], json!(["INR", "USD"]));
    assert_eq!(v["amounts"], json!({ "pro_monthly": 27_900 }), "INR as before Paddle");
    // US$13 less 30% rounds down to US$9; the yearly set price wins over a percent.
    assert_eq!(v["amounts_by_currency"]["USD"], json!({ "pro_monthly": 900, "pro_yearly": 9_900 }));
    assert_eq!(v["prices_by_currency"], json!({ "USD": { "pro_yearly": 9_900 } }));
    assert_eq!(t.paddle().count("POST", "/prices"), made + 2, "both sale prices made at Paddle");
    assert!(t.st.db.paddle_price(Plan::Monthly, "USD", 900).unwrap().is_some());
    assert!(t.st.db.paddle_price(Plan::Yearly, "USD", 9_900).unwrap().is_some());
    assert!(t.st.db.rzp_plan(Plan::Monthly, 27_900).unwrap().is_some(), "and the INR plan at Razorpay");
    let p = t.get("/pricing").await;
    assert_eq!(p["sales"][0]["amounts_by_currency"]["USD"]["pro_monthly"], 900);
    let sale_amounts: Vec<Value> = p["prices"].as_array().unwrap().iter().map(|r| r["sale_amount"].clone()).collect();
    assert_eq!(sale_amounts, vec![json!(27_900), Value::Null, json!(900), json!(9_900)]);
    let id = v["id"].as_str().unwrap().to_string();

    // Updating without `currencies` keeps them; the sale can be narrowed to one.
    let mut edit = sale.clone();
    edit.as_object_mut().unwrap().remove("currencies");
    let (s, v) = t.write("PUT", &format!("/sales/{id}"), edit).await;
    assert_eq!((s, v["currencies"].clone()), (200, json!(["INR", "USD"])), "{v}");
    let mut usd_only = sale.clone();
    usd_only["currencies"] = json!(["USD"]);
    usd_only["discounts"] = json!({ "pro_monthly": 20 });
    usd_only.as_object_mut().unwrap().remove("prices_by_currency");
    let (s, v) = t.write("PUT", &format!("/sales/{id}"), usd_only).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["amounts"], json!({}), "nothing on sale in INR now");
    assert_eq!(v["amounts_by_currency"], json!({ "USD": { "pro_monthly": 1_000 } }));
    let p = t.get("/pricing").await;
    let sale_amounts: Vec<Value> = p["prices"].as_array().unwrap().iter().map(|r| r["sale_amount"].clone()).collect();
    assert_eq!(sale_amounts, vec![Value::Null, Value::Null, json!(1_000), Value::Null], "Indian buyers pay list");
    t.write("POST", &format!("/sales/{id}/stop"), json!({})).await;

    // Refused: another currency, none, a set price for a currency the sale doesn't cover, out of range.
    for bad in [
        json!({ "currencies": ["EUR"] }),
        json!({ "currencies": [] }),
        json!({ "currencies": ["INR"], "prices_by_currency": { "USD": { "pro_monthly": 900 } } }),
        json!({ "currencies": ["USD"], "prices_by_currency": { "USD": { "pro_monthly": 50_001 } } }),
        json!({ "currencies": ["USD"], "prices_by_currency": { "USD": { "pro_weekly": 900 } } }),
        json!({ "currencies": ["USD"], "prices_by_currency": { "GBP": { "pro_monthly": 900 } } }),
    ] {
        let mut b = json!({ "name": "x", "headline": "x", "discounts": { "pro_monthly": 20 }, "ends_at": ends });
        for (k, v) in bad.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (s, v) = t.write("POST", "/sales", b).await;
        assert_eq!(s, 422, "{bad}: {v}");
    }
    // A set price alone is enough to be "on sale".
    let only_usd = json!({ "name": "US", "headline": "US", "currencies": ["USD"], "ends_at": ends,
                           "prices_by_currency": { "USD": { "pro_monthly": 1_100 } } });
    let (s, v) = t.write("POST", "/sales", only_usd).await;
    assert_eq!((s, v["amounts_by_currency"]["USD"]["pro_monthly"].as_i64()), (201, Some(1_100)), "{v}");
    let id2 = v["id"].as_str().unwrap().to_string();
    t.write("POST", &format!("/sales/{id2}/stop"), json!({})).await;

    // Paddle refuses while saving: 502, no sale is saved.
    let before = t.get("/pricing").await["sales"].as_array().unwrap().len();
    t.paddle().fail_under("/prices", Some(500));
    let fresh = json!({ "name": "Cyber", "headline": "x", "currencies": ["USD"], "ends_at": ends,
                        "prices_by_currency": { "USD": { "pro_monthly": 777 } } });
    let (s, v) = t.write("POST", "/sales", fresh).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(t.get("/pricing").await["sales"].as_array().unwrap().len(), before);
}

#[tokio::test]
async fn a_discount_code_makes_paddle_prices_too() {
    let t = start_with(true, true).await;
    let made = t.paddle().count("POST", "/prices");
    let (s, v) = t.write("POST", "/codes", json!({ "kind": "discount", "percent_off": 30, "code": "SAVE30" })).await;
    assert_eq!(s, 201, "{v}");
    // US$13 → US$9, US$129 → US$90: one Paddle price each; ₹199 → ₹139 at Razorpay.
    assert_eq!(t.paddle().count("POST", "/prices"), made + 2);
    assert!(t.st.db.paddle_price(Plan::Monthly, "USD", 900).unwrap().is_some());
    assert!(t.st.db.paddle_price(Plan::Yearly, "USD", 9_000).unwrap().is_some());
    assert!(t.st.db.rzp_plan(Plan::Monthly, 27_900).unwrap().is_some());
    // Paddle failing: the code isn't saved.
    t.paddle().fail_under("/prices", Some(500));
    let (s, v) = t.write("POST", "/codes", json!({ "kind": "discount", "percent_off": 25, "code": "SAVE25" })).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    t.paddle().fail_under("/prices", None);
    let codes = t.get("/codes").await;
    assert!(codes.as_array().unwrap().iter().all(|c| c["code"] != "SAVE25"));
    // A grant code needs no gateway at all.
    let (s, _) = t.write("POST", "/codes", json!({ "kind": "grant", "days": 5, "code": "FREE5" })).await;
    assert_eq!(s, 201);
}

/// Rows as the webhooks leave them: a Razorpay subscription in rupees, a Paddle one in dollars
/// with tax, and a Paddle renewal that failed.
fn seed_paddle(t: &T, now: i64) {
    const D: i64 = 86_400_000;
    let c = t.st.db.c();
    for (id, plan, status, end, gateway, currency) in [
        ("sub_rzp", "monthly", "active", now + 20 * D, "razorpay", "INR"),
        ("sub_01paddleyearly", "yearly", "active", now + 300 * D, "paddle", "USD"),
        ("sub_01paddlepastdue", "monthly", "past_due", now - D, "paddle", "USD"),
        ("sub_01paddlelapsed", "monthly", "past_due", now - 5 * D, "paddle", "USD"),
    ] {
        c.execute(
            "INSERT INTO pro_subs(id, plan, email_hash, status, current_end, cancel_at_end, created_at, synced_at, gateway, currency)
             VALUES (?1, ?2, 'EMAILHASH', ?3, ?4, 0, ?5, ?5, ?6, ?7)",
            rusqlite::params![id, plan, status, end, now - 40 * D, gateway, currency],
        )
        .unwrap();
    }
    for (id, sub, amount, gateway, currency, tax) in [
        ("pay_rzp", "sub_rzp", 39_900, "razorpay", "INR", 0),
        ("txn_01yearly", "sub_01paddleyearly", 15_222, "paddle", "USD", 2_322),
        ("txn_01pastdue", "sub_01paddlepastdue", 1_300, "paddle", "USD", 0),
    ] {
        c.execute(
            "INSERT INTO pro_payments(payment_id, sub_id, amount, at, gateway, currency, tax) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![id, sub, amount, now - D, gateway, currency, tax],
        )
        .unwrap();
    }
}

#[tokio::test]
async fn users_subscriptions_and_payments_say_which_gateway_and_currency() {
    let t = start_with(true, true).await;
    let now = now_ms();
    seed_paddle(&t, now);
    t.st.db.put_refunds("txn_01yearly", &[("adj_01refund".into(), 5_000, "processed".into(), now)]).unwrap();

    let u = t.get("/users").await;
    assert_eq!(u["total"], 4);
    let by_id = |id: &str| u["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap().clone();
    let y = by_id("sub_01paddleyearly");
    assert_eq!(
        (y["auth_provider"].as_str(), y["gateway"].as_str(), y["currency"].as_str()),
        (Some("paddle"), Some("paddle"), Some("USD"))
    );
    assert_eq!(
        (y["amount"].as_i64(), y["pro"].as_bool(), y["period"].as_str()),
        (Some(12_900), Some(true), Some("yearly")),
        "the USD default, before tax"
    );
    assert_eq!(by_id("sub_rzp")["gateway"], "razorpay");
    assert_eq!(by_id("sub_rzp")["currency"], "INR");
    // A failed renewal keeps Pro for the 3-day grace only, then stops.
    let due = by_id("sub_01paddlepastdue");
    assert_eq!((due["status"].as_str(), due["pro"].as_bool()), (Some("past_due"), Some(true)));
    assert_eq!(due["access_until"], crate::admin_pro::iso(due_end(now) + 3 * 86_400_000));
    assert_eq!(by_id("sub_01paddlelapsed")["pro"], false);

    assert_eq!(t.get("/users?gateway=paddle").await["total"], 3);
    assert_eq!(t.get("/users?gateway=razorpay").await["total"], 1);
    assert_eq!(t.get("/users?gateway=comp").await["total"], 0);
    assert_eq!(t.get("/users?gateway=paddle&q=yearly").await["total"], 1);
    let (s, v) = t.admin("GET", "/users?gateway=stripe", None, None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("bad_query")));

    let subs = t.get("/subscriptions?gateway=paddle").await;
    assert_eq!(subs.as_array().unwrap().len(), 3);
    assert!(subs.as_array().unwrap().iter().all(|s| s["gateway"] == "paddle" && s["currency"] == "USD"));
    assert_eq!(t.get("/subscriptions?status=past_due").await.as_array().unwrap().len(), 2, "past_due is a status");
    assert_eq!(t.get("/subscriptions?gateway=razorpay").await[0]["gateway_subscription_id"], "sub_rzp");

    let d = t.get("/users/sub_01paddleyearly").await;
    assert_eq!(
        (d["subscription"]["gateway"].as_str(), d["subscription"]["currency"].as_str()),
        (Some("paddle"), Some("USD"))
    );
    assert_eq!(
        d["payments"][0],
        json!({ "payment_id": "txn_01yearly", "gateway": "paddle", "amount": 15_222, "tax": 2_322, "currency": "USD",
                "paid_at": d["payments"][0]["paid_at"], "refunded": 5_000, "pending_refunds": 0 })
    );
    assert_eq!((d["refunds"][0]["currency"].as_str(), d["refunds"][0]["amount"].as_i64()), (Some("USD"), Some(5_000)));

    let p = t.get("/payments?days=7").await;
    assert_eq!(p["payments"].as_array().unwrap().len(), 3);
    assert_eq!(
        p["totals"],
        json!([
            { "currency": "INR", "payments": 1, "gross": 39_900, "tax": 0, "refunded": 0, "net": 39_900 },
            { "currency": "USD", "payments": 2, "gross": 16_522, "tax": 2_322, "refunded": 5_000, "net": 11_522 },
        ]),
        "rupees and dollars are never added together"
    );
    let paddle = t.get("/payments?days=7&gateway=paddle").await;
    assert_eq!(paddle["payments"].as_array().unwrap().len(), 2);
    assert_eq!(paddle["totals"].as_array().unwrap().len(), 1);
    assert!(paddle["payments"].as_array().unwrap().iter().all(|p| p["gateway"] == "paddle"));
    assert_eq!(t.get("/payments?days=7&gateway=razorpay").await["totals"][0]["currency"], "INR");
    assert_eq!(t.get("/payments?days=7&refunded_only=true").await["payments"].as_array().unwrap().len(), 1);
    let (s, _) = t.admin("GET", "/payments?gateway=comp", None, None).await;
    assert_eq!(s, 400);
}

fn due_end(now: i64) -> i64 {
    now - 86_400_000
}

#[tokio::test]
async fn a_second_paid_subscription_is_flagged_on_the_account() {
    let t = start_with(true, true).await;
    let now = now_ms();
    seed_paddle(&t, now);
    {
        let c = t.st.db.c();
        c.execute(
            "INSERT INTO accounts(id, email, name, created_at, last_seen_at) VALUES ('ac_dup', 'dup@example.com', 'Dup', ?1, ?1)",
            [now],
        )
        .unwrap();
        for sub in ["sub_rzp", "sub_01paddleyearly"] {
            c.execute(
                "INSERT INTO account_subs(sub_id, account_id, source, linked_at) VALUES (?1, 'ac_dup', 'purchase', ?2)",
                rusqlite::params![sub, now],
            )
            .unwrap();
        }
    }
    let v = t.get("/accounts/ac_dup").await;
    assert_eq!(v["duplicate_active"], true, "{v}");
    let mut dup: Vec<String> = serde_json::from_value(v["duplicate_active_subscriptions"].clone()).unwrap();
    dup.sort();
    assert_eq!(dup, ["sub_01paddleyearly", "sub_rzp"]);
    let gateways: Vec<(String, String)> = v["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["gateway"].as_str().unwrap().into(), s["currency"].as_str().unwrap().into()))
        .collect();
    assert!(
        gateways.contains(&("paddle".into(), "USD".into())) && gateways.contains(&("razorpay".into(), "INR".into()))
    );
    // One of them ended: no flag.
    t.st.db
        .c()
        .execute(
            "UPDATE pro_subs SET status = 'cancelled', current_end = ?1 WHERE id = 'sub_rzp'",
            [now - 9 * 86_400_000],
        )
        .unwrap();
    let v = t.get("/accounts/ac_dup").await;
    assert_eq!((v["duplicate_active"].clone(), v["duplicate_active_subscriptions"].clone()), (json!(false), json!([])));
}

// A save that waited on Paddle is stamped when it is saved, not when it arrived: with no expected
// amount the last write wins, and the price history never shows a price retired before it was made.
#[tokio::test]
async fn a_price_save_that_waited_on_paddle_is_the_newest_save() {
    let t = start_with(true, true).await;
    t.paddle().hold_prices(true);
    let (base, http) = (t.base.clone(), t.http.clone());
    let slow = tokio::spawn(async move {
        let res = http
            .put(format!("{base}/admin/v1/prices/pro/monthly/USD"))
            .bearer_auth(token())
            .header("x-admin-email", ADMIN)
            .json(&json!({ "amount": 1_500 }))
            .send()
            .await
            .unwrap();
        res.status().as_u16()
    });
    for _ in 0..200 {
        if t.paddle().count("POST", "/prices") > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(t.paddle().count("POST", "/prices") > 0);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    t.st.db.set_price_in(Plan::Monthly, "USD", 1_600, "other@example.com", crate::now_ms()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    t.paddle().hold_prices(false);
    assert_eq!(slow.await.unwrap(), 200);
    assert_eq!(t.st.db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_500, "the later save stands");
    // The history reads in order: a price isn't retired before it was made.
    let (made, retired): (i64, i64) =
        t.st.db
            .c()
            .query_row("SELECT created_at, retired_at FROM pro_prices WHERE amount = 1600", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
    assert!(retired >= made, "retired {retired} before it was made {made}");
}

#[tokio::test]
async fn paddle_approved_and_pending_refunds_count_in_admin_accounting() {
    let t = start_with(true, true).await;
    let now = now_ms();
    seed_paddle(&t, now);

    // Seed real Paddle adjustment rows as stored from `paddle::adjustment_row` (`approved` / `pending_approval`).
    let approved = crate::billing::paddle::adjustment_row(&json!({
        "id": "adj_01approved", "action": "refund", "status": "approved",
        "totals": { "total": "5000" }, "created_at": "2026-09-01T00:00:00Z"
    }))
    .unwrap();
    let pending = crate::billing::paddle::adjustment_row(&json!({
        "id": "adj_01pending", "action": "chargeback", "status": "pending_approval",
        "totals": { "total": "1300" }, "created_at": "2026-09-01T00:00:00Z"
    }))
    .unwrap();
    t.st.db.put_refunds("txn_01yearly", &[approved]).unwrap();
    t.st.db.put_refunds("txn_01pastdue", &[pending]).unwrap();

    let u = t.get("/users/sub_01paddleyearly").await;
    assert_eq!(u["payments"][0]["refunded"], 5_000);
    assert_eq!(u["payments"][0]["pending_refunds"], 0);

    let u2 = t.get("/users/sub_01paddlepastdue").await;
    assert_eq!(u2["payments"][0]["refunded"], 0);
    assert_eq!(u2["payments"][0]["pending_refunds"], 1);

    let p = t.get("/payments?days=7&gateway=paddle").await;
    assert_eq!(
        p["totals"][0],
        json!({ "currency": "USD", "payments": 2, "gross": 16_522, "tax": 2_322, "refunded": 5_000, "net": 11_522 })
    );
    let refunded_only = t.get("/payments?days=7&refunded_only=true").await;
    let ids: Vec<&str> =
        refunded_only["payments"].as_array().unwrap().iter().filter_map(|p| p["payment_id"].as_str()).collect();
    assert!(ids.contains(&"txn_01yearly"), "{refunded_only}");
    assert!(ids.contains(&"txn_01pastdue"), "{refunded_only}");
}
