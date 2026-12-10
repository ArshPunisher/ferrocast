//! Paddle Billing (v2) for buyers outside India: a small API client, the webhook signature
//! check, and the pure mapping from Paddle's subscription and transaction entities to what
//! the relay keeps. Paddle is the merchant of record (it takes the money, charges the buyer's
//! local tax and sends invoices); the relay owns access, exactly as with Razorpay.
//! Docs: <https://developer.paddle.com/api-reference/overview>
//!
//! Paddle's subscription ids (`sub_01…`) and Razorpay's (`sub_…`) share a prefix, so nothing
//! here or elsewhere tells them apart by the id: `pro_subs.gateway` does.

use std::time::Duration;

use hmac::{Hmac, Mac};
use rsa::sha2::Sha256;
use serde_json::{Value, json};

use super::access::Plan;
use super::store::Synced;

/// A signed webhook is accepted this far from the relay's clock (seconds), either way.
pub const SIGNATURE_WINDOW_S: i64 = 300;
/// Where Paddle's default payment link points: the site's checkout page (apps/site).
pub const DEFAULT_CHECKOUT_URL: &str = "https://ferrocast.clearcraftlabs.com/checkout/";

// ── Settings ─────────────────────────────────────────────────────────────────────────

/// Paddle settings, read from the environment at start (`deploy/paddle-keys.sh` writes them on
/// the server). Paddle is off unless `PADDLE_ENV` is set and every value fits it. Debug output
/// never shows the secrets.
#[derive(Clone, Default)]
pub struct PaddleConfig {
    /// `PADDLE_ENV`: `sandbox` or `live`; anything else (or unset) means Paddle is off.
    pub env: Option<String>,
    pub api_key: Option<String>,
    pub webhook_secret: Option<String>,
    /// The public Paddle.js token the `/checkout/` page uses.
    pub client_token: Option<String>,
    /// Ferrocast Pro's product (`pro_01…`), for the prices made for sales and codes.
    pub product_id: Option<String>,
    pub price_monthly: Option<String>,
    pub price_yearly: Option<String>,
    /// `PADDLE_CHECKOUT_URL`: where a buyer pays (tests and staging override it).
    pub checkout_url: Option<String>,
    /// `PADDLE_API_URL`: tests point it at a fake.
    pub api_url: Option<String>,
}

impl std::fmt::Debug for PaddleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |o: &Option<String>| o.as_ref().map(|_| "<set>");
        f.debug_struct("PaddleConfig")
            .field("env", &self.env)
            .field("api_key", &set(&self.api_key))
            .field("webhook_secret", &set(&self.webhook_secret))
            .field("client_token", &set(&self.client_token))
            .field("product_id", &self.product_id)
            .field("price_monthly", &self.price_monthly)
            .field("price_yearly", &self.price_yearly)
            .field("checkout_url", &self.checkout_url)
            .field("api_url", &self.api_url)
            .finish()
    }
}

impl PaddleConfig {
    pub fn from_env() -> PaddleConfig {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        PaddleConfig {
            env: env("PADDLE_ENV").map(|e| e.to_ascii_lowercase()),
            api_key: env("PADDLE_API_KEY"),
            webhook_secret: env("PADDLE_WEBHOOK_SECRET"),
            client_token: env("PADDLE_CLIENT_TOKEN"),
            product_id: env("PADDLE_PRODUCT_ID"),
            price_monthly: env("PADDLE_PRICE_MONTHLY"),
            price_yearly: env("PADDLE_PRICE_YEARLY"),
            checkout_url: env("PADDLE_CHECKOUT_URL"),
            api_url: env("PADDLE_API_URL"),
        }
    }

