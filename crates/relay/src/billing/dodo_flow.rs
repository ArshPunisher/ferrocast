//! Dodo Payments flows: checkout, webhooks, refresh, cancel, customer portal, restore, and
//! daily reconcile.
//!
//! All upstream responses use safe errors so Dodo response bodies or customer PII never leave the
//! relay. Subscription syncs and revocations are serialized per subscription id via
//! [`crate::billing::Runtime::dodo_sync_lock`].

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use super::access::{self, Plan};
use super::dodo::{self, Dodo, DodoError};
use super::dodo_store::{DodoCheckout, DodoPay, DodoSub, DodoSubPrice};
use super::paddle_flow::{owners_of_account, owners_of_install, warn_if_duplicate};
use super::store::{Applied, GATEWAY_DODO, SubRow, Synced};
use super::{Owner, email_hash, email_key, err};
use crate::{ApiError, AppState, now_ms};

fn unavailable() -> ApiError {
    err(StatusCode::SERVICE_UNAVAILABLE, "dodo_unavailable", "Dodo billing isn't set up on this server.")
}

pub(crate) fn upstream(e: &DodoError) -> ApiError {
    tracing::warn!(error = %e.safe(), "Dodo call failed");
    err(StatusCode::BAD_GATEWAY, "dodo_unavailable", "Dodo couldn't be reached just now.")
        .hint("Please try again in a moment.")
}

fn gone(what: &str) -> ApiError {
    tracing::error!(what, "Dodo returned an unusable answer");
    err(StatusCode::BAD_GATEWAY, "dodo_unavailable", "Dodo answered in a way the relay couldn't use.")
        .hint("Try again in a moment.")
}

/// Ready to start checkouts (Dodo keys, products, email hash key, and valid return URL).
pub(crate) fn available(st: &AppState) -> bool {
    api_available(st) && st.dodo_cfg.return_url(st.paddle_cfg.checkout_url.as_deref()).is_some()
}

/// Ready to talk to Dodo's API (refresh, cancel, restore, webhooks, reconcile).
pub(crate) fn api_available(st: &AppState) -> bool {
    st.dodo_cfg.ready() && st.billing_cfg.email_key.is_some()
}

pub(crate) fn checkout_ready(st: &AppState) -> Result<(), ApiError> {
    if available(st) { Ok(()) } else { Err(unavailable()) }
}

