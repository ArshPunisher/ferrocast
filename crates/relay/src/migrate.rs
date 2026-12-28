//! The relay database's numbered migrations, tracked in `PRAGMA user_version` (R-34).
//!
//! Migration 1 is every table the relay had before migrations existed, written with
//! `CREATE … IF NOT EXISTS`, so a server that already has them (at `user_version` 0) just
//! moves to 1. Each later feature adds its own `SCHEMA` here as the next number; a migration
//! never changes or drops what an older one made, so an older relay (a rollback) still runs
//! on a newer database. Each runs in its own transaction with its version bump, and a copy
//! of the database is taken first (`<db>.before-v<N>.from-v<M>.<ms>`, never overwritten).

use std::path::Path;

use rusqlite::Connection;

pub(crate) struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static [&'static str],
}

/// In order; append only.
pub(crate) const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "installs, Kick, queue, tips, Pro billing",
        sql: &[crate::db::SCHEMA, crate::billing::store::SCHEMA],
    },
    Migration { version: 2, name: "Pro quota counters", sql: &[crate::quota::SCHEMA] },
    Migration {
        version: 3,
        name: "Pro tip page branding and goals",
        sql: &[crate::tips::brand::SCHEMA, crate::tips::goal::SCHEMA],
    },
    Migration { version: 4, name: "Pro stream history", sql: &[crate::history::SCHEMA] },
    Migration { version: 5, name: "Pro cloud backups", sql: &[crate::backups::SCHEMA] },
    Migration { version: 6, name: "Pro voices: relay-wide character count", sql: &[crate::tts::SCHEMA] },
    Migration { version: 7, name: "Pro dashboard from anywhere", sql: &[crate::remote::SCHEMA] },
    Migration { version: 8, name: "Pro Discord bot: servers, rules, links, grants", sql: &[crate::discord::SCHEMA] },
    Migration { version: 9, name: "Pro weekly email: sealed addresses, sends", sql: &[crate::mail::SCHEMA] },
    Migration {
        version: 10,
        name: "Pro cloud bot: channels, sealed sign-ins, config, counter changes",
        sql: &[crate::bot::SCHEMA],
    },
    Migration { version: 11, name: "Pro offline remote mode: audit source", sql: &[crate::remote::SCHEMA_SOURCE] },
    Migration { version: 12, name: "Pro custom tip addresses", sql: &[crate::tips::domains::SCHEMA] },
    Migration {
        version: 13,
        name: "Pro carry-over link history, Discord perks paused while Pro is off",
        // The tables it changes, if missing (`IF NOT EXISTS`), so it stands on its own.
        sql: &[
            crate::billing::store::SCHEMA,
            crate::billing::store::SCHEMA_LINKS,
            crate::discord::SCHEMA,
            crate::discord::SCHEMA_PAUSED,
        ],
    },
    Migration {
        version: 14,
        name: "Pro prices, sales, codes, grant history, refunds, admin audit",
        sql: &[crate::billing::pricing::SCHEMA],
    },
    Migration {
        version: 15,
        name: "Accounts: identities, sessions, sign-ins, Pro and PCs",
        sql: &[crate::accounts::SCHEMA],
    },
    Migration {
        version: 16,
        name: "Cloud mode: documents, overlay URLs, channels, media",
        sql: &[crate::cloud::SCHEMA],
    },
    Migration { version: 17, name: "Guest cameras: invites", sql: &[crate::guests::SCHEMA] },
    Migration { version: 18, name: "Opt-in crash reports", sql: &[crate::crash::SCHEMA] },
    Migration {
        version: 19,
        name: "Paddle: gateway and currency columns, Paddle prices, pending Paddle checkouts",
        sql: &[crate::billing::store::SCHEMA_PADDLE],
    },
    Migration { version: 20, name: "Dodo: pending Dodo checkouts", sql: &[crate::billing::dodo_store::SCHEMA_DODO] },
    Migration { version: 21, name: "Pro recent tips on the tip page", sql: &[crate::tips::recent::SCHEMA] },
    Migration { version: 22, name: "Pro paid menu on the tip page", sql: &[crate::tips::menu::SCHEMA] },
    Migration { version: 23, name: "Creator page settings on the tip page", sql: &[crate::tips::creator::SCHEMA] },
    Migration {
        version: 24,
        name: "Opt-in stream reports and daily health totals",
        sql: &[crate::stream_reports::SCHEMA],
    },
];

pub(crate) fn latest() -> i64 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

