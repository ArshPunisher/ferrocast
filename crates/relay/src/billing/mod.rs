//! Ferrocast Pro billing through Razorpay Subscriptions (ARCHITECTURE.md §6, API.md §8).
//!
//! Identity is the relay install the desktop already has (`Bearer <install>.<secret>`):
//! no Ferrocast account, no password, no email login. Checkout makes a Razorpay
//! subscription for that install; Razorpay's own page takes the money. The email given at
//! checkout is kept only as a keyed hash (HMAC with the server's `PRO_EMAIL_KEY`), so the same person can move Pro to a new
//! install later (`/v1/pro/restore` with the subscription id from Razorpay's email).
//!
//! Razorpay owns the money; the relay owns access. Every change (webhook, refresh, cancel,
//! the daily re-check) re-reads the subscription from Razorpay and copies that, so a
//! duplicate, forged-looking or out-of-order event can't leave access wrong. Webhooks
//! are verified on the raw body (HMAC-SHA256, constant time) and handled once per event id.
//!
//! One Razorpay account (one key pair, one webhook stream) serves several of the owner's
//! products, so events for subscriptions and payments that aren't Ferrocast Pro's are
//! answered 200 and ignored, without calling Razorpay.
//!
//! Outside India, Pro is billed by Paddle Billing instead (`paddle`, `paddle_flow`): the same
//! shape, in US dollars, with Paddle as merchant of record. Each subscription says which
//! gateway it belongs to (`pro_subs.gateway`); both Razorpay's and Paddle's ids start `sub_`,
//! so nothing here tells them apart by the id. One person never pays on both: checkout
//! refuses (`already_pro`) while either gateway has a subscription or a payment under way.
//!
//! `PRO_SALES_OPEN` is off by default: checkout answers 409 until Pro's features exist.

pub mod access;
pub(crate) mod carry;
pub mod codes;
pub mod comp;
pub mod dodo;
pub(crate) mod dodo_flow;
pub mod dodo_store;
pub(crate) mod gate;
pub mod paddle;
pub(crate) mod paddle_flow;
pub mod paddle_store;
mod pages;
pub mod pricing;
pub mod razorpay;
pub mod store;

pub(crate) use pages::date;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use access::Plan;
use razorpay::{Razorpay, RzpError};
use store::{Applied, SubRow, Synced};

use crate::{ApiError, AppState, authed, now_ms};

/// Billing's routes: the app's Pro calls, the manage page, Razorpay's webhook.
pub(crate) fn routes() -> axum::Router<AppState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/v1/pro/status", get(status))
        .route("/v1/pro/checkout", post(checkout))
        .route("/v1/pro/cancel", post(cancel))
        .route("/v1/pro/manage-link", post(manage_link))
        .route("/v1/pro/restore", post(restore))
        .route("/v1/pro/redeem", post(redeem))
        .route("/v1/pro/prices", get(public_prices).options(prices_preflight))
        .route("/pro/manage/{token}", get(manage_page))
        .route("/pro/manage/{token}/cancel", post(manage_cancel))
        .route("/billing/razorpay/webhook", post(webhook))
        .route("/billing/paddle/webhook", post(paddle_flow::webhook))
        .route("/billing/dodo/webhook", post(dodo_flow::webhook))
}

/// `notes.product` on every plan and subscription Pro makes, to tell them apart from the
/// other products on the same Razorpay account.
pub const PRODUCT: &str = "ferrocast-pro";
/// A checkout link Razorpay stops accepting after this long.
pub const CHECKOUT_EXPIRES_S: i64 = 2 * 86_400;
/// How long a manage-page link works.
pub const MANAGE_LINK_MS: i64 = 30 * 60_000;
/// Refunds are re-checked daily for payments this recent.
pub const REFUND_RECHECK_MS: i64 = 60 * 86_400_000;

/// Billing settings, read from the environment at start (`deploy/razorpay-keys.sh` writes
/// them on the server). Debug output never shows the secrets.
#[derive(Clone)]
pub struct BillingConfig {
    pub key_id: Option<String>,
    pub key_secret: Option<String>,
    pub webhook_secret: Option<String>,
    /// Keys the email hash, so a leaked database or Razorpay notes can't be matched
    /// against a list of addresses. Made once by razorpay-keys.sh and never changed.
    pub email_key: Option<String>,
    pub plan_monthly: Option<String>,
    pub plan_yearly: Option<String>,
    /// Razorpay's API base, `https://api.razorpay.com/v1` (tests point it at a fake).
    pub api_url: String,
    /// `PRO_SALES_OPEN`: false until Pro's features exist.
    pub sales_open: bool,
}

impl Default for BillingConfig {
    fn default() -> Self {
        BillingConfig {
            key_id: None,
            key_secret: None,
            webhook_secret: None,
            email_key: None,
            plan_monthly: None,
            plan_yearly: None,
            api_url: "https://api.razorpay.com/v1".into(),
            sales_open: false,
        }
    }
}

impl std::fmt::Debug for BillingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BillingConfig")
            .field("key_id", &self.key_id)
            .field("key_secret", &self.key_secret.as_ref().map(|_| "<set>"))
            .field("webhook_secret", &self.webhook_secret.as_ref().map(|_| "<set>"))
            .field("email_key", &self.email_key.as_ref().map(|_| "<set>"))
            .field("plan_monthly", &self.plan_monthly)
            .field("plan_yearly", &self.plan_yearly)
            .field("api_url", &self.api_url)
            .field("sales_open", &self.sales_open)
            .finish()
    }
}

impl BillingConfig {
    pub fn from_env() -> BillingConfig {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        BillingConfig {
            key_id: env("RAZORPAY_KEY_ID"),
            key_secret: env("RAZORPAY_KEY_SECRET"),
            webhook_secret: env("RAZORPAY_WEBHOOK_SECRET"),
            email_key: env("PRO_EMAIL_KEY").filter(|k| k.len() >= 32),
            plan_monthly: env("RAZORPAY_PLAN_MONTHLY"),
            plan_yearly: env("RAZORPAY_PLAN_YEARLY"),
            api_url: env("RAZORPAY_API_URL").unwrap_or_else(|| "https://api.razorpay.com/v1".into()),
            sales_open: env("PRO_SALES_OPEN")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes")),
        }
    }

    /// `test` or `live`, from the key id.
    pub fn mode(&self) -> Option<&'static str> {
        let id = self.key_id.as_deref()?;
        if id.starts_with("rzp_live_") {
            Some("live")
        } else if id.starts_with("rzp_test_") {
            Some("test")
        } else {
            None
        }
    }

    fn plan_id(&self, plan: Plan) -> Option<&str> {
        match plan {
            Plan::Monthly => self.plan_monthly.as_deref(),
            Plan::Yearly => self.plan_yearly.as_deref(),
        }
    }
}

/// The longest rate-limit window used (checkout, manage, restore, redeem: one hour).
const LONGEST_WINDOW_MS: i64 = 3_600_000;

