//! Dodo Payments rows in the relay database: pending checkouts (`checkout_id` bridging our
//! local request to the subscription Dodo creates, `sub_…`), and atomic settlement of
//! checkouts/webhooks into `pro_subs` and `pro_payments`.
//! Never stores emails, cards, names, or addresses; only the keyed email hash.

use rusqlite::{OptionalExtension, params};

use super::store::{Applied, GATEWAY_DODO, Synced, link, write_sync};
use crate::db::Db;
use crate::now_ms;

/// Migration 20: Dodo Payments pending checkouts. Strictly additive.
pub(crate) const SCHEMA_DODO: &str = r#"
CREATE TABLE IF NOT EXISTS dodo_checkouts (checkout_id TEXT PRIMARY KEY, session_id TEXT NOT NULL, owner_kind TEXT NOT NULL, owner_id TEXT NOT NULL, plan TEXT NOT NULL, currency TEXT NOT NULL, amount INTEGER NOT NULL, email_hash TEXT NOT NULL, status TEXT NOT NULL, sub_id TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS dodo_checkouts_owner ON dodo_checkouts(owner_kind, owner_id, created_at);
"#;

/// A Dodo checkout started by the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DodoCheckout {
    pub checkout_id: String,
    pub session_id: String,
    /// `install` or `account`.
    pub owner_kind: String,
    pub owner_id: String,
    pub plan: String,
    pub currency: String,
    pub amount: i64,
    pub email_hash: String,
    /// `ready` (waiting to be paid), `completed` (a subscription came of it), or `abandoned`
    /// (superseded by a newer checkout; still honoured if paid later).
    pub status: String,
    pub sub_id: Option<String>,
    pub created_at: i64,
}

const CK_COLS: &str = "checkout_id, session_id, owner_kind, owner_id, plan, currency, amount, email_hash, status, sub_id, \
                       created_at";

fn checkout(r: &rusqlite::Row<'_>) -> rusqlite::Result<DodoCheckout> {
    Ok(DodoCheckout {
        checkout_id: r.get(0)?,
        session_id: r.get(1)?,
        owner_kind: r.get(2)?,
        owner_id: r.get(3)?,
        plan: r.get(4)?,
        currency: r.get(5)?,
        amount: r.get(6)?,
        email_hash: r.get(7)?,
        status: r.get(8)?,
        sub_id: r.get(9)?,
        created_at: r.get(10)?,
    })
}

/// Price recorded with the subscription in `pro_sub_prices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DodoSubPrice {
    pub period: String,
    pub amount: i64,
    pub list_amount: i64,
    pub product_id: String,
    pub currency: String,
}

/// A Dodo subscription to create or update, along with who it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DodoSub {
    pub id: String,
    pub plan: String,
    pub email_hash: String,
    pub currency: String,
    pub customer_id: Option<String>,
    /// (`install` | `account`, id): linked when the subscription is first created/unlinked.
    pub owner: Option<(String, String)>,
    pub price: Option<DodoSubPrice>,
}

/// A Dodo payment recorded in `pro_payments`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DodoPay {
    pub payment_id: String,
    pub amount: i64,
    pub tax: i64,
    pub currency: String,
}

