//! Ferrocast Pro through Paddle Billing: checkout, the webhook, refresh, cancel, the billing
//! portal, restore and the daily re-check. The same shape as the Razorpay side in `mod.rs`:
//! Paddle owns the money, the relay owns access, and every event re-reads the entity from
//! Paddle's API before anything is written, so a duplicate, forged-looking or out-of-order
//! event can't leave access wrong. Webhooks are verified on the raw body (HMAC-SHA256,
//! constant time, 5-minute window) and handled once per event id (`pdl:{event_id}`).
//!
//! The flow of a purchase: `POST /v1/pro/checkout {gateway:"paddle"}` makes a Paddle
//! transaction for the buyer and keeps it in `paddle_checkouts`; the buyer pays on the site's
//! `/checkout/` page; Paddle sends `transaction.completed` and `subscription.created`
//! (either first); both lead to [`settle`], which makes the `pro_subs` row, links it to the
//! install or account that asked, and records the payment. Renewals, a card that fails
//! (`past_due`), a pause, a cancel and a refund arrive the same way.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::access::{self, Plan};
use super::paddle::{self, Paddle, PaddleError};
use super::paddle_store::{Checkout, PaddlePay, PaddleSub, SubPriceIn};
use super::store::{Applied, GATEWAY_PADDLE, SubRow, Synced};
use super::{Owner, PRODUCT, email_hash, email_key, err, pricing};
use crate::{ApiError, AppState, now_ms};

/// Checkouts waiting to be paid are re-read daily for this long after they were made.
pub const CHECKOUT_RECHECK_MS: i64 = 48 * 3_600_000;

/// A waiting checkout older than this that Paddle can't or won't cancel (a failed card or 3-D
/// Secure leaves the transaction in a state Paddle won't cancel, or Paddle was switched off) stops
/// blocking its owner: it is let go here, after one last look. It stays findable by its
/// transaction id, so a payment made on it later still becomes the owner's subscription.
pub const CHECKOUT_STALE_MS: i64 = CHECKOUT_RECHECK_MS;

/// A paid checkout whose payment row is missing is looked for this long (the payment event may be
/// lost for good, and Paddle's retries are long over).
pub(crate) const PAYMENT_RECHECK_MS: i64 = 90 * 86_400_000;

// ── Client and errors ────────────────────────────────────────────────────────────────

fn unavailable() -> ApiError {
    err(StatusCode::SERVICE_UNAVAILABLE, "paddle_unavailable", "Paying in US dollars isn't set up on this relay yet.")
        .hint("Pay in rupees instead, or try again later. Nothing was charged.")
}

pub(crate) fn upstream(e: &PaddleError) -> ApiError {
    tracing::warn!(error = %e.safe(), "Paddle call failed");
    err(StatusCode::BAD_GATEWAY, "paddle_unavailable", "Paddle, our payment provider, didn't answer properly.")
        .hint("Try again in a minute. You haven't been charged for anything that failed.")
}

/// Paddle can take checkouts here: every setting there and consistent with `PADDLE_ENV`, and
/// the email key that hashes the buyer's address.
pub(crate) fn available(st: &AppState) -> bool {
    st.paddle_cfg.ready() && st.billing_cfg.email_key.as_deref().is_some_and(|k| !k.is_empty())
}

/// Paddle can be asked about subscriptions the relay already keeps: the same, but a bad checkout
/// page address doesn't count. Cancelling, refreshing, restoring and the daily check use this,
/// so a mistyped address stops new checkouts and never the people who already pay.
pub(crate) fn api_available(st: &AppState) -> bool {
    st.paddle_cfg.api_ready() && st.billing_cfg.email_key.as_deref().is_some_and(|k| !k.is_empty())
}

pub(crate) fn client(st: &AppState) -> Result<&Paddle, ApiError> {
    st.billing
        .paddle
        .get_or_init(|| {
            let c = &st.paddle_cfg;
            match (c.api_ready(), &c.api_key) {
                (true, Some(key)) => Some(Paddle::new(&c.api_base(), key)),
                _ => None,
            }
        })
        .as_ref()
        .ok_or_else(unavailable)
}

fn gone(what: &str) -> ApiError {
    err(StatusCode::BAD_GATEWAY, "paddle_unavailable", format!("Paddle sent {what} the relay can't use."))
        .hint("Try again in a minute. You haven't been charged for anything that failed.")
}

// ── Prices ───────────────────────────────────────────────────────────────────────────

fn dollars(cents: i64) -> String {
    if cents % 100 == 0 { format!("US${}", cents / 100) } else { format!("US${}.{:02}", cents / 100, cents % 100) }
}

/// The Paddle price that charges `amount` (cents) for `plan`: the configured one for the
/// default price, else one the relay made before, else a new one (free).
pub(crate) async fn price_for(
    st: &AppState,
    pdl: &Paddle,
    plan: Plan,
    currency: &str,
    amount: i64,
) -> Result<String, ApiError> {
    if currency == "USD"
        && amount == plan.amount_usd_cents()
        && let Some(id) = st.paddle_cfg.price_id(plan)
    {
        return Ok(id.to_string());
    }
    let cached = || st.db.paddle_price(plan, currency, amount).map_err(ApiError::db);
    if let Some(id) = cached()? {
        return Ok(id);
    }
    let _one_at_a_time = st.billing.price_lock.lock().await;
    if let Some(id) = cached()? {
        return Ok(id);
    }
    if !pricing::amount_ok_in(currency, amount) || currency != "USD" {
        return Err(err(StatusCode::UNPROCESSABLE_ENTITY, "invalid_amount", "That price can't be charged."));
    }
    let Some(product) = st.paddle_cfg.product_id.as_deref() else { return Err(unavailable()) };
    let body = json!({
        "name": plan.label(),
        "description": format!("{} at {}", plan.label(), dollars(amount)),
        "product_id": product,
        "unit_price": { "amount": amount.to_string(), "currency_code": currency },
        "billing_cycle": { "interval": plan.paddle_interval(), "frequency": 1 },
        "tax_mode": "external",
        "quantity": { "minimum": 1, "maximum": 1 },
        "custom_data": { "product": PRODUCT, "plan": plan.key(), "amount": amount.to_string() },
    });
    let v = pdl.create_price(body).await.map_err(|e| upstream(&e))?;
    let Some(id) = v["id"].as_str().filter(|id| paddle::is_id(id, "pri_")) else { return Err(gone("a price")) };
    st.db.put_paddle_price(plan, currency, amount, id, now_ms()).map_err(ApiError::db)?;
    tracing::info!(plan = plan.key(), amount, %id, "made a Paddle price for a new Pro price");
    Ok(st.db.paddle_price(plan, currency, amount).map_err(ApiError::db)?.unwrap_or_else(|| id.to_string()))
}

