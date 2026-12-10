//! Paddle's rows in the relay database: the checkouts waiting to be paid (they bridge the
//! transaction a buyer pays, `txn_…`, to the subscription Paddle makes from it, `sub_…`), and
//! the one transaction that turns a paid checkout into a Pro subscription.
//! Like Razorpay's, never an email, a card, a name or an address; only the keyed email hash.

use rusqlite::{OptionalExtension, params};

use super::store::{Applied, GATEWAY_PADDLE, Synced, link, write_sync};
use crate::db::Db;
use crate::now_ms;

/// A Paddle checkout the relay started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    pub txn_id: String,
    /// `install` or `account`.
    pub owner_kind: String,
    pub owner_id: String,
    pub plan: String,
    pub currency: String,
    pub amount: i64,
    pub list_amount: i64,
    pub price_id: String,
    pub email_hash: String,
    pub code: Option<String>,
    pub sale_id: Option<String>,
    /// `ready` (waiting to be paid), `completed` (a subscription came of it) or `abandoned`
    /// (replaced by a newer checkout; it can still be paid, and is honoured if it is).
    pub status: String,
    pub sub_id: Option<String>,
    pub created_at: i64,
}

const CK_COLS: &str = "txn_id, owner_kind, owner_id, plan, currency, amount, list_amount, price_id, email_hash, code, \
                       sale_id, status, sub_id, created_at";

fn checkout(r: &rusqlite::Row<'_>) -> rusqlite::Result<Checkout> {
    Ok(Checkout {
        txn_id: r.get(0)?,
        owner_kind: r.get(1)?,
        owner_id: r.get(2)?,
        plan: r.get(3)?,
        currency: r.get(4)?,
        amount: r.get(5)?,
        list_amount: r.get(6)?,
        price_id: r.get(7)?,
        email_hash: r.get(8)?,
        code: r.get(9)?,
        sale_id: r.get(10)?,
        status: r.get(11)?,
        sub_id: r.get(12)?,
        created_at: r.get(13)?,
    })
}

/// The price a checkout was made at, kept with the subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubPriceIn {
    pub period: String,
    pub amount: i64,
    pub list_amount: i64,
    pub price_id: String,
    pub code: Option<String>,
    pub sale_id: Option<String>,
    pub currency: String,
}

/// A Paddle subscription to make or update, with who it's for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaddleSub {
    pub id: String,
    pub plan: String,
    pub email_hash: String,
    pub currency: String,
    pub customer_id: Option<String>,
    /// (`install` | `account`, id): linked when the subscription is new or not linked yet.
    pub owner: Option<(String, String)>,
    pub price: Option<SubPriceIn>,
}

/// A payment (a completed transaction) of one subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaddlePay {
    pub txn_id: String,
    pub amount: i64,
    pub tax: i64,
    pub currency: String,
}

impl Db {
    pub fn add_paddle_checkout(&self, c: &Checkout) -> rusqlite::Result<()> {
        let now = now_ms();
        self.c().execute(
            &format!("INSERT INTO paddle_checkouts({CK_COLS}, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)"),
            params![
                c.txn_id,
                c.owner_kind,
                c.owner_id,
                c.plan,
                c.currency,
                c.amount,
                c.list_amount,
                c.price_id,
                c.email_hash,
                c.code,
                c.sale_id,
                c.status,
                c.sub_id,
                now
            ],
        )?;
        Ok(())
    }

    pub fn paddle_checkout(&self, txn: &str) -> rusqlite::Result<Option<Checkout>> {
        self.c()
            .query_row(&format!("SELECT {CK_COLS} FROM paddle_checkouts WHERE txn_id = ?1"), [txn], checkout)
            .optional()
    }