impl Db {
    pub fn add_dodo_checkout(&self, c: &DodoCheckout) -> rusqlite::Result<()> {
        let now = now_ms();
        self.c().execute(
            &format!(
                "INSERT INTO dodo_checkouts({CK_COLS}, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)"
            ),
            params![
                c.checkout_id,
                c.session_id,
                c.owner_kind,
                c.owner_id,
                c.plan,
                c.currency,
                c.amount,
                c.email_hash,
                c.status,
                c.sub_id,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn dodo_checkout(&self, checkout_id: &str) -> rusqlite::Result<Option<DodoCheckout>> {
        self.c()
            .query_row(&format!("SELECT {CK_COLS} FROM dodo_checkouts WHERE checkout_id = ?1"), [checkout_id], checkout)
            .optional()
    }

    /// `ready` Dodo checkouts for `owners` started since `since` (ms): a buyer may still pay one.
    pub fn open_dodo_checkouts(&self, owners: &[(String, String)], since: i64) -> rusqlite::Result<Vec<DodoCheckout>> {
        let c = self.c();
        let mut q = c.prepare(&format!(
            "SELECT {CK_COLS} FROM dodo_checkouts
             WHERE owner_kind = ?1 AND owner_id = ?2 AND status = 'ready' AND created_at >= ?3"
        ))?;
        let mut out = Vec::new();
        for (kind, id) in owners {
            out.extend(q.query_map(params![kind, id, since], checkout)?.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        Ok(out)
    }

    /// Marks any older `ready` Dodo checkouts for `owners` as `abandoned`.
    pub fn abandon_dodo_checkouts(&self, owners: &[(String, String)]) -> rusqlite::Result<usize> {
        let c = self.c();
        let now = now_ms();
        let mut count = 0;
        let mut q = c.prepare(
            "UPDATE dodo_checkouts SET status = 'abandoned', updated_at = ?3
             WHERE owner_kind = ?1 AND owner_id = ?2 AND status = 'ready'",
        )?;
        for (kind, id) in owners {
            count += q.execute(params![kind, id, now])?;
        }
        Ok(count)
    }

    /// Dodo subscriptions that were fully refunded/lost-dispute locally while still open in `pro_subs`.
    pub fn refunded_open_dodo_subs(&self) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        let open = super::access::OPEN.map(|s| format!("'{s}'")).join(", ");
        let mut q = c.prepare(&format!(
            "SELECT id FROM pro_subs WHERE gateway = 'dodo' AND refunded_at IS NOT NULL AND status IN ({open})"
        ))?;
        let rows = q.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// True if any non-refunded Dodo subscription has no locally recorded payment yet (for
    /// example, restored after a DB rebuild), so ambiguous refund/dispute webhooks still check it.
    pub fn has_paymentless_dodo_sub(&self) -> rusqlite::Result<bool> {
        self.c().query_row(
            "SELECT EXISTS(SELECT 1 FROM pro_subs s WHERE s.gateway = 'dodo' AND s.refunded_at IS NULL
                AND NOT EXISTS (SELECT 1 FROM pro_payments p WHERE p.sub_id = s.id))",
            [],
            |r| r.get(0),
        )
    }

    /// Inserts a Dodo payment if the relay doesn't already have it (`payment_id` deduped).
    pub fn add_dodo_payment(&self, sub: &str, p: &DodoPay) -> rusqlite::Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO pro_payments(payment_id, sub_id, amount, at, gateway, currency, tax)
             VALUES (?1, ?2, ?3, ?4, 'dodo', ?5, ?6)",
            params![p.payment_id, sub, p.amount, now_ms(), p.currency, p.tax],
        )?;
        Ok(())
    }

    /// Changes a Dodo subscription's plan (e.g., upgraded/downgraded via Dodo portal).
    pub fn set_dodo_sub_plan(&self, id: &str, plan: &str) -> rusqlite::Result<()> {
        self.c().execute(
            "UPDATE pro_subs SET plan = ?2 WHERE id = ?1 AND plan != ?2 AND gateway = 'dodo'",
            params![id, plan],
        )?;
        Ok(())
    }

    /// Atomically applies one Dodo subscription sync + optional payment + optional webhook event id:
    /// - inserts `billing_events` (returning `Applied::Duplicate` if already recorded),
    /// - inserts `pro_subs` if new (with `gateway = 'dodo'`), keeps `customer_id`,
    /// - links `install` or `account` if provided,
    /// - records `pro_sub_prices` if provided,
    /// - marks matching `dodo_checkouts` row `completed`,
    /// - inserts `pro_payments` if provided (`INSERT OR IGNORE`),
    /// - updates synced status/period/cancel flag via `write_sync`.
    pub fn dodo_settle(
        &self,
        event: Option<&str>,
        sub: &DodoSub,
        s: &Synced,
        pay: Option<&DodoPay>,
        checkout_id: Option<&str>,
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
            params![sub.id, sub.plan, sub.email_hash, s.status, now, GATEWAY_DODO, sub.customer_id, sub.currency],
        )?;
        tx.execute(
            "UPDATE pro_subs SET customer_id = COALESCE(customer_id, ?2) WHERE id = ?1",
            params![sub.id, sub.customer_id],
        )?;
        if let Some((kind, owner)) = &sub.owner {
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
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7)",
                params![sub.id, p.period, p.amount, p.list_amount, p.product_id, now, p.currency],
            )?;
        }
        if let Some(cid) = checkout_id {
            tx.execute(
                "UPDATE dodo_checkouts SET status = 'completed', sub_id = ?1, updated_at = ?3 WHERE checkout_id = ?2",
                params![sub.id, cid, now],
            )?;
        }
        if let Some(p) = pay {
            tx.execute(
                "INSERT OR IGNORE INTO pro_payments(payment_id, sub_id, amount, at, gateway, currency, tax)
                 VALUES (?1, ?2, ?3, ?4, 'dodo', ?5, ?6)",
                params![p.payment_id, sub.id, p.amount, now, p.currency, p.tax],
            )?;
        }
        write_sync(&tx, &sub.id, s, now)?;
        tx.commit()?;
        drop(c);
        self.pro_changed();
        Ok(Applied::Done)
    }
}