/// The Paddle price must be the one the relay means to charge: this amount and currency, one
/// month or year at a time, on Pro's product, with nothing that changes the charge (a country
/// override, a trial). Read again for every checkout: a price is editable in Paddle, so an
/// answer from earlier can't stand for it.
async fn check_price(
    st: &AppState,
    pdl: &Paddle,
    plan: Plan,
    currency: &str,
    amount: i64,
    id: &str,
) -> Result<(), ApiError> {
    let v = pdl.fetch_price(id).await.map_err(|e| upstream(&e))?;
    let product_ok = st.paddle_cfg.product_id.as_deref().is_some_and(|p| v["product_id"].as_str() == Some(p));
    let ok = paddle::charges_exactly(&v, amount, currency)
        && paddle::price_plan(&v) == Some(plan)
        && v["status"].as_str().is_none_or(|s| s == "active")
        && product_ok;
    if !ok {
        tracing::error!(plan = plan.key(), %id, "the Paddle price doesn't match Pro's price; checkout refused");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "billing_misconfigured",
            "Pro checkout is switched off while we fix a setting.",
        )
        .hint("Nothing was charged. Try again later."));
    }
    Ok(())
}

// ── Checkout ─────────────────────────────────────────────────────────────────────────

/// A discount code's (code, percent off).
pub(crate) type Code = (String, i64);

/// Starts a Paddle checkout for `owner` and answers 201 with the payment page's link. The
/// caller has done the shared checks (sales open, plan, email, rate limits, the checkout
/// lock and "already Pro").
pub(crate) async fn checkout(
    st: &AppState,
    owner: &Owner,
    key: &str,
    plan: Plan,
    email: &str,
    code: Option<&Code>,
) -> Result<Response, ApiError> {
    // New links only with a payment page to send the buyer to.
    if !available(st) {
        return Err(unavailable());
    }
    let pdl = client(st)?;
    let now = now_ms();
    let quote = st.db.quote_in(plan, "USD", now, code.map(|(c, pct)| (c.as_str(), *pct))).map_err(ApiError::db)?;
    let price_id = price_for(st, pdl, plan, "USD", quote.amount).await?;
    check_price(st, pdl, plan, "USD", quote.amount, &price_id).await?;
    let hash = email_hash(email_key(st)?, email);
    let customer = pdl.find_or_create_customer(email).await.map_err(|e| upstream(&e))?;
    let mut custom = json!({ "product": PRODUCT, "plan": plan.key(), "email_hash": hash,
                             "amount": quote.amount.to_string() });
    let (kind, owner_id) = match owner {
        Owner::Install(i) => ("install", i.clone()),
        Owner::Account { id, .. } => ("account", id.clone()),
    };
    custom[kind] = json!(owner_id);
    if let Some(c) = &quote.code {
        custom["code"] = json!(c);
    }
    if let Some(s) = &quote.sale {
        custom["sale"] = json!(s);
    }
    let req = json!({
        "items": [{ "price_id": price_id, "quantity": 1 }],
        "customer_id": customer,
        "collection_mode": "automatic",
        "custom_data": custom,
    });
    let v = pdl.create_transaction(req).await.map_err(|e| upstream(&e))?;
    let txn = v["id"].as_str().unwrap_or("");
    let status = v["status"].as_str().unwrap_or("");
    let link = st.paddle_cfg.checkout_link(txn);
    // The transaction as Paddle made it: this price, charging exactly the quote (the price may have
    // been edited since it was read).
    let price = v.pointer("/items/0/price").cloned().unwrap_or(Value::Null);
    // The billing cycle and the product too: the price can be edited between the read above and
    // the transaction (a yearly price turned monthly would charge the quote for the wrong term).
    // A price that doesn't name its product is refused (the same rule as when the payment settles).
    let same_product = price["product_id"].as_str().is_some_and(|p| st.paddle_cfg.product_id.as_deref() == Some(p));
    if !paddle::is_id(txn, "txn_")
        || price["id"].as_str() != Some(price_id.as_str())
        || !paddle::charges_exactly(&price, quote.amount, "USD")
        || paddle::price_plan(&price) != Some(plan)
        || !same_product
        || !matches!(status, "draft" | "ready")
    {
        tracing::error!(%txn, "Paddle made a transaction that doesn't match the request");
        if paddle::is_id(txn, "txn_") {
            // Nobody has its link, but don't leave a payable transaction behind.
            let _ = pdl.cancel_transaction(txn).await;
        }
        return Err(gone("a transaction"));
    }
    let Some(link) = link else {
        tracing::error!("the Paddle checkout page address isn't usable");
        return Err(unavailable());
    };
    st.db
        .add_paddle_checkout(&Checkout {
            txn_id: txn.to_string(),
            owner_kind: kind.into(),
            owner_id,
            plan: plan.key().into(),
            currency: "USD".into(),
            amount: quote.amount,
            list_amount: quote.list,
            price_id: price_id.clone(),
            email_hash: hash,
            code: quote.code.clone(),
            sale_id: quote.sale.clone(),
            status: "ready".into(),
            sub_id: None,
            created_at: now,
        })
        .map_err(ApiError::db)?;
    if let Some(c) = &quote.code {
        st.db.note_code_use(c, key, txn, now).map_err(ApiError::db)?;
    }
    tracing::info!(transaction = %txn, plan = plan.key(), amount = quote.amount, "Pro checkout started (Paddle)");
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({
            "gateway": "paddle",
            "subscription_id": Value::Null,
            "transaction_id": txn,
            "checkout_url": link,
            "env": st.paddle_cfg.mode(),
            "client_token": st.paddle_cfg.client_token,
            "plan": plan.key(),
            "amount": quote.amount,
            "list_amount": quote.list,
            "currency": "USD",
            "sale": quote.sale,
            "code": quote.code,
            "code_applied": code.is_some() && quote.code.is_some(),
        })),
    )
        .into_response())
}

// ── Settling a paid checkout or an event ─────────────────────────────────────────────

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// Is this Paddle subscription Ferrocast Pro's? One Paddle account may serve several products,
/// and the checkout's client token is public, so anybody can open Paddle's checkout and write
/// any `custom_data`. Only what Paddle itself says counts: the subscription's item is on Pro's
/// product AND on a price the relay set up (the configured ones, or one it made for a sale or
/// a code). `custom_data` is never what makes a subscription ours.
fn ours(st: &AppState, product_id: &str, price_id: &str) -> bool {
    !product_id.is_empty()
        && st.paddle_cfg.product_id.as_deref() == Some(product_id)
        && !price_id.is_empty()
        && (st.paddle_cfg.price_monthly.as_deref() == Some(price_id)
            || st.paddle_cfg.price_yearly.as_deref() == Some(price_id)
            || st.db.paddle_price_known(price_id).unwrap_or(false))
}

