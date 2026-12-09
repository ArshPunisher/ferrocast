//! Paddle billing: the pure parts (signatures, status mapping, settings, prices), then the
//! relay's real routes against the fake Paddle and the fake Razorpay in `ferrocast-testkit`:
//! a whole subscription's life, every webhook failure mode, and the rule that one person
//! never pays on both gateways. Nothing here talks to the real Paddle or Razorpay.

use ferrocast_testkit::paddle::{self as fp, FakePaddle};
use ferrocast_testkit::razorpay::{FakeRazorpay, KEY_ID, KEY_SECRET};
use rusqlite::params;
use serde_json::{Value, json};

use super::access::{self, Plan};
use super::paddle::{self, PaddleConfig, sign_header, webhook_signature_ok};
use super::*;
use crate::{Db, router};

const SECRET: &str = "pdl_ntfset_test_0123456789abcdef";
const RZP_SECRET: &str = "whsec-test-0123456789abcdef";
const EMAIL: &str = "Buyer@Example.com";
const EMAIL_KEY: &str = "email-key-for-tests-0123456789abcdef";
const CHECKOUT_BASE: &str = "https://checkout.test.example/pay/";
const DAY: i64 = 86_400_000;

fn now_s() -> i64 {
    now_ms() / 1000
}

// ── Unit: the signature ──────────────────────────────────────────────────────────────

#[test]
fn a_paddle_signature_needs_the_exact_body_secret_and_a_fresh_time() {
    let body = br#"{"event_type":"subscription.created"}"#;
    let now = 1_800_000_000;
    let header = sign_header(SECRET, now, body);
    assert!(webhook_signature_ok(SECRET, body, &header, now));
    assert!(webhook_signature_ok(SECRET, body, &header, now + 300), "five minutes late is fine");
    assert!(webhook_signature_ok(SECRET, body, &header, now - 300), "five minutes early is fine");
    assert!(!webhook_signature_ok(SECRET, body, &header, now + 301), "expired");
    assert!(!webhook_signature_ok(SECRET, body, &header, now - 301), "from the future");
    // Tampered body, another secret, an empty secret.
    assert!(!webhook_signature_ok(SECRET, br#"{"event_type":"subscription.createe"}"#, &header, now));
    assert!(!webhook_signature_ok("another-secret", body, &header, now));
    assert!(!webhook_signature_ok("", body, &sign_header("", now, body), now), "an empty secret never matches");
    // A signature made for another time doesn't carry over to a changed `ts`.
    let h1 = header.split("h1=").nth(1).unwrap();
    assert!(!webhook_signature_ok(SECRET, body, &format!("ts={};h1={h1}", now + 1), now));
    // Malformed headers.
    for bad in ["", "garbage", "ts=abc;h1=00", &format!("ts={now}"), &format!("ts={now};h1=zz"), &format!("h1={h1}")] {
        assert!(!webhook_signature_ok(SECRET, body, bad, now), "{bad:?}");
    }
    let doubled = format!("ts={now};ts={now};h1={h1}");
    assert!(!webhook_signature_ok(SECRET, body, &doubled, now), "two timestamps are refused");
    let short = format!("ts={now};h1={}", &h1[..62]);
    assert!(!webhook_signature_ok(SECRET, body, &short, now), "a short digest");
}

#[test]
fn any_h1_may_match_while_a_secret_is_rotated() {
    let body = b"{}";
    let now = 1_800_000_000;
    let old = sign_header("old-secret-0123456789", now, body);
    let new = sign_header(SECRET, now, body);
    let h = |s: &str| s.split("h1=").nth(1).unwrap().to_string();
    // Paddle sends one h1 per active secret.
    let both = format!("ts={now};h1={};h1={}", h(&old), h(&new));
    assert!(webhook_signature_ok(SECRET, body, &both, now));
    assert!(webhook_signature_ok("old-secret-0123456789", body, &both, now));
    assert!(!webhook_signature_ok("a-third-secret-0123456", body, &both, now));
    let junk_then_good = format!("ts={now};h1=nothex;h1={}", h(&new));
    assert!(webhook_signature_ok(SECRET, body, &junk_then_good, now), "an unreadable h1 is skipped");
}

// ── Unit: Paddle's statuses ──────────────────────────────────────────────────────────

fn t(secs: i64) -> String {
    fp::rfc3339(secs)
}

fn entity(status: &str, ends_in_days: i64, scheduled: Option<&str>, canceled_ago_days: Option<i64>) -> Value {
    let now = now_s();
    json!({
        "id": "sub_01abc", "status": status, "customer_id": "ctm_01abc", "currency_code": "USD",
        "custom_data": { "product": "ferrocast-pro" },
        "items": [{ "price": { "id": "pri_01abc", "product_id": fp::PRODUCT_ID,
                               "billing_cycle": { "interval": "month", "frequency": 1 } } }],
        "current_billing_period": { "starts_at": t(now - 30 * 86_400 + ends_in_days * 86_400),
                                    "ends_at": t(now + ends_in_days * 86_400) },
        "scheduled_change": scheduled.map(|a| json!({ "action": a })),
        "canceled_at": canceled_ago_days.map(|d| t(now - d * 86_400)),
    })
}

#[test]
fn paddles_statuses_map_onto_the_relays() {
    let now = now_ms();
    let end = |v: &Value| paddle::sub_view(v).unwrap().synced;
    let a = end(&entity("active", 10, None, None));
    assert_eq!((a.status.as_str(), a.cancel_at_end), ("active", Some(false)));
    assert!((a.current_end.unwrap() - (now + 10 * DAY)).abs() < 5_000);
    assert_eq!(end(&entity("trialing", 10, None, None)).status, "active");
    for action in ["cancel", "pause"] {
        assert_eq!(end(&entity("active", 10, Some(action), None)).cancel_at_end, Some(true), "{action}");
    }
    assert_eq!(end(&entity("active", 10, Some("resume"), None)).cancel_at_end, Some(false));
    // past_due never moves the end: the unpaid renewal's period isn't paid for.
    let p = end(&entity("past_due", 30, None, None));
    assert_eq!((p.status.as_str(), p.current_end, p.cancel_at_end), ("past_due", None, Some(false)));
    let paused = end(&entity("paused", 10, None, None));
    assert_eq!((paused.status.as_str(), paused.current_end, paused.cancel_at_end), ("paused", None, Some(false)));
    // Cancelled at the period's end: the end. Cancelled now with time left: now.
    let c = end(&entity("canceled", -1, None, Some(1)));
    assert_eq!((c.status.as_str(), c.cancel_at_end), ("cancelled", Some(true)), "Paddle's spelling is normalised");
    let at_end = end(&entity("canceled", 0, None, Some(0)));
    assert!(at_end.current_end.unwrap() <= now + 5_000);
    let immediate = end(&entity("canceled", 20, None, Some(0)));
    assert!(immediate.current_end.unwrap() <= now + 5_000, "an immediate cancel doesn't keep the paid period");
    let later_cancel = end(&entity("canceled", 5, None, Some(0)));
    assert!(later_cancel.current_end.unwrap() < now + DAY, "the earlier of the two");
    // Unknown statuses are kept as they are (and grant nothing).
    assert_eq!(end(&entity("something-new", 10, None, None)).status, "something-new");
    assert!(paddle::sub_view(&json!({ "id": "x" })).is_none(), "no usable id");
    assert!(paddle::sub_view(&json!({ "id": "sub_1" })).is_none(), "no status");
}

#[test]
fn past_due_keeps_only_the_grace_after_the_last_paid_end() {
    let end = 1_000_000_000_000;
    let s = |status: &str, cancel: bool| access::SubState {
        status: status.into(),
        current_end: Some(end),
        cancel_at_end: cancel,
        refunded: false,
    };
    assert_eq!(access::access_until(&s("past_due", false)), Some(end + access::GRACE_MS));
    assert_eq!(access::access_until(&s("past_due", true)), Some(end), "cancelled and failing: no grace");
    assert!(access::BLOCKING.contains(&"past_due") && access::OPEN.contains(&"past_due"));
    assert_eq!(access::access_until(&s("paused", false)), None);
    assert_eq!(access::access_until(&s("cancelled", false)), Some(end));
}

#[test]
fn adjustments_end_pro_only_when_the_whole_payment_is_refunded() {
    let adj = |action: &str, status: &str, kind: &str, total: i64| json!({ "id": "adj_01a", "action": action, "status": status, "type": kind, "totals": { "total": total.to_string() } });
    let paid = 1300;
    assert!(paddle::fully_refunded(&[adj("refund", "approved", "full", 1300)], paid));
    assert!(paddle::fully_refunded(&[adj("chargeback", "approved", "full", 1300)], paid));
    assert!(paddle::fully_refunded(
        &[adj("refund", "approved", "partial", 700), adj("refund", "approved", "partial", 600)],
        paid
    ));
    assert!(!paddle::fully_refunded(&[adj("refund", "approved", "partial", 500)], paid), "goodwill keeps Pro");
    assert!(!paddle::fully_refunded(&[adj("refund", "pending_approval", "full", 1300)], paid), "not approved yet");
    assert!(!paddle::fully_refunded(&[adj("refund", "rejected", "full", 1300)], paid));
    assert!(!paddle::fully_refunded(&[adj("credit", "approved", "full", 1300)], paid), "a credit isn't money back");
    assert!(!paddle::fully_refunded(&[], paid));
    assert!(!paddle::fully_refunded(&[], 0), "a free transaction has nothing to refund");
}

#[test]
fn adjustment_row_keeps_only_refunds_and_chargebacks() {
    let row = |action: &str, id: &str| {
        json!({
            "id": id,
            "action": action,
            "status": "approved",
            "totals": { "total": "500" },
            "created_at": "2026-09-01T00:00:00Z"
        })
    };
    assert!(paddle::adjustment_row(&row("refund", "adj_01r")).is_some());
    assert!(paddle::adjustment_row(&row("chargeback", "adj_01c")).is_some());
    assert_eq!(paddle::adjustment_row(&row("credit", "adj_01k")), None, "Paddle credits are not refunds");
}

#[test]
fn logs_never_carry_paddles_error_text() {
    let e = paddle::PaddleError::Refused(400, "email buyer@example.com is not valid".into());
    assert!(!e.safe().contains("buyer@"), "{}", e.safe());
    assert!(e.safe().contains("400"));
}

// ── Unit: settings ───────────────────────────────────────────────────────────────────

fn good() -> PaddleConfig {
    PaddleConfig {
        env: Some("sandbox".into()),
        api_key: Some(fp::API_KEY.into()),
        webhook_secret: Some(SECRET.into()),
        client_token: Some(fp::CLIENT_TOKEN.into()),
        product_id: Some(fp::PRODUCT_ID.into()),
        price_monthly: Some("pri_01m".into()),
        price_yearly: Some("pri_01y".into()),
        checkout_url: None,
        api_url: None,
    }
}

#[test]
fn paddle_stays_off_unless_every_setting_fits_its_environment() {
    assert!(good().ready());
    assert_eq!(PaddleConfig::default().problem(), Some("PADDLE_ENV isn't set"));
    let live = |f: &dyn Fn(&mut PaddleConfig)| {
        let mut c = PaddleConfig {
            env: Some("live".into()),
            api_key: Some("pdl_live_apikey_x".into()),
            client_token: Some("live_x".into()),
            ..good()
        };
        f(&mut c);
        c
    };
    assert!(live(&|_| {}).ready());
    // A sandbox key or token with PADDLE_ENV=live, and the reverse, fail closed.
    assert_eq!(
        live(&|c| c.api_key = Some(fp::API_KEY.into())).problem(),
        Some("PADDLE_API_KEY doesn't match PADDLE_ENV")
    );
    assert_eq!(
        live(&|c| c.client_token = Some(fp::CLIENT_TOKEN.into())).problem(),
        Some("PADDLE_CLIENT_TOKEN doesn't match PADDLE_ENV")
    );
    let sandbox = |f: &dyn Fn(&mut PaddleConfig)| {
        let mut c = good();
        f(&mut c);
        c
    };
    assert!(!sandbox(&|c| c.api_key = Some("pdl_live_apikey_x".into())).ready());
    assert!(!sandbox(&|c| c.client_token = Some("live_x".into())).ready());
    assert!(!sandbox(&|c| c.env = Some("staging".into())).ready());
    for unset in [
        sandbox(&|c| c.api_key = None),
        sandbox(&|c| c.webhook_secret = Some(String::new())),
        sandbox(&|c| c.client_token = None),
        sandbox(&|c| c.product_id = None),
        sandbox(&|c| c.price_monthly = None),
        sandbox(&|c| c.price_yearly = None),
    ] {
        assert_eq!(unset.problem(), Some("a Paddle setting is missing"));
    }
    assert_eq!(good().api_base(), "https://sandbox-api.paddle.com");
    assert_eq!(live(&|_| {}).api_base(), "https://api.paddle.com");
    assert_eq!(PaddleConfig { api_url: Some("http://127.0.0.1:9/".into()), ..good() }.api_base(), "http://127.0.0.1:9");
    let d = format!("{:?}", good());
    assert!(!d.contains(fp::API_KEY) && !d.contains(SECRET) && !d.contains(fp::CLIENT_TOKEN), "{d}");
}

#[test]
fn the_payment_page_must_be_on_the_sites_own_host() {
    let c = good();
    assert_eq!(
        c.checkout_link("txn_01abc").as_deref(),
        Some("https://ferrocast.clearcraftlabs.com/checkout/?_ptxn=txn_01abc")
    );
    assert!(paddle::checkout_url_ok("https://ferrocast.clearcraftlabs.com/checkout/?_ptxn=txn_1", None, false));
    assert!(!paddle::checkout_url_ok("http://ferrocast.clearcraftlabs.com/checkout/", None, true), "https only");
    assert!(!paddle::checkout_url_ok("https://evil.example/checkout/", None, true));
    assert!(!paddle::checkout_url_ok("https://ferrocast.clearcraftlabs.com.evil.example/", None, true));
    let staging = PaddleConfig { checkout_url: Some(CHECKOUT_BASE.into()), ..good() };
    assert_eq!(
        staging.checkout_link("txn_01abc").as_deref(),
        Some("https://checkout.test.example/pay/?_ptxn=txn_01abc")
    );
    assert!(good().checkout_link("a b&c").unwrap().contains("_ptxn=a+b%26c"), "the id is encoded, never spliced in");
    assert!(paddle::paddle_url_ok("https://sandbox-customer-portal.paddle.com/x"));
    assert!(paddle::paddle_url_ok("https://paddle.com/x"));
    assert!(!paddle::paddle_url_ok("https://paddle.com.evil.example/x"));
    assert!(!paddle::paddle_url_ok("http://sandbox-customer-portal.paddle.com/x"));
    assert!(!paddle::paddle_url_ok("https://evilpaddle.com/x"));
}

// A custom payment page (PADDLE_CHECKOUT_URL) carries the transaction id: in live mode it must be
// https on the configured host, without credentials; plain http only for a local test or sandbox.
#[test]
fn a_custom_payment_page_in_live_mode_must_be_https_without_credentials() {
    let live = |url: &str| PaddleConfig {
        env: Some("live".into()),
        api_key: Some("pdl_live_apikey_x".into()),
        client_token: Some("live_x".into()),
        checkout_url: Some(url.into()),
        ..good()
    };
    assert!(live("https://billing.example.com/checkout").ready());
    assert_eq!(
        live("https://billing.example.com/checkout").checkout_link("txn_01abc").as_deref(),
        Some("https://billing.example.com/checkout?_ptxn=txn_01abc")
    );
    for bad in [
        "http://billing.example.com/checkout",
        "http://localhost:8080/checkout",
        "http://127.0.0.1/checkout",
        "https://user:pw@billing.example.com/checkout",
        "ftp://billing.example.com/checkout",
    ] {
        assert_eq!(live(bad).checkout_link("txn_01abc"), None, "{bad}");
        assert!(!live(bad).ready(), "Paddle isn't advertised with a payment page it can't use: {bad}");
    }
    // Sandbox may use a local http page for development, but never plain http to a real host.
    let sandbox = |url: &str| PaddleConfig { checkout_url: Some(url.into()), ..good() };
    assert!(sandbox("http://localhost:8080/checkout").checkout_link("txn_01abc").is_some());
    assert!(sandbox("http://127.0.0.1:9/checkout").checkout_link("txn_01abc").is_some());
    assert_eq!(sandbox("http://billing.example.com/checkout").checkout_link("txn_01abc"), None);
    assert_eq!(sandbox("https://user:pw@billing.example.com/checkout").checkout_link("txn_01abc"), None);
}

#[test]
fn paddle_ids_are_checked_before_they_reach_a_url() {
    for ok in ["sub_01abc", "txn_01H8", "ctm_01x_y"] {
        assert!(paddle::is_id(ok, &ok[..4]), "{ok}");
    }
    for bad in ["sub_", "sub_../x", "sub_a b", "txn_01abc", &format!("sub_{}", "a".repeat(70)), "sub_é"] {
        assert!(!paddle::is_id(bad, "sub_"), "{bad:?}");
    }
}

// ── Unit: USD prices, sales and codes ────────────────────────────────────────────────

fn db() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("relay.db")).unwrap();
    (dir, db)
}

fn sale(id: &str, currencies: &[&str], monthly_pct: i64) -> pricing::SaleRow {
    let now = now_ms();
    pricing::SaleRow {
        id: id.into(),
        name: "Launch".into(),
        headline: "Launch sale".into(),
        message: None,
        discounts: std::collections::BTreeMap::from([("pro_monthly".to_string(), monthly_pct)]),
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
        currencies: currencies.iter().map(|c| c.to_string()).collect(),
        prices_by_currency: std::collections::BTreeMap::new(),
    }
}