    /// `sandbox` or `live`.
    pub fn mode(&self) -> Option<&'static str> {
        match self.env.as_deref() {
            Some("sandbox") => Some("sandbox"),
            Some("live") => Some("live"),
            _ => None,
        }
    }

    /// Why Paddle can't be asked anything, if so: the settings the API client needs. A bad
    /// checkout page address is not among them (see [`PaddleConfig::problem`]).
    pub fn api_problem(&self) -> Option<&'static str> {
        let Some(mode) = self.mode() else {
            return Some(if self.env.is_some() {
                "PADDLE_ENV must be sandbox or live"
            } else {
                "PADDLE_ENV isn't set"
            });
        };
        let (key_prefix, token_prefix) = if mode == "live" { ("pdl_live_", "live_") } else { ("pdl_sdbx_", "test_") };
        let missing = |o: &Option<String>| o.as_deref().is_none_or(str::is_empty);
        if missing(&self.api_key)
            || missing(&self.webhook_secret)
            || missing(&self.client_token)
            || missing(&self.product_id)
            || missing(&self.price_monthly)
            || missing(&self.price_yearly)
        {
            return Some("a Paddle setting is missing");
        }
        if !self.api_key.as_deref().unwrap_or("").starts_with(key_prefix) {
            return Some("PADDLE_API_KEY doesn't match PADDLE_ENV");
        }
        if !self.client_token.as_deref().unwrap_or("").starts_with(token_prefix) {
            return Some("PADDLE_CLIENT_TOKEN doesn't match PADDLE_ENV");
        }
        None
    }

    /// Why Paddle takes no new checkouts, if so (for the start-up log; never a secret): any
    /// [`PaddleConfig::api_problem`], or a payment page that can't be linked to, which would only
    /// be found out after a buyer's transaction was made.
    pub fn problem(&self) -> Option<&'static str> {
        if let Some(p) = self.api_problem() {
            return Some(p);
        }
        if self.checkout_url.is_some() && self.checkout_link("txn_check").is_none() {
            return Some("PADDLE_CHECKOUT_URL must be an https address (http only for a local sandbox page)");
        }
        None
    }

    /// Whether Paddle can take new checkouts.
    pub fn ready(&self) -> bool {
        self.problem().is_none()
    }

    /// Whether the relay can ask Paddle about subscriptions it already has (cancel, refresh,
    /// restore, the daily check): a bad checkout page address doesn't stop those.
    pub fn api_ready(&self) -> bool {
        self.api_problem().is_none()
    }

    pub fn api_base(&self) -> String {
        match (&self.api_url, self.mode()) {
            (Some(u), _) => u.trim_end_matches('/').to_string(),
            (None, Some("live")) => "https://api.paddle.com".into(),
            _ => "https://sandbox-api.paddle.com".into(),
        }
    }

    pub fn price_id(&self, plan: Plan) -> Option<&str> {
        match plan {
            Plan::Monthly => self.price_monthly.as_deref(),
            Plan::Yearly => self.price_yearly.as_deref(),
        }
    }

    /// The buyer's payment page, `?_ptxn=` added.
    pub fn checkout_link(&self, txn: &str) -> Option<String> {
        let base = self.checkout_url.as_deref().unwrap_or(DEFAULT_CHECKOUT_URL);
        let mut u = url::Url::parse(base).ok()?;
        u.query_pairs_mut().append_pair("_ptxn", txn);
        checkout_url_ok(u.as_str(), self.checkout_url.as_deref(), self.mode() != Some("live")).then(|| u.to_string())
    }
}

/// The payment page must be on the site's own host (or the one the settings name, in tests and
/// staging), over https and without credentials in the address. `local_http`: a plain-http page
/// on this machine (`localhost`, `127.0.0.1`, `::1`) is fine too, for a sandbox or tests; never
/// for live money.
pub fn checkout_url_ok(u: &str, override_base: Option<&str>, local_http: bool) -> bool {
    let Ok(u) = url::Url::parse(u) else { return false };
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let host = u.host_str().unwrap_or("");
    if host == "ferrocast.clearcraftlabs.com" {
        return u.scheme() == "https";
    }
    let same_host = override_base
        .and_then(|b| url::Url::parse(b).ok())
        .is_some_and(|b| b.host_str() == Some(host) && !host.is_empty());
    let local = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    same_host && (u.scheme() == "https" || (local_http && u.scheme() == "http" && local))
}

/// Paddle's own pages (the customer portal) live on paddle.com hosts.
pub fn paddle_url_ok(u: &str) -> bool {
    url::Url::parse(u).ok().is_some_and(|u| {
        u.scheme() == "https" && u.host_str().is_some_and(|h| h == "paddle.com" || h.ends_with(".paddle.com"))
    })
}

// ── Webhook signature ────────────────────────────────────────────────────────────────

