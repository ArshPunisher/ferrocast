//! Dodo Payments (Merchant of Record) for buyers outside India: API client, config from
//! env, Standard Webhooks signature verification, and pure mapping from Dodo's subscription and
//! payment entities to what the relay stores.
//! Docs: <https://docs.dodopayments.com/api-reference/introduction>

use std::time::Duration;

use base64::Engine as _;
use hmac::{Hmac, Mac};
use rsa::sha2::Sha256;
use serde_json::{Value, json};

use super::access::Plan;
use super::store::Synced;

/// A signed webhook is accepted this far from the relay's clock (seconds), either way.
pub const SIGNATURE_WINDOW_S: i64 = 300;
/// `metadata.product` sent on every Dodo checkout so Ferrocast events are distinct on a
/// shared Dodo business.
pub const PRODUCT_META: &str = "ferrocast";
/// Most signature parts accepted in `webhook-signature` (secret rotation needs 2-3, never hundreds).
const MAX_SIGS: usize = 16;

// ── Settings ─────────────────────────────────────────────────────────────────────────

/// Dodo settings read from env (`DODO_API_KEY`, `DODO_WEBHOOK_SECRET`, `DODO_MODE`,
/// `DODO_PRODUCT_MONTHLY`, `DODO_PRODUCT_YEARLY`). Debug output never reveals secrets.
#[derive(Clone, Default)]
pub struct DodoConfig {
    /// `DODO_MODE`: `test` or `live`; anything else (or unset) keeps Dodo off.
    pub mode: Option<String>,
    pub api_key: Option<String>,
    pub webhook_secret: Option<String>,
    pub product_monthly: Option<String>,
    pub product_yearly: Option<String>,
    /// `DODO_RETURN_URL`: optional override for post-checkout return URL (defaults to Paddle's).
    pub return_url: Option<String>,
    /// `DODO_API_URL`: tests point it at a fake.
    pub api_url: Option<String>,
}

impl std::fmt::Debug for DodoConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |o: &Option<String>| o.as_ref().map(|_| "<set>");
        f.debug_struct("DodoConfig")
            .field("mode", &self.mode)
            .field("api_key", &set(&self.api_key))
            .field("webhook_secret", &set(&self.webhook_secret))
            .field("product_monthly", &self.product_monthly)
            .field("product_yearly", &self.product_yearly)
            .field("return_url", &self.return_url)
            .field("api_url", &self.api_url)
            .finish()
    }
}

impl DodoConfig {
    pub fn from_env() -> DodoConfig {
        let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        DodoConfig {
            mode: env("DODO_MODE").map(|e| e.to_ascii_lowercase()),
            api_key: env("DODO_API_KEY"),
            webhook_secret: env("DODO_WEBHOOK_SECRET"),
            product_monthly: env("DODO_PRODUCT_MONTHLY"),
            product_yearly: env("DODO_PRODUCT_YEARLY"),
            return_url: env("DODO_RETURN_URL"),
            api_url: env("DODO_API_URL"),
        }
    }