// The documented rollback (store.rs) keeps rupee sales and prices and removes everything an old
// relay would read as rupees by mistake: USD list prices and USD-only sales.
#[test]
fn the_rollback_sql_keeps_rupee_sales_and_stops_dollar_only_ones() {
    let (_d, db) = db();
    let now = now_ms();
    db.put_sale(&sale("sale_inr", &["INR"], 30)).unwrap();
    db.put_sale(&sale("sale_both", &["INR", "USD"], 20)).unwrap();
    let mut usd_only = sale("sale_usd", &["USD"], 50);
    usd_only.starts_at = now - 500; // the newest: the one an old relay would pick
    db.put_sale(&usd_only).unwrap();
    db.set_price_in(Plan::Monthly, "USD", 1_500, "o@x.co", now).unwrap();
    db.set_price(Plan::Monthly, 24_900, "o@x.co", now).unwrap();
    assert_eq!(db.live_sale(now).unwrap().unwrap().id, "sale_usd", "before: it would drive rupee prices");
    db.c().execute_batch(store::ROLLBACK_PADDLE_SQL).unwrap();
    let live = db.live_sale(now).unwrap().unwrap();
    assert_ne!(live.id, "sale_usd", "the dollar-only sale no longer applies to anything");
    assert!(db.sale("sale_usd").unwrap().unwrap().stopped_at.is_some(), "stopped, not deleted");
    assert!(db.sale("sale_inr").unwrap().unwrap().stopped_at.is_none());
    assert!(db.sale("sale_both").unwrap().unwrap().stopped_at.is_none(), "a sale that covers rupees stays");
    assert_eq!(db.list_price_in(Plan::Monthly, "INR").unwrap().0, 24_900, "the rupee price stays");
    assert_eq!(db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_300, "the dollar price row is gone");
    let n: i64 = db.c().query_row("SELECT COUNT(*) FROM pro_prices WHERE currency <> 'INR'", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}

fn new_db() -> (tempfile::TempDir, Db) {
    db()
}

// The rollback is all or nothing: if the second statement fails, the first one must not stay done
// (a shell that hits an error leaves the transaction open and exits, which rolls it back).
#[test]
fn the_rollback_sql_is_one_transaction() {
    let (_d, db) = db();
    let now = now_ms();
    db.set_price_in(Plan::Monthly, "USD", 1_500, "o@x.co", now).unwrap();
    db.c().execute_batch("ALTER TABLE pro_sales RENAME TO pro_sales_gone").unwrap();
    assert!(db.c().execute_batch(store::ROLLBACK_PADDLE_SQL).is_err(), "the sale statement fails");
    // What exiting the shell does with a transaction left open.
    let _ = db.c().execute_batch("ROLLBACK");
    assert_eq!(db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_500, "the dollar price is still there");
}

// An editor's save is held to the revision they saw, not only the amount: another save and a change
// back to the same amount, while the gateway was being asked, must not be overwritten.
#[test]
fn a_price_saved_and_changed_back_meanwhile_is_not_overwritten() {
    let (_d, db) = db();
    let seen = db.set_price(Plan::Monthly, 24_900, "a@x.co", 10).unwrap();
    // Another editor saves 29,900 and then goes back to 24,900.
    db.set_price(Plan::Monthly, 29_900, "b@x.co", 20).unwrap();
    db.set_price(Plan::Monthly, 24_900, "b@x.co", 30).unwrap();
    let r = db.set_price_if(Plan::Monthly, "INR", 19_900, Some(Some(seen.id.as_str())), "a@x.co", 40).unwrap();
    assert!(r.is_none(), "the revision changed, though the amount looks the same");
    assert_eq!(db.list_price(Plan::Monthly).unwrap().0, 24_900);
    // With no change in between the save goes through, from a saved price and from the default.
    let now_rev = db.list_price(Plan::Monthly).unwrap().1.unwrap();
    let r = db.set_price_if(Plan::Monthly, "INR", 19_900, Some(Some(now_rev.id.as_str())), "a@x.co", 50).unwrap();
    assert_eq!(r.unwrap().amount, 19_900);
    let (_d2, fresh) = new_db();
    let r = fresh.set_price_if(Plan::Monthly, "INR", 19_900, Some(None), "a@x.co", 1).unwrap();
    assert!(r.is_some(), "the default price was in force and still is");
    let r = fresh.set_price_if(Plan::Monthly, "INR", 18_900, Some(None), "a@x.co", 2).unwrap();
    assert!(r.is_none(), "the default is no longer the price in force");
}

#[test]
fn usd_prices_default_to_13_and_129_and_never_touch_the_rupee_ones() {
    let (_d, db) = db();
    assert_eq!((Plan::Monthly.amount_usd_cents(), Plan::Yearly.amount_usd_cents()), (1_300, 12_900));
    assert_eq!(db.list_price_in(Plan::Monthly, "USD").unwrap(), (1_300, None));
    assert_eq!(db.list_price_in(Plan::Yearly, "USD").unwrap().0, 12_900);
    assert_eq!(db.list_price_in(Plan::Monthly, "EUR").unwrap().0, 0, "a currency Pro isn't sold in has no price");
    db.set_price_in(Plan::Monthly, "USD", 1_500, "o@x.co", 1).unwrap();
    assert_eq!(db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_500);
    assert_eq!(db.list_price(Plan::Monthly).unwrap().0, 39_900, "the rupee price is untouched");
    assert_eq!(db.price_history().unwrap().len(), 0, "the rupee history lists rupee changes only");
    db.set_price(Plan::Monthly, 24_900, "o@x.co", 2).unwrap();
    assert_eq!(db.list_price_in(Plan::Monthly, "USD").unwrap().0, 1_500, "and the other way round");
    assert_eq!(db.list_prices_in("USD").unwrap().get("pro_yearly"), Some(&12_900));
    assert!(pricing::amount_ok_in("USD", 100) && pricing::amount_ok_in("USD", 50_000));
    assert!(!pricing::amount_ok_in("USD", 99) && !pricing::amount_ok_in("USD", 50_001));
    assert!(pricing::amount_ok_in("INR", 1_499_999) && !pricing::amount_ok_in("INR", 1_500_000));
    assert!(!pricing::amount_ok_in("EUR", 1_000));
}

#[test]
fn a_sale_applies_in_the_currencies_it_names_and_a_code_in_all_of_them() {
    let (_d, db) = db();
    let now = now_ms();
    // A sale from before Paddle (INR only) leaves dollars alone.
    db.put_sale(&sale("sale_inr", &["INR"], 30)).unwrap();
    assert_eq!(db.quote_in(Plan::Monthly, "INR", now, None).unwrap().amount, 27_900);
    let usd = db.quote_in(Plan::Monthly, "USD", now, None).unwrap();
    assert_eq!((usd.amount, usd.list, usd.sale, usd.currency.as_str()), (1_300, 1_300, None, "USD"));
    // The same sale for both: 30% off US$13 = US$9.10, rounded down to whole dollars.
    db.put_sale(&sale("sale_inr", &["INR", "USD"], 30)).unwrap();
    assert_eq!(db.quote_in(Plan::Monthly, "USD", now, None).unwrap().amount, 900);
    assert_eq!(db.quote_in(Plan::Monthly, "INR", now, None).unwrap().amount, 27_900);
    assert_eq!(db.quote_in(Plan::Yearly, "USD", now, None).unwrap().amount, 12_900, "the yearly plan isn't on sale");
    // A code lower than the sale wins, in dollars too; a worse one doesn't.
    let better = db.quote_in(Plan::Monthly, "USD", now, Some(("HALF", 50))).unwrap();
    assert_eq!((better.amount, better.code.as_deref(), better.sale), (600, Some("HALF"), None));
    let worse = db.quote_in(Plan::Monthly, "USD", now, Some(("TEN", 10))).unwrap();
    assert_eq!((worse.amount, worse.code), (900, None));
    // A set USD price per currency.
    let mut s = sale("sale_set", &["USD"], 0);
    s.discounts.clear();
    s.prices_by_currency.insert("USD".into(), std::collections::BTreeMap::from([("pro_monthly".to_string(), 700)]));
    db.put_sale(&pricing::SaleRow { stopped_at: Some(now), ..sale("sale_inr", &["INR"], 30) }).unwrap();
    db.put_sale(&s).unwrap();
    assert_eq!(db.quote_in(Plan::Monthly, "USD", now, None).unwrap().amount, 700);
    assert_eq!(db.quote_in(Plan::Monthly, "INR", now, None).unwrap().amount, 39_900, "a USD-only sale");
    // What the website reads.
    let p = pricing::public_prices_in(&db, now, "USD").unwrap();
    assert_eq!(p["prices"], json!({ "currency": "USD", "monthly": 700, "yearly": 12_900 }));
    assert_eq!(p["list_prices"]["monthly"], 1_300);
    assert_eq!(p["sale"]["was"], json!({ "monthly": 1_300 }));
    assert_eq!(p["sale"]["percent_off"], 46);
    let inr = pricing::public_prices(&db, now).unwrap();
    assert_eq!(inr["prices"], json!({ "currency": "INR", "monthly": 39_900, "yearly": 399_900 }));
    assert_eq!(inr["sale"], Value::Null);
}

// ── Integration ──────────────────────────────────────────────────────────────────────

struct W {
    base: String,
    rzp: FakeRazorpay,
    pdl: FakePaddle,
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
        webhook_secret: Some(SECRET.into()),
        client_token: Some(fp::CLIENT_TOKEN.into()),
        product_id: Some(fp::PRODUCT_ID.into()),
        price_monthly: Some(pdl.add_price("month", "USD", 1_300)),
        price_yearly: Some(pdl.add_price("year", "USD", 12_900)),
        checkout_url: Some(CHECKOUT_BASE.into()),
        api_url: Some(pdl.base.clone()),
    }
}

async fn spawn(rzp: FakeRazorpay, pdl: FakePaddle, billing: BillingConfig, paddle: PaddleConfig) -> W {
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
    let st = AppState::new(relay_cfg, db).with_billing(billing).with_paddle(paddle);
    let probe = axum::Router::new().route("/test/pro-only", axum::routing::get(probe)).with_state(st.clone());
    let app = probe.merge(router(st.clone())).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    W { base, rzp, pdl, st, http: reqwest::Client::new(), _dir: dir }
}

async fn probe(State(st): State<AppState>, headers: HeaderMap) -> Result<axum::Json<Value>, ApiError> {
    let ctx = gate::require_pro(&st, &headers).await?;
    Ok(axum::Json(json!({ "sub_id": ctx.sub_id })))
}

/// Both gateways set up and on sale.
async fn world() -> W {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let (b, p) = (rzp_cfg(&rzp, true), pdl_cfg(&pdl));
    spawn(rzp, pdl, b, p).await
}

impl W {
    async fn install(&self) -> String {
        let v: Value = self.http.post(format!("{}/v1/installs", self.base)).send().await.unwrap().json().await.unwrap();
        format!("{}.{}", v["install_id"].as_str().unwrap(), v["install_secret"].as_str().unwrap())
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

    async fn get(&self, path: &str, auth: Option<&str>, country: Option<&str>) -> (u16, Value, HeaderMap) {
        let mut r = self.http.get(format!("{}{path}", self.base));
        if let Some(a) = auth {
            r = r.bearer_auth(a);
        }
        if let Some(c) = country {
            r = r.header("cf-ipcountry", c);
        }
        let res = r.send().await.unwrap();
        let (s, h) = (res.status().as_u16(), res.headers().clone());
        (s, res.json().await.unwrap_or(Value::Null), h)
    }

    async fn status(&self, auth: &str, refresh: bool) -> Value {
        let q = if refresh { "?refresh=1" } else { "" };
        let (s, v, _) = self.get(&format!("/v1/pro/status{q}"), Some(auth), None).await;
        assert_eq!(s, 200, "{v}");
        v
    }

    async fn gate(&self, auth: &str) -> u16 {
        self.get("/test/pro-only", Some(auth), None).await.0
    }

    async fn checkout(&self, auth: &str, plan: &str, gateway: Option<&str>) -> (u16, Value) {
        let mut b = json!({ "plan": plan, "email": EMAIL });
        if let Some(g) = gateway {
            b["gateway"] = json!(g);
        }
        self.post("/v1/pro/checkout", Some(auth), Some(b)).await
    }

    /// A Paddle webhook, signed now unless `header` says otherwise.
    async fn hook(&self, event_id: &str, event_type: &str, data: Value, header: Option<String>) -> (u16, Value) {
        let raw = json!({ "event_id": event_id, "event_type": event_type, "occurred_at": t(now_s()),
                          "notification_id": "ntf_01x", "data": data })
        .to_string();
        let sig = header.unwrap_or_else(|| sign_header(SECRET, now_s(), raw.as_bytes()));
        let res = self
            .http
            .post(format!("{}/billing/paddle/webhook", self.base))
            .header("paddle-signature", sig)
            .header("content-type", "application/json")
            .body(raw)
            .send()
            .await
            .unwrap();
        let s = res.status().as_u16();
        (s, res.json().await.unwrap_or(Value::Null))
    }

    /// The webhooks Paddle sends once a buyer has paid `txn`.
    async fn paid_hooks(&self, txn: &str, sub: &str, tag: &str) {
        let (s, v) = self
            .hook(
                &format!("evt_txn_{tag}"),
                "transaction.completed",
                json!({ "id": txn, "status": "completed", "subscription_id": sub }),
                None,
            )
            .await;
        assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
        let (s, v) = self
            .hook(&format!("evt_sub_{tag}"), "subscription.created", self.pdl.subscription(sub).unwrap(), None)
            .await;
        assert_eq!(s, 200, "{v}");
    }

    /// An install with Pro through Paddle: checkout, payment, webhooks. (auth, subscription id)
    async fn paddle_pro(&self, plan: &str) -> (String, String) {
        let auth = self.install().await;
        let sub = self.paddle_buy(&auth, plan).await;
        (auth, sub)
    }

    async fn paddle_buy(&self, auth: &str, plan: &str) -> String {
        let (s, v) = self.checkout(auth, plan, Some("paddle")).await;
        assert_eq!(s, 201, "{v}");
        let txn = v["transaction_id"].as_str().unwrap().to_string();
        let sub = self.pdl.pay(&txn, 30);
        self.paid_hooks(&txn, &sub, &sub).await;
        sub
    }

    /// An install with Pro through Razorpay.
    async fn razorpay_pro(&self) -> (String, String) {
        let auth = self.install().await;
        let (s, v) = self.checkout(&auth, "monthly", None).await;
        assert_eq!(s, 201, "{v}");
        let id = v["subscription_id"].as_str().unwrap().to_string();
        self.rzp.activate(&id, 30);
        let body =
            json!({ "event": "subscription.activated", "payload": { "subscription": { "entity": { "id": id } } } })
                .to_string();
        let res = self
            .http
            .post(format!("{}/billing/razorpay/webhook", self.base))
            .header("x-razorpay-signature", super::razorpay::sign(RZP_SECRET, body.as_bytes()))
            .header("x-razorpay-event-id", format!("evt_{id}"))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        (auth, id)
    }

    fn sub(&self, id: &str) -> store::SubRow {
        self.st.db.pro_sub(id).unwrap().unwrap()
    }
}

fn install_id(auth: &str) -> &str {
    auth.split('.').next().unwrap()
}

// ── Prices, countries, the two gateways side by side ─────────────────────────────────

#[tokio::test]
async fn prices_keep_the_rupee_shape_and_add_each_gateways_catalogue() {
    let w = world().await;
    let (s, v, h) = w.get("/v1/pro/prices", None, Some("US")).await;
    assert_eq!(s, 200);
    // Apps from before Paddle read these: rupees, never dollars shown as rupees.
    assert_eq!(v["prices"], json!({ "currency": "INR", "monthly": 39_900, "yearly": 399_900 }));
    assert_eq!(v["list_prices"]["currency"], "INR");
    assert_eq!(v["sale"], Value::Null);
    assert_eq!(v["country"], "US");
    assert_eq!(v["recommended_gateway"], "paddle");
    assert_eq!(v["gateways"]["razorpay"]["available"], true);
    assert_eq!(v["gateways"]["razorpay"]["prices"], json!({ "currency": "INR", "monthly": 39_900, "yearly": 399_900 }));
    let p = &v["gateways"]["paddle"];
    assert_eq!(
        (p["available"].clone(), p["currency"].clone(), p["env"].clone()),
        (json!(true), json!("USD"), json!("sandbox"))
    );
    assert_eq!(p["client_token"], fp::CLIENT_TOKEN);
    assert_eq!(p["prices"], json!({ "currency": "USD", "monthly": 1_300, "yearly": 12_900 }));
    assert_eq!(p["list_prices"]["yearly"], 12_900);
    // Per-visitor answers must never sit in a shared cache (Cloudflare).
    assert_eq!(h["cache-control"], "private, max-age=60");
    let text = v.to_string();
    assert!(!text.contains(fp::API_KEY) && !text.contains(SECRET), "no secret in a public answer");
}

#[tokio::test]
async fn india_is_pointed_at_razorpay_and_everyone_else_at_paddle() {
    let w = world().await;
    for (country, want) in [
        (Some("IN"), "razorpay"),
        (Some("in"), "razorpay"),
        (Some("US"), "paddle"),
        (Some("DE"), "paddle"),
        (Some("XX"), "paddle"),
        (Some("T1"), "paddle"),
        (None, "paddle"),
        (Some("not-a-country"), "paddle"),
    ] {
        let (_, v, _) = w.get("/v1/pro/prices", None, country).await;
        assert_eq!(v["recommended_gateway"], want, "{country:?}");
    }
    let (_, v, _) = w.get("/v1/pro/prices", None, Some("not-a-country")).await;
    assert_eq!(v["country"], Value::Null, "an odd header is dropped, not echoed");
    // The same through an install's status.
    let auth = w.install().await;
    let (_, v, _) = w.get("/v1/pro/status", Some(&auth), Some("IN")).await;
    assert_eq!((v["recommended_gateway"].clone(), v["country"].clone()), (json!("razorpay"), json!("IN")));
    assert_eq!(v["gateways"]["paddle"]["prices"]["monthly"], 1_300);
    assert_eq!(v["gateway"], Value::Null, "no subscription yet");
}

#[tokio::test]
async fn the_fallback_is_the_other_gateway_when_one_isnt_set_up() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let b = rzp_cfg(&rzp, true);
    // Paddle off: an American visitor is offered Razorpay.
    let w = spawn(rzp.clone(), pdl.clone(), b.clone(), PaddleConfig::default()).await;
    let (_, v, _) = w.get("/v1/pro/prices", None, Some("US")).await;
    assert_eq!(v["recommended_gateway"], "razorpay");
    assert_eq!(
        v["gateways"]["paddle"],
        json!({ "available": false, "currency": "USD", "prices": null, "list_prices": null,
                                                 "sale": null, "env": null, "client_token": null })
    );
    // Razorpay off: an Indian visitor is offered Paddle.
    let w = spawn(
        rzp.clone(),
        pdl.clone(),
        BillingConfig { sales_open: true, email_key: Some(EMAIL_KEY.into()), ..BillingConfig::default() },
        pdl_cfg(&pdl),
    )
    .await;
    let (_, v, _) = w.get("/v1/pro/prices", None, Some("IN")).await;
    assert_eq!(v["recommended_gateway"], "paddle");
    assert_eq!(v["gateways"]["razorpay"]["available"], false);
    // A mismatched environment keeps Paddle off, and says so only in the log.
    let bad = PaddleConfig { api_key: Some("pdl_live_apikey_x".into()), ..pdl_cfg(&pdl) };
    let w = spawn(rzp, pdl, b, bad).await;
    let (_, v, _) = w.get("/v1/pro/prices", None, Some("US")).await;
    assert_eq!(v["gateways"]["paddle"]["available"], false);
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("paddle_unavailable")), "{v}");
}