/// Tries per (kind, key): when their window opened (ms) and how many.
type Limits = HashMap<(&'static str, String), (i64, u32)>;

/// Billing's in-memory parts: the Razorpay client, plans already checked, rate limits.
#[derive(Debug, Default)]
pub struct Runtime {
    client: OnceLock<Option<Razorpay>>,
    plans_ok: Mutex<HashMap<String, bool>>,
    limits: Mutex<Limits>,
    checkouts: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// One Razorpay plan made at a time, so two checkouts can't make two for one amount.
    plan_lock: tokio::sync::Mutex<()>,
    /// The same for Paddle prices.
    price_lock: tokio::sync::Mutex<()>,
    paddle: OnceLock<Option<paddle::Paddle>>,
    dodo: OnceLock<Option<dodo::Dodo>>,
    dodo_syncs: Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
}

impl Runtime {
    fn keyed_lock(
        map: &Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
        key: &str,
    ) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut m = map.lock().unwrap_or_else(|p| p.into_inner());
        // Locks nobody holds or waits on can go.
        if m.len() > 1_000 {
            m.retain(|_, l| std::sync::Arc::strong_count(l) > 1);
        }
        m.entry(key.to_string()).or_default().clone()
    }

    fn checkout_lock(&self, install: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        Self::keyed_lock(&self.checkouts, install)
    }

    pub(crate) fn dodo_sync_lock(&self, sub_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        Self::keyed_lock(&self.dodo_syncs, sub_id)
    }

    /// Counts one try; `false` once `key` made more than `max` in this `window_ms`.
    pub fn allow(&self, kind: &'static str, key: &str, max: u32, window_ms: i64) -> bool {
        self.allow_at(kind, key, max, window_ms, now_ms())
    }

    fn allow_at(&self, kind: &'static str, key: &str, max: u32, window_ms: i64, now: i64) -> bool {
        let mut m = self.limits.lock().unwrap_or_else(|p| p.into_inner());
        // Windows that ended long ago go, so the map stays small (the longest window is 1 h).
        if m.len() > 10_000 {
            m.retain(|_, (start, _)| now - *start < LONGEST_WINDOW_MS);
        }
        // The window opens at the first try and runs a full `window_ms`, so "one per 10 s" holds
        // across a clock boundary (a fixed bucket would give two tries 2 ms apart).
        let e = m.entry((kind, key.to_string())).or_insert((now, 0));
        if now - e.0 >= window_ms || now < e.0 {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1 <= max
    }
}

fn err(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(status, code, message)
}

/// Cancel and manage are Razorpay's; a test Pro grant has nothing there.
fn comp_refused(what: &str) -> ApiError {
    err(
        StatusCode::CONFLICT,
        "test_grant",
        format!("This install's Pro is an owner's test grant, so there's nothing to {what}."),
    )
    .hint("It ends by itself; the owner can end it early with pro-grant --revoke on the relay.")
}

fn not_set_up() -> ApiError {
    err(StatusCode::SERVICE_UNAVAILABLE, "billing_unavailable", "Ferrocast Pro billing isn't set up on this relay yet.")
        .hint("Nothing to do on your side; try again later.")
}

pub(crate) fn upstream(e: &RzpError) -> ApiError {
    tracing::warn!(error = %e, "Razorpay call failed");
    err(StatusCode::BAD_GATEWAY, "razorpay_unavailable", "Razorpay, our payment provider, didn't answer properly.")
        .hint("Try again in a minute. You haven't been charged for anything that failed.")
}

pub(crate) fn client(st: &AppState) -> Result<&Razorpay, ApiError> {
    st.billing
        .client
        .get_or_init(|| {
            let c = &st.billing_cfg;
            match (&c.key_id, &c.key_secret) {
                (Some(id), Some(secret)) => Some(Razorpay::new(&c.api_url, id, secret)),
                _ => None,
            }
        })
        .as_ref()
        .ok_or_else(not_set_up)
}

/// The email is kept only as this hash: hex HMAC-SHA256 of the trimmed, lowercased
/// address, keyed with `PRO_EMAIL_KEY` (never sent anywhere by the relay).
pub fn email_hash(key: &str, email: &str) -> String {
    use hmac::{Hmac, Mac};
    let Ok(mut mac) = Hmac::<rsa::sha2::Sha256>::new_from_slice(key.as_bytes()) else { return String::new() };
    mac.update(email.trim().to_lowercase().as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn email_key(st: &AppState) -> Result<&str, ApiError> {
    st.billing_cfg.email_key.as_deref().filter(|k| !k.is_empty()).ok_or_else(not_set_up)
}

/// A plain check, not RFC 5322: one `@`, something on both sides, a dot in the domain,
/// no spaces or control characters, at most 254 bytes.
pub fn valid_email(email: &str) -> bool {
    let e = email.trim();
    let Some((local, domain)) = e.split_once('@') else { return false };
    (3..=254).contains(&e.len())
        && !local.is_empty()
        && local.len() <= 64
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !e.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn ms(v: &Value) -> Option<i64> {
    v.as_i64().filter(|s| *s > 0).map(|s| s.saturating_mul(1000))
}

/// Razorpay's subscription entity → what the relay keeps.
fn synced(v: &Value, cancel_at_end: Option<bool>) -> Result<Synced, ApiError> {
    let status = v["status"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 32)
        .ok_or_else(|| upstream(&RzpError::BadAnswer))?;
    Ok(Synced { status: status.to_string(), current_end: ms(&v["current_end"]), cancel_at_end })
}

/// Re-reads one subscription from Razorpay and stores it.
async fn refresh(st: &AppState, id: &str) -> Result<Option<SubRow>, ApiError> {
    // Test Pro grants aren't Razorpay's: the relay's copy is the whole truth.
    if comp::is_comp(id) {
        return st.db.pro_sub(id).map_err(ApiError::db);
    }
    if let Some(s) = st.db.pro_sub(id).map_err(ApiError::db)? {
        if s.is_paddle() {
            return paddle_flow::refresh(st, id).await;
        }
        if s.is_dodo() {
            return dodo_flow::refresh(st, id).await;
        }
    }
    let v = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    let s = synced(&v, None)?;
    st.db.sync_pro_sub(None, id, &s).map_err(ApiError::db)?;
    carry::after_sync(st, id).await;
    st.db.pro_sub(id).map_err(ApiError::db)
}

/// Asks Razorpay about a checkout that was let go: a payment (or any state past `created`) is
/// stored like any sync, so Pro follows; still unpaid, it stays released.
async fn recheck_released(st: &AppState, id: &str) -> Result<(), ApiError> {
    let v = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    let s = synced(&v, None)?;
    if s.status == "created" {
        return Ok(());
    }
    st.db.sync_pro_sub(None, id, &s).map_err(ApiError::db)?;
    carry::after_sync(st, id).await;
    Ok(())
}

/// Which Pro features work on this server: built and configured (the dashboard shows a Pro
/// panel only for these). Each feature module answers for itself.
pub(crate) fn features(st: &AppState) -> Value {
    json!({
        "cloud_bot": crate::bot::available(st),
        "remote": crate::remote::available(st),
        "tts": crate::tts::available(st),
        "discord": crate::discord::available(st),
        "backups": crate::backups::available(st),
        "tip_brand": crate::tips::brand_available(st),
        // Needs nothing set up; an older relay leaves it out and the app hides the Menu.
        "tip_menu": true,
        // Creator Page parts on the tip page (live indicator, schedule, sponsorships, links).
        "creator_page": true,
        // The producer's page and its calls go through the remote server.
        "producer_seat": crate::remote::available(st),
        "history": crate::history::available(st),
        "weekly_email": crate::mail::available(st),
        "tip_domain": crate::tips::domain_available(st),
        "smart": crate::smart::available(st),
    })
}

/// The subscription's counters, `{ name: { used, limit, period, reset_at } }`.
fn quotas(st: &AppState, sub: &str) -> Value {
    let all = [
        crate::bot::QUOTAS,
        crate::remote::QUOTAS,
        crate::tts::QUOTAS,
        crate::discord::QUOTAS,
        crate::backups::QUOTAS,
        crate::tips::QUOTAS,
        crate::history::QUOTAS,
        crate::mail::QUOTAS,
        crate::smart::QUOTAS,
    ];
    let mut m = serde_json::Map::new();
    for l in all.into_iter().flatten() {
        match st.db.usage(sub, l) {
            Ok(u) => {
                m.insert(l.name.to_string(), json!(u));
            }
            Err(e) => tracing::warn!(error = %e, quota = l.name, "couldn't read a quota"),
        }
    }
    Value::Object(m)
}

/// The status the app is told: a released checkout (let go unpaid) is `cancelled` to it.
pub(crate) fn public_status(status: &str) -> &str {
    if status == "released" { "cancelled" } else { status }
}

/// What the app and the manage page show.
fn view(st: &AppState, sub: Option<&SubRow>) -> Value {
    let now = now_ms();
    let p = pricing::public_prices(&st.db, now).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "couldn't read Pro's prices; showing the defaults");
        json!({ "prices": { "currency": "INR", "monthly": Plan::Monthly.amount_paise(),
                            "yearly": Plan::Yearly.amount_paise() }, "list_prices": null, "sale": null })
    });
    let (prices, list_prices, sale) = (p["prices"].clone(), p["list_prices"].clone(), p["sale"].clone());
    let Some(s) = sub else {
        return json!({ "pro": false, "status": "none", "plan": null, "subscription_id": null, "current_end": null,
                       "gateway": null, "currency": null,
                       "access_until": null, "cancel_at_period_end": false, "refunded": false, "installs": 0,
                       "sales_open": st.billing_cfg.sales_open, "prices": prices, "list_prices": list_prices,
                       "sale": sale, "checked_at": now, "features": features(st), "quotas": {} });
    };
    let a = s.access();
    json!({
        "pro": access::is_pro(&a, now),
        "status": public_status(&s.status),
        "plan": s.plan,
        "subscription_id": s.id,
        "gateway": s.gateway,
        "currency": s.currency,
        "current_end": s.current_end,
        "access_until": access::access_until(&a),
        "cancel_at_period_end": s.cancel_at_end,
        "refunded": s.refunded_at.is_some(),
        "installs": st.db.pro_installs(&s.id).unwrap_or(0),
        "sales_open": st.billing_cfg.sales_open,
        "prices": prices,
        "list_prices": list_prices,
        "sale": sale,
        "checked_at": now,
        "features": features(st),
        "quotas": quotas(st, &s.id),
    })
}

fn json_body(headers: &HeaderMap, body: &[u8]) -> Result<Value, ApiError> {
    if let Some(ct) = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
        && !ct.trim_start().to_ascii_lowercase().starts_with("application/json")
    {
        return Err(err(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_type", "Send the request as JSON.")
            .hint("Set Content-Type: application/json."));
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| err(StatusCode::BAD_REQUEST, "bad_json", "The request body isn't a JSON object."))
}

#[derive(Debug, Deserialize)]
pub struct StatusQuery {
    refresh: Option<String>,
}

/// The visitor's country from Cloudflare, only when the request really came through our own
/// proxy (the same trust rule as [`crate::client_ip`]). Read in memory to suggest a currency;
/// never stored or logged.
fn country(peer: std::net::SocketAddr, headers: &HeaderMap) -> Option<String> {
    if !crate::is_private(peer.ip()) {
        return None;
    }
    let c = headers.get("cf-ipcountry")?.to_str().ok()?.trim().to_ascii_uppercase();
    (c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphanumeric())).then_some(c)
}

fn razorpay_available(st: &AppState) -> bool {
    st.billing_cfg.key_id.is_some()
        && st.billing_cfg.key_secret.is_some()
        && st.billing_cfg.plan_monthly.is_some()
        && st.billing_cfg.plan_yearly.is_some()
}

/// India pays in rupees through Razorpay; everywhere else prefers Dodo in dollars, then Paddle,
/// then Razorpay. `None` when none are set up.
fn recommended_gateway(country: Option<&str>, razorpay: bool, paddle: bool, dodo: bool) -> Option<&'static str> {
    let order = if country == Some("IN") {
        [("razorpay", razorpay), ("dodo", dodo), ("paddle", paddle)]
    } else {
        [("dodo", dodo), ("paddle", paddle), ("razorpay", razorpay)]
    };
    order.into_iter().find_map(|(name, up)| up.then_some(name))
}

