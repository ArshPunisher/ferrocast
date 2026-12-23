//! Dodo Payments tests: signatures, settings validation/redaction, status mapping, refund math,
//! recommended_gateway / gateways(), DB migration v20, and end-to-end relay routes backed by a
//! local fake Dodo HTTP server. Nothing here talks to live Dodo servers.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use ferrocast_testkit::paddle::{self as fp, FakePaddle};
use ferrocast_testkit::razorpay::{FakeRazorpay, KEY_ID, KEY_SECRET};
use rusqlite::Connection;
use serde_json::{Value, json};

use super::access;
use super::dodo::{self, Dodo, DodoConfig, DodoError, dodo_url_ok, sign_webhook, webhook_signature_ok};
use super::paddle::PaddleConfig;
use super::*;
use crate::{Db, migrate, router};

const API_KEY: &str = "dodo_test_secret_api_key_0123456789";
// Base64 of "dodo-test-webhook-key-32bytes!!!" (with Standard Webhooks "whsec_" prefix).
const WEBHOOK_SECRET: &str = "whsec_ZG9kby10ZXN0LXdlYmhvb2sta2V5LTMyYnl0ZXMhISE=";
const ALT_SECRET: &str = "whsec_YWx0ZXJuYXRlLWRvZG8td2ViaG9vay1zZWNyZXQ=";
const PROD_MONTHLY: &str = "pdt_ferrocast_monthly";
const PROD_YEARLY: &str = "pdt_ferrocast_yearly";
const PROD_FOREIGN: &str = "pdt_transformx_foreign";
const RZP_SECRET: &str = "whsec-test-0123456789abcdef";
const EMAIL_KEY: &str = "email-key-for-tests-0123456789abcdef";
const EMAIL: &str = "Buyer@Example.com";
const CHECKOUT_BASE: &str = "https://checkout.test.example/pay/";
const DAY: i64 = 86_400_000;

fn now_s() -> i64 {
    now_ms() / 1000
}

fn ts_offset_s(secs: i64) -> String {
    fp::rfc3339(now_s() + secs)
}

// ── Fake Dodo HTTP server ────────────────────────────────────────────────────────────

#[derive(Default)]
struct FakeDodoState {
    api_calls: Vec<String>,
    checkouts: Vec<Value>,
    subs: HashMap<String, Value>,
    payments: HashMap<String, Value>,
    portal_calls: Vec<(String, String)>,
    /// Whether each portal session asked Dodo to email the link (`send_email=true`).
    portal_emailed: Vec<bool>,
    next_checkout_url: Option<String>,
    /// Sessions whose payment went through (GET /checkouts/{id} says `succeeded`).
    paid_sessions: Vec<String>,
    next_portal_url: Option<String>,
    fail_get_sub: VecDeque<(u16, Value)>,
    fail_cancel: VecDeque<(u16, Value)>,
    fail_get_pay: VecDeque<(u16, Value)>,
    refuse_cancel: bool,
    seq: usize,
}

#[derive(Clone)]
struct FakeDodo {
    base: String,
    state: Arc<Mutex<FakeDodoState>>,
}

impl FakeDodo {
    async fn start() -> FakeDodo {
        let state = Arc::new(Mutex::new(FakeDodoState::default()));
        let app_state = (state.clone(), API_KEY.to_string());
        let app = axum::Router::new()
            .route("/checkouts", post(fd_create_checkout))
            .route("/checkouts/{id}", get(fd_get_checkout))
            .route("/subscriptions/{id}", get(fd_get_sub).patch(fd_patch_sub))
            .route("/customers/{id}/customer-portal/session", post(fd_portal))
            .route("/payments/{id}", get(fd_get_pay))
            .with_state(app_state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        FakeDodo { base, state }
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().api_calls.clone()
    }

    fn clear_calls(&self) {
        self.state.lock().unwrap().api_calls.clear();
    }

    fn put_sub(&self, sub: Value) {
        let id = sub["subscription_id"].as_str().unwrap().to_string();
        self.state.lock().unwrap().subs.insert(id, sub);
    }

    fn put_payment(&self, pay: Value) {
        let id = pay["payment_id"].as_str().unwrap().to_string();
        self.state.lock().unwrap().payments.insert(id, pay);
    }
}

type FdState = (Arc<Mutex<FakeDodoState>>, String);

fn fd_auth(expected: &str, headers: &HeaderMap) -> Result<(), (StatusCode, axum::Json<Value>)> {
    let ok =
        headers.get("authorization").and_then(|v| v.to_str().ok()).is_some_and(|h| h == format!("Bearer {expected}"));
    if ok { Ok(()) } else { Err((StatusCode::UNAUTHORIZED, axum::Json(json!({ "message": "bad bearer" })))) }
}

async fn fd_create_checkout(
    State((st, key)): State<FdState>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push("POST /checkouts".into());
    g.checkouts.push(body);
    g.seq += 1;
    let sid = format!("cks_{}", g.seq);
    let url = g.next_checkout_url.take().unwrap_or_else(|| format!("https://checkout.dodopayments.com/session/{sid}"));
    Ok(axum::Json(json!({ "session_id": sid, "checkout_url": url })))
}

async fn fd_get_checkout(
    State((st, key)): State<FdState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push(format!("GET /checkouts/{id}"));
    let paid = g.paid_sessions.contains(&id);
    Ok(axum::Json(json!({ "id": id, "payment_status": if paid { json!("succeeded") } else { Value::Null } })))
}

async fn fd_get_sub(
    State((st, key)): State<FdState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push(format!("GET /subscriptions/{id}"));
    if let Some((code, v)) = g.fail_get_sub.pop_front() {
        return Err((StatusCode::from_u16(code).unwrap(), axum::Json(v)));
    }
    match g.subs.get(&id).cloned() {
        Some(v) => Ok(axum::Json(v)),
        None => Err((StatusCode::NOT_FOUND, axum::Json(json!({ "message": "not found" })))),
    }
}

async fn fd_patch_sub(
    State((st, key)): State<FdState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push(format!("PATCH /subscriptions/{id}"));
    if let Some((code, v)) = g.fail_cancel.pop_front() {
        return Err((StatusCode::from_u16(code).unwrap(), axum::Json(v)));
    }
    if g.refuse_cancel {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            axum::Json(json!({ "message": "sensitive-secret-detail buyer@private.test" })),
        ));
    }
    let Some(sub) = g.subs.get_mut(&id) else {
        return Err((StatusCode::NOT_FOUND, axum::Json(json!({ "message": "not found" }))));
    };
    if body["cancel_at_next_billing_date"].as_bool() == Some(true) {
        sub["cancel_at_next_billing_date"] = json!(true);
    }
    if let Some(status) = body["status"].as_str() {
        sub["status"] = json!(status);
        if status == "cancelled" {
            sub["cancelled_at"] = json!(ts_offset_s(0));
            sub["cancel_at_next_billing_date"] = json!(true);
        }
    }
    Ok(axum::Json(sub.clone()))
}

