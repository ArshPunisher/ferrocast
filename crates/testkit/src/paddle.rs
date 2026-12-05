//! A fake Paddle Billing API for the relay's billing tests: prices, customers, transactions,
//! subscriptions, cancelling, customer-portal sessions and adjustments, with the shapes from
//! Paddle's API reference (money as strings of minor units, RFC 3339 times, `{data}` answers).
//! It checks the bearer key, records every request, can be told to answer everything with one
//! status (an outage), and changes things the way Paddle would after a payment, a renewal, a
//! failed card, a pause, a cancel or a refund. Never talks to the real Paddle.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};

/// A sandbox key the fake accepts. Not a real key.
pub const API_KEY: &str = "pdl_sdbx_apikey_FakeKeyForTestsOnly0000";
/// A sandbox client token and notification secret for the relay's settings. Not real.
pub const CLIENT_TOKEN: &str = "test_fakeclienttoken00000000000";
pub const WEBHOOK_SECRET: &str = "pdl_ntfset_fakesecretfortestsonly00";
pub const PRODUCT_ID: &str = "pro_01fakeproduct0000000000000";

#[derive(Debug, Default)]
pub struct FakeState {
    pub prices: HashMap<String, Value>,
    pub customers: HashMap<String, Value>,
    pub transactions: HashMap<String, Value>,
    pub subscriptions: HashMap<String, Value>,
    pub adjustments: Vec<Value>,
    /// Every request: method and path (no query).
    pub requests: Vec<(String, String)>,
    /// Every request answers this status (with a Paddle-shaped error) while set.
    pub fail_all: Option<u16>,
    /// Only requests whose path starts with this fail (with `fail_all`), e.g. `/subscriptions`.
    pub fail_prefix: Option<String>,
    /// Creating a price waits (after being recorded) while this is set: a slow Paddle.
    pub hold_prices: bool,
    /// Cancelling a transaction is refused (409) while set: a payment is being accepted.
    pub refuse_txn_cancel: bool,
    /// Cancelling a transaction answers this status instead (429 rate limit, 403 key), while set.
    pub txn_cancel_status: Option<u16>,
    /// Reading this one transaction answers 500 (every other one works).
    pub fail_read_txn: Option<String>,
    /// Cancelling a subscription is refused (409) while set: Paddle has changes pending on it.
    pub refuse_sub_cancel: bool,
    /// Fields merged into the price of the next transactions made (Paddle's price changed
    /// between the relay's check and its transaction).
    pub tamper_price: Option<Value>,
    next: u32,
}

#[derive(Debug, Clone)]
pub struct FakePaddle {
    /// Base URL without a path, like `https://sandbox-api.paddle.com`.
    pub base: String,
    pub state: Arc<Mutex<FakeState>>,
}