    /// `test` or `live` when `DODO_MODE` is valid.
    pub fn mode_str(&self) -> Option<&'static str> {
        match self.mode.as_deref() {
            Some("test") => Some("test"),
            Some("live") => Some("live"),
            _ => None,
        }
    }

    /// Required environment variables that are unset or empty.
    pub fn missing_vars(&self) -> Vec<&'static str> {
        let missing = |o: &Option<String>| o.as_deref().is_none_or(str::is_empty);
        let mut out = Vec::new();
        if missing(&self.api_key) {
            out.push("DODO_API_KEY");
        }
        if missing(&self.webhook_secret) {
            out.push("DODO_WEBHOOK_SECRET");
        }
        if missing(&self.mode) {
            out.push("DODO_MODE");
        }
        if missing(&self.product_monthly) {
            out.push("DODO_PRODUCT_MONTHLY");
        }
        if missing(&self.product_yearly) {
            out.push("DODO_PRODUCT_YEARLY");
        }
        out
    }

    /// `true` when none of the five Dodo settings are present (Dodo intentionally off).
    pub fn is_unset(&self) -> bool {
        self.missing_vars().len() == 5
    }

    /// Why Dodo is unavailable, if so (for startup logs; never includes values or secrets).
    pub fn problem(&self) -> Option<String> {
        let missing = self.missing_vars();
        if !missing.is_empty() {
            return Some(format!("missing {}", missing.join(", ")));
        }
        let Some(mode) = self.mode_str() else {
            return Some("DODO_MODE must be test or live".into());
        };
        let key = self.api_key.as_deref().unwrap_or("");
        if (mode == "live" && key.starts_with("dodo_test_")) || (mode == "test" && key.starts_with("dodo_live_")) {
            return Some("DODO_API_KEY doesn't match DODO_MODE".into());
        }
        let secret = self.webhook_secret.as_deref().unwrap_or("");
        if decode_webhook_secret(secret).is_none() {
            return Some("DODO_WEBHOOK_SECRET isn't valid base64".into());
        }
        if self.product_monthly == self.product_yearly {
            return Some("DODO_PRODUCT_MONTHLY and DODO_PRODUCT_YEARLY must differ".into());
        }
        if let Some(u) = self.return_url.as_deref()
            && !super::paddle::checkout_url_ok(u, Some(u), mode != "live")
        {
            return Some("DODO_RETURN_URL must be an https address (http only for local test)".into());
        }
        None
    }

    /// Whether Dodo is fully configured and consistent.
    pub fn ready(&self) -> bool {
        self.problem().is_none()
    }

    pub fn api_base(&self) -> String {
        match (&self.api_url, self.mode_str()) {
            (Some(u), _) => u.trim_end_matches('/').to_string(),
            (None, Some("live")) => "https://live.dodopayments.com".into(),
            _ => "https://test.dodopayments.com".into(),
        }
    }

    pub fn product_id(&self, plan: Plan) -> Option<&str> {
        match plan {
            Plan::Monthly => self.product_monthly.as_deref(),
            Plan::Yearly => self.product_yearly.as_deref(),
        }
    }

    /// Maps a Dodo `product_id` back to Ferrocast's plan, if it is one of our two products.
    pub fn product_plan(&self, product_id: &str) -> Option<Plan> {
        if product_id.is_empty() {
            return None;
        }
        if self.product_monthly.as_deref() == Some(product_id) {
            Some(Plan::Monthly)
        } else if self.product_yearly.as_deref() == Some(product_id) {
            Some(Plan::Yearly)
        } else {
            None
        }
    }

    /// The return URL passed to Dodo checkout and customer portal sessions: `DODO_RETURN_URL`
    /// if set, else the same return page Paddle uses.
    pub fn return_url(&self, paddle_checkout_url: Option<&str>) -> Option<String> {
        let base = self.return_url.as_deref().or(paddle_checkout_url).unwrap_or(super::paddle::DEFAULT_CHECKOUT_URL);
        let override_base = self.return_url.as_deref().or(paddle_checkout_url);
        super::paddle::checkout_url_ok(base, override_base, self.mode_str() != Some("live")).then(|| base.to_string())
    }
}

/// Dodo's hosted checkout and customer portal links live on dodopayments.com hosts over HTTPS.
pub fn dodo_url_ok(u: &str) -> bool {
    url::Url::parse(u).ok().is_some_and(|u| {
        u.scheme() == "https"
            && u.username().is_empty()
            && u.password().is_none()
            && u.host_str().is_some_and(|h| h == "dodopayments.com" || h.ends_with(".dodopayments.com"))
    })
}

// ── Standard Webhooks signature ──────────────────────────────────────────────────────

fn decode_webhook_secret(secret: &str) -> Option<Vec<u8>> {
    let raw = secret.strip_prefix("whsec_").unwrap_or(secret);
    if raw.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD.decode(raw).ok().filter(|k| !k.is_empty())
}

/// Verifies a Standard Webhooks signature (`webhook-id`, `webhook-timestamp`,
/// `webhook-signature` with space-separated `v1,<base64>`). Signed payload is
/// `"{id}.{timestamp}.{raw body}"` with HMAC-SHA256 using `base64_decode(secret without "whsec_")`.
/// Rejects timestamps more than [`SIGNATURE_WINDOW_S`] seconds from `now_s`.
pub fn webhook_signature_ok(
    secret: &str,
    msg_id: &str,
    timestamp: &str,
    body: &[u8],
    signature_header: &str,
    now_s: i64,
) -> bool {
    use subtle::ConstantTimeEq;
    let Some(key) = decode_webhook_secret(secret) else { return false };
    if msg_id.is_empty()
        || msg_id.len() > 128
        || msg_id.chars().any(|c| c.is_whitespace() || c.is_control())
        || timestamp.is_empty()
        || !timestamp.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(ts) = timestamp.parse::<i64>() else { return false };
    if now_s.abs_diff(ts) > SIGNATURE_WINDOW_S.unsigned_abs() {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&key) else { return false };
    mac.update(msg_id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(body);
    let expected = mac.finalize().into_bytes();

    let mut sig_count = 0usize;
    let mut ok = false;
    for part in signature_header.split_whitespace() {
        sig_count += 1;
        if sig_count > MAX_SIGS {
            return false;
        }
        let Some((ver, b64)) = part.split_once(',') else { continue };
        if ver != "v1" {
            continue;
        }
        if let Ok(sig) = base64::engine::general_purpose::STANDARD.decode(b64) {
            ok |= bool::from(expected.as_slice().ct_eq(&sig));
        }
    }
    ok
}

/// Signs like Dodo (Standard Webhooks) for tests and the fake webhook sender: returns `v1,<b64>`.
pub fn sign_webhook(secret: &str, msg_id: &str, ts: i64, body: &[u8]) -> String {
    let Some(key) = decode_webhook_secret(secret) else { return String::new() };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(&key) else { return String::new() };
    mac.update(format!("{msg_id}.{ts}.").as_bytes());
    mac.update(body);
    format!("v1,{}", base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes()))
}