/// Each gateway's catalogue: what the new apps and the website read (`gateways[selected]`).
/// The top-level `prices` stay INR so apps from before Paddle never show dollars as rupees.
fn gateways(st: &AppState, now: i64) -> Value {
    let one = |currency: &str, available: bool| -> Value {
        let p = if available { pricing::public_prices_in(&st.db, now, currency).ok() } else { None };
        match p {
            Some(p) => json!({ "available": true, "currency": currency, "prices": p["prices"],
                               "list_prices": p["list_prices"], "sale": p["sale"] }),
            None => json!({ "available": false, "currency": currency, "prices": null,
                            "list_prices": null, "sale": null }),
        }
    };
    let mut paddle = one("USD", paddle_flow::available(st));
    paddle["env"] = json!(if paddle["available"] == true { st.paddle_cfg.mode() } else { None });
    paddle["client_token"] = if paddle["available"] == true { json!(st.paddle_cfg.client_token) } else { Value::Null };
    let dodo = if dodo_flow::available(st)
        && let Ok(prices) = st.db.list_prices_in("USD")
    {
        json!({
            "available": true,
            "currency": "USD",
            "prices": prices,
            "list_prices": prices,
            "sale": Value::Null,
            "env": st.dodo_cfg.mode_str(),
        })
    } else {
        json!({
            "available": false,
            "currency": "USD",
            "prices": Value::Null,
            "list_prices": Value::Null,
            "sale": Value::Null,
            "env": Value::Null,
        })
    };
    json!({ "razorpay": one("INR", razorpay_available(st)), "paddle": paddle, "dodo": dodo })
}

/// Adds `country`, `recommended_gateway` and `gateways` to an answer.
fn with_gateways(st: &AppState, mut v: Value, country: Option<String>, now: i64) -> Value {
    v["recommended_gateway"] = json!(recommended_gateway(
        country.as_deref(),
        razorpay_available(st),
        paddle_flow::available(st),
        dodo_flow::available(st),
    ));
    v["country"] = json!(country);
    v["gateways"] = gateways(st, now);
    v
}

/// `GET /v1/pro/status`: this install's Pro, from the relay's copy; `?refresh=1` asks
/// the gateway first (at most every 10 s per install), e.g. right after checkout.
pub async fn status(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<StatusQuery>,
) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    let mut sub = st.db.pro_sub_for_install(&install).map_err(ApiError::db)?;
    let mut warning = None;
    if q.refresh.as_deref().is_some_and(|r| r == "1" || r == "true") {
        let open = sub.as_ref().is_some_and(|s| access::OPEN.contains(&s.status.as_str()) && s.refunded_at.is_none());
        // A Paddle payment made a moment ago may not have reached the webhook yet.
        let owners = paddle_flow::owners_of_install(&st, &install)?;
        let waiting =
            paddle_flow::api_available(&st) && !st.db.open_paddle_checkouts(&owners).map_err(ApiError::db)?.is_empty();
        if (open || waiting) && st.billing.allow("refresh", &install, 1, 10_000) {
            if waiting {
                match paddle_flow::clear_pending(&st, &owners, false).await {
                    Ok(_) => sub = st.db.pro_sub_for_install(&install).map_err(ApiError::db)?,
                    Err(e) => {
                        tracing::debug!(?e, "status refresh of a Paddle checkout failed");
                        warning = Some("Paddle couldn't be reached just now, so this is the last known state.");
                    }
                }
            }
            if let Some(s) = &sub
                && access::OPEN.contains(&s.status.as_str())
                && s.refunded_at.is_none()
            {
                let gateway = if s.is_paddle() {
                    "Paddle"
                } else if s.is_dodo() {
                    "Dodo"
                } else {
                    "Razorpay"
                };
                match refresh(&st, &s.id).await {
                    Ok(fresh) => sub = fresh,
                    Err(e) => {
                        tracing::debug!(?e, "status refresh failed");
                        warning = Some(match gateway {
                            "Paddle" => "Paddle couldn't be reached just now, so this is the last known state.",
                            "Dodo" => "Dodo couldn't be reached just now, so this is the last known state.",
                            _ => "Razorpay couldn't be reached just now, so this is the last known state.",
                        });
                    }
                }
            }
        }
    }
    let now = now_ms();
    let mut v = with_gateways(&st, view(&st, sub.as_ref()), country(peer, &headers), now);
    if let Some(w) = warning {
        v["warning"] = json!(w);
    }
    Ok(axum::Json(v).into_response())
}

/// `POST /v1/pro/checkout` `{plan: "monthly"|"yearly", email, code?}` → 201 with Razorpay's
/// checkout link for a new subscription, at today's price: the live sale's, or a discount
/// code's when that's lower. The subscription keeps that price on every renewal.
pub async fn checkout(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    checkout_as(&st, Owner::Install(install), peer, &headers, &body).await
}

/// Who a checkout is for: an install (the app, as before; it joins the install's account
/// when it's signed in), or a signed-in account on the web (its verified email, no PC yet).
#[derive(Debug, Clone)]
pub(crate) enum Owner {
    Install(String),
    Account { id: String, email: String },
}

impl Owner {
    /// The key rate limits, the checkout lock and code uses count under.
    fn key(&self) -> String {
        match self {
            Owner::Install(i) => i.clone(),
            Owner::Account { id, .. } => format!("acct:{id}"),
        }
    }
}

/// The key that serializes checkouts for one person: their account's when the install is
/// signed in to one (so the desktop and the website can't both start paying at once), else the
/// install's own.
fn canonical_key(st: &AppState, owner: &Owner) -> Result<String, ApiError> {
    match owner {
        Owner::Install(i) => Ok(st
            .db
            .account_for_install(i, now_ms())
            .map_err(ApiError::db)?
            .map_or_else(|| i.clone(), |a| format!("acct:{a}"))),
        Owner::Account { .. } => Ok(owner.key()),
    }
}

/// Every subscription a new checkout must not sit on top of: the install's own and its
/// account's, whichever gateway they're on.
fn owner_subs(st: &AppState, owner: &Owner) -> Result<Vec<SubRow>, ApiError> {
    let now = now_ms();
    let mut subs: Vec<SubRow> = Vec::new();
    let acct = match owner {
        Owner::Install(i) => {
            subs.extend(st.db.own_pro_sub(i).map_err(ApiError::db)?);
            st.db.account_for_install(i, now).map_err(ApiError::db)?
        }
        Owner::Account { id, .. } => {
            // The PCs signed in to the account are the same person: their own subscriptions
            // (an unpaid or paid checkout started on the desktop) count too.
            for (pc, _, _) in st.db.account_pcs(id, now).map_err(ApiError::db)? {
                subs.extend(st.db.own_pro_sub(&pc).map_err(ApiError::db)?);
            }
            Some(id.clone())
        }
    };
    if let Some(a) = acct {
        subs.extend(st.db.account_subs(&a).map_err(ApiError::db)?);
    }
    subs.sort_by(|a, b| a.id.cmp(&b.id));
    subs.dedup_by(|a, b| a.id == b.id);
    Ok(subs)
}

fn already_pro(message: &'static str, hint: &'static str) -> ApiError {
    err(StatusCode::CONFLICT, "already_pro", message).hint(hint)
}

