//! Pro's tables in the relay database. Minimal by design (R-51): the Razorpay
//! subscription id, plan, status and period end; a hash of the email given at checkout
//! (only to let the same person move Pro to a new install); which installs share it; the
//! payment ids and amounts of its charges (to tell a full refund); handled webhook ids.
//! Never a card, UPI id, name, phone or the email itself.

use rusqlite::{OptionalExtension, params};

use super::access::SubState;
use crate::db::Db;
use crate::now_ms;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pro_subs (id TEXT PRIMARY KEY, plan TEXT NOT NULL, email_hash TEXT NOT NULL, status TEXT NOT NULL, current_end INTEGER, cancel_at_end INTEGER NOT NULL DEFAULT 0, refunded_at INTEGER, created_at INTEGER NOT NULL, synced_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS pro_installs (install_id TEXT PRIMARY KEY REFERENCES installs(id) ON DELETE CASCADE, sub_id TEXT NOT NULL REFERENCES pro_subs(id), linked_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS pro_installs_sub ON pro_installs(sub_id, linked_at);
CREATE TABLE IF NOT EXISTS pro_payments (payment_id TEXT PRIMARY KEY, sub_id TEXT NOT NULL REFERENCES pro_subs(id), amount INTEGER NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS billing_events (event_id TEXT PRIMARY KEY, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS pro_manage (token_hash TEXT PRIMARY KEY, sub_id TEXT NOT NULL REFERENCES pro_subs(id), expires_at INTEGER NOT NULL);
";

/// Every subscription an install was ever linked to (`pro_installs` keeps only the current
/// one), so a new subscription bought from the same install can take over a lapsed one's data
/// within the keep window (`carry`). Filled from `pro_installs` when it's created.
pub(crate) const SCHEMA_LINKS: &str = "
CREATE TABLE IF NOT EXISTS pro_install_subs (install_id TEXT NOT NULL, sub_id TEXT NOT NULL, linked_at INTEGER NOT NULL, PRIMARY KEY (install_id, sub_id)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS pro_install_subs_sub ON pro_install_subs(sub_id);
INSERT OR IGNORE INTO pro_install_subs(install_id, sub_id, linked_at) SELECT install_id, sub_id, linked_at FROM pro_installs;
";

/// Migration 19: Paddle Billing for buyers outside India (docs/API.md §8). Strictly additive: an
/// older relay ignores the new columns and tables, and every existing query names its columns.
/// Existing rows are Razorpay's (`gateway` defaults to it) except test grants (`comp_…`).
///
/// Rolling back to a relay from before this migration is safe for Razorpay's rows once
/// [`ROLLBACK_PADDLE_SQL`] has been run first. An old relay doesn't read the new columns, so:
/// - USD rows in `pro_prices` would be read as INR list prices;
/// - a sale for USD only (`currencies` without INR) still stores its percentage in
///   `pro_sales.discounts`, and the old relay would apply that percentage to INR checkouts.
///
/// This is only for a rollback before any Paddle sale. After one, `pro_subs` and `pro_payments`
/// hold `gateway = 'paddle'` rows, which an old relay would read as Razorpay's and look up at
/// Razorpay by their `sub_…` and `txn_…` ids. Roll forward instead.
///
/// The two statements run in one transaction, so a failure in the second leaves the first undone.
/// The SQL deletes the USD price rows and stops (never deletes, so history stays) every sale that
/// doesn't cover INR. Sales that cover INR, alone or with USD, keep running in rupees; their
/// dollar-only settings (`prices_by_currency`) are simply not read.
// Run by hand on the server (and by the test that keeps it correct), never by the relay itself.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ROLLBACK_PADDLE_SQL: &str = r#"
BEGIN IMMEDIATE;
DELETE FROM pro_prices WHERE currency <> 'INR';
UPDATE pro_sales SET stopped_at = CAST(strftime('%s', 'now') AS INTEGER) * 1000, updated_by = 'rollback'
 WHERE stopped_at IS NULL AND currencies NOT LIKE '%"INR"%';
COMMIT;
"#;

pub(crate) const SCHEMA_PADDLE: &str = r#"
ALTER TABLE pro_subs ADD COLUMN gateway TEXT NOT NULL DEFAULT 'razorpay';
ALTER TABLE pro_subs ADD COLUMN customer_id TEXT;
ALTER TABLE pro_subs ADD COLUMN currency TEXT NOT NULL DEFAULT 'INR';
UPDATE pro_subs SET gateway = 'comp' WHERE id LIKE 'comp\_%' ESCAPE '\';
ALTER TABLE pro_payments ADD COLUMN gateway TEXT NOT NULL DEFAULT 'razorpay';
ALTER TABLE pro_payments ADD COLUMN currency TEXT NOT NULL DEFAULT 'INR';
ALTER TABLE pro_payments ADD COLUMN tax INTEGER NOT NULL DEFAULT 0;
ALTER TABLE pro_prices ADD COLUMN currency TEXT NOT NULL DEFAULT 'INR';
CREATE INDEX IF NOT EXISTS pro_prices_period_cur ON pro_prices(period, currency, created_at);
ALTER TABLE pro_sub_prices ADD COLUMN currency TEXT NOT NULL DEFAULT 'INR';
ALTER TABLE pro_sales ADD COLUMN currencies TEXT NOT NULL DEFAULT '["INR"]';
ALTER TABLE pro_sales ADD COLUMN prices_by_currency TEXT NOT NULL DEFAULT '{}';
CREATE TABLE IF NOT EXISTS pro_paddle_prices (period TEXT NOT NULL, currency TEXT NOT NULL, amount INTEGER NOT NULL, price_id TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (period, currency, amount)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS paddle_checkouts (txn_id TEXT PRIMARY KEY, owner_kind TEXT NOT NULL, owner_id TEXT NOT NULL, plan TEXT NOT NULL, currency TEXT NOT NULL, amount INTEGER NOT NULL, list_amount INTEGER NOT NULL, price_id TEXT NOT NULL, email_hash TEXT NOT NULL, code TEXT, sale_id TEXT, status TEXT NOT NULL, sub_id TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS paddle_checkouts_owner ON paddle_checkouts(owner_kind, owner_id, created_at);
"#;

/// Installs that can share one subscription (a streaming PC, a laptop, a spare).
pub const MAX_INSTALLS: i64 = 3;
/// Handled webhook ids are kept this long (Razorpay retries for about a day).
pub const EVENT_KEEP_MS: i64 = 30 * 86_400_000;

pub const GATEWAY_RAZORPAY: &str = "razorpay";
pub const GATEWAY_PADDLE: &str = "paddle";
pub const GATEWAY_DODO: &str = "dodo";
pub const GATEWAY_COMP: &str = "comp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubRow {
    pub id: String,
    pub plan: String,
    pub email_hash: String,
    pub status: String,
    pub current_end: Option<i64>,
    pub cancel_at_end: bool,
    pub refunded_at: Option<i64>,
    pub synced_at: i64,
    /// `razorpay`, `paddle`, `dodo` or `comp`. Never tell them apart by the id: all three
    /// gateways' subscription ids start with `sub_`.
    pub gateway: String,
    /// Paddle's or Dodo's customer id, for its billing portal.
    pub customer_id: Option<String>,
    /// What the subscription is billed in (`INR`, `USD`).
    pub currency: String,
}

impl SubRow {
    pub fn is_paddle(&self) -> bool {
        self.gateway == GATEWAY_PADDLE
    }

    pub fn is_dodo(&self) -> bool {
        self.gateway == GATEWAY_DODO
    }

    pub fn access(&self) -> SubState {
        SubState {
            status: self.status.clone(),
            current_end: self.current_end,
            cancel_at_end: self.cancel_at_end,
            refunded: self.refunded_at.is_some(),
        }
    }

    /// When this subscription stopped granting Pro (ms), for the "kept 30 days after Pro
    /// ended" rules: the end of its access; a refund's moment; for one that lost access
    /// without an end (`halted`, `paused`) the paid period plus the late-renewal grace, the
    /// longest a renewal being retried could have kept it. Never the last sync time: the daily
    /// re-check syncs halted subscriptions every day, which would keep their data forever.
    /// Only a subscription that was never charged (no period) falls back to that.
    pub fn stopped_at(&self) -> i64 {
        super::access::access_until(&self.access())
            .or(self.refunded_at)
            .or(self.current_end.map(|end| end.saturating_add(super::access::GRACE_MS)))
            .unwrap_or(self.synced_at)
    }
}

/// Razorpay's view of a subscription, as the relay copies it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Synced {
    pub status: String,
    pub current_end: Option<i64>,
    /// `Some` when this change says it (a cancel request); `None` keeps the stored flag.
    pub cancel_at_end: Option<bool>,
}

/// How applying a webhook went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// This event id was handled before; nothing changed.
    Duplicate,
}

pub(crate) const COLS: &str =
    "id, plan, email_hash, status, current_end, cancel_at_end, refunded_at, synced_at, gateway, customer_id, currency";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SubRow> {
    Ok(SubRow {
        id: r.get(0)?,
        plan: r.get(1)?,
        email_hash: r.get(2)?,
        status: r.get(3)?,
        current_end: r.get(4)?,
        cancel_at_end: r.get::<_, i64>(5)? != 0,
        refunded_at: r.get(6)?,
        synced_at: r.get(7)?,
        gateway: r.get(8)?,
        customer_id: r.get(9)?,
        currency: r.get(10)?,
    })
}

/// Links `install` to `sub` (moving it off any other), keeping at most [`MAX_INSTALLS`]:
/// the ones linked longest ago drop off first. The link is also kept in `pro_install_subs`.
pub(crate) fn link(tx: &rusqlite::Transaction<'_>, install: &str, sub: &str, now: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO pro_install_subs(install_id, sub_id, linked_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(install_id, sub_id) DO UPDATE SET linked_at = excluded.linked_at",
        params![install, sub, now],
    )?;
    tx.execute(
        "INSERT INTO pro_installs(install_id, sub_id, linked_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(install_id) DO UPDATE SET sub_id = excluded.sub_id, linked_at = excluded.linked_at",
        params![install, sub, now],
    )?;
    tx.execute(
        "DELETE FROM pro_installs WHERE sub_id = ?1 AND install_id NOT IN
           (SELECT install_id FROM pro_installs WHERE sub_id = ?1 ORDER BY linked_at DESC, install_id LIMIT ?2)",
        params![sub, MAX_INSTALLS],
    )?;
    Ok(())
}

pub(crate) fn write_sync(tx: &rusqlite::Transaction<'_>, id: &str, s: &Synced, now: i64) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE pro_subs SET status = ?2, current_end = COALESCE(?3, current_end),
           cancel_at_end = COALESCE(?4, cancel_at_end), synced_at = ?5 WHERE id = ?1",
        params![id, s.status, s.current_end, s.cancel_at_end.map(i64::from), now],
    )?;
    Ok(())
}

impl Db {
    /// A new checkout: the subscription Razorpay just made, linked to the install that
    /// asked for it.
    pub fn add_pro_sub(
        &self,
        id: &str,
        plan: &str,
        email_hash: &str,
        status: &str,
        install: &str,
    ) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        tx.execute(
            "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(id) DO NOTHING",
            params![id, plan, email_hash, status, now],
        )?;
        link(&tx, install, id, now)?;
        tx.commit()
    }

    /// A checkout made on the web for an account: no install is linked yet.
    pub(crate) fn add_pro_sub_unlinked(
        &self,
        id: &str,
        plan: &str,
        email_hash: &str,
        status: &str,
    ) -> rusqlite::Result<()> {
        self.c().execute(
            "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)
             ON CONFLICT(id) DO NOTHING",
            params![id, plan, email_hash, status, now_ms()],
        )?;
        Ok(())
    }

    pub fn pro_sub(&self, id: &str) -> rusqlite::Result<Option<SubRow>> {
        self.c().query_row(&format!("SELECT {COLS} FROM pro_subs WHERE id = ?1"), [id], row).optional()
    }

    /// The subscription that gives this install Pro: its own (as before accounts) while that
    /// grants Pro, else its signed-in account's when that does (docs/ACCOUNTS.md §6), else its
    /// own (lapsed, unpaid) or none. An install that never signs in gets exactly its own.
    pub fn pro_sub_for_install(&self, install: &str) -> rusqlite::Result<Option<SubRow>> {
        let own = self.own_pro_sub(install)?;
        let now = now_ms();
        if own.as_ref().is_some_and(|s| super::access::is_pro(&s.access(), now)) {
            return Ok(own);
        }
        if let Some(acct) = self.account_for_install(install, now)?
            && let Some(s) = self.account_sub(&acct, now)?
            && super::access::is_pro(&s.access(), now)
        {
            return Ok(Some(s));
        }
        Ok(own)
    }

    /// The install's own subscription (`pro_installs`), accounts left out.
    pub fn own_pro_sub(&self, install: &str) -> rusqlite::Result<Option<SubRow>> {
        self.c()
            .query_row(
                &format!(
                    "SELECT {COLS} FROM pro_subs WHERE id = (SELECT sub_id FROM pro_installs WHERE install_id = ?1)"
                ),
                [install],
                row,
            )
            .optional()
    }

    /// Moves `install` onto `sub` (restoring Pro on a new install).
    pub fn link_pro_install(&self, install: &str, sub: &str) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        link(&tx, install, sub, now_ms())?;
        tx.commit()?;
        drop(c);
        self.pro_changed();
        Ok(())
    }

    pub fn pro_installs(&self, sub: &str) -> rusqlite::Result<i64> {
        self.c().query_row("SELECT COUNT(*) FROM pro_installs WHERE sub_id = ?1", [sub], |r| r.get(0))
    }

    /// Razorpay checkouts let go unconfirmed, made since `since` (ms), for the daily re-check.
    pub fn released_rzp_subs_since(&self, since: i64) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        let mut q = c.prepare(
            "SELECT id FROM pro_subs WHERE status = 'released' AND gateway = 'razorpay' AND created_at >= ?1",
        )?;
        let rows = q.query_map([since], |r| r.get(0))?;
        rows.collect()
    }

    /// Lets go of an unpaid Razorpay checkout nobody could ask about: `created` → `released`, and
    /// only if it is still `created` (a payment recorded meanwhile stays). It no longer blocks
    /// anything, but Razorpay never said it was cancelled, so the daily re-check keeps asking
    /// about it ([`Db::released_rzp_subs_since`]). `true` if it changed.
    pub fn release_unpaid_rzp_sub(&self, id: &str) -> rusqlite::Result<bool> {
        Ok(self.c().execute(
            "UPDATE pro_subs SET status = 'released', synced_at = ?2
              WHERE id = ?1 AND status = 'created' AND gateway = 'razorpay'",
            params![id, now_ms()],
        )? > 0)
    }

    /// Copies Razorpay's view. With an event id, records it in the same transaction, so a
    /// failure leaves the event unrecorded for Razorpay's retry, and a second delivery of
    /// the same event changes nothing.
    pub fn sync_pro_sub(&self, event: Option<&str>, id: &str, s: &Synced) -> rusqlite::Result<Applied> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        if let Some(e) = event
            && tx.execute("INSERT OR IGNORE INTO billing_events(event_id, at) VALUES (?1, ?2)", params![e, now])? == 0
        {
            return Ok(Applied::Duplicate);
        }
        write_sync(&tx, id, s, now)?;
        tx.commit()?;
        drop(c);
        self.pro_changed();
        Ok(Applied::Done)
    }

    /// A charge: its payment id and amount (so a later refund can be matched), plus the
    /// subscription's new state, all with the event id.
    pub fn record_pro_charge(
        &self,
        event: &str,
        id: &str,
        payment: Option<(&str, i64)>,
        s: &Synced,
    ) -> rusqlite::Result<Applied> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        if tx.execute("INSERT OR IGNORE INTO billing_events(event_id, at) VALUES (?1, ?2)", params![event, now])? == 0 {
            return Ok(Applied::Duplicate);
        }
        if let Some((pay, amount)) = payment {
            tx.execute(
                "INSERT OR IGNORE INTO pro_payments(payment_id, sub_id, amount, at) VALUES (?1, ?2, ?3, ?4)",
                params![pay, id, amount, now],
            )?;
        }
        write_sync(&tx, id, s, now)?;
        tx.commit()?;
        drop(c);
        self.pro_changed();
        Ok(Applied::Done)
    }

    /// The subscription and amount of one of Pro's payments.
    pub fn pro_payment(&self, payment: &str) -> rusqlite::Result<Option<(String, i64)>> {
        self.c()
            .query_row("SELECT sub_id, amount FROM pro_payments WHERE payment_id = ?1", [payment], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
    }

    /// A full refund: Pro ends now, whatever Razorpay's status says.
    pub fn refund_pro_sub(&self, event: Option<&str>, id: &str, s: Option<&Synced>) -> rusqlite::Result<Applied> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        if let Some(e) = event
            && tx.execute("INSERT OR IGNORE INTO billing_events(event_id, at) VALUES (?1, ?2)", params![e, now])? == 0
        {
            return Ok(Applied::Duplicate);
        }
        tx.execute("UPDATE pro_subs SET refunded_at = COALESCE(refunded_at, ?2) WHERE id = ?1", params![id, now])?;
        if let Some(s) = s {
            write_sync(&tx, id, s, now)?;
        }
        tx.commit()?;
        Ok(Applied::Done)
    }

    /// Records an event that needs no change (not ours, or nothing to do), so a retry
    /// is answered at once. `true` if it wasn't recorded before.
    pub fn note_billing_event(&self, event: &str) -> rusqlite::Result<bool> {
        Ok(self
            .c()
            .execute("INSERT OR IGNORE INTO billing_events(event_id, at) VALUES (?1, ?2)", params![event, now_ms()])?
            > 0)
    }

    pub fn billing_event_seen(&self, event: &str) -> rusqlite::Result<bool> {
        Ok(self
            .c()
            .query_row("SELECT 1 FROM billing_events WHERE event_id = ?1", [event], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// A manage-page link for one subscription.
    pub fn put_pro_manage(&self, token_hash: &str, sub: &str, expires_at: i64) -> rusqlite::Result<()> {
        self.c().execute(
            "INSERT INTO pro_manage(token_hash, sub_id, expires_at) VALUES (?1, ?2, ?3)",
            params![token_hash, sub, expires_at],
        )?;
        Ok(())
    }

    /// The subscription a manage-page link opens, while it's valid.
    pub fn pro_manage(&self, token_hash: &str) -> rusqlite::Result<Option<String>> {
        self.c()
            .query_row(
                "SELECT sub_id FROM pro_manage WHERE token_hash = ?1 AND expires_at > ?2",
                params![token_hash, now_ms()],
                |r| r.get(0),
            )
            .optional()
    }

    /// Subscriptions that aren't finished, for the daily re-check with Razorpay.
    pub fn open_pro_subs(&self) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare(
            "SELECT id FROM pro_subs WHERE status IN ('created','authenticated','active','pending','past_due','halted','paused')
               AND refunded_at IS NULL AND id NOT LIKE 'comp\\_%' ESCAPE '\\'",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    /// Recent Razorpay payments, for the daily refund re-check (a refund whose webhooks were
    /// all lost still ends Pro).
    pub fn recent_pro_payments(&self, since: i64) -> rusqlite::Result<Vec<String>> {
        self.recent_pro_payments_of(since, GATEWAY_RAZORPAY)
    }

    /// The same for one gateway's payments (Paddle: transaction ids).
    pub fn recent_pro_payments_of(&self, since: i64, gateway: &str) -> rusqlite::Result<Vec<String>> {
        let c = self.c();
        let mut st = c.prepare("SELECT payment_id FROM pro_payments WHERE at >= ?1 AND gateway = ?2")?;
        let rows = st.query_map(params![since, gateway], |r| r.get(0))?;
        rows.collect()
    }

    /// Razorpay's refunds on one of Pro's payments, as last read: (refund id, amount, status, at ms).
    pub fn put_refunds(&self, payment: &str, refunds: &[(String, i64, String, i64)]) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        for (id, amount, status, at) in refunds {
            tx.execute(
                "INSERT INTO pro_refunds(refund_id, payment_id, amount, status, at) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(refund_id) DO UPDATE SET amount = excluded.amount, status = excluded.status",
                params![id, payment, amount, status, at],
            )?;
        }
        tx.commit()
    }

    pub(crate) fn prune_billing(&self) -> rusqlite::Result<()> {
        let now = now_ms();
        let c = self.c();
        c.execute("DELETE FROM billing_events WHERE at < ?1", [now - EVENT_KEEP_MS])?;
        c.execute("DELETE FROM pro_manage WHERE expires_at < ?1", [now])?;
        // Paddle checkouts nobody paid for (never linked to a subscription).
        c.execute(
            "DELETE FROM paddle_checkouts WHERE status NOT IN ('completed', 'released') AND sub_id IS NULL
               AND created_at < ?1",
            [now - 7 * 86_400_000],
        )?;
        // Ones let go without Paddle confirming them canceled are kept as long as the daily
        // re-check looks for a late payment on them.
        c.execute(
            "DELETE FROM paddle_checkouts WHERE status = 'released' AND sub_id IS NULL AND created_at < ?1",
            [now - super::paddle_flow::PAYMENT_RECHECK_MS],
        )?;
        // Dodo checkouts nobody paid for (never linked to a subscription).
        c.execute(
            "DELETE FROM dodo_checkouts WHERE status != 'completed' AND sub_id IS NULL AND created_at < ?1",
            [now - 7 * 86_400_000],
        )?;
        // Link history for installs or subscriptions that are gone.
        c.execute(
            "DELETE FROM pro_install_subs WHERE install_id NOT IN (SELECT id FROM installs)
               OR sub_id NOT IN (SELECT id FROM pro_subs)",
            [],
        )?;
        // Checkouts nobody paid for (Razorpay expires them after `expire_by`).
        c.execute(
            "DELETE FROM pro_installs WHERE sub_id IN (SELECT id FROM pro_subs WHERE status = 'created' AND created_at < ?1)",
            [now - 7 * 86_400_000],
        )?;
        c.execute(
            "DELETE FROM pro_subs WHERE status = 'created' AND created_at < ?1
               AND id NOT IN (SELECT sub_id FROM pro_payments) AND id NOT IN (SELECT sub_id FROM pro_manage)",
            [now - 7 * 86_400_000],
        )?;
        Ok(())
    }
}