async fn fd_portal(
    State((st, key)): State<FdState>,
    Path(customer_id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push(format!("POST /customers/{customer_id}/customer-portal/session"));
    let ret = q.get("return_url").cloned().unwrap_or_default();
    g.portal_calls.push((customer_id.clone(), ret));
    g.portal_emailed.push(q.get("send_email").map(String::as_str) == Some("true"));
    let link =
        g.next_portal_url.take().unwrap_or_else(|| format!("https://customer.dodopayments.com/session/{customer_id}"));
    Ok(axum::Json(json!({ "link": link })))
}

async fn fd_get_pay(
    State((st, key)): State<FdState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)> {
    fd_auth(&key, &headers)?;
    let mut g = st.lock().unwrap();
    g.api_calls.push(format!("GET /payments/{id}"));
    if let Some((code, v)) = g.fail_get_pay.pop_front() {
        return Err((StatusCode::from_u16(code).unwrap(), axum::Json(v)));
    }
    match g.payments.get(&id).cloned() {
        Some(v) => Ok(axum::Json(v)),
        None => Err((StatusCode::NOT_FOUND, axum::Json(json!({ "message": "not found" })))),
    }
}

// ── Relay test harness ───────────────────────────────────────────────────────────────

struct W {
    base: String,
    _rzp: FakeRazorpay,
    _pdl: FakePaddle,
    dodo: FakeDodo,
    st: AppState,
    http: reqwest::Client,
    _dir: tempfile::TempDir,
}

fn rzp_cfg(rzp: &FakeRazorpay, open: bool) -> BillingConfig {
    BillingConfig {
        key_id: Some(KEY_ID.into()),
        key_secret: Some(KEY_SECRET.into()),
        webhook_secret: Some(RZP_SECRET.into()),
        email_key: Some(EMAIL_KEY.into()),
        plan_monthly: Some(rzp.add_plan("monthly", 39_900)),
        plan_yearly: Some(rzp.add_plan("yearly", 399_900)),
        api_url: rzp.base.clone(),
        sales_open: open,
    }
}

fn pdl_cfg(pdl: &FakePaddle) -> PaddleConfig {
    PaddleConfig {
        env: Some("sandbox".into()),
        api_key: Some(fp::API_KEY.into()),
        webhook_secret: Some("pdl_ntfset_test_0123456789abcdef".into()),
        client_token: Some(fp::CLIENT_TOKEN.into()),
        product_id: Some(fp::PRODUCT_ID.into()),
        price_monthly: Some(pdl.add_price("month", "USD", 1_300)),
        price_yearly: Some(pdl.add_price("year", "USD", 12_900)),
        checkout_url: Some(CHECKOUT_BASE.into()),
        api_url: Some(pdl.base.clone()),
    }
}

fn dodo_cfg(dodo: &FakeDodo) -> DodoConfig {
    DodoConfig {
        mode: Some("test".into()),
        api_key: Some(API_KEY.into()),
        webhook_secret: Some(WEBHOOK_SECRET.into()),
        product_monthly: Some(PROD_MONTHLY.into()),
        product_yearly: Some(PROD_YEARLY.into()),
        return_url: None,
        api_url: Some(dodo.base.clone()),
    }
}

async fn spawn(
    rzp: FakeRazorpay,
    pdl: FakePaddle,
    dodo_srv: FakeDodo,
    billing: BillingConfig,
    paddle: PaddleConfig,
    dodo: DodoConfig,
) -> W {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let relay_cfg = crate::Config {
        public_url: base.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let mut rc = crate::remote::RemoteConfig::default();
    rc.origin = Some(base.clone());
    let st = AppState::new(relay_cfg, db).with_billing(billing).with_paddle(paddle).with_dodo(dodo).with_remote(rc);
    let probe = axum::Router::new().route("/test/pro-only", axum::routing::get(probe)).with_state(st.clone());
    let app = probe.merge(router(st.clone())).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    W { base, _rzp: rzp, _pdl: pdl, dodo: dodo_srv, st, http: reqwest::Client::new(), _dir: dir }
}

async fn probe(State(st): State<AppState>, headers: HeaderMap) -> Result<axum::Json<Value>, ApiError> {
    let ctx = gate::require_pro(&st, &headers).await?;
    Ok(axum::Json(json!({ "sub_id": ctx.sub_id })))
}

async fn world() -> W {
    let (rzp, pdl, dodo_srv) = (FakeRazorpay::start().await, FakePaddle::start().await, FakeDodo::start().await);
    let (b, p, d) = (rzp_cfg(&rzp, true), pdl_cfg(&pdl), dodo_cfg(&dodo_srv));
    spawn(rzp, pdl, dodo_srv, b, p, d).await
}

impl W {
    async fn install(&self) -> String {
        let v: Value = self.http.post(format!("{}/v1/installs", self.base)).send().await.unwrap().json().await.unwrap();
        format!("{}.{}", v["install_id"].as_str().unwrap(), v["install_secret"].as_str().unwrap())
    }

    async fn web_account(&self, email: &str) -> (String, String, String) {
        let (acc, _) = self.st.db.account_sign_in(email, None, now_ms()).unwrap();
        let (tok, _) = crate::accounts::new_session(&self.st, &acc, "web", "test", None).unwrap();
        let secret = tok.split_once('.').unwrap().1;
        let csrf = crate::accounts::csrf_token(secret);
        (acc.id, tok, csrf)
    }

    async fn web_post(&self, path: &str, tok: &str, csrf: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("cookie", format!("{}={tok}", crate::accounts::SESSION_COOKIE))
            .header("x-csrf-token", csrf)
            .header("origin", &self.base);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, auth: Option<&str>, body: Option<Value>) -> (u16, Value) {
        let mut r = self.http.post(format!("{}{path}", self.base));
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

    async fn get(&self, path: &str, auth: Option<&str>, country: Option<&str>) -> (u16, Value) {
        let mut r = self.http.get(format!("{}{path}", self.base));
        if let Some(a) = auth {
            r = r.bearer_auth(a);
        }
        if let Some(c) = country {
            r = r.header("cf-ipcountry", c);
        }
        let res = r.send().await.unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    async fn webhook(&self, msg_id: &str, ts: i64, sig: &str, raw: &[u8]) -> (u16, Value) {
        let res = self
            .http
            .post(format!("{}/billing/dodo/webhook", self.base))
            .header("webhook-id", msg_id)
            .header("webhook-timestamp", ts.to_string())
            .header("webhook-signature", sig)
            .body(raw.to_vec())
            .send()
            .await
            .unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    async fn signed_webhook(&self, msg_id: &str, event_type: &str, data: Value) -> (u16, Value) {
        let ts = now_s();
        let raw = serde_json::to_vec(&json!({
            "business_id": "bus_test_1",
            "type": event_type,
            "timestamp": ts_offset_s(0),
            "data": data,
        }))
        .unwrap();
        let sig = sign_webhook(WEBHOOK_SECRET, msg_id, ts, &raw);
        self.webhook(msg_id, ts, &sig, &raw).await
    }
}

fn dodo_sub_json(
    sub_id: &str,
    status: &str,
    product_id: &str,
    next_days: i64,
    cancel_at_next: bool,
    meta: Value,
) -> Value {
    json!({
        "subscription_id": sub_id,
        "status": status,
        "product_id": product_id,
        "currency": "USD",
        "recurring_pre_tax_amount": 1300,
        "next_billing_date": ts_offset_s(next_days * 86_400),
        "previous_billing_date": ts_offset_s(-30 * 86_400),
        "cancel_at_next_billing_date": cancel_at_next,
        "cancelled_at": Value::Null,
        "customer": { "customer_id": "cus_test_1", "email": EMAIL },
        "metadata": meta,
    })
}

// ── Unit tests: signature, config, status mapping, refund math, prices ───────────────

#[test]
fn dodo_webhook_signature_valid_invalid_expired_and_rotated() {
    let body = br#"{"type":"subscription.active","data":{"subscription_id":"sub_1"}}"#;
    let id = "msg_01abc";
    let now = 1_800_000_000;
    let sig = sign_webhook(WEBHOOK_SECRET, id, now, body);
    assert!(sig.starts_with("v1,"));
    assert!(webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &sig, now));
    assert!(webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &sig, now + 300));
    assert!(webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &sig, now - 300));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &sig, now + 301), "expired");
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &sig, now - 301), "too far future");
    // Unprefixed base64 secret also works.
    let raw_secret = WEBHOOK_SECRET.strip_prefix("whsec_").unwrap();
    assert!(webhook_signature_ok(raw_secret, id, &now.to_string(), body, &sig, now));
    // Tampered body, msg_id, ts, wrong secret, empty secret.
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), b"{}", &sig, now));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, "msg_other", &now.to_string(), body, &sig, now));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &(now + 1).to_string(), body, &sig, now));
    assert!(!webhook_signature_ok(ALT_SECRET, id, &now.to_string(), body, &sig, now));
    assert!(!webhook_signature_ok("", id, &now.to_string(), body, &sig, now));
    // Multi-sig rotation: space-separated signatures, any valid v1 passes, non-v1 ignored.
    let old_sig = sign_webhook(ALT_SECRET, id, now, body);
    let combined = format!("v2,AAAA {old_sig} {sig}");
    assert!(webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &combined, now));
    assert!(webhook_signature_ok(ALT_SECRET, id, &now.to_string(), body, &combined, now));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, "v2,AAAA v1,notbase64", now));
    // Header edge cases.
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, "", &now.to_string(), body, &sig, now));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, "bad id", &now.to_string(), body, &sig, now));
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, "notanint", body, &sig, now));
    let too_many = vec![sig.as_str(); 17].join(" ");
    assert!(!webhook_signature_ok(WEBHOOK_SECRET, id, &now.to_string(), body, &too_many, now));
}

