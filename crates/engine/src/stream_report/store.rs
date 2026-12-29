//! Atomic on-disk persistence for opt-in stream reports under `<data_dir>/stream-reports/`.
//!
//! All writes go via `write_atomic_raw` (temp file + sync + atomic rename). Damaged files are
//! logged briefly (without file paths or raw error strings) and never crash or block streams.
//! A damaged or unreadable `choice.json` fails closed ("send nothing").

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use ferrocast_store::durable::{backup_path, write_atomic_raw};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::body::{ChoiceState, ReportSnapshot, SystemProfile, is_hex_32};

pub(crate) const MAX_QUEUE: usize = 10;
pub(crate) const MAX_AGE_DAYS: i64 = 14;
const DAY_MS: i64 = 86_400_000;

const CHOICE_FILE: &str = "choice.json";
const CHECKPOINT_FILE: &str = "checkpoint.json";
const PREVIEW_FILE: &str = "preview.json";
const QUEUE_FILE: &str = "queue.json";

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct ChoiceRecord {
    pub choice: ChoiceState,
    #[serde(default)]
    pub asked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reporter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_forget: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to_forget_list: Vec<String>,
}

impl ChoiceRecord {
    pub(crate) fn has_pending_forgets(&self) -> bool {
        self.to_forget.is_some() || !self.to_forget_list.is_empty()
    }

    pub(crate) fn pending_forgets(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(id) = self.to_forget.as_ref() {
            out.push(id.clone());
        }
        for id in &self.to_forget_list {
            if !out.iter().any(|existing| existing == id) {
                out.push(id.clone());
            }
        }
        out
    }

    pub(crate) fn set_pending_forgets(&mut self, ids: Vec<String>) {
        let mut deduped = Vec::with_capacity(ids.len());
        for id in ids {
            if is_hex_32(&id) && !deduped.iter().any(|existing| existing == &id) {
                deduped.push(id);
            }
        }
        if deduped.is_empty() {
            self.to_forget = None;
            self.to_forget_list.clear();
        } else {
            self.to_forget = Some(deduped.remove(0));
            self.to_forget_list = deduped;
        }
    }

    pub(crate) fn mark_forgotten(&mut self, id: &str) -> bool {
        let mut remaining = self.pending_forgets();
        let before = remaining.len();
        remaining.retain(|x| x != id);
        if remaining.len() == before {
            return false;
        }
        self.set_pending_forgets(remaining);
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChoiceLoad {
    Loaded(ChoiceRecord),
    /// The file exists on disk but could not be read or parsed: fail closed (never send).
    Corrupt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CheckpointRecord {
    pub snap: ReportSnapshot,
    pub sys: SystemProfile,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredReport {
    pub id: String,
    pub ended_day: i64,
    pub body: Value,
}

pub(crate) fn stream_reports_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("stream-reports")
}

pub(crate) fn day_from_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS)
}

/// Generates 128 cryptographically random bits formatted as 32 lowercase hex characters.
pub(crate) fn generate_hex_id() -> Result<String, ()> {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        tracing::warn!("stream_report: random id generation failed");
        return Err(());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn ensure_dir(dir: &Path) -> Result<(), ()> {
    fs::create_dir_all(dir).map_err(|_| {
        tracing::warn!(file = "stream-reports", "couldn't create stream-reports directory");
    })
}

fn remove_with_backup(path: &Path, label: &'static str) -> bool {
    let bak = backup_path(path);
    let _ = fs::remove_file(&bak);
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Err(_) => {
            tracing::warn!(file = label, "couldn't remove stream-reports file");
            false
        }
    }
}

fn write_json_atomic<T: Serialize>(dir: &Path, name: &'static str, value: &T) -> bool {
    if ensure_dir(dir).is_err() {
        return false;
    }
    let Ok(bytes) = serde_json::to_vec(value) else {
        tracing::warn!(file = name, "couldn't serialize stream-reports file");
        return false;
    };
    let path = dir.join(name);
    if write_atomic_raw(&path, &bytes).is_err() {
        tracing::warn!(file = name, "couldn't write stream-reports file");
        return false;
    }
    true
}

pub(crate) fn load_choice(dir: &Path) -> ChoiceLoad {
    let path = dir.join(CHOICE_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return ChoiceLoad::Loaded(ChoiceRecord::default()),
        Err(_) => {
            tracing::warn!(file = CHOICE_FILE, "choice file unreadable; sending disabled");
            return ChoiceLoad::Corrupt;
        }
    };
    let Ok(rec) = serde_json::from_slice::<ChoiceRecord>(&bytes) else {
        tracing::warn!(file = CHOICE_FILE, "choice file damaged; sending disabled");
        return ChoiceLoad::Corrupt;
    };
    if rec.reporter.as_deref().is_some_and(|r| !is_hex_32(r))
        || rec.to_forget.as_deref().is_some_and(|r| !is_hex_32(r))
        || rec.to_forget_list.iter().any(|r| !is_hex_32(r))
    {
        tracing::warn!(file = CHOICE_FILE, "choice file failed id check; sending disabled");
        return ChoiceLoad::Corrupt;
    }
    ChoiceLoad::Loaded(rec)
}

pub(crate) fn save_choice(dir: &Path, rec: &ChoiceRecord) -> bool {
    write_json_atomic(dir, CHOICE_FILE, rec)
}

pub(crate) fn write_checkpoint(dir: &Path, cp: &CheckpointRecord) -> bool {
    write_json_atomic(dir, CHECKPOINT_FILE, cp)
}

pub(crate) fn remove_checkpoint(dir: &Path) -> bool {
    remove_with_backup(&dir.join(CHECKPOINT_FILE), CHECKPOINT_FILE)
}

/// Reads any existing checkpoint and removes it from disk BEFORE returning so a subsequent crash
/// between checkpoint removal and queueing can never report the same stream as both normal and unclean.
pub(crate) fn take_checkpoint(dir: &Path) -> Option<CheckpointRecord> {
    let path = dir.join(CHECKPOINT_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let _ = remove_with_backup(&path, CHECKPOINT_FILE);
            return None;
        }
        Err(_) => {
            tracing::warn!(file = CHECKPOINT_FILE, "checkpoint unreadable; skipping");
            let _ = remove_with_backup(&path, CHECKPOINT_FILE);
            return None;
        }
    };
    let _ = remove_with_backup(&path, CHECKPOINT_FILE);
    match serde_json::from_slice::<CheckpointRecord>(&bytes) {
        Ok(cp) if is_hex_32(&cp.snap.report_id) => Some(cp),
        _ => {
            tracing::warn!(file = CHECKPOINT_FILE, "checkpoint damaged; skipping");
            None
        }
    }
}