/// Where a Paddle subscription began, read from Paddle's own list of its transactions.
enum FirstTxn {
    /// Its first transaction was made through the API: by the relay, the only holder of the key.
    /// The transaction (paid or completed) is carried.
    Ours(Value),
    /// It was paid, but through Paddle.js or another way: anybody with the public client token
    /// can do that, so it is not a purchase the relay made.
    NotOurs,
    /// Paddle lists no paid transaction for it (yet).
    Unknown,
}

/// The first paid transaction of a subscription decides whose it is. It is the relay's when the
/// relay made it: it is one of `paddle_checkouts`, or (after the table was lost) Paddle says it
/// was made through the API. Only that first one counts: a later transaction can't vouch for a
/// subscription that a buyer made with Paddle.js.
async fn first_txn(st: &AppState, sub_id: &str) -> Result<FirstTxn, ApiError> {
    let mut list = client(st)?.subscription_transactions(sub_id).await.map_err(|e| upstream(&e))?;
    // Paddle's ids sort by time. Don't rely on the order of the answer alone.
    list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let Some(first) = list.iter().find(|t| matches!(t["status"].as_str(), Some("completed" | "paid"))) else {
        return Ok(FirstTxn::Unknown);
    };
    let ours_by_table = match first["id"].as_str() {
        Some(id) => st.db.paddle_checkout(id).map_err(ApiError::db)?.is_some(),
        None => false,
    };
    Ok(if ours_by_table || first["origin"].as_str() == Some("api") {
        FirstTxn::Ours(first.clone())
    } else {
        FirstTxn::NotOurs
    })
}

/// Copies Paddle's view of one subscription into the relay: makes the `pro_subs` row when it's
/// new (from the checkout it came from), links the owner, records the payment of `txn` when
/// given, and applies the status. `Ok(None)`: not Pro's, or not enough is known to make it.
///
/// `sub` and `txn` are entities just read from Paddle's API.
pub(crate) async fn settle(
    st: &AppState,
    event: Option<&str>,
    sub: &Value,
    txn: Option<&Value>,
    hint: Option<Checkout>,
) -> Result<Option<Applied>, ApiError> {
    let Some(view) = paddle::sub_view(sub) else { return Err(gone("a subscription")) };
    let existing = st.db.pro_sub(&view.id).map_err(ApiError::db)?;
    // A subscription the relay already keeps was ours when it was made; a plan switch in the
    // portal may move it to a price that is still the relay's.
    if existing.is_none() && !ours(st, &view.product_id, &view.price_id) {
        return Ok(None);
    }
    if let Some(e) = &existing
        && e.gateway != GATEWAY_PADDLE
    {
        tracing::error!(subscription = %view.id, gateway = %e.gateway, "a Paddle event named another gateway's subscription");
        return Ok(None);
    }
    // A new subscription belongs to the checkout whose transaction Paddle says paid for it (the
    // first one the relay made through the API), never to the owner's newest checkout at that
    // price: a later one may be waiting for the same owner. Until Paddle lists that transaction
    // nothing is guessed; the event is left for Paddle's retry.
    let mut listed: Option<Value> = None;
    let ck = match hint {
        Some(c) => Some(c),
        None if existing.is_none() => match first_txn(st, &view.id).await? {
            FirstTxn::Ours(t) => {
                let ck =
                    t["id"].as_str().map(|id| st.db.paddle_checkout(id)).transpose().map_err(ApiError::db)?.flatten();
                if t["status"].as_str() == Some("completed") {
                    listed = Some(t);
                }
                ck
            }
            FirstTxn::NotOurs => None,
            FirstTxn::Unknown => {
                return Err(err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "paddle_unavailable",
                    "Paddle hasn't linked this subscription to its payment yet.",
                )
                .hint("Paddle sends the event again."));
            }
        },
        None => None,
    };
    // The payment that started the subscription is recorded with it, whichever event came first.
    let txn = txn.or(listed.as_ref());
    // The owner comes from a checkout the relay made, never from `custom_data` alone: that is
    // the buyer's to write. A subscription moved to another price since the checkout (a plan
    // switch before this event was handled) keeps its owner and payment but not the checkout's
    // price or plan.
    let ck_matches = ck.as_ref().is_some_and(|c| c.price_id == view.price_id);
    if ck.is_some() && !ck_matches {
        tracing::warn!(subscription = %view.id, "a Paddle subscription is on another price than its checkout's");
    }
    // Linking happens once, for the checkout that made the subscription: a late or repeated
    // event about an old subscription must not take an install back from a newer one.
    let first_link = ck.as_ref().is_some_and(|c| existing.is_none() || c.status != "completed");
    let owner = ck.as_ref().filter(|_| first_link).map(|c| (c.owner_kind.clone(), c.owner_id.clone()));
    if existing.is_none() && owner.is_none() {
        tracing::warn!(subscription = %view.id, "a Pro subscription Paddle made that the relay has no checkout for");
        return Ok(None);
    }
    let plan = ck
        .as_ref()
        .filter(|_| ck_matches)
        .and_then(|c| Plan::parse(&c.plan))
        .or(view.plan)
        .or_else(|| view.custom["plan"].as_str().and_then(Plan::parse))
        .unwrap_or(Plan::Monthly);
    let mut synced = view.synced.clone();
    // A renewal that failed before any period was ever paid: the unpaid period's start.
    if synced.current_end.is_none()
        && existing.as_ref().is_none_or(|e| e.current_end.is_none())
        && let Some(f) = view.fallback_end
    {
        synced.current_end = Some(f);
    }
    let pay = txn.and_then(|t| {
        let (amount, tax, currency) = paddle::txn_totals(t)?;
        let id = t["id"].as_str().filter(|i| paddle::is_id(i, "txn_"))?;
        Some(PaddlePay { txn_id: id.to_string(), amount, tax, currency })
    });
    let txn_id = txn.and_then(|t| t["id"].as_str()).map(String::from).or_else(|| ck.as_ref().map(|c| c.txn_id.clone()));
    let hash = ck
        .as_ref()
        .map(|c| c.email_hash.clone())
        .or_else(|| view.custom["email_hash"].as_str().map(String::from))
        .unwrap_or_default();
    let ps = PaddleSub {
        id: view.id.clone(),
        plan: plan.key().into(),
        email_hash: hash,
        currency: if view.currency.is_empty() { "USD".into() } else { view.currency.clone() },
        customer_id: view.customer_id.clone(),
        owner: owner.clone(),
        price: ck.as_ref().filter(|_| ck_matches).map(|c| SubPriceIn {
            period: c.plan.clone(),
            amount: c.amount,
            list_amount: c.list_amount,
            price_id: c.price_id.clone(),
            code: c.code.clone(),
            sale_id: c.sale_id.clone(),
            currency: c.currency.clone(),
        }),
    };
    let applied = st.db.paddle_settle(event, &ps, &synced, pay.as_ref(), txn_id.as_deref()).map_err(ApiError::db)?;
    if applied == Applied::Done {
        if existing.as_ref().is_some_and(|e| e.plan != plan.key()) && view.plan.is_some() {
            st.db.set_pro_sub_plan(&view.id, plan.key()).map_err(ApiError::db)?;
        }
        if existing.is_none() {
            if let Some((kind, o)) = &owner
                && kind == "install"
            {
                crate::accounts::attach_checkout(st, o, &view.id);
            }
            warn_if_duplicate(st, &view.id, owner.as_ref());
        }
        tracing::info!(subscription = %view.id, status = %synced.status, "Pro subscription synced (Paddle)");
        super::carry::after_sync(st, &view.id).await;
    }
    Ok(Some(applied))
}

