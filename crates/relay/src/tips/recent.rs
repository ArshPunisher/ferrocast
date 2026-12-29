//! Pro "Recent tips" card on the tip page: the last few tips, with the name and message the
//! viewer typed (they already show on stream, and the page says so).
//!
//! `tip_recent(install_id, payment_hash, name, message, amount_minor, currency, at)` keeps at
//! most [`KEEP`] rows per install and none older than [`KEEP_MS`]; the hash is SHA-256 of
//! `install|provider|payment id`, as for goals, so a full refund or a dispute removes the tip.
//! Taking the page down (`delete_tip_config`) deletes them at once; an install without Pro shows none and its rows
//! age out.

use rusqlite::params;

use super::goal::{decimal_minor, digits, money, payment_hash, rescale};
use super::{Notice, clean_text, esc};
use crate::db::Db;
use crate::{AppState, now_ms};

/// Migration 21's table.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tip_recent (install_id TEXT NOT NULL, payment_hash TEXT NOT NULL, name TEXT NOT NULL, message TEXT NOT NULL, amount_minor INTEGER NOT NULL, currency TEXT NOT NULL, at INTEGER NOT NULL, PRIMARY KEY (install_id, payment_hash));
CREATE INDEX IF NOT EXISTS tip_recent_by_install ON tip_recent(install_id, at);
";

/// Tips shown (and kept) per page.
pub const KEEP: i64 = 5;
/// A tip leaves the page (and the database) after this long.
pub const KEEP_MS: i64 = 30 * 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentTip {
    pub name: String,
    pub message: String,
    pub amount_minor: i64,
    pub currency: String,
    pub at: i64,
}