pub(crate) fn client(st: &AppState) -> Result<&Dodo, ApiError> {
    if !st.dodo_cfg.ready() {
        return Err(unavailable());
    }
    st.billing
        .dodo
        .get_or_init(|| {
            let key = st.dodo_cfg.api_key.as_deref()?;
            Some(Dodo::new(&st.dodo_cfg.api_base(), key))
        })
        .as_ref()
        .ok_or_else(unavailable)
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

// ── Checkout ─────────────────────────────────────────────────────────────────────────

/// How long a Dodo checkout page can still be paid: its session lasts 24 hours, plus margin.
const CHECKOUT_OPEN_MS: i64 = 25 * 3_600_000;

/// Whether one of `owners`' open Dodo checkouts has been paid (or is being paid) though its
/// webhook hasn't arrived: starting another checkout then could make a second subscription.
/// Dodo not set up: its open pages can't be asked, and nothing new can start through it either.
pub(crate) async fn earlier_checkout_paid(st: &AppState, owners: &[(String, String)]) -> Result<bool, ApiError> {
    let open = st.db.open_dodo_checkouts(owners, now_ms() - CHECKOUT_OPEN_MS).map_err(ApiError::db)?;
    if open.is_empty() {
        return Ok(false);
    }
    let Ok(dodo) = client(st) else {
        tracing::warn!("open Dodo checkouts can't be checked: Dodo isn't set up");
        return Ok(false);
    };
    for ck in open {
        let v = dodo.fetch_checkout(&ck.session_id).await.map_err(|e| upstream(&e))?;
        if matches!(v["payment_status"].as_str(), Some("succeeded" | "processing")) {
            tracing::info!(checkout = %ck.checkout_id, "an earlier Dodo checkout is paid; no new checkout");
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn checkout(st: &AppState, owner: &Owner, plan: Plan, email: &str) -> Result<Response, ApiError> {
    if !available(st) {
        return Err(unavailable());
    }
    let dodo = client(st)?;
    let Some(product_id) = st.dodo_cfg.product_id(plan) else { return Err(unavailable()) };
    let Some(return_url) = st.dodo_cfg.return_url(st.paddle_cfg.checkout_url.as_deref()) else {
        return Err(unavailable());
    };
    let (amount, _) = st.db.list_price_in(plan, "USD").map_err(ApiError::db)?;
    let hash = email_hash(email_key(st)?, email);
    let (kind, owner_id, owners) = match owner {
        Owner::Install(i) => ("install", i.clone(), owners_of_install(st, i)?),
        Owner::Account { id, .. } => ("account", id.clone(), owners_of_account(st, id)?),
    };
    let checkout_id = format!("ck_{}", crate::random(16));
    let req = json!({
        "product_cart": [{ "product_id": product_id, "quantity": 1 }],
        "customer": { "email": email },
        "return_url": return_url,
        "metadata": {
            "product": dodo::PRODUCT_META,
            "plan": plan.key(),
            "owner_kind": kind,
            "owner_id": owner_id,
            "email_hash": hash,
            "checkout_id": checkout_id,
        },
        "feature_flags": { "allow_discount_code": false },
    });
    let v = dodo.create_checkout(req).await.map_err(|e| upstream(&e))?;
    let session_id = v["session_id"].as_str().unwrap_or("");
    let checkout_url = v["checkout_url"].as_str().unwrap_or("");
    if session_id.is_empty() || !dodo::is_safe_id(session_id) || !dodo::dodo_url_ok(checkout_url) {
        tracing::error!("Dodo returned an unusable checkout session or URL");
        return Err(gone("a checkout session"));
    }
    if let Err(e) = st.db.abandon_dodo_checkouts(&owners) {
        tracing::warn!(error = %e, "couldn't mark previous Dodo checkouts abandoned");
    }
    let now = now_ms();
    st.db
        .add_dodo_checkout(&DodoCheckout {
            checkout_id: checkout_id.clone(),
            session_id: session_id.to_string(),
            owner_kind: kind.to_string(),
            owner_id,
            plan: plan.key().to_string(),
            currency: "USD".to_string(),
            amount,
            email_hash: hash,
            status: "ready".to_string(),
            sub_id: None,
            created_at: now,
        })
        .map_err(ApiError::db)?;
    tracing::info!(%session_id, %checkout_id, plan = plan.key(), amount, "Pro checkout started (Dodo)");
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({
            "gateway": "dodo",
            "subscription_id": Value::Null,
            "checkout_id": checkout_id,
            "session_id": session_id,
            "checkout_url": checkout_url,
            "env": st.dodo_cfg.mode_str(),
            "plan": plan.key(),
            "amount": amount,
            "list_amount": amount,
            "currency": "USD",
            "sale": Value::Null,
            "code": Value::Null,
            "code_applied": false,
        })),
    )
        .into_response())
}

// ── Settlement (caller must hold st.billing.dodo_sync_lock(sub_id)) ──────────────────

async fn settle_unlocked(
    st: &AppState,
    event: Option<&str>,
    sub_json: &Value,
    pay: Option<&DodoPay>,
) -> Result<Option<Applied>, ApiError> {
    let Some(view) = dodo::sub_view(sub_json) else { return Ok(None) };
    let existing = st.db.pro_sub(&view.id).map_err(ApiError::db)?;
    if existing.as_ref().is_some_and(|e| e.gateway != GATEWAY_DODO) {
        return Ok(None);
    }
    let meta = &view.metadata;
    let cid = str_of(meta, "checkout_id");
    let product_plan = st.dodo_cfg.product_plan(&view.product_id);
    if existing.is_none() {
        let Some(_) = product_plan else { return Ok(None) };
        let meta_product = str_of(meta, "product");
        if !meta_product.is_empty() && meta_product != dodo::PRODUCT_META {
            return Ok(None);
        }
    } else if let Some(new_plan) = product_plan
        && existing.as_ref().is_some_and(|e| e.plan != new_plan.key())
    {
        st.db.set_dodo_sub_plan(&view.id, new_plan.key()).map_err(ApiError::db)?;
    }

    let ck = if !cid.is_empty() { st.db.dodo_checkout(cid).map_err(ApiError::db)? } else { None };
    let plan = product_plan
        .or_else(|| Plan::parse(str_of(meta, "plan")))
        .or_else(|| existing.as_ref().and_then(|e| Plan::parse(&e.plan)))
        .unwrap_or(Plan::Monthly);

    let owner = if existing.is_none() {
        let kind = str_of(meta, "owner_kind");
        let oid = str_of(meta, "owner_id");
        if matches!(kind, "install" | "account") && !oid.is_empty() {
            Some((kind.to_string(), oid.to_string()))
        } else {
            ck.as_ref().map(|c| (c.owner_kind.clone(), c.owner_id.clone()))
        }
    } else {
        None
    };

    let email_hash = if let Some(e) = &existing {
        e.email_hash.clone()
    } else {
        let mh = str_of(meta, "email_hash");
        if !mh.is_empty() {
            mh.to_string()
        } else if let Some(c) = &ck {
            c.email_hash.clone()
        } else if let Some(ce) = sub_json.pointer("/customer/email").and_then(Value::as_str)
            && !ce.trim().is_empty()
            && let Ok(key) = email_key(st)
        {
            email_hash(key, ce)
        } else {
            String::new()
        }
    };

    let price = if existing.is_none() {
        let (list_amount, _) = st.db.list_price_in(plan, "USD").map_err(ApiError::db)?;
        let amount = sub_json["recurring_pre_tax_amount"]
            .as_i64()
            .filter(|a| *a > 0)
            .or_else(|| ck.as_ref().map(|c| c.amount))
            .unwrap_or(list_amount);
        Some(DodoSubPrice {
            period: plan.key().to_string(),
            amount,
            list_amount,
            product_id: view.product_id.clone(),
            currency: view.currency.clone(),
        })
    } else {
        None
    };

    let mut synced = view.synced.clone();
    if synced.current_end.is_none()
        && existing.as_ref().and_then(|e| e.current_end).is_none()
        && view.fallback_end.is_some()
    {
        synced.current_end = view.fallback_end;
    }

    let ds = DodoSub {
        id: view.id.clone(),
        plan: plan.key().to_string(),
        email_hash,
        currency: view.currency.clone(),
        customer_id: view.customer_id.clone(),
        owner,
        price,
    };
    let ck_id = if !cid.is_empty() && ck.is_some() { Some(cid) } else { None };
    let applied = st.db.dodo_settle(event, &ds, &synced, pay, ck_id).map_err(ApiError::db)?;
    if applied == Applied::Done {
        if let Some((kind, id)) = &ds.owner
            && kind == "install"
        {
            crate::accounts::attach_checkout(st, id, &view.id);
        }
        warn_if_duplicate(st, &view.id, ds.owner.as_ref());
        super::carry::after_sync(st, &view.id).await;
    }
    Ok(Some(applied))
}

// ── Refresh, cancel, portal, restore ─────────────────────────────────────────────────

pub(crate) async fn refresh(st: &AppState, id: &str) -> Result<Option<SubRow>, ApiError> {
    let existing = st.db.pro_sub(id).map_err(ApiError::db)?;
    if !existing.as_ref().is_some_and(SubRow::is_dodo) {
        return Ok(existing);
    }
    let lock = st.billing.dodo_sync_lock(id);
    let _held = lock.lock().await;
    let v = client(st)?.fetch_subscription(id).await.map_err(|e| upstream(&e))?;
    settle_unlocked(st, None, &v, None).await?;
    st.db.pro_sub(id).map_err(ApiError::db)
}

/// Cancels at the end of the current billing period (`PATCH cancel_at_next_billing_date: true`).
pub(crate) async fn cancel(st: &AppState, s: &SubRow) -> Result<SubRow, ApiError> {
    let lock = st.billing.dodo_sync_lock(&s.id);
    let _held = lock.lock().await;
    let dodo = client(st)?;
    let v = dodo.cancel_at_period_end(&s.id).await.map_err(|e| match e {
        DodoError::Refused(code, _) if (400..500).contains(&code) => {
            tracing::warn!(subscription = %s.id, code, "Dodo refused to cancel a subscription");
            err(StatusCode::CONFLICT, "not_cancellable", "Dodo says this subscription can't be cancelled right now.")
                .hint("Open the billing link in Settings › Pro to cancel it there, or try again later.")
        }
        e => upstream(&e),
    })?;
    let mut sub_json = if dodo::sub_view(&v).is_some() {
        v
    } else {
        dodo.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?
    };
    if let Some(obj) = sub_json.as_object_mut() {
        obj.insert("cancel_at_next_billing_date".into(), json!(true));
    }
    settle_unlocked(st, None, &sub_json, None).await?;
    tracing::info!(subscription = %s.id, "Pro set to end with the period (Dodo)");
    st.db.pro_sub(&s.id).map_err(ApiError::db)?.ok_or_else(|| ApiError::db(rusqlite::Error::QueryReturnedNoRows))
}

/// Opens a Dodo customer portal session for `s`.
/// Dodo's portal shows the buyer's details, invoices and every subscription, so only a caller
/// signed in with the email that paid (`verified`) gets the link; anyone else (an install that
/// restored the subscription, say) has Dodo email it to the buyer, like Paddle's narrower links.
pub(crate) async fn portal(st: &AppState, s: &SubRow, verified: bool) -> Result<Response, ApiError> {
    let dodo = client(st)?;
    let Some(return_url) = st.dodo_cfg.return_url(st.paddle_cfg.checkout_url.as_deref()) else {
        return Err(unavailable());
    };
    let customer_id = match s.customer_id.clone() {
        Some(c) if !c.is_empty() => c,
        _ => {
            let lock = st.billing.dodo_sync_lock(&s.id);
            let _held = lock.lock().await;
            let v = dodo.fetch_subscription(&s.id).await.map_err(|e| upstream(&e))?;
            settle_unlocked(st, None, &v, None).await?;
            st.db
                .pro_sub(&s.id)
                .map_err(ApiError::db)?
                .and_then(|r| r.customer_id)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| gone("a subscription without a customer"))?
        }
    };
    let v = dodo.create_portal_session(&customer_id, &return_url, !verified).await.map_err(|e| upstream(&e))?;
    if !verified {
        return Ok((
            StatusCode::ACCEPTED,
            axum::Json(json!({ "url": Value::Null, "gateway": "dodo", "emailed": true, "expires_at": Value::Null })),
        )
            .into_response());
    }
    let link = v["link"].as_str().unwrap_or("");
    if !dodo::dodo_url_ok(link) {
        tracing::error!("Dodo portal link isn't on an allowed dodopayments.com URL");
        return Err(gone("a portal link"));
    }
    Ok((
        StatusCode::CREATED,
        axum::Json(json!({
            "url": link,
            "gateway": "dodo",
            "expires_at": Value::Null,
        })),
    )
        .into_response())
}

