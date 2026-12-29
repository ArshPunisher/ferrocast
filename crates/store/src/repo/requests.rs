//! Paid Menu requests kept on the PC: open/done workflow, out-of-order & partial refunds,
//! and 90-day cleanup after done.

use ferrocast_core::money::Money;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::Store;
use crate::error::Result;

/// Finished requests are pruned 90 days after being marked done; open requests stay forever.
pub const RETENTION_DAYS: i64 = 90;
pub const RETENTION_MS: i64 = RETENTION_DAYS * 86_400_000;

/// Soft storage cap per text field so a single malformed notice cannot bloat the database,
/// while still holding full 10,000-character messages without truncation.
const MAX_STORED_TEXT_CHARS: usize = 20_000;

/// One Paid Menu (or private-coded tip) request row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TipRequest {
    pub provider: String,
    pub payment_id: String,
    pub code: String,
    pub kind: String,
    pub title: String,
    pub price: i64,
    pub currency: String,
    pub paid: i64,
    pub viewer: String,
    pub message: String,
    pub state: String,
    pub refund_state: String,
    pub refunded: i64,
    pub created_at: i64,
    pub done_at: Option<i64>,
}

/// Fields for recording a captured payment in `requests`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTipRequest<'a> {
    pub provider: &'a str,
    pub payment_id: &'a str,
    pub code: &'a str,
    pub kind: &'a str,
    pub title: &'a str,
    pub price: i64,
    pub currency: &'a str,
    pub paid: i64,
    pub viewer: &'a str,
    pub message: &'a str,
    pub done_immediately: bool,
    pub created_at: i64,
}

/// One refund, partial refund, or dispute notice to apply (or retain if payment arrives later).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReversalInput<'a> {
    pub provider: &'a str,
    pub payment_id: &'a str,
    pub event_key: &'a str,
    pub kind: &'a str,
    pub amount_minor: Option<i64>,
    pub total_refunded_minor: Option<i64>,
    pub digits: Option<u32>,
    pub currency: &'a str,
    pub at: i64,
}

/// Result of ingesting a captured request or reversal notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestOutcome {
    pub changed: bool,
    pub open_count: i64,
}

/// A cursor page of requests plus the total number of open requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequestsPage {
    pub requests: Vec<TipRequest>,
    pub next_cursor: Option<String>,
    pub open_count: i64,
}

/// Decoded pagination keyset position (`(state_rank, created_at, provider, payment_id)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub state_rank: i64,
    pub created_at: i64,
    pub provider: String,
    pub payment_id: String,
}