/// One checkout at a time per person, on either gateway: refuses (409 `already_pro`) when any
/// of their subscriptions, Razorpay's or Paddle's, is in force or paid for, and settles or
/// cancels an earlier unpaid checkout on either gateway first, so that two payable links never
/// exist side by side.
async fn guard_no_double_pro(st: &AppState, owner: &Owner) -> Result<(), ApiError> {
    check_blocking(st, owner)?;
    // An unpaid earlier Razorpay checkout must not stay payable (and invisible) once a new one
    // replaces it: cancel it at Razorpay first.
    for s in owner_subs(st, owner)? {
        if s.status == "created" && s.gateway == store::GATEWAY_RAZORPAY && !comp::is_comp(&s.id) {
            let Ok(rzp) = client(st) else {
                // Removing the credentials doesn't close the checkout at Razorpay: it may still be
                // paid, and the relay can't hear of it. Refuse until it can be asked, but not for
                // good: one nobody could check for a long time is let go here. Reversible by
                // Razorpay's own event for the payment (the daily re-check polls only open ones).
                if s.synced_at < now_ms() - paddle_flow::CHECKOUT_STALE_MS {
                    tracing::warn!(subscription = %s.id, "Razorpay isn't set up and an old unpaid checkout can't be asked; letting it go");
                    // Only if still unpaid: a webhook may have activated it a moment ago.
                    st.db.release_unpaid_rzp_sub(&s.id).map_err(ApiError::db)?;
                    continue;
                }
                tracing::warn!(subscription = %s.id, "an unpaid Razorpay checkout can't be checked: Razorpay isn't set up");
                return Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "billing_unavailable",
                    "An earlier rupee payment link is still open and can't be checked right now.",
                )
                .hint("Try again later. Nothing new was started, and please don't pay the earlier link until then."));
            };
            // Ask Razorpay first: it may have been paid a moment ago (then it's this
            // install's subscription, never cancelled here).
            let now = rzp.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?;
            let mut current = synced(&now, None)?;
            if current.status == "created" {
                let v = match rzp.cancel_subscription(&s.id, false).await {
                    Ok(v) => v,
                    Err(RzpError::Refused(code, _)) if (400..500).contains(&code) => {
                        rzp.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?
                    }
                    Err(e) => return Err(upstream(&e)),
                };
                current = synced(&v, None)?;
            }
            st.db.sync_pro_sub(None, &s.id, &current).map_err(ApiError::db)?;
            if !matches!(current.status.as_str(), "cancelled" | "expired") {
                return Err(already_pro(
                    "Your earlier checkout just went through, so this install has Pro.",
                    "Press Check again in Settings › Pro.",
                ));
            }
        }
    }
    // The same for an unpaid Paddle checkout.
    let owners = match owner {
        Owner::Install(i) => paddle_flow::owners_of_install(st, i)?,
        Owner::Account { id, .. } => paddle_flow::owners_of_account(st, id)?,
    };
    if paddle_flow::clear_pending(st, &owners, true).await? == paddle_flow::Paid::Yes {
        return Err(already_pro(
            "Your earlier checkout just went through, so this install has Pro.",
            "Press Check again in Settings › Pro.",
        ));
    }
    // And a Dodo checkout paid a moment ago whose webhook is still on its way.
    if dodo_flow::earlier_checkout_paid(st, &owners).await? {
        return Err(already_pro(
            "Your earlier checkout was paid, so Pro is turning on.",
            "Wait a minute, then press Check again in Settings › Pro.",
        ));
    }
    // A webhook may have settled a checkout while the steps above waited on a gateway: that
    // checkout is no longer waiting, so only the subscriptions can say so.
    check_blocking(st, owner)
}

/// 409 `already_pro` when one of the person's subscriptions is in force or paid for.
fn check_blocking(st: &AppState, owner: &Owner) -> Result<(), ApiError> {
    for s in owner_subs(st, owner)? {
        let a = s.access();
        if access::BLOCKING.contains(&s.status.as_str()) && s.refunded_at.is_none() {
            return Err(already_pro(
                "This install already has a Ferrocast Pro subscription.",
                "Manage it from Settings › Pro.",
            ));
        }
        if access::is_pro(&a, now_ms()) {
            return Err(already_pro(
                "Your Pro is paid until the end of this period.",
                "You can subscribe again once it ends.",
            ));
        }
    }
    Ok(())
}

/// Which gateway a checkout asks for: `razorpay` (also when not given, for apps from before
/// Paddle) or `paddle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gateway {
    Razorpay,
    Paddle,
    Dodo,
}

/// [`checkout`] for either kind of [`Owner`].
pub(crate) async fn checkout_as(
    st: &AppState,
    owner: Owner,
    peer: std::net::SocketAddr,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Response, ApiError> {
    let st = st.clone();
    let headers = headers.clone();
    let install = owner.key();
    if !st.billing_cfg.sales_open {
        return Err(err(StatusCode::CONFLICT, "pro_not_on_sale", "Ferrocast Pro isn't on sale yet.")
            .hint("Pro launches after version 1. Everything Ferrocast does today is free, and stays free."));
    }
    // Which gateway is asked for decides which one must be set up, before the rest is read.
    let asks_gw = serde_json::from_slice::<Value>(body).ok().and_then(|v| v["gateway"].as_str().map(str::to_string));
    let rzp = match asks_gw.as_deref() {
        Some("paddle") => {
            paddle_flow::client(&st)?;
            None
        }
        Some("dodo") => {
            dodo_flow::checkout_ready(&st)?;
            None
        }
        _ => Some(client(&st)?),
    };
    let b = json_body(&headers, body)?;
    let gateway = match &b["gateway"] {
        Value::Null => Gateway::Razorpay,
        Value::String(g) if g == "razorpay" => Gateway::Razorpay,
        Value::String(g) if g == "paddle" => Gateway::Paddle,
        Value::String(g) if g == "dodo" => Gateway::Dodo,
        _ => {
            return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_gateway", "Pick razorpay, paddle or dodo.")
                .hint("Leave it out to pay in rupees through Razorpay."));
        }
    };
    let Some(plan) = b["plan"].as_str().and_then(Plan::parse) else {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_plan", "Pick the monthly or the yearly plan."));
    };
    let email = match &owner {
        Owner::Account { email, .. } => email.clone(),
        Owner::Install(_) => b["email"].as_str().unwrap_or("").trim().to_string(),
    };
    if !valid_email(&email) {
        let who = match gateway {
            Gateway::Paddle => "Paddle's",
            Gateway::Dodo => "Dodo's",
            Gateway::Razorpay => "Razorpay's",
        };
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_email", "That email address doesn't look right.")
            .hint(format!("Use the email you want {who} receipts at; it also lets you move Pro to a new PC.")));
    }
    if gateway == Gateway::Razorpay && st.billing_cfg.plan_id(plan).is_none() {
        return Err(not_set_up());
    }
    if !st.billing.allow("checkout", &install, 10, 3_600_000) {
        return Err(err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many checkouts started from this install.",
        )
        .hint("Wait an hour, or finish the checkout page you already opened."));
    }
    // A code tried here counts against the same limits as redeeming one, so checkout can't
    // be used to guess codes.
    let raw_code = b["code"].as_str().map(str::trim).filter(|c| !c.is_empty());
    if gateway == Gateway::Dodo && raw_code.is_some() {
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "code_not_supported",
            "Discount codes aren't supported with Dodo checkout.",
        )
        .hint("Pay with Razorpay or Paddle to use a discount code, or remove the code."));
    }
    if raw_code.is_some() && !code_tries_left(&st, &install, peer, &headers) {
        return Err(too_many_codes());
    }
    let code = match raw_code {
        Some(c) => Some(discount_code(&st, c, plan)?),
        None => None,
    };
    // One checkout at a time per person (their account's key when signed in), so two quick
    // clicks, or the desktop and the website together, can't make two subscriptions.
    let lock = st.billing.checkout_lock(&canonical_key(&st, &owner)?);
    let _held = lock.lock().await;
    guard_no_double_pro(&st, &owner).await?;
    if gateway == Gateway::Paddle {
        return paddle_flow::checkout(&st, &owner, &install, plan, &email, code.as_ref()).await;
    }
    if gateway == Gateway::Dodo {
        return dodo_flow::checkout(&st, &owner, plan, &email).await;
    }
    let Some(rzp) = rzp else { return Err(not_set_up()) };
    let now = now_ms();
    let quote = st.db.quote(plan, now, code.as_ref().map(|(c, pct)| (c.as_str(), *pct))).map_err(ApiError::db)?;
    let plan_id = plan_for(&st, rzp, plan, quote.amount).await?;
    check_plan(&st, rzp, plan, quote.amount, &plan_id).await?;
    let hash = email_hash(email_key(&st)?, &email);
    let mut notes = json!({ "product": PRODUCT, "plan": plan.key(), "email_hash": hash,
                            "amount": quote.amount.to_string() });
    match &owner {
        Owner::Install(i) => notes["install"] = json!(i),
        Owner::Account { id, .. } => notes["account"] = json!(id),
    }
    if let Some(c) = &quote.code {
        notes["code"] = json!(c);
    }
    if let Some(s) = &quote.sale {
        notes["sale"] = json!(s);
    }
    let req = json!({
        "plan_id": plan_id,
        "total_count": plan.total_count(),
        "quantity": 1,
        "customer_notify": 1,
        "expire_by": now / 1000 + CHECKOUT_EXPIRES_S,
        "notes": notes,
    });
    let v = rzp.create_subscription(req).await.map_err(|e| upstream(&e))?;
    let id = v["id"].as_str().unwrap_or("");
    let url = v["short_url"].as_str().unwrap_or("");
    if !razorpay::is_id(id, "sub_") || v["plan_id"].as_str() != Some(plan_id.as_str()) || !checkout_url_ok(url) {
        tracing::error!(%id, "Razorpay made a subscription that doesn't match the request");
        return Err(upstream(&RzpError::BadAnswer));
    }
    let status = v["status"].as_str().unwrap_or("created");
    match &owner {
        Owner::Install(i) => {
            st.db.add_pro_sub(id, plan.key(), &hash, status, i).map_err(ApiError::db)?;
            crate::accounts::attach_checkout(&st, i, id);
        }
        Owner::Account { id: acct, .. } => {
            st.db.add_pro_sub_unlinked(id, plan.key(), &hash, status).map_err(ApiError::db)?;
            st.db.account_attach_sub(acct, id, "checkout", now).map_err(ApiError::db)?;
        }
    }
    st.db.put_sub_price(id, &quote, &plan_id, now).map_err(ApiError::db)?;
    if let Some(c) = &quote.code {
        st.db.note_code_use(c, &install, id, now).map_err(ApiError::db)?;
    }
    tracing::info!(subscription = %id, plan = plan.key(), amount = quote.amount, "Pro checkout started");
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({
            "gateway": "razorpay",
            "subscription_id": id,
            "checkout_url": url,
            "key_id": st.billing_cfg.key_id,
            "plan": plan.key(),
            "amount": quote.amount,
            "list_amount": quote.list,
            "currency": "INR",
            "sale": quote.sale,
            "code": quote.code,
            "code_applied": code.is_some() && quote.code.is_some(),
        })),
    )
        .into_response())
}