/// `Paddle-Signature: ts=<unix seconds>;h1=<hex>[;h1=<hex>…]`: `h1` is the hex HMAC-SHA256 of
/// `"{ts}:{raw body}"` with the notification secret (several while a secret is being rotated).
/// Accepts when any `h1` matches (compared in constant time) and `ts` is within
/// [`SIGNATURE_WINDOW_S`] of `now_s`. An empty secret, a missing or doubled `ts`, or no `h1`
/// never matches.
pub fn webhook_signature_ok(secret: &str, body: &[u8], header: &str, now_s: i64) -> bool {
    use subtle::ConstantTimeEq;
    if secret.is_empty() {
        return false;
    }
    let mut ts: Option<&str> = None;
    let mut sigs: Vec<Vec<u8>> = Vec::new();
    let mut h1_parts = 0usize;
    for part in header.split(';') {
        let Some((k, v)) = part.trim().split_once('=') else { return false };
        match k.trim() {
            "ts" => {
                if ts.replace(v.trim()).is_some() {
                    return false;
                }
            }
            "h1" => {
                // Anybody can send this header: a rotation needs two or three digests, never
                // hundreds.
                h1_parts += 1;
                if h1_parts > MAX_H1 {
                    return false;
                }
                if let Some(b) = hex(v.trim()) {
                    sigs.push(b);
                }
            }
            _ => {}
        }
    }
    let Some(ts_s) = ts.and_then(|t| t.parse::<i64>().ok()) else { return false };
    // `abs_diff` can't overflow, whatever `ts` the sender claims.
    if sigs.is_empty() || now_s.abs_diff(ts_s) > SIGNATURE_WINDOW_S.unsigned_abs() {
        return false;
    }
    let Some(ts_txt) = ts else { return false };
    // The body is hashed once; every `h1` is compared against it in constant time.
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return false };
    mac.update(ts_txt.as_bytes());
    mac.update(b":");
    mac.update(body);
    let expected = mac.finalize().into_bytes();
    let mut ok = false;
    for sig in &sigs {
        ok |= bool::from(expected.as_slice().ct_eq(sig));
    }
    ok
}

/// The most `h1` digests a signature header may carry.
const MAX_H1: usize = 8;

fn hex(s: &str) -> Option<Vec<u8>> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect()
}

/// Signs like Paddle does (tests, and the fake's webhook sender): the whole header value.
pub fn sign_header(secret: &str, ts: i64, body: &[u8]) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return String::new() };
    mac.update(format!("{ts}:").as_bytes());
    mac.update(body);
    let h1: String = mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    format!("ts={ts};h1={h1}")
}

// ── API client ───────────────────────────────────────────────────────────────────────

/// Paddle refused a request, or couldn't be reached, or sent something unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PaddleError {
    #[error("Paddle couldn't be reached: {0}")]
    Unreachable(String),
    /// Paddle's own status and error detail.
    #[error("Paddle said {0}: {1}")]
    Refused(u16, String),
    #[error("Paddle sent an answer the relay can't read")]
    BadAnswer,
}

impl PaddleError {
    /// For logs: never Paddle's error text, which may repeat a buyer's email or other field.
    pub fn safe(&self) -> String {
        match self {
            PaddleError::Unreachable(m) => format!("Paddle couldn't be reached: {m}"),
            PaddleError::Refused(s, _) => format!("Paddle refused the request with status {s}"),
            PaddleError::BadAnswer => self.to_string(),
        }
    }
}

#[derive(Clone)]
pub struct Paddle {
    http: reqwest::Client,
    base: String,
    api_key: String,
}

impl std::fmt::Debug for Paddle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paddle").field("base", &self.base).finish_non_exhaustive()
    }
}

impl Paddle {
    pub fn new(base: &str, api_key: &str) -> Paddle {
        Paddle {
            http: reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default(),
            base: base.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        }
    }

    /// One call; the answer's `data`.
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, PaddleError> {
        Ok(self.call_envelope(method, path, query, body).await?["data"].clone())
    }