// ── Checkout ─────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_paddle_checkout_makes_a_transaction_and_a_payment_link() {
    let w = world().await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "yearly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let txn = v["transaction_id"].as_str().unwrap();
    assert!(txn.starts_with("txn_"));
    assert_eq!(v["checkout_url"], format!("{CHECKOUT_BASE}?_ptxn={txn}"));
    assert_eq!(
        (v["gateway"].clone(), v["currency"].clone(), v["amount"].clone()),
        (json!("paddle"), json!("USD"), json!(12_900))
    );
    assert_eq!(v["subscription_id"], Value::Null, "there is no subscription until it's paid");
    assert_eq!((v["env"].clone(), v["client_token"].clone()), (json!("sandbox"), json!(fp::CLIENT_TOKEN)));
    // What was sent to Paddle: the configured price, an automatic collection, our custom data.
    let t = w.pdl.transaction(txn).unwrap();
    assert_eq!(t["items"][0]["price"]["id"], w.st.paddle_cfg.price_yearly.clone().unwrap());
    assert_eq!(t["custom_data"]["product"], "ferrocast-pro");
    assert_eq!(t["custom_data"]["install"], install_id(&auth));
    assert!(!t["custom_data"].to_string().contains("Buyer@"), "no email in custom data, only its keyed hash");
    let ck = w.st.db.paddle_checkout(txn).unwrap().unwrap();
    assert_eq!(
        (ck.status.as_str(), ck.amount, ck.list_amount, ck.owner_kind.as_str()),
        ("ready", 12_900, 12_900, "install")
    );
    assert_eq!(w.st.db.pro_sub_for_install(install_id(&auth)).unwrap(), None, "unpaid: no subscription row");
    assert_eq!(w.rzp.count("POST", "/v1/subscriptions"), 0, "Razorpay was never asked");
    let st = w.status(&auth, false).await;
    assert_eq!(st["pro"], false);
}

#[tokio::test]
async fn checkout_answers_every_refusal_with_its_own_status() {
    let w = world().await;
    let auth = w.install().await;
    assert_eq!(w.checkout(&auth, "monthly", Some("stripe")).await.0, 422, "an unknown gateway");
    let (s, v) =
        w.post("/v1/pro/checkout", Some(&auth), Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": 5 }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("invalid_gateway")));
    assert_eq!(w.checkout(&auth, "weekly", Some("paddle")).await.0, 422);
    let (s, v) = w
        .post("/v1/pro/checkout", Some(&auth), Some(json!({ "plan": "monthly", "email": "nope", "gateway": "paddle" })))
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (422, Some("invalid_email")));
    assert_eq!(w.post("/v1/pro/checkout", None, Some(json!({}))).await.0, 401);
    // Omitting the gateway is Razorpay, as for every app from before Paddle.
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!((s, v["gateway"].clone()), (201, json!("razorpay")), "{v}");
    // Paddle down: 502 with its own code, nothing kept, nothing charged.
    let other = w.install().await;
    w.pdl.fail_all(Some(500));
    let (s, v) = w.checkout(&other, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    w.pdl.fail_all(None);
    assert!(w.st.db.open_paddle_checkouts(&[("install".into(), install_id(&other).into())]).unwrap().is_empty());
    // Sales closed: 409 whatever the gateway.
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let closed = spawn(rzp.clone(), pdl.clone(), rzp_cfg(&rzp, false), pdl_cfg(&pdl)).await;
    let a = closed.install().await;
    let (s, v) = closed.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("pro_not_on_sale")));
}

#[tokio::test]
async fn a_price_that_doesnt_match_what_pro_charges_is_refused() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let mut cfg = pdl_cfg(&pdl);
    for (what, bad) in [
        ("amount", pdl.add_price("month", "USD", 500)),
        ("currency", pdl.add_price("month", "EUR", 1_300)),
        ("interval", pdl.add_price("year", "USD", 1_300)),
        ("product", pdl.add_price_raw("pro_01other", "month", 1, "USD", 1_300)),
        ("frequency", pdl.add_price_raw(fp::PRODUCT_ID, "month", 3, "USD", 1_300)),
    ] {
        cfg.price_monthly = Some(bad);
        let w = spawn(rzp.clone(), pdl.clone(), rzp_cfg(&rzp, true), cfg.clone()).await;
        let auth = w.install().await;
        let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
        assert_eq!((s, v["error"]["code"].as_str()), (503, Some("billing_misconfigured")), "{what}: {v}");
        assert_eq!(w.pdl.count("POST", "/transactions"), 0, "{what}: no transaction for a wrong price");
    }
}

// The price's effective charge is what the buyer sees, so a price with a country override or a
// trial period (the base amount still matches) is refused, and a price an operator edits in
// Paddle after one good checkout is checked again for the next one.
#[tokio::test]
async fn a_price_with_overrides_or_a_trial_or_edited_since_is_refused() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let mut cfg = pdl_cfg(&pdl);
    for (what, edit) in [
        (
            "override",
            json!({ "unit_price_overrides": [{ "country_codes": ["IN"],
                                                         "unit_price": { "amount": "100", "currency_code": "USD" } }] }),
        ),
        ("trial", json!({ "trial_period": { "interval": "day", "frequency": 7 } })),
    ] {
        let bad = pdl.add_price("month", "USD", 1_300);
        pdl.edit_price(&bad, |p| {
            for (k, v) in edit.as_object().unwrap() {
                p[k] = v.clone();
            }
        });
        cfg.price_monthly = Some(bad);
        let w = spawn(rzp.clone(), pdl.clone(), rzp_cfg(&rzp, true), cfg.clone()).await;
        let auth = w.install().await;
        let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
        assert_eq!((s, v["error"]["code"].as_str()), (503, Some("billing_misconfigured")), "{what}: {v}");
    }
    // A good price passes, then an operator raises it in Paddle: the next checkout is refused,
    // not sold at the old quote.
    let good_price = pdl.add_price("month", "USD", 1_300);
    cfg.price_monthly = Some(good_price.clone());
    let w = spawn(rzp.clone(), pdl.clone(), rzp_cfg(&rzp, true), cfg).await;
    let a = w.install().await;
    assert_eq!(w.checkout(&a, "monthly", Some("paddle")).await.0, 201);
    pdl.edit_price(&good_price, |p| p["unit_price"]["amount"] = json!("1500"));
    let b = w.install().await;
    let before = w.pdl.count("POST", "/transactions");
    let (s, v) = w.checkout(&b, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("billing_misconfigured")), "{v}");
    assert_eq!(w.pdl.count("POST", "/transactions"), before, "no transaction at a price that moved");
}

// The transaction Paddle made is checked too, not only the price read a moment before: an edit in
// between, or a transaction that doesn't carry the quoted amount, is refused.
#[tokio::test]
async fn a_transaction_that_doesnt_charge_the_quote_is_refused() {
    let w = world().await;
    let a = w.install().await;
    w.pdl.tamper_transactions(Some(json!({ "unit_price": { "amount": "1500", "currency_code": "USD" } })));
    let (s, v) = w.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert!(w.st.db.open_paddle_checkouts(&[("install".into(), install_id(&a).into())]).unwrap().is_empty());
}

#[tokio::test]
async fn a_discount_code_gets_a_price_of_its_own_and_its_use_is_held_until_abandoned() {
    let w = world().await;
    let now = now_ms();
    w.st.db
        .add_code(&codes::CodeRow {
            code: "SAVE20".into(),
            kind: "discount".into(),
            days: None,
            percent_off: Some(20),
            applies_period: None,
            max_uses: Some(1),
            valid_until: None,
            active: true,
            note: None,
            created_by: "o@x.co".into(),
            created_at: now,
            used: 0,
        })
        .unwrap();
    let a = w.install().await;
    // What redeeming shows: rupees as before, plus both currencies.
    let (s, v) = w.post("/v1/pro/redeem", Some(&a), Some(json!({ "code": "save20" }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["prices"]["monthly"], json!({ "list": 39_900, "amount": 31_900, "code_applies": true }));
    assert_eq!(
        v["by_currency"]["USD"]["prices"]["monthly"],
        json!({ "list": 1_300, "amount": 1_000, "code_applies": true })
    );
    assert_eq!(v["by_currency"]["INR"]["prices"], v["prices"]);
    // 20% off US$13 = US$10.40, rounded down to US$10: a price made for it.
    let (s, v) = w
        .post(
            "/v1/pro/checkout",
            Some(&a),
            Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle", "code": "SAVE20" })),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(
        (v["amount"].clone(), v["list_amount"].clone(), v["code_applied"].clone()),
        (json!(1_000), json!(1_300), json!(true))
    );
    assert_eq!(w.pdl.count("POST", "/prices"), 1);
    let made = w.st.db.paddle_price(Plan::Monthly, "USD", 1_000).unwrap().unwrap();
    assert_eq!(w.pdl.transaction(v["transaction_id"].as_str().unwrap()).unwrap()["items"][0]["price"]["id"], made);
    assert_eq!(w.st.db.code("SAVE20", now_ms()).unwrap().unwrap().used, 1, "an unpaid checkout holds the use");
    let b = w.install().await;
    let (s, v) = w
        .post(
            "/v1/pro/checkout",
            Some(&b),
            Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle", "code": "SAVE20" })),
        )
        .await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("code_used_up")), "{v}");
    // Paid: the use sticks to the subscription (`code_uses_for_sub`).
    let txn = w.st.db.open_paddle_checkouts(&[("install".into(), install_id(&a).into())]).unwrap()[0].txn_id.clone();
    let sub = w.pdl.pay(&txn, 30);
    w.paid_hooks(&txn, &sub, "c").await;
    assert_eq!(w.st.db.code_uses_for_sub(&sub).unwrap()[0].0, "SAVE20");
    assert_eq!(w.st.db.code("SAVE20", now_ms()).unwrap().unwrap().used, 1);
    assert_eq!(w.st.db.sub_price(&sub).unwrap().unwrap().amount, 1_000);
    // A second one at the same amount reuses the price (Paddle was asked once).
    assert_eq!(w.pdl.count("POST", "/prices"), 1);
}

#[tokio::test]
async fn an_abandoned_paddle_checkout_gives_its_code_use_back() {
    let w = world().await;
    let now = now_ms();
    w.st.db
        .add_code(&codes::CodeRow {
            code: "ONCE".into(),
            kind: "discount".into(),
            days: None,
            percent_off: Some(50),
            applies_period: None,
            max_uses: Some(1),
            valid_until: None,
            active: true,
            note: None,
            created_by: "o@x.co".into(),
            created_at: now,
            used: 0,
        })
        .unwrap();
    let a = w.install().await;
    let (s, _) = w
        .post(
            "/v1/pro/checkout",
            Some(&a),
            Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle", "code": "ONCE" })),
        )
        .await;
    assert_eq!(s, 201);
    assert_eq!(w.st.db.code("ONCE", now_ms()).unwrap().unwrap().used, 1);
    let later = now_ms() + CHECKOUT_EXPIRES_S * 1000 + 1;
    assert_eq!(w.st.db.code("ONCE", later).unwrap().unwrap().used, 0, "two days on, an unpaid one gives it back");
    // Replaced by a newer checkout (without the code): abandoned, the use is free at once.
    let (s, _) = w.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!(s, 201);
    assert_eq!(w.st.db.code("ONCE", now_ms()).unwrap().unwrap().used, 0);
}

// ── A subscription's life ────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_paddle_subscription_from_checkout_to_pro() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let row = w.sub(&sub);
    assert_eq!(
        (row.gateway.as_str(), row.currency.as_str(), row.status.as_str(), row.plan.as_str()),
        ("paddle", "USD", "active", "monthly")
    );
    assert!(row.customer_id.as_deref().is_some_and(|c| c.starts_with("ctm_")));
    assert!(row.current_end.unwrap() > now_ms() + 29 * DAY);
    let v = w.status(&auth, false).await;
    assert_eq!(
        (v["pro"].clone(), v["gateway"].clone(), v["currency"].clone()),
        (json!(true), json!("paddle"), json!("USD"))
    );
    assert_eq!(v["subscription_id"], sub.as_str());
    assert_eq!(v["prices"]["currency"], "INR", "the top-level prices are still rupees");
    assert_eq!(w.gate(&auth).await, 200, "every Pro feature sees it");
    // The payment is kept with its tax, and the checkout is done.
    let pay = w.st.db.pro_payment(w.pdl.transaction_ids().first().unwrap()).unwrap().unwrap();
    assert_eq!(pay, (sub.clone(), 1_300));
    let c: (String, i64, String) =
        w.st.db
            .c()
            .query_row("SELECT gateway, tax, currency FROM pro_payments", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
    assert_eq!(c, ("paddle".into(), 0, "USD".into()));
    let ck: String = w.st.db.c().query_row("SELECT status FROM paddle_checkouts", [], |r| r.get(0)).unwrap();
    assert_eq!(ck, "completed");
    let price = w.st.db.sub_price(&sub).unwrap().unwrap();
    assert_eq!((price.amount, price.list_amount), (1_300, 1_300));
    // A second checkout is refused: this install has Pro (409, any gateway).
    for gw in [Some("paddle"), None] {
        let (s, v) = w.checkout(&auth, "yearly", gw).await;
        assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{gw:?}: {v}");
    }
}

#[tokio::test]
async fn tax_is_kept_apart_from_the_price() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay_with_tax(&txn, 30, 260); // 20% VAT on US$13
    w.paid_hooks(&txn, &sub, "tax").await;
    let (amount, tax): (i64, i64) = w
        .st
        .db
        .c()
        .query_row("SELECT amount, tax FROM pro_payments WHERE payment_id = ?1", [&txn], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((amount, tax), (1_560, 260), "the gross total paid, and the tax in it");
    assert_eq!(w.st.db.sub_price(&sub).unwrap().unwrap().amount, 1_300, "the plan's price is without tax");
}

#[tokio::test]
async fn the_subscription_event_may_come_before_the_payment_event() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    let (s, _) = w.hook("evt_a", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 200, "Pro as soon as either event lands");
    // The payment of the checkout that made the subscription is recorded with it, so a lost
    // transaction.completed leaves no refund unnoticed.
    assert_eq!(w.st.db.pro_payment(&txn).unwrap().unwrap().1, 1_300);
    let (s, v) = w.hook("evt_b", "transaction.completed", json!({ "id": txn, "subscription_id": sub }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")));
    assert_eq!(w.st.db.pro_payment(&txn).unwrap().unwrap().1, 1_300);
    assert_eq!(w.st.db.pro_installs(&sub).unwrap(), 1, "linked once");
}

#[tokio::test]
async fn a_renewal_extends_pro_and_records_its_payment() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    // A month on: the paid period is nearly over.
    w.pdl.set_period(&sub, 29, 1);
    let (s, _) = w.hook("evt_near_end", "subscription.updated", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    let first_end = w.sub(&sub).current_end.unwrap();
    assert!(first_end < now_ms() + 2 * DAY);
    let txn = w.pdl.renew(&sub, 30);
    let (s, v) = w
        .hook(
            "evt_renew",
            "transaction.completed",
            json!({ "id": txn, "subscription_id": sub, "origin": "subscription_recurring" }),
            None,
        )
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert!(w.sub(&sub).current_end.unwrap() > first_end + 20 * DAY);
    assert_eq!(w.st.db.pro_payment(&txn).unwrap().unwrap().0, sub);
    assert_eq!(w.gate(&auth).await, 200);
}

#[tokio::test]
async fn a_failed_renewal_gets_three_days_and_never_a_free_cycle() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let paid_end = w.sub(&sub).current_end.unwrap();
    // Paddle moves the billing period on to the unpaid cycle while it retries the card.
    w.pdl.past_due(&sub, Some(60));
    let (s, _) = w.hook("evt_pd", "subscription.past_due", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    let row = w.sub(&sub);
    assert_eq!(row.status, "past_due");
    assert_eq!(row.current_end, Some(paid_end), "the unpaid cycle's end was not taken");
    assert_eq!(w.gate(&auth).await, 200, "paid through the end, so still Pro");
    let v = w.status(&auth, false).await;
    assert_eq!(v["status"], "past_due");
    assert_eq!(v["access_until"], paid_end + access::GRACE_MS);
    // The paid period ran out four days ago: past the grace, no Pro (402).
    w.st.db
        .c()
        .execute("UPDATE pro_subs SET current_end = ?2 WHERE id = ?1", params![sub, now_ms() - 4 * DAY])
        .unwrap();
    assert_eq!(w.gate(&auth).await, 402);
    // Two days ago: inside the grace.
    w.st.db
        .c()
        .execute("UPDATE pro_subs SET current_end = ?2 WHERE id = ?1", params![sub, now_ms() - 2 * DAY])
        .unwrap();
    assert_eq!(w.gate(&auth).await, 200);
    // And it blocks a new checkout meanwhile.
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    // The card works again: a renewal, a new period, past_due ends.
    w.pdl.set_period(&sub, 1, 29);
    let txn = w.pdl.renew(&sub, 30);
    let (s, _) = w.hook("evt_ok", "transaction.completed", json!({ "id": txn, "subscription_id": sub }), None).await;
    assert_eq!(s, 200);
    let row = w.sub(&sub);
    assert_eq!(row.status, "active");
    assert!(row.current_end.unwrap() > now_ms() + 25 * DAY);
}

#[tokio::test]
async fn a_first_payment_that_fails_before_any_period_falls_back_to_the_periods_start() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.past_due(&sub, None);
    let started =
        w.pdl.subscription(&sub).unwrap()["current_billing_period"]["starts_at"].as_str().unwrap().to_string();
    let (s, _) = w.hook("evt_x", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    let end = w.sub(&sub).current_end.unwrap();
    assert!((end - crate::kick::rfc3339_ms(&started).unwrap()).abs() < 1000, "the unpaid period's start, not its end");
}

#[tokio::test]
async fn paused_subscriptions_give_no_pro_and_resuming_gives_it_back() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    w.pdl.set_status(&sub, "paused");
    let (s, _) = w.hook("evt_p", "subscription.paused", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.sub(&sub).status, "paused");
    assert_eq!(w.gate(&auth).await, 402);
    w.pdl.set_status(&sub, "active");
    let (s, _) = w.hook("evt_r", "subscription.resumed", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 200);
}