pub(crate) fn version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
}

/// Brings the database at `path` up to [`latest`].
pub(crate) fn run(conn: &mut Connection, path: &Path) -> rusqlite::Result<()> {
    let current = version(conn)?;
    if current > latest() {
        // A rollback to an older relay: the newer tables are left alone (migrations only add).
        tracing::warn!(current, latest = latest(), "the relay database is newer than this relay; running anyway");
        return Ok(());
    }
    let pending: Vec<&Migration> = MIGRATIONS.iter().filter(|m| m.version > current).collect();
    if pending.is_empty() {
        return Ok(());
    }
    let has_tables: bool =
        conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table')", [], |r| r.get(0))?;
    if has_tables {
        snapshot(conn, path)?;
    }
    for m in pending {
        let tx = conn.transaction()?;
        for sql in m.sql {
            tx.execute_batch(sql)?;
        }
        tx.pragma_update(None, "user_version", m.version)?;
        tx.commit()?;
        tracing::info!(version = m.version, name = m.name, "relay database migrated");
    }
    Ok(())
}

/// A consistent copy of the database before it changes, next to it:
/// `<db>.before-v<latest>.from-v<current>.<ms>`. Never overwritten, so if a run stops halfway
/// (1 done, 2 failed) the next start adds a copy instead of replacing the original one.
fn snapshot(conn: &Connection, path: &Path) -> rusqlite::Result<String> {
    let base = format!("{}.before-v{}.from-v{}.{}", path.display(), latest(), version(conn)?, crate::now_ms());
    let mut to = base.clone();
    let mut n = 1;
    while Path::new(&to).exists() {
        to = format!("{base}-{n}");
        n += 1;
    }
    conn.execute("VACUUM INTO ?1", [&to])?;
    tracing::info!(copy = %to, "copied the relay database before migrating");
    Ok(to)
}

#[cfg(test)]
mod tests {
    use rusqlite::params;

    use super::*;
    use crate::Db;

    #[test]
    fn numbers_only_go_up() {
        let mut last = 0;
        for m in MIGRATIONS {
            assert_eq!(m.version, last + 1, "{}", m.name);
            last = m.version;
        }
    }