pub fn now_s() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Unix seconds as Paddle writes times: `2026-12-05T10:15:30.123456Z`.
pub fn rfc3339(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.123456Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

fn error(status: StatusCode, code: &str, detail: &str) -> Response {
    let kind = if status.is_client_error() { "request_error" } else { "api_error" };
    (status, axum::Json(json!({ "error": { "type": kind, "code": code, "detail": detail } }))).into_response()
}

impl FakePaddle {
    pub async fn start() -> FakePaddle {
        let state: Arc<Mutex<FakeState>> = Arc::default();
        let app = Router::new()
            .route("/prices", post(create_price))
            .route("/prices/{id}", get(fetch_price))
            .route("/customers", get(list_customers).post(create_customer))
            .route("/customers/{id}", axum::routing::patch(patch_customer))
            .route("/customers/{id}/portal-sessions", post(portal_session))
            .route("/transactions", post(create_transaction).get(list_transactions))
            .route("/transactions/{id}", get(fetch_transaction).patch(patch_transaction))
            .route("/subscriptions/{id}", get(fetch_subscription))
            .route("/subscriptions/{id}/cancel", post(cancel_subscription))
            .route("/adjustments", get(list_adjustments))
            .with_state(state.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });
        FakePaddle { base, state }
    }

    fn with<T>(&self, f: impl FnOnce(&mut FakeState) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// Adds a recurring price as the dashboard would have, returning its id.
    pub fn add_price(&self, interval: &str, currency: &str, amount: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let id = format!("pri_01fake{:018}", s.next);
            s.prices.insert(id.clone(), price_entity(&id, PRODUCT_ID, interval, currency, amount));
            id
        })
    }

    /// A price on any product, interval or currency (to test that the relay refuses wrong ones).
    pub fn add_price_raw(&self, product: &str, interval: &str, frequency: i64, currency: &str, amount: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let id = format!("pri_01fake{:018}", s.next);
            let mut e = price_entity(&id, product, interval, currency, amount);
            e["billing_cycle"]["frequency"] = json!(frequency);
            s.prices.insert(id.clone(), e);
            id
        })
    }

    /// Changes a price after the fact, as an operator does in Paddle's dashboard.
    pub fn edit_price(&self, id: &str, f: impl FnOnce(&mut Value)) {
        self.with(|s| f(s.prices.get_mut(id).expect("no such fake price")));
    }

    /// What Paddle does when the buyer pays a transaction: it completes, and a subscription
    /// starts for `days` (active, with a paid period). Returns the subscription's id.
    pub fn pay(&self, txn: &str, days: i64) -> String {
        self.pay_with_tax(txn, days, 0)
    }

    /// The same with `tax` (minor units) added on top of the price.
    pub fn pay_with_tax(&self, txn: &str, days: i64, tax: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let sub_id = format!("sub_01fake{:018}", s.next);
            let t = s.transactions.get_mut(txn).expect("no such fake transaction").clone();
            let price = t["items"][0]["price"].clone();
            let amount: i64 = price["unit_price"]["amount"].as_str().unwrap().parse().unwrap();
            let now = now_s();
            let mut t = t;
            t["status"] = json!("completed");
            t["subscription_id"] = json!(sub_id);
            t["details"] = totals(amount, tax, price["unit_price"]["currency_code"].as_str().unwrap());
            t["billed_at"] = json!(rfc3339(now));
            s.transactions.insert(txn.to_string(), t.clone());
            let sub = json!({
                "id": sub_id, "status": "active", "customer_id": t["customer_id"],
                "currency_code": price["unit_price"]["currency_code"], "custom_data": t["custom_data"],
                "collection_mode": "automatic", "created_at": rfc3339(now), "started_at": rfc3339(now),
                "first_billed_at": rfc3339(now), "next_billed_at": rfc3339(now + days * 86_400),
                "paused_at": null, "canceled_at": null,
                "items": [{ "status": "active", "quantity": 1, "price": price }],
                "billing_cycle": price["billing_cycle"],
                "current_billing_period": { "starts_at": rfc3339(now), "ends_at": rfc3339(now + days * 86_400) },
                "scheduled_change": null,
                "management_urls": { "update_payment_method": "https://sandbox-customer-portal.paddle.com/update",
                                     "cancel": "https://sandbox-customer-portal.paddle.com/cancel" },
            });
            s.subscriptions.insert(sub_id.clone(), sub);
            sub_id
        })
    }

    /// A subscription the buyer made without the relay: Paddle.js opened with the public client
    /// token, any price, any `custom_data` of the buyer's choosing, paid. Returns its id.
    pub fn forge_subscription(&self, price: &str, custom: Value, days: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let sub_id = format!("sub_01fake{:018}", s.next);
            let price = s.prices.get(price).expect("no such fake price").clone();
            let now = now_s();
            let sub = json!({
                "id": sub_id, "status": "active", "customer_id": "ctm_01forgedbuyer00000000000",
                "currency_code": price["unit_price"]["currency_code"], "custom_data": custom,
                "collection_mode": "automatic", "created_at": rfc3339(now), "started_at": rfc3339(now),
                "first_billed_at": rfc3339(now), "next_billed_at": rfc3339(now + days * 86_400),
                "paused_at": null, "canceled_at": null,
                "items": [{ "status": "active", "quantity": 1, "price": price }],
                "billing_cycle": price["billing_cycle"],
                "current_billing_period": { "starts_at": rfc3339(now), "ends_at": rfc3339(now + days * 86_400) },
                "scheduled_change": null,
                "management_urls": { "update_payment_method": "https://sandbox-customer-portal.paddle.com/update",
                                     "cancel": "https://sandbox-customer-portal.paddle.com/cancel" },
            });
            s.subscriptions.insert(sub_id.clone(), sub);
            // Paddle.js made a transaction of its own for it: origin `web`, never `api`.
            s.next += 1;
            let txn = format!("txn_01fake{:018}", s.next);
            let t = json!({
                "id": txn, "status": "completed", "customer_id": "ctm_01forgedbuyer00000000000",
                "custom_data": custom, "currency_code": price["unit_price"]["currency_code"], "origin": "web",
                "subscription_id": sub_id, "items": [{ "price": price, "quantity": 1 }],
                "created_at": rfc3339(now),
            });
            s.transactions.insert(txn, t);
            sub_id
        })
    }

    /// A subscription Paddle never billed (`first_billed_at` null), e.g. a first charge that failed.
    pub fn unbill(&self, sub: &str) {
        self.with(|s| {
            s.subscriptions.get_mut(sub).expect("no such fake subscription")["first_billed_at"] = Value::Null;
        });
    }

    /// A customer Paddle already has (a buyer of another purchase), returning its id.
    pub fn add_customer(&self, email: &str) -> String {
        self.with(|s| {
            s.next += 1;
            let id = format!("ctm_01fake{:018}", s.next);
            let e = json!({ "id": id, "status": "active", "email": email, "name": null, "locale": "en",
                            "created_at": rfc3339(now_s()) });
            s.customers.insert(id.clone(), e);
            id
        })
    }

    /// Archives the customer with this email (Paddle then hides it from the default list).
    pub fn archive_customer(&self, email: &str) -> String {
        self.with(|s| {
            let c = s
                .customers
                .values_mut()
                .find(|c| c["email"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(email)))
                .expect("no such fake customer");
            c["status"] = json!("archived");
            c["id"].as_str().unwrap_or("").to_string()
        })
    }

    pub fn customer(&self, id: &str) -> Option<Value> {
        self.with(|s| s.customers.get(id).cloned())
    }

    /// A renewal: a new completed transaction of the subscription, and a new paid period.
    /// Returns the transaction's id.
    pub fn renew(&self, sub: &str, days: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let txn = format!("txn_01fake{:018}", s.next);
            let e = s.subscriptions.get_mut(sub).expect("no such fake subscription");
            let now = now_s();
            e["status"] = json!("active");
            e["current_billing_period"] = json!({ "starts_at": rfc3339(now), "ends_at": rfc3339(now + days * 86_400) });
            let price = e["items"][0]["price"].clone();
            let amount: i64 = price["unit_price"]["amount"].as_str().unwrap().parse().unwrap();
            let t = json!({
                "id": txn, "status": "completed", "customer_id": e["customer_id"], "custom_data": e["custom_data"],
                "currency_code": price["unit_price"]["currency_code"], "origin": "subscription_recurring",
                "subscription_id": sub, "items": [{ "price": price, "quantity": 1 }],
                "details": totals(amount, 0, price["unit_price"]["currency_code"].as_str().unwrap()),
                "created_at": rfc3339(now),
            });
            s.transactions.insert(txn.clone(), t);
            txn
        })
    }

    /// A failed renewal: `past_due`. Paddle may roll the billing period forward to the unpaid
    /// cycle (`roll_days`), which the relay must not count as paid.
    pub fn past_due(&self, sub: &str, roll_days: Option<i64>) {
        self.with(|s| {
            let e = s.subscriptions.get_mut(sub).expect("no such fake subscription");
            e["status"] = json!("past_due");
            if let Some(d) = roll_days {
                let now = now_s();
                e["current_billing_period"] =
                    json!({ "starts_at": rfc3339(now), "ends_at": rfc3339(now + d * 86_400) });
            }
        });
    }

    pub fn set_status(&self, sub: &str, status: &str) {
        self.with(|s| {
            s.subscriptions.get_mut(sub).expect("no such fake subscription")["status"] = json!(status);
        });
    }

    /// Moves the paid period (`start_days_ago`, `ends_in_days` from now).
    pub fn set_period(&self, sub: &str, start_days_ago: i64, ends_in_days: i64) {
        self.with(|s| {
            let now = now_s();
            s.subscriptions.get_mut(sub).expect("no such fake subscription")["current_billing_period"] =
                json!({ "starts_at": rfc3339(now - start_days_ago * 86_400),
                        "ends_at": rfc3339(now + ends_in_days * 86_400) });
        });
    }

    /// A scheduled change (`cancel`, `pause`, `resume`) or none.
    pub fn schedule(&self, sub: &str, action: Option<&str>) {
        self.with(|s| {
            let e = s.subscriptions.get_mut(sub).expect("no such fake subscription");
            e["scheduled_change"] = match action {
                Some(a) => {
                    json!({ "action": a, "effective_at": e["current_billing_period"]["ends_at"], "resume_at": null })
                }
                None => Value::Null,
            };
        });
    }

    /// Cancelled at Paddle: `status: canceled` with `canceled_at` (now) and the period as it was.
    pub fn cancel_now(&self, sub: &str) {
        self.with(|s| {
            let e = s.subscriptions.get_mut(sub).expect("no such fake subscription");
            e["status"] = json!("canceled");
            e["canceled_at"] = json!(rfc3339(now_s()));
            e["scheduled_change"] = Value::Null;
        });
    }

    /// Switches the subscription to another price (monthly ↔ yearly, made in Paddle).
    pub fn switch_price(&self, sub: &str, price: &str) {
        self.with(|s| {
            let p = s.prices.get(price).expect("no such fake price").clone();
            let e = s.subscriptions.get_mut(sub).expect("no such fake subscription");
            e["items"] = json!([{ "status": "active", "quantity": 1, "price": p.clone() }]);
            e["billing_cycle"] = p["billing_cycle"].clone();
        });
    }

    /// Records an adjustment on a transaction as Paddle's list would show it: `action` is
    /// `refund`, `chargeback` or `credit`; `status` `approved`, `pending_approval` or `rejected`;
    /// `kind` `full` or `partial`; `total` in minor units.
    pub fn add_adjustment(&self, txn: &str, action: &str, status: &str, kind: &str, total: i64) -> String {
        self.with(|s| {
            s.next += 1;
            let id = format!("adj_01fake{:018}", s.next);
            let sub = s.transactions.get(txn).map(|t| t["subscription_id"].clone()).unwrap_or(Value::Null);
            s.adjustments.push(json!({
                "id": id, "action": action, "type": kind, "status": status, "transaction_id": txn,
                "subscription_id": sub, "currency_code": "USD", "reason": "test",
                "totals": { "subtotal": total.to_string(), "tax": "0", "total": total.to_string(), "fee": "0",
                            "earnings": "0", "currency_code": "USD" },
                "created_at": rfc3339(now_s()),
            }));
            id
        })
    }

    /// Changes the status of an adjustment.
    pub fn set_adjustment_status(&self, id: &str, status: &str) {
        self.with(|s| {
            for a in &mut s.adjustments {
                if a["id"] == id {
                    a["status"] = json!(status);
                }
            }
        });
    }

    pub fn subscription(&self, id: &str) -> Option<Value> {
        self.with(|s| s.subscriptions.get(id).cloned())
    }

    pub fn transaction(&self, id: &str) -> Option<Value> {
        self.with(|s| s.transactions.get(id).cloned())
    }

    /// Every transaction id made through the API (a checkout the buyer hasn't paid included).
    pub fn transaction_ids(&self) -> Vec<String> {
        self.with(|s| {
            let mut v: Vec<String> = s.transactions.keys().cloned().collect();
            v.sort();
            v
        })
    }

    pub fn fail_all(&self, status: Option<u16>) {
        self.with(|s| {
            s.fail_all = status;
            s.fail_prefix = None;
        });
    }

    /// Only requests under `prefix` (e.g. `/subscriptions`) answer `status`.
    pub fn fail_under(&self, prefix: &str, status: Option<u16>) {
        self.with(|s| {
            s.fail_all = status;
            s.fail_prefix = status.map(|_| prefix.to_string());
        });
    }

    /// Every transaction made from now on carries these fields on its item's price (merged), as
    /// if the price had been edited just before Paddle made the transaction.
    pub fn tamper_transactions(&self, price_fields: Option<Value>) {
        self.with(|s| s.tamper_price = price_fields);
    }

    /// Paddle refuses to cancel any transaction (a payment is in flight) while `on`.
    pub fn refuse_transaction_cancels(&self, on: bool) {
        self.with(|s| s.refuse_txn_cancel = on);
    }

    /// Cancelling a transaction answers `status` (429, 403, 401, 408 ...) instead of working,
    /// while `Some`: Paddle's API failing, not Paddle refusing to cancel.
    pub fn fail_transaction_cancels(&self, status: Option<u16>) {
        self.with(|s| s.txn_cancel_status = status);
    }

    /// Reading this transaction (`GET /transactions/{id}`) answers 500 while `Some`; others work.
    pub fn fail_reading_transaction(&self, txn: Option<&str>) {
        self.with(|s| s.fail_read_txn = txn.map(str::to_string));
    }

    /// Paddle refuses to cancel any subscription (changes pending) while `on`.
    pub fn refuse_subscription_cancels(&self, on: bool) {
        self.with(|s| s.refuse_sub_cancel = on);
    }

    /// Sets a transaction's status as Paddle would have moved it (`ready`, `canceled`, `paid`, ...).
    pub fn set_transaction_status(&self, txn: &str, status: &str) {
        self.with(|s| {
            s.transactions.get_mut(txn).expect("no such fake transaction")["status"] = json!(status);
        });
    }

    /// Changes a transaction after the fact (its origin, its subscription, ...), as Paddle would.
    pub fn edit_transaction(&self, txn: &str, f: impl FnOnce(&mut Value)) {
        self.with(|s| f(s.transactions.get_mut(txn).expect("no such fake transaction")));
    }

    /// Paddle no longer has this transaction (purged): reading it answers 404.
    pub fn remove_transaction(&self, txn: &str) {
        self.with(|s| {
            s.transactions.remove(txn);
        });
    }

    /// Makes `POST /prices` wait until released (a slow Paddle), to test what happens meanwhile.
    pub fn hold_prices(&self, on: bool) {
        self.with(|s| s.hold_prices = on);
    }

    pub fn requests(&self) -> Vec<(String, String)> {
        self.with(|s| s.requests.clone())
    }

    /// Requests whose path starts with `prefix` (e.g. `/subscriptions/sub_`).
    pub fn count(&self, method: &str, prefix: &str) -> usize {
        self.requests().iter().filter(|(m, p)| m == method && p.starts_with(prefix)).count()
    }
}