/// Restores a Dodo subscription onto `install` when not yet in the relay DB.
/// Requires `product_id` to match one of our products, `metadata.product == "ferrocast"`, and
/// `metadata.email_hash` (or customer email) matching `hash` in constant time.
pub(crate) async fn restore(st: &AppState, install: &str, id: &str, hash: &str) -> Result<Option<SubRow>, ApiError> {
    let lock = st.billing.dodo_sync_lock(id);
    let _held = lock.lock().await;
    let dodo = client(st)?;
    let v = match dodo.fetch_subscription(id).await {
        Ok(v) => v,
        Err(DodoError::Refused(404, _)) => return Ok(None),
        Err(e) => return Err(upstream(&e)),
    };
    let Some(view) = dodo::sub_view(&v) else { return Ok(None) };
    let Some(plan) = st.dodo_cfg.product_plan(&view.product_id) else { return Ok(None) };
    if view.metadata["product"].as_str() != Some(dodo::PRODUCT_META) {
        return Ok(None);
    }
    let stored_hash = str_of(&view.metadata, "email_hash");
    let email_matches = if !stored_hash.is_empty() {
        bool::from(stored_hash.as_bytes().ct_eq(hash.as_bytes()))
    } else if let Some(ce) = v.pointer("/customer/email").and_then(Value::as_str)
        && !ce.trim().is_empty()
    {
        let computed = email_hash(email_key(st)?, ce);
        !computed.is_empty() && bool::from(computed.as_bytes().ct_eq(hash.as_bytes()))
    } else {
        false
    };
    if !email_matches {
        return Ok(None);
    }
    let mut synced = view.synced.clone();
    if synced.current_end.is_none() {
        synced.current_end = view.fallback_end;
    }
    let ds = DodoSub {
        id: view.id.clone(),
        plan: plan.key().to_string(),
        email_hash: hash.to_string(),
        currency: view.currency.clone(),
        customer_id: view.customer_id.clone(),
        owner: Some(("install".to_string(), install.to_string())),
        price: None,
    };
    st.db.dodo_settle(None, &ds, &synced, None, None).map_err(ApiError::db)?;
    super::carry::after_sync(st, &view.id).await;
    st.db.pro_sub(&view.id).map_err(ApiError::db)
}