#[test]
fn dodo_config_readiness_mismatches_and_redacted_debug() {
    let base = DodoConfig {
        mode: Some("test".into()),
        api_key: Some(API_KEY.into()),
        webhook_secret: Some(WEBHOOK_SECRET.into()),
        product_monthly: Some(PROD_MONTHLY.into()),
        product_yearly: Some(PROD_YEARLY.into()),
        return_url: None,
        api_url: None,
    };
    assert!(base.ready());
    assert_eq!(base.problem(), None);
    assert_eq!(base.api_base(), "https://test.dodopayments.com");
    assert_eq!(base.return_url(None).as_deref(), Some(super::paddle::DEFAULT_CHECKOUT_URL));
    assert_eq!(base.return_url(Some(CHECKOUT_BASE)).as_deref(), Some(CHECKOUT_BASE));

    let dbg = format!("{base:?}");
    assert!(!dbg.contains(API_KEY), "Debug must redact api_key: {dbg}");
    assert!(!dbg.contains("ZG9kby"), "Debug must redact webhook_secret: {dbg}");
    assert!(dbg.contains("<set>"));

    let client = Dodo::new("https://test.dodopayments.com", API_KEY);
    assert!(!format!("{client:?}").contains(API_KEY));

    let e = DodoError::Refused(422, "buyer@secret.com private error".into());
    assert!(!e.safe().contains("buyer@secret.com"));
    assert!(e.safe().contains("422"));

    assert!(DodoConfig::default().is_unset());
    assert_eq!(DodoConfig::default().missing_vars().len(), 5);

    let live_mismatch = DodoConfig { mode: Some("live".into()), ..base.clone() };
    assert!(live_mismatch.problem().unwrap().contains("DODO_API_KEY"));
    assert_eq!(
        DodoConfig { mode: Some("live".into()), api_key: Some("dodo_live_k".into()), ..base.clone() }.api_base(),
        "https://live.dodopayments.com"
    );

    let test_mismatch = DodoConfig { api_key: Some("dodo_live_k".into()), ..base.clone() };
    assert!(test_mismatch.problem().unwrap().contains("DODO_API_KEY"));

    let bad_b64 = DodoConfig { webhook_secret: Some("whsec_not*base64!".into()), ..base.clone() };
    assert!(bad_b64.problem().unwrap().contains("DODO_WEBHOOK_SECRET"));

    let same_prod = DodoConfig { product_yearly: Some(PROD_MONTHLY.into()), ..base.clone() };
    assert!(!same_prod.ready());

    let bad_ret = DodoConfig { return_url: Some("http://evil.example/ret".into()), ..base.clone() };
    assert!(!bad_ret.ready());

    assert!(dodo_url_ok("https://checkout.dodopayments.com/session/cks_1"));
    assert!(dodo_url_ok("https://customer.dodopayments.com/abc"));
    assert!(dodo_url_ok("https://dodopayments.com/x"));
    assert!(!dodo_url_ok("http://checkout.dodopayments.com/x"));
    assert!(!dodo_url_ok("https://dodopayments.com.evil.com/x"));
    assert!(!dodo_url_ok("https://user:pass@dodopayments.com/x"));
}

