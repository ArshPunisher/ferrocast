//! Opening the database, migrating it and handing out connections.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rusqlite::Connection;

use crate::backup;
use crate::error::{Result, StoreError};

/// Migrations in order. The index + 1 is the schema version (`PRAGMA user_version`).
/// Never edit a released migration; add a new one.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_init.sql"),
    include_str!("../migrations/0002_moderation_flags.sql"),
    include_str!("../migrations/0003_held_and_timeouts.sql"),
    include_str!("../migrations/0004_tts_pending_details.sql"),
    include_str!("../migrations/0005_loyalty.sql"),
    include_str!("../migrations/0006_giveaway_entries.sql"),
    include_str!("../migrations/0007_last_message.sql"),
    include_str!("../migrations/0008_imports.sql"),
    include_str!("../migrations/0009_designs.sql"),
    include_str!("../migrations/0010_studio.sql"),
    include_str!("../migrations/0011_autoreplies.sql"),
    include_str!("../migrations/0012_labels_index.sql"),
    include_str!("../migrations/0013_api_keys.sql"),
    include_str!("../migrations/0014_store_catalog.sql"),
    include_str!("../migrations/0015_channel_totals.sql"),
    include_str!("../migrations/0016_requests.sql"),
    include_str!("../migrations/0017_sponsors.sql"),
    include_str!("../migrations/0018_sponsor_place.sql"),
];

/// Schema version this build understands.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

const READERS: usize = 3;

/// The database: one writer, a few readers.
#[derive(Debug)]
pub struct Store {
    dir: PathBuf,
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
}