/// If the owner now has two subscriptions granting Pro (a buyer who paid twice, across
/// gateways, in two tabs), say so loudly: the second charge is kept and Pro never lapses, but
/// the owner should refund it. Never silent.
pub(crate) fn warn_if_duplicate(st: &AppState, sub: &str, owner: Option<&(String, String)>) {
    let Some((kind, id)) = owner else { return };
    let now = now_ms();
    let mut subs: Vec<SubRow> = Vec::new();
    if kind == "install" {
        subs.extend(st.db.own_pro_sub(id).ok().flatten());
        if let Ok(Some(a)) = st.db.account_for_install(id, now) {
            subs.extend(st.db.account_subs(&a).unwrap_or_default());
        }
    } else {
        subs.extend(st.db.account_subs(id).unwrap_or_default());
    }
    subs.sort_by(|a, b| a.id.cmp(&b.id));
    subs.dedup_by(|a, b| a.id == b.id);
    let paying: Vec<&str> = subs
        .iter()
        .filter(|s| s.gateway != "comp" && access::is_pro(&s.access(), now))
        .map(|s| s.id.as_str())
        .collect();
    if paying.len() > 1 {
        tracing::error!(event = "duplicate_active_pro", new = %sub, subscriptions = ?paying, "an owner pays for Pro twice: refund the extra one");
    }
}

/// What reading a waiting checkout from Paddle found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Paid {
    /// It was paid; the subscription is now the owner's.
    Yes,
    No,
}

/// Re-reads a waiting checkout's transaction; if it was paid, makes the subscription.
pub(crate) async fn settle_checkout(st: &AppState, pdl: &Paddle, ck: &Checkout) -> Result<Paid, ApiError> {
    let txn = match pdl.fetch_transaction(&ck.txn_id).await {
        Ok(t) => t,
        // Paddle has no such transaction (any more): nothing was paid on it.
        Err(PaddleError::Refused(404, _)) => return Ok(Paid::No),
        Err(e) => return Err(upstream(&e)),
    };
    settle_txn(st, pdl, None, &txn, Some(ck.clone())).await
}

/// A transaction read from Paddle: when it's complete and belongs to a subscription, settle it.
async fn settle_txn(
    st: &AppState,
    pdl: &Paddle,
    event: Option<&str>,
    txn: &Value,
    ck: Option<Checkout>,
) -> Result<Paid, ApiError> {
    let Some(sub_id) = txn["subscription_id"].as_str().filter(|s| paddle::is_id(s, "sub_")) else {
        return Ok(Paid::No);
    };
    if txn["status"].as_str() != Some("completed") {
        return Ok(Paid::No);
    }
    let sub = pdl.fetch_subscription(sub_id).await.map_err(|e| upstream(&e))?;
    Ok(match settle(st, event, &sub, Some(txn), ck).await? {
        Some(_) => Paid::Yes,
        None => Paid::No,
    })
}

/// Every owner whose waiting checkout is the same person's as `install`'s: the install, its
/// signed-in account, and every PC signed in to that account. One person, one payable link.
/// A failed lookup is an error, never a shorter list: a missing PC could hide a payable link.
pub(crate) fn owners_of_install(st: &AppState, install: &str) -> Result<Vec<(String, String)>, ApiError> {
    let mut v = vec![("install".to_string(), install.to_string())];
    if let Some(a) = st.db.account_for_install(install, now_ms()).map_err(ApiError::db)? {
        v.extend(owners_of_account(st, &a)?);
    }
    // The install shows up again among the account's PCs, not next to itself.
    v.sort();
    v.dedup();
    Ok(v)
}

/// The account and the PCs signed in to it.
pub(crate) fn owners_of_account(st: &AppState, account: &str) -> Result<Vec<(String, String)>, ApiError> {
    let mut v = vec![("account".to_string(), account.to_string())];
    for (pc, _, _) in st.db.account_pcs(account, now_ms()).map_err(ApiError::db)? {
        v.push(("install".to_string(), pc));
    }
    Ok(v)
}

/// An earlier payment link that Paddle hasn't confirmed closed: nothing new is started, because
/// a second payable link could charge twice. `can_finish` is whether paying it still works (the
/// relay hears of the payment): not while Paddle is switched off here.
fn still_open(can_finish: bool) -> ApiError {
    let e = err(
        StatusCode::BAD_GATEWAY,
        "paddle_unavailable",
        "Your earlier payment link couldn't be closed just now, so no new one was started.",
    );
    if can_finish {
        e.hint("Finish paying with the earlier link, or try again in a minute. You haven't been charged twice.")
    } else {
        e.hint("Try again later. You haven't been charged twice.")
    }
}

/// Has this waiting checkout been open so long that it may be let go (see [`CHECKOUT_STALE_MS`])?
fn stale(ck: &Checkout) -> bool {
    ck.created_at < now_ms() - CHECKOUT_STALE_MS
}

/// What closing an unpaid checkout found out.
enum Closed {
    /// Paddle confirms it was canceled: it can't be paid any more.
    Yes,
    /// It was paid after all: the subscription is the owner's now.
    Paid,
    /// Paddle won't cancel it (a failed payment left it in a state it can't leave) but it hasn't
    /// been paid, and it has been open past [`CHECKOUT_STALE_MS`]: let go, so the buyer isn't
    /// locked out for good.
    Stale,
}