/// The same relay (same database) restarted with another Paddle setting.
async fn reopen(w: &W, paddle: PaddleConfig) -> W {
    let db = Db::open(&w._dir.path().join("relay.db")).unwrap();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let cfg = crate::Config {
        public_url: base.clone(),
        tip_url: None,
        kick_client_id: None,
        kick_client_secret: None,
        kick_id_url: base.clone(),
        kick_api_url: base.clone(),
    };
    let st = AppState::new(cfg, db).with_billing(rzp_cfg(&w.rzp, true)).with_paddle(paddle);
    let app = router(st.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await });
    W {
        base,
        rzp: w.rzp.clone(),
        pdl: w.pdl.clone(),
        st,
        http: reqwest::Client::new(),
        _dir: tempfile::tempdir().unwrap(),
    }
}

// A mistyped checkout page address must stop new Paddle checkouts, not the people who already pay:
// they can still cancel, refresh, restore and be reconciled, as the API settings are fine.
#[tokio::test]
async fn a_bad_checkout_page_address_stops_new_checkouts_but_not_existing_subscribers() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let bad = reopen(&w, PaddleConfig { checkout_url: Some("http://evil.example/x".into()), ..pdl_cfg(&w.pdl) }).await;
    assert!(!bad.st.paddle_cfg.ready() && bad.st.paddle_cfg.api_ready());
    // No new link, and nothing was made at Paddle for it.
    let before = w.pdl.transaction_ids().len();
    let other = bad.install().await;
    let (s, v) = bad.checkout(&other, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("paddle_unavailable")), "{v}");
    assert_eq!(w.pdl.transaction_ids().len(), before, "no transaction was made");
    // The subscriber cancels through the relay.
    let (s, v) = bad.post("/v1/pro/cancel", Some(&auth), None).await;
    assert_eq!((s, v["cancel_at_period_end"].as_bool()), (200, Some(true)), "{v}");
    assert_eq!(w.pdl.count("POST", &format!("/subscriptions/{sub}/cancel")), 1);
    // The daily run still reads Paddle: the subscription ended there, and the relay learns of it.
    w.pdl.set_period(&sub, 30, 0);
    w.pdl.cancel_now(&sub);
    assert!(reconcile(&bad.st).await >= 1, "the daily run read the subscription");
    assert_eq!(bad.sub(&sub).status, "cancelled");
}

// A waiting checkout that can't be read must not hide a later one that was paid: every waiting
// checkout is read, and only if none is paid is the error given.
#[tokio::test]
async fn a_checkout_that_cant_be_read_doesnt_hide_a_paid_one() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let paid_txn = v["transaction_id"].as_str().unwrap().to_string();
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let stuck_txn = v["transaction_id"].as_str().unwrap().to_string();
    // The first link (older, so read second) was open in a tab and gets paid; no event arrives.
    w.st.db.c().execute("UPDATE paddle_checkouts SET status = 'ready' WHERE txn_id = ?1", [&paid_txn]).unwrap();
    w.pdl.set_transaction_status(&paid_txn, "ready");
    w.pdl.pay(&paid_txn, 30);
    w.pdl.fail_reading_transaction(Some(&stuck_txn));
    assert_eq!(ck_status(&w, &stuck_txn), "ready");
    let owners = vec![("install".to_string(), install_id(&auth).to_string())];
    let paid = paddle_flow::clear_pending(&w.st, &owners, false).await;
    assert!(matches!(paid, Ok(paddle_flow::Paid::Yes)), "the paid one was found despite the other failing");
    assert_eq!(w.gate(&auth).await, 200);
    // With nothing paid, the failure is still reported, never hidden as "nothing waiting".
    let w2 = world().await;
    let a2 = w2.install().await;
    let (_, v) = w2.checkout(&a2, "monthly", Some("paddle")).await;
    w2.pdl.fail_reading_transaction(v["transaction_id"].as_str());
    let owners = vec![("install".to_string(), install_id(&a2).to_string())];
    assert!(paddle_flow::clear_pending(&w2.st, &owners, false).await.is_err());
}

#[tokio::test]
async fn cancelling_stops_renewal_but_keeps_the_paid_period() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let (s, v) = w.post("/v1/pro/cancel", Some(&auth), None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["cancel_at_period_end"], true);
    assert_eq!(v["pro"], true);
    assert_eq!(w.pdl.count("POST", &format!("/subscriptions/{sub}/cancel")), 1);
    assert_eq!(
        w.pdl.subscription(&sub).unwrap()["scheduled_change"]["action"],
        "cancel",
        "at the period's end, not now"
    );
    let end = w.sub(&sub).current_end.unwrap();
    assert_eq!(w.status(&auth, false).await["access_until"], end, "no grace once cancelled");
    let (s, v) = w.post("/v1/pro/cancel", Some(&auth), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_cancelled")));
    // Period end: Paddle's `canceled`, spelled our way, still honours what was paid.
    w.pdl.set_period(&sub, 30, 0);
    w.pdl.cancel_now(&sub);
    let (s, _) = w.hook("evt_c", "subscription.canceled", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.sub(&sub).status, "cancelled");
    assert_eq!(w.gate(&auth).await, 402, "the period is over");
    // It may buy again once it's over.
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
}

#[tokio::test]
async fn cancelling_at_paddle_right_now_ends_pro_now_not_at_the_period_end() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    w.pdl.cancel_now(&sub); // 30 days of paid period left, cancelled now (an admin, a dispute)
    let (s, _) = w.hook("evt_now", "subscription.canceled", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert!(w.sub(&sub).current_end.unwrap() <= now_ms() + 1000);
    assert_eq!(w.gate(&auth).await, 402);
    // Cancelling something Paddle won't cancel: 409 with Paddle's reason.
    let (a2, sub2) = w.paddle_pro("monthly").await;
    w.pdl.cancel_now(&sub2);
    let (s, v) = w.post("/v1/pro/cancel", Some(&a2), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("not_cancellable")), "{v}");
}

#[tokio::test]
async fn a_full_refund_or_chargeback_ends_pro_at_once_and_a_partial_one_doesnt() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = w.pdl.transaction_ids()[0].clone();
    let ev = |adj: &str| json!({ "id": adj, "transaction_id": txn, "action": "refund", "status": "approved" });
    // Goodwill: US$5 back.
    let a1 = w.pdl.add_adjustment(&txn, "refund", "approved", "partial", 500);
    let (s, v) = w.hook("evt_a1", "adjustment.created", ev(&a1), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")));
    assert_eq!(w.gate(&auth).await, 200);
    assert!(w.sub(&sub).refunded_at.is_none());
    // Waiting for approval: nothing yet.
    let a2 = w.pdl.add_adjustment(&txn, "refund", "pending_approval", "full", 1_300);
    w.hook("evt_a2", "adjustment.created", ev(&a2), None).await;
    assert_eq!(w.gate(&auth).await, 200);
    // Approved: Pro ends now, and Paddle is told to stop renewing.
    w.pdl.set_adjustment_status(&a2, "approved");
    let (s, _) = w.hook("evt_a3", "adjustment.updated", ev(&a2), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 402);
    let row = w.sub(&sub);
    assert!(row.refunded_at.is_some());
    assert_eq!(row.status, "cancelled");
    assert!(w.status(&auth, false).await["refunded"] == true);
    assert_eq!(
        w.pdl.subscription(&sub).unwrap()["status"],
        "canceled",
        "cancelled at Paddle too, so it can't charge again"
    );
    // The adjustments are kept for the Control Center.
    let n: i64 =
        w.st.db.c().query_row("SELECT COUNT(*) FROM pro_refunds WHERE payment_id = ?1", [&txn], |r| r.get(0)).unwrap();
    assert_eq!(n, 2);
    // A chargeback does the same.
    let (a3, sub3) = w.paddle_pro("monthly").await;
    let txn3 = w
        .pdl
        .transaction_ids()
        .into_iter()
        .find(|t| w.pdl.transaction(t).unwrap()["subscription_id"] == sub3.as_str())
        .unwrap();
    let cb = w.pdl.add_adjustment(&txn3, "chargeback", "approved", "full", 1_300);
    let (s, _) = w.hook("evt_cb", "adjustment.created", json!({ "id": cb, "transaction_id": txn3 }), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&a3).await, 402);
}

// A payment refunded in many small parts is fully refunded once they add up, however many pages
// Paddle splits the adjustments over; seeing only the newest page would call it partial and leave
// the subscription renewing.
#[tokio::test]
async fn a_refund_in_more_parts_than_one_page_holds_still_ends_pro() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = w.pdl.transaction_ids()[0].clone();
    // 50 refunds of 26 cents make the US$13.00 paid; 20 rejected ones are noise.
    let mut last = String::new();
    for _ in 0..50 {
        last = w.pdl.add_adjustment(&txn, "refund", "approved", "partial", 26);
    }
    for _ in 0..20 {
        w.pdl.add_adjustment(&txn, "refund", "rejected", "partial", 1);
    }
    let ev = json!({ "id": last, "transaction_id": txn, "action": "refund", "status": "approved" });
    let (s, _) = w.hook("evt_many", "adjustment.created", ev, None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 402, "fully refunded across several pages");
    assert!(w.sub(&sub).refunded_at.is_some());
    assert!(w.pdl.count("GET", "/adjustments") >= 2, "the second page was read");
}

// The fake answers as Paddle does, or the tests that lean on it prove nothing: lists come newest
// first unless asked otherwise, 30 transactions a page at most (a larger `per_page` is clamped),
// with a cursor; a cancel follows Paddle's rules; each failure has the code Paddle gives it.
#[tokio::test]
async fn the_fake_paddle_orders_pages_and_refuses_like_paddle() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("monthly").await;
    let first = w.pdl.transaction_ids()[0].clone();
    let mut renewals = Vec::new();
    for _ in 0..35 {
        renewals.push(w.pdl.renew(&sub, 30));
    }
    let get = |q: String| {
        let (http, url) = (w.http.clone(), format!("{}/transactions?{q}", w.pdl.base));
        async move { http.get(url).bearer_auth(fp::API_KEY).send().await.unwrap().json::<Value>().await.unwrap() }
    };
    // The default is newest first: the original checkout is NOT first, and a page holds 30.
    let v = get(format!("subscription_id={sub}")).await;
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 30);
    assert_eq!(ids[0], renewals[34], "newest first by default");
    assert_eq!(v["meta"]["pagination"]["has_more"], true);
    // A larger per_page is clamped, not obeyed.
    let v = get(format!("subscription_id={sub}&per_page=200")).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 30);
    // Oldest first, and the original checkout leads; the cursor reaches the rest.
    let v = get(format!("subscription_id={sub}&order_by=id[ASC]")).await;
    assert_eq!(v["data"][0]["id"], first.as_str());
    let next = v["meta"]["pagination"]["next"].as_str().unwrap().to_string();
    let after = next.split("after=").nth(1).unwrap().to_string();
    let v = get(format!("subscription_id={sub}&order_by=id[ASC]&after={after}")).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 6, "36 transactions: 30 then 6");
    assert_eq!(v["meta"]["pagination"]["has_more"], false);

    // Cancelling: a draft or ready transaction yes; a payment in flight, a done one, and an
    // automatically collected past_due one no.
    let auth = w.install().await;
    let (_, c) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = c["transaction_id"].as_str().unwrap().to_string();
    let patch = |status: &'static str| {
        let (http, url, txn) = (w.http.clone(), format!("{}/transactions", w.pdl.base), txn.clone());
        async move {
            let r = http
                .patch(format!("{url}/{txn}"))
                .bearer_auth(fp::API_KEY)
                .json(&json!({ "status": status }))
                .send()
                .await
                .unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    for status in ["paid", "completed", "past_due"] {
        w.pdl.set_transaction_status(&txn, status);
        let (s, v) = patch("canceled").await;
        assert_eq!((s, v["error"]["code"].as_str()), (409, Some("transaction_immutable")), "{status}: {v}");
    }
    w.pdl.set_transaction_status(&txn, "ready");
    let (s, _) = patch("canceled").await;
    assert_eq!(s, 200, "a ready transaction can be canceled");

    // Failures carry the code Paddle documents for them, not one shared body.
    let (c2, c3) = (w.install().await, w.install().await);
    let _ = (c2, c3);
    for (code, name) in
        [(403, "forbidden"), (429, "too_many_requests"), (401, "authentication_failed"), (408, "request_timeout")]
    {
        w.pdl.fail_transaction_cancels(Some(code));
        let (s, v) = patch("canceled").await;
        assert_eq!((s, v["error"]["code"].as_str()), (code, Some(name)), "{v}");
    }
}

// A subscription with more transactions than one page holds still shows its original checkout, so
// a restore is decided by the right transaction (not by a renewal that came first in a default order).
#[tokio::test]
async fn restore_finds_the_original_checkout_among_many_renewals() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("monthly").await;
    for _ in 0..35 {
        w.pdl.renew(&sub, 30);
    }
    // The relay has no row for it (lost), so restore has to work out whose it is from Paddle.
    {
        let c = w.st.db.c();
        c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        for t in ["pro_payments", "pro_subs"] {
            let col = if t == "pro_subs" { "id" } else { "sub_id" };
            c.execute(&format!("DELETE FROM {t} WHERE {col} = ?1"), [&sub]).unwrap();
        }
        c.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    }
    let fresh = w.install().await;
    let (s, v) = w.post("/v1/pro/restore", Some(&fresh), Some(json!({ "subscription_id": sub, "email": EMAIL }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["pro"], true);
}

#[tokio::test]
async fn a_refund_of_somebody_elses_transaction_is_none_of_our_business() {
    let w = world().await;
    let (_auth, _sub) = w.paddle_pro("monthly").await;
    let before = w.pdl.requests().len();
    let (s, v) = w
        .hook("evt_other", "adjustment.created", json!({ "id": "adj_01z", "transaction_id": "txn_01notours" }), None)
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ignored")));
    assert_eq!(w.pdl.requests().len(), before, "no call to Paddle for it");
}

#[tokio::test]
async fn the_plan_can_change_in_paddle_and_the_relay_follows() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("monthly").await;
    w.pdl.switch_price(&sub, w.st.paddle_cfg.price_yearly.as_deref().unwrap());
    let (s, _) = w.hook("evt_sw", "subscription.updated", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.sub(&sub).plan, "yearly");
}

// ── Webhook safety ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn the_webhook_refuses_what_isnt_signed_properly() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    let data = w.pdl.subscription(&sub).unwrap();
    let body = json!({ "event_id": "evt_x", "event_type": "subscription.created", "data": data }).to_string();
    let send = |header: String, body: String| {
        let (http, url) = (w.http.clone(), format!("{}/billing/paddle/webhook", w.base));
        async move {
            let res = http.post(url).header("paddle-signature", header).body(body).send().await.unwrap();
            (res.status().as_u16(), res.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    for (what, header) in [
        ("wrong secret", sign_header("another-secret-entirely-0123", now_s(), body.as_bytes())),
        ("expired", sign_header(SECRET, now_s() - 600, body.as_bytes())),
        ("future", sign_header(SECRET, now_s() + 600, body.as_bytes())),
        ("malformed", "ts=1;h1".into()),
        ("empty", String::new()),
    ] {
        let (s, v) = send(header, body.clone()).await;
        assert_eq!((s, v["error"]["code"].as_str()), (401, Some("bad_signature")), "{what}");
    }
    // A body changed after signing.
    let (s, _) = send(sign_header(SECRET, now_s(), body.as_bytes()), body.replace("evt_x", "evt_y")).await;
    assert_eq!(s, 401);
    assert_eq!(w.gate(&auth).await, 402, "none of it did anything");
    assert_eq!(w.pdl.requests().iter().filter(|(_, p)| p.starts_with("/subscriptions")).count(), 0);
    // The right signature works, and is handled once.
    let (s, v) = send(sign_header(SECRET, now_s(), body.as_bytes()), body.clone()).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    let (s, v) = send(sign_header(SECRET, now_s(), body.as_bytes()), body).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("duplicate")), "{v}");
    // No missing secret on the relay: 503, not a pass.
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let off = spawn(rzp.clone(), pdl.clone(), rzp_cfg(&rzp, true), PaddleConfig::default()).await;
    let (s, v) = off.hook("evt_1", "subscription.created", json!({}), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("paddle_unavailable")));
}

#[tokio::test]
async fn a_replayed_event_changes_nothing() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("monthly").await;
    let before = w.sub(&sub);
    w.pdl.cancel_now(&sub);
    // The first delivery of evt_sub_<sub> was handled in `paddle_pro`; Paddle sends it again.
    let (s, v) =
        w.hook(&format!("evt_sub_{sub}"), "subscription.updated", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("duplicate")));
    assert_eq!(w.sub(&sub), before);
    let (s, v) = w
        .hook(&format!("evt_txn_{sub}"), "transaction.completed", json!({ "id": w.pdl.transaction_ids()[0] }), None)
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("duplicate")));
    let n: i64 = w.st.db.c().query_row("SELECT COUNT(*) FROM pro_payments", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1, "one payment");
}