#[test]
fn dodo_status_mapping_and_payment_refunds() {
    let now = now_ms();
    let map = |status: &str, next_days: i64, cancel_at_next: bool| {
        dodo::sub_view(&dodo_sub_json("sub_1", status, PROD_MONTHLY, next_days, cancel_at_next, json!({}))).unwrap()
    };

    let active = map("active", 30, false);
    assert_eq!((active.synced.status.as_str(), active.synced.cancel_at_end), ("active", Some(false)));
    assert!(active.synced.current_end.unwrap() > now + 29 * DAY);

    let past_due = map("past_due", 30, false);
    assert_eq!((past_due.synced.status.as_str(), past_due.synced.current_end), ("past_due", None));
    assert!(past_due.fallback_end.unwrap() < now);

    let on_hold = map("on_hold", 30, false);
    assert_eq!((on_hold.synced.status.as_str(), on_hold.synced.current_end), ("halted", None));

    let cancelled = map("cancelled", 10, false);
    assert_eq!((cancelled.synced.status.as_str(), cancelled.synced.cancel_at_end), ("cancelled", Some(true)));
    assert!(cancelled.synced.current_end.unwrap() > now + 9 * DAY);
    assert!(access::is_pro(
        &access::SubState {
            status: cancelled.synced.status.clone(),
            current_end: cancelled.synced.current_end,
            cancel_at_end: true,
            refunded: false,
        },
        now,
    ));
    assert!(!access::is_pro(
        &access::SubState {
            status: cancelled.synced.status.clone(),
            current_end: cancelled.synced.current_end,
            cancel_at_end: true,
            refunded: false,
        },
        cancelled.synced.current_end.unwrap() + 1,
    ));

    let pending = map("pending", 30, false);
    assert_eq!((pending.synced.status.as_str(), pending.synced.current_end), ("created", None));
    assert!(!access::PAID.contains(&pending.synced.status.as_str()), "pending Dodo must not grant Pro");

    let expired = map("expired", 30, true);
    assert_eq!(expired.synced.status, "expired");
    let failed = map("failed", 30, false);
    assert_eq!(failed.synced.status, "expired");

    // Partial vs full refund aggregation
    let p_partial = json!({
        "total_amount": 1300,
        "refund_status": "partial",
        "refunds": [
            { "refund_id": "rf_1", "status": "succeeded", "amount": 500 },
            { "refund_id": "rf_2", "status": "pending", "amount": 800 },
            { "refund_id": "rf_3", "status": "failed", "amount": 800 },
        ]
    });
    let (full, rows) = dodo::payment_refunds(&p_partial, 1300);
    assert!(!full, "pending and failed refunds don't add up to full");
    assert_eq!(rows.len(), 3);

    let p_multi_full = json!({
        "total_amount": 1300,
        "refund_status": "partial",
        "refunds": [
            { "refund_id": "rf_1", "status": "succeeded", "amount": 500 },
            { "refund_id": "rf_2", "status": "succeeded", "amount": 800 },
        ]
    });
    assert!(dodo::payment_refunds(&p_multi_full, 1300).0);

    let p_flag_full = json!({ "total_amount": 1300, "refund_status": "full", "refunds": [] });
    assert!(dodo::payment_refunds(&p_flag_full, 1300).0);
}

#[test]
fn recommended_gateway_priority_table() {
    let cases = [
        (Some("IN"), true, true, true, Some("razorpay")),
        (Some("IN"), false, true, true, Some("dodo")),
        (Some("IN"), false, true, false, Some("paddle")),
        (Some("US"), true, true, true, Some("dodo")),
        (Some("US"), true, true, false, Some("paddle")),
        (Some("US"), true, false, false, Some("razorpay")),
        (None, true, true, true, Some("dodo")),
        (None, true, true, false, Some("paddle")),
        (None, false, false, true, Some("dodo")),
        (None, false, false, false, None),
    ];
    for (country, rzp, pdl, dodo_ok, expected) in cases {
        assert_eq!(
            recommended_gateway(country, rzp, pdl, dodo_ok),
            expected,
            "country={country:?} rzp={rzp} pdl={pdl} dodo={dodo_ok}"
        );
    }
}

#[test]
fn migration_v20_keeps_existing_rows_and_adds_dodo_checkouts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("relay.db");
    {
        let mut c = Connection::open(&path).unwrap();
        for m in migrate::MIGRATIONS.iter().filter(|m| m.version <= 19) {
            let tx = c.transaction().unwrap();
            for sql in m.sql {
                tx.execute_batch(sql).unwrap();
            }
            tx.pragma_update(None, "user_version", m.version).unwrap();
            tx.commit().unwrap();
        }
        c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", []).unwrap();
        c.execute(
            "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at, gateway, currency)
             VALUES ('sub_rzp1', 'monthly', 'e', 'active', 1, 1, 'razorpay', 'INR'),
                    ('sub_pdl1', 'yearly', 'e', 'active', 1, 1, 'paddle', 'USD')",
            [],
        )
        .unwrap();
    }
    let db = Db::open(&path).unwrap();
    let version: i64 = db.c().pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
    assert!(version >= 20);
    assert_eq!(version, migrate::latest());
    assert_eq!(db.pro_sub("sub_rzp1").unwrap().unwrap().gateway, "razorpay");
    assert_eq!(db.pro_sub("sub_pdl1").unwrap().unwrap().gateway, "paddle");
    db.add_dodo_checkout(&dodo_store::DodoCheckout {
        checkout_id: "ck_mig_1".into(),
        session_id: "cks_mig_1".into(),
        owner_kind: "install".into(),
        owner_id: "i1".into(),
        plan: "monthly".into(),
        currency: "USD".into(),
        amount: 1300,
        email_hash: "eh".into(),
        status: "ready".into(),
        sub_id: None,
        created_at: now_ms(),
    })
    .unwrap();
    assert_eq!(db.dodo_checkout("ck_mig_1").unwrap().unwrap().session_id, "cks_mig_1");
}

// ── Integration tests: relay routes + FakeDodo ───────────────────────────────────────

#[tokio::test]
async fn prices_advertise_dodo_fixed_usd_without_sales() {
    let w = world().await;
    // Active 50% USD sale should affect Paddle's prices, NOT Dodo's fixed list prices.
    let now = now_ms();
    w.st.db
        .put_sale(&pricing::SaleRow {
            id: "sale_usd".into(),
            name: "Sale".into(),
            headline: "Half off".into(),
            message: None,
            discounts: std::collections::BTreeMap::from([("pro_monthly".into(), 50)]),
            prices: std::collections::BTreeMap::new(),
            starts_at: now - 1000,
            ends_at: Some(now + 60_000),
            stopped_at: None,
            show_countdown: false,
            show_banner: false,
            theme: "violet".into(),
            created_by: "o@x.co".into(),
            updated_by: "o@x.co".into(),
            created_at: now - 1000,
            updated_at: now - 1000,
            currencies: vec!["USD".into()],
            prices_by_currency: std::collections::BTreeMap::new(),
        })
        .unwrap();

    let (code, body) = w.get("/v1/pro/prices", None, Some("US")).await;
    assert_eq!(code, 200);
    assert_eq!(body["recommended_gateway"], "dodo");
    let dodo = &body["gateways"]["dodo"];
    assert_eq!(dodo["available"], true);
    assert_eq!(dodo["currency"], "USD");
    assert_eq!(dodo["prices"]["pro_monthly"], 1300);
    assert_eq!(dodo["prices"]["pro_yearly"], 12900);
    assert_eq!(dodo["list_prices"]["pro_monthly"], 1300);
    assert_eq!(dodo["sale"], Value::Null);
    assert_eq!(dodo["env"], "test");
    assert!(dodo.get("client_token").is_none());

    let (code_in, body_in) = w.get("/v1/pro/prices", None, Some("IN")).await;
    assert_eq!(code_in, 200);
    assert_eq!(body_in["recommended_gateway"], "razorpay");
}