/// Razorpay's hosted checkout links live on rzp.io or razorpay.com.
fn checkout_url_ok(u: &str) -> bool {
    url::Url::parse(u).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.host_str().is_some_and(|h| h == "rzp.io" || h == "razorpay.com" || h.ends_with(".razorpay.com"))
    })
}

/// The Razorpay plan that charges `amount` for `plan`: the configured one when it really is
/// that price, else one the relay made before, else a new one (Razorpay's Plans API, free).
///
/// The configured plan (`RAZORPAY_PLAN_*`, made by razorpay-keys.sh) may be an older price
/// than the built-in default (a server set up when Pro cost ₹199 still has ₹199 plans), so
/// it is only used after Razorpay confirms its amount; an older one is skipped, never
/// charged. A configured plan that is wrong in another way (currency, period) is still
/// refused as `billing_misconfigured`.
pub(crate) async fn plan_for(st: &AppState, rzp: &Razorpay, plan: Plan, amount: i64) -> Result<String, ApiError> {
    if amount == plan.amount_paise()
        && let Some(id) = st.billing_cfg.plan_id(plan)
        && configured_plan_is(st, rzp, plan, amount, id).await?
    {
        return Ok(id.to_string());
    }
    if let Some(id) = st.db.rzp_plan(plan, amount).map_err(ApiError::db)? {
        return Ok(id);
    }
    let _one_at_a_time = st.billing.plan_lock.lock().await;
    if let Some(id) = st.db.rzp_plan(plan, amount).map_err(ApiError::db)? {
        return Ok(id);
    }
    if !pricing::amount_ok(amount) {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_amount", "That price can't be charged."));
    }
    let body = json!({
        "period": plan.period(),
        "interval": 1,
        "item": { "name": plan.label(), "amount": amount, "currency": "INR",
                  "description": format!("{} at {}", plan.label(), pages::rupees(amount)) },
        "notes": { "product": PRODUCT, "plan": plan.key(), "amount": amount.to_string() },
    });
    let v = rzp.create_plan(body).await.map_err(|e| upstream(&e))?;
    let Some(id) = v["id"].as_str().filter(|id| razorpay::is_id(id, "plan_")) else {
        return Err(upstream(&RzpError::BadAnswer));
    };
    st.db.put_rzp_plan(plan, amount, id, now_ms()).map_err(ApiError::db)?;
    tracing::info!(plan = plan.key(), amount, %id, "made a Razorpay plan for a new Pro price");
    Ok(st.db.rzp_plan(plan, amount).map_err(ApiError::db)?.unwrap_or_else(|| id.to_string()))
}

fn misconfigured(plan: Plan, id: &str) -> ApiError {
    tracing::error!(plan = plan.key(), %id, "the configured Razorpay plan doesn't match Pro's price; checkout refused");
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        "billing_misconfigured",
        "Pro checkout is switched off while we fix a setting.",
    )
    .hint("Nothing was charged. Try again later.")
}

/// Whether Razorpay's plan `v` is INR, the right period and one cycle at a time (what the
/// relay needs of any plan), whatever its amount.
fn plan_shape_ok(v: &Value, plan: Plan) -> bool {
    v.pointer("/item/currency").and_then(Value::as_str) == Some("INR")
        && v["period"].as_str() == Some(plan.period())
        && v["interval"].as_i64() == Some(1)
}

/// The configured plan `id` charges exactly `amount`. `Ok(false)`: it is a valid plan for an
/// older price (so the caller uses another); `Err`: it is wrong in some other way. Checked
/// once per plan id and remembered (a Razorpay plan never changes).
async fn configured_plan_is(
    st: &AppState,
    rzp: &Razorpay,
    plan: Plan,
    amount: i64,
    id: &str,
) -> Result<bool, ApiError> {
    let known = st.billing.plans_ok.lock().unwrap_or_else(|p| p.into_inner()).get(id).copied();
    if let Some(known) = known {
        return Ok(known);
    }
    let v = rzp.fetch_plan(id).await.map_err(|e| upstream(&e))?;
    if !plan_shape_ok(&v, plan) {
        return Err(misconfigured(plan, id));
    }
    let same = v.pointer("/item/amount").and_then(Value::as_i64) == Some(amount)
        && amount < access::MANDATE_NO_OTP_LIMIT_PAISE;
    if !same {
        tracing::warn!(plan = plan.key(), %id, "the configured Razorpay plan is an older price; the relay makes its own plan for today's price");
    }
    st.billing.plans_ok.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_string(), same);
    Ok(same)
}

/// The Razorpay plan must be the price the relay means to charge: same amount, INR, the
/// right period, one cycle at a time. Checked once per plan id.
async fn check_plan(st: &AppState, rzp: &Razorpay, plan: Plan, amount: i64, id: &str) -> Result<(), ApiError> {
    if st.billing.plans_ok.lock().unwrap_or_else(|p| p.into_inner()).get(id) == Some(&true) {
        return Ok(());
    }
    let v = rzp.fetch_plan(id).await.map_err(|e| upstream(&e))?;
    let ok = plan_shape_ok(&v, plan)
        && v.pointer("/item/amount").and_then(Value::as_i64) == Some(amount)
        && amount < access::MANDATE_NO_OTP_LIMIT_PAISE;
    if !ok {
        return Err(misconfigured(plan, id));
    }
    st.billing.plans_ok.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_string(), true);
    Ok(())
}

/// Stops renewing (Pro lasts until the end of the paid period).
async fn cancel_sub(st: &AppState, s: &SubRow) -> Result<SubRow, ApiError> {
    if comp::is_comp(&s.id) {
        return Err(comp_refused("cancel at Razorpay"));
    }
    if !access::BLOCKING.contains(&s.status.as_str()) || s.refunded_at.is_some() {
        return Err(err(StatusCode::NOT_FOUND, "no_subscription", "There's no renewing Pro subscription to cancel."));
    }
    if s.cancel_at_end {
        return Err(err(StatusCode::CONFLICT, "already_cancelled", "Pro is already set to end with this period.")
            .hint("Nothing more to do: it won't renew."));
    }
    if s.is_paddle() {
        return paddle_flow::cancel(st, s).await;
    }
    if s.is_dodo() {
        return dodo_flow::cancel(st, s).await;
    }
    let v = client(st)?.cancel_subscription(&s.id, true).await.map_err(|e| match e {
        RzpError::Refused(code, d) if (400..500).contains(&code) => err(
            StatusCode::CONFLICT,
            "not_cancellable",
            "Razorpay says this subscription can't be cancelled right now.",
        )
        .hint(format!("Razorpay said: {d}")),
        e => upstream(&e),
    })?;
    let synced = synced(&v, Some(true))?;
    st.db.sync_pro_sub(None, &s.id, &synced).map_err(ApiError::db)?;
    tracing::info!(subscription = %s.id, "Pro set to end with the period");
    st.db.pro_sub(&s.id).map_err(ApiError::db)?.ok_or_else(|| ApiError::db(rusqlite::Error::QueryReturnedNoRows))
}

/// `POST /v1/pro/cancel`: stop renewing this install's subscription.
pub async fn cancel(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    let Some(s) = st.db.pro_sub_for_install(&install).map_err(ApiError::db)? else {
        return Err(err(StatusCode::NOT_FOUND, "no_subscription", "This install has no Pro subscription."));
    };
    let s = cancel_sub(&st, &s).await?;
    Ok(axum::Json(view(&st, Some(&s))).into_response())
}