/// Cancels a waiting checkout's transaction and waits for Paddle to say it is canceled. Paddle
/// refuses to cancel a transaction that is being paid, so a refusal (or any answer that isn't
/// "canceled") is followed by reading the transaction again: canceled is closed, completed is a
/// payment to settle, anything else (or no answer) leaves it payable, and that is an error until
/// it is stale. A payment in flight (`paid`) is never let go.
async fn close_checkout(st: &AppState, pdl: &Paddle, ck: &Checkout) -> Result<Closed, ApiError> {
    let canceled = |v: &Value| v["status"].as_str() == Some("canceled");
    match pdl.cancel_transaction(&ck.txn_id).await {
        Ok(v) if canceled(&v) => return Ok(Closed::Yes),
        Ok(_) => {}
        // Paddle saying no to this cancel (bad state, conflict, a payment in flight). Not a failure
        // of the call: 401, 403, 408 and 429 (a rate limit, a key that can't write) say nothing
        // about the transaction, which may still be payable, so they leave it open.
        Err(PaddleError::Refused(400 | 404 | 409 | 422, _)) => {}
        Err(e) => {
            tracing::warn!(error = %e.safe(), "couldn't cancel an earlier Paddle checkout");
            return Err(still_open(true));
        }
    }
    let now = match pdl.fetch_transaction(&ck.txn_id).await {
        Ok(t) => t,
        // Paddle has no such transaction: it can't be paid, so it is closed. Logged: with a key of
        // the wrong environment every transaction would look missing.
        Err(PaddleError::Refused(404, _)) => {
            tracing::warn!(transaction = %ck.txn_id, "Paddle has no such transaction; treating the checkout as closed");
            return Ok(Closed::Yes);
        }
        Err(e) => {
            tracing::warn!(error = %e.safe(), "couldn't read an earlier Paddle checkout");
            return Err(still_open(true));
        }
    };
    if canceled(&now) {
        return Ok(Closed::Yes);
    }
    if settle_txn(st, pdl, None, &now, Some(ck.clone())).await? == Paid::Yes {
        return Ok(Closed::Paid);
    }
    let status = now["status"].as_str().unwrap_or("");
    if stale(ck) && matches!(status, "draft" | "ready" | "billed" | "past_due") {
        tracing::warn!(transaction = %ck.txn_id, status, "an old Paddle checkout can't be canceled and wasn't paid; letting it go");
        return Ok(Closed::Stale);
    }
    tracing::warn!(transaction = %ck.txn_id, status, "an earlier Paddle checkout is still open");
    Err(still_open(true))
}

/// Checks the owner's waiting Paddle checkouts: any that was paid becomes a subscription
/// (`Paid::Yes`); with `abandon`, the others are canceled at Paddle and, once Paddle confirms,
/// marked abandoned (a newer checkout replaces them). A checkout that can't be confirmed closed
/// (Paddle unreachable or switched off, a cancel refused) is an error: starting a second
/// payment while the first may still be paid could charge twice. Only one that has been open past
/// [`CHECKOUT_STALE_MS`] is let go without that confirmation, so a stuck checkout is never a
/// permanent lock-out.
pub(crate) async fn clear_pending(st: &AppState, owners: &[(String, String)], abandon: bool) -> Result<Paid, ApiError> {
    let rows = st.db.open_paddle_checkouts(owners).map_err(ApiError::db)?;
    if rows.is_empty() {
        return Ok(Paid::No);
    }
    let Ok(pdl) = client(st) else {
        // Paddle was switched off since: the earlier link may still be payable and can't be asked.
        // Only a status check (no `abandon`) can carry on without it; a stale one is let go.
        if !abandon {
            return Ok(Paid::No);
        }
        for r in &rows {
            if !stale(r) {
                return Err(still_open(false));
            }
            tracing::warn!(transaction = %r.txn_id, "Paddle is switched off and an old checkout can't be asked; letting it go");
            st.db.release_paddle_checkout(&r.txn_id).map_err(ApiError::db)?;
        }
        return Ok(Paid::No);
    };
    // Every waiting checkout is read first: a paid one is the owner's subscription, and a stuck
    // earlier one must not hide it.
    // One that can't be read doesn't stop the others being read: the error is kept, and given
    // only if none was paid (nothing is abandoned while one is unknown).
    let mut unread = None;
    for r in &rows {
        match settle_checkout(st, pdl, r).await {
            Ok(Paid::Yes) => return Ok(Paid::Yes),
            Ok(Paid::No) => {}
            Err(e) => {
                unread.get_or_insert(e);
            }
        }
    }
    if let Some(e) = unread {
        return Err(e);
    }
    if abandon {
        for r in &rows {
            match close_checkout(st, pdl, r).await? {
                Closed::Paid => return Ok(Paid::Yes),
                Closed::Yes => {
                    st.db.abandon_paddle_checkout(&r.txn_id).map_err(ApiError::db)?;
                }
                Closed::Stale => {
                    st.db.release_paddle_checkout(&r.txn_id).map_err(ApiError::db)?;
                }
            }
        }
    }
    Ok(Paid::No)
}

// ── Refresh, cancel, portal, restore ─────────────────────────────────────────────────

/// Re-reads one Paddle subscription and stores it.
pub(crate) async fn refresh(st: &AppState, id: &str) -> Result<Option<SubRow>, ApiError> {
    let v = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    settle(st, None, &v, None, None).await?;
    st.db.pro_sub(id).map_err(ApiError::db)
}

/// Stops renewing at the end of the paid period.
pub(crate) async fn cancel(st: &AppState, s: &SubRow) -> Result<SubRow, ApiError> {
    // A subscription whose renewal is failing has no paid period left to run out, and Paddle
    // won't schedule a cancel on it: stop it now so the buyer is never stuck paying.
    let now = s.status == "past_due";
    let v = client(st)?.cancel_subscription(&s.id, now).await.map_err(|e| match e {
        PaddleError::Refused(code, d) if (400..500).contains(&code) => {
            // Paddle's own words stay in the log, not in what the app shows.
            tracing::warn!(subscription = %s.id, code, detail = %d, "Paddle refused to cancel a subscription");
            err(StatusCode::CONFLICT, "not_cancellable", "Paddle says this subscription can't be cancelled right now.")
                .hint("Open the billing link in Settings › Pro to cancel it there, or try again later.")
        }
        e => upstream(&e),
    })?;
    settle(st, None, &v, None, None).await?;
    tracing::info!(subscription = %s.id, "Pro set to end with the period (Paddle)");
    st.db.pro_sub(&s.id).map_err(ApiError::db)?.ok_or_else(|| ApiError::db(rusqlite::Error::QueryReturnedNoRows))
}