#[tokio::test]
async fn an_old_event_cant_undo_what_paddle_says_now() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    // An old snapshot saying `canceled` arrives late, but Paddle's truth is an active subscription.
    let mut stale = w.pdl.subscription(&sub).unwrap();
    stale["status"] = json!("canceled");
    let (s, _) = w.hook("evt_late", "subscription.canceled", stale, None).await;
    assert_eq!(s, 200);
    assert_eq!(w.sub(&sub).status, "active");
    assert_eq!(w.gate(&auth).await, 200);
}

#[tokio::test]
async fn another_product_on_the_same_paddle_account_is_ignored_without_calling_paddle() {
    let w = world().await;
    let before = w.pdl.requests().len();
    let other = json!({ "id": "sub_01other", "status": "active", "custom_data": { "product": "something-else" },
                        "items": [{ "price": { "id": "pri_01o", "product_id": "pro_01other" } }] });
    let (s, v) = w.hook("evt_o1", "subscription.created", other, None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ignored")));
    let (s, v) = w
        .hook("evt_o2", "transaction.completed", json!({ "id": "txn_01other", "subscription_id": "sub_01other" }), None)
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ignored")));
    let (s, v) = w.hook("evt_o3", "customer.created", json!({}), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ignored")));
    assert_eq!(w.pdl.requests().len(), before);
}

#[tokio::test]
async fn when_paddle_cant_be_reached_the_event_is_left_for_its_retry() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.fail_all(Some(500));
    let (s, v) = w.hook("evt_retry", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert!(!w.st.db.billing_event_seen("pdl:evt_retry").unwrap(), "not recorded, so the retry gets another go");
    assert_eq!(w.gate(&auth).await, 402);
    w.pdl.fail_all(None);
    let (s, v) = w.hook("evt_retry", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 200);
}

#[tokio::test]
async fn a_subscription_the_relay_has_no_checkout_for_is_not_invented() {
    let w = world().await;
    // Ours by its custom data, but nobody started this checkout here.
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    let mut forged = w.pdl.subscription(&sub).unwrap();
    forged["custom_data"] = json!({ "product": "ferrocast-pro", "install": "nobody-0000", "plan": "monthly" });
    let (s, v) = w.hook("evt_forged", "subscription.created", forged, None).await;
    assert_eq!(s, 200);
    // The re-read from Paddle's API is the truth: the real custom data names the real install.
    assert!(v["status"] == "ok" || v["status"] == "ignored");
    assert_eq!(w.st.db.pro_sub_for_install("nobody-0000").unwrap(), None);
    assert_eq!(w.gate(&auth).await, 200);
}

// ── One person, one subscription, whichever gateway ──────────────────────────────────

#[tokio::test]
async fn an_active_razorpay_subscription_blocks_paddle_and_the_other_way_round() {
    let w = world().await;
    let (auth, _) = w.razorpay_pro().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.pdl.count("POST", "/transactions"), 0);
    let (auth2, _) = w.paddle_pro("monthly").await;
    let (s, v) = w.checkout(&auth2, "monthly", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.rzp.count("POST", "/v1/subscriptions"), 1, "only the first Razorpay checkout");
}

#[tokio::test]
async fn starting_on_paddle_cancels_an_unpaid_razorpay_checkout() {
    let w = world().await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 201);
    let rzp_sub = v["subscription_id"].as_str().unwrap().to_string();
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.rzp.subscription(&rzp_sub).unwrap()["status"], "cancelled", "the old link can't be paid any more");
    // And if the Razorpay checkout was paid a moment ago, that wins: 409, not a second payment.
    let b = w.install().await;
    let (_, v) = w.checkout(&b, "monthly", None).await;
    let paid = v["subscription_id"].as_str().unwrap().to_string();
    w.rzp.activate(&paid, 30);
    let (s, v) = w.checkout(&b, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.gate(&b).await, 200, "and it's Pro");
}

#[tokio::test]
async fn starting_on_razorpay_abandons_an_unpaid_paddle_checkout() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.st.db.paddle_checkout(&txn).unwrap().unwrap().status, "abandoned");
    assert_eq!(w.pdl.count("PATCH", &format!("/transactions/{txn}")), 1, "Paddle was told to cancel it");
    assert_eq!(w.pdl.transaction(&txn).unwrap()["status"], "canceled");
    // A second Paddle checkout replaces the first the same way.
    let (_, v1) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let (_, v2) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let first = v1["transaction_id"].as_str().unwrap();
    assert_eq!(w.st.db.paddle_checkout(first).unwrap().unwrap().status, "abandoned");
    assert_ne!(first, v2["transaction_id"].as_str().unwrap());
}

#[tokio::test]
async fn a_paddle_payment_made_a_moment_ago_wins_over_a_new_razorpay_checkout() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.pay(&txn, 30); // paid, but the webhooks haven't arrived
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.rzp.count("POST", "/v1/subscriptions"), 0, "no second payment link was made");
    assert_eq!(w.gate(&auth).await, 200, "the paid checkout became Pro");
}

#[tokio::test]
async fn when_paddle_cant_say_whether_the_old_checkout_was_paid_no_new_one_starts() {
    let w = world().await;
    let auth = w.install().await;
    let (_, _) = w.checkout(&auth, "monthly", Some("paddle")).await;
    w.pdl.fail_all(Some(503));
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(w.rzp.count("POST", "/v1/subscriptions"), 0);
    w.pdl.fail_all(None);
    assert_eq!(w.checkout(&auth, "monthly", None).await.0, 201);
}

#[tokio::test]
async fn status_refresh_finds_a_paddle_payment_whose_webhooks_were_lost() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    assert_eq!(w.status(&auth, false).await["pro"], false, "the plain status is the relay's own copy");
    let v = w.status(&auth, true).await;
    assert_eq!((v["pro"].clone(), v["subscription_id"].clone()), (json!(true), json!(sub)), "{v}");
    assert_eq!(w.gate(&auth).await, 200);
    // Unpaid: still waiting, nothing changes.
    let b = w.install().await;
    w.checkout(&b, "monthly", Some("paddle")).await;
    assert_eq!(w.status(&b, true).await["pro"], false);
}

#[tokio::test]
async fn the_desktop_and_the_website_cant_both_start_paying_at_once() {
    // The race the canonical lock closes: an install signed in to an account, and the same
    // account's web checkout, used to take different locks and each saw "no subscription yet".
    let w = world().await;
    let auth = w.install().await;
    let install = install_id(&auth).to_string();
    let now = now_ms();
    let (acct, _) = w.st.db.account_sign_in("buyer@example.com", None, now).unwrap();
    w.st.db
        .account_add_session("s1", &acct.id, "th", "app", "PC", Some(&install), now, 86_400_000, 86_400_000)
        .unwrap();
    assert_eq!(w.st.db.account_for_install(&install, now).unwrap().as_deref(), Some(acct.id.as_str()));
    let peer: std::net::SocketAddr = "127.0.0.1:5555".parse().unwrap();
    let json_headers = || {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        h
    };
    for round in 0..6 {
        let desktop = {
            let (st, install) = (w.st.clone(), install.clone());
            tokio::spawn(async move {
                let body = json!({ "plan": "monthly", "email": EMAIL }).to_string();
                checkout_as(&st, Owner::Install(install), peer, &json_headers(), body.as_bytes())
                    .await
                    .map(|r| r.status().as_u16())
            })
        };
        let web = {
            let st = w.st.clone();
            let owner = Owner::Account { id: acct.id.clone(), email: "buyer@example.com".into() };
            tokio::spawn(async move {
                let body = json!({ "plan": "monthly" }).to_string();
                checkout_as(&st, owner, peer, &json_headers(), body.as_bytes()).await.map(|r| r.status().as_u16())
            })
        };
        let (a, b) = (desktop.await.unwrap(), web.await.unwrap());
        assert!(a.is_ok() && b.is_ok(), "round {round}: {a:?} {b:?}");
        // Whatever the order, exactly one unpaid Razorpay link is payable afterwards.
        let payable = w.rzp.state.lock().unwrap().subscriptions.values().filter(|s| s["status"] == "created").count();
        assert_eq!(payable, 1, "round {round}: two payable checkouts exist for one person");
        // Clear for the next round.
        let ids: Vec<String> = w.rzp.state.lock().unwrap().subscriptions.keys().cloned().collect();
        for id in ids {
            w.rzp.set_status(&id, "cancelled", None);
            w.st.db
                .sync_pro_sub(
                    None,
                    &id,
                    &store::Synced { status: "cancelled".into(), current_end: None, cancel_at_end: None },
                )
                .ok();
        }
    }
}

#[tokio::test]
async fn the_web_account_and_its_desktop_see_one_paddle_subscription() {
    let w = world().await;
    let now = now_ms();
    let (acct, _) = w.st.db.account_sign_in("web@example.com", None, now).unwrap();
    let peer: std::net::SocketAddr = "127.0.0.1:5555".parse().unwrap();
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let owner = Owner::Account { id: acct.id.clone(), email: "web@example.com".into() };
    let r = checkout_as(
        &w.st,
        owner.clone(),
        peer,
        &h,
        json!({ "plan": "yearly", "gateway": "paddle" }).to_string().as_bytes(),
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 201);
    let ck = w.st.db.open_paddle_checkouts(&[("account".into(), acct.id.clone())]).unwrap().remove(0);
    assert_eq!(ck.owner_kind, "account");
    let sub = w.pdl.pay(&ck.txn_id, 30);
    w.paid_hooks(&ck.txn_id, &sub, "web").await;
    assert_eq!(w.st.db.account_sub(&acct.id, now_ms()).unwrap().unwrap().id, sub, "attached to the account");
    // A PC that signs in later shares it.
    let auth = w.install().await;
    let install = install_id(&auth).to_string();
    w.st.db
        .account_add_session("s2", &acct.id, "th2", "app", "PC", Some(&install), now_ms(), 86_400_000, 86_400_000)
        .unwrap();
    assert_eq!(w.gate(&auth).await, 200);
    assert_eq!(w.status(&auth, false).await["gateway"], "paddle");
    // The web side can open the portal and cancel.
    let r = manage_link_account(&w.st, &acct.id).await.unwrap();
    assert_eq!(r.status(), 201);
    let r = cancel_account(&w.st, &acct.id).await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(w.sub(&sub).cancel_at_end);
    assert!(manage_link_account(&w.st, "no-such-account").await.is_err());
    // Buying again on the web is refused, and so is it from the PC.
    let r =
        checkout_as(&w.st, owner, peer, &h, json!({ "plan": "yearly", "gateway": "paddle" }).to_string().as_bytes())
            .await;
    assert_eq!(r.unwrap_err().status(), 409);
    let (s, _) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 409);
}

#[tokio::test]
async fn two_paid_subscriptions_are_both_kept_and_pro_never_lapses() {
    let w = world().await;
    let (auth, rzp_sub) = w.razorpay_pro().await;
    // A second payment slipped through (two tabs open at once): Paddle's checkout row exists
    // from before the Razorpay one was paid.
    let install = install_id(&auth).to_string();
    let txn = "txn_01second";
    w.st.db
        .add_paddle_checkout(&paddle_store::Checkout {
            txn_id: txn.into(),
            owner_kind: "install".into(),
            owner_id: install.clone(),
            plan: "monthly".into(),
            currency: "USD".into(),
            amount: 1_300,
            list_amount: 1_300,
            price_id: w.st.paddle_cfg.price_monthly.clone().unwrap(),
            email_hash: email_hash(EMAIL_KEY, EMAIL),
            code: None,
            sale_id: None,
            status: "ready".into(),
            sub_id: None,
            created_at: now_ms(),
        })
        .unwrap();
    // Let the fake know it, as the buyer's second tab paid it.
    let price = w.pdl.state.lock().unwrap().prices[w.st.paddle_cfg.price_monthly.as_deref().unwrap()].clone();
    w.pdl.state.lock().unwrap().transactions.insert(txn.into(), json!({
        "id": txn, "status": "ready", "customer_id": "ctm_01x", "custom_data": { "product": "ferrocast-pro", "install": install, "plan": "monthly" },
        "currency_code": "USD", "subscription_id": null,
        "items": [{ "price": price, "quantity": 1 }],
        "details": { "totals": { "grand_total": "1300", "tax": "0" } },
    }));
    let sub = w.pdl.pay(txn, 30);
    w.paid_hooks(txn, &sub, "dup").await;
    assert_eq!(w.sub(&sub).status, "active", "the second charge is stored, never dropped");
    assert_eq!(w.sub(&rzp_sub).status, "active");
    assert_eq!(w.gate(&auth).await, 200);
    let v = w.status(&auth, false).await;
    assert_eq!(v["pro"], true);
}

// ── Manage, restore, reconcile ───────────────────────────────────────────────────────

#[tokio::test]
async fn manage_link_opens_paddles_portal_for_paddle_and_razorpays_page_for_razorpay() {
    let w = world().await;
    // The portal shows the whole Paddle customer, so only a buyer whose email is proven (signed
    // in with it) gets it; see `an_unverified_email_never_opens_somebody_elses_paddle_customer_portal`.
    let auth = w.install().await;
    sign_in(&w, &auth, EMAIL);
    let sub = w.paddle_buy(&auth, "monthly").await;
    let (s, v) = w.post("/v1/pro/manage-link", Some(&auth), None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(v["gateway"], "paddle");
    assert!(v["url"].as_str().unwrap().starts_with("https://sandbox-customer-portal.paddle.com/"));
    assert_eq!(v["urls"]["overview"], v["url"]);
    assert!(v["urls"]["cancel"].as_str().unwrap().ends_with(&sub));
    assert!(v["urls"]["update_payment_method"].as_str().unwrap().contains("/update/"));
    assert_eq!(v["expires_at"], Value::Null);
    assert_eq!(w.pdl.count("POST", "/customers/ctm_"), 1);
    // Razorpay's own page, unchanged but for the gateway name.
    let (rauth, _) = w.razorpay_pro().await;
    let (s, v) = w.post("/v1/pro/manage-link", Some(&rauth), None).await;
    assert_eq!(s, 201);
    assert_eq!(v["gateway"], "razorpay");
    assert!(v["url"].as_str().unwrap().contains("/pro/manage/"));
    assert!(v["expires_at"].is_i64());
    // Nothing to manage.
    let none = w.install().await;
    assert_eq!(w.post("/v1/pro/manage-link", Some(&none), None).await.0, 404);
    // Paddle down: 502.
    w.pdl.fail_all(Some(500));
    assert_eq!(w.post("/v1/pro/manage-link", Some(&auth), None).await.0, 502);
}

#[tokio::test]
async fn restore_moves_a_paddle_or_a_razorpay_subscription_to_a_new_install() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("yearly").await;
    let new = w.install().await;
    let restore = |auth: String, id: String, email: &'static str| {
        let w = &w;
        async move { w.post("/v1/pro/restore", Some(&auth), Some(json!({ "subscription_id": id, "email": email }))).await }
    };
    // Wrong email, unknown id, malformed id: the same 404 / 422 as for Razorpay.
    let (s, v) = restore(new.clone(), sub.clone(), "other@example.com").await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
    let (s, _) = restore(new.clone(), "sub_01doesnotexist".into(), EMAIL).await;
    assert_eq!(s, 404);
    assert_eq!(restore(new.clone(), "not-an-id".into(), EMAIL).await.0, 422);
    // Right pair, case-blind email.
    let (s, v) = restore(new.clone(), sub.clone(), "BUYER@example.com").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["pro"].clone(), v["gateway"].clone()), (json!(true), json!("paddle")));
    assert_eq!(w.gate(&new).await, 200);
    // The relay's database lost the row: Paddle's own record carries the same email hash.
    let (_a2, sub2) = w.paddle_pro("monthly").await;
    w.st.db.c().execute("PRAGMA foreign_keys = OFF", []).unwrap();
    for t in ["pro_installs", "pro_install_subs", "pro_payments", "pro_sub_prices"] {
        w.st.db.c().execute(&format!("DELETE FROM {t} WHERE sub_id = ?1"), [&sub2]).unwrap();
    }
    w.st.db.c().execute("DELETE FROM pro_subs WHERE id = ?1", [&sub2]).unwrap();
    let fresh = w.install().await;
    let (s, _) = restore(fresh.clone(), sub2.clone(), "wrong@example.com").await;
    assert_eq!(s, 404);
    let (s, v) = restore(fresh.clone(), sub2.clone(), EMAIL).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["gateway"], "paddle");
    assert!(w.sub(&sub2).customer_id.is_some());
    assert_eq!(w.gate(&fresh).await, 200);
    // And a Razorpay one is still found first.
    let (_ra, rsub) = w.razorpay_pro().await;
    let other = w.install().await;
    let (s, v) = restore(other.clone(), rsub, EMAIL).await;
    assert_eq!((s, v["gateway"].clone()), (200, json!("razorpay")), "{v}");
}