    /// Checkouts still waiting to be paid for any of these owners, newest first.
    pub fn open_paddle_checkouts(&self, owners: &[(String, String)]) -> rusqlite::Result<Vec<Checkout>> {
        let c = self.c();
        let mut out = Vec::new();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM paddle_checkouts WHERE owner_kind = ?1 AND owner_id = ?2 AND status = 'ready'
              ORDER BY created_at DESC"
        ))?;
        for (kind, id) in owners {
            for row in q.query_map(params![kind, id], checkout)? {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Waiting checkouts made since `since` (ms), for the daily re-check.
    pub fn ready_paddle_checkouts_since(&self, since: i64) -> rusqlite::Result<Vec<Checkout>> {
        let c = self.c();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM paddle_checkouts WHERE status = 'ready' AND created_at >= ?1 ORDER BY created_at"
        ))?;
        let rows = q.query_map([since], checkout)?;
        rows.collect()
    }

    /// Waiting checkouts made before `before` (ms): too old for the daily re-check above, and
    /// still not paid or closed.
    pub fn stale_ready_paddle_checkouts(&self, before: i64) -> rusqlite::Result<Vec<Checkout>> {
        let c = self.c();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM paddle_checkouts WHERE status = 'ready' AND created_at < ?1 ORDER BY created_at"
        ))?;
        let rows = q.query_map([before], checkout)?;
        rows.collect()
    }

    /// Paddle subscriptions that were fully refunded but are still open in the relay's copy of
    /// Paddle's status: Paddle may still renew (charge) them.
    pub fn refunded_open_paddle_subs(&self) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        // The same list as everywhere else that asks whether a subscription is still open.
        let open = super::access::OPEN.map(|s| format!("'{s}'")).join(", ");
        let mut q = c.prepare(&format!(
            "SELECT id FROM pro_subs WHERE gateway = 'paddle' AND refunded_at IS NOT NULL AND status IN ({open})"
        ))?;
        let rows = q.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Checkouts made since `since` (ms) that became a subscription but whose payment was never
    /// recorded (its payment event was lost), for the daily re-check.
    pub fn paid_paddle_checkouts_without_payment(&self, since: i64) -> rusqlite::Result<Vec<Checkout>> {
        let c = self.c();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM paddle_checkouts k WHERE k.status = 'completed' AND k.sub_id IS NOT NULL
               AND k.created_at >= ?1
               AND NOT EXISTS (SELECT 1 FROM pro_payments p WHERE p.payment_id = k.txn_id) ORDER BY k.created_at"
        ))?;
        let rows = q.query_map([since], checkout)?;
        rows.collect()
    }

    /// Keeps a payment (a completed transaction) of a subscription the relay has, once.
    pub fn add_paddle_payment(&self, sub: &str, p: &PaddlePay) -> rusqlite::Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO pro_payments(payment_id, sub_id, amount, at, gateway, currency, tax)
             VALUES (?1, ?2, ?3, ?4, 'paddle', ?5, ?6)",
            params![p.txn_id, sub, p.amount, now_ms(), p.currency, p.tax],
        )?;
        Ok(())
    }

    /// `ready` → `abandoned`: a newer checkout replaced it. `true` if it changed.
    pub fn abandon_paddle_checkout(&self, txn: &str) -> rusqlite::Result<bool> {
        Ok(self.c().execute(
            "UPDATE paddle_checkouts SET status = 'abandoned', updated_at = ?2 WHERE txn_id = ?1 AND status = 'ready'",
            params![txn, now_ms()],
        )? > 0)
    }

    /// `ready` → `released`: let go so it stops blocking its owner, but Paddle never said it was
    /// canceled, so it may still be paid. The daily re-check keeps asking about it (see
    /// [`Db::released_paddle_checkouts_since`]). `true` if it changed.
    pub fn release_paddle_checkout(&self, txn: &str) -> rusqlite::Result<bool> {
        Ok(self.c().execute(
            "UPDATE paddle_checkouts SET status = 'released', updated_at = ?2 WHERE txn_id = ?1 AND status = 'ready'",
            params![txn, now_ms()],
        )? > 0)
    }

    /// Checkouts let go unconfirmed, made since `since` (ms), for the daily re-check.
    pub fn released_paddle_checkouts_since(&self, since: i64) -> rusqlite::Result<Vec<Checkout>> {
        let c = self.c();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM paddle_checkouts WHERE status = 'released' AND created_at >= ?1 ORDER BY created_at"
        ))?;
        let rows = q.query_map([since], checkout)?;
        rows.collect()
    }

    /// Changes a subscription's plan (a switch made in Paddle's dashboard or portal).
    pub fn set_pro_sub_plan(&self, id: &str, plan: &str) -> rusqlite::Result<()> {
        self.c().execute(
            "UPDATE pro_subs SET plan = ?2 WHERE id = ?1 AND plan != ?2 AND gateway = 'paddle'",
            params![id, plan],
        )?;
        Ok(())
    }

    /// Everything one paid checkout or one Paddle event changes, in one transaction with the
    /// event id (a failure leaves the event unrecorded for Paddle's retry; a second delivery
    /// changes nothing):
    ///
    /// - the subscription row (new, or the existing one kept), its customer, its price,
    /// - the owner's link to it (an install's Pro, or an account's),
    /// - the checkout marked `completed`, and the discount code's use moved onto the
    ///   subscription,
    /// - the payment, if there is one (a first charge or a renewal),
    /// - Paddle's view of the subscription (status, period end, cancel flag).
    pub fn paddle_settle(
        &self,
        event: Option<&str>,
        sub: &PaddleSub,
        s: &Synced,
        pay: Option<&PaddlePay>,
        txn: Option<&str>,
    ) -> rusqlite::Result<Applied> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        if let Some(e) = event
            && tx.execute("INSERT OR IGNORE INTO billing_events(event_id, at) VALUES (?1, ?2)", params![e, now])? == 0
        {
            return Ok(Applied::Duplicate);
        }
        tx.execute(
            "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at, gateway, customer_id, currency)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8) ON CONFLICT(id) DO NOTHING",
            params![sub.id, sub.plan, sub.email_hash, s.status, now, GATEWAY_PADDLE, sub.customer_id, sub.currency],
        )?;
        tx.execute(
            "UPDATE pro_subs SET customer_id = COALESCE(customer_id, ?2) WHERE id = ?1",
            params![sub.id, sub.customer_id],
        )?;
        if let Some((kind, owner)) = &sub.owner {
            // The owner may be gone since the checkout (an install forgotten, an account
            // deleted): the payment is kept either way.
            if kind == "install" {
                let there: bool =
                    tx.query_row("SELECT EXISTS(SELECT 1 FROM installs WHERE id = ?1)", [owner], |r| r.get(0))?;
                if there {
                    link(&tx, owner, &sub.id, now)?;
                }
            } else {
                tx.execute(
                    "INSERT OR IGNORE INTO account_subs(sub_id, account_id, source, linked_at)
                     SELECT ?1, id, 'checkout', ?3 FROM accounts WHERE id = ?2",
                    params![sub.id, owner, now],
                )?;
            }
        }
        if let Some(p) = &sub.price {
            tx.execute(
                "INSERT OR REPLACE INTO pro_sub_prices(sub_id, period, amount, list_amount, plan_id, code, sale_id, at, currency)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![sub.id, p.period, p.amount, p.list_amount, p.price_id, p.code, p.sale_id, now, p.currency],
            )?;
        }
        if let Some(t) = txn {
            tx.execute("UPDATE pro_code_uses SET sub_id = ?1 WHERE sub_id = ?2", params![sub.id, t])?;
            tx.execute(
                "UPDATE paddle_checkouts SET status = 'completed', sub_id = ?1, updated_at = ?3 WHERE txn_id = ?2",
                params![sub.id, t, now],
            )?;
        }
        if let Some(p) = pay {
            tx.execute(
                "INSERT OR IGNORE INTO pro_payments(payment_id, sub_id, amount, at, gateway, currency, tax)
                 VALUES (?1, ?2, ?3, ?4, 'paddle', ?5, ?6)",
                params![p.txn_id, sub.id, p.amount, now, p.currency, p.tax],
            )?;
        }
        write_sync(&tx, &sub.id, s, now)?;
        tx.commit()?;
        drop(c);
        self.pro_changed();
        Ok(Applied::Done)
    }
}