#[tokio::test]
async fn checkout_happy_path_code_refused_and_unavailable() {
    let w = world().await;
    let tok = w.install().await;

    // Invalid gateway names all three.
    let (code, bad_gw) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "stripe", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!(code, 422);
    assert_eq!(bad_gw["error"]["code"], "invalid_gateway");
    let msg = bad_gw["error"]["message"].as_str().unwrap();
    assert!(msg.contains("razorpay") && msg.contains("paddle") && msg.contains("dodo"), "{msg}");

    // Discount code refused with 422 code_not_supported (no API call to Dodo).
    w.st.db
        .add_code(&codes::CodeRow {
            code: "SAVE50".into(),
            kind: "discount".into(),
            days: None,
            percent_off: Some(50),
            applies_period: None,
            max_uses: Some(10),
            valid_until: Some(now_ms() + DAY),
            active: true,
            note: None,
            created_by: "owner@x.co".into(),
            created_at: now_ms(),
            used: 0,
        })
        .unwrap();
    let (code, no_disc) = w
        .post(
            "/v1/pro/checkout",
            Some(&tok),
            Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL, "code": "SAVE50" })),
        )
        .await;
    assert_eq!(code, 422);
    assert_eq!(no_disc["error"]["code"], "code_not_supported");
    assert!(no_disc["error"]["hint"].as_str().is_some_and(|h| !h.is_empty()));
    assert!(w.dodo.calls().is_empty());

    // Happy path monthly checkout.
    let (code, ck) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!(code, 201, "{ck}");
    assert_eq!(ck["gateway"], "dodo");
    assert_eq!(ck["currency"], "USD");
    assert_eq!(ck["amount"], 1300);
    assert_eq!(ck["sale"], Value::Null);
    assert!(ck["checkout_url"].as_str().unwrap().starts_with("https://checkout.dodopayments.com/"));
    let ck_id = ck["checkout_id"].as_str().unwrap().to_string();
    let saved = w.st.db.dodo_checkout(&ck_id).unwrap().unwrap();
    assert_eq!((saved.status.as_str(), saved.plan.as_str(), saved.amount), ("ready", "monthly", 1300));
    let reqs = w.dodo.state.lock().unwrap().checkouts.clone();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["product_cart"][0]["product_id"], PROD_MONTHLY);
    assert_eq!(reqs[0]["return_url"], CHECKOUT_BASE);
    assert_eq!(reqs[0]["feature_flags"]["allow_discount_code"], false);
    assert_eq!(reqs[0]["metadata"]["product"], "ferrocast");
    assert_eq!(reqs[0]["metadata"]["checkout_id"], ck_id);

    // An earlier checkout paid while its webhook is still on the way: no second checkout (it
    // could make a second subscription); unpaid, a new one replaces it.
    let sid = saved.session_id.clone();
    w.dodo.state.lock().unwrap().paid_sessions.push(sid.clone());
    let (code, again) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "yearly", "email": EMAIL })))
        .await;
    assert_eq!((code, again["error"]["code"].as_str()), (409, Some("already_pro")), "{again}");
    assert!(w.dodo.calls().iter().any(|c| c == &format!("GET /checkouts/{sid}")));
    assert_eq!(w.dodo.state.lock().unwrap().checkouts.len(), 1, "no new Dodo checkout");
    // The same guard holds when the next try is in rupees.
    let (code, rupees) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "razorpay", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!((code, rupees["error"]["code"].as_str()), (409, Some("already_pro")), "{rupees}");
    w.dodo.state.lock().unwrap().paid_sessions.clear();

    // Dodo returning a non-dodopayments checkout URL is rejected safely.
    w.dodo.state.lock().unwrap().next_checkout_url = Some("https://evil.example/phish".into());
    let (code, bad_url) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "yearly", "email": EMAIL })))
        .await;
    assert_eq!(code, 502, "{bad_url}");

    // Unavailable when Dodo env is missing.
    let (rzp, pdl, dodo_srv) = (FakeRazorpay::start().await, FakePaddle::start().await, FakeDodo::start().await);
    let (b, p) = (rzp_cfg(&rzp, true), pdl_cfg(&pdl));
    let w_off = spawn(rzp, pdl, dodo_srv, b, p, DodoConfig::default()).await;
    let tok_off = w_off.install().await;
    let (code, err) = w_off
        .post("/v1/pro/checkout", Some(&tok_off), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!(code, 503);
    assert_eq!(err["error"]["code"], "dodo_unavailable");
}

#[tokio::test]
async fn webhook_security_and_duplicate_idempotency() {
    let w = world().await;
    let raw = br#"{"business_id":"b","type":"subscription.active","data":{"subscription_id":"sub_1","product_id":"pdt_ferrocast_monthly"}}"#;
    let now = now_s();
    let valid_sig = sign_webhook(WEBHOOK_SECRET, "msg_1", now, raw);

    // Invalid, missing, expired signatures -> 401 and zero API calls.
    let (c, _) = w.webhook("msg_1", now, "v1,bad", raw).await;
    assert_eq!(c, 401);
    let (c, _) = w.webhook("msg_1", now - 301, &sign_webhook(WEBHOOK_SECRET, "msg_1", now - 301, raw), raw).await;
    assert_eq!(c, 401);
    let (c, _) = w.webhook("", now, &valid_sig, raw).await;
    assert_eq!(c, 401);
    assert!(w.dodo.calls().is_empty());

    // Bad JSON with valid signature -> 400.
    let bad_json = b"not-json";
    let bad_sig = sign_webhook(WEBHOOK_SECRET, "msg_bad_json", now, bad_json);
    let (c, err) = w.webhook("msg_bad_json", now, &bad_sig, bad_json).await;
    assert_eq!(c, 400);
    assert_eq!(err["error"]["code"], "bad_json");

    // Rotated multi-sig succeeds + duplicate webhook-id is processed only once.
    let tok = w.install().await;
    let (_, _ck) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    let meta = w.dodo.state.lock().unwrap().checkouts[0]["metadata"].clone();
    w.dodo.put_sub(dodo_sub_json("sub_dodo_rot", "active", PROD_MONTHLY, 30, false, meta.clone()));
    w.dodo.clear_calls();

    let payload = serde_json::to_vec(&json!({
        "business_id": "b",
        "type": "subscription.active",
        "timestamp": ts_offset_s(0),
        "data": { "subscription_id": "sub_dodo_rot", "product_id": PROD_MONTHLY, "metadata": meta },
    }))
    .unwrap();
    let rotated_sig = format!(
        "{} {}",
        sign_webhook(ALT_SECRET, "msg_rot_1", now, &payload),
        sign_webhook(WEBHOOK_SECRET, "msg_rot_1", now, &payload)
    );
    let (c1, b1) = w.webhook("msg_rot_1", now, &rotated_sig, &payload).await;
    assert_eq!((c1, b1["status"].as_str()), (200, Some("ok")));
    assert_eq!(w.dodo.calls(), vec!["GET /subscriptions/sub_dodo_rot"]);

    let (c2, b2) = w.webhook("msg_rot_1", now, &rotated_sig, &payload).await;
    assert_eq!((c2, b2["status"].as_str()), (200, Some("duplicate")));
    assert_eq!(w.dodo.calls().len(), 1, "duplicate webhook must not call Dodo API again");
}