/// A link to manage one subscription: Razorpay's own manage page (valid 30 minutes), or
/// Paddle's customer portal. `key` is what the rate limit counts under.
pub(crate) async fn manage_link_for(
    st: &AppState,
    s: &SubRow,
    key: &str,
    account: Option<&str>,
) -> Result<Response, ApiError> {
    if comp::is_comp(&s.id) {
        return Err(comp_refused("manage at Razorpay"));
    }
    if !st.billing.allow("manage", key, 20, 3_600_000) {
        return Err(err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many manage links. Wait a while."));
    }
    if s.is_paddle() || s.is_dodo() {
        let verified = match (account, email_key(st)) {
            (Some(a), Ok(k)) => st.db.account_emails(a).map_err(ApiError::db)?.iter().any(|e| {
                bool::from(email_hash(k, e).as_bytes().ct_eq(s.email_hash.as_bytes())) && !s.email_hash.is_empty()
            }),
            _ => false,
        };
        if s.is_dodo() {
            return dodo_flow::portal(st, s, verified).await;
        }
        return paddle_flow::portal(st, s, verified).await;
    }
    let token = crate::random(32);
    let expires = now_ms() + MANAGE_LINK_MS;
    st.db.put_pro_manage(&crate::hash(&token), &s.id, expires).map_err(ApiError::db)?;
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({ "url": format!("{}/pro/manage/{token}", st.cfg.public_url), "gateway": "razorpay",
                           "expires_at": expires })),
    )
        .into_response())
}

fn no_sub_to_manage() -> ApiError {
    err(StatusCode::NOT_FOUND, "no_subscription", "This install has no Pro subscription to manage.")
        .hint("Buy Pro, or restore it with your subscription id, in Settings › Pro.")
}

/// `POST /v1/pro/manage-link` → a link to manage billing: Razorpay's page (valid 30 minutes) or
/// Paddle's customer portal.
pub async fn manage_link(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    let Some(s) = st.db.pro_sub_for_install(&install).map_err(ApiError::db)? else { return Err(no_sub_to_manage()) };
    let account = st.db.account_for_install(&install, now_ms()).map_err(ApiError::db)?;
    manage_link_for(&st, &s, &install, account.as_deref()).await
}

/// The signed-in web account's manage link (`POST /r/v1/pro/manage-link`).
pub(crate) async fn manage_link_account(st: &AppState, account: &str) -> Result<Response, ApiError> {
    let Some(s) = st.db.account_sub(account, now_ms()).map_err(ApiError::db)? else { return Err(no_sub_to_manage()) };
    manage_link_for(st, &s, &format!("acct:{account}"), Some(account)).await
}

/// The signed-in web account stops renewing (`POST /r/v1/pro/cancel`); the answer is the new status.
pub(crate) async fn cancel_account(st: &AppState, account: &str) -> Result<Response, ApiError> {
    let Some(s) = st.db.account_sub(account, now_ms()).map_err(ApiError::db)? else {
        return Err(err(StatusCode::NOT_FOUND, "no_subscription", "This account has no Pro subscription."));
    };
    let s = cancel_sub(st, &s).await?;
    Ok(axum::Json(view(st, Some(&s))).into_response())
}

/// `POST /v1/pro/restore` `{subscription_id, email}`: moves Pro onto this install (a new
/// PC, a reinstall). Both must match; a wrong pair always gets the same 404.
pub async fn restore(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    let b = json_body(&headers, &body)?;
    let id = b["subscription_id"].as_str().unwrap_or("").trim().to_string();
    let email = b["email"].as_str().unwrap_or("").trim().to_string();
    if !razorpay::is_id(&id, "sub_") {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_subscription", "That isn't a subscription id.")
            .hint("It starts with sub_ and is in the email about your Pro subscription."));
    }
    if !valid_email(&email) {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_email", "That email address doesn't look right."));
    }
    let ip = crate::client_ip(peer, &headers).to_string();
    if !st.billing.allow("restore", &install, 5, 3_600_000) || !st.billing.allow("restore-ip", &ip, 20, 3_600_000) {
        return Err(err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many tries to restore Pro.")
            .hint("Wait an hour and check the id and email before trying again."));
    }
    let hash = email_hash(email_key(&st)?, &email);
    let not_found = || {
        err(StatusCode::NOT_FOUND, "not_found", "We couldn't find Ferrocast Pro with that subscription id and email.")
            .hint("Check the id (sub_…) in the payment email, and use the email you gave at checkout.")
    };
    let sub = match st.db.pro_sub(&id).map_err(ApiError::db)? {
        Some(s) => {
            if !bool::from(s.email_hash.as_bytes().ct_eq(hash.as_bytes())) {
                return Err(not_found());
            }
            s
        }
        // Not in the relay's database (it was rebuilt): the gateway's own notes carry the same
        // hash. Both gateways' ids start `sub_`, so Razorpay is asked first and, if it doesn't
        // know the id, Paddle.
        None => {
            let mut found = None;
            // One gateway being down must not hide a subscription on another: remember the error
            // and keep asking any remaining configured gateway.
            let mut gateway_down: Option<ApiError> = None;
            let pdl = paddle_flow::api_available(&st);
            let dodo = dodo_flow::api_available(&st);
            if client(&st).is_ok() {
                match client(&st)?.fetch_subscription(&id).await {
                    Ok(v) => {
                        let note = |k: &str| {
                            v.pointer(&format!("/notes/{k}")).and_then(Value::as_str).unwrap_or("").to_string()
                        };
                        if note("product") != PRODUCT
                            || !bool::from(note("email_hash").as_bytes().ct_eq(hash.as_bytes()))
                        {
                            return Err(not_found());
                        }
                        let plan = Plan::parse(&note("plan")).unwrap_or(Plan::Monthly);
                        let s = synced(&v, None)?;
                        st.db.add_pro_sub(&id, plan.key(), &hash, &s.status, &install).map_err(ApiError::db)?;
                        st.db.sync_pro_sub(None, &id, &s).map_err(ApiError::db)?;
                        found = st.db.pro_sub(&id).map_err(ApiError::db)?;
                    }
                    Err(RzpError::Refused(code, _)) if (400..500).contains(&code) => {}
                    Err(e) if pdl || dodo => gateway_down = Some(upstream(&e)),
                    Err(e) => return Err(upstream(&e)),
                }
            } else if !pdl && !dodo {
                client(&st)?;
            }
            if found.is_none() && pdl {
                match paddle_flow::restore(&st, &install, &id, &hash).await {
                    Ok(s) => found = s,
                    Err(e) if dodo => {
                        if gateway_down.is_none() {
                            gateway_down = Some(e);
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            if found.is_none() && dodo {
                match dodo_flow::restore(&st, &install, &id, &hash).await {
                    Ok(s) => found = s,
                    Err(e) => {
                        if gateway_down.is_none() {
                            gateway_down = Some(e);
                        }
                    }
                }
            }
            // Not found anywhere, but a gateway couldn't be asked: "try again", not "no such Pro".
            if found.is_none()
                && let Some(e) = gateway_down
            {
                return Err(e);
            }
            found.ok_or_else(not_found)?
        }
    };
    st.db.link_pro_install(&install, &sub.id).map_err(ApiError::db)?;
    let fresh = if access::OPEN.contains(&sub.status.as_str()) && gateway_ready(&st, &sub) {
        refresh(&st, &sub.id).await.ok().flatten().unwrap_or(sub)
    } else {
        sub
    };
    tracing::info!(subscription = %fresh.id, "Pro restored on another install");
    Ok(axum::Json(view(&st, Some(&fresh))).into_response())
}

/// Whether the subscription's own gateway can be asked about it.
fn gateway_ready(st: &AppState, s: &SubRow) -> bool {
    if s.is_paddle() {
        paddle_flow::api_available(st)
    } else if s.is_dodo() {
        dodo_flow::api_available(st)
    } else {
        client(st).is_ok()
    }
}

/// A discount code for checkout: (code, percent off), or why it can't be used.
fn discount_code(st: &AppState, raw: &str, plan: Plan) -> Result<(String, i64), ApiError> {
    let now = now_ms();
    let row = match codes::normalize(raw) {
        Some(c) => st.db.code(&c, now).map_err(ApiError::db)?,
        None => None,
    };
    let Some(row) = row else { return Err(code_refused(codes::CodeRefusal::NotFound)) };
    if let Some(r) = row.refusal(now) {
        return Err(code_refused(r));
    }
    if row.kind != "discount" {
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "grant_code",
            "This code gives free Pro rather than a discount.",
        )
        .hint("Redeem it under \"Have a code?\" in Settings › Pro instead of paying."));
    }
    if !row.applies_to(plan.key()) {
        let other = if plan == Plan::Monthly { "yearly" } else { "monthly" };
        return Err(err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "code_not_for_plan",
            format!("This code is for the {other} plan only."),
        )
        .hint(format!("Pick the {other} plan to use it.")));
    }
    Ok((row.code, row.percent_off.unwrap_or(0)))
}