fn totals(amount: i64, tax: i64, currency: &str) -> Value {
    json!({ "totals": { "subtotal": amount.to_string(), "tax": tax.to_string(),
                         "total": (amount + tax).to_string(), "grand_total": (amount + tax).to_string(),
                         "currency_code": currency } })
}

fn price_entity(id: &str, product: &str, interval: &str, currency: &str, amount: i64) -> Value {
    json!({
        "id": id, "product_id": product, "description": "Ferrocast Pro", "type": "standard", "name": "Ferrocast Pro",
        "billing_cycle": { "interval": interval, "frequency": 1 }, "trial_period": null,
        "tax_mode": "external", "unit_price": { "amount": amount.to_string(), "currency_code": currency },
        "unit_price_overrides": [], "quantity": { "minimum": 1, "maximum": 1 }, "status": "active",
        "custom_data": null, "created_at": rfc3339(now_s()),
    })
}

type St = State<Arc<Mutex<FakeState>>>;

/// Records the request and checks the bearer key; `Some` is the error response to send.
fn gate(st: &St, headers: &HeaderMap, method: &str, path: String) -> Option<Response> {
    let mut s = st.lock().unwrap();
    s.requests.push((method.to_string(), path.clone()));
    if let Some(code) = s.fail_all
        && s.fail_prefix.as_deref().is_none_or(|p| path.starts_with(p))
    {
        let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Some(error(status, "fake_failure", "The fake is answering errors on purpose."));
    }
    let want = format!("Bearer {API_KEY}");
    if headers.get("authorization").and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
        return Some(error(
            StatusCode::FORBIDDEN,
            "authentication_failed",
            "Authentication header included, but token was invalid.",
        ));
    }
    None
}