fn cap_chars(s: &str) -> String {
    if s.chars().count() <= MAX_STORED_TEXT_CHARS {
        s.to_string()
    } else {
        s.chars().take(MAX_STORED_TEXT_CHARS).collect()
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[h, l] in bytes.as_chunks::<2>().0 {
        let hi = (h as char).to_digit(16)?;
        let lo = (l as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Encodes a row's sort position into an opaque, URL-safe keyset cursor.
pub fn encode_cursor(row: &TipRequest) -> String {
    let rank = if row.state == "open" { 0 } else { 1 };
    format!(
        "{}:{}:{}:{}",
        rank,
        row.created_at,
        hex_encode(row.provider.as_bytes()),
        hex_encode(row.payment_id.as_bytes())
    )
}

/// Parses a cursor produced by [`encode_cursor`], rejecting malformed values.
pub fn decode_cursor(raw: &str) -> Option<Cursor> {
    let mut parts = raw.split(':');
    let rank = match parts.next()? {
        "0" => 0,
        "1" => 1,
        _ => return None,
    };
    let created_at: i64 = parts.next()?.parse().ok()?;
    let provider_bytes = hex_decode(parts.next()?)?;
    let payment_bytes = hex_decode(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let provider = String::from_utf8(provider_bytes).ok().filter(|s| !s.is_empty())?;
    let payment_id = String::from_utf8(payment_bytes).ok().filter(|s| !s.is_empty())?;
    Some(Cursor { state_rank: rank, created_at, provider, payment_id })
}

fn normalize_minor(raw: i64, digits: Option<u32>, currency: &str) -> i64 {
    if raw < 0 {
        return 0;
    }
    if let Some(d) = digits
        && !currency.is_empty()
        && let Ok(m) = Money::from_scaled(raw, d, currency)
    {
        return m.minor;
    }
    raw
}

fn open_count_conn(conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM requests WHERE state = 'open'", [], |r| r.get(0))
}

fn recompute_refunds(
    conn: &rusqlite::Connection,
    provider: &str,
    payment_id: &str,
    paid: i64,
    req_currency: &str,
) -> rusqlite::Result<(&'static str, i64)> {
    let mut st = conn.prepare(
        "SELECT kind, amount_minor, total_refunded_minor, digits, currency
         FROM request_refund_events
         WHERE provider = ?1 AND payment_id = ?2
         ORDER BY rowid ASC",
    )?;
    let rows = st.query_map(params![provider, payment_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, String>(4)?,
        ))
    })?;

    let mut partial_total: i64 = 0;
    let mut has_partial = false;
    let mut has_refunded = false;
    let mut has_disputed = false;

    for row in rows {
        let (kind, amt, total, digits, cur) = row?;
        match kind.as_str() {
            "partial" => {
                has_partial = true;
                let eff_cur = if cur.is_empty() { req_currency } else { cur.as_str() };
                let dig_u = digits.and_then(|d| u32::try_from(d).ok());
                if let Some(t) = total.filter(|&v| v > 0) {
                    partial_total = partial_total.max(normalize_minor(t, dig_u, eff_cur));
                } else if let Some(a) = amt.filter(|&v| v > 0) {
                    partial_total = partial_total.saturating_add(normalize_minor(a, dig_u, eff_cur));
                }
            }
            "refunded" => has_refunded = true,
            "disputed" => has_disputed = true,
            _ => {}
        }
    }

    let out = if has_disputed {
        let amt = if has_refunded {
            paid.max(partial_total)
        } else if has_partial {
            partial_total
        } else {
            0
        };
        ("disputed", amt)
    } else if has_refunded {
        ("refunded", paid.max(partial_total))
    } else if has_partial {
        ("partial", partial_total)
    } else {
        ("none", 0)
    };
    Ok(out)
}

fn row_to_request(r: &rusqlite::Row<'_>) -> rusqlite::Result<TipRequest> {
    Ok(TipRequest {
        provider: r.get(0)?,
        payment_id: r.get(1)?,
        code: r.get(2)?,
        kind: r.get(3)?,
        title: r.get(4)?,
        price: r.get(5)?,
        currency: r.get(6)?,
        paid: r.get(7)?,
        viewer: r.get(8)?,
        message: r.get(9)?,
        state: r.get(10)?,
        refund_state: r.get(11)?,
        refunded: r.get(12)?,
        created_at: r.get(13)?,
        done_at: r.get(14)?,
    })
}

/// Inserts a newly captured request idempotently. A duplicate `(provider, payment_id)` leaves
/// existing state and refund fields intact. Applies any out-of-order refunds or disputes that
/// arrived before this payment notice.
pub fn insert_captured(store: &Store, req: &NewTipRequest<'_>) -> Result<IngestOutcome> {
    let state = if req.done_immediately { "done" } else { "open" };
    let done_at = req.done_immediately.then_some(req.created_at);
    let viewer = cap_chars(req.viewer);
    let message = cap_chars(req.message);
    let title = cap_chars(req.title);

    store.write(|tx| {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO requests
             (provider, payment_id, code, kind, title, price, currency, paid, viewer, message,
              state, refund_state, refunded, created_at, done_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'none', 0, ?12, ?13)",
            params![
                req.provider,
                req.payment_id,
                req.code,
                req.kind,
                title,
                req.price.max(0),
                req.currency,
                req.paid.max(0),
                viewer,
                message,
                state,
                req.created_at,
                done_at,
            ],
        )?;
        if inserted == 0 {
            return Ok(IngestOutcome { changed: false, open_count: open_count_conn(tx)? });
        }

        let (refund_state, refunded) =
            recompute_refunds(tx, req.provider, req.payment_id, req.paid.max(0), req.currency)?;
        if refund_state != "none" || refunded != 0 {
            tx.execute(
                "UPDATE requests SET refund_state = ?1, refunded = ?2
                 WHERE provider = ?3 AND payment_id = ?4",
                params![refund_state, refunded, req.provider, req.payment_id],
            )?;
        }

        Ok(IngestOutcome { changed: true, open_count: open_count_conn(tx)? })
    })
}

/// Records a refund, partial refund, or dispute notice. Stores it in `request_refund_events`
/// even if the payment has not arrived yet (or is for a plain tip). Only returns `changed: true`
/// when an existing row in `requests` actually changed.
pub fn record_reversal(store: &Store, rev: &ReversalInput<'_>) -> Result<IngestOutcome> {
    if !matches!(rev.kind, "partial" | "refunded" | "disputed") {
        let open_count = store.read(|c| Ok(open_count_conn(c)?))?;
        return Ok(IngestOutcome { changed: false, open_count });
    }
    store.write(|tx| {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO request_refund_events
             (provider, payment_id, event_key, kind, amount_minor, total_refunded_minor, digits, currency, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rev.provider,
                rev.payment_id,
                rev.event_key,
                rev.kind,
                rev.amount_minor,
                rev.total_refunded_minor,
                rev.digits.map(i64::from),
                rev.currency,
                rev.at,
            ],
        )?;
        if inserted == 0 {
            return Ok(IngestOutcome { changed: false, open_count: open_count_conn(tx)? });
        }

        let existing: Option<(i64, String, String, i64)> = tx
            .query_row(
                "SELECT paid, currency, refund_state, refunded
                 FROM requests WHERE provider = ?1 AND payment_id = ?2",
                params![rev.provider, rev.payment_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((paid, req_cur, prev_rs, prev_amt)) = existing else {
            return Ok(IngestOutcome { changed: false, open_count: open_count_conn(tx)? });
        };

        let (next_rs, next_amt) = recompute_refunds(tx, rev.provider, rev.payment_id, paid, &req_cur)?;
        let changed = next_rs != prev_rs || next_amt != prev_amt;
        if changed {
            tx.execute(
                "UPDATE requests SET refund_state = ?1, refunded = ?2
                 WHERE provider = ?3 AND payment_id = ?4",
                params![next_rs, next_amt, rev.provider, rev.payment_id],
            )?;
        }
        Ok(IngestOutcome { changed, open_count: open_count_conn(tx)? })
    })
}

/// Fetches a single request by `(provider, payment_id)`.
pub fn get(store: &Store, provider: &str, payment_id: &str) -> Result<Option<TipRequest>> {
    store.read(|c| {
        Ok(c.query_row(
            "SELECT provider, payment_id, code, kind, title, price, currency, paid, viewer, message,
                    state, refund_state, refunded, created_at, done_at
             FROM requests WHERE provider = ?1 AND payment_id = ?2",
            params![provider, payment_id],
            row_to_request,
        )
        .optional()?)
    })
}

/// Marks a request `"done"` (`done_at = now` if it wasn't already done) or `"open"`
/// (`done_at = NULL`). Returns `None` when no row matches `(provider, payment_id)`.
pub fn set_state(
    store: &Store,
    provider: &str,
    payment_id: &str,
    state: &str,
    now: i64,
) -> Result<Option<(TipRequest, bool, i64)>> {
    let target_done = match state {
        "done" => true,
        "open" => false,
        _ => return Ok(None),
    };
    store.write(|tx| {
        let cur: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT state, done_at FROM requests WHERE provider = ?1 AND payment_id = ?2",
                params![provider, payment_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((cur_state, _cur_done_at)) = cur else {
            return Ok(None);
        };
        let want_state = if target_done { "done" } else { "open" };
        let changed = cur_state != want_state;
        if changed {
            let done_at = target_done.then_some(now);
            tx.execute(
                "UPDATE requests SET state = ?1, done_at = ?2 WHERE provider = ?3 AND payment_id = ?4",
                params![want_state, done_at, provider, payment_id],
            )?;
        }
        let row = tx.query_row(
            "SELECT provider, payment_id, code, kind, title, price, currency, paid, viewer, message,
                    state, refund_state, refunded, created_at, done_at
             FROM requests WHERE provider = ?1 AND payment_id = ?2",
            params![provider, payment_id],
            row_to_request,
        )?;
        let open_count = open_count_conn(tx)?;
        Ok(Some((row, changed, open_count)))
    })
}

/// Lists requests with `open` rows first, then newest first within each state, using keyset
/// pagination and returning the consistent snapshot `open_count`.
pub fn list(store: &Store, cursor: Option<&Cursor>, limit: u32) -> Result<RequestsPage> {
    let limit_usize = usize::try_from(limit.clamp(1, 200)).unwrap_or(50);
    let fetch = i64::try_from(limit_usize + 1).unwrap_or(201);
    store.read(|c| {
        let open_count = open_count_conn(c)?;
        let mut rows: Vec<TipRequest> = match cursor {
            None => {
                let mut st = c.prepare(
                    "SELECT provider, payment_id, code, kind, title, price, currency, paid, viewer, message,
                            state, refund_state, refunded, created_at, done_at
                     FROM requests
                     ORDER BY CASE WHEN state = 'open' THEN 0 ELSE 1 END ASC,
                              created_at DESC,
                              provider DESC,
                              payment_id DESC
                     LIMIT ?1",
                )?;
                st.query_map(params![fetch], row_to_request)?.collect::<rusqlite::Result<_>>()?
            }
            Some(cur) => {
                let mut st = c.prepare(
                    "SELECT provider, payment_id, code, kind, title, price, currency, paid, viewer, message,
                            state, refund_state, refunded, created_at, done_at
                     FROM requests
                     WHERE (
                         CASE WHEN state = 'open' THEN 0 ELSE 1 END > ?1
                         OR (CASE WHEN state = 'open' THEN 0 ELSE 1 END = ?1 AND created_at < ?2)
                         OR (CASE WHEN state = 'open' THEN 0 ELSE 1 END = ?1 AND created_at = ?2 AND provider < ?3)
                         OR (CASE WHEN state = 'open' THEN 0 ELSE 1 END = ?1 AND created_at = ?2 AND provider = ?3 AND payment_id < ?4)
                     )
                     ORDER BY CASE WHEN state = 'open' THEN 0 ELSE 1 END ASC,
                              created_at DESC,
                              provider DESC,
                              payment_id DESC
                     LIMIT ?5",
                )?;
                st.query_map(
                    params![cur.state_rank, cur.created_at, cur.provider, cur.payment_id, fetch],
                    row_to_request,
                )?
                .collect::<rusqlite::Result<_>>()?
            }
        };
        let next_cursor = if rows.len() > limit_usize {
            rows.truncate(limit_usize);
            rows.last().map(encode_cursor)
        } else {
            None
        };
        Ok(RequestsPage { requests: rows, next_cursor, open_count })
    })
}

/// Deletes `done` rows finished strictly before `done_before_ms`, plus expired orphan refund
/// records older than `done_before_ms` whose request is gone. Open requests are never pruned.
pub fn prune(store: &Store, done_before_ms: i64) -> Result<usize> {
    store.write(|tx| {
        let removed = tx.execute(
            "DELETE FROM requests WHERE state = 'done' AND done_at IS NOT NULL AND done_at < ?1",
            [done_before_ms],
        )?;
        tx.execute(
            "DELETE FROM request_refund_events
             WHERE created_at < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM requests r
                   WHERE r.provider = request_refund_events.provider
                     AND r.payment_id = request_refund_events.payment_id
               )",
            [done_before_ms],
        )?;
        Ok(removed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SCHEMA_VERSION;
    use rusqlite::Connection;

    fn sample_ask<'a>(provider: &'a str, payment_id: &'a str, created_at: i64) -> NewTipRequest<'a> {
        NewTipRequest {
            provider,
            payment_id,
            code: "M1",
            kind: "ask",
            title: "Pick game",
            price: 20_000,
            currency: "INR",
            paid: 20_000,
            viewer: "Asha",
            message: "Steam: asha_99",
            done_immediately: false,
            created_at,
        }
    }

    #[test]
    fn old_v15_database_upgrades_cleanly_to_requests_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrocast.db");
        {
            let mut c = Connection::open(&path).unwrap();
            let v15 = [
                include_str!("../../migrations/0001_init.sql"),
                include_str!("../../migrations/0002_moderation_flags.sql"),
                include_str!("../../migrations/0003_held_and_timeouts.sql"),
                include_str!("../../migrations/0004_tts_pending_details.sql"),
                include_str!("../../migrations/0005_loyalty.sql"),
                include_str!("../../migrations/0006_giveaway_entries.sql"),
                include_str!("../../migrations/0007_last_message.sql"),
                include_str!("../../migrations/0008_imports.sql"),
                include_str!("../../migrations/0009_designs.sql"),
                include_str!("../../migrations/0010_studio.sql"),
                include_str!("../../migrations/0011_autoreplies.sql"),
                include_str!("../../migrations/0012_labels_index.sql"),
                include_str!("../../migrations/0013_api_keys.sql"),
                include_str!("../../migrations/0014_store_catalog.sql"),
                include_str!("../../migrations/0015_channel_totals.sql"),
            ];
            for (i, sql) in v15.iter().enumerate() {
                let tx = c.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                tx.pragma_update(None, "user_version", i as i64 + 1).unwrap();
                tx.commit().unwrap();
            }
            c.execute(
                "INSERT INTO events(id, platform, source_id, kind, origin, occurred_at, received_at, actor_name, data)
                 VALUES ('e1', 'tips', 'stripe:pi_old', 'tip', 'live', 100, 100, 'Old', '{}')",
                [],
            )
            .unwrap();
        }
        let s = Store::open(dir.path()).unwrap();
        let ver: i64 = s.read(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)).unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        let old_ev =
            crate::repo::events::by_source(&s, ferrocast_core::event::Platform::Tips, "stripe:pi_old").unwrap();
        assert_eq!(old_ev.as_deref(), Some("e1"), "old events preserved after upgrade");
        let page = list(&s, None, 50).unwrap();
        assert!(page.requests.is_empty());
        assert_eq!(page.open_count, 0);
    }

    #[test]
    fn duplicate_capture_and_reversals_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        let out1 = insert_captured(&s, &sample_ask("stripe", "pi_1", 1_000)).unwrap();
        assert!(out1.changed);
        assert_eq!(out1.open_count, 1);

        // Mark done, then redeliver the exact same captured notice: state stays done and nothing changes.
        let (done_row, changed, open) = set_state(&s, "stripe", "pi_1", "done", 2_000).unwrap().unwrap();
        assert!(changed);
        assert_eq!(open, 0);
        assert_eq!((done_row.state.as_str(), done_row.done_at), ("done", Some(2_000)));

        let dup = insert_captured(&s, &sample_ask("stripe", "pi_1", 9_999)).unwrap();
        assert!(!dup.changed);
        assert_eq!(dup.open_count, 0);
        let row = get(&s, "stripe", "pi_1").unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.done_at, row.created_at), ("done", Some(2_000), 1_000));

        // Duplicate partial refund with the same refund_id does not double-add.
        let r_in = ReversalInput {
            provider: "razorpay",
            payment_id: "pay_1",
            event_key: "partial:rfnd_1",
            kind: "partial",
            amount_minor: Some(5_000),
            total_refunded_minor: None,
            digits: Some(2),
            currency: "INR",
            at: 1_500,
        };
        insert_captured(&s, &sample_ask("razorpay", "pay_1", 1_000)).unwrap();
        assert!(record_reversal(&s, &r_in).unwrap().changed);
        assert!(!record_reversal(&s, &r_in).unwrap().changed);
        let rzp = get(&s, "razorpay", "pay_1").unwrap().unwrap();
        assert_eq!((rzp.refund_state.as_str(), rzp.refunded), ("partial", 5_000));
    }

    #[test]
    fn reversal_before_payment_and_partial_then_full_and_dispute_after_done() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        // Refund arrives before payment.
        let early_ref = ReversalInput {
            provider: "stripe",
            payment_id: "pi_early",
            event_key: "status:refunded",
            kind: "refunded",
            amount_minor: None,
            total_refunded_minor: None,
            digits: None,
            currency: "",
            at: 500,
        };
        let o0 = record_reversal(&s, &early_ref).unwrap();
        assert!(!o0.changed, "does not invent a row before payment");
        assert!(get(&s, "stripe", "pi_early").unwrap().is_none());

        // Payment arrives afterwards and inherits refunded state + full paid amount.
        let o1 = insert_captured(&s, &sample_ask("stripe", "pi_early", 1_000)).unwrap();
        assert!(o1.changed);
        let row = get(&s, "stripe", "pi_early").unwrap().unwrap();
        assert_eq!((row.refund_state.as_str(), row.refunded, row.state.as_str()), ("refunded", 20_000, "open"));

        // Plain tip partial refund must never create a fake row.
        let plain_ref = ReversalInput {
            provider: "stripe",
            payment_id: "pi_plain",
            event_key: "partial:amt:500",
            kind: "partial",
            amount_minor: None,
            total_refunded_minor: Some(500),
            digits: Some(2),
            currency: "INR",
            at: 1_100,
        };
        assert!(!record_reversal(&s, &plain_ref).unwrap().changed);
        assert!(get(&s, "stripe", "pi_plain").unwrap().is_none());

        // Stripe partial then partial then full refund on ISK (digits=2 on Stripe -> 0 on ISO).
        insert_captured(
            &s,
            &NewTipRequest {
                provider: "stripe",
                payment_id: "pi_isk",
                code: "M2",
                kind: "ask",
                title: "Ask ISK",
                price: 1_500,
                currency: "ISK",
                paid: 1_500,
                viewer: "Bjorn",
                message: "hi",
                done_immediately: false,
                created_at: 2_000,
            },
        )
        .unwrap();
        record_reversal(
            &s,
            &ReversalInput {
                provider: "stripe",
                payment_id: "pi_isk",
                event_key: "partial:ev_1",
                kind: "partial",
                amount_minor: None,
                total_refunded_minor: Some(50_000),
                digits: Some(2),
                currency: "ISK",
                at: 2_100,
            },
        )
        .unwrap();
        let p1 = get(&s, "stripe", "pi_isk").unwrap().unwrap();
        assert_eq!((p1.refund_state.as_str(), p1.refunded), ("partial", 500));

        record_reversal(
            &s,
            &ReversalInput {
                provider: "stripe",
                payment_id: "pi_isk",
                event_key: "status:refunded",
                kind: "refunded",
                amount_minor: None,
                total_refunded_minor: None,
                digits: None,
                currency: "",
                at: 2_200,
            },
        )
        .unwrap();
        let full = get(&s, "stripe", "pi_isk").unwrap().unwrap();
        assert_eq!((full.refund_state.as_str(), full.refunded), ("refunded", 1_500));

        // Done then disputed stays visible with disputed status.
        set_state(&s, "stripe", "pi_isk", "done", 2_300).unwrap();
        record_reversal(
            &s,
            &ReversalInput {
                provider: "stripe",
                payment_id: "pi_isk",
                event_key: "status:disputed",
                kind: "disputed",
                amount_minor: None,
                total_refunded_minor: None,
                digits: None,
                currency: "",
                at: 2_400,
            },
        )
        .unwrap();
        let disp = get(&s, "stripe", "pi_isk").unwrap().unwrap();
        assert_eq!((disp.state.as_str(), disp.refund_state.as_str()), ("done", "disputed"));
        let page = list(&s, None, 50).unwrap();
        assert!(page.requests.iter().any(|r| r.payment_id == "pi_isk" && r.refund_state == "disputed"));
    }

    #[test]
    fn pagination_orders_open_first_then_newest_and_prunes_done_after_90_days() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();

        insert_captured(&s, &sample_ask("stripe", "open_old", 100)).unwrap();
        insert_captured(&s, &sample_ask("stripe", "open_new", 300)).unwrap();
        insert_captured(
            &s,
            &NewTipRequest {
                provider: "razorpay",
                payment_id: "sound_new",
                code: "M2",
                kind: "sound",
                title: "Horn",
                price: 500,
                currency: "INR",
                paid: 500,
                viewer: "Rohan",
                message: "",
                done_immediately: true,
                created_at: 400,
            },
        )
        .unwrap();
        insert_captured(&s, &sample_ask("stripe", "done_old", 200)).unwrap();
        set_state(&s, "stripe", "done_old", "done", 200).unwrap();

        // Page size 2: returns the two open rows newest-first, then cursor gets the two done rows newest-first.
        let p1 = list(&s, None, 2).unwrap();
        assert_eq!(p1.open_count, 2);
        let ids1: Vec<_> = p1.requests.iter().map(|r| r.payment_id.as_str()).collect();
        assert_eq!(ids1, vec!["open_new", "open_old"]);
        let cur = decode_cursor(p1.next_cursor.as_deref().unwrap()).unwrap();
        let p2 = list(&s, Some(&cur), 2).unwrap();
        assert_eq!(p2.open_count, 2);
        let ids2: Vec<_> = p2.requests.iter().map(|r| r.payment_id.as_str()).collect();
        assert_eq!(ids2, vec!["sound_new", "done_old"]);
        assert!(p2.next_cursor.is_none());

        assert!(decode_cursor("not-a-cursor").is_none());
        assert!(decode_cursor("2:100:61:62").is_none());

        // Pruning removes done rows strictly older than 90 days while leaving newer done and open rows untouched.
        assert_eq!(prune(&s, 200 + 1).unwrap(), 1, "only done_old (< 201) pruned; sound_new (400) stays");
        assert_eq!(prune(&s, 400 + 1).unwrap(), 1, "now sound_new is past 90 days too");
        let after = list(&s, None, 50).unwrap();
        let left: Vec<_> = after.requests.iter().map(|r| r.payment_id.as_str()).collect();
        assert_eq!(left, vec!["open_new", "open_old"]);
    }

    #[test]
    fn hostile_unicode_html_and_long_messages_roundtrip_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let long_msg = "A".repeat(10_000);
        let hostile_name = "<script>alert(1)</script>\u{202E}evil";
        insert_captured(
            &s,
            &NewTipRequest {
                provider: "stripe",
                payment_id: "pi_hostile",
                code: "M1",
                kind: "ask",
                title: "<b>Item</b>\u{202E}title",
                price: 100,
                currency: "USD",
                paid: 100,
                viewer: hostile_name,
                message: &long_msg,
                done_immediately: false,
                created_at: 5_000,
            },
        )
        .unwrap();
        let got = get(&s, "stripe", "pi_hostile").unwrap().unwrap();
        assert_eq!(got.viewer, hostile_name);
        assert_eq!(got.message.len(), 10_000);
    }
}