/// Counts one code try: 10 an hour per install, 30 per address (redeem and checkout together).
fn code_tries_left(st: &AppState, install: &str, peer: std::net::SocketAddr, headers: &HeaderMap) -> bool {
    let ip = crate::client_ip(peer, headers).to_string();
    st.billing.allow("redeem", install, 10, 3_600_000) && st.billing.allow("redeem-ip", &ip, 30, 3_600_000)
}

fn too_many_codes() -> ApiError {
    err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many codes tried.")
        .hint("Wait an hour, then check the code before trying again.")
        .header(header::RETRY_AFTER, "3600")
}

fn code_refused(r: codes::CodeRefusal) -> ApiError {
    match r {
        codes::CodeRefusal::NotFound => err(StatusCode::NOT_FOUND, "code_not_found", "That code isn't valid.")
            .hint("Check the spelling; codes are letters, digits and dashes."),
        codes::CodeRefusal::Expired => err(StatusCode::GONE, "code_expired", "That code has expired."),
        codes::CodeRefusal::UsedUp => {
            err(StatusCode::CONFLICT, "code_used_up", "That code has been used as many times as it allows.")
        }
    }
}

/// `POST /v1/pro/redeem` `{code}`: a grant code gives (or extends) free Pro on this install
/// and answers the new status with `redeemed`; a discount code answers what it takes off,
/// for the app to pass to checkout.
pub async fn redeem(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let install = authed(&st, &headers)?;
    let b = json_body(&headers, &body)?;
    let raw = b["code"].as_str().unwrap_or("").trim();
    if raw.is_empty() {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_code", "Type the code first."));
    }
    if !code_tries_left(&st, &install, peer, &headers) {
        return Err(too_many_codes());
    }
    let Some(code) = codes::normalize(raw) else { return Err(code_refused(codes::CodeRefusal::NotFound)) };
    let now = now_ms();
    match st.db.redeem_grant_code(&code, &install, now) {
        Ok((g, row)) => {
            tracing::info!(code = %code, subscription = %g.sub_id, "Pro code redeemed");
            let sub = st.db.pro_sub(&g.sub_id).map_err(ApiError::db)?;
            let mut v = view(&st, sub.as_ref());
            v["redeemed"] = json!({ "code": row.code, "kind": "grant", "days": row.days, "until": g.until,
                                    "extended": g.extended });
            Ok(axum::Json(v).into_response())
        }
        Err(codes::RedeemError::Discount(row)) => {
            // `prices` stays INR (apps from before Paddle read it); `by_currency` has both.
            let mut by_currency = serde_json::Map::new();
            for currency in pricing::CURRENCIES {
                let mut prices = serde_json::Map::new();
                for p in Plan::ALL {
                    let pct = if row.applies_to(p.key()) { row.percent_off } else { None };
                    let q =
                        st.db.quote_in(p, currency, now, pct.map(|x| (row.code.as_str(), x))).map_err(ApiError::db)?;
                    prices.insert(
                        p.key().into(),
                        json!({ "list": q.list, "amount": q.amount, "code_applies": q.code.is_some() }),
                    );
                }
                by_currency.insert(currency.into(), json!({ "currency": currency, "prices": prices }));
            }
            let prices = by_currency["INR"]["prices"].clone();
            Ok(axum::Json(json!({
                "kind": "discount",
                "code": row.code,
                "percent_off": row.percent_off,
                "applies_period": row.applies_period,
                "valid_until": row.valid_until,
                "currency": "INR",
                "prices": prices,
                "by_currency": by_currency,
            }))
            .into_response())
        }
        Err(codes::RedeemError::Refused(r)) => Err(code_refused(r)),
        Err(codes::RedeemError::AlreadyRedeemed) => {
            Err(err(StatusCode::CONFLICT, "already_redeemed", "This install has already used that code."))
        }
        Err(codes::RedeemError::Comp(comp::CompError::RealSubscription { .. })) => Err(err(
            StatusCode::CONFLICT,
            "already_pro",
            "This install already pays for Pro, so a free-Pro code can't be added.",
        )
        .hint("Keep the code for another PC, or use it once this subscription has ended.")),
        Err(codes::RedeemError::Comp(comp::CompError::Db(e))) => Err(ApiError::db(e)),
        Err(codes::RedeemError::Comp(e)) => {
            tracing::warn!(error = %e, code = %code, "a grant code couldn't be applied");
            Err(err(StatusCode::UNPROCESSABLE_ENTITY, "code_unusable", "That code can't be used right now.")
                .hint("Ask whoever gave it to you for a new one."))
        }
    }
}

/// Where the public prices may be read from in a browser.
const PRICE_ORIGINS: [&str; 3] =
    ["https://ferrocast.clearcraftlabs.com", "http://localhost:4321", "http://127.0.0.1:4321"];

fn with_cors(mut res: Response, headers: &HeaderMap) -> Response {
    let h = res.headers_mut();
    if let Some(origin) =
        headers.get(header::ORIGIN).filter(|o| PRICE_ORIGINS.iter().any(|a| o.as_bytes() == a.as_bytes()))
    {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
        h.insert(header::ACCESS_CONTROL_ALLOW_METHODS, axum::http::HeaderValue::from_static("GET, OPTIONS"));
        h.insert(header::ACCESS_CONTROL_MAX_AGE, axum::http::HeaderValue::from_static("86400"));
    }
    h.insert(header::VARY, axum::http::HeaderValue::from_static("Origin"));
    res
}

/// `GET /v1/pro/prices`: what Pro costs now, for the website (no install needed). Readable
/// from the site's origin (CORS). The top-level `prices`, `list_prices` and `sale` stay INR for
/// the apps already out; `country`, `recommended_gateway` and `gateways` (each with its own
/// currency, prices, sale and, for Paddle, `env` and `client_token`) are for the new ones.
/// Cached a minute by the browser only (`private`): the answer depends on the visitor's
/// country, which a shared cache (Cloudflare) would hand to the next visitor.
pub async fn public_prices(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let ip = crate::client_ip(peer, &headers).to_string();
    let res = if !st.billing.allow("prices-ip", &ip, 120, 60_000) {
        err(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many requests for the prices.")
            .hint("Try again in a minute.")
            .header(header::RETRY_AFTER, "60")
            .into_response()
    } else {
        let now = now_ms();
        match pricing::public_prices(&st.db, now) {
            Ok(mut v) => {
                v["sales_open"] = json!(st.billing_cfg.sales_open);
                let v = with_gateways(&st, v, country(peer, &headers), now);
                let mut r = axum::Json(v).into_response();
                r.headers_mut()
                    .insert(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, max-age=60"));
                r
            }
            Err(e) => ApiError::db(e).into_response(),
        }
    };
    with_cors(res, &headers)
}

/// `OPTIONS /v1/pro/prices`: the browser's preflight (a plain GET doesn't need one).
pub async fn prices_preflight(headers: HeaderMap) -> Response {
    with_cors(StatusCode::NO_CONTENT.into_response(), &headers)
}

fn webhook_ok(status: &str) -> Response {
    (StatusCode::OK, axum::Json(json!({ "status": status }))).into_response()
}

/// `POST /billing/razorpay/webhook`. 2xx means "handled, don't retry": anything that
/// failed on our side (Razorpay unreachable, storage) answers 5xx and leaves the event
/// unrecorded, so Razorpay's retry gets another go.
pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    match handle_webhook(&st, &headers, &body).await {
        Ok(status) => webhook_ok(status),
        Err(e) => e.into_response(),
    }
}

async fn handle_webhook(st: &AppState, headers: &HeaderMap, body: &[u8]) -> Result<&'static str, ApiError> {
    let Some(secret) = st.billing_cfg.webhook_secret.as_deref() else { return Err(not_set_up()) };
    let sig = headers.get("x-razorpay-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !razorpay::webhook_signature_ok(secret, body, sig) {
        tracing::warn!("refused a Razorpay webhook with a bad signature");
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "bad_signature",
            "This webhook isn't signed with the relay's secret.",
        )
        .hint("In Razorpay → Webhooks, the secret must be the one razorpay-keys.sh printed."));
    }
    let event_id = headers.get("x-razorpay-event-id").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    if event_id.is_empty() || event_id.len() > 128 {
        return Err(err(StatusCode::BAD_REQUEST, "missing_event_id", "The X-Razorpay-Event-Id header is missing."));
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_json", "The webhook body isn't JSON."));
    };
    let Some(event) = v["event"].as_str() else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_event", "The webhook has no event name."));
    };
    if st.db.billing_event_seen(event_id).map_err(ApiError::db)? {
        return Ok("duplicate");
    }
    if event.starts_with("subscription.") {
        return subscription_event(st, event_id, event, &v).await;
    }
    if event.starts_with("refund.") {
        return refund_event(st, event_id, &v).await;
    }
    Ok("ignored")
}