/// Paddle's list answers: ordered by `order_by` (default `id[DESC]`), at most `max` to a page
/// (a larger `per_page` is clamped, as Paddle does), and a cursor (`after`, the last id of the
/// page before) with `meta.pagination.next` and `has_more`.
fn page(mut items: Vec<Value>, q: &HashMap<String, String>, default_per_page: usize, max: usize) -> Response {
    let desc = q.get("order_by").is_none_or(|o| !o.ends_with("[ASC]"));
    items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    if desc {
        items.reverse();
    }
    if let Some(after) = q.get("after") {
        items.retain(|i| {
            let id = i["id"].as_str().unwrap_or("");
            if desc { id < after.as_str() } else { id > after.as_str() }
        });
    }
    let per_page = q.get("per_page").and_then(|n| n.parse().ok()).unwrap_or(default_per_page).clamp(1, max);
    let more = items.len() > per_page;
    items.truncate(per_page);
    let next = match (more, items.last()) {
        (true, Some(last)) => {
            let mut qs: Vec<String> =
                q.iter().filter(|(k, _)| k.as_str() != "after").map(|(k, v)| format!("{k}={v}")).collect();
            qs.sort();
            qs.push(format!("after={}", last["id"].as_str().unwrap_or("")));
            json!(format!("https://sandbox-api.paddle.com/list?{}", qs.join("&")))
        }
        _ => Value::Null,
    };
    axum::Json(json!({ "data": items, "meta": { "request_id": "fake",
        "pagination": { "per_page": per_page, "next": next, "has_more": more, "estimated_total": 0 } } }))
    .into_response()
}