#[tokio::test]
async fn foreign_product_events_are_ignored_before_any_api_call() {
    let w = world().await;
    w.dodo.clear_calls();

    let events = [
        ("msg_f1", "subscription.active", json!({ "subscription_id": "sub_tx_1", "product_id": PROD_FOREIGN })),
        (
            "msg_f2",
            "payment.succeeded",
            json!({ "payment_id": "pay_tx_1", "subscription_id": "sub_tx_1", "product_id": PROD_FOREIGN, "total_amount": 900 }),
        ),
        (
            "msg_f3",
            "payment.succeeded",
            json!({ "payment_id": "pay_tx_2", "product_cart": [{ "product_id": PROD_FOREIGN, "quantity": 1 }], "total_amount": 900 }),
        ),
        (
            "msg_f4",
            "refund.succeeded",
            json!({ "refund_id": "rf_tx_1", "payment_id": "pay_tx_1", "product_id": PROD_FOREIGN }),
        ),
        ("msg_f5", "refund.succeeded", json!({ "refund_id": "rf_tx_2", "payment_id": "pay_tx_unknown" })),
        (
            "msg_f6",
            "dispute.lost",
            json!({ "dispute_id": "dp_tx_1", "payment_id": "pay_tx_1", "product_id": PROD_FOREIGN }),
        ),
        ("msg_f7", "dispute.opened", json!({ "dispute_id": "dp_tx_2", "payment_id": "pay_tx_unknown" })),
    ];
    for (id, ty, data) in events {
        let (code, body) = w.signed_webhook(id, ty, data).await;
        assert_eq!(code, 200, "{id} {ty}");
        assert_eq!(body["status"], "ignored", "{id} {ty}");
    }
    assert!(w.dodo.calls().is_empty(), "foreign events called Dodo API: {:?}", w.dodo.calls());
}

#[tokio::test]
async fn subscription_lifecycle_statuses_cancel_portal_and_payment_dedupe() {
    let w = world().await;
    let tok = w.install().await;
    let install_id = tok.split('.').next().unwrap().to_string();

    // Start checkout -> payment + subscription.active turns Pro ON.
    let (code, ck) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!(code, 201);
    let ck_id = ck["checkout_id"].as_str().unwrap().to_string();
    let meta = w.dodo.state.lock().unwrap().checkouts[0]["metadata"].clone();
    let sub_id = "sub_dodo_life1";

    // First pending webhook must NOT grant Pro.
    w.dodo.put_sub(dodo_sub_json(sub_id, "pending", PROD_MONTHLY, 30, false, meta.clone()));
    let (c, _) = w
        .signed_webhook(
            "m_pend",
            "subscription.updated",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY, "metadata": meta }),
        )
        .await;
    assert_eq!(c, 200);
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    // Active -> Pro ON, checkout completed, cross-gateway checkout blocked.
    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_MONTHLY, 30, false, meta.clone()));
    let (c, _) = w
        .signed_webhook(
            "m_act",
            "subscription.active",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY, "metadata": meta }),
        )
        .await;
    assert_eq!(c, 200);
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);
    assert_eq!(w.st.db.dodo_checkout(&ck_id).unwrap().unwrap().status, "completed");
    let (c, dbl) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "paddle", "plan": "monthly", "email": EMAIL })))
        .await;
    assert_eq!(c, 409);
    assert_eq!(dbl["error"]["code"], "already_pro");

    // payment.succeeded + duplicate payment_id via different webhook-id only inserts once.
    let pay_payload = json!({
        "payment_id": "pay_dodo_1",
        "subscription_id": sub_id,
        "status": "succeeded",
        "total_amount": 1300,
        "tax": 0,
        "currency": "USD",
        "product_cart": [{ "product_id": PROD_MONTHLY, "quantity": 1 }],
        "metadata": meta,
    });
    assert_eq!(w.signed_webhook("m_pay1", "payment.succeeded", pay_payload.clone()).await.0, 200);
    assert_eq!(w.signed_webhook("m_pay1_retry_diff_id", "payment.succeeded", pay_payload).await.0, 200);
    let pay_count: i64 =
        w.st.db.c().query_row("SELECT COUNT(*) FROM pro_payments WHERE sub_id = ?1", [sub_id], |r| r.get(0)).unwrap();
    assert_eq!(pay_count, 1);

    // Renewal extends current_end + adds pay_dodo_2.
    let end_before = w.st.db.pro_sub(sub_id).unwrap().unwrap().current_end.unwrap();
    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_MONTHLY, 60, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_ren",
            "subscription.renewed",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(
        w.signed_webhook(
            "m_pay2",
            "payment.succeeded",
            json!({ "payment_id": "pay_dodo_2", "subscription_id": sub_id, "status": "succeeded", "total_amount": 1300, "currency": "USD" })
        )
        .await
        .0,
        200
    );
    let end_after_renew = w.st.db.pro_sub(sub_id).unwrap().unwrap().current_end.unwrap();
    assert!(end_after_renew > end_before + 25 * DAY);

    // past_due preserves current_end (never pushes out end date) and keeps Pro access.
    w.dodo.put_sub(dodo_sub_json(sub_id, "past_due", PROD_MONTHLY, 90, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_pd",
            "subscription.past_due",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    let sub_pd = w.st.db.pro_sub(sub_id).unwrap().unwrap();
    assert_eq!((sub_pd.status.as_str(), sub_pd.current_end), ("past_due", Some(end_after_renew)));
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);

    // on_hold -> halted -> Pro OFF.
    w.dodo.put_sub(dodo_sub_json(sub_id, "on_hold", PROD_MONTHLY, 90, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_hold",
            "subscription.on_hold",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.st.db.pro_sub(sub_id).unwrap().unwrap().status, "halted");
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    // paused / unpaused handled cleanly.
    w.dodo.put_sub(dodo_sub_json(sub_id, "paused", PROD_MONTHLY, 90, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_pause",
            "subscription.paused",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.st.db.pro_sub(sub_id).unwrap().unwrap().status, "paused");
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    // Back to active -> manage link + cancel + status?refresh=1 (plan_changed).
    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_MONTHLY, 60, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_act2",
            "subscription.unpaused",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);

    // An install with no account tied to the buyer's email never gets the portal link: Dodo
    // emails it to the buyer instead (the portal shows their details and every subscription).
    let (c, portal) = w.post("/v1/pro/manage-link", Some(&tok), None).await;
    assert_eq!(c, 202, "{portal}");
    assert_eq!((portal["gateway"].as_str(), portal["emailed"].as_bool()), (Some("dodo"), Some(true)));
    assert!(portal["url"].is_null(), "{portal}");
    let portals = w.dodo.state.lock().unwrap().portal_calls.clone();
    assert_eq!(portals.last(), Some(&("cus_test_1".to_string(), CHECKOUT_BASE.to_string())));
    assert_eq!(w.dodo.state.lock().unwrap().portal_emailed.last(), Some(&true));

    // Portal fallback: if customer_id is NULL locally, it re-fetches GET /subscriptions/{id} first.
    w.st.db.c().execute("UPDATE pro_subs SET customer_id = NULL WHERE id = ?1", [sub_id]).unwrap();
    let (c, portal2) = w.post("/v1/pro/manage-link", Some(&tok), None).await;
    assert_eq!((c, portal2["gateway"].as_str()), (202, Some("dodo")), "{portal2}");
    assert_eq!(w.st.db.pro_sub(sub_id).unwrap().unwrap().customer_id.as_deref(), Some("cus_test_1"));

    // Cancelling refuses cleanly when Dodo 422s without leaking message.
    w.dodo.state.lock().unwrap().refuse_cancel = true;
    let (c, err) = w.post("/v1/pro/cancel", Some(&tok), None).await;
    assert_eq!(c, 409);
    assert_eq!(err["error"]["code"], "not_cancellable");
    assert!(!err.to_string().contains("sensitive-secret-detail"));
    w.dodo.state.lock().unwrap().refuse_cancel = false;

    // Cancel schedules cancel_at_next_billing_date: true and keeps Pro until period end.
    let (c, cancelled_status) = w.post("/v1/pro/cancel", Some(&tok), None).await;
    assert_eq!(c, 200);
    assert_eq!(cancelled_status["cancel_at_period_end"], true);
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);

    // Webhook subscription.cancelled keeps access until current_end.
    w.dodo.put_sub(dodo_sub_json(sub_id, "cancelled", PROD_MONTHLY, 20, true, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_can",
            "subscription.cancelled",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);

    // Refresh via status?refresh=1 picks up plan_changed / expired.
    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_YEARLY, 365, false, meta.clone()));
    w.st.db.c().execute("UPDATE pro_subs SET status = 'active' WHERE id = ?1", [sub_id]).unwrap();
    let (c, refreshed) = w.get("/v1/pro/status?refresh=1", Some(&tok), None).await;
    assert_eq!(c, 200);
    assert_eq!(refreshed["plan"], "yearly");

    // Failed -> expired -> Pro OFF.
    w.dodo.put_sub(dodo_sub_json(sub_id, "failed", PROD_YEARLY, 365, false, meta));
    assert_eq!(
        w.signed_webhook(
            "m_fail",
            "subscription.failed",
            json!({ "subscription_id": sub_id, "product_id": PROD_YEARLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);
    assert_eq!(w.st.db.own_pro_sub(&install_id).unwrap().unwrap().status, "expired");
}

#[tokio::test]
async fn transient_fetch_error_returns_5xx_and_retries_cleanly() {
    let w = world().await;
    let tok = w.install().await;
    let (_, _) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    let meta = w.dodo.state.lock().unwrap().checkouts[0]["metadata"].clone();
    w.dodo.put_sub(dodo_sub_json("sub_retry_1", "active", PROD_MONTHLY, 30, false, meta.clone()));
    w.dodo.state.lock().unwrap().fail_get_sub.push_back((503, json!({ "message": "temporary outage" })));

    let data = json!({ "subscription_id": "sub_retry_1", "product_id": PROD_MONTHLY, "metadata": meta });
    let (c, err) = w.signed_webhook("m_retry_1", "subscription.active", data.clone()).await;
    assert_eq!(c, 502, "{err}");
    assert!(!w.st.db.billing_event_seen("dodo:m_retry_1").unwrap(), "failed delivery must stay retryable");
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    let (c2, ok2) = w.signed_webhook("m_retry_1", "subscription.active", data).await;
    assert_eq!((c2, ok2["status"].as_str()), (200, Some("ok")));
    assert!(w.st.db.billing_event_seen("dodo:m_retry_1").unwrap());
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);
}

#[tokio::test]
async fn out_of_order_webhooks_sync_from_fetched_truth() {
    let w = world().await;
    let tok = w.install().await;
    let (_, _) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    let meta = w.dodo.state.lock().unwrap().checkouts[0]["metadata"].clone();
    let sub_id = "sub_ooo_1";

    // payment.succeeded arrives BEFORE subscription.active -> creates sub, links owner, records payment.
    w.dodo.put_sub(dodo_sub_json(sub_id, "on_hold", PROD_MONTHLY, 30, false, meta.clone()));
    let (c, _) = w
        .signed_webhook(
            "m_ooo_pay",
            "payment.succeeded",
            json!({
                "payment_id": "pay_ooo_1",
                "subscription_id": sub_id,
                "status": "succeeded",
                "total_amount": 1300,
                "currency": "USD",
                "product_id": PROD_MONTHLY,
                "metadata": meta,
            }),
        )
        .await;
    assert_eq!(c, 200);
    // Because GET /subscriptions said `on_hold`, stored state matches fetched truth (`halted`), not paid `active`!
    assert_eq!(w.st.db.pro_sub(sub_id).unwrap().unwrap().status, "halted");
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    // Now even an older/stale `subscription.active` event arrives while Dodo says `on_hold`:
    // the relay fetches Dodo and still keeps `halted`; when Dodo switches to `active`, it recovers.
    let (c, _) = w
        .signed_webhook(
            "m_ooo_stale_act",
            "subscription.active",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY }),
        )
        .await;
    assert_eq!(c, 200);
    assert_eq!(w.st.db.pro_sub(sub_id).unwrap().unwrap().status, "halted");

    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_MONTHLY, 30, false, meta));
    assert_eq!(
        w.signed_webhook(
            "m_ooo_real_act",
            "subscription.updated",
            json!({ "subscription_id": sub_id, "product_id": PROD_MONTHLY })
        )
        .await
        .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);
}

