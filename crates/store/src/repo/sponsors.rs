//! Persistence for Sponsor Desk: sponsor records, disk images, session reports, and
//! crash-safe showing checkpoints with program screenshots (S7, S8).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{Result, StoreError};
use crate::repo::from_json;
use crate::{Store, new_id, now_ms};

/// Maximum saved sponsors allowed per Contract.
pub const MAX_SPONSORS: usize = 20;

/// Subfolder inside `store.dir()` holding uploaded sponsor pictures.
const IMAGE_SUBDIR: &str = "sponsors";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SponsorRow {
    pub id: String,
    pub sort_order: i64,
    pub name: String,
    pub label: String,
    pub language: String,
    pub position: String,
    pub size: String,
    pub every_min: Option<u32>,
    pub show_s: u32,
    pub enabled: bool,
    pub has_image: bool,
    pub image_version: u32,
    pub image_mime: Option<String>,
    /// Where the card was put by hand, as JSON.
    pub place: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsorNew {
    pub name: String,
    pub label: String,
    pub language: String,
    pub position: String,
    pub size: String,
    pub place: Option<String>,
    pub every_min: Option<u32>,
    pub show_s: u32,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SponsorUpdate {
    pub name: String,
    pub label: String,
    pub language: String,
    pub position: String,
    pub size: String,
    pub place: Option<String>,
    pub every_min: Option<u32>,
    pub show_s: u32,
    pub enabled: bool,
}

/// Viewer sum + reading count for computing exact per-platform averages inside showings (S4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformViewerSample {
    pub sum: u64,
    pub samples: u64,
}

impl PlatformViewerSample {
    pub fn record(&mut self, viewers: u64) {
        self.sum = self.sum.saturating_add(viewers);
        self.samples = self.samples.saturating_add(1);
    }

    pub fn average(&self) -> Option<u64> {
        // Round to nearest integer viewer count using integer arithmetic.
        self.sum.saturating_add(self.samples / 2).checked_div(self.samples)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowingCheckpoint {
    pub id: String,
    pub session_id: String,
    pub session_started_at: i64,
    pub sponsor_id: String,
    pub sponsor_name: String,
    pub sponsor_label: String,
    pub sponsor_language: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub manual: bool,
    pub planned_s: u32,
    pub seconds: BTreeMap<String, u64>,
    pub viewers: BTreeMap<String, PlatformViewerSample>,
    pub clear_screenshot: bool,
    pub finalized: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SponsorReportRow {
    pub session_id: String,
    pub sponsor_id: String,
    pub sponsor: String,
    pub sponsor_label: String,
    pub sponsor_language: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub shown: u32,
    pub planned: u32,
    pub seconds: BTreeMap<String, u64>,
    pub viewers: BTreeMap<String, PlatformViewerSample>,
    #[serde(default)]
    pub dest_names: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowingReportRow {
    pub id: String,
    pub session_id: String,
    pub sponsor_id: String,
    pub sponsor_name: String,
    pub sponsor_label: String,
    pub sponsor_language: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub manual: bool,
    pub planned_s: u32,
    pub seconds: BTreeMap<String, u64>,
    pub viewers: BTreeMap<String, PlatformViewerSample>,
    pub screenshot_mime: Option<String>,
    pub screenshot_blob: Option<Vec<u8>>,
    pub finalized: bool,
}

fn validate_id(id: &str) -> Result<()> {
    let ok =
        !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok { Ok(()) } else { Err(StoreError::NotFound("sponsor")) }
}

fn mime_ext(mime: &str) -> Result<&'static str> {
    match mime {
        "image/png" => Ok("png"),
        "image/jpeg" => Ok("jpg"),
        "image/webp" => Ok("webp"),
        _ => Err(StoreError::Conflict("Use PNG, JPEG or WebP for a sponsor picture.".into())),
    }
}

fn image_dir(store: &Store) -> PathBuf {
    store.dir().join(IMAGE_SUBDIR)
}

fn image_path(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join(format!("{id}.{ext}"))
}

fn versioned_image_path(dir: &Path, id: &str, version: u32, ext: &str) -> PathBuf {
    dir.join(format!("{id}-v{version}.{ext}"))
}

fn belongs_to_sponsor_image(file_name: &str, id: &str) -> bool {
    if let Some(rest) = file_name.strip_prefix(id) {
        if let Some(ext) = rest.strip_prefix('.') {
            return matches!(ext, "png" | "jpg" | "webp");
        }
        if let Some(ver_and_ext) = rest.strip_prefix("-v")
            && let Some((ver, ext)) = ver_and_ext.split_once('.')
        {
            return !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) && matches!(ext, "png" | "jpg" | "webp");
        }
    }
    false
}

fn remove_image_files_except(dir: &Path, id: &str, keep_name: Option<&std::ffi::OsStr>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if keep_name.is_some_and(|k| k == name.as_os_str()) {
                continue;
            }
            if name.to_str().is_some_and(|s| belongs_to_sponsor_image(s, id)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    for ext in ["png", "jpg", "webp"] {
        let p = image_path(dir, id, ext);
        if keep_name.is_none_or(|k| p.file_name() != Some(k)) {
            let _ = fs::remove_file(p);
        }
    }
}

fn remove_image_files(dir: &Path, id: &str) {
    remove_image_files_except(dir, id, None);
}

fn read_sponsor_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<SponsorRow> {
    let every_min_raw: Option<i64> = r.get(7)?;
    let every_min = every_min_raw.and_then(|v| u32::try_from(v).ok());
    let show_s = u32::try_from(r.get::<_, i64>(8)?).unwrap_or(15);
    let image_version = u32::try_from(r.get::<_, i64>(11)?).unwrap_or(0);
    Ok(SponsorRow {
        id: r.get(0)?,
        sort_order: r.get(1)?,
        name: r.get(2)?,
        label: r.get(3)?,
        language: r.get(4)?,
        position: r.get(5)?,
        size: r.get(6)?,
        every_min,
        show_s,
        enabled: r.get::<_, i64>(9)? != 0,
        has_image: r.get::<_, i64>(10)? != 0,
        image_version,
        image_mime: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        place: r.get(15)?,
    })
}

const SPONSOR_COLS: &str = "id, sort_order, name, label, language, position, size, every_min, \
                            show_s, enabled, has_image, image_version, image_mime, created_at, updated_at, place";

pub fn list(store: &Store) -> Result<Vec<SponsorRow>> {
    store.read(|c| {
        let mut s =
            c.prepare(&format!("SELECT {SPONSOR_COLS} FROM sponsors ORDER BY sort_order ASC, created_at ASC, id ASC"))?;
        let mut rows = s.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(read_sponsor_row(r)?);
        }
        Ok(out)
    })
}

pub fn get(store: &Store, id: &str) -> Result<Option<SponsorRow>> {
    if validate_id(id).is_err() {
        return Ok(None);
    }
    store.read(|c| {
        c.query_row(&format!("SELECT {SPONSOR_COLS} FROM sponsors WHERE id = ?1"), [id], read_sponsor_row)
            .optional()
            .map_err(Into::into)
    })
}

pub fn create(store: &Store, input: SponsorNew) -> Result<SponsorRow> {
    let id = new_id();
    let now = now_ms();
    store.write(move |tx| {
        let count: i64 = tx.query_row("SELECT COUNT(*) FROM sponsors", [], |r| r.get(0))?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_SPONSORS {
            return Err(StoreError::Conflict(format!("You can save at most {MAX_SPONSORS} sponsors.")));
        }
        let sort_order: i64 = tx.query_row("SELECT COALESCE(MAX(sort_order), -1) + 1 FROM sponsors", [], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO sponsors (id, sort_order, name, label, language, position, size, every_min, show_s, enabled, has_image, image_version, image_mime, created_at, updated_at, place)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 0, NULL, ?11, ?11, ?12)",
            params![
                id,
                sort_order,
                input.name,
                input.label,
                input.language,
                input.position,
                input.size,
                input.every_min.map(i64::from),
                i64::from(input.show_s),
                i64::from(input.enabled),
                now,
                input.place,
            ],
        )?;
        tx.query_row(&format!("SELECT {SPONSOR_COLS} FROM sponsors WHERE id = ?1"), [&id], read_sponsor_row)
            .map_err(Into::into)
    })
}

pub fn update(store: &Store, id: &str, input: SponsorUpdate) -> Result<SponsorRow> {
    validate_id(id)?;
    let now = now_ms();
    store.write(move |c| {
        let changed = c.execute(
            "UPDATE sponsors
             SET name = ?2, label = ?3, language = ?4, position = ?5, size = ?6,
                 every_min = ?7, show_s = ?8, enabled = ?9, updated_at = ?10, place = ?11
             WHERE id = ?1",
            params![
                id,
                input.name,
                input.label,
                input.language,
                input.position,
                input.size,
                input.every_min.map(i64::from),
                i64::from(input.show_s),
                i64::from(input.enabled),
                now,
                input.place,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound("sponsor"));
        }
        c.query_row(&format!("SELECT {SPONSOR_COLS} FROM sponsors WHERE id = ?1"), [id], read_sponsor_row)
            .map_err(Into::into)
    })
}

pub fn delete(store: &Store, id: &str) -> Result<()> {
    validate_id(id)?;
    let dir = image_dir(store);
    let deleted = store.write(move |c| {
        let changed = c.execute("DELETE FROM sponsors WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(StoreError::NotFound("sponsor"));
        }
        Ok(())
    });
    if deleted.is_ok() {
        remove_image_files(&dir, id);
    }
    deleted
}

pub fn save_image(store: &Store, id: &str, mime: &str, bytes: &[u8]) -> Result<SponsorRow> {
    validate_id(id)?;
    let ext = mime_ext(mime)?;
    let Some(existing) = get(store, id)? else {
        return Err(StoreError::NotFound("sponsor"));
    };
    let next_version = existing.image_version.saturating_add(1);
    let dir = image_dir(store);
    fs::create_dir_all(&dir)?;
    let dest = versioned_image_path(&dir, id, next_version, ext);
    let tmp = dir.join(format!(".tmp-{id}-{}", new_id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    if let Err(e) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    let now = now_ms();
    let mime_owned = mime.to_string();
    let prev_version = existing.image_version;
    let row = store.write(move |c| {
        let changed = c.execute(
            "UPDATE sponsors
             SET has_image = 1, image_version = ?2, image_mime = ?3, updated_at = ?4
             WHERE id = ?1 AND image_version = ?5",
            params![id, i64::from(next_version), mime_owned, now, i64::from(prev_version)],
        )?;
        if changed == 0 {
            let exists: bool =
                c.query_row("SELECT 1 FROM sponsors WHERE id = ?1", [id], |_| Ok(true)).optional()?.unwrap_or(false);
            return Err(if exists {
                StoreError::Conflict("Sponsor image changed concurrently; try uploading again.".into())
            } else {
                StoreError::NotFound("sponsor")
            });
        }
        c.query_row(&format!("SELECT {SPONSOR_COLS} FROM sponsors WHERE id = ?1"), [id], read_sponsor_row)
            .map_err(Into::into)
    });
    match row {
        Ok(updated) => {
            remove_image_files_except(&dir, id, dest.file_name());
            Ok(updated)
        }
        Err(e) => {
            let _ = fs::remove_file(&dest);
            Err(e)
        }
    }
}

pub fn load_image(store: &Store, id: &str) -> Result<(String, Vec<u8>)> {
    validate_id(id)?;
    let Some(row) = get(store, id)? else {
        return Err(StoreError::NotFound("sponsor"));
    };
    let Some(mime) = row.image_mime.filter(|_| row.has_image) else {
        return Err(StoreError::NotFound("sponsor image"));
    };
    let ext = mime_ext(&mime)?;
    let dir = image_dir(store);
    let versioned = versioned_image_path(&dir, id, row.image_version, ext);
    match fs::read(&versioned) {
        Ok(bytes) => Ok((mime, bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let legacy = image_path(&dir, id, ext);
            match fs::read(&legacy) {
                Ok(bytes) => Ok((mime, bytes)),
                Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound("sponsor image")),
                Err(e2) => Err(e2.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_session(
    store: &Store,
    session_id: &str,
    sponsor_id: &str,
    sponsor_name: &str,
    sponsor_label: &str,
    sponsor_language: &str,
    started_at: i64,
    ended_at: Option<i64>,
    shown: u32,
    planned: u32,
    seconds: &BTreeMap<String, u64>,
    viewers: &BTreeMap<String, PlatformViewerSample>,
) -> Result<()> {
    upsert_session_with_dest_names(
        store,
        session_id,
        sponsor_id,
        sponsor_name,
        sponsor_label,
        sponsor_language,
        started_at,
        ended_at,
        shown,
        planned,
        seconds,
        viewers,
        &BTreeMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_session_with_dest_names(
    store: &Store,
    session_id: &str,
    sponsor_id: &str,
    sponsor_name: &str,
    sponsor_label: &str,
    sponsor_language: &str,
    started_at: i64,
    ended_at: Option<i64>,
    shown: u32,
    planned: u32,
    seconds: &BTreeMap<String, u64>,
    viewers: &BTreeMap<String, PlatformViewerSample>,
    dest_names: &BTreeMap<String, String>,
) -> Result<()> {
    let now = now_ms();
    let seconds_json = serde_json::to_string(seconds)?;
    let viewers_json = serde_json::to_string(viewers)?;
    let dest_names_json = serde_json::to_string(dest_names)?;
    store.write(move |c| {
        c.execute(
            "INSERT INTO sponsor_sessions (session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, ended_at, shown, planned, seconds_json, viewers_json, dest_names_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(session_id, sponsor_id) DO UPDATE SET
                sponsor_name = excluded.sponsor_name,
                sponsor_label = excluded.sponsor_label,
                sponsor_language = excluded.sponsor_language,
                started_at = excluded.started_at,
                ended_at = excluded.ended_at,
                shown = excluded.shown,
                planned = excluded.planned,
                seconds_json = excluded.seconds_json,
                viewers_json = excluded.viewers_json,
                dest_names_json = CASE
                    WHEN excluded.dest_names_json = '{}' THEN sponsor_sessions.dest_names_json
                    ELSE excluded.dest_names_json
                END,
                updated_at = excluded.updated_at",
            params![
                session_id,
                sponsor_id,
                sponsor_name,
                sponsor_label,
                sponsor_language,
                started_at,
                ended_at,
                i64::from(shown),
                i64::from(planned),
                seconds_json,
                viewers_json,
                dest_names_json,
                now,
            ],
        )?;
        Ok(())
    })
}

pub fn upsert_showing(store: &Store, ck: &ShowingCheckpoint) -> Result<()> {
    let checkpoint_at = now_ms();
    let seconds_json = serde_json::to_string(&ck.seconds)?;
    let viewers_json = serde_json::to_string(&ck.viewers)?;
    let ck = ck.clone();
    let clear_screenshot = ck.clear_screenshot;
    let showing_id = ck.id.clone();
    let deleted = store.write(move |tx| {
        // Guarantee parent session row exists so FK always holds even on first immediate showing.
        tx.execute(
            "INSERT INTO sponsor_sessions (session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, ended_at, shown, planned, seconds_json, viewers_json, dest_names_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, 0, 0, '{}', '{}', '{}', ?7)
             ON CONFLICT(session_id, sponsor_id) DO NOTHING",
            params![
                ck.session_id,
                ck.sponsor_id,
                ck.sponsor_name,
                ck.sponsor_label,
                ck.sponsor_language,
                ck.session_started_at,
                checkpoint_at,
            ],
        )?;
        tx.execute(
            "INSERT INTO sponsor_showings (id, session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, ended_at, manual, planned_s, seconds_json, viewers_json, checkpoint_at, finalized)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(id) DO UPDATE SET
                ended_at = excluded.ended_at,
                planned_s = excluded.planned_s,
                seconds_json = excluded.seconds_json,
                viewers_json = excluded.viewers_json,
                checkpoint_at = excluded.checkpoint_at,
                finalized = excluded.finalized",
            params![
                ck.id,
                ck.session_id,
                ck.sponsor_id,
                ck.sponsor_name,
                ck.sponsor_label,
                ck.sponsor_language,
                ck.started_at,
                ck.ended_at,
                i64::from(ck.manual),
                i64::from(ck.planned_s),
                seconds_json,
                viewers_json,
                checkpoint_at,
                i64::from(ck.finalized),
            ],
        )?;
        if clear_screenshot {
            tx.execute(
                "UPDATE sponsor_showing_screenshots SET blob = zeroblob(length(blob)), mime = '' WHERE showing_id = ?1",
                [&showing_id],
            )?;
            let n = tx.execute("DELETE FROM sponsor_showing_screenshots WHERE showing_id = ?1", [&showing_id])?;
            Ok(n > 0)
        } else {
            Ok(false)
        }
    })?;
    if deleted {
        // Flush zeroed pages into the main .db file and truncate the WAL so no deleted bytes linger on disk.
        let _ = store.checkpoint();
    }
    Ok(())
}

pub fn save_showing_screenshot(store: &Store, showing_id: &str, mime: &str, blob: &[u8]) -> Result<()> {
    let showing_id = showing_id.to_string();
    let mime = mime.to_string();
    let blob = blob.to_vec();
    store.write(move |c| {
        c.execute(
            "INSERT INTO sponsor_showing_screenshots (showing_id, mime, blob)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(showing_id) DO UPDATE SET mime = excluded.mime, blob = excluded.blob",
            params![showing_id, mime, blob],
        )?;
        Ok(())
    })
}

/// Closes any unfinalized sessions/showings left open by a crash so reports stay readable,
/// and reconciles unclosed session totals directly from their persisted showings.
pub fn close_open_on_startup(store: &Store) -> Result<u64> {
    store.write(|tx| {
        let mut pairs: Vec<(String, String)> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT session_id, sponsor_id FROM sponsor_showings WHERE finalized = 0
                 UNION
                 SELECT session_id, sponsor_id FROM sponsor_sessions WHERE ended_at IS NULL",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                pairs.push((r.get(0)?, r.get(1)?));
            }
        }
        let n1 = tx.execute(
            "UPDATE sponsor_showings
             SET ended_at = COALESCE(ended_at, checkpoint_at), finalized = 1
             WHERE finalized = 0",
            [],
        )?;
        for (sess_id, sp_id) in &pairs {
            let mut stmt = tx.prepare(
                "SELECT seconds_json, viewers_json
                 FROM sponsor_showings
                 WHERE session_id = ?1 AND sponsor_id = ?2",
            )?;
            let mut rows = stmt.query(params![sess_id, sp_id])?;
            let mut shown: u32 = 0;
            let mut total_secs: BTreeMap<String, u64> = BTreeMap::new();
            let mut total_viewers: BTreeMap<String, PlatformViewerSample> = BTreeMap::new();
            while let Some(r) = rows.next()? {
                let sh_secs: BTreeMap<String, u64> = from_json(0, r.get(0)?)?;
                let sh_viewers: BTreeMap<String, PlatformViewerSample> = from_json(1, r.get(1)?)?;
                let has_counted = sh_secs.values().any(|&s| s > 0);
                if has_counted {
                    shown = shown.saturating_add(1);
                }
                for (plat, secs) in &sh_secs {
                    if *secs > 0 {
                        *total_secs.entry(plat.clone()).or_insert(0) += *secs;
                        if let Some(vs) = sh_viewers.get(plat)
                            && vs.samples > 0
                        {
                            let entry = total_viewers.entry(plat.clone()).or_default();
                            entry.sum = entry.sum.saturating_add(vs.sum);
                            entry.samples = entry.samples.saturating_add(vs.samples);
                        }
                    }
                }
            }
            let seconds_json = serde_json::to_string(&total_secs)?;
            let viewers_json = serde_json::to_string(&total_viewers)?;
            tx.execute(
                "UPDATE sponsor_sessions
                 SET ended_at = COALESCE(ended_at, MAX(updated_at, COALESCE((
                         SELECT MAX(ended_at) FROM sponsor_showings WHERE session_id = ?1 AND sponsor_id = ?2), 0))),
                     shown = ?3,
                     seconds_json = ?4,
                     viewers_json = ?5
                 WHERE session_id = ?1 AND sponsor_id = ?2",
                params![sess_id, sp_id, i64::from(shown), seconds_json, viewers_json],
            )?;
        }
        let n2 = tx.execute(
            "UPDATE sponsor_sessions
             SET ended_at = updated_at
             WHERE ended_at IS NULL",
            [],
        )?;
        Ok(u64::try_from(n1 + n2.max(pairs.len())).unwrap_or(0))
    })
}

pub fn list_reports(store: &Store) -> Result<Vec<SponsorReportRow>> {
    store.read(|c| {
        let mut s = c.prepare(
            "SELECT session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, ended_at, shown, planned, seconds_json, viewers_json, dest_names_json
             FROM sponsor_sessions
             WHERE shown > 0 OR planned > 0
             ORDER BY started_at DESC, session_id DESC, sponsor_id ASC",
        )?;
        let mut rows = s.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let seconds: BTreeMap<String, u64> = from_json(9, r.get(9)?)?;
            let viewers: BTreeMap<String, PlatformViewerSample> = from_json(10, r.get(10)?)?;
            let dest_names: BTreeMap<String, String> = from_json(11, r.get(11)?)?;
            out.push(SponsorReportRow {
                session_id: r.get(0)?,
                sponsor_id: r.get(1)?,
                sponsor: r.get(2)?,
                sponsor_label: r.get(3)?,
                sponsor_language: r.get(4)?,
                started_at: r.get(5)?,
                ended_at: r.get(6)?,
                shown: u32::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
                planned: u32::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                seconds,
                viewers,
                dest_names,
            });
        }
        Ok(out)
    })
}

pub fn get_report(
    store: &Store,
    session_id: &str,
    sponsor_id: &str,
) -> Result<Option<(SponsorReportRow, Vec<ShowingReportRow>)>> {
    store.read(|c| {
        let session = c
            .query_row(
                "SELECT session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, ended_at, shown, planned, seconds_json, viewers_json, dest_names_json
                 FROM sponsor_sessions
                 WHERE session_id = ?1 AND sponsor_id = ?2",
                params![session_id, sponsor_id],
                |r| {
                    let seconds: BTreeMap<String, u64> = from_json(9, r.get(9)?)?;
                    let viewers: BTreeMap<String, PlatformViewerSample> = from_json(10, r.get(10)?)?;
                    let dest_names: BTreeMap<String, String> = from_json(11, r.get(11)?)?;
                    Ok(SponsorReportRow {
                        session_id: r.get(0)?,
                        sponsor_id: r.get(1)?,
                        sponsor: r.get(2)?,
                        sponsor_label: r.get(3)?,
                        sponsor_language: r.get(4)?,
                        started_at: r.get(5)?,
                        ended_at: r.get(6)?,
                        shown: u32::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
                        planned: u32::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                        seconds,
                        viewers,
                        dest_names,
                    })
                },
            )
            .optional()?;
        let Some(session) = session else {
            return Ok(None);
        };
        let mut s = c.prepare(
            "SELECT sh.id, sh.session_id, sh.sponsor_id, sh.sponsor_name, sh.sponsor_label, sh.sponsor_language,
                    sh.started_at, sh.ended_at, sh.manual, sh.planned_s, sh.seconds_json, sh.viewers_json,
                    sc.mime, sc.blob, sh.finalized
             FROM sponsor_showings sh
             LEFT JOIN sponsor_showing_screenshots sc ON sc.showing_id = sh.id
             WHERE sh.session_id = ?1 AND sh.sponsor_id = ?2
             ORDER BY sh.started_at ASC, sh.id ASC",
        )?;
        let mut rows = s.query(params![session_id, sponsor_id])?;
        let mut showings = Vec::new();
        while let Some(r) = rows.next()? {
            let seconds: BTreeMap<String, u64> = from_json(10, r.get(10)?)?;
            let viewers: BTreeMap<String, PlatformViewerSample> = from_json(11, r.get(11)?)?;
            showings.push(ShowingReportRow {
                id: r.get(0)?,
                session_id: r.get(1)?,
                sponsor_id: r.get(2)?,
                sponsor_name: r.get(3)?,
                sponsor_label: r.get(4)?,
                sponsor_language: r.get(5)?,
                started_at: r.get(6)?,
                ended_at: r.get(7)?,
                manual: r.get::<_, i64>(8)? != 0,
                planned_s: u32::try_from(r.get::<_, i64>(9)?).unwrap_or(0),
                seconds,
                viewers,
                screenshot_mime: r.get(12)?,
                screenshot_blob: r.get(13)?,
                finalized: r.get::<_, i64>(14)? != 0,
            });
        }
        Ok(Some((session, showings)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_new(name: &str) -> SponsorNew {
        SponsorNew {
            name: name.into(),
            label: "ad".into(),
            language: "en".into(),
            position: "top_right".into(),
            size: "medium".into(),
            place: None,
            every_min: Some(15),
            show_s: 20,
            enabled: true,
        }
    }

    #[test]
    fn a_place_is_kept_and_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let place = Some(r#"{"x":0.1,"y":0.2,"w":0.3}"#.to_string());
        let made = create(&store, SponsorNew { place: place.clone(), ..sample_new("Acme") }).unwrap();
        assert_eq!(made.place, place);
        let n = sample_new("Acme");
        let change = |place| SponsorUpdate {
            name: n.name.clone(),
            label: n.label.clone(),
            language: n.language.clone(),
            position: n.position.clone(),
            size: n.size.clone(),
            place,
            every_min: n.every_min,
            show_s: n.show_s,
            enabled: n.enabled,
        };
        // A new picture doesn't move the card.
        assert_eq!(save_image(&store, &made.id, "image/png", b"png").unwrap().place, place);
        assert_eq!(update(&store, &made.id, change(None)).unwrap().place, None);
    }

    #[test]
    fn crud_image_lifecycle_and_max_limit() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let created = create(&store, sample_new("Acme Energy")).unwrap();
        assert!(!created.has_image);
        assert_eq!(created.image_version, 0);

        let img = save_image(&store, &created.id, "image/png", b"\x89PNG\r\n\x1a\ntest").unwrap();
        assert!(img.has_image);
        assert_eq!(img.image_version, 1);
        assert_eq!(img.image_mime.as_deref(), Some("image/png"));

        let (mime, bytes) = load_image(&store, &created.id).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, b"\x89PNG\r\n\x1a\ntest");

        // Replacing PNG with JPEG deletes stale PNG file and bumps image_version.
        let img2 = save_image(&store, &created.id, "image/jpeg", b"\xff\xd8\xff\xe0jpeg").unwrap();
        assert_eq!(img2.image_version, 2);
        assert!(!versioned_image_path(&image_dir(&store), &created.id, 1, "png").exists());
        assert!(versioned_image_path(&image_dir(&store), &created.id, 2, "jpg").exists());

        // Reach MAX_SPONSORS (1 created + 19 more = 20) and verify 21st returns Conflict.
        for i in 1..MAX_SPONSORS {
            create(&store, sample_new(&format!("Brand {i}"))).unwrap();
        }
        let err = create(&store, sample_new("Brand 21")).unwrap_err();
        assert!(matches!(err, StoreError::Conflict(_)));

        // Deleting removes both DB row and disk file.
        delete(&store, &created.id).unwrap();
        assert!(!versioned_image_path(&image_dir(&store), &created.id, 2, "jpg").exists());
        assert!(get(&store, &created.id).unwrap().is_none());
    }

    #[test]
    fn showing_checkpoints_survive_unclean_shutdown_and_preserve_screenshots() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let mut seconds = BTreeMap::new();
        seconds.insert("twitch".into(), 10);
        let mut viewers = BTreeMap::new();
        viewers.insert("twitch".into(), PlatformViewerSample { sum: 240, samples: 2 });

        let ck = ShowingCheckpoint {
            id: "show-1".into(),
            session_id: "sess-1".into(),
            session_started_at: 1_000,
            sponsor_id: "sp-1".into(),
            sponsor_name: "Pixel Soda".into(),
            sponsor_label: "sponsored".into(),
            sponsor_language: "en".into(),
            started_at: 1_050,
            ended_at: None,
            manual: false,
            planned_s: 20,
            seconds: seconds.clone(),
            viewers: viewers.clone(),
            clear_screenshot: false,
            finalized: false,
        };
        upsert_showing(&store, &ck).unwrap();
        save_showing_screenshot(&store, "show-1", "image/jpeg", b"fake-jpeg").unwrap();

        // Update showing seconds on next checkpoint: screenshot must be preserved.
        seconds.insert("twitch".into(), 15);
        let mut ck2 = ck.clone();
        ck2.seconds = seconds.clone();
        upsert_showing(&store, &ck2).unwrap();
        upsert_session(
            &store,
            "sess-1",
            "sp-1",
            "Pixel Soda",
            "sponsored",
            "en",
            1_000,
            None,
            1,
            2,
            &seconds,
            &viewers,
        )
        .unwrap();

        // Simulate restart closing unfinalized rows.
        let closed = close_open_on_startup(&store).unwrap();
        assert_eq!(closed, 2);

        let reports = list_reports(&store).unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].shown, 1);
        assert_eq!(reports[0].planned, 2);
        assert_eq!(reports[0].seconds.get("twitch").copied(), Some(15));
        assert!(reports[0].ended_at.is_some());

        let (sess, showings) = get_report(&store, "sess-1", "sp-1").unwrap().unwrap();
        assert_eq!(sess.sponsor, "Pixel Soda");
        assert_eq!(showings.len(), 1);
        assert!(showings[0].finalized);
        assert_eq!(showings[0].screenshot_blob.as_deref(), Some(b"fake-jpeg".as_slice()));
    }

    #[test]
    fn schema_has_separate_screenshot_table_and_open_showings_partial_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let has_shots_table: i64 = store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sponsor_showing_screenshots'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_shots_table, 1);
        let has_open_idx: i64 = store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_sponsor_showings_open'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(has_open_idx, 1);
    }

    #[test]
    fn upsert_session_updates_started_at_from_session_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut seconds = BTreeMap::new();
        seconds.insert("twitch".into(), 10);
        upsert_showing(
            &store,
            &ShowingCheckpoint {
                id: "sh-1".into(),
                session_id: "sess-1".into(),
                session_started_at: 5_000,
                sponsor_id: "sp-1".into(),
                sponsor_name: "Acme".into(),
                sponsor_label: "ad".into(),
                sponsor_language: "en".into(),
                started_at: 5_000,
                ended_at: Some(5_010),
                manual: false,
                planned_s: 10,
                seconds: seconds.clone(),
                viewers: BTreeMap::new(),
                clear_screenshot: false,
                finalized: true,
            },
        )
        .unwrap();
        upsert_session(&store, "sess-1", "sp-1", "Acme", "ad", "en", 1_000, None, 1, 1, &seconds, &BTreeMap::new())
            .unwrap();
        let (sess, _) = get_report(&store, "sess-1", "sp-1").unwrap().unwrap();
        assert_eq!(sess.started_at, 1_000);
    }

    #[test]
    fn save_image_db_failure_preserves_previous_image_and_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let created = create(&store, sample_new("Acme")).unwrap();
        let png = b"\x89PNG\r\n\x1a\nold-png";
        save_image(&store, &created.id, "image/png", png).unwrap();

        // Force the next DB UPDATE on sponsors to fail.
        store
            .write(|tx| {
                tx.execute(
                    "CREATE TRIGGER fail_sponsor_img_update BEFORE UPDATE ON sponsors
                     BEGIN SELECT RAISE(ABORT, 'simulated db write failure'); END;",
                    [],
                )?;
                Ok(())
            })
            .unwrap();

        let err = save_image(&store, &created.id, "image/jpeg", b"\xff\xd8\xff\xe0new-jpg");
        assert!(err.is_err());

        let (mime, bytes) = load_image(&store, &created.id).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, png);
        let tmp_count = fs::read_dir(image_dir(&store))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
            .count();
        assert_eq!(tmp_count, 0);
    }

    #[test]
    fn close_open_on_startup_reconciles_unfinalized_session_totals_from_showings() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut showing_secs = BTreeMap::new();
        showing_secs.insert("twitch".into(), 5);
        let mut showing_viewers = BTreeMap::new();
        showing_viewers.insert("twitch".into(), PlatformViewerSample { sum: 500, samples: 5 });
        upsert_showing(
            &store,
            &ShowingCheckpoint {
                id: "sh-1".into(),
                session_id: "sess-1".into(),
                session_started_at: 1_000,
                sponsor_id: "sp-1".into(),
                sponsor_name: "Acme".into(),
                sponsor_label: "ad".into(),
                sponsor_language: "en".into(),
                started_at: 1_000,
                ended_at: None,
                manual: false,
                planned_s: 15,
                seconds: showing_secs,
                viewers: showing_viewers,
                clear_screenshot: false,
                finalized: false,
            },
        )
        .unwrap();

        // Simulate stale session totals written ahead of showing checkpoint before a crash.
        let mut stale_secs = BTreeMap::new();
        stale_secs.insert("twitch".into(), 9);
        upsert_session(&store, "sess-1", "sp-1", "Acme", "ad", "en", 1_000, None, 1, 1, &stale_secs, &BTreeMap::new())
            .unwrap();

        close_open_on_startup(&store).unwrap();
        let (sess, showings) = get_report(&store, "sess-1", "sp-1").unwrap().unwrap();
        assert_eq!(sess.shown, 1);
        assert_eq!(sess.seconds.get("twitch").copied(), Some(5));
        assert_eq!(sess.seconds, showings[0].seconds);
        assert_eq!(sess.viewers.get("twitch").and_then(|v| v.average()), Some(100));
    }

    #[test]
    fn a_stream_closed_after_a_crash_ends_no_earlier_than_its_last_showing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .write(|tx| {
                tx.execute_batch(
                    "INSERT INTO sponsor_sessions (session_id, sponsor_id, sponsor_name, started_at, shown, updated_at)
                     VALUES ('s', 'sp', 'Acme', 1000, 1, 2000);
                     INSERT INTO sponsor_showings (id, session_id, sponsor_id, sponsor_name, sponsor_label, sponsor_language, started_at, checkpoint_at)
                     VALUES ('sh', 's', 'sp', 'Acme', 'ad', 'en', 1500, 9000);",
                )?;
                Ok(())
            })
            .unwrap();
        close_open_on_startup(&store).unwrap();
        let (sess, showings) = get_report(&store, "s", "sp").unwrap().unwrap();
        assert_eq!((showings[0].ended_at, sess.ended_at), (Some(9000), Some(9000)));
    }

    #[test]
    fn clear_screenshot_erases_physical_bytes_from_db_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let marker = b"PRIVATE_OOPS_SECRET_FRAME_BYTES_1234567890";
        let mut payload = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
        // Large enough to span overflow pages too (> 16 KB).
        for _ in 0..512 {
            payload.extend_from_slice(marker);
        }

        let ck = ShowingCheckpoint {
            id: "sh-secret".into(),
            session_id: "sess-secret".into(),
            session_started_at: 1_000,
            sponsor_id: "sp-1".into(),
            sponsor_name: "Acme".into(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 1_010,
            ended_at: Some(1_020),
            manual: false,
            planned_s: 10,
            seconds: BTreeMap::from([("twitch".into(), 10)]),
            viewers: BTreeMap::new(),
            clear_screenshot: false,
            finalized: true,
        };
        upsert_showing(&store, &ck).unwrap();
        save_showing_screenshot(&store, "sh-secret", "image/jpeg", &payload).unwrap();
        // Flush into main .db file first, then also test WAL bytes.
        store.checkpoint().unwrap();

        let ck_clear =
            ShowingCheckpoint { seconds: BTreeMap::from([("twitch".into(), 4)]), clear_screenshot: true, ..ck };
        upsert_showing(&store, &ck_clear).unwrap();

        let (_, showings) = get_report(&store, "sess-secret", "sp-1").unwrap().unwrap();
        assert_eq!(showings[0].screenshot_mime, None);
        assert_eq!(showings[0].screenshot_blob, None);

        for name in ["ferrocast.db", "ferrocast.db-wal", "ferrocast.db-shm"] {
            let p = dir.path().join(name);
            if p.exists() {
                let raw = fs::read(&p).unwrap();
                assert!(!raw.windows(marker.len()).any(|w| w == marker), "secret screenshot bytes leaked in {name}");
            }
        }

        // Also test un-checkpointed WAL bytes (never explicitly checkpointed before Oops clear).
        let marker2 = b"WAL_ONLY_SECRET_FRAME_BYTES_0987654321";
        let mut payload2 = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
        for _ in 0..128 {
            payload2.extend_from_slice(marker2);
        }
        let ck2 = ShowingCheckpoint {
            id: "sh-wal".into(),
            session_id: "sess-secret".into(),
            session_started_at: 1_000,
            sponsor_id: "sp-1".into(),
            sponsor_name: "Acme".into(),
            sponsor_label: "ad".into(),
            sponsor_language: "en".into(),
            started_at: 2_000,
            ended_at: Some(2_010),
            manual: false,
            planned_s: 10,
            seconds: BTreeMap::from([("twitch".into(), 10)]),
            viewers: BTreeMap::new(),
            clear_screenshot: false,
            finalized: true,
        };
        upsert_showing(&store, &ck2).unwrap();
        save_showing_screenshot(&store, "sh-wal", "image/jpeg", &payload2).unwrap();
        upsert_showing(&store, &ShowingCheckpoint { clear_screenshot: true, ..ck2 }).unwrap();
        for name in ["ferrocast.db", "ferrocast.db-wal", "ferrocast.db-shm"] {
            let p = dir.path().join(name);
            if p.exists() {
                let raw = fs::read(&p).unwrap();
                assert!(
                    !raw.windows(marker2.len()).any(|w| w == marker2),
                    "secret WAL screenshot bytes leaked in {name}"
                );
            }
        }
    }
}