// ── API client ───────────────────────────────────────────────────────────────────────

/// Dodo refused a request, couldn't be reached, or sent an unreadable response.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DodoError {
    #[error("Dodo couldn't be reached: {0}")]
    Unreachable(String),
    /// Upstream HTTP status and truncated message (for internal tracing only, never exposed).
    #[error("Dodo said {0}: {1}")]
    Refused(u16, String),
    #[error("Dodo sent an answer the relay can't read")]
    BadAnswer,
}

impl DodoError {
    /// For logs: never includes Dodo's error text, which could carry customer PII or secrets.
    pub fn safe(&self) -> String {
        match self {
            DodoError::Unreachable(m) => format!("Dodo couldn't be reached: {m}"),
            DodoError::Refused(s, _) => format!("Dodo refused the request with status {s}"),
            DodoError::BadAnswer => self.to_string(),
        }
    }
}

#[derive(Clone)]
pub struct Dodo {
    http: reqwest::Client,
    base: String,
    api_key: String,
}

impl std::fmt::Debug for Dodo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dodo").field("base", &self.base).finish_non_exhaustive()
    }
}

impl Dodo {
    pub fn new(base: &str, api_key: &str) -> Dodo {
        Dodo {
            http: reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default(),
            base: base.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value, DodoError> {
        let mut req = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(&self.api_key);
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await.map_err(|e| DodoError::Unreachable(e.without_url().to_string()))?;
        let status = res.status().as_u16();
        let v: Value = res.json().await.map_err(|_| {
            if status >= 400 { DodoError::Refused(status, "no description".into()) } else { DodoError::BadAnswer }
        })?;
        if status >= 400 {
            let msg = v["message"].as_str().or_else(|| v["detail"].as_str()).unwrap_or("no description");
            return Err(DodoError::Refused(status, msg.chars().take(300).collect()));
        }
        Ok(v)
    }

    pub async fn create_checkout(&self, body: Value) -> Result<Value, DodoError> {
        self.call(reqwest::Method::POST, "/checkouts", &[], Some(body)).await
    }

    /// A checkout session's state (`payment_status`, `payment_id`).
    pub async fn fetch_checkout(&self, session_id: &str) -> Result<Value, DodoError> {
        self.call(reqwest::Method::GET, &format!("/checkouts/{}", path_safe_id(session_id)?), &[], None).await
    }

    pub async fn fetch_subscription(&self, id: &str) -> Result<Value, DodoError> {
        self.call(reqwest::Method::GET, &format!("/subscriptions/{}", path_id(id, "sub_")?), &[], None).await
    }

    pub async fn cancel_at_period_end(&self, id: &str) -> Result<Value, DodoError> {
        let path = format!("/subscriptions/{}", path_id(id, "sub_")?);
        self.call(reqwest::Method::PATCH, &path, &[], Some(json!({ "cancel_at_next_billing_date": true }))).await
    }

    pub async fn cancel_now(&self, id: &str) -> Result<Value, DodoError> {
        let path = format!("/subscriptions/{}", path_id(id, "sub_")?);
        self.call(reqwest::Method::PATCH, &path, &[], Some(json!({ "status": "cancelled" }))).await
    }

    /// A customer portal session. `send_email`: Dodo emails the link to the customer instead
    /// of us handing it out (for a caller we can't tie to the buyer's email).
    pub async fn create_portal_session(
        &self,
        customer_id: &str,
        return_url: &str,
        send_email: bool,
    ) -> Result<Value, DodoError> {
        let path = format!("/customers/{}/customer-portal/session", path_safe_id(customer_id)?);
        let email = if send_email { "true" } else { "false" };
        self.call(reqwest::Method::POST, &path, &[("return_url", return_url), ("send_email", email)], None).await
    }

    pub async fn fetch_payment(&self, id: &str) -> Result<Value, DodoError> {
        self.call(reqwest::Method::GET, &format!("/payments/{}", path_safe_id(id)?), &[], None).await
    }
}

fn path_safe_id(id: &str) -> Result<&str, DodoError> {
    if is_safe_id(id) { Ok(id) } else { Err(DodoError::Refused(400, "invalid Dodo id".into())) }
}

fn path_id<'a>(id: &'a str, prefix: &str) -> Result<&'a str, DodoError> {
    if is_id(id, prefix) { Ok(id) } else { Err(DodoError::Refused(400, "invalid Dodo id".into())) }
}