// ── Webhooks ─────────────────────────────────────────────────────────────────────────

fn ok(status: &str) -> Response {
    (StatusCode::OK, axum::Json(json!({ "status": status }))).into_response()
}

/// `POST /billing/dodo/webhook` (Standard Webhooks).
/// 401 on invalid/expired signature, 400 on invalid JSON, 5xx on transient errors so Dodo
/// retries, 200 on handled, duplicate, or foreign-product events.
pub async fn webhook(State(st): State<AppState>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    match handle_webhook(&st, &headers, &body).await {
        Ok(status) => ok(status),
        Err(e) => e.into_response(),
    }
}

async fn handle_webhook(st: &AppState, headers: &HeaderMap, body: &[u8]) -> Result<&'static str, ApiError> {
    let Some(secret) = st.dodo_cfg.webhook_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err(unavailable());
    };
    let hdr = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let msg_id = hdr("webhook-id").trim();
    let ts = hdr("webhook-timestamp").trim();
    let sig = hdr("webhook-signature");
    if !dodo::webhook_signature_ok(secret, msg_id, ts, body, sig, now_ms() / 1000) {
        tracing::warn!("refused a Dodo webhook with a bad signature");
        return Err(err(
            StatusCode::UNAUTHORIZED,
            "bad_signature",
            "This webhook isn't signed with the relay's secret.",
        ));
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_json", "The webhook body isn't JSON."));
    };
    let Some(event) = v["type"].as_str().filter(|s| !s.is_empty()) else {
        return Err(err(StatusCode::BAD_REQUEST, "bad_event", "The webhook has no type."));
    };
    let key = format!("dodo:{msg_id}");
    if st.db.billing_event_seen(&key).map_err(ApiError::db)? {
        return Ok("duplicate");
    }
    let data = &v["data"];
    if matches!(
        event,
        "subscription.active"
            | "subscription.renewed"
            | "subscription.updated"
            | "subscription.on_hold"
            | "subscription.paused"
            | "subscription.unpaused"
            | "subscription.past_due"
            | "subscription.cancelled"
            | "subscription.expired"
            | "subscription.failed"
            | "subscription.plan_changed"
    ) {
        return subscription_event(st, &key, event, data).await;
    }
    if event == "payment.succeeded" {
        return payment_event(st, &key, data).await;
    }
    if event == "refund.succeeded" {
        return refund_or_dispute_lost(st, &key, data, false).await;
    }
    if event == "dispute.lost" {
        return refund_or_dispute_lost(st, &key, data, true).await;
    }
    if event == "dispute.opened" {
        return dispute_opened_event(st, &key, data);
    }
    st.db.note_billing_event(&key).map_err(ApiError::db)?;
    Ok("ignored")
}