fn data(v: Value) -> Response {
    axum::Json(json!({ "data": v, "meta": { "request_id": "fake" } })).into_response()
}

fn not_found(what: &str) -> Response {
    error(StatusCode::NOT_FOUND, "not_found", &format!("{what} not found"))
}

async fn create_price(st: St, headers: HeaderMap, axum::Json(b): axum::Json<Value>) -> Response {
    if let Some(r) = gate(&st, &headers, "POST", "/prices".into()) {
        return r;
    }
    let amount: i64 = b.pointer("/unit_price/amount").and_then(Value::as_str).and_then(|a| a.parse().ok()).unwrap_or(0);
    let currency = b.pointer("/unit_price/currency_code").and_then(Value::as_str).unwrap_or("");
    let interval = b.pointer("/billing_cycle/interval").and_then(Value::as_str).unwrap_or("");
    let product = b["product_id"].as_str().unwrap_or("");
    if amount < 1 || currency.is_empty() || !matches!(interval, "month" | "year") || !product.starts_with("pro_") {
        return error(StatusCode::BAD_REQUEST, "invalid_field", "The product, amount or billing cycle is invalid.");
    }
    while st.lock().unwrap().hold_prices {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut s = st.lock().unwrap();
    s.next += 1;
    let id = format!("pri_01fake{:018}", s.next);
    let mut e = price_entity(&id, product, interval, currency, amount);
    e["custom_data"] = b["custom_data"].clone();
    e["tax_mode"] = b["tax_mode"].clone();
    s.prices.insert(id, e.clone());
    data(e)
}

async fn fetch_price(st: St, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", format!("/prices/{id}")) {
        return r;
    }
    match st.lock().unwrap().prices.get(&id) {
        Some(p) => data(p.clone()),
        None => not_found("Price"),
    }
}