fn is_valid_stored_report(r: &StoredReport, today_day: i64) -> bool {
    if !is_hex_32(&r.id) {
        return false;
    }
    let age = today_day.saturating_sub(r.ended_day);
    if age > MAX_AGE_DAYS {
        return false;
    }
    let Some(obj) = r.body.as_object() else {
        return false;
    };
    obj.get("report_id").and_then(Value::as_str) == Some(r.id.as_str())
        && obj.get("reporter").and_then(Value::as_str).is_some_and(is_hex_32)
}

pub(crate) fn load_preview(dir: &Path, today_day: i64) -> Option<StoredReport> {
    let path = dir.join(PREVIEW_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => {
            tracing::warn!(file = PREVIEW_FILE, "preview unreadable; skipping");
            return None;
        }
    };
    match serde_json::from_slice::<StoredReport>(&bytes) {
        Ok(rep) if is_valid_stored_report(&rep, today_day) => Some(rep),
        Ok(_) => {
            let _ = remove_with_backup(&path, PREVIEW_FILE);
            None
        }
        Err(_) => {
            tracing::warn!(file = PREVIEW_FILE, "preview damaged; skipping");
            let _ = remove_with_backup(&path, PREVIEW_FILE);
            None
        }
    }
}

/// The report was made under the random id in use now. "Off" drops that id, so a report whose
/// file couldn't be deleted then never goes out after a later "on".
pub(crate) fn is_current_reporter(rep: &StoredReport, rec: &ChoiceRecord) -> bool {
    rec.reporter.is_some() && rep.body.get("reporter").and_then(Value::as_str) == rec.reporter.as_deref()
}

pub(crate) fn save_preview(dir: &Path, rep: &StoredReport) -> bool {
    write_json_atomic(dir, PREVIEW_FILE, rep)
}

pub(crate) fn remove_preview(dir: &Path) -> bool {
    remove_with_backup(&dir.join(PREVIEW_FILE), PREVIEW_FILE)
}

pub(crate) fn load_queue(dir: &Path, today_day: i64) -> Vec<StoredReport> {
    let path = dir.join(QUEUE_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            tracing::warn!(file = QUEUE_FILE, "queue unreadable; skipping");
            return Vec::new();
        }
    };
    let Ok(items) = serde_json::from_slice::<Vec<StoredReport>>(&bytes) else {
        tracing::warn!(file = QUEUE_FILE, "queue damaged; resetting empty");
        let _ = remove_with_backup(&path, QUEUE_FILE);
        return Vec::new();
    };
    prune_queue(items, today_day)
}

pub(crate) fn prune_queue(items: Vec<StoredReport>, today_day: i64) -> Vec<StoredReport> {
    let mut out: Vec<StoredReport> = Vec::with_capacity(items.len().min(MAX_QUEUE));
    for item in items {
        if !is_valid_stored_report(&item, today_day) {
            continue;
        }
        if out.iter().any(|existing| existing.id == item.id) {
            continue;
        }
        out.push(item);
    }
    if out.len() > MAX_QUEUE {
        let drop_n = out.len() - MAX_QUEUE;
        out.drain(..drop_n);
    }
    out
}

pub(crate) fn save_queue(dir: &Path, items: &[StoredReport]) -> bool {
    write_json_atomic(dir, QUEUE_FILE, &items)
}

pub(crate) fn clear_queue(dir: &Path) -> bool {
    remove_with_backup(&dir.join(QUEUE_FILE), QUEUE_FILE)
}

/// Persists `preview` and (only when `enqueue` is true) appends it to `queue`.
/// Note: callers MUST remove `checkpoint.json` before invoking this.
pub(crate) fn persist_completed_report(dir: &Path, rep: &StoredReport, today_day: i64, enqueue: bool) {
    let _ = save_preview(dir, rep);
    if enqueue {
        let mut q = load_queue(dir, today_day);
        q.push(rep.clone());
        let pruned = prune_queue(q, today_day);
        let _ = save_queue(dir, &pruned);
    }
}