#[tokio::test]
async fn partial_and_full_refunds_disputes_restore_web_account_and_reconcile() {
    let w = world().await;
    let tok = w.install().await;
    let (_, _) = w
        .post("/v1/pro/checkout", Some(&tok), Some(json!({ "gateway": "dodo", "plan": "monthly", "email": EMAIL })))
        .await;
    let meta = w.dodo.state.lock().unwrap().checkouts[0]["metadata"].clone();
    let sub_id = "sub_ref_1";
    let pay_id = "pay_ref_1";
    w.dodo.put_sub(dodo_sub_json(sub_id, "active", PROD_MONTHLY, 30, false, meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_ref_pay",
            "payment.succeeded",
            json!({ "payment_id": pay_id, "subscription_id": sub_id, "status": "succeeded", "total_amount": 1300, "currency": "USD", "product_id": PROD_MONTHLY, "metadata": meta })
        )
        .await
        .0,
        200
    );

    // dispute.opened logs and keeps Pro active.
    assert_eq!(
        w.signed_webhook("m_disp_open", "dispute.opened", json!({ "dispute_id": "dp_1", "payment_id": pay_id }))
            .await
            .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);

    // First partial refund ($5 of $13) + pending $8 -> Pro stays ON.
    w.dodo.put_payment(json!({
        "payment_id": pay_id,
        "subscription_id": sub_id,
        "status": "succeeded",
        "total_amount": 1300,
        "tax": 0,
        "currency": "USD",
        "refund_status": "partial",
        "refunds": [
            { "refund_id": "rf_a", "status": "succeeded", "amount": 500 },
            { "refund_id": "rf_b", "status": "pending", "amount": 800 },
        ],
    }));
    assert_eq!(
        w.signed_webhook("m_rf_1", "refund.succeeded", json!({ "payment_id": pay_id, "refund_id": "rf_a" })).await.0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 200);
    assert!(w.st.db.pro_sub(sub_id).unwrap().unwrap().refunded_at.is_none());

    // Second partial refund completes the full $13 -> revokes Pro & cancels Dodo subscription NOW!
    w.dodo.put_payment(json!({
        "payment_id": pay_id,
        "subscription_id": sub_id,
        "status": "succeeded",
        "total_amount": 1300,
        "tax": 0,
        "currency": "USD",
        "refund_status": "partial",
        "refunds": [
            { "refund_id": "rf_a", "status": "succeeded", "amount": 500 },
            { "refund_id": "rf_b", "status": "succeeded", "amount": 800 },
        ],
    }));
    w.dodo.clear_calls();
    assert_eq!(
        w.signed_webhook("m_rf_2", "refund.succeeded", json!({ "payment_id": pay_id, "refund_id": "rf_b" })).await.0,
        200
    );
    assert!(w.dodo.calls().contains(&format!("PATCH /subscriptions/{sub_id}")));
    let sub_after = w.st.db.pro_sub(sub_id).unwrap().unwrap();
    assert_eq!(sub_after.status, "cancelled");
    assert!(sub_after.refunded_at.is_some());
    assert_eq!(w.get("/test/pro-only", Some(&tok), None).await.0, 402);

    // Web account checkout, manage-link, cancel + dispute.lost + transient cancel failure retried by reconcile().
    let (aid, web_tok, csrf) = w.web_account(EMAIL).await;
    let (c, ack) =
        w.web_post("/r/v1/pro/checkout", &web_tok, &csrf, Some(json!({ "gateway": "dodo", "plan": "yearly" }))).await;
    assert_eq!(c, 201, "{ack}");
    let ac_meta = w.dodo.state.lock().unwrap().checkouts.last().unwrap()["metadata"].clone();
    assert_eq!((ac_meta["owner_kind"].as_str(), ac_meta["owner_id"].as_str()), (Some("account"), Some(aid.as_str())));

    let sub2 = "sub_disp_2";
    let pay2 = "pay_disp_2";
    w.dodo.put_sub(dodo_sub_json(sub2, "active", PROD_YEARLY, 365, false, ac_meta.clone()));
    assert_eq!(
        w.signed_webhook(
            "m_ac_act",
            "subscription.active",
            json!({ "subscription_id": sub2, "product_id": PROD_YEARLY, "metadata": ac_meta })
        )
        .await
        .0,
        200
    );
    let (c, ac_portal) = w.web_post("/r/v1/pro/manage-link", &web_tok, &csrf, None).await;
    assert_eq!((c, ac_portal["gateway"].as_str()), (201, Some("dodo")), "{ac_portal}");
    assert!(ac_portal["url"].as_str().is_some_and(|u| u.starts_with("https://")), "{ac_portal}");
    assert_eq!(w.dodo.state.lock().unwrap().portal_emailed.last(), Some(&false), "signed in with the paying email");
    let (c, ac_cancel) = w.web_post("/r/v1/pro/cancel", &web_tok, &csrf, None).await;
    assert_eq!((c, ac_cancel["cancel_at_period_end"].as_bool()), (200, Some(true)), "{ac_cancel}");

    w.dodo.put_payment(json!({
        "payment_id": pay2,
        "subscription_id": sub2,
        "status": "succeeded",
        "total_amount": 12900,
        "tax": 0,
        "currency": "USD",
        "refund_status": null,
        "refunds": [],
        "product_id": PROD_YEARLY,
        "metadata": ac_meta,
    }));
    // Fail cancel_now once during dispute.lost -> 502, event NOT marked processed, yet Pro IS revoked locally!
    w.dodo.state.lock().unwrap().fail_cancel.push_back((503, json!({ "message": "down" })));
    let (c, _) = w
        .signed_webhook(
            "m_disp_lost",
            "dispute.lost",
            json!({ "dispute_id": "dp_2", "payment_id": pay2, "product_id": PROD_YEARLY, "metadata": ac_meta }),
        )
        .await;
    assert_eq!(c, 502);
    assert!(!w.st.db.billing_event_seen("dodo:m_disp_lost").unwrap());
    assert!(w.st.db.pro_sub(sub2).unwrap().unwrap().refunded_at.is_some());

    // reconcile() picks up the locally refunded open Dodo sub and completes upstream cancellation.
    reconcile(&w.st).await;
    assert_eq!(w.st.db.pro_sub(sub2).unwrap().unwrap().status, "cancelled");

    // Restore from rebuilt DB on a fresh install: 429 rate-limit yields 502 (not 404).
    let tok2 = w.install().await;
    let tok3 = w.install().await;
    let sub3 = "sub_restore_3";
    let hash = email_hash(EMAIL_KEY, EMAIL);
    w.dodo.put_sub(dodo_sub_json(
        sub3,
        "active",
        PROD_MONTHLY,
        30,
        false,
        json!({ "product": "ferrocast", "plan": "monthly", "email_hash": hash }),
    ));
    w.dodo.state.lock().unwrap().fail_get_sub.push_back((429, json!({ "message": "rate limited" })));
    let (c, _) = w.post("/v1/pro/restore", Some(&tok2), Some(json!({ "subscription_id": sub3, "email": EMAIL }))).await;
    assert_eq!(c, 502, "429 from Dodo must surface as retryable 502, not not_found");

    let (c, _) = w
        .post("/v1/pro/restore", Some(&tok2), Some(json!({ "subscription_id": sub3, "email": "wrong@example.com" })))
        .await;
    assert_eq!(c, 404);
    let (c, res) =
        w.post("/v1/pro/restore", Some(&tok2), Some(json!({ "subscription_id": sub3, "email": EMAIL }))).await;
    assert_eq!(c, 200, "{res}");
    assert_eq!(res["gateway"], "dodo");
    assert_eq!(w.get("/test/pro-only", Some(&tok2), None).await.0, 200);

    // Restored sub (no pro_payments rows locally) still revokes on a refund payload with only payment_id.
    let pay3 = "pay_restore_3";
    w.dodo.put_payment(json!({
        "payment_id": pay3,
        "subscription_id": sub3,
        "status": "succeeded",
        "total_amount": 1300,
        "tax": 0,
        "currency": "USD",
        "refund_status": "full",
        "refunds": [{ "refund_id": "rf_rest_3", "status": "succeeded", "amount": 1300 }],
    }));
    assert_eq!(
        w.signed_webhook("m_rf_restored", "refund.succeeded", json!({ "refund_id": "rf_rest_3", "payment_id": pay3 }))
            .await
            .0,
        200
    );
    assert_eq!(w.get("/test/pro-only", Some(&tok2), None).await.0, 402);

    // Subsequent restore on another install uses local DB row.
    let (c, _) = w.post("/v1/pro/restore", Some(&tok3), Some(json!({ "subscription_id": sub3, "email": EMAIL }))).await;
    assert_eq!(c, 200);
    assert_eq!(w.get("/test/pro-only", Some(&tok3), None).await.0, 402);
}