async fn list_customers(st: St, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", "/customers".into()) {
        return r;
    }
    let s = st.lock().unwrap();
    let want = q.get("email").map(|e| e.to_lowercase());
    // Like Paddle: only active customers unless the status filter names more.
    let statuses = q.get("status").cloned().unwrap_or_else(|| "active".into());
    let items: Vec<Value> = s
        .customers
        .values()
        .filter(|c| statuses.split(',').any(|st| c["status"].as_str() == Some(st.trim())))
        .filter(|c| want.as_ref().is_none_or(|w| c["email"].as_str().map(str::to_lowercase).as_ref() == Some(w)))
        .cloned()
        .collect();
    data(json!(items))
}

async fn patch_customer(
    st: St,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(b): axum::Json<Value>,
) -> Response {
    if let Some(r) = gate(&st, &headers, "PATCH", format!("/customers/{id}")) {
        return r;
    }
    let mut s = st.lock().unwrap();
    let Some(c) = s.customers.get_mut(&id) else { return not_found("Customer") };
    if let Some(status) = b["status"].as_str() {
        c["status"] = json!(status);
    }
    data(c.clone())
}

async fn create_customer(st: St, headers: HeaderMap, axum::Json(b): axum::Json<Value>) -> Response {
    if let Some(r) = gate(&st, &headers, "POST", "/customers".into()) {
        return r;
    }
    let email = b["email"].as_str().unwrap_or("");
    if !email.contains('@') {
        return error(StatusCode::BAD_REQUEST, "invalid_field", "The email is invalid.");
    }
    let mut s = st.lock().unwrap();
    if s.customers.values().any(|c| c["email"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(email))) {
        return error(
            StatusCode::CONFLICT,
            "customer_already_exists",
            "customer email conflicts with customer of ID ctm_01existing",
        );
    }
    s.next += 1;
    let id = format!("ctm_01fake{:018}", s.next);
    let e = json!({ "id": id, "status": "active", "email": email, "name": null, "locale": "en", "created_at": rfc3339(now_s()) });
    s.customers.insert(id, e.clone());
    data(e)
}