async fn subscription_event(st: &AppState, event_id: &str, event: &str, v: &Value) -> Result<&'static str, ApiError> {
    let entity = v.pointer("/payload/subscription/entity").unwrap_or(&Value::Null);
    let Some(id) = entity["id"].as_str().filter(|id| razorpay::is_id(id, "sub_")) else { return Ok("ignored") };
    if st.db.pro_sub(id).map_err(ApiError::db)?.is_none() {
        if entity.pointer("/notes/product").and_then(Value::as_str) == Some(PRODUCT) {
            tracing::warn!(subscription = %id, event, "a Pro subscription the relay doesn't know (restore links it)");
        }
        // Another product's subscription on the same account: not ours to touch.
        return Ok("ignored");
    }
    // The current truth, not the event's snapshot (events can arrive out of order).
    let current = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    let s = synced(&current, None)?;
    let applied = if event == "subscription.charged" {
        let pay = v.pointer("/payload/payment/entity").unwrap_or(&Value::Null);
        let payment = match (pay["id"].as_str(), pay["amount"].as_i64()) {
            (Some(p), Some(a)) if razorpay::is_id(p, "pay_") => Some((p, a)),
            _ => None,
        };
        st.db.record_pro_charge(event_id, id, payment, &s).map_err(ApiError::db)?
    } else {
        st.db.sync_pro_sub(Some(event_id), id, &s).map_err(ApiError::db)?
    };
    tracing::info!(subscription = %id, event, status = %s.status, "Pro subscription synced");
    if applied == Applied::Done {
        carry::after_sync(st, id).await;
    }
    Ok(if applied == Applied::Duplicate { "duplicate" } else { "ok" })
}

/// Any refund event: re-read every refund on the payment, and end Pro if the payment is
/// now refunded in full. A partial refund (goodwill) keeps Pro.
async fn refund_event(st: &AppState, event_id: &str, v: &Value) -> Result<&'static str, ApiError> {
    let refund = v.pointer("/payload/refund/entity").unwrap_or(&Value::Null);
    let Some(payment) = refund["payment_id"].as_str().filter(|p| razorpay::is_id(p, "pay_")) else {
        return Ok("ignored");
    };
    let Some((sub_id, _)) = st.db.pro_payment(payment).map_err(ApiError::db)? else {
        return Ok("ignored"); // not a Pro payment
    };
    let ended = check_refunds(st, payment, Some(event_id)).await?;
    if !ended {
        st.db.note_billing_event(event_id).map_err(ApiError::db)?;
    }
    tracing::info!(subscription = %sub_id, %payment, ended, "Pro refund handled");
    Ok("ok")
}

/// Ends Pro if `payment` is refunded in full (refunds that didn't fail add up to its
/// amount): cancels the subscription now so it can't charge again. `true` if it ended.
async fn check_refunds(st: &AppState, payment: &str, event: Option<&str>) -> Result<bool, ApiError> {
    let Some((sub_id, amount)) = st.db.pro_payment(payment).map_err(ApiError::db)? else { return Ok(false) };
    let rzp = client(st)?;
    let refunds = rzp.payment_refunds(payment).await.map_err(|e| upstream(&e))?;
    let seen: Vec<(String, i64, String, i64)> = refunds
        .iter()
        .filter_map(|r| {
            let id = r["id"].as_str().filter(|id| razorpay::is_id(id, "rfnd_"))?;
            let at = ms(&r["created_at"]).unwrap_or_else(now_ms);
            Some((
                id.to_string(),
                r["amount"].as_i64()?,
                r["status"].as_str().unwrap_or("").chars().take(32).collect(),
                at,
            ))
        })
        .collect();
    if let Err(e) = st.db.put_refunds(payment, &seen) {
        tracing::warn!(error = %e, %payment, "couldn't keep a copy of the payment's refunds");
    }
    let refunded: i64 =
        refunds.iter().filter(|r| r["status"].as_str() != Some("failed")).filter_map(|r| r["amount"].as_i64()).sum();
    if refunded < amount {
        return Ok(false);
    }
    let Some(sub) = st.db.pro_sub(&sub_id).map_err(ApiError::db)? else { return Ok(false) };
    let synced = if access::OPEN.contains(&sub.status.as_str()) {
        let v = match rzp.cancel_subscription(&sub_id, false).await {
            Ok(v) => v,
            // Already ended at Razorpay (our copy was behind): read what it is now.
            Err(RzpError::Refused(code, _)) if (400..500).contains(&code) => {
                rzp.fetch_subscription(&sub_id).await.map_err(|e| upstream(&e))?
            }
            Err(e) => return Err(upstream(&e)),
        };
        Some(synced(&v, None)?)
    } else {
        None
    };
    st.db.refund_pro_sub(event, &sub_id, synced.as_ref()).map_err(ApiError::db)?;
    tracing::info!(subscription = %sub_id, %payment, "Pro ended by a full refund");
    Ok(true)
}

/// The daily safety net: re-read unfinished subscriptions and recent payments' refunds (and
/// Paddle checkouts still waiting), so access is right even if webhooks were lost. Returns
/// subscriptions checked.
pub async fn reconcile(st: &AppState) -> usize {
    let rzp = client(st).is_ok();
    let pdl = paddle_flow::api_available(st);
    let dodo = dodo_flow::api_available(st);
    if !rzp && !pdl && !dodo {
        return 0;
    }
    let (mut razorpay_subs, mut paddle_subs, mut dodo_subs) = (Vec::new(), Vec::new(), Vec::new());
    for id in st.db.open_pro_subs().unwrap_or_default() {
        match st.db.pro_sub(&id) {
            Ok(Some(s)) if s.is_paddle() => paddle_subs.push(id),
            Ok(Some(s)) if s.is_dodo() => dodo_subs.push(id),
            Ok(Some(_)) => razorpay_subs.push(id),
            _ => {}
        }
    }
    if rzp {
        for id in &razorpay_subs {
            if let Err(e) = refresh(st, id).await {
                tracing::warn!(subscription = %id, ?e, "daily re-check failed");
            }
        }
        // Checkouts let go while Razorpay couldn't be asked: a payment made on one is still found.
        for id in st.db.released_rzp_subs_since(now_ms() - paddle_flow::PAYMENT_RECHECK_MS).unwrap_or_default() {
            if let Err(e) = recheck_released(st, &id).await {
                tracing::warn!(subscription = %id, ?e, "daily re-check of a released checkout failed");
            }
        }
        for payment in st.db.recent_pro_payments(now_ms() - REFUND_RECHECK_MS).unwrap_or_default() {
            if let Err(e) = check_refunds(st, &payment, None).await {
                tracing::warn!(%payment, ?e, "daily refund re-check failed");
            }
        }
    }
    if pdl {
        paddle_flow::reconcile(st, &paddle_subs).await;
    }
    if dodo {
        dodo_flow::reconcile(st, &dodo_subs).await;
    }
    razorpay_subs.len() * usize::from(rzp) + paddle_subs.len() * usize::from(pdl) + dodo_subs.len() * usize::from(dodo)
}

/// `GET /pro/manage/{token}`: the streamer's page to see and cancel Pro.
pub async fn manage_page(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    let sub = match manage_sub(&st, &token).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    pages::manage(&st, &sub, &token, None)
}

/// `POST /pro/manage/{token}/cancel` (the page's button).
pub async fn manage_cancel(State(st): State<AppState>, Path(token): Path<String>) -> Response {
    let sub = match manage_sub(&st, &token).await {
        Ok(s) => s,
        Err(r) => return *r,
    };
    match cancel_sub(&st, &sub).await {
        Ok(s) => {
            pages::manage(&st, &s, &token, Some(Ok("Done. Pro won't renew; it lasts until the end of this period.")))
        }
        Err(e) => {
            let status = e.status();
            let mut r = pages::manage(&st, &sub, &token, Some(Err(e.message().to_string())));
            *r.status_mut() = status;
            r
        }
    }
}

async fn manage_sub(st: &AppState, token: &str) -> Result<SubRow, Box<Response>> {
    let expired = || {
        Box::new(pages::message(
            StatusCode::NOT_FOUND,
            "This link has expired",
            "Manage links work for 30 minutes. Open Ferrocast › Settings › Pro and press Manage again.",
        ))
    };
    if token.len() < 20 || token.len() > 64 {
        return Err(expired());
    }
    let sub_id = match st.db.pro_manage(&crate::hash(token)) {
        Ok(Some(id)) => id,
        Ok(None) => return Err(expired()),
        Err(e) => {
            tracing::error!(error = %e, "manage link lookup failed");
            return Err(Box::new(pages::message(
                StatusCode::SERVICE_UNAVAILABLE,
                "Try again shortly",
                "The relay couldn't read that just now.",
            )));
        }
    };
    let Ok(Some(sub)) = st.db.pro_sub(&sub_id) else { return Err(expired()) };
    // Fresh from Razorpay when it's been a minute (a failure just shows the stored state).
    if access::OPEN.contains(&sub.status.as_str()) && now_ms() - sub.synced_at > 60_000 && gateway_ready(st, &sub) {
        return Ok(refresh(st, &sub.id).await.ok().flatten().unwrap_or(sub));
    }
    Ok(sub)
}

#[cfg(test)]
mod dodo_tests;
#[cfg(test)]
mod paddle_tests;
#[cfg(test)]
mod tests;