fn outcome(applied: Option<Applied>, st: &AppState, key: &str) -> Result<&'static str, ApiError> {
    match applied {
        Some(Applied::Duplicate) => Ok("duplicate"),
        Some(Applied::Done) => Ok("ok"),
        None => {
            st.db.note_billing_event(key).map_err(ApiError::db)?;
            Ok("ignored")
        }
    }
}

/// Checks if a payload's explicit product fields (`product_id` or `product_cart`) contain a
/// foreign product (`Some(false)`) or one of Ferrocast's products (`Some(true)`), or none (`None`).
fn payload_product_match(st: &AppState, v: &Value) -> Option<bool> {
    if let Some(pid) = v["product_id"].as_str().filter(|s| !s.is_empty()) {
        return Some(st.dodo_cfg.product_plan(pid).is_some());
    }
    if let Some(cart) = v["product_cart"].as_array()
        && !cart.is_empty()
    {
        return Some(
            cart.iter()
                .any(|item| item["product_id"].as_str().is_some_and(|pid| st.dodo_cfg.product_plan(pid).is_some())),
        );
    }
    None
}

fn has_our_checkout_or_meta(st: &AppState, data: &Value) -> Result<bool, ApiError> {
    let cid = str_of(&data["metadata"], "checkout_id");
    if !cid.is_empty() && st.db.dodo_checkout(cid).map_err(ApiError::db)?.is_some() {
        return Ok(true);
    }
    Ok(str_of(&data["metadata"], "product") == dodo::PRODUCT_META)
}