async fn create_transaction(st: St, headers: HeaderMap, axum::Json(b): axum::Json<Value>) -> Response {
    if let Some(r) = gate(&st, &headers, "POST", "/transactions".into()) {
        return r;
    }
    let mut s = st.lock().unwrap();
    let price_id = b.pointer("/items/0/price_id").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(price) = s.prices.get(&price_id).cloned() else {
        return error(StatusCode::BAD_REQUEST, "invalid_field", "The price doesn't exist.");
    };
    let customer = b["customer_id"].as_str().unwrap_or("").to_string();
    if !customer.is_empty() && !s.customers.contains_key(&customer) {
        return error(StatusCode::BAD_REQUEST, "invalid_field", "The customer doesn't exist.");
    }
    if s.customers.get(&customer).is_some_and(|c| c["status"] == "archived") {
        return error(StatusCode::BAD_REQUEST, "invalid_field", "The customer is archived.");
    }
    s.next += 1;
    let id = format!("txn_01fake{:018}", s.next);
    let mut price = price;
    if let Some(Value::Object(m)) = s.tamper_price.clone() {
        for (k, v) in m {
            price[k] = v;
        }
    }
    let currency = price["unit_price"]["currency_code"].clone();
    let e = json!({
        "id": id, "status": "ready", "customer_id": customer, "address_id": null, "business_id": null,
        "custom_data": b["custom_data"], "currency_code": currency, "origin": "api", "subscription_id": null,
        "collection_mode": "automatic", "items": [{ "price": price, "quantity": 1 }],
        "details": totals(
            price["unit_price"]["amount"].as_str().unwrap().parse().unwrap(), 0, currency.as_str().unwrap()),
        "checkout": { "url": null }, "created_at": rfc3339(now_s()),
    });
    s.transactions.insert(id, e.clone());
    (StatusCode::CREATED, axum::Json(json!({ "data": e, "meta": { "request_id": "fake" } }))).into_response()
}

async fn list_transactions(st: St, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", "/transactions".into()) {
        return r;
    }
    let s = st.lock().unwrap();
    let any_of = |key: &str, v: &Value| q.get(key).is_none_or(|w| w.split(',').any(|x| v.as_str() == Some(x.trim())));
    let items: Vec<Value> = s
        .transactions
        .values()
        .filter(|t| any_of("subscription_id", &t["subscription_id"]) && any_of("origin", &t["origin"]))
        .cloned()
        .collect();
    // Transactions: 30 a page, at most.
    page(items, &q, 30, 30)
}

async fn fetch_transaction(st: St, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", format!("/transactions/{id}")) {
        return r;
    }
    let s = st.lock().unwrap();
    if s.fail_read_txn.as_deref() == Some(id.as_str()) {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "The fake fails this one read.");
    }
    match s.transactions.get(&id) {
        Some(t) => data(t.clone()),
        None => not_found("Transaction"),
    }
}

async fn patch_transaction(
    st: St,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(b): axum::Json<Value>,
) -> Response {
    if let Some(r) = gate(&st, &headers, "PATCH", format!("/transactions/{id}")) {
        return r;
    }
    let mut s = st.lock().unwrap();
    let refuse = s.refuse_txn_cancel;
    let fail = s.txn_cancel_status;
    let Some(t) = s.transactions.get_mut(&id) else { return not_found("Transaction") };
    if b["status"] == "canceled" {
        if let Some(code) = fail {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::TOO_MANY_REQUESTS);
            // The codes Paddle documents for each: a missing permission is not a rate limit.
            let (name, detail) = match code {
                401 => ("authentication_failed", "Authentication header included, but token was invalid."),
                403 => ("forbidden", "You aren't permitted to perform this action."),
                408 => ("request_timeout", "The request took too long."),
                _ => ("too_many_requests", "Too many requests were made."),
            };
            return error(status, name, detail);
        }
        if refuse {
            return error(StatusCode::CONFLICT, "transaction_locked", "A payment is being processed.");
        }
        // Paddle cancels only `draft`, `ready`, `billed`, and `past_due` ones, and not a `past_due`
        // one that is collected automatically (a card is retried, not cancelled); a payment being
        // made (`paid`) or made (`completed`) can't be cancelled either.
        let status = t["status"].as_str().unwrap_or("");
        let automatic = t["collection_mode"].as_str().unwrap_or("automatic") == "automatic";
        if !matches!(status, "draft" | "ready" | "billed" | "past_due" | "canceled")
            || (status == "past_due" && automatic)
        {
            return error(
                StatusCode::CONFLICT,
                "transaction_immutable",
                "A transaction in this state can't be canceled.",
            );
        }
        t["status"] = json!("canceled");
    }
    data(t.clone())
}