/// A link to manage a Paddle subscription. A portal session signs in as the whole Paddle
/// customer (every invoice, address and subscription filed under that email), and Paddle files
/// a checkout under an existing customer by the typed email. So the portal is only for a buyer
/// whose email is proven (`verified`: signed in with an account whose verified email is the
/// one this subscription was bought with). Anybody else gets this one subscription's own
/// links, which reach nothing else.
pub(crate) async fn portal(st: &AppState, s: &SubRow, verified: bool) -> Result<Response, ApiError> {
    let pdl = client(st)?;
    if !verified {
        let v = pdl.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?;
        let url = |k: &str| v.pointer(&format!("/management_urls/{k}")).and_then(Value::as_str).unwrap_or("");
        let (cancel, update) = (url("cancel"), url("update_payment_method"));
        if [cancel, update].iter().any(|u| !u.is_empty() && !paddle::paddle_url_ok(u))
            || (cancel.is_empty() && update.is_empty())
        {
            tracing::error!("Paddle's management links aren't usable");
            return Err(gone("management links"));
        }
        let some = |u: &str| if u.is_empty() { Value::Null } else { json!(u) };
        let first = if update.is_empty() { cancel } else { update };
        return Ok((
            StatusCode::CREATED,
            axum::Json(json!({
                "url": first,
                "gateway": "paddle",
                "urls": { "overview": Value::Null, "cancel": some(cancel), "update_payment_method": some(update) },
                "expires_at": Value::Null,
            })),
        )
            .into_response());
    }
    let customer = match s.customer_id.clone() {
        Some(c) => c,
        None => {
            // A subscription restored without its customer: ask Paddle once.
            let v = pdl.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?;
            settle(st, None, &v, None, None).await?;
            st.db
                .pro_sub(&s.id)
                .map_err(ApiError::db)?
                .and_then(|r| r.customer_id)
                .ok_or_else(|| gone("a subscription without a customer"))?
        }
    };
    let v = pdl.create_portal_session(&customer, &s.id).await.map_err(|e| upstream(&e))?;
    let overview = v.pointer("/urls/general/overview").and_then(Value::as_str).unwrap_or("");
    let first = v.pointer("/urls/subscriptions/0").cloned().unwrap_or(Value::Null);
    let cancel = first["cancel_subscription"].as_str().unwrap_or("");
    let update = first["update_subscription_payment_method"].as_str().unwrap_or("");
    if !paddle::paddle_url_ok(overview)
        || (!cancel.is_empty() && !paddle::paddle_url_ok(cancel))
        || (!update.is_empty() && !paddle::paddle_url_ok(update))
    {
        tracing::error!("Paddle's portal link isn't on a paddle.com address");
        return Err(gone("a portal link"));
    }
    let some = |u: &str| if u.is_empty() { Value::Null } else { json!(u) };
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({
            "url": overview,
            "gateway": "paddle",
            "urls": { "overview": overview, "cancel": some(cancel), "update_payment_method": some(update) },
            "expires_at": Value::Null,
        })),
    )
        .into_response())
}

/// Restores a Paddle subscription on `install` when the relay doesn't know it (its database
/// was rebuilt). Paddle itself must show that the relay sold it: its first transaction was made
/// through the API (only the relay's key can), on a price of the relay's, and that transaction's
/// custom data (written by the relay, not by the buyer) carries the same email hash. The
/// subscription's own `custom_data` is never trusted: Paddle.js lets any buyer write it.
/// `Ok(None)`: no such subscription of ours with that email.
pub(crate) async fn restore(st: &AppState, install: &str, id: &str, hash: &str) -> Result<Option<SubRow>, ApiError> {
    let pdl = client(st)?;
    let v = match pdl.fetch_subscription(id).await {
        Ok(v) => v,
        Err(PaddleError::Refused(code, _)) if (400..500).contains(&code) => return Ok(None),
        Err(e) => return Err(upstream(&e)),
    };
    let Some(view) = paddle::sub_view(&v) else { return Ok(None) };
    let FirstTxn::Ours(first) = first_txn(st, id).await? else { return Ok(None) };
    let made = &first["custom_data"];
    let product_ok =
        !view.product_id.is_empty() && st.paddle_cfg.product_id.as_deref() == Some(view.product_id.as_str());
    // Whatever price it sits on now (it may have been switched since, to one the relay's lost cache
    // no longer knows), it is on Pro's product, and the relay made the transaction that started it.
    if !product_ok
        || made["product"].as_str() != Some(PRODUCT)
        || !bool::from(str_of(made, "email_hash").as_bytes().ct_eq(hash.as_bytes()))
    {
        return Ok(None);
    }
    let plan = view.plan.or_else(|| Plan::parse(str_of(made, "plan"))).unwrap_or(Plan::Monthly);
    let ps = PaddleSub {
        id: view.id.clone(),
        plan: plan.key().into(),
        email_hash: hash.to_string(),
        currency: if view.currency.is_empty() { "USD".into() } else { view.currency.clone() },
        customer_id: view.customer_id.clone(),
        owner: Some(("install".into(), install.to_string())),
        price: None,
    };
    let mut synced = view.synced.clone();
    if synced.current_end.is_none() {
        synced.current_end = view.fallback_end;
    }
    st.db.paddle_settle(None, &ps, &synced, None, None).map_err(ApiError::db)?;
    super::carry::after_sync(st, &view.id).await;
    st.db.pro_sub(&view.id).map_err(ApiError::db)
}

// ── The webhook ──────────────────────────────────────────────────────────────────────

fn ok(status: &str) -> Response {
    (StatusCode::OK, axum::Json(json!({ "status": status }))).into_response()
}

/// `POST /billing/paddle/webhook`. 2xx means "handled, don't retry": anything that failed on
/// our side (Paddle unreachable, storage) answers 5xx and leaves the event unrecorded, so
/// Paddle's retry gets another go.
pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    match handle_webhook(&st, &headers, &body).await {
        Ok(status) => ok(status),
        Err(e) => e.into_response(),
    }
}

async fn handle_webhook(st: &AppState, headers: &HeaderMap, body: &[u8]) -> Result<&'static str, ApiError> {
    let Some(secret) = st.paddle_cfg.webhook_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err(unavailable());
    };
    let sig = headers.get("paddle-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !paddle::webhook_signature_ok(secret, body, sig, now_ms() / 1000) {
        tracing::warn!("refused a Paddle webhook with a bad signature");
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "bad_signature",
            "This webhook isn't signed with the relay's secret.",
        )
        .hint("In Paddle → Notifications, the secret must be the one paddle-keys.sh was given."));
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_json", "The webhook body isn't JSON."));
    };
    let event_id = v["event_id"].as_str().unwrap_or("").trim();
    if event_id.is_empty() || event_id.len() > 100 || !event_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(err(StatusCode::BAD_REQUEST, "missing_event_id", "The webhook has no event_id."));
    }
    let Some(event) = v["event_type"].as_str() else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_event", "The webhook has no event_type."));
    };
    let key = format!("pdl:{event_id}");
    if st.db.billing_event_seen(&key).map_err(ApiError::db)? {
        return Ok("duplicate");
    }
    let data = &v["data"];
    if event == "transaction.completed" {
        return transaction_event(st, &key, data).await;
    }
    if event.starts_with("subscription.") {
        return subscription_event(st, &key, event, data).await;
    }
    if event.starts_with("adjustment.") {
        return adjustment_event(st, &key, data).await;
    }
    Ok("ignored")
}