async fn subscription_event(st: &AppState, key: &str, event: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(sub_id) = data["subscription_id"].as_str().filter(|i| dodo::is_id(i, "sub_")) else {
        return outcome(None, st, key);
    };
    if payload_product_match(st, data) == Some(false) {
        return outcome(None, st, key);
    }
    match st.db.pro_sub(sub_id).map_err(ApiError::db)? {
        Some(r) if r.gateway != GATEWAY_DODO => return outcome(None, st, key),
        Some(_) => {}
        None => {
            let ours = payload_product_match(st, data) == Some(true)
                || (payload_product_match(st, data).is_none()
                    && !str_of(&data["metadata"], "checkout_id").is_empty()
                    && st.db.dodo_checkout(str_of(&data["metadata"], "checkout_id")).map_err(ApiError::db)?.is_some());
            if !ours {
                return outcome(None, st, key);
            }
        }
    }
    let lock = st.billing.dodo_sync_lock(sub_id);
    let _held = lock.lock().await;
    if st.db.billing_event_seen(key).map_err(ApiError::db)? {
        return Ok("duplicate");
    }
    let current = client(st)?.fetch_subscription(sub_id).await.map_err(|e| upstream(&e))?;
    let applied = settle_unlocked(st, Some(key), &current, None).await?;
    tracing::debug!(subscription = %sub_id, event, "Dodo subscription event handled");
    outcome(applied, st, key)
}

async fn payment_event(st: &AppState, key: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(payment_id) = data["payment_id"].as_str().filter(|i| dodo::is_safe_id(i)) else {
        return outcome(None, st, key);
    };
    if let Some(status) = data["status"].as_str()
        && status != "succeeded"
    {
        return outcome(None, st, key);
    }
    if payload_product_match(st, data) == Some(false) {
        return outcome(None, st, key);
    }
    let Some(sub_id) = data["subscription_id"].as_str().filter(|i| dodo::is_id(i, "sub_")) else {
        return outcome(None, st, key);
    };
    match st.db.pro_sub(sub_id).map_err(ApiError::db)? {
        Some(r) if r.gateway != GATEWAY_DODO => return outcome(None, st, key),
        Some(_) => {}
        None => {
            let ours = payload_product_match(st, data) == Some(true) || has_our_checkout_or_meta(st, data)?;
            if !ours {
                return outcome(None, st, key);
            }
        }
    }
    let lock = st.billing.dodo_sync_lock(sub_id);
    let _held = lock.lock().await;
    if st.db.billing_event_seen(key).map_err(ApiError::db)? {
        return Ok("duplicate");
    }
    let dodo = client(st)?;
    let pay = if let Some(amount) = data["total_amount"].as_i64().filter(|a| *a >= 0) {
        DodoPay {
            payment_id: payment_id.to_string(),
            amount,
            tax: data["tax"].as_i64().unwrap_or(0),
            currency: data["currency"].as_str().filter(|c| !c.is_empty()).unwrap_or("USD").to_ascii_uppercase(),
        }
    } else {
        let p = dodo.fetch_payment(payment_id).await.map_err(|e| upstream(&e))?;
        if payload_product_match(st, &p) == Some(false) {
            return outcome(None, st, key);
        }
        DodoPay {
            payment_id: payment_id.to_string(),
            amount: p["total_amount"].as_i64().unwrap_or(0),
            tax: p["tax"].as_i64().unwrap_or(0),
            currency: p["currency"].as_str().filter(|c| !c.is_empty()).unwrap_or("USD").to_ascii_uppercase(),
        }
    };
    let current = dodo.fetch_subscription(sub_id).await.map_err(|e| upstream(&e))?;
    let applied = settle_unlocked(st, Some(key), &current, Some(&pay)).await?;
    tracing::debug!(subscription = %sub_id, %payment_id, "Dodo payment event handled");
    outcome(applied, st, key)
}

/// Checks BEFORE any API call whether a refund/dispute webhook payload could belong to Ferrocast.
fn refund_or_dispute_could_be_ours(st: &AppState, payment_id: &str, data: &Value) -> Result<bool, ApiError> {
    if payload_product_match(st, data) == Some(false) {
        return Ok(false);
    }
    if let Some((sub_id, _)) = st.db.pro_payment(payment_id).map_err(ApiError::db)? {
        return Ok(st.db.pro_sub(&sub_id).map_err(ApiError::db)?.is_some_and(|r| r.gateway == GATEWAY_DODO));
    }
    if let Some(sub_id) = data["subscription_id"].as_str().filter(|i| dodo::is_id(i, "sub_")) {
        if let Some(r) = st.db.pro_sub(sub_id).map_err(ApiError::db)? {
            return Ok(r.gateway == GATEWAY_DODO);
        }
        return Ok(payload_product_match(st, data) == Some(true) || has_our_checkout_or_meta(st, data)?);
    }
    if payload_product_match(st, data) == Some(true) || has_our_checkout_or_meta(st, data)? {
        return Ok(true);
    }
    st.db.has_paymentless_dodo_sub().map_err(ApiError::db)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefundCheck {
    Revoked,
    Partial,
    Duplicate,
    Ignored,
}

fn dispute_opened_event(st: &AppState, key: &str, data: &Value) -> Result<&'static str, ApiError> {
    let Some(payment_id) = data["payment_id"].as_str().filter(|i| dodo::is_safe_id(i)) else {
        return outcome(None, st, key);
    };
    if !refund_or_dispute_could_be_ours(st, payment_id, data)? {
        return outcome(None, st, key);
    }
    let dispute_id = data["dispute_id"].as_str().filter(|i| dodo::is_safe_id(i)).unwrap_or("");
    tracing::warn!(%payment_id, %dispute_id, "Dodo dispute opened on Pro payment");
    st.db.note_billing_event(key).map_err(ApiError::db)?;
    Ok("ok")
}