impl Store {
    /// Opens (or creates) `dir/ferrocast.db`, backing it up and migrating it if needed.
    pub fn open(dir: &Path) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("ferrocast.db");
        let existed = path.exists();
        let mut writer = connect(&path, true)?;
        let version: i64 = writer.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::TooNew { found: version, supported: SCHEMA_VERSION });
        }
        if existed && version < SCHEMA_VERSION && version > 0 {
            backup::snapshot(&writer, dir, &format!("before-v{SCHEMA_VERSION}"))?;
        }
        migrate(&mut writer, version)?;
        if version == 0 {
            // A brand-new database starts with Sparky peeks as its alert design. An existing
            // one is never touched: its owner's choice (or "the rules' own look") stays.
            seed_default_alert(&writer)?;
        }
        let readers = (0..READERS).map(|_| connect(&path, false).map(Mutex::new)).collect::<Result<Vec<_>>>()?;
        Ok(Store { dir: dir.to_path_buf(), writer: Mutex::new(writer), readers, next_reader: AtomicUsize::new(0) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Runs `f` on the writer connection inside a transaction.
    pub fn write<T>(&self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn.transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Runs `f` on one of the reader connections.
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let i = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len().max(1);
        match self.readers.get(i) {
            Some(r) => f(&r.lock().unwrap_or_else(|p| p.into_inner())),
            None => f(&self.writer.lock().unwrap_or_else(|p| p.into_inner())),
        }
    }

    /// Copies the database to `backups/` now (used before app updates too).
    pub fn snapshot(&self, label: &str) -> Result<PathBuf> {
        let conn = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        backup::snapshot(&conn, &self.dir, label)
    }

    /// Flushes and truncates the SQLite WAL cleanly during shutdown so pending frames don't linger
    /// across restarts. Bounds busy waiting to 1 s so a stalled reader cannot block quit.
    pub fn checkpoint(&self) -> Result<()> {
        let conn = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        let _ = conn.busy_timeout(std::time::Duration::from_secs(1));
        let res = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        });
        let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
        match res {
            Ok((busy, log_frames, checkpointed)) => {
                if busy != 0 {
                    tracing::warn!(busy, log_frames, checkpointed, "SQLite WAL checkpoint finished busy");
                }
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// `check` runs SQLite's integrity check; only the first connection needs it, and on a
/// large event log it takes noticeable time.
fn connect(path: &Path, check: bool) -> Result<Connection> {
    let conn = Connection::open(path).map_err(|e| StoreError::Open(e.to_string()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    // A damaged file must stop the app with a clear error, never start it empty (R-34).
    if check {
        let ok: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return Err(StoreError::Corrupt { what: "database file", detail: ok });
        }
    }
    Ok(conn)
}

/// Writes the alert design a new install starts with (the settings row `alert_design`).
fn seed_default_alert(conn: &Connection) -> Result<()> {
    let json = serde_json::to_string(&Some(crate::repo::designs::DEFAULT_ALERT))?;
    conn.execute(
        "INSERT OR IGNORE INTO settings(key, value, updated_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![crate::repo::designs::ACTIVE_ALERT_KEY, json, crate::now_ms()],
    )?;
    Ok(())
}

fn migrate(conn: &mut Connection, from: i64) -> Result<()> {
    for (i, sql) in MIGRATIONS.iter().enumerate() {
        let version = i as i64 + 1;
        if version <= from {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        tracing::info!(version, "database migrated");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let v: i64 = s.read(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let has_idx: i64 = s
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='events_origin_hidden_kind_at'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_idx, 1);
        drop(s);
        Store::open(dir.path()).unwrap();
        assert!(!dir.path().join("backups").exists(), "no backup when nothing migrated");
    }

    #[test]
    fn a_new_database_starts_with_sparky_peeks_as_its_alert_and_keeps_a_later_choice() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(crate::repo::designs::active_alert(&s).unwrap().as_deref(), Some("builtin.sparky-peeks"));
        // Choosing "the rules' own look" is a choice too: it survives a restart.
        crate::repo::designs::set_active_alert(&s, None).unwrap();
        drop(s);
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(crate::repo::designs::active_alert(&s).unwrap(), None);
        crate::repo::designs::set_active_alert(&s, Some("builtin.molten")).unwrap();
        drop(s);
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(crate::repo::designs::active_alert(&s).unwrap().as_deref(), Some("builtin.molten"));
    }

    #[test]
    fn an_existing_database_keeps_no_alert_design_when_it_never_chose_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrocast.db");
        {
            let mut c = Connection::open(&path).unwrap();
            for (i, sql) in MIGRATIONS.iter().take(14).enumerate() {
                let tx = c.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                tx.pragma_update(None, "user_version", i as i64 + 1).unwrap();
                tx.commit().unwrap();
            }
        }
        let s = Store::open(dir.path()).unwrap();
        assert_eq!(crate::repo::designs::active_alert(&s).unwrap(), None, "an upgrade changes nothing");
    }

    #[test]
    fn version_8_databases_gain_designs_and_keep_their_overlays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ferrocast.db");
        {
            let mut c = Connection::open(&path).unwrap();
            for (i, sql) in MIGRATIONS.iter().take(8).enumerate() {
                let tx = c.transaction().unwrap();
                tx.execute_batch(sql).unwrap();
                tx.pragma_update(None, "user_version", i as i64 + 1).unwrap();
                tx.commit().unwrap();
            }
            c.execute(
                "INSERT INTO overlays(id, name, token, width, height, widgets, created_at, updated_at)
                 VALUES ('o1', 'Main', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1920, 1080, '[]', 1, 1)",
                [],
            )
            .unwrap();
        }
        let s = Store::open(dir.path()).unwrap();
        let v: i64 = s.read(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let has_idx: i64 = s
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='events_origin_hidden_kind_at'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_idx, 1);
        assert!(dir.path().join("backups").exists(), "a backup is taken before migrating");
        let o = crate::repo::overlays::get(&s, "o1").unwrap();
        assert_eq!((o.name.as_str(), o.design), ("Main", None), "existing overlays keep working");
        assert!(crate::repo::designs::list(&s).unwrap().is_empty());
    }

    #[test]
    fn refuses_a_newer_database() {
        let dir = tempfile::tempdir().unwrap();
        drop(Store::open(dir.path()).unwrap());
        let c = Connection::open(dir.path().join("ferrocast.db")).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
        drop(c);
        assert!(matches!(Store::open(dir.path()), Err(StoreError::TooNew { found: 99, .. })));
    }

    #[test]
    fn refuses_a_damaged_file_instead_of_starting_empty() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ferrocast.db"), b"this is not a database at all, just junk bytes").unwrap();
        assert!(Store::open(dir.path()).is_err());
        assert!(std::fs::read(dir.path().join("ferrocast.db")).unwrap().starts_with(b"this is not"), "left untouched");
    }

    #[test]
    fn failed_write_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let r: Result<()> = s.write(|tx| {
            tx.execute("INSERT INTO counters(name, value) VALUES ('a', 1)", [])?;
            Err(StoreError::Conflict("boom".into()))
        });
        assert!(r.is_err());
        let n: i64 = s.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM counters", [], |r| r.get(0))?)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn checkpoint_truncates_wal_cleanly() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let s = Store::open(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        s.write(|tx| {
            tx.execute("INSERT INTO counters(name, value) VALUES ('wal_check', 42)", [])?;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));

        s.checkpoint().unwrap_or_else(|e| panic!("{e}"));
        let wal = dir.path().join("ferrocast.db-wal");
        if wal.exists() {
            assert_eq!(std::fs::metadata(&wal).unwrap_or_else(|e| panic!("{e}")).len(), 0);
        }
        drop(s);

        let reopened = Store::open(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let value: i64 = reopened
            .read(|c| Ok(c.query_row("SELECT value FROM counters WHERE name = 'wal_check'", [], |r| r.get(0))?))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(value, 42);
    }

    #[test]
    fn secure_delete_is_enabled_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        let writer_sd: i64 = s.write(|tx| Ok(tx.query_row("PRAGMA secure_delete", [], |r| r.get(0))?)).unwrap();
        assert_eq!(writer_sd, 1, "PRAGMA secure_delete must be ON on writer");
    }
}