    /// The whole answer (`data` and `meta`), for lists that are paged.
    async fn call_envelope(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, PaddleError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.api_key)
            .header("Paddle-Version", "1");
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.map_err(|e| PaddleError::Unreachable(e.without_url().to_string()))?;
        let status = res.status().as_u16();
        let v: Value = res.json().await.map_err(|_| {
            if status >= 400 { PaddleError::Refused(status, "no description".into()) } else { PaddleError::BadAnswer }
        })?;
        if status >= 400 {
            let d = v.pointer("/error/detail").and_then(Value::as_str).unwrap_or("no description");
            return Err(PaddleError::Refused(status, d.chars().take(300).collect()));
        }
        if v.get("data").is_none() {
            return Err(PaddleError::BadAnswer);
        }
        Ok(v)
    }

    /// Every item of a paged list: follows `meta.pagination.next` (a URL carrying the cursor).
    /// Stops after [`MAX_PAGES`], which no honest transaction comes near.
    async fn list_all(&self, path: &str, query: &[(&str, &str)]) -> Result<Vec<Value>, PaddleError> {
        let mut out = Vec::new();
        let mut after = String::new();
        for _ in 0..MAX_PAGES {
            let mut q: Vec<(&str, &str)> = query.to_vec();
            if !after.is_empty() {
                q.push(("after", after.as_str()));
            }
            let v = self.call_envelope(reqwest::Method::GET, path, &q, None).await?;
            out.extend(v["data"].as_array().cloned().unwrap_or_default());
            let page = &v["meta"]["pagination"];
            let next = page["next"]
                .as_str()
                .and_then(|u| url::Url::parse(u).ok())
                .and_then(|u| u.query_pairs().find(|(k, _)| k == "after").map(|(_, v)| v.into_owned()));
            match (page["has_more"].as_bool(), next) {
                (Some(true), Some(n)) if n != after => after = n,
                _ => return Ok(out),
            }
        }
        Err(PaddleError::BadAnswer)
    }

    pub async fn fetch_price(&self, id: &str) -> Result<Value, PaddleError> {
        self.call(reqwest::Method::GET, &format!("/prices/{}", path_id(id, "pri_")?), &[], None).await
    }

    /// Makes a price (free; Paddle keeps it). Body as in Paddle's Create Price.
    pub async fn create_price(&self, body: Value) -> Result<Value, PaddleError> {
        self.call(reqwest::Method::POST, "/prices", &[], Some(body)).await
    }

    /// The buyer's customer record (Paddle keeps one per email), made if there isn't one. An
    /// archived record is made active again: Paddle won't sell to an archived customer, and
    /// won't make a second one with the same address.
    pub async fn find_or_create_customer(&self, email: &str) -> Result<String, PaddleError> {
        let lookup = || async {
            let list = self
                .call(reqwest::Method::GET, "/customers", &[("email", email), ("status", "active,archived")], None)
                .await?;
            let Some(c) = list
                .as_array()
                .into_iter()
                .flatten()
                .find(|c| c["email"].as_str().is_some_and(|e| e.eq_ignore_ascii_case(email)))
            else {
                return Ok(None);
            };
            let Some(id) = c["id"].as_str().filter(|id| is_id(id, "ctm_")).map(String::from) else {
                return Err(PaddleError::BadAnswer);
            };
            if c["status"].as_str() == Some("archived") {
                let path = format!("/customers/{id}");
                self.call(reqwest::Method::PATCH, &path, &[], Some(json!({ "status": "active" }))).await?;
            }
            Ok(Some(id))
        };
        if let Some(id) = lookup().await? {
            return Ok(id);
        }
        match self.call(reqwest::Method::POST, "/customers", &[], Some(json!({ "email": email }))).await {
            Ok(v) => v["id"].as_str().filter(|id| is_id(id, "ctm_")).map(String::from).ok_or(PaddleError::BadAnswer),
            // The address exists already (a race): read it again.
            Err(PaddleError::Refused(409, _)) => lookup().await?.ok_or(PaddleError::BadAnswer),
            Err(e) => Err(e),
        }
    }

    pub async fn create_transaction(&self, body: Value) -> Result<Value, PaddleError> {
        self.call(reqwest::Method::POST, "/transactions", &[], Some(body)).await
    }

    pub async fn fetch_transaction(&self, id: &str) -> Result<Value, PaddleError> {
        self.call(reqwest::Method::GET, &format!("/transactions/{}", path_id(id, "txn_")?), &[], None).await
    }

    /// The transactions of one subscription, oldest first: the first is the one that made it.
    /// Paddle returns at most 30 a page (a larger `per_page` is clamped to it), the oldest first.
    pub async fn subscription_transactions(&self, sub: &str) -> Result<Vec<Value>, PaddleError> {
        let sub = path_id(sub, "sub_")?;
        let q = [("subscription_id", sub), ("order_by", "id[ASC]"), ("per_page", "30")];
        let v = self.call(reqwest::Method::GET, "/transactions", &q, None).await?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    /// Cancels a transaction nobody paid (best effort: Paddle only allows it in some states).
    pub async fn cancel_transaction(&self, id: &str) -> Result<Value, PaddleError> {
        let path = format!("/transactions/{}", path_id(id, "txn_")?);
        self.call(reqwest::Method::PATCH, &path, &[], Some(json!({ "status": "canceled" }))).await
    }

    pub async fn fetch_subscription(&self, id: &str) -> Result<Value, PaddleError> {
        self.call(reqwest::Method::GET, &format!("/subscriptions/{}", path_id(id, "sub_")?), &[], None).await
    }

    /// Stops renewing: at the end of the paid period, or `immediately`.
    pub async fn cancel_subscription(&self, id: &str, immediately: bool) -> Result<Value, PaddleError> {
        let when = if immediately { "immediately" } else { "next_billing_period" };
        let path = format!("/subscriptions/{}/cancel", path_id(id, "sub_")?);
        self.call(reqwest::Method::POST, &path, &[], Some(json!({ "effective_from": when }))).await
    }

    /// A signed-in link to Paddle's customer portal (invoices, payment method, cancel).
    pub async fn create_portal_session(&self, customer: &str, sub: &str) -> Result<Value, PaddleError> {
        let path = format!("/customers/{}/portal-sessions", path_id(customer, "ctm_")?);
        self.call(reqwest::Method::POST, &path, &[], Some(json!({ "subscription_ids": [path_id(sub, "sub_")?] }))).await
    }

    /// Every adjustment (refund, credit, chargeback) on a transaction.
    pub async fn transaction_adjustments(&self, txn: &str) -> Result<Vec<Value>, PaddleError> {
        let txn = path_id(txn, "txn_")?;
        // 50 is Paddle's page size for adjustments; the rest comes with the cursor. Missing a refund
        // would make a full refund look partial and leave the subscription renewing.
        self.list_all("/adjustments", &[("transaction_id", txn), ("per_page", "50")]).await
    }
}