async fn refund_or_dispute_lost(
    st: &AppState,
    key: &str,
    data: &Value,
    dispute_lost: bool,
) -> Result<&'static str, ApiError> {
    let Some(payment_id) = data["payment_id"].as_str().filter(|i| dodo::is_safe_id(i)) else {
        return outcome(None, st, key);
    };
    if !refund_or_dispute_could_be_ours(st, payment_id, data)? {
        return outcome(None, st, key);
    }
    let result = check_payment_refund_or_dispute(st, payment_id, Some(key), dispute_lost).await?;
    tracing::info!(%payment_id, dispute_lost, ?result, "Dodo refund/dispute handled");
    Ok(match result {
        RefundCheck::Revoked | RefundCheck::Partial => "ok",
        RefundCheck::Duplicate => "duplicate",
        RefundCheck::Ignored => "ignored",
    })
}

/// Inspects a payment at Dodo (`GET /payments/{id}`), stores refunds, and if full refund (sum of
/// succeeded refunds >= total_amount or `refund_status == "full"`) or `dispute_lost`, cancels the
/// Dodo subscription immediately and marks Pro refunded.
pub(crate) async fn check_refunds(st: &AppState, payment_id: &str, event: Option<&str>) -> Result<bool, ApiError> {
    Ok(check_payment_refund_or_dispute(st, payment_id, event, false).await? == RefundCheck::Revoked)
}

async fn check_payment_refund_or_dispute(
    st: &AppState,
    payment_id: &str,
    event: Option<&str>,
    dispute_lost: bool,
) -> Result<RefundCheck, ApiError> {
    let dodo = client(st)?;
    let payment = dodo.fetch_payment(payment_id).await.map_err(|e| upstream(&e))?;
    if payload_product_match(st, &payment) == Some(false) {
        if let Some(e) = event {
            st.db.note_billing_event(e).map_err(ApiError::db)?;
        }
        return Ok(RefundCheck::Ignored);
    }
    let Some(sub_id) = payment["subscription_id"].as_str().filter(|i| dodo::is_id(i, "sub_")) else {
        if let Some(e) = event {
            st.db.note_billing_event(e).map_err(ApiError::db)?;
        }
        return Ok(RefundCheck::Ignored);
    };
    let lock = st.billing.dodo_sync_lock(sub_id);
    let _held = lock.lock().await;
    if let Some(e) = event
        && st.db.billing_event_seen(e).map_err(ApiError::db)?
    {
        return Ok(RefundCheck::Duplicate);
    }

    let existing_sub = st.db.pro_sub(sub_id).map_err(ApiError::db)?;
    if existing_sub.as_ref().is_some_and(|r| r.gateway != GATEWAY_DODO) {
        if let Some(e) = event {
            st.db.note_billing_event(e).map_err(ApiError::db)?;
        }
        return Ok(RefundCheck::Ignored);
    }
    if existing_sub.is_none() {
        // Out-of-order refund/dispute arriving before subscription.active: verify payment is ours
        // and settle the subscription row first (foreign key for pro_payments).
        let ours = payload_product_match(st, &payment) == Some(true) || has_our_checkout_or_meta(st, &payment)?;
        if !ours {
            if let Some(e) = event {
                st.db.note_billing_event(e).map_err(ApiError::db)?;
            }
            return Ok(RefundCheck::Ignored);
        }
        let sub_json = dodo.fetch_subscription(sub_id).await.map_err(|e| upstream(&e))?;
        if settle_unlocked(st, None, &sub_json, None).await?.is_none() {
            if let Some(e) = event {
                st.db.note_billing_event(e).map_err(ApiError::db)?;
            }
            return Ok(RefundCheck::Ignored);
        }
    }

    let paid_amount = match st.db.pro_payment(payment_id).map_err(ApiError::db)? {
        Some((_, amt)) => amt,
        None => {
            let amt = payment["total_amount"].as_i64().unwrap_or(0).max(0);
            let pay = DodoPay {
                payment_id: payment_id.to_string(),
                amount: amt,
                tax: payment["tax"].as_i64().unwrap_or(0),
                currency: payment["currency"].as_str().filter(|c| !c.is_empty()).unwrap_or("USD").to_ascii_uppercase(),
            };
            st.db.add_dodo_payment(sub_id, &pay).map_err(ApiError::db)?;
            amt
        }
    };

    let (full_refund, rows) = dodo::payment_refunds(&payment, paid_amount);
    if !rows.is_empty()
        && let Err(e) = st.db.put_refunds(payment_id, &rows)
    {
        tracing::warn!(error = %e, %payment_id, "couldn't keep a copy of Dodo refunds");
    }

    if !dispute_lost && !full_refund {
        if let Some(e) = event {
            st.db.note_billing_event(e).map_err(ApiError::db)?;
        }
        return Ok(RefundCheck::Partial);
    }

    stop_refunded_locked(st, dodo, sub_id, event).await?;
    Ok(RefundCheck::Revoked)
}