#[tokio::test]
async fn the_daily_recheck_catches_what_lost_webhooks_missed() {
    let w = world().await;
    // 1. A paid checkout with no webhook at all.
    let a = w.install().await;
    let (_, v) = w.checkout(&a, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let a_sub = w.pdl.pay(&txn, 30);
    // 2. An active subscription cancelled at Paddle without a webhook.
    let (b, b_sub) = w.paddle_pro("monthly").await;
    w.pdl.cancel_now(&b_sub);
    // 3. A refund without a webhook.
    let (c, c_sub) = w.paddle_pro("monthly").await;
    let c_txn = w
        .pdl
        .transaction_ids()
        .into_iter()
        .find(|t| w.pdl.transaction(t).unwrap()["subscription_id"] == c_sub.as_str())
        .unwrap();
    w.pdl.add_adjustment(&c_txn, "refund", "approved", "full", 1_300);
    // 4. A Razorpay one, to see both gateways run.
    let (_d, d_sub) = w.razorpay_pro().await;
    w.rzp.set_status(&d_sub, "halted", None);
    let n = reconcile(&w.st).await;
    assert!(n >= 3, "{n}");
    assert_eq!(w.gate(&a).await, 200, "{a_sub}: the payment was found");
    assert_eq!(w.gate(&b).await, 402);
    assert_eq!(w.gate(&c).await, 402);
    assert!(w.sub(&c_sub).refunded_at.is_some());
    assert_eq!(w.sub(&d_sub).status, "halted");
    // A second run changes nothing and doesn't pay anything twice.
    reconcile(&w.st).await;
    let payments: i64 = w.st.db.c().query_row("SELECT COUNT(*) FROM pro_payments", [], |r| r.get(0)).unwrap();
    assert_eq!(payments, 3);
}

#[tokio::test]
async fn a_lapsed_razorpay_subscription_hands_its_data_to_a_new_paddle_one() {
    let w = world().await;
    let (auth, rzp_sub) = w.razorpay_pro().await;
    // It lapses (a refund, a cancel and the period over).
    w.st.db
        .c()
        .execute(
            "UPDATE pro_subs SET status = 'cancelled', current_end = ?2 WHERE id = ?1",
            params![rzp_sub, now_ms() - 5 * DAY],
        )
        .unwrap();
    assert_eq!(w.gate(&auth).await, 402);
    let sub = w.paddle_buy(&auth, "monthly").await;
    let new = w.sub(&sub);
    let sources = w.st.db.carry_sources(&new, now_ms()).unwrap();
    assert_eq!(
        sources.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        [rzp_sub.as_str()],
        "same install, same email: carry-over works across gateways"
    );
    assert_eq!(w.gate(&auth).await, 200);
}

#[tokio::test]
async fn test_grants_stay_out_of_paddle_and_razorpay_alike() {
    let w = world().await;
    let auth = w.install().await;
    let install = install_id(&auth).to_string();
    let g = w.st.db.comp_grant_by(&install, comp::Length::Days(5), &comp::GrantBy::cli()).unwrap();
    assert_eq!(w.sub(&g.sub_id).gateway, "comp");
    let before = w.pdl.requests().len() + w.rzp.requests().len();
    let v = w.status(&auth, true).await;
    assert_eq!(v["pro"], true);
    assert_eq!(v["gateway"], "comp");
    let (s, v) = w.post("/v1/pro/manage-link", Some(&auth), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("test_grant")));
    assert_eq!(w.post("/v1/pro/cancel", Some(&auth), None).await.0, 409);
    reconcile(&w.st).await;
    assert_eq!(w.pdl.requests().len() + w.rzp.requests().len(), before, "no gateway is asked about a test grant");
    // And a grant blocks buying on either gateway until it ends.
    assert_eq!(w.checkout(&auth, "monthly", Some("paddle")).await.0, 409);
}

#[tokio::test]
async fn old_checkouts_are_pruned_but_a_paid_one_never_is() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let old = v["transaction_id"].as_str().unwrap().to_string();
    let (b, bsub) = w.paddle_pro("monthly").await;
    let week = 8 * DAY;
    w.st.db.c().execute("UPDATE paddle_checkouts SET created_at = created_at - ?1", [week]).unwrap();
    w.st.db.prune_billing().unwrap();
    assert!(w.st.db.paddle_checkout(&old).unwrap().is_none(), "an unpaid week-old checkout goes");
    let paid = w
        .pdl
        .transaction_ids()
        .into_iter()
        .find(|t| w.pdl.transaction(t).unwrap()["subscription_id"] == bsub.as_str())
        .unwrap();
    assert_eq!(
        w.st.db.paddle_checkout(&paid).unwrap().unwrap().sub_id.as_deref(),
        Some(bsub.as_str()),
        "a paid one stays"
    );
    assert_eq!(w.gate(&b).await, 200);
}

// ── Migration 19 ─────────────────────────────────────────────────────────────────────

#[test]
fn a_comp_grant_made_after_the_migration_is_marked_comp() {
    let (_d, db) = db();
    db.add_install("i1", "h").unwrap();
    let g = db.comp_grant_by("i1", comp::Length::Days(3), &comp::GrantBy::cli()).unwrap();
    let row = db.pro_sub(&g.sub_id).unwrap().unwrap();
    assert_eq!((row.gateway.as_str(), row.currency.as_str(), row.is_paddle()), ("comp", "INR", false));
}

// ── Security review of the Paddle core (notes/reviews/NEON-PADDLE1.md) ───────────────

/// An install signed in to an account whose verified email is `email`; the account's id.
fn sign_in(w: &W, auth: &str, email: &str) -> String {
    let now = now_ms();
    let (acct, _) = w.st.db.account_sign_in(email, None, now).unwrap();
    w.st.db
        .account_add_session(
            &format!("s_{}", install_id(auth)),
            &acct.id,
            &format!("th_{}", install_id(auth)),
            "app",
            "PC",
            Some(install_id(auth)),
            now,
            86_400_000,
            86_400_000,
        )
        .unwrap();
    acct.id
}

fn paddle_txn_of(w: &W, sub: &str) -> String {
    w.pdl.transaction_ids().into_iter().find(|t| w.pdl.transaction(t).unwrap()["subscription_id"] == sub).unwrap()
}

// #6: the signature check is reachable by anybody on the internet.
#[test]
fn a_hostile_signature_header_cant_panic_or_burn_cpu() {
    let body = b"{}";
    let now = 1_800_000_000;
    for ts in [i64::MIN, i64::MIN + 1, i64::MAX, -1] {
        let h = format!("ts={ts};h1={}", "0".repeat(64));
        assert!(!webhook_signature_ok(SECRET, body, &h, now), "ts {ts}");
    }
    let good = sign_header(SECRET, now, body);
    for n in [i64::MIN, i64::MAX] {
        assert!(!webhook_signature_ok(SECRET, body, &good, n), "now {n}");
    }
    let h1 = good.split("h1=").nth(1).unwrap().to_string();
    let many = |n: usize| {
        let mut s = format!("ts={now}");
        for i in 0..n {
            s += &format!(";h1={i:064x}");
        }
        format!("{s};h1={h1}")
    };
    assert!(webhook_signature_ok(SECRET, body, &many(3), now), "a secret rotation sends a few");
    assert!(!webhook_signature_ok(SECRET, body, &many(200), now), "hundreds are an attack, not a rotation");
    // A big body with a pile of signatures is turned away fast (the body is hashed at most once).
    let big = vec![b'a'; 2 << 20];
    let t0 = std::time::Instant::now();
    assert!(!webhook_signature_ok(SECRET, &big, &many(500), now));
    assert!(!webhook_signature_ok(SECRET, &big, &many(5), now));
    assert!(t0.elapsed() < std::time::Duration::from_secs(2), "{:?}", t0.elapsed());
}

// #2: the client token is public, so anybody can open Paddle's checkout themselves.
#[tokio::test]
async fn nobody_can_make_a_pro_subscription_with_paddle_js_and_the_public_token() {
    let w = world().await;
    let auth = w.install().await;
    let me = install_id(&auth).to_string();
    // The buyer has a real, unpaid checkout of ours, which must not help a forged subscription
    // on any other price.
    let (s, _) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201);
    let custom = json!({ "product": "ferrocast-pro", "plan": "monthly", "install": me });
    // A cheap price on another product that claims to be Pro in custom_data, and a cheap price on
    // Pro's own product that the relay never made for a checkout (an old sale's price).
    let other = w.pdl.add_price_raw("pro_01otherproduct00000000000", "month", 1, "USD", 100);
    let old = w.pdl.add_price("month", "USD", 100);
    for (tag, price) in [("other", other), ("old", old)] {
        let sub = w.pdl.forge_subscription(&price, custom.clone(), 30);
        let (s, v) =
            w.hook(&format!("evt_forge_{tag}"), "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
        assert_eq!((s, v["status"].as_str()), (200, Some("ignored")), "{tag}: {v}");
        assert!(w.st.db.pro_sub(&sub).unwrap().is_none(), "{tag}: no subscription is made");
        // Neither does asking the relay to re-read it.
        assert!(super::paddle_flow::refresh(&w.st, &sub).await.unwrap().is_none(), "{tag}");
    }
    assert_eq!(w.gate(&auth).await, 402);
    assert_eq!(w.status(&auth, false).await["pro"], false);
    // A real checkout still works beside them.
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.paid_hooks(&txn, &sub, "real").await;
    assert_eq!(w.gate(&auth).await, 200);
}

#[tokio::test]
async fn restore_only_takes_subscriptions_on_prices_the_relay_made_for_its_own_product() {
    let w = world().await;
    let new = w.install().await;
    let hash = email_hash(EMAIL_KEY, EMAIL);
    let custom = json!({ "product": "ferrocast-pro", "plan": "monthly", "email_hash": hash });
    let other = w.pdl.add_price_raw("pro_01otherproduct00000000000", "month", 1, "USD", 100);
    let old = w.pdl.add_price("month", "USD", 100);
    for price in [other, old] {
        let sub = w.pdl.forge_subscription(&price, custom.clone(), 30);
        let (s, v) =
            w.post("/v1/pro/restore", Some(&new), Some(json!({ "subscription_id": sub, "email": EMAIL }))).await;
        assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
        assert!(w.st.db.pro_sub(&sub).unwrap().is_none());
    }
    assert_eq!(w.gate(&new).await, 402);
}

// #3: a refund must end Pro even when the payment was never recorded.
#[tokio::test]
async fn a_refund_ends_pro_even_when_the_payment_event_never_arrived() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    // Only subscription.created arrives; transaction.completed is lost.
    let (s, _) = w.hook("evt_only_sub", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 200);
    let adj = w.pdl.add_adjustment(&txn, "refund", "approved", "full", 1_300);
    let (s, v) = w.hook("evt_refund", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 402, "the refund ended Pro");
    assert!(w.sub(&sub).refunded_at.is_some());
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "canceled", "and it can't charge again");
}

#[tokio::test]
async fn a_refund_of_a_payment_the_relay_has_no_row_for_is_still_followed_up() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = paddle_txn_of(&w, &sub);
    // Whatever lost it (a restore, a rebuilt table): the payment row isn't there.
    w.st.db.c().execute("DELETE FROM pro_payments WHERE payment_id = ?1", [&txn]).unwrap();
    assert_eq!(w.st.db.pro_payment(&txn).unwrap(), None);
    let adj = w.pdl.add_adjustment(&txn, "chargeback", "approved", "full", 1_300);
    let (s, v) = w.hook("evt_cb2", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 402);
    // Another product's transaction on the same Paddle account is still none of our business.
    let before = w.pdl.requests().len();
    let (_, v) =
        w.hook("evt_cb3", "adjustment.created", json!({ "id": "adj_01z", "transaction_id": "txn_01nope" }), None).await;
    assert_eq!(v["status"], "ignored");
    assert!(w.pdl.requests().len() <= before + 1, "at most one look at the transaction");
}

// #4: the desktop and the website must see each other's unpaid checkout, in either order.
#[tokio::test]
async fn a_desktop_checkout_is_settled_or_replaced_when_the_website_starts_one() {
    let w = world().await;
    let auth = w.install().await;
    let acct = sign_in(&w, &auth, "buyer@example.com");
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let first = v["transaction_id"].as_str().unwrap().to_string();
    // The website, same person, starts another.
    let peer: std::net::SocketAddr = "127.0.0.1:5556".parse().unwrap();
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    let owner = Owner::Account { id: acct.clone(), email: "buyer@example.com".into() };
    let r =
        checkout_as(&w.st, owner, peer, &h, json!({ "plan": "monthly", "gateway": "paddle" }).to_string().as_bytes())
            .await
            .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(
        w.st.db.paddle_checkout(&first).unwrap().unwrap().status,
        "abandoned",
        "the old link is no longer payable"
    );
    let open: Vec<_> = [("install", install_id(&auth).to_string()), ("account", acct.clone())]
        .iter()
        .flat_map(|(k, o)| w.st.db.open_paddle_checkouts(&[(k.to_string(), o.clone())]).unwrap())
        .collect();
    assert_eq!(open.len(), 1, "exactly one payable checkout for one person");
    // A second PC signed in to the same account sees the same one.
    let second_pc = w.install().await;
    sign_in(&w, &second_pc, "buyer@example.com");
    let (s, v) = w.checkout(&second_pc, "yearly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let open: Vec<_> = [("install", install_id(&auth).to_string()), ("account", acct.clone())]
        .iter()
        .flat_map(|(k, o)| w.st.db.open_paddle_checkouts(&[(k.to_string(), o.clone())]).unwrap())
        .collect();
    assert_eq!(open.len(), 0, "the other PC's earlier checkouts were replaced");
    let n: i64 =
        w.st.db
            .c()
            .query_row("SELECT COUNT(*) FROM paddle_checkouts WHERE status = 'ready'", [], |r| r.get(0))
            .unwrap();
    assert_eq!(n, 1);
}

// #5: no free Pro for a subscription Paddle never billed.
#[tokio::test]
async fn a_subscription_paddle_never_billed_gives_no_pro_even_while_past_due() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.unbill(&sub);
    w.pdl.past_due(&sub, Some(30));
    let (s, _) = w.hook("evt_unbilled", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 402, "three days of grace on nothing paid is free Pro");
    assert_eq!(w.status(&auth, false).await["pro"], false);
}

// #7: the buyer switches plan in Paddle's portal before a delayed payment event is handled.
#[tokio::test]
async fn a_plan_switch_before_the_payment_event_doesnt_drop_the_payment() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.switch_price(&sub, w.st.paddle_cfg.price_yearly.as_deref().unwrap());
    let (s, v) = w
        .hook(
            "evt_late",
            "transaction.completed",
            json!({ "id": txn, "status": "completed", "subscription_id": sub }),
            None,
        )
        .await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.st.db.pro_payment(&txn).unwrap().unwrap().1, 1_300, "the payment is kept");
    assert_eq!(w.gate(&auth).await, 200);
    assert_eq!(w.sub(&sub).plan, "yearly", "and the plan is the one Paddle bills now");
}

// #8: a late event for an old subscription must not take the install back from its newer one.
#[tokio::test]
async fn a_late_event_for_an_old_subscription_doesnt_take_the_install_back() {
    let w = world().await;
    let (auth, old) = w.paddle_pro("monthly").await;
    w.pdl.cancel_now(&old);
    w.hook("evt_old_cancel", "subscription.canceled", w.pdl.subscription(&old).unwrap(), None).await;
    assert_eq!(w.gate(&auth).await, 402);
    let newer = w.paddle_buy(&auth, "yearly").await;
    assert_eq!(w.st.db.pro_sub_for_install(install_id(&auth)).unwrap().unwrap().id, newer);
    // Paddle re-sends / the daily re-check re-reads the old one.
    w.hook("evt_old_again", "subscription.updated", w.pdl.subscription(&old).unwrap(), None).await;
    super::paddle_flow::refresh(&w.st, &old).await.unwrap();
    assert_eq!(w.st.db.pro_sub_for_install(install_id(&auth)).unwrap().unwrap().id, newer, "still the newer one");
    assert_eq!(w.gate(&auth).await, 200);
}

// #9: a price id is only good for the plan, currency and amount it was checked for.
#[tokio::test]
async fn one_price_id_set_for_both_plans_is_refused_for_the_wrong_one() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let mut cfg = pdl_cfg(&pdl);
    cfg.price_yearly = cfg.price_monthly.clone(); // a typo in PADDLE_PRICE_YEARLY
    let w = spawn(rzp.clone(), pdl, rzp_cfg(&rzp, true), cfg).await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let a2 = w.install().await;
    let (s, v) = w.checkout(&a2, "yearly", Some("paddle")).await;
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (503, Some("billing_misconfigured")),
        "billed monthly for a yearly plan: {v}"
    );
}

// #10: an archived Paddle customer must not block checkout for good.
#[tokio::test]
async fn a_returning_buyer_whose_paddle_customer_is_archived_can_still_pay() {
    let w = world().await;
    w.pdl.add_customer(EMAIL);
    let id = w.pdl.archive_customer(EMAIL);
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.pdl.customer(&id).unwrap()["status"], "active", "unarchived so a transaction can use it");
}

// #11: Paddle's transactions never go to Razorpay's refund check.
#[tokio::test]
async fn the_daily_refund_check_keeps_each_gateways_payments_to_itself() {
    let w = world().await;
    let (_auth, _sub) = w.paddle_pro("monthly").await;
    let before = w.rzp.requests().len();
    reconcile(&w.st).await;
    let paths: Vec<String> = w.rzp.requests().into_iter().skip(before).map(|r| r.1).collect();
    assert!(paths.iter().all(|p| !p.contains("txn_")), "{paths:?}");
}

/// The relay's database forgets a subscription (it was rebuilt).
fn forget(w: &W, sub: &str) {
    w.st.db.c().execute("PRAGMA foreign_keys = OFF", []).unwrap();
    for t in ["pro_installs", "pro_install_subs", "pro_payments", "pro_sub_prices", "account_subs"] {
        w.st.db.c().execute(&format!("DELETE FROM {t} WHERE sub_id = ?1"), [sub]).unwrap();
    }
    w.st.db.c().execute("DELETE FROM pro_subs WHERE id = ?1", [sub]).unwrap();
}

// #12: Razorpay being down must not stop a Paddle restore.
#[tokio::test]
async fn a_razorpay_outage_doesnt_stop_a_paddle_restore() {
    let w = world().await;
    let (_a, sub) = w.paddle_pro("monthly").await;
    forget(&w, &sub);
    let new = w.install().await;
    w.rzp.fail_all(Some(500));
    let (s, v) = w.post("/v1/pro/restore", Some(&new), Some(json!({ "subscription_id": sub, "email": EMAIL }))).await;
    assert_eq!((s, v["pro"].clone()), (200, json!(true)), "{v}");
    // With both down, the answer is 502 (try again), never a made-up "not found".
    forget(&w, &sub);
    let other = w.install().await;
    w.pdl.fail_all(Some(500));
    let (s, v) = w.post("/v1/pro/restore", Some(&other), Some(json!({ "subscription_id": sub, "email": EMAIL }))).await;
    assert_eq!(s, 502, "{v}");
}

// #13: a failing payment must not trap the buyer: cancel it at once; and never echo Paddle's text.
#[tokio::test]
async fn a_past_due_subscription_can_be_cancelled_and_paddles_words_stay_out_of_the_answer() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    w.pdl.past_due(&sub, None);
    w.hook("evt_pd", "subscription.past_due", w.pdl.subscription(&sub).unwrap(), None).await;
    let (s, v) = w.post("/v1/pro/cancel", Some(&auth), None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "canceled");
    // Paddle refusing for another reason: a 409 that says nothing from Paddle's own text.
    let (a2, sub2) = w.paddle_pro("monthly").await;
    w.pdl.cancel_now(&sub2);
    let (s, v) = w.post("/v1/pro/cancel", Some(&a2), None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("not_cancellable")), "{v}");
    let text = v.to_string();
    assert!(!text.contains("Paddle said") && !text.contains("already canceled"), "{text}");
}