/// Safe URL-segment identifier (ASCII alphanumeric, `_`, `-`, 1..=128 bytes).
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Well-formed Dodo id with a specific prefix (`sub_`, `pay_`, etc.).
pub fn is_id(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix) && id.len() > prefix.len() && is_safe_id(id)
}

// ── Dodo entities → relay state ──────────────────────────────────────────────────────

fn time_ms(v: &Value) -> Option<i64> {
    v.as_str().and_then(crate::kick::rfc3339_ms).filter(|t| *t > 0)
}

/// A Dodo subscription entity mapped for access sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubView {
    pub id: String,
    pub synced: Synced,
    /// `past_due` fallback if no `current_end` was ever stored yet.
    pub fallback_end: Option<i64>,
    pub customer_id: Option<String>,
    pub currency: String,
    pub product_id: String,
    pub metadata: Value,
}

/// Maps a Dodo subscription object. `None` if it lacks a valid `subscription_id` or `status`.
///
/// | Dodo | stored | `current_end` | `cancel_at_end` |
/// |---|---|---|---|
/// | `active` | `active` | `next_billing_date` | `cancel_at_next_billing_date` |
/// | `past_due` | `past_due` | kept (`None`; fallback `previous_billing_date`) | `cancel_at_next_billing_date` |
/// | `on_hold` | `halted` | kept (`None`) | `cancel_at_next_billing_date` |
/// | `paused` | `paused` | kept (`None`) | `cancel_at_next_billing_date` |
/// | `cancelled` | `cancelled` | `next_billing_date` (or kept) | `true` |
/// | `expired` | `expired` | kept (`None`) | `true` |
/// | `failed` | `expired` | kept (`None`) | `false` |
/// | `pending` | `created` | `None` | `false` |
pub fn sub_view(v: &Value) -> Option<SubView> {
    let id = v["subscription_id"].as_str().filter(|id| is_id(id, "sub_"))?.to_string();
    let status = v["status"].as_str().filter(|s| !s.is_empty() && s.len() <= 32)?;
    let next_billing = time_ms(&v["next_billing_date"]);
    let prev_billing = time_ms(&v["previous_billing_date"]);
    let cancel_at_next = v["cancel_at_next_billing_date"].as_bool().unwrap_or(false);
    let (stored, current_end, cancel_at_end, fallback_end) = match status {
        "active" => ("active", next_billing, Some(cancel_at_next), None),
        "past_due" => ("past_due", None, Some(cancel_at_next), prev_billing),
        "on_hold" => ("halted", None, Some(cancel_at_next), None),
        "paused" => ("paused", None, Some(cancel_at_next), None),
        "cancelled" => ("cancelled", next_billing, Some(true), None),
        "expired" => ("expired", None, Some(true), None),
        "failed" => ("expired", None, Some(false), None),
        "pending" => ("created", None, Some(false), None),
        _ => ("created", None, Some(false), None),
    };
    let customer_id =
        v.pointer("/customer/customer_id").and_then(Value::as_str).filter(|c| is_safe_id(c)).map(String::from);
    let currency = v["currency"].as_str().filter(|c| !c.is_empty()).unwrap_or("USD").to_ascii_uppercase();
    let product_id = v["product_id"].as_str().unwrap_or("").to_string();
    Some(SubView {
        id,
        synced: Synced { status: stored.to_string(), current_end, cancel_at_end },
        fallback_end,
        customer_id,
        currency,
        product_id,
        metadata: v["metadata"].clone(),
    })
}

/// Summarises a Dodo payment's refunds (`GET /payments/{id}`): `(is_full_refund, refund_rows)`.
/// Sums succeeded refunds (ignoring pending/failed); also treats `refund_status == "full"` as full.
pub fn payment_refunds(payment: &Value, fallback_paid: i64) -> (bool, Vec<(String, i64, String, i64)>) {
    let paid = payment["total_amount"].as_i64().unwrap_or(fallback_paid);
    let mut rows = Vec::new();
    let mut succeeded_sum: i64 = 0;
    if let Some(list) = payment["refunds"].as_array() {
        for r in list {
            let Some(id) = r["refund_id"].as_str().filter(|i| is_safe_id(i)) else { continue };
            let Some(amount) = r["amount"].as_i64().filter(|a| *a >= 0) else { continue };
            let status: String = r["status"].as_str().unwrap_or("").chars().take(32).collect();
            let at = time_ms(&r["created_at"]).unwrap_or_else(crate::now_ms);
            if status == "succeeded" {
                succeeded_sum = succeeded_sum.saturating_add(amount);
            }
            rows.push((id.to_string(), amount, status, at));
        }
    }
    let full = payment["refund_status"].as_str() == Some("full") || (paid > 0 && succeeded_sum >= paid);
    (full, rows)
}