    #[test]
    fn a_new_database_gets_every_table_and_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        for t in [
            "installs",
            "queue",
            "tip_pages",
            "tip_menu",
            "tip_brand",
            "tip_goals",
            "tip_recent",
            "pro_subs",
            "pro_installs",
            "quota_usage",
            "streams",
            "stream_samples",
            "cloud_backups",
            "cloud_backup_parts",
            "tts_usage",
            "remote_devices",
            "remote_codes",
            "remote_audit",
            "discord_guilds",
            "discord_rules",
            "discord_links",
            "discord_grants",
            "discord_posts",
            "bot_channels",
            "bot_tokens",
            "bot_config",
            "bot_counter_changes",
            "cloud_accounts",
            "cloud_docs",
            "cloud_overlay_tokens",
            "cloud_channels",
            "cloud_media",
            "cloud_pending",
            "mail_addresses",
            "mail_sent",
            "mail_budget",
            "stream_reports",
            "health_days",
        ] {
            let n: i64 =
                db.c().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = ?1", [t], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "{t}");
        }
        assert!(copies(dir.path()).is_empty(), "nothing to copy in a new database");
    }

    #[test]
    fn a_server_from_before_migrations_keeps_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        {
            // What the live relay has today: the tables, user_version 0.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(crate::db::SCHEMA).unwrap();
            c.execute_batch(crate::billing::store::SCHEMA).unwrap();
            c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", [])
                .unwrap();
            c.execute(
                "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at) VALUES ('sub_1', 'monthly', 'e', 'active', 1, 1)",
                [],
            )
            .unwrap();
            assert_eq!(version(&c).unwrap(), 0);
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert_eq!(db.install_hash("i1").unwrap().as_deref(), Some("h"));
        assert_eq!(db.pro_sub("sub_1").unwrap().unwrap().status, "active");
        db.try_take("sub_1", "n", crate::quota::Period::Day, 1, 5).unwrap();
        // The copy taken first has the old data and no new tables.
        let made = copies(dir.path());
        assert_eq!(made.len(), 1, "{made:?}");
        assert!(made[0].contains(&format!(".before-v{}.from-v0.", latest())), "{made:?}");
        let copy = Connection::open(dir.path().join(&made[0])).unwrap();
        let n: i64 = copy.query_row("SELECT COUNT(*) FROM installs", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(version(&copy).unwrap(), 0);
        drop(db);
        // Opening again changes nothing.
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert_eq!(db.quota_used("sub_1", "n", crate::quota::Period::Day).unwrap(), 1);
        assert_eq!(copies(dir.path()).len(), 1, "nothing pending, no new copy");
    }

    #[test]
    fn a_run_that_stopped_halfway_keeps_the_first_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        let mut c = Connection::open(&path).unwrap();
        c.execute_batch(crate::db::SCHEMA).unwrap();
        c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", []).unwrap();
        let first = snapshot(&c, &path).unwrap();
        // Migration 1 went through, then the relay stopped before the rest; data changed meanwhile.
        c.pragma_update(None, "user_version", 1).unwrap();
        c.execute("DELETE FROM installs", []).unwrap();
        run(&mut c, &path).unwrap();
        let made = copies(dir.path());
        assert_eq!(made.len(), 2, "a second copy, the first kept: {made:?}");
        assert!(made.iter().any(|m| m.contains(".from-v1.")), "{made:?}");
        let original = Connection::open(&first).unwrap();
        let n: i64 = original.query_row("SELECT COUNT(*) FROM installs", [], |r| r.get(0)).unwrap();
        assert_eq!((n, version(&original).unwrap()), (1, 0), "the original copy is untouched");
        // Two copies in the same millisecond still get their own names.
        let a = snapshot(&c, &path).unwrap();
        let b = snapshot(&c, &path).unwrap();
        assert_ne!(a, b);
    }

    /// The database copies next to `relay.db`, by file name.
    fn copies(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("relay.db.before-v"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_newer_database_still_opens_for_a_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        drop(Db::open(&path).unwrap());
        Connection::open(&path).unwrap().pragma_update(None, "user_version", latest() + 5).unwrap();
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest() + 5, "left as it is");
        db.add_install("i2", "h").unwrap();
    }

    #[test]
    fn a_failed_migration_leaves_the_version_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Connection::open(dir.path().join("x.db")).unwrap();
        let tx = c.transaction().unwrap();
        tx.execute_batch("CREATE TABLE a (x INTEGER);").unwrap();
        tx.pragma_update(None, "user_version", 7).unwrap();
        drop(tx); // rolled back
        assert_eq!(version(&c).unwrap(), 0);
        c.execute("CREATE TABLE b (x INTEGER)", params![]).unwrap();
    }

    /// Migration 19 on a database that is really at version 18: Razorpay rows stay Razorpay's,
    /// test grants become `comp`, prices and sales keep their rupee meaning, nothing is lost.
    #[test]
    fn paddle_migration_keeps_razorpay_rows_and_marks_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        {
            let mut c = Connection::open(&path).unwrap();
            // Apply migrations 1..=18 exactly as an older relay did.
            for m in MIGRATIONS.iter().filter(|m| m.version <= 18) {
                let tx = c.transaction().unwrap();
                for sql in m.sql {
                    tx.execute_batch(sql).unwrap();
                }
                tx.pragma_update(None, "user_version", m.version).unwrap();
                tx.commit().unwrap();
            }
            assert_eq!(version(&c).unwrap(), 18);
            c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", [])
                .unwrap();
            for (id, status) in [("sub_rzp1", "active"), ("comp_abc", "active")] {
                c.execute(
                    "INSERT INTO pro_subs(id, plan, email_hash, status, created_at, synced_at) VALUES (?1, 'monthly', 'e', ?2, 1, 1)",
                    params![id, status],
                )
                .unwrap();
            }
            c.execute(
                "INSERT INTO pro_payments(payment_id, sub_id, amount, at) VALUES ('pay_1', 'sub_rzp1', 19900, 5)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO pro_prices(id, period, amount, created_by, created_at) VALUES ('p1', 'monthly', 24900, 'o', 3)",
                [],
            )
            .unwrap();
            c.execute(
                "INSERT INTO pro_sub_prices(sub_id, period, amount, list_amount, plan_id, at) VALUES ('sub_rzp1', 'monthly', 19900, 19900, 'plan_x', 4)",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert!(latest() >= 19);
        let one =
            |sql: &str| -> (String, String) { db.c().query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap() };
        assert_eq!(
            one("SELECT gateway, currency FROM pro_subs WHERE id = 'sub_rzp1'"),
            ("razorpay".into(), "INR".into())
        );
        assert_eq!(one("SELECT gateway, currency FROM pro_subs WHERE id = 'comp_abc'"), ("comp".into(), "INR".into()));
        assert_eq!(
            one("SELECT gateway, currency FROM pro_payments WHERE payment_id = 'pay_1'"),
            ("razorpay".into(), "INR".into())
        );
        assert_eq!(one("SELECT currency, currency FROM pro_prices WHERE id = 'p1'").0, "INR");
        assert_eq!(one("SELECT currency, currency FROM pro_sub_prices WHERE sub_id = 'sub_rzp1'").0, "INR");
        // The old rupee price is still the rupee price; dollars start at the default.
        assert_eq!(db.list_price(crate::billing::access::Plan::Monthly).unwrap().0, 24_900);
        assert_eq!(db.list_price_in(crate::billing::access::Plan::Monthly, "USD").unwrap().0, 1_300);
        assert_eq!(db.pro_sub("sub_rzp1").unwrap().unwrap().status, "active");
        assert!(db.pro_sub("sub_rzp1").unwrap().unwrap().customer_id.is_none());
        // A copy of the 18 database was taken first, with no new columns.
        let made = copies(dir.path());
        assert_eq!(made.len(), 1, "{made:?}");
        let copy = Connection::open(dir.path().join(&made[0])).unwrap();
        assert_eq!(version(&copy).unwrap(), 18);
        assert!(copy.prepare("SELECT gateway FROM pro_subs").is_err(), "the copy is the old shape");
        // Opening again is a no-op.
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(copies(dir.path()).len(), 1);
        assert_eq!(db.pro_sub("comp_abc").unwrap().unwrap().gateway, "comp");
    }

    #[test]
    fn menu_migration_upgrades_from_v21_without_losing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        {
            let mut c = Connection::open(&path).unwrap();
            for m in MIGRATIONS.iter().filter(|m| m.version <= 21) {
                let tx = c.transaction().unwrap();
                for sql in m.sql {
                    tx.execute_batch(sql).unwrap();
                }
                tx.pragma_update(None, "user_version", m.version).unwrap();
                tx.commit().unwrap();
            }
            assert_eq!(version(&c).unwrap(), 21);
            c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", [])
                .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert_eq!(db.install_hash("i1").unwrap().as_deref(), Some("h"));
        let n: i64 =
            db.c().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'tip_menu'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(db.tip_menu("i1").unwrap(), None);
    }

    #[test]
    fn creator_migration_upgrades_from_v22_without_losing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        {
            let mut c = Connection::open(&path).unwrap();
            for m in MIGRATIONS.iter().filter(|m| m.version <= 22) {
                let tx = c.transaction().unwrap();
                for sql in m.sql {
                    tx.execute_batch(sql).unwrap();
                }
                tx.pragma_update(None, "user_version", m.version).unwrap();
                tx.commit().unwrap();
            }
            assert_eq!(version(&c).unwrap(), 22);
            c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", [])
                .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert_eq!(db.install_hash("i1").unwrap().as_deref(), Some("h"));
        let n: i64 = db
            .c()
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'tip_creator'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(db.creator_page("i1").unwrap(), crate::tips::creator::CreatorPage::default());
    }

    #[test]
    fn stream_reports_migration_upgrades_from_v23_without_losing_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relay.db");
        {
            let mut c = Connection::open(&path).unwrap();
            for m in MIGRATIONS.iter().filter(|m| m.version <= 23) {
                let tx = c.transaction().unwrap();
                for sql in m.sql {
                    tx.execute_batch(sql).unwrap();
                }
                tx.pragma_update(None, "user_version", m.version).unwrap();
                tx.commit().unwrap();
            }
            assert_eq!(version(&c).unwrap(), 23);
            c.execute("INSERT INTO installs(id, secret_hash, created_at, last_seen) VALUES ('i1', 'h', 1, 2)", [])
                .unwrap();
            c.execute(
                "INSERT INTO tip_creator(install_id, config, updated_at) VALUES ('i1', '{\"live\":true}', 5)",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert_eq!(version(&db.c()).unwrap(), latest());
        assert!(latest() >= 24);
        assert_eq!(db.install_hash("i1").unwrap().as_deref(), Some("h"));
        assert!(db.creator_page("i1").unwrap().live);
        for t in ["stream_reports", "health_days"] {
            let n: i64 =
                db.c().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = ?1", [t], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "{t}");
        }
        let made = copies(dir.path());
        assert_eq!(made.len(), 1, "{made:?}");
        assert!(made[0].contains(".from-v23."), "{made:?}");
    }
}