/// Pages of a list that are read before giving up (50 adjustments each).
const MAX_PAGES: usize = 40;

/// Ids go into URL paths: only Paddle's own id characters and the expected prefix.
fn path_id<'a>(id: &'a str, prefix: &str) -> Result<&'a str, PaddleError> {
    if is_id(id, prefix) { Ok(id) } else { Err(PaddleError::Refused(400, "that isn't a Paddle id".into())) }
}

/// Is this a well-formed Paddle id with the given prefix (`sub_`, `txn_`, `ctm_`, `pri_`)?
pub fn is_id(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix)
        && id.len() > prefix.len()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ── Paddle's entities → what the relay keeps ─────────────────────────────────────────

/// A Paddle money amount (a string of minor units, `"1300"`) or a number.
pub fn minor(v: &Value) -> Option<i64> {
    match v {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

fn time_ms(v: &Value) -> Option<i64> {
    v.as_str().and_then(crate::kick::rfc3339_ms).filter(|t| *t > 0)
}

/// A Paddle subscription entity, read for access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubView {
    pub id: String,
    /// What the relay stores: Paddle's `canceled` spelled `cancelled`, `trialing` as `active`.
    pub synced: Synced,
    /// `past_due` only: the start of the unpaid period, the end to fall back on when the
    /// subscription has never had a paid one.
    pub fallback_end: Option<i64>,
    pub customer_id: Option<String>,
    pub currency: String,
    pub price_id: String,
    pub product_id: String,
    pub plan: Option<Plan>,
    pub custom: Value,
}

/// Maps a Paddle subscription entity. `None` if it has no usable id or status.
///
/// | Paddle | stored | `current_end` | `cancel_at_end` |
/// |---|---|---|---|
/// | `active`, `trialing` | `active` | the period's end | a scheduled cancel or pause |
/// | `past_due` | `past_due` | **not moved** (the last paid end stays; only the grace follows) | as scheduled |
/// | `paused` | `paused` | kept | false |
/// | `canceled` | `cancelled` | the earlier of the period's end and `canceled_at` | true |
///
/// A late renewal must never buy a free cycle: Paddle may roll the billing period forward
/// while it retries the card, so `past_due` leaves `current_end` alone.
pub fn sub_view(v: &Value) -> Option<SubView> {
    let id = v["id"].as_str().filter(|id| is_id(id, "sub_"))?.to_string();
    let status = v["status"].as_str().filter(|s| !s.is_empty() && s.len() <= 32)?;
    let sched = v.pointer("/scheduled_change/action").and_then(Value::as_str);
    let ending = matches!(sched, Some("cancel" | "pause"));
    let period_end = time_ms(&v.pointer("/current_billing_period/ends_at").cloned().unwrap_or(Value::Null));
    let period_start = time_ms(&v.pointer("/current_billing_period/starts_at").cloned().unwrap_or(Value::Null));
    // Paddle sets `first_billed_at` once it has charged the subscription. Without it nothing was
    // ever paid, so a failing payment gets no grace.
    let billed = time_ms(&v["first_billed_at"]).is_some();
    let canceled_at = time_ms(&v["canceled_at"]);
    let (stored, current_end, cancel_at_end, fallback_end) = match status {
        "active" | "trialing" => ("active", period_end, Some(ending), None),
        "past_due" => ("past_due", None, Some(ending), period_start.filter(|_| billed)),
        "paused" => ("paused", None, Some(false), None),
        "canceled" => {
            let end = match (period_end, canceled_at) {
                (Some(e), Some(c)) => Some(e.min(c)),
                (e, c) => e.or(c),
            };
            ("cancelled", end, Some(true), None)
        }
        other => (other, None, None, None),
    };
    let plan = match v.pointer("/items/0/price/billing_cycle/interval").and_then(Value::as_str) {
        Some("month") => Some(Plan::Monthly),
        Some("year") => Some(Plan::Yearly),
        _ => None,
    };
    Some(SubView {
        id,
        synced: Synced { status: stored.to_string(), current_end, cancel_at_end },
        fallback_end,
        customer_id: v["customer_id"].as_str().filter(|c| is_id(c, "ctm_")).map(String::from),
        currency: v["currency_code"].as_str().unwrap_or("").to_ascii_uppercase(),
        price_id: v.pointer("/items/0/price/id").and_then(Value::as_str).unwrap_or("").to_string(),
        product_id: v.pointer("/items/0/price/product_id").and_then(Value::as_str).unwrap_or("").to_string(),
        plan,
        custom: v["custom_data"].clone(),
    })
}

/// What a completed transaction charged: (gross total, tax, currency), minor units.
pub fn txn_totals(txn: &Value) -> Option<(i64, i64, String)> {
    let t = txn.pointer("/details/totals")?;
    let total = minor(&t["grand_total"]).or_else(|| minor(&t["total"]))?;
    let currency = txn["currency_code"].as_str().or_else(|| t["currency_code"].as_str())?.to_ascii_uppercase();
    Some((total, minor(&t["tax"]).unwrap_or(0), currency))
}

/// One adjustment the relay keeps: (id, amount, status, at ms). Only refunds and chargebacks
/// count; credits are ignored.
pub fn adjustment_row(a: &Value) -> Option<(String, i64, String, i64)> {
    if !matches!(a["action"].as_str(), Some("refund" | "chargeback")) {
        return None;
    }
    let id = a["id"].as_str().filter(|i| is_id(i, "adj_"))?.to_string();
    let amount = minor(&a.pointer("/totals/total").cloned().unwrap_or(Value::Null))?;
    let status = a["status"].as_str().unwrap_or("").chars().take(32).collect();
    Some((id, amount, status, time_ms(&a["created_at"]).unwrap_or_else(crate::now_ms)))
}

/// Whether the adjustments refund the transaction in full: approved refunds and chargebacks
/// that add up to `paid`, or one Paddle itself calls a full adjustment. Credits, rejected and
/// pending ones don't count. A partial (goodwill) refund keeps Pro.
pub fn fully_refunded(adjustments: &[Value], paid: i64) -> bool {
    let counts = |a: &&Value| {
        matches!(a["action"].as_str(), Some("refund" | "chargeback")) && a["status"].as_str() == Some("approved")
    };
    let total: i64 = adjustments
        .iter()
        .filter(counts)
        .filter_map(|a| minor(&a.pointer("/totals/total").cloned().unwrap_or(Value::Null)))
        .sum();
    (paid > 0 && total >= paid) || adjustments.iter().filter(counts).any(|a| a["type"].as_str() == Some("full"))
}

/// Does this Paddle price charge exactly `amount` in `currency`, with nothing that changes it for
/// some buyers (a country override of the unit price) or delays it (a trial)? What the relay
/// quoted is what Paddle charges only then.
pub fn charges_exactly(price: &Value, amount: i64, currency: &str) -> bool {
    let no_overrides = match &price["unit_price_overrides"] {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        _ => false,
    };
    minor(&price["unit_price"]["amount"]) == Some(amount)
        && price["unit_price"]["currency_code"].as_str() == Some(currency)
        && no_overrides
        && price["trial_period"].is_null()
}

/// The interval Paddle bills a price at, as Pro's plan.
pub fn price_plan(price: &Value) -> Option<Plan> {
    if price.pointer("/billing_cycle/frequency").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    match price.pointer("/billing_cycle/interval").and_then(Value::as_str) {
        Some("month") => Some(Plan::Monthly),
        Some("year") => Some(Plan::Yearly),
        _ => None,
    }
}