// #1: an unverified email must never open somebody else's Paddle customer portal.
#[tokio::test]
async fn an_unverified_email_never_opens_somebody_elses_paddle_customer_portal() {
    let w = world().await;
    // The victim is already a Paddle customer with an address, invoices and a subscription.
    let victim = w.pdl.add_customer("victim@example.com");
    // The attacker pays for their own subscription but types the victim's email.
    let attacker = w.install().await;
    let body = json!({ "plan": "monthly", "email": "victim@example.com", "gateway": "paddle" });
    let (s, v) = w.post("/v1/pro/checkout", Some(&attacker), Some(body)).await;
    assert_eq!(s, 201, "{v}");
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.paid_hooks(&txn, &sub, "atk").await;
    assert_eq!(w.sub(&sub).customer_id.as_deref(), Some(victim.as_str()), "Paddle files it under the victim");
    let portals = w.pdl.count("POST", "/customers/");
    let (s, v) = w.post("/v1/pro/manage-link", Some(&attacker), None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.pdl.count("POST", "/customers/"), portals, "no portal session of the victim's customer is made");
    let text = v.to_string();
    assert!(!text.contains(&victim) && !text.contains("cpl_01fake"), "{text}");
    // What the buyer gets is only this subscription's own management links.
    assert!(v["url"].as_str().unwrap().contains("paddle.com"), "{v}");
    assert!(v["urls"]["overview"].is_null());
    // The attacker can't read the victim's subscription ids either: restore needs the victim's
    // email hash, which is the victim's.
}

#[tokio::test]
async fn a_signed_in_buyer_with_the_same_verified_email_gets_the_full_portal() {
    let w = world().await;
    let auth = w.install().await;
    sign_in(&w, &auth, EMAIL);
    let sub = w.paddle_buy(&auth, "monthly").await;
    let portals = w.pdl.count("POST", "/customers/");
    let (s, v) = w.post("/v1/pro/manage-link", Some(&auth), None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.pdl.count("POST", "/customers/"), portals + 1);
    assert_eq!(v["urls"]["overview"], v["url"]);
    assert!(v["urls"]["cancel"].as_str().unwrap().ends_with(&sub));
}

// ── CodeRabbit round: the checkout guard ─────────────────────────────────────────────

fn pending_row(w: &W, auth: &str, txn: &str) {
    pending_row_at(w, auth, txn, "pri_01configured", now_ms());
}

fn pending_row_at(w: &W, auth: &str, txn: &str, price_id: &str, created_at: i64) {
    w.st.db
        .add_paddle_checkout(&paddle_store::Checkout {
            txn_id: txn.into(),
            owner_kind: "install".into(),
            owner_id: install_id(auth).into(),
            plan: "monthly".into(),
            currency: "USD".into(),
            amount: 1_300,
            list_amount: 1_300,
            price_id: price_id.into(),
            email_hash: "h".into(),
            code: None,
            sale_id: None,
            status: "ready".into(),
            sub_id: None,
            created_at,
        })
        .unwrap();
}

// A replacement checkout starts only once Paddle confirms the earlier one can't be paid.
#[tokio::test]
async fn an_earlier_paddle_checkout_stays_payable_until_paddle_confirms_it_is_closed() {
    let w = world().await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let first = v["transaction_id"].as_str().unwrap().to_string();
    let still_open = |txn: &str| w.st.db.paddle_checkout(txn).unwrap().unwrap().status == "ready";
    // Paddle refuses to cancel (a payment is in flight): no second link, the first one stays.
    w.pdl.refuse_transaction_cancels(true);
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(w.pdl.transaction_ids().len(), 1, "no second transaction");
    assert!(still_open(&first));
    // Paddle unreachable for the cancel itself: the same.
    w.pdl.refuse_transaction_cancels(false);
    w.pdl.fail_under("/transactions/", Some(500));
    // (the read fails first here, which is just as unknown)
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    w.pdl.fail_all(None);
    assert_eq!(w.pdl.transaction_ids().len(), 1);
    assert!(still_open(&first));
    // Paddle says it is already canceled (a cancel that was answered but not recorded): that is
    // confirmation, not a lock-out.
    w.pdl.set_transaction_status(&first, "canceled");
    w.pdl.refuse_transaction_cancels(true);
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert!(!still_open(&first));
    assert_eq!(w.pdl.transaction_ids().len(), 2);
}

// Paddle switched off since: the earlier link may still be payable, and can't be closed.
#[tokio::test]
async fn an_open_paddle_checkout_blocks_a_new_one_while_paddle_cant_be_asked() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let w = spawn(rzp.clone(), pdl, rzp_cfg(&rzp, true), PaddleConfig::default()).await;
    let auth = w.install().await;
    pending_row(&w, &auth, "txn_01openearlier");
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(w.st.db.paddle_checkout("txn_01openearlier").unwrap().unwrap().status, "ready");
    assert_eq!(w.rzp.count("POST", "/v1/subscriptions"), 0, "nothing new was started");
}

// A Razorpay checkout that can't be looked up (credentials removed) may still be payable.
#[tokio::test]
async fn an_unpaid_razorpay_checkout_blocks_paddle_while_razorpay_cant_be_asked() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let mut billing = rzp_cfg(&rzp, true);
    billing.key_id = None;
    billing.key_secret = None;
    let w = spawn(rzp, pdl.clone(), billing, pdl_cfg(&pdl)).await;
    let auth = w.install().await;
    // Paddle-only, nothing earlier: fine.
    let free = w.install().await;
    assert_eq!(w.checkout(&free, "monthly", Some("paddle")).await.0, 201);
    // An earlier unpaid Razorpay checkout of this install, from before the credentials went.
    w.st.db.add_pro_sub("sub_rzp_unpaid", "monthly", "h", "created", install_id(&auth)).unwrap();
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("billing_unavailable")), "{v}");
    assert_eq!(w.pdl.transaction_ids().len(), 1, "no second link for the install with the open one");
}

// An owner lookup that fails must not look like "no other PCs".
#[tokio::test]
async fn a_failed_lookup_of_the_accounts_pcs_stops_a_new_checkout() {
    let w = world().await;
    let auth = w.install().await;
    sign_in(&w, &auth, "buyer@example.com");
    assert_eq!(w.checkout(&auth, "monthly", Some("paddle")).await.0, 201, "control: it works");
    w.st.db.c().execute("ALTER TABLE account_sessions RENAME COLUMN label TO label_gone", []).unwrap();
    let before = w.pdl.transaction_ids().len();
    let (s, v) = w.checkout(&auth, "yearly", Some("paddle")).await;
    assert!(s >= 500, "{s} {v}");
    assert_eq!(w.pdl.transaction_ids().len(), before, "no new link");
}

// A subscription that settles while the guard waits on the other gateway still blocks.
#[tokio::test]
async fn a_subscription_that_settles_while_the_guard_waits_still_blocks_the_checkout() {
    let w = world().await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let paddle_txn = v["transaction_id"].as_str().unwrap().to_string();
    // A Razorpay checkout replaces it (abandons the Paddle one) ...
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 201, "{v}");
    let rzp_sub = v["subscription_id"].as_str().unwrap().to_string();
    // ... and the Paddle one turns out to be payable after all (it was open in a tab).
    w.st.db.c().execute("UPDATE paddle_checkouts SET status = 'ready' WHERE txn_id = ?1", [&paddle_txn]).unwrap();
    w.pdl.set_transaction_status(&paddle_txn, "ready");
    // A new Paddle checkout: the guard waits on Razorpay (the unpaid one) ...
    w.rzp.hold_fetches(true);
    let asked_before = w.rzp.count("GET", &format!("/v1/subscriptions/{rzp_sub}"));
    let (http, base, a) = (w.http.clone(), w.base.clone(), auth.clone());
    let again = tokio::spawn(async move {
        let res = http
            .post(format!("{base}/v1/pro/checkout"))
            .bearer_auth(a)
            .json(&json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle" }))
            .send()
            .await
            .unwrap();
        let s = res.status().as_u16();
        (s, res.json::<Value>().await.unwrap())
    });
    // The guard is really waiting on Razorpay for this subscription before the payment is made.
    let mut waiting = false;
    for _ in 0..500 {
        if w.rzp.count("GET", &format!("/v1/subscriptions/{rzp_sub}")) > asked_before {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(waiting, "the new checkout never reached Razorpay, so the test would prove nothing");
    // ... while the earlier Paddle payment is made and its webhooks settle it.
    let sub = w.pdl.pay(&paddle_txn, 30);
    w.paid_hooks(&paddle_txn, &sub, "late").await;
    w.rzp.hold_fetches(false);
    let (s, v) = again.await.unwrap();
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.pdl.transaction_ids().len(), 1, "no second Paddle link was made");
}

// ── CodeRabbit round: which checkout a subscription came from, restore ───────────────

fn save20(w: &W) {
    w.st.db
        .add_code(&codes::CodeRow {
            code: "SAVE20".into(),
            kind: "discount".into(),
            days: None,
            percent_off: Some(20),
            applies_period: None,
            max_uses: Some(5),
            valid_until: None,
            active: true,
            note: None,
            created_by: "o@x.co".into(),
            created_at: now_ms(),
            used: 0,
        })
        .unwrap();
}

/// Everything the relay's database knows about a Paddle subscription and the prices it made.
fn wipe_database(w: &W, sub: &str) {
    forget(w, sub);
    w.st.db.c().execute("DELETE FROM pro_paddle_prices", []).unwrap();
    w.st.db.c().execute("DELETE FROM paddle_checkouts", []).unwrap();
}

// A subscription event with no transaction event is matched to the checkout that paid, by the
// transaction Paddle lists for it, never to the owner's newest checkout at that price.
#[tokio::test]
async fn a_subscription_event_settles_the_checkout_that_was_paid_not_a_newer_one() {
    let w = world().await;
    let auth = w.install().await;
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let paid_txn = v["transaction_id"].as_str().unwrap().to_string();
    // A newer waiting checkout of the same owner at the same price.
    let price = w.st.paddle_cfg.price_monthly.clone().unwrap();
    pending_row_at(&w, &auth, "txn_01newerwaiting", &price, now_ms() + 5_000);
    let sub = w.pdl.pay(&paid_txn, 30);
    // Only subscription.created arrives (transaction.completed is lost).
    let (s, v) = w.hook("evt_sub_only", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    let status_of = |t: &str| w.st.db.paddle_checkout(t).unwrap().unwrap().status;
    assert_eq!(status_of(&paid_txn), "completed", "the paid checkout is the one that settled");
    assert_eq!(status_of("txn_01newerwaiting"), "ready", "the newer one was not touched");
    assert_eq!(w.gate(&auth).await, 200);
    // And its payment is recorded even though transaction.completed never came.
    assert!(w.st.db.pro_payment(&paid_txn).unwrap().is_some());
}

// The daily re-check records the payment of a checkout that was completed without one.
#[tokio::test]
async fn the_daily_recheck_records_a_completed_checkouts_missing_payment() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = paddle_txn_of(&w, &sub);
    w.st.db.c().execute("DELETE FROM pro_payments WHERE payment_id = ?1", [&txn]).unwrap();
    assert_eq!(w.st.db.pro_payment(&txn).unwrap(), None);
    reconcile(&w.st).await;
    assert_eq!(w.st.db.pro_payment(&txn).unwrap().map(|p| p.0), Some(sub.clone()), "payment kept again");
    assert_eq!(w.gate(&auth).await, 200);
}

// After the relay's database is rebuilt (the price cache and the checkouts gone), a subscription
// bought with a code or a sale restores: Paddle's own record shows the relay made its price.
#[tokio::test]
async fn a_subscription_bought_with_a_code_restores_after_the_database_is_rebuilt() {
    let w = world().await;
    save20(&w);
    let auth = w.install().await;
    let (s, v) = w
        .post(
            "/v1/pro/checkout",
            Some(&auth),
            Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle", "code": "SAVE20" })),
        )
        .await;
    assert_eq!((s, v["amount"].as_i64()), (201, Some(1_000)), "{v}");
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.paid_hooks(&txn, &sub, "code").await;
    wipe_database(&w, &sub);
    let fresh = w.install().await;
    let restore = |email: &'static str| {
        let (w, fresh) = (&w, fresh.clone());
        let sub = sub.clone();
        async move { w.post("/v1/pro/restore", Some(&fresh), Some(json!({ "subscription_id": sub, "email": email }))).await }
    };
    let (s, v) = restore("wrong@example.com").await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "the email proof is still needed");
    let (s, v) = restore(EMAIL).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(w.gate(&fresh).await, 200);
}

// Paddle.js and the public client token can buy any active price, including a code's old price,
// and write any custom data: only a subscription whose first transaction the relay made through
// the API (which only the relay's key can do) is restored.
#[tokio::test]
async fn a_subscription_made_in_paddle_js_is_never_restored_whatever_its_custom_data_says() {
    let w = world().await;
    save20(&w);
    let a = w.install().await;
    let (s, v) = w
        .post(
            "/v1/pro/checkout",
            Some(&a),
            Some(json!({ "plan": "monthly", "email": EMAIL, "gateway": "paddle", "code": "SAVE20" })),
        )
        .await;
    assert_eq!(s, 201, "{v}");
    let code_price = w.pdl.transaction(v["transaction_id"].as_str().unwrap()).unwrap()["items"][0]["price"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // The code price is the relay's own; the buyer opens Paddle.js with it later and copies the
    // custom data the relay's checkout used.
    let hash = email_hash(EMAIL_KEY, EMAIL);
    let custom = json!({ "product": "ferrocast-pro", "plan": "monthly", "email_hash": hash });
    let forged = w.pdl.forge_subscription(&code_price, custom, 30);
    let new = w.install().await;
    let (s, v) =
        w.post("/v1/pro/restore", Some(&new), Some(json!({ "subscription_id": forged, "email": EMAIL }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
    assert!(w.st.db.pro_sub(&forged).unwrap().is_none());
    assert_eq!(w.gate(&new).await, 402);
    // The same after a rebuild, when the relay no longer remembers its own prices.
    wipe_database(&w, &forged);
    let (s, v) =
        w.post("/v1/pro/restore", Some(&new), Some(json!({ "subscription_id": forged, "email": EMAIL }))).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")), "{v}");
}

// ── CodeRabbit round: refunds ────────────────────────────────────────────────────────

// A full refund that arrives before the purchase is stored settles the purchase first, so Pro is
// never granted for money that has been given back.
#[tokio::test]
async fn a_full_refund_that_arrives_before_the_purchase_ends_it_before_it_starts() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    let adj = w.pdl.add_adjustment(&txn, "refund", "approved", "full", 1_300);
    // The refund event is the first thing the relay hears about this payment.
    let (s, v) =
        w.hook("evt_early_refund", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 402, "the refunded purchase gives no Pro");
    assert!(w.sub(&sub).refunded_at.is_some());
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "canceled", "and can't charge again");
    // The events that were late don't give it back.
    w.paid_hooks(&txn, &sub, "after").await;
    assert_eq!(w.gate(&auth).await, 402);
}

// When Paddle can't be asked about the purchase the refund is for, the event is left for a retry.
#[tokio::test]
async fn an_early_refund_is_left_for_paddles_retry_while_the_purchase_cant_be_read() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    let adj = w.pdl.add_adjustment(&txn, "refund", "approved", "full", 1_300);
    w.pdl.fail_all(Some(500));
    let (s, _) = w.hook("evt_early2", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!(s, 502);
    assert!(!w.st.db.billing_event_seen("pdl:evt_early2").unwrap(), "not recorded: Paddle will send it again");
    w.pdl.fail_all(None);
    let (s, v) = w.hook("evt_early2", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 402);
    assert!(w.sub(&sub).refunded_at.is_some());
}

// A full refund takes Pro away at once; the event is only done when Paddle confirms that the
// subscription can't renew (and charge the buyer again).
#[tokio::test]
async fn a_full_refund_is_not_acknowledged_while_the_subscription_can_still_renew() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = paddle_txn_of(&w, &sub);
    let adj = w.pdl.add_adjustment(&txn, "refund", "approved", "full", 1_300);
    w.pdl.refuse_subscription_cancels(true);
    let (s, _) =
        w.hook("evt_refund_locked", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!(s, 502, "not acknowledged: Paddle sends it again");
    assert_eq!(w.gate(&auth).await, 402, "Pro is gone already");
    assert!(w.sub(&sub).refunded_at.is_some());
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "active", "Paddle would still renew it");
    assert!(!w.st.db.billing_event_seen("pdl:evt_refund_locked").unwrap());
    // Paddle can cancel again: the retry finishes the job.
    w.pdl.refuse_subscription_cancels(false);
    let (s, v) =
        w.hook("evt_refund_locked", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "canceled");
    assert_eq!(w.gate(&auth).await, 402);
    // A Paddle that is down for the cancel doesn't keep Pro either.
    let (auth2, sub2) = w.paddle_pro("monthly").await;
    let txn2 = paddle_txn_of(&w, &sub2);
    let adj2 = w.pdl.add_adjustment(&txn2, "chargeback", "approved", "full", 1_300);
    w.pdl.fail_under("/subscriptions/", Some(500));
    let (s, _) = w.hook("evt_cb_down", "adjustment.created", json!({ "id": adj2, "transaction_id": txn2 }), None).await;
    assert_eq!(s, 502);
    assert_eq!(w.gate(&auth2).await, 402, "a chargeback always revokes");
}

// ── NEON-PADDLE-CR2: what the second review found ────────────────────────────────────

fn age_checkout(w: &W, txn: &str, days: i64) {
    w.st.db
        .c()
        .execute("UPDATE paddle_checkouts SET created_at = created_at - ?2 WHERE txn_id = ?1", params![txn, days * DAY])
        .unwrap();
}

fn ck_status(w: &W, txn: &str) -> String {
    w.st.db.paddle_checkout(txn).unwrap().unwrap().status
}

// A card that failed leaves a transaction Paddle won't cancel. That must never lock the buyer out
// for good: after the stale limit it is let go, once, and a payment on it later still counts.
#[tokio::test]
async fn a_checkout_paddle_cant_cancel_stops_blocking_its_buyer_after_a_while() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let first = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.set_transaction_status(&first, "past_due");
    // Young: still blocks.
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert_eq!(ck_status(&w, &first), "ready");
    // Old, but a payment is in flight: never let go.
    age_checkout(&w, &first, 3);
    w.pdl.set_transaction_status(&first, "paid");
    let (s, _) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 502);
    assert_eq!(ck_status(&w, &first), "ready");
    // Old and stuck: let go, and the buyer can pay again.
    w.pdl.set_transaction_status(&first, "past_due");
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(ck_status(&w, &first), "released");
    // The old link paid after all: still the buyer's subscription, found by its transaction id.
    let sub = w.pdl.pay(&first, 30);
    w.paid_hooks(&first, &sub, "late").await;
    assert_eq!(w.gate(&auth).await, 200);
}