async fn fetch_subscription(st: St, headers: HeaderMap, Path(id): Path<String>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", format!("/subscriptions/{id}")) {
        return r;
    }
    match st.lock().unwrap().subscriptions.get(&id) {
        Some(e) => data(e.clone()),
        None => not_found("Subscription"),
    }
}

async fn cancel_subscription(
    st: St,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(b): axum::Json<Value>,
) -> Response {
    if let Some(r) = gate(&st, &headers, "POST", format!("/subscriptions/{id}/cancel")) {
        return r;
    }
    let mut s = st.lock().unwrap();
    let refuse = s.refuse_sub_cancel;
    let Some(e) = s.subscriptions.get_mut(&id) else { return not_found("Subscription") };
    if refuse {
        return error(StatusCode::CONFLICT, "subscription_locked_pending_changes", "Subscription has changes pending.");
    }
    if e["status"] == "canceled" {
        return error(StatusCode::CONFLICT, "subscription_locked_pending_changes", "Subscription is already canceled.");
    }
    // Paddle won't schedule a cancellation on a subscription whose payment is failing: it
    // must be cancelled at once (assumed from Paddle's rules for past-due subscriptions).
    if e["status"] == "past_due" && b["effective_from"] != "immediately" {
        return error(
            StatusCode::BAD_REQUEST,
            "subscription_update_when_past_due",
            "Subscription is past due: cancel it immediately.",
        );
    }
    if b["effective_from"] == "immediately" {
        e["status"] = json!("canceled");
        e["canceled_at"] = json!(rfc3339(now_s()));
        e["scheduled_change"] = Value::Null;
    } else {
        e["scheduled_change"] =
            json!({ "action": "cancel", "effective_at": e["current_billing_period"]["ends_at"], "resume_at": null });
    }
    data(e.clone())
}

async fn portal_session(
    st: St,
    headers: HeaderMap,
    Path(id): Path<String>,
    axum::Json(b): axum::Json<Value>,
) -> Response {
    if let Some(r) = gate(&st, &headers, "POST", format!("/customers/{id}/portal-sessions")) {
        return r;
    }
    let s = st.lock().unwrap();
    if !s.customers.contains_key(&id) {
        return not_found("Customer");
    }
    let sub = b["subscription_ids"][0].as_str().unwrap_or("sub_none");
    let e = json!({
        "id": "cpls_01fake", "customer_id": id, "urls": {
            "general": { "overview": format!("https://sandbox-customer-portal.paddle.com/cpl_01fake?token={id}") },
            "subscriptions": [{ "id": sub,
                "cancel_subscription": format!("https://sandbox-customer-portal.paddle.com/cancel/{sub}"),
                "update_subscription_payment_method": format!("https://sandbox-customer-portal.paddle.com/update/{sub}") }],
        },
        "created_at": rfc3339(now_s()),
    });
    (StatusCode::CREATED, axum::Json(json!({ "data": e, "meta": { "request_id": "fake" } }))).into_response()
}

async fn list_adjustments(st: St, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(r) = gate(&st, &headers, "GET", "/adjustments".into()) {
        return r;
    }
    let s = st.lock().unwrap();
    let want = q.get("transaction_id");
    let items: Vec<Value> = s
        .adjustments
        .iter()
        .filter(|a| want.is_none_or(|w| a["transaction_id"].as_str() == Some(w.as_str())))
        .cloned()
        .collect();
    // Adjustments: 50 a page, at most.
    page(items, &q, 50, 50)
}