impl Db {
    /// Adds a tip and drops the oldest past [`KEEP`]. A repeat of the same payment is ignored.
    fn add_recent_tip(&self, install: &str, hash: &str, t: &RecentTip) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO tip_recent(install_id, payment_hash, name, message, amount_minor, currency, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![install, hash, t.name, t.message, t.amount_minor, t.currency, t.at],
        )?;
        tx.execute(
            "DELETE FROM tip_recent WHERE install_id = ?1 AND payment_hash NOT IN
               (SELECT payment_hash FROM tip_recent WHERE install_id = ?1 ORDER BY at DESC, rowid DESC LIMIT ?2)",
            params![install, KEEP],
        )?;
        tx.commit()
    }

    fn remove_recent_tip(&self, install: &str, hash: &str) -> rusqlite::Result<bool> {
        Ok(self
            .c()
            .execute("DELETE FROM tip_recent WHERE install_id = ?1 AND payment_hash = ?2", params![install, hash])?
            > 0)
    }

    /// Newest first, at most [`KEEP`], none older than [`KEEP_MS`].
    pub fn recent_tips(&self, install: &str, now: i64) -> rusqlite::Result<Vec<RecentTip>> {
        let c = self.c();
        let mut q = c.prepare(
            "SELECT name, message, amount_minor, currency, at FROM tip_recent
             WHERE install_id = ?1 AND at >= ?2 ORDER BY at DESC, rowid DESC LIMIT ?3",
        )?;
        let rows = q.query_map(params![install, now - KEEP_MS, KEEP], |r| {
            Ok(RecentTip {
                name: r.get(0)?,
                message: r.get(1)?,
                amount_minor: r.get(2)?,
                currency: r.get(3)?,
                at: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    /// Every install's tips older than [`KEEP_MS`] go.
    pub(crate) fn prune_recent_tips(&self, now: i64) -> rusqlite::Result<usize> {
        self.c().execute("DELETE FROM tip_recent WHERE at < ?1", [now - KEEP_MS])
    }
}

/// Keeps a tip the relay just queued for the card, or removes a reversed one. Never fails the
/// webhook: the tip itself is already queued.
pub(super) fn record(st: &AppState, install: &str, n: &Notice<'_>, private: bool) {
    if let Err(e) = try_record(st, install, n, private) {
        tracing::warn!(error = %e, "couldn't update recent tips");
    }
}

fn try_record(st: &AppState, install: &str, n: &Notice<'_>, private: bool) -> rusqlite::Result<()> {
    let hash = payment_hash(install, n.provider, n.payment_id);
    if matches!(n.status, "refunded" | "disputed") {
        st.db.remove_recent_tip(install, &hash)?;
        return Ok(());
    }
    if n.status != "captured" || !super::install_is_pro(st, install) {
        return Ok(());
    }
    // The refund or dispute came first: this tip was taken back before it arrived.
    for undo in ["refunded", "disputed"] {
        if st.db.seen(&format!("tip:{install}:{}:{}:{undo}", n.provider, n.payment_id))? {
            return Ok(());
        }
    }
    let currency = n.currency.to_ascii_uppercase();
    let want = digits(&currency);
    let amount = match (n.amount_minor, n.digits, n.amount) {
        (Some(m), Some(d), _) => rescale(m, d, want),
        (_, _, Some(dec)) => decimal_minor(dec, want),
        _ => None,
    };
    let Some(amount_minor) = amount.filter(|a| *a > 0) else { return Ok(()) };
    let tip = RecentTip {
        name: clean_text(n.name, 40),
        message: if private { String::new() } else { clean_text(n.message, 140) },
        amount_minor,
        currency,
        at: now_ms(),
    };
    st.db.add_recent_tip(install, &hash, &tip)
}

/// "just now", "5 min ago", "3 hr ago", "Yesterday", "4 days ago".
pub(crate) fn ago(at: i64, now: i64) -> String {
    let s = (now - at).max(0) / 1000;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86_400 => format!("{} hr ago", s / 3600),
        86_400..172_800 => "Yesterday".into(),
        _ => format!("{} days ago", s / 86_400),
    }
}

/// The card, or nothing when there are no tips to show.
pub(super) fn card(st: &AppState, install: &str) -> String {
    let now = now_ms();
    let tips = match st.db.recent_tips(install, now) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "couldn't read recent tips");
            return String::new();
        }
    };
    if tips.is_empty() {
        return String::new();
    }
    let mut rows = String::new();
    for t in &tips {
        let name = if t.name.is_empty() { "Someone" } else { &t.name };
        let initial: String = name.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_default();
        let message = if t.message.is_empty() { String::new() } else { format!("<p>{}</p>", esc(&t.message)) };
        rows.push_str(&format!(
            "<li><span class=av aria-hidden=\"true\">{}</span><div class=tx><b>{}</b>{message}</div>\
             <div class=amt><b class=num>{}</b><small>{}</small></div></li>",
            esc(&initial),
            esc(name),
            esc(&money(t.amount_minor, &t.currency)),
            ago(t.at, now),
        ));
    }
    format!("<div class=\"card recent rise d3\"><h2>Recent tips</h2><ul>{rows}</ul></div>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("relay.db")).unwrap();
        (dir, db)
    }

    fn tip(name: &str, at: i64) -> RecentTip {
        RecentTip { name: name.into(), message: String::new(), amount_minor: 50_000, currency: "INR".into(), at }
    }

    #[test]
    fn keeps_the_newest_five_and_ignores_repeats() {
        let (_dir, db) = db();
        for i in 0..7 {
            db.add_recent_tip("i1", &format!("h{i}"), &tip(&format!("v{i}"), 1_000 + i)).unwrap();
        }
        db.add_recent_tip("i1", "h6", &tip("again", 9_999)).unwrap();
        let got: Vec<_> = db.recent_tips("i1", 2_000).unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(got, ["v6", "v5", "v4", "v3", "v2"]);
        assert!(db.recent_tips("i2", 2_000).unwrap().is_empty());
    }

    #[test]
    fn refunds_old_tips_and_page_removal_take_tips_off() {
        let (_dir, db) = db();
        db.add_recent_tip("i1", "a", &tip("old", 0)).unwrap();
        db.add_recent_tip("i1", "b", &tip("new", KEEP_MS)).unwrap();
        db.add_recent_tip("i1", "c", &tip("refunded", KEEP_MS)).unwrap();
        assert!(db.remove_recent_tip("i1", "c").unwrap());
        let now = KEEP_MS + 1;
        let names: Vec<_> = db.recent_tips("i1", now).unwrap().into_iter().map(|t| t.name).collect();
        assert_eq!(names, ["new"]);
        assert_eq!(db.prune_recent_tips(now).unwrap(), 1);
    }

    #[test]
    fn ago_reads_plainly() {
        let m = 60_000;
        assert_eq!(ago(0, 30_000), "just now");
        assert_eq!(ago(0, 5 * m), "5 min ago");
        assert_eq!(ago(0, 180 * m), "3 hr ago");
        assert_eq!(ago(0, 30 * 60 * m), "Yesterday");
        assert_eq!(ago(0, 4 * 24 * 60 * m), "4 days ago");
    }
}