async fn stop_refunded_locked(st: &AppState, dodo: &Dodo, sub_id: &str, event: Option<&str>) -> Result<(), ApiError> {
    let Some(sub) = st.db.pro_sub(sub_id).map_err(ApiError::db)? else { return Ok(()) };
    let revoke = |ev: Option<&str>, synced: Option<&Synced>| {
        let res = st.db.refund_pro_sub(ev, sub_id, synced).map_err(ApiError::db)?;
        st.db.pro_changed();
        Ok::<Applied, ApiError>(res)
    };
    let mut synced = None;
    if access::OPEN.contains(&sub.status.as_str()) {
        let read = match dodo.cancel_now(sub_id).await {
            Ok(v) if dodo::sub_view(&v).is_some() => Ok(v),
            Ok(_) => dodo.fetch_subscription(sub_id).await,
            Err(DodoError::Refused(code, _)) if (400..500).contains(&code) => dodo.fetch_subscription(sub_id).await,
            Err(e) => Err(e),
        };
        let v = match read {
            Ok(v) => v,
            Err(e) => {
                revoke(None, None)?;
                return Err(upstream(&e));
            }
        };
        let Some(view) = dodo::sub_view(&v) else {
            revoke(None, None)?;
            return Err(gone("a subscription"));
        };
        if access::OPEN.contains(&view.synced.status.as_str()) {
            revoke(None, Some(&view.synced))?;
            tracing::error!(subscription = %sub_id, "a refunded/disputed Dodo subscription is still open; retrying");
            return Err(err(
                StatusCode::BAD_GATEWAY,
                "dodo_unavailable",
                "Dodo hasn't stopped this refunded subscription yet.",
            )
            .hint("Dodo will retry the webhook automatically."));
        }
        synced = Some(view.synced);
    }
    revoke(event, synced.as_ref())?;
    tracing::info!(subscription = %sub_id, "Pro ended by full refund or lost dispute (Dodo)");
    Ok(())
}

// ── Daily reconcile ──────────────────────────────────────────────────────────────────

pub(crate) async fn reconcile(st: &AppState, ids: &[String]) {
    let Ok(dodo) = client(st) else { return };
    for id in ids {
        if let Err(e) = refresh(st, id).await {
            tracing::warn!(subscription = %id, ?e, "daily re-check failed (Dodo)");
        }
    }
    for payment_id in
        st.db.recent_pro_payments_of(now_ms() - super::REFUND_RECHECK_MS, GATEWAY_DODO).unwrap_or_default()
    {
        if let Err(e) = check_refunds(st, &payment_id, None).await {
            tracing::warn!(%payment_id, ?e, "daily refund re-check failed (Dodo)");
        }
    }
    for id in st.db.refunded_open_dodo_subs().unwrap_or_default() {
        let lock = st.billing.dodo_sync_lock(&id);
        let _held = lock.lock().await;
        if let Err(e) = stop_refunded_locked(st, dodo, &id, None).await {
            tracing::warn!(subscription = %id, ?e, "daily re-check of a refunded subscription failed (Dodo)");
        }
    }
}