fn outcome(applied: Option<Applied>, st: &AppState, key: &str) -> Result<&'static str, ApiError> {
    match applied {
        Some(Applied::Duplicate) => Ok("duplicate"),
        Some(Applied::Done) => Ok("ok"),
        None => {
            // Nothing of ours in it; recorded so a retry is answered at once.
            st.db.note_billing_event(key).map_err(ApiError::db)?;
            Ok("ignored")
        }
    }
}

async fn subscription_event(st: &AppState, key: &str, event: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(id) = data["id"].as_str().filter(|i| paddle::is_id(i, "sub_")) else { return Ok("ignored") };
    match st.db.pro_sub(id).map_err(ApiError::db)? {
        Some(k) if k.gateway != GATEWAY_PADDLE => return Ok("ignored"),
        Some(_) => {}
        None => {
            // Another product's subscription on the same Paddle account: not ours to touch,
            // and no call to Paddle for it.
            let product = data.pointer("/items/0/price/product_id").and_then(Value::as_str).unwrap_or("");
            let price = data.pointer("/items/0/price/id").and_then(Value::as_str).unwrap_or("");
            if !ours(st, product, price) {
                return Ok("ignored");
            }
        }
    }
    // The current truth, not the event's snapshot (events can arrive out of order).
    let current = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    let applied = settle(st, Some(key), &current, None, None).await?;
    tracing::debug!(subscription = %id, event, "Paddle subscription event handled");
    outcome(applied, st, key)
}

async fn transaction_event(st: &AppState, key: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(txn_id) = data["id"].as_str().filter(|i| paddle::is_id(i, "txn_")) else { return Ok("ignored") };
    let ck = st.db.paddle_checkout(txn_id).map_err(ApiError::db)?;
    if ck.is_none() {
        // A renewal of one of ours? Anything else on the account isn't ours (no call to Paddle).
        let renewal = match data["subscription_id"].as_str().filter(|s| paddle::is_id(s, "sub_")) {
            Some(s) => st.db.pro_sub(s).map_err(ApiError::db)?.is_some_and(|r| r.gateway == GATEWAY_PADDLE),
            None => false,
        };
        if !renewal {
            return Ok("ignored");
        }
    }
    let pdl = client(st)?;
    let txn = pdl.fetch_transaction(txn_id).await.map_err(|e| upstream(&e))?;
    let Some(sub_id) = txn["subscription_id"].as_str().filter(|s| paddle::is_id(s, "sub_")) else {
        // Paid, but Paddle hasn't tied it to a subscription yet: subscription.created follows.
        return outcome(None, st, key);
    };
    if txn["status"].as_str() != Some("completed") {
        return outcome(None, st, key);
    }
    let sub = pdl.fetch_subscription(sub_id).await.map_err(|e| upstream(&e))?;
    outcome(settle(st, Some(key), &sub, Some(&txn), ck).await?, st, key)
}

async fn adjustment_event(st: &AppState, key: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(txn) = data["transaction_id"].as_str().filter(|i| paddle::is_id(i, "txn_")) else {
        return Ok("ignored");
    };
    // A Pro payment the relay kept, a checkout it made (the payment event may never have
    // arrived), or a renewal of one of its subscriptions. Anything else on the Paddle account
    // isn't ours, and costs no call to Paddle.
    let ours_txn = st.db.pro_payment(txn).map_err(ApiError::db)?.is_some()
        || st.db.paddle_checkout(txn).map_err(ApiError::db)?.is_some()
        || match data["subscription_id"].as_str().filter(|s| paddle::is_id(s, "sub_")) {
            Some(s) => st.db.pro_sub(s).map_err(ApiError::db)?.is_some_and(|r| r.gateway == GATEWAY_PADDLE),
            None => false,
        };
    if !ours_txn {
        return Ok("ignored"); // not a Pro payment
    }
    // A checkout the relay made whose purchase isn't stored yet (its payment events are late):
    // the purchase is settled first, so a refunded payment never starts Pro afterwards. If it
    // can't be settled now, the event is left for Paddle's retry.
    if st.db.pro_payment(txn).map_err(ApiError::db)?.is_none()
        && let Some(ck) = st.db.paddle_checkout(txn).map_err(ApiError::db)?
        && settle_checkout(st, client(st)?, &ck).await? == Paid::No
    {
        tracing::warn!(transaction = %txn, "a refund came for a checkout that isn't settled yet; left for a retry");
        return Err(err(
            StatusCode::SERVICE_UNAVAILABLE,
            "paddle_unavailable",
            "Paddle hasn't finished the payment this refund is for.",
        )
        .hint("Paddle sends the event again."));
    }
    let ended = check_refunds(st, txn, Some(key)).await?;
    if !ended {
        st.db.note_billing_event(key).map_err(ApiError::db)?;
    }
    tracing::info!(transaction = %txn, ended, "Pro refund handled (Paddle)");
    Ok("ok")
}

/// Ends Pro if `txn` was refunded or charged back in full (approved adjustments add up to what
/// was paid): cancels the subscription now so it can't charge again. A partial (goodwill)
/// refund keeps Pro. `true` if it ended.
pub(crate) async fn check_refunds(st: &AppState, txn: &str, event: Option<&str>) -> Result<bool, ApiError> {
    let pdl = client(st)?;
    let Some((sub_id, paid)) = payment_of(st, pdl, txn).await? else { return Ok(false) };
    let adjustments = pdl.transaction_adjustments(txn).await.map_err(|e| upstream(&e))?;
    let seen: Vec<(String, i64, String, i64)> = adjustments.iter().filter_map(paddle::adjustment_row).collect();
    if let Err(e) = st.db.put_refunds(txn, &seen) {
        tracing::warn!(error = %e, %txn, "couldn't keep a copy of the transaction's adjustments");
    }
    if !paddle::fully_refunded(&adjustments, paid) {
        return Ok(false);
    }
    let Some(sub) = st.db.pro_sub(&sub_id).map_err(ApiError::db)? else { return Ok(false) };
    // Access ends for a refund whatever Paddle answers; the event is only done once Paddle
    // confirms the subscription can't renew (and charge the buyer again).
    let revoke = |event: Option<&str>, synced: Option<&Synced>| {
        st.db.refund_pro_sub(event, &sub_id, synced).map_err(ApiError::db)
    };
    let mut synced = None;
    if access::OPEN.contains(&sub.status.as_str()) {
        let read = match pdl.cancel_subscription(&sub_id, true).await {
            Ok(v) => Ok(v),
            // Already ended at Paddle (our copy was behind), or Paddle won't cancel it now: read
            // what it is.
            Err(PaddleError::Refused(code, _)) if (400..500).contains(&code) => pdl.fetch_subscription(&sub_id).await,
            Err(e) => Err(e),
        };
        let view = match read {
            Ok(v) => paddle::sub_view(&v).ok_or_else(|| gone("a subscription")),
            Err(e) => {
                revoke(None, None)?;
                return Err(upstream(&e));
            }
        };
        let view = match view {
            Ok(v) => v,
            Err(e) => {
                revoke(None, None)?;
                return Err(e);
            }
        };
        if access::OPEN.contains(&view.synced.status.as_str()) {
            revoke(None, Some(&view.synced))?;
            tracing::error!(subscription = %sub_id, %txn, "a refunded Pro subscription can still renew at Paddle; retrying");
            return Err(err(
                StatusCode::BAD_GATEWAY,
                "paddle_unavailable",
                "Paddle hasn't stopped this refunded subscription from renewing yet.",
            )
            .hint("Paddle sends the event again."));
        }
        synced = Some(view.synced);
    }
    revoke(event, synced.as_ref())?;
    tracing::info!(subscription = %sub_id, %txn, "Pro ended by a full refund (Paddle)");
    Ok(true)
}