// A rupee checkout let go while Razorpay's credentials were off may still be paid. With the
// webhook lost too, the daily re-check finds the payment, and it is one subscription, not two.
#[tokio::test]
async fn a_released_rupee_checkout_paid_with_the_webhook_lost_is_found_by_the_daily_recheck() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", None).await;
    let id = v["subscription_id"].as_str().unwrap().to_string();
    // What the credentials-off path did days ago.
    assert!(w.st.db.release_unpaid_rzp_sub(&id).unwrap());
    assert_eq!(w.gate(&auth).await, 402, "not Pro while unpaid");
    // Still unpaid at Razorpay: the re-check leaves it released (it doesn't block or revive it).
    reconcile(&w.st).await;
    assert_eq!(w.sub(&id).status, "released");
    // Paid on the old link; no webhook ever arrives.
    w.rzp.activate(&id, 30);
    reconcile(&w.st).await;
    assert_eq!(w.sub(&id).status, "active");
    assert_eq!(w.gate(&auth).await, 200, "the payment is recovered");
    let n: i64 = w.st.db.c().query_row("SELECT COUNT(*) FROM pro_subs", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 1, "one subscription, no double");
    assert_eq!(w.rzp.count("POST", &format!("/subscriptions/{id}/cancel")), 0, "never cancelled at Razorpay");
    // The app is told "cancelled" for a released one, not a status it has never heard of.
    let b = w.install().await;
    let (_, v) = w.checkout(&b, "monthly", None).await;
    let old = v["subscription_id"].as_str().unwrap().to_string();
    assert!(w.st.db.release_unpaid_rzp_sub(&old).unwrap());
    let (_, st, _) = w.get("/v1/pro/status", Some(&b), None).await;
    assert_eq!(st["status"], "cancelled", "{st}");
    // Past the 90 days it is no longer asked about.
    w.st.db
        .c()
        .execute("UPDATE pro_subs SET created_at = created_at - ?2 WHERE id = ?1", params![old, 100 * DAY])
        .unwrap();
    w.rzp.activate(&old, 30);
    reconcile(&w.st).await;
    assert_eq!(w.sub(&old).status, "released");
}

// Letting an unchecked rupee checkout go must not undo a payment that a webhook records at the same
// moment: only a subscription still `created` is released, and an active one is left alone.
#[tokio::test]
async fn letting_go_of_an_old_rupee_checkout_never_overwrites_one_that_was_paid() {
    let w = world().await;
    let auth = w.install().await;
    w.st.db.add_pro_sub("sub_rzp_open", "monthly", "h", "created", install_id(&auth)).unwrap();
    w.st.db.add_pro_sub("sub_rzp_paid", "monthly", "h", "created", install_id(&auth)).unwrap();
    w.st.db.c().execute("UPDATE pro_subs SET status = 'active' WHERE id = 'sub_rzp_paid'", []).unwrap();
    assert!(w.st.db.release_unpaid_rzp_sub("sub_rzp_open").unwrap());
    assert!(!w.st.db.release_unpaid_rzp_sub("sub_rzp_paid").unwrap(), "already paid: not released");
    assert_eq!(w.sub("sub_rzp_open").status, "released");
    assert_eq!(w.sub("sub_rzp_paid").status, "active");
}

// Paddle's API failing (rate limit, a key without the right) is not Paddle saying "can't cancel":
// an old checkout that is still payable must not be let go on it, or the buyer could pay twice.
#[tokio::test]
async fn an_api_failure_while_canceling_never_lets_a_payable_old_checkout_go() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let first = v["transaction_id"].as_str().unwrap().to_string();
    age_checkout(&w, &first, 3);
    for code in [429, 403, 401, 408] {
        w.pdl.fail_transaction_cancels(Some(code));
        let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
        assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{code}: {v}");
        assert_eq!(ck_status(&w, &first), "ready", "{code}: still payable, so still waiting");
    }
    // The daily re-check doesn't let it go either.
    reconcile(&w.st).await;
    assert_eq!(ck_status(&w, &first), "ready");
    // Paddle answering again, the checkout closes properly.
    w.pdl.fail_transaction_cancels(None);
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(ck_status(&w, &first), "abandoned");
    assert_eq!(w.pdl.transaction(&first).unwrap()["status"], "canceled");
}

// Paddle switched off: an old unpaid link is let go too (it can't be asked), and the answer for a
// young one doesn't tell the buyer to pay it (nobody here would hear of the payment).
#[tokio::test]
async fn with_paddle_off_an_old_checkout_is_let_go_and_a_young_one_isnt_called_payable() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let w = spawn(rzp.clone(), pdl, rzp_cfg(&rzp, true), PaddleConfig::default()).await;
    let auth = w.install().await;
    pending_row(&w, &auth, "txn_01openearlier");
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 502, "{v}");
    assert!(!v["error"]["hint"].as_str().unwrap().contains("Finish paying"), "{v}");
    age_checkout(&w, "txn_01openearlier", 3);
    let (s, v) = w.checkout(&auth, "monthly", None).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(ck_status(&w, "txn_01openearlier"), "released");
}

// The same for Razorpay switched off: a link nobody could check for days is let go.
#[tokio::test]
async fn with_razorpay_off_an_old_unpaid_rupee_checkout_stops_blocking_paddle() {
    let (rzp, pdl) = (FakeRazorpay::start().await, FakePaddle::start().await);
    let mut billing = rzp_cfg(&rzp, true);
    billing.key_id = None;
    billing.key_secret = None;
    let w = spawn(rzp, pdl.clone(), billing, pdl_cfg(&pdl)).await;
    let auth = w.install().await;
    w.st.db.add_pro_sub("sub_rzp_unpaid", "monthly", "h", "created", install_id(&auth)).unwrap();
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (503, Some("billing_unavailable")), "{v}");
    assert!(!v["error"]["hint"].as_str().unwrap().contains("Finish paying"), "{v}");
    w.st.db.c().execute("UPDATE pro_subs SET synced_at = synced_at - ?1", [3 * DAY]).unwrap();
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(w.sub("sub_rzp_unpaid").status, "released", "let go, but still looked for by the daily re-check");
}

// The daily re-check closes checkouts that are too old for the 48-hour one, and settles one that was
// paid with every event lost.
#[tokio::test]
async fn the_daily_recheck_finds_old_paid_checkouts_and_lets_go_of_stuck_ones() {
    let w = world().await;
    let paid = w.install().await;
    let (_, v) = w.checkout(&paid, "monthly", Some("paddle")).await;
    let paid_txn = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.pay(&paid_txn, 30);
    let stuck = w.install().await;
    let (_, v) = w.checkout(&stuck, "monthly", Some("paddle")).await;
    let stuck_txn = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.set_transaction_status(&stuck_txn, "past_due");
    for t in [&paid_txn, &stuck_txn] {
        age_checkout(&w, t, 5);
    }
    reconcile(&w.st).await;
    assert_eq!(w.gate(&paid).await, 200, "paid five days ago, every event lost: found");
    assert_eq!(ck_status(&w, &stuck_txn), "released");
    // Nothing waiting is left to be re-read again and again.
    assert!(w.st.db.stale_ready_paddle_checkouts(now_ms()).unwrap().is_empty());
}

// A checkout let go without Paddle saying it was canceled (it wouldn't cancel, or Paddle was off)
// may still be paid. When every event for that payment is lost, the daily re-check has to find it,
// well after the week that unpaid checkouts are kept; one Paddle did cancel is not asked about again.
#[tokio::test]
async fn a_checkout_let_go_unconfirmed_is_still_found_when_paid_with_every_event_lost() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let stuck = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.set_transaction_status(&stuck, "past_due");
    age_checkout(&w, &stuck, 3);
    // Let go (not confirmed canceled), so the buyer can try again.
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    // Weeks later, the first link is paid and none of Paddle's events reach the relay.
    age_checkout(&w, &stuck, 20);
    w.st.db.prune_billing().unwrap();
    let sub = w.pdl.pay(&stuck, 30);
    assert!(w.pdl.subscription(&sub).is_some());
    reconcile(&w.st).await;
    assert_eq!(w.gate(&auth).await, 200, "the late payment is found by the daily re-check");
    // A checkout Paddle confirmed canceled is closed for good: the re-check doesn't ask again.
    let other = w.install().await;
    let (_, v) = w.checkout(&other, "monthly", Some("paddle")).await;
    let closed = v["transaction_id"].as_str().unwrap().to_string();
    let (s, v) = w.checkout(&other, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(ck_status(&w, &closed), "abandoned");
    let asked = w.pdl.count("GET", &format!("/transactions/{closed}"));
    reconcile(&w.st).await;
    assert_eq!(w.pdl.count("GET", &format!("/transactions/{closed}")), asked, "not asked about again");
}

// Paddle calls the transaction `web` (or anything else): the subscription is still the buyer's,
// because the transaction is one the relay made.
#[tokio::test]
async fn a_subscription_is_the_buyers_even_if_paddle_calls_its_transaction_web() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.edit_transaction(&txn, |t| t["origin"] = json!("web"));
    // Only the subscription event arrives.
    let (s, v) = w.hook("evt_web_origin", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.gate(&auth).await, 200);
}

// Only the FIRST paid transaction can vouch for a subscription: a later one made through the API
// (here, a real checkout of the relay moved onto a Paddle.js subscription) proves nothing.
#[tokio::test]
async fn a_later_api_transaction_cant_vouch_for_a_subscription_paddle_js_made() {
    let w = world().await;
    let auth = w.install().await;
    let price = w.st.paddle_cfg.price_monthly.clone().unwrap();
    let forged = w.pdl.forge_subscription(&price, json!({ "product": "ferrocast-pro" }), 30);
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.pay(&txn, 30);
    w.pdl.edit_transaction(&txn, |t| t["subscription_id"] = json!(forged));
    let (s, v) = w.hook("evt_forged_late", "subscription.created", w.pdl.subscription(&forged).unwrap(), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ignored")), "{v}");
    assert!(w.st.db.pro_sub(&forged).unwrap().is_none());
    assert_eq!(w.gate(&auth).await, 402);
}

// After a rebuilt database, a subscriber who was moved to a price the relay's lost cache doesn't know
// (an admin price change, a switch in the portal) still restores.
#[tokio::test]
async fn restore_works_for_a_subscription_moved_to_a_price_the_relay_forgot() {
    let w = world().await;
    let (_auth, sub) = w.paddle_pro("monthly").await;
    forget(&w, &sub);
    let moved = w.pdl.add_price("month", "USD", 900);
    w.pdl.switch_price(&sub, &moved);
    let new = w.install().await;
    let (s, v) = w.post("/v1/pro/restore", Some(&new), Some(json!({ "subscription_id": sub, "email": EMAIL }))).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(w.gate(&new).await, 200);
}

// `paid` comes before `completed`: if the payment event is lost for good, the daily re-check still
// records the payment, however old the checkout is.
#[tokio::test]
async fn a_payment_whose_event_was_lost_is_recorded_whatever_the_checkouts_age() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let txn = v["transaction_id"].as_str().unwrap().to_string();
    let sub = w.pdl.pay(&txn, 30);
    w.pdl.set_transaction_status(&txn, "paid");
    let (s, _) = w.hook("evt_only_sub2", "subscription.created", w.pdl.subscription(&sub).unwrap(), None).await;
    assert_eq!(s, 200);
    assert_eq!(w.gate(&auth).await, 200);
    assert_eq!(w.st.db.pro_payment(&txn).unwrap(), None, "no payment row yet: it was only `paid`");
    w.pdl.set_transaction_status(&txn, "completed");
    age_checkout(&w, &txn, 5);
    reconcile(&w.st).await;
    assert!(w.st.db.pro_payment(&txn).unwrap().is_some(), "found by the daily re-check");
}

// A refund whose cancel failed: Paddle's retries of the event, or the daily re-check, finish it,
// even once the payment is older than the refund window.
#[tokio::test]
async fn a_refunded_subscription_paddle_could_not_cancel_is_cancelled_by_the_retry_or_the_daily_recheck() {
    let w = world().await;
    let (auth, sub) = w.paddle_pro("monthly").await;
    let txn = paddle_txn_of(&w, &sub);
    let adj = w.pdl.add_adjustment(&txn, "chargeback", "approved", "full", 1_300);
    w.pdl.fail_under("/subscriptions/", Some(500));
    let (s, _) = w.hook("evt_cb_retry", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!(s, 502);
    assert_eq!(w.gate(&auth).await, 402);
    w.pdl.fail_all(None);
    // The retry (the same event) finishes it.
    let (s, v) = w.hook("evt_cb_retry", "adjustment.created", json!({ "id": adj, "transaction_id": txn }), None).await;
    assert_eq!((s, v["status"].as_str()), (200, Some("ok")), "{v}");
    assert_eq!(w.pdl.subscription(&sub).unwrap()["status"], "canceled");
    // Retries over (never succeeded), the payment too old for the refund re-check: the daily run does.
    let (auth2, sub2) = w.paddle_pro("monthly").await;
    let txn2 = paddle_txn_of(&w, &sub2);
    let adj2 = w.pdl.add_adjustment(&txn2, "refund", "approved", "full", 1_300);
    w.pdl.fail_under("/subscriptions/", Some(500));
    let (s, _) = w.hook("evt_cb_gone", "adjustment.created", json!({ "id": adj2, "transaction_id": txn2 }), None).await;
    assert_eq!(s, 502);
    w.pdl.fail_all(None);
    w.st.db.c().execute("UPDATE pro_payments SET at = at - ?1", [100 * DAY]).unwrap();
    reconcile(&w.st).await;
    assert_eq!(w.pdl.subscription(&sub2).unwrap()["status"], "canceled", "it can't charge again");
    assert_eq!(w.gate(&auth2).await, 402);
}

// The transaction is checked for its billing cycle and product too, not only its amount: a yearly
// price edited into a monthly one between the read and the transaction would sell the wrong term.
#[tokio::test]
async fn a_transaction_with_the_wrong_billing_cycle_is_refused_and_closed() {
    let w = world().await;
    let a = w.install().await;
    w.pdl.tamper_transactions(Some(json!({ "billing_cycle": { "interval": "year", "frequency": 1 } })));
    let (s, v) = w.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert!(w.st.db.open_paddle_checkouts(&[("install".into(), install_id(&a).into())]).unwrap().is_empty());
    let made = w.pdl.transaction_ids();
    assert_eq!(made.len(), 1);
    assert_eq!(w.pdl.transaction(&made[0]).unwrap()["status"], "canceled", "no payable transaction is left");
    w.pdl.tamper_transactions(Some(json!({ "product_id": "pro_01otherproduct00000000000" })));
    let (s, _) = w.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!(s, 502);
    // A price that doesn't say which product it is on is not trusted either: settling the payment
    // would refuse it, and the buyer would have paid for nothing.
    w.pdl.tamper_transactions(Some(json!({ "product_id": null })));
    let (s, v) = w.checkout(&a, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (502, Some("paddle_unavailable")), "{v}");
    assert!(w.st.db.open_paddle_checkouts(&[("install".into(), install_id(&a).into())]).unwrap().is_empty());
}

// The install appears once in its owner list, even when it is signed in to an account.
#[tokio::test]
async fn an_installs_owner_list_has_no_repeats() {
    let w = world().await;
    let auth = w.install().await;
    sign_in(&w, &auth, "buyer@example.com");
    let v = paddle_flow::owners_of_install(&w.st, install_id(&auth)).unwrap();
    let mut unique = v.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(v.len(), unique.len(), "{v:?}");
}

// A paid checkout is found even when an earlier waiting one is stuck and can't be closed.
#[tokio::test]
async fn a_stuck_earlier_checkout_doesnt_hide_a_paid_one() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let a = v["transaction_id"].as_str().unwrap().to_string();
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    let b = v["transaction_id"].as_str().unwrap().to_string();
    // The first link, thought closed, was open in a tab and gets paid; the newer one is stuck.
    w.pdl.pay(&a, 30);
    w.st.db.c().execute("UPDATE paddle_checkouts SET status = 'ready' WHERE txn_id = ?1", [&a]).unwrap();
    w.pdl.set_transaction_status(&b, "past_due");
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!((s, v["error"]["code"].as_str()), (409, Some("already_pro")), "{v}");
    assert_eq!(w.gate(&auth).await, 200);
}

// A transaction Paddle no longer has can't be paid: it never locks its buyer out.
#[tokio::test]
async fn a_checkout_whose_transaction_paddle_no_longer_has_is_closed() {
    let w = world().await;
    let auth = w.install().await;
    let (_, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    let first = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.remove_transaction(&first);
    let (s, v) = w.checkout(&auth, "monthly", Some("paddle")).await;
    assert_eq!(s, 201, "{v}");
    assert_eq!(ck_status(&w, &first), "abandoned");
    // The daily run handles a purged one too.
    let other = w.install().await;
    let (_, v) = w.checkout(&other, "monthly", Some("paddle")).await;
    let gone = v["transaction_id"].as_str().unwrap().to_string();
    w.pdl.remove_transaction(&gone);
    age_checkout(&w, &gone, 5);
    reconcile(&w.st).await;
    assert_eq!(ck_status(&w, &gone), "abandoned");
}