/// (subscription, amount paid) of a Pro payment. A payment the relay has no row for (its event
/// was lost, or the row was) is read from Paddle and kept, if it's a paid transaction of a
/// subscription the relay keeps: a refund must end Pro whether or not the payment was recorded.
async fn payment_of(st: &AppState, pdl: &Paddle, txn: &str) -> Result<Option<(String, i64)>, ApiError> {
    if let Some(p) = st.db.pro_payment(txn).map_err(ApiError::db)? {
        return Ok(Some(p));
    }
    let t = pdl.fetch_transaction(txn).await.map_err(|e| upstream(&e))?;
    let Some(sub_id) = t["subscription_id"].as_str().filter(|s| paddle::is_id(s, "sub_")) else { return Ok(None) };
    if t["status"].as_str() != Some("completed")
        || !st.db.pro_sub(sub_id).map_err(ApiError::db)?.is_some_and(|r| r.gateway == GATEWAY_PADDLE)
    {
        return Ok(None);
    }
    let Some((amount, tax, currency)) = paddle::txn_totals(&t) else { return Ok(None) };
    let pay = PaddlePay { txn_id: txn.to_string(), amount, tax, currency };
    st.db.add_paddle_payment(sub_id, &pay).map_err(ApiError::db)?;
    Ok(Some((sub_id.to_string(), amount)))
}

/// Cancels a refunded subscription at Paddle now, and keeps what Paddle says. Access already ended
/// with the refund; this is about Paddle never charging again.
async fn stop_refunded(st: &AppState, pdl: &Paddle, sub_id: &str) -> Result<(), ApiError> {
    let read = match pdl.cancel_subscription(sub_id, true).await {
        Ok(v) => Ok(v),
        Err(PaddleError::Refused(code, _)) if (400..500).contains(&code) => pdl.fetch_subscription(sub_id).await,
        Err(e) => Err(e),
    };
    let v = read.map_err(|e| upstream(&e))?;
    let view = paddle::sub_view(&v).ok_or_else(|| gone("a subscription"))?;
    st.db.refund_pro_sub(None, sub_id, Some(&view.synced)).map_err(ApiError::db)?;
    if access::OPEN.contains(&view.synced.status.as_str()) {
        return Err(err(StatusCode::BAD_GATEWAY, "paddle_unavailable", "Paddle hasn't stopped this subscription yet."));
    }
    Ok(())
}

// ── The daily safety net ─────────────────────────────────────────────────────────────

/// Paddle's part of [`super::reconcile`]: open subscriptions, recent payments' adjustments, and
/// checkouts still waiting. Failures are logged and never stop the rest.
pub(crate) async fn reconcile(st: &AppState, ids: &[String]) {
    let Ok(pdl) = client(st) else { return };
    for id in ids {
        if let Err(e) = refresh(st, id).await {
            tracing::warn!(subscription = %id, ?e, "daily re-check failed (Paddle)");
        }
    }
    for txn in st.db.recent_pro_payments_of(now_ms() - super::REFUND_RECHECK_MS, GATEWAY_PADDLE).unwrap_or_default() {
        if let Err(e) = check_refunds(st, &txn, None).await {
            tracing::warn!(%txn, ?e, "daily refund re-check failed (Paddle)");
        }
    }
    // Waiting checkouts, and paid ones whose payment was never recorded.
    let since = now_ms() - CHECKOUT_RECHECK_MS;
    let mut checkouts = st.db.ready_paddle_checkouts_since(since).unwrap_or_default();
    checkouts.extend(st.db.paid_paddle_checkouts_without_payment(now_ms() - PAYMENT_RECHECK_MS).unwrap_or_default());
    // Ones let go without Paddle confirming them canceled: a late payment on them still counts.
    checkouts.extend(st.db.released_paddle_checkouts_since(now_ms() - PAYMENT_RECHECK_MS).unwrap_or_default());
    for ck in checkouts {
        if let Err(e) = settle_checkout(st, pdl, &ck).await {
            tracing::warn!(transaction = %ck.txn_id, ?e, "daily checkout re-check failed (Paddle)");
        }
    }
    // Checkouts open past the stale limit: paid ones become subscriptions, the rest are closed (or
    // let go when Paddle won't cancel them), so none can lock its owner out for good.
    for ck in st.db.stale_ready_paddle_checkouts(now_ms() - CHECKOUT_STALE_MS).unwrap_or_default() {
        let outcome = match settle_checkout(st, pdl, &ck).await {
            Ok(Paid::Yes) => continue,
            Ok(Paid::No) => close_checkout(st, pdl, &ck).await,
            Err(e) => Err(e),
        };
        match outcome {
            Ok(Closed::Yes) => {
                if let Err(e) = st.db.abandon_paddle_checkout(&ck.txn_id) {
                    tracing::warn!(transaction = %ck.txn_id, ?e, "couldn't mark an old Paddle checkout abandoned");
                }
            }
            Ok(Closed::Stale) => {
                if let Err(e) = st.db.release_paddle_checkout(&ck.txn_id) {
                    tracing::warn!(transaction = %ck.txn_id, ?e, "couldn't mark an old Paddle checkout released");
                }
            }
            Ok(Closed::Paid) => {}
            Err(e) => tracing::warn!(transaction = %ck.txn_id, ?e, "daily old-checkout re-check failed (Paddle)"),
        }
    }
    // A refunded subscription that Paddle may still renew (the cancel failed, and Paddle's retries
    // of the refund event are over): try again, whatever the age of the payment.
    for id in st.db.refunded_open_paddle_subs().unwrap_or_default() {
        if let Err(e) = stop_refunded(st, pdl, &id).await {
            tracing::warn!(subscription = %id, ?e, "daily re-check of a refunded subscription failed (Paddle)");
        }
    }
}
