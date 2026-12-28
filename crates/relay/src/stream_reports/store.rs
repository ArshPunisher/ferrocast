//! Stream reports and daily health totals tables (migration 24).
//!
//! - `stream_reports`: one row per accepted stream report, kept for 90 days (capped at 500,000
//!   rows, oldest day first out). Stores `day` (`YYYY-MM-DD` = received day minus `age_days`) and
//!   `received_day`, never a time of day, never an install id, and never the raw `reporter` (only
//!   its SHA-256 `reporter_hash`).
//! - `health_days`: daily aggregate totals `(day, name, value, count)` with no ids. Days older
//!   than 15 days are frozen here once (`name = 'frozen'`) so later `forget` calls and 90-day
//!   pruning never alter frozen history. GitHub release download counts live here too.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::Db;
use crate::quota::{civil, days_from_civil};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS stream_reports (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    report_id TEXT NOT NULL UNIQUE,
    reporter_hash TEXT NOT NULL,
    day TEXT NOT NULL,
    received_day TEXT NOT NULL,
    schema_version INTEGER NOT NULL,
    version TEXT NOT NULL,
    os TEXT NOT NULL,
    os_version TEXT,
    arch TEXT NOT NULL,
    cpu_cores INTEGER,
    memory_gb INTEGER,
    gpu TEXT,
    gpu_vendor TEXT,
    via TEXT NOT NULL,
    age_days INTEGER NOT NULL,
    minutes INTEGER NOT NULL,
    end_reason TEXT NOT NULL,
    width INTEGER,
    height INTEGER,
    fps INTEGER,
    vertical INTEGER,
    encoder TEXT,
    codec TEXT,
    frames INTEGER,
    late INTEGER,
    skipped INTEGER,
    engine_restarts INTEGER,
    source_restarts INTEGER,
    cpu_avg INTEGER,
    cpu_peak INTEGER,
    gpu_avg INTEGER,
    gpu_peak INTEGER,
    memory_peak_mb INTEGER,
    destinations TEXT NOT NULL,
    problems TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS stream_reports_day ON stream_reports(day DESC, seq DESC);
CREATE INDEX IF NOT EXISTS stream_reports_reporter ON stream_reports(reporter_hash, received_day);
CREATE INDEX IF NOT EXISTS stream_reports_received ON stream_reports(received_day);
CREATE TABLE IF NOT EXISTS health_days (
    day TEXT NOT NULL,
    name TEXT NOT NULL,
    value TEXT NOT NULL,
    count INTEGER NOT NULL,
    PRIMARY KEY (day, name, value)
) WITHOUT ROWID;
";

pub(crate) const DAY_MS: i64 = 86_400_000;
const MAX_HEALTH_VALUES_PER_DAY: usize = 50;

/// Fixed list of problems computed by the relay when storing a report.
pub const PROBLEMS: [&str; 8] = [
    "late_frames",
    "skipped_frames",
    "dropped_frames",
    "reconnects",
    "high_cpu",
    "high_gpu",
    "failed_start",
    "unclean_end",
];

pub const OS_LIST: [&str; 3] = ["macos", "windows", "linux"];
pub const PLATFORMS: [&str; 4] = ["twitch", "youtube", "kick", "custom"];

/// Converts Unix milliseconds into a UTC day number (days since 1970-01-01).
pub(crate) fn day_num_from_ms(ms: i64) -> i64 {
    ms.div_euclid(DAY_MS)
}

/// Formats a UTC day number as `YYYY-MM-DD`.
pub(crate) fn format_day(day_num: i64) -> String {
    let (y, m, d) = civil(day_num);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parses a strict `YYYY-MM-DD` string into a UTC day number.
pub(crate) fn parse_day(s: &str) -> Option<i64> {
    if s.len() != 10 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let num = days_from_civil(y, m, d);
    (format_day(num) == s).then_some(num)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Semver {
    major: u32,
    minor: u32,
    patch: u32,
    pre: Vec<PrePart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrePart {
    Num(u64),
    Str(String),
}

impl Ord for PrePart {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (PrePart::Num(a), PrePart::Num(b)) => a.cmp(b),
            (PrePart::Num(_), PrePart::Str(_)) => Ordering::Less,
            (PrePart::Str(_), PrePart::Num(_)) => Ordering::Greater,
            (PrePart::Str(a), PrePart::Str(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PrePart {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            }
        })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_u32_part(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 4 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}

/// Parses a Ferrocast-shaped version (`4.5.0` or `4.5.0-beta.1`, max 32 chars).
pub(crate) fn parse_semver(s: &str) -> Option<Semver> {
    if s.is_empty() || s.len() > 32 || !s.is_ascii() {
        return None;
    }
    let (core, pre_raw) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let (Some(ma), Some(mi), Some(pa), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    let (major, minor, patch) = (parse_u32_part(ma)?, parse_u32_part(mi)?, parse_u32_part(pa)?);
    let mut pre = Vec::new();
    if let Some(p) = pre_raw {
        if p.is_empty() {
            return None;
        }
        for seg in p.split('.') {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) {
                if seg.len() > 1 && seg.starts_with('0') {
                    return None;
                }
                pre.push(PrePart::Num(seg.parse().ok()?));
            } else {
                pre.push(PrePart::Str(seg.to_string()));
            }
        }
    }
    Some(Semver { major, minor, patch, pre })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Destination {
    pub platform: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnects: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kbps_avg: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default)]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ValidReport {
    pub report_id: String,
    pub reporter_hash: String,
    pub schema_version: i64,
    pub version: String,
    pub os: String,
    pub os_version: Option<String>,
    pub arch: String,
    pub cpu_cores: Option<i64>,
    pub memory_gb: Option<i64>,
    pub gpu: Option<String>,
    pub gpu_vendor: Option<String>,
    pub via: String,
    pub age_days: i64,
    pub minutes: i64,
    pub end_reason: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<i64>,
    pub vertical: Option<bool>,
    pub encoder: Option<String>,
    pub codec: Option<String>,
    pub frames: Option<i64>,
    pub late: Option<i64>,
    pub skipped: Option<i64>,
    pub engine_restarts: Option<i64>,
    pub source_restarts: Option<i64>,
    pub cpu_avg: Option<i64>,
    pub cpu_peak: Option<i64>,
    pub gpu_avg: Option<i64>,
    pub gpu_peak: Option<i64>,
    pub memory_peak_mb: Option<i64>,
    pub destinations: Vec<Destination>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredReport {
    pub seq: i64,
    pub report_id: String,
    pub reporter_hash: String,
    pub day: String,
    pub schema_version: i64,
    pub version: String,
    pub os: String,
    pub os_version: Option<String>,
    pub arch: String,
    pub cpu_cores: Option<i64>,
    pub memory_gb: Option<i64>,
    pub gpu: Option<String>,
    pub gpu_vendor: Option<String>,
    pub via: String,
    pub age_days: i64,
    pub minutes: i64,
    pub end_reason: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub fps: Option<i64>,
    pub vertical: Option<bool>,
    pub encoder: Option<String>,
    pub codec: Option<String>,
    pub frames: Option<i64>,
    pub late: Option<i64>,
    pub skipped: Option<i64>,
    pub engine_restarts: Option<i64>,
    pub source_restarts: Option<i64>,
    pub cpu_avg: Option<i64>,
    pub cpu_peak: Option<i64>,
    pub gpu_avg: Option<i64>,
    pub gpu_peak: Option<i64>,
    pub memory_peak_mb: Option<i64>,
    pub destinations: Vec<Destination>,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AddOutcome {
    Inserted { day: String },
    DuplicateSameReporter { day: String },
    ConflictOtherReporter,
    GlobalCap,
    ReporterCap,
}

#[derive(Debug, Default)]
pub(crate) struct ReportFilter {
    pub problem: Option<String>,
    pub version: Option<String>,
    pub os: Option<String>,
    pub before: Option<(String, i64)>,
    pub limit: i64,
}

const REPORT_COLS: &str = "seq, report_id, reporter_hash, day, schema_version, version, os, os_version, arch,
    cpu_cores, memory_gb, gpu, gpu_vendor, via, age_days, minutes, end_reason, width, height, fps, vertical,
    encoder, codec, frames, late, skipped, engine_restarts, source_restarts, cpu_avg, cpu_peak, gpu_avg,
    gpu_peak, memory_peak_mb, destinations, problems";

fn stored_report_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredReport> {
    let vert: Option<i64> = r.get(20)?;
    let dest_json: String = r.get(33)?;
    let prob_json: String = r.get(34)?;
    Ok(StoredReport {
        seq: r.get(0)?,
        report_id: r.get(1)?,
        reporter_hash: r.get(2)?,
        day: r.get(3)?,
        schema_version: r.get(4)?,
        version: r.get(5)?,
        os: r.get(6)?,
        os_version: r.get(7)?,
        arch: r.get(8)?,
        cpu_cores: r.get(9)?,
        memory_gb: r.get(10)?,
        gpu: r.get(11)?,
        gpu_vendor: r.get(12)?,
        via: r.get(13)?,
        age_days: r.get(14)?,
        minutes: r.get(15)?,
        end_reason: r.get(16)?,
        width: r.get(17)?,
        height: r.get(18)?,
        fps: r.get(19)?,
        vertical: vert.map(|v| v != 0),
        encoder: r.get(21)?,
        codec: r.get(22)?,
        frames: r.get(23)?,
        late: r.get(24)?,
        skipped: r.get(25)?,
        engine_restarts: r.get(26)?,
        source_restarts: r.get(27)?,
        cpu_avg: r.get(28)?,
        cpu_peak: r.get(29)?,
        gpu_avg: r.get(30)?,
        gpu_peak: r.get(31)?,
        memory_peak_mb: r.get(32)?,
        destinations: serde_json::from_str(&dest_json).unwrap_or_default(),
        problems: serde_json::from_str(&prob_json).unwrap_or_default(),
    })
}

/// Evaluates `[eligible; 8]` and `[hit; 8]` matching [`PROBLEMS`] order.
pub(crate) fn evaluate_problems(
    frames: Option<i64>,
    late: Option<i64>,
    skipped: Option<i64>,
    cpu_avg: Option<i64>,
    gpu_avg: Option<i64>,
    end_reason: &str,
    destinations: &[Destination],
) -> ([bool; 8], [bool; 8]) {
    let mut eligible = [false; 8];
    let mut hit = [false; 8];

    if let (Some(f), Some(l)) = (frames, late)
        && f >= 1000
    {
        eligible[0] = true;
        hit[0] = i128::from(l) * 100 > i128::from(f);
    }
    if let (Some(f), Some(s)) = (frames, skipped)
        && f >= 1000
    {
        eligible[1] = true;
        hit[1] = i128::from(s) * 100 > i128::from(f);
    }
    for d in destinations {
        if let (Some(sent), Some(dropped)) = (d.sent, d.dropped) {
            let total = sent.saturating_add(dropped);
            if total >= 100 {
                eligible[2] = true;
                if i128::from(dropped) * 100 > i128::from(total) {
                    hit[2] = true;
                }
            }
        }
        if let Some(reconn) = d.reconnects {
            eligible[3] = true;
            if reconn >= 3 {
                hit[3] = true;
            }
        }
    }
    if let Some(cpu) = cpu_avg {
        eligible[4] = true;
        hit[4] = cpu > 85;
    }
    if let Some(gpu) = gpu_avg {
        eligible[5] = true;
        hit[5] = gpu > 90;
    }
    eligible[6] = true;
    hit[6] = end_reason == "failed_start";
    eligible[7] = true;
    hit[7] = end_reason == "unclean";

    (eligible, hit)
}

/// Computes the problem list to store on ingestion.
pub(crate) fn compute_problems(
    frames: Option<i64>,
    late: Option<i64>,
    skipped: Option<i64>,
    cpu_avg: Option<i64>,
    gpu_avg: Option<i64>,
    end_reason: &str,
    destinations: &[Destination],
) -> Vec<String> {
    let (_, hit) = evaluate_problems(frames, late, skipped, cpu_avg, gpu_avg, end_reason, destinations);
    PROBLEMS.iter().zip(hit).filter(|(_, h)| *h).map(|(name, _)| (*name).to_string()).collect()
}

/// Caps distinct values per `(day, name)` at `max`, keeping top counts and folding any overflow into
/// `"other"`.
pub(crate) fn cap_bucket_values(mut counts: BTreeMap<String, i64>, max: usize) -> Vec<(String, i64)> {
    let mut other = counts.remove("other").unwrap_or(0);
    let mut entries: Vec<(String, i64)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let limit = if other > 0 || entries.len() > max { max.saturating_sub(1) } else { entries.len() };
    if entries.len() > limit {
        for (_, c) in entries.drain(limit..) {
            other += c;
        }
    }
    if other > 0 {
        entries.push(("other".to_string(), other));
    }
    entries
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn share_opt(hits: i64, eligible: i64) -> Option<f64> {
    if eligible > 0 { Some(round4(hits as f64 / eligible as f64)) } else { None }
}

fn intern(map: &mut HashMap<String, usize>, s: &str) -> usize {
    if let Some(&id) = map.get(s) {
        return id;
    }
    let id = map.len();
    map.insert(s.to_string(), id);
    id
}

fn write_health_day_group(
    tx: &Transaction<'_>,
    day: &str,
    name: &str,
    counts: BTreeMap<String, i64>,
) -> rusqlite::Result<()> {
    for (value, count) in cap_bucket_values(counts, MAX_HEALTH_VALUES_PER_DAY) {
        tx.execute(
            "INSERT OR IGNORE INTO health_days (day, name, value, count) VALUES (?1, ?2, ?3, ?4)",
            params![day, name, value, count],
        )?;
    }
    Ok(())
}

/// Freezes every unfrozen day strictly older than `freeze_before_day` (`day < freeze_before_day`).
fn freeze_unfrozen_before_tx(tx: &Transaction<'_>, freeze_before_day: &str) -> rusqlite::Result<()> {
    let min_day: Option<String> =
        tx.query_row("SELECT MIN(day) FROM stream_reports WHERE day < ?1", [freeze_before_day], |r| r.get(0))?;
    let Some(min_day) = min_day else {
        return Ok(());
    };
    let (Some(min_num), Some(cutoff_num)) = (parse_day(&min_day), parse_day(freeze_before_day)) else {
        return Ok(());
    };
    if min_num >= cutoff_num {
        return Ok(());
    }

    let mut frozen: HashSet<String> = HashSet::new();
    {
        let mut st = tx.prepare("SELECT day FROM health_days WHERE name = 'frozen' AND day >= ?1 AND day < ?2")?;
        let rows = st.query_map(params![min_day, freeze_before_day], |r| r.get::<_, String>(0))?;
        for r in rows {
            frozen.insert(r?);
        }
    }

    // Collect every day with rows (< freeze_before_day) plus the contiguous recent 90-day range
    // so rolling 7d/28d people totals on quiet days stay frozen too.
    let mut candidate_days: BTreeMap<i64, String> = BTreeMap::new();
    {
        let mut st = tx.prepare("SELECT DISTINCT day FROM stream_reports WHERE day < ?1")?;
        let rows = st.query_map([freeze_before_day], |r| r.get::<_, String>(0))?;
        for r in rows {
            let d_str = r?;
            if let Some(n) = parse_day(&d_str) {
                candidate_days.insert(n, d_str);
            }
        }
    }
    let recent_start = min_num.max(cutoff_num - 90);
    for n in recent_start..cutoff_num {
        candidate_days.entry(n).or_insert_with(|| format_day(n));
    }

    for (d_num, d_str) in candidate_days {
        if !frozen.contains(&d_str) {
            freeze_single_day_tx(tx, d_num, &d_str)?;
        }
    }
    Ok(())
}

fn freeze_single_day_tx(tx: &Transaction<'_>, d_num: i64, d_str: &str) -> rusqlite::Result<()> {
    let mut total_reports: i64 = 0;
    let mut total_minutes: i64 = 0;
    let mut os_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut platform_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut version_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut via_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut end_counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut problem_hits = [0i64; 8];
    let mut problem_elig = [0i64; 8];
    let mut problem_people: [HashSet<String>; 8] = Default::default();

    {
        let mut st = tx.prepare(
            "SELECT reporter_hash, version, os, via, minutes, end_reason, frames, late, skipped, cpu_avg, gpu_avg, destinations
             FROM stream_reports WHERE day = ?1",
        )?;
        let mut rows = st.query([d_str])?;
        while let Some(row) = rows.next()? {
            let reporter_hash: String = row.get(0)?;
            let version: String = row.get(1)?;
            let os: String = row.get(2)?;
            let via: String = row.get(3)?;
            let minutes: i64 = row.get(4)?;
            let end_reason: String = row.get(5)?;
            let frames: Option<i64> = row.get(6)?;
            let late: Option<i64> = row.get(7)?;
            let skipped: Option<i64> = row.get(8)?;
            let cpu_avg: Option<i64> = row.get(9)?;
            let gpu_avg: Option<i64> = row.get(10)?;
            let dest_json: String = row.get(11)?;
            let dests: Vec<Destination> = serde_json::from_str(&dest_json).unwrap_or_default();

            total_reports += 1;
            total_minutes += minutes;

            let os_val = if OS_LIST.contains(&os.as_str()) { os } else { "other".to_string() };
            *os_counts.entry(os_val).or_default() += 1;

            let ver_val = if parse_semver(&version).is_some() { version } else { "other".to_string() };
            *version_counts.entry(ver_val).or_default() += 1;

            let via_val = if matches!(via.as_str(), "ferrocast" | "obs") { via } else { "other".to_string() };
            *via_counts.entry(via_val).or_default() += 1;

            let end_val = if matches!(end_reason.as_str(), "normal" | "failed_start" | "unclean") {
                end_reason.clone()
            } else {
                "other".to_string()
            };
            *end_counts.entry(end_val).or_default() += 1;

            let mut seen_platforms = HashSet::new();
            for d in &dests {
                let p = if PLATFORMS.contains(&d.platform.as_str()) { d.platform.as_str() } else { "other" };
                if seen_platforms.insert(p) {
                    *platform_counts.entry(p.to_string()).or_default() += 1;
                }
            }

            let (elig, hit) = evaluate_problems(frames, late, skipped, cpu_avg, gpu_avg, &end_reason, &dests);
            for i in 0..8 {
                if elig[i] {
                    problem_elig[i] += 1;
                }
                if hit[i] {
                    problem_hits[i] += 1;
                    problem_people[i].insert(reporter_hash.clone());
                }
            }
        }
    }

    let people_day: i64 =
        tx.query_row("SELECT COUNT(DISTINCT reporter_hash) FROM stream_reports WHERE day = ?1", [d_str], |r| r.get(0))?;
    let week_start = format_day(d_num - 6);
    let people_week: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT reporter_hash) FROM stream_reports WHERE day >= ?1 AND day <= ?2",
        params![week_start, d_str],
        |r| r.get(0),
    )?;
    let d28_start = format_day(d_num - 27);
    let people_28d: i64 = tx.query_row(
        "SELECT COUNT(DISTINCT reporter_hash) FROM stream_reports WHERE day >= ?1 AND day <= ?2",
        params![d28_start, d_str],
        |r| r.get(0),
    )?;

    for (name, value, count) in [
        ("frozen", "1", 1),
        ("totals", "reports", total_reports),
        ("totals", "minutes", total_minutes),
        ("people", "day", people_day),
        ("people", "week", people_week),
        ("people", "28d", people_28d),
    ] {
        tx.execute(
            "INSERT OR IGNORE INTO health_days (day, name, value, count) VALUES (?1, ?2, ?3, ?4)",
            params![d_str, name, value, count],
        )?;
    }

    write_health_day_group(tx, d_str, "os", os_counts)?;
    write_health_day_group(tx, d_str, "platform", platform_counts)?;
    write_health_day_group(tx, d_str, "version", version_counts)?;
    write_health_day_group(tx, d_str, "via", via_counts)?;
    write_health_day_group(tx, d_str, "end", end_counts)?;

    for (i, prob) in PROBLEMS.iter().enumerate() {
        tx.execute(
            "INSERT OR IGNORE INTO health_days (day, name, value, count) VALUES (?1, 'problem', ?2, ?3)",
            params![d_str, *prob, problem_hits[i]],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO health_days (day, name, value, count) VALUES (?1, 'problem_eligible', ?2, ?3)",
            params![d_str, *prob, problem_elig[i]],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO health_days (day, name, value, count) VALUES (?1, 'problem_people_day', ?2, ?3)",
            params![d_str, *prob, i64::try_from(problem_people[i].len()).unwrap_or(i64::MAX)],
        )?;
    }

    Ok(())
}

#[derive(Default)]
struct HealthDayData {
    frozen: bool,
    reports: i64,
    minutes: i64,
    people_day: i64,
    people_week: i64,
    people_28d: i64,
    downloads: Option<i64>,
    os: HashMap<String, i64>,
    platforms: HashMap<String, i64>,
    versions: HashMap<String, i64>,
    problem_hits: [i64; 8],
    problem_elig: [i64; 8],
}

fn load_health_days_map(
    conn: &Connection,
    from_day: &str,
    to_day: &str,
) -> rusqlite::Result<HashMap<String, HealthDayData>> {
    let mut map: HashMap<String, HealthDayData> = HashMap::new();
    let mut st = conn.prepare("SELECT day, name, value, count FROM health_days WHERE day >= ?1 AND day <= ?2")?;
    let mut rows = st.query(params![from_day, to_day])?;
    while let Some(r) = rows.next()? {
        let day: String = r.get(0)?;
        let name: String = r.get(1)?;
        let value: String = r.get(2)?;
        let count: i64 = r.get(3)?;
        let entry = map.entry(day).or_default();
        match (name.as_str(), value.as_str()) {
            ("frozen", _) => entry.frozen = true,
            ("totals", "reports") => entry.reports = count,
            ("totals", "minutes") => entry.minutes = count,
            ("people", "day") => entry.people_day = count,
            ("people", "week") => entry.people_week = count,
            ("people", "28d") => entry.people_28d = count,
            ("github_downloads", "total") => entry.downloads = Some(count),
            ("os", _) => {
                entry.os.insert(value, count);
            }
            ("platform", _) => {
                entry.platforms.insert(value, count);
            }
            ("version", _) => {
                entry.versions.insert(value, count);
            }
            ("problem", _) => {
                if let Some(idx) = PROBLEMS.iter().position(|p| *p == value) {
                    entry.problem_hits[idx] = count;
                }
            }
            ("problem_eligible", _) => {
                if let Some(idx) = PROBLEMS.iter().position(|p| *p == value) {
                    entry.problem_elig[idx] = count;
                }
            }
            _ => {}
        }
    }
    Ok(map)
}

fn build_rolling_people(
    day_reporters: &HashMap<i64, HashSet<usize>>,
    start_num: i64,
    end_num: i64,
    window_len: i64,
) -> HashMap<i64, i64> {
    let mut out = HashMap::new();
    let mut counts: HashMap<usize, usize> = HashMap::new();
    let scan_start = start_num - (window_len - 1);
    for d in scan_start..=end_num {
        if let Some(reps) = day_reporters.get(&d) {
            for &id in reps {
                *counts.entry(id).or_default() += 1;
            }
        }
        let drop_day = d - window_len;
        if let Some(old_reps) = day_reporters.get(&drop_day) {
            for &id in old_reps {
                if let Some(c) = counts.get_mut(&id) {
                    *c -= 1;
                    if *c == 0 {
                        counts.remove(&id);
                    }
                }
            }
        }
        if d >= start_num {
            out.insert(d, i64::try_from(counts.len()).unwrap_or(i64::MAX));
        }
    }
    out
}

#[derive(Default)]
struct FacetStat {
    streams: i64,
    people: HashSet<usize>,
}

#[derive(Default)]
struct VersionDetail {
    streams: i64,
    people: HashSet<usize>,
    prob_people: [HashSet<usize>; 8],
    prob_elig_people: [HashSet<usize>; 8],
}

fn facet_list(map: HashMap<String, FacetStat>, limit: usize) -> Vec<Value> {
    let mut items: Vec<(String, i64, i64)> =
        map.into_iter().map(|(v, st)| (v, st.streams, i64::try_from(st.people.len()).unwrap_or(i64::MAX))).collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
    items.truncate(limit);
    items
        .into_iter()
        .map(|(value, streams, people)| json!({ "value": value, "streams": streams, "people": people }))
        .collect()
}

fn version_comparison_json(version_details: HashMap<String, VersionDetail>, min_compare_people: i64) -> Value {
    let mut parsed: Vec<(Semver, String, VersionDetail)> =
        version_details.into_iter().filter_map(|(v, d)| parse_semver(&v).map(|sv| (sv, v, d))).collect();
    parsed.sort_by(|a, b| b.0.cmp(&a.0));

    let v_summary = |v: &str, d: &VersionDetail| {
        json!({
            "version": v,
            "people": i64::try_from(d.people.len()).unwrap_or(i64::MAX),
            "streams": d.streams,
        })
    };

    if parsed.len() < 2 {
        return json!({
            "ready": false,
            "min_people": min_compare_people,
            "reason": format!("Need at least two versions with {min_compare_people} or more people each to compare."),
            "newest": parsed.first().map(|(_, v, d)| v_summary(v, d)),
            "previous": null,
            "problems": [],
        });
    }

    let (_, new_ver, new_det) = &parsed[0];
    let (_, prev_ver, prev_det) = &parsed[1];
    let new_people = i64::try_from(new_det.people.len()).unwrap_or(i64::MAX);
    let prev_people = i64::try_from(prev_det.people.len()).unwrap_or(i64::MAX);

    if new_people < min_compare_people || prev_people < min_compare_people {
        return json!({
            "ready": false,
            "min_people": min_compare_people,
            "reason": format!(
                "Need at least {min_compare_people} people in both versions to compare ({new_ver}: {new_people}, {prev_ver}: {prev_people})."
            ),
            "newest": v_summary(new_ver, new_det),
            "previous": v_summary(prev_ver, prev_det),
            "problems": [],
        });
    }

    let problems: Vec<Value> = PROBLEMS
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let np = i64::try_from(new_det.prob_people[i].len()).unwrap_or(i64::MAX);
            let ne = i64::try_from(new_det.prob_elig_people[i].len()).unwrap_or(i64::MAX);
            let pp = i64::try_from(prev_det.prob_people[i].len()).unwrap_or(i64::MAX);
            let pe = i64::try_from(prev_det.prob_elig_people[i].len()).unwrap_or(i64::MAX);
            let ns = share_opt(np, ne);
            let ps = share_opt(pp, pe);
            let delta = match (ns, ps) {
                (Some(a), Some(b)) => Some(round4(a - b)),
                _ => None,
            };
            json!({
                "problem": *p,
                "newest_people": np,
                "newest_eligible_people": ne,
                "newest_share": ns,
                "previous_people": pp,
                "previous_eligible_people": pe,
                "previous_share": ps,
                "delta": delta,
            })
        })
        .collect();

    json!({
        "ready": true,
        "min_people": min_compare_people,
        "reason": null,
        "newest": v_summary(new_ver, new_det),
        "previous": v_summary(prev_ver, prev_det),
        "problems": problems,
    })
}

impl Db {
    /// Atomically checks idempotency and DB limits, inserts the report, and enforces the row cap.
    pub(crate) fn stream_report_add(
        &self,
        r: &ValidReport,
        received_day_num: i64,
        limits: &super::Limits,
    ) -> rusqlite::Result<AddOutcome> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing: Option<(String, String)> = tx
            .query_row("SELECT reporter_hash, day FROM stream_reports WHERE report_id = ?1", [&r.report_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        if let Some((hash, day)) = existing {
            if hash == r.reporter_hash {
                return Ok(AddOutcome::DuplicateSameReporter { day });
            }
            return Ok(AddOutcome::ConflictOtherReporter);
        }

        let received_day = format_day(received_day_num);
        let global_count: i64 =
            tx.query_row("SELECT COUNT(*) FROM stream_reports WHERE received_day = ?1", [&received_day], |row| {
                row.get(0)
            })?;
        if global_count >= limits.global_day {
            return Ok(AddOutcome::GlobalCap);
        }

        let rep_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM stream_reports WHERE reporter_hash = ?1 AND received_day = ?2",
            params![&r.reporter_hash, &received_day],
            |row| row.get(0),
        )?;
        if rep_count >= limits.per_reporter_day {
            return Ok(AddOutcome::ReporterCap);
        }

        let day = format_day(received_day_num - r.age_days);
        let dests_json = serde_json::to_string(&r.destinations).unwrap_or_else(|_| "[]".to_string());
        let probs_json = serde_json::to_string(&r.problems).unwrap_or_else(|_| "[]".to_string());
        let vertical_int = r.vertical.map(i64::from);

        tx.execute(
            "INSERT INTO stream_reports (
                report_id, reporter_hash, day, received_day, schema_version, version, os, os_version,
                arch, cpu_cores, memory_gb, gpu, gpu_vendor, via, age_days, minutes, end_reason,
                width, height, fps, vertical, encoder, codec, frames, late, skipped,
                engine_restarts, source_restarts, cpu_avg, cpu_peak, gpu_avg, gpu_peak,
                memory_peak_mb, destinations, problems
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26,
                ?27, ?28, ?29, ?30, ?31, ?32,
                ?33, ?34, ?35
            )",
            params![
                r.report_id,
                r.reporter_hash,
                day,
                received_day,
                r.schema_version,
                r.version,
                r.os,
                r.os_version,
                r.arch,
                r.cpu_cores,
                r.memory_gb,
                r.gpu,
                r.gpu_vendor,
                r.via,
                r.age_days,
                r.minutes,
                r.end_reason,
                r.width,
                r.height,
                r.fps,
                vertical_int,
                r.encoder,
                r.codec,
                r.frames,
                r.late,
                r.skipped,
                r.engine_restarts,
                r.source_restarts,
                r.cpu_avg,
                r.cpu_peak,
                r.gpu_avg,
                r.gpu_peak,
                r.memory_peak_mb,
                dests_json,
                probs_json,
            ],
        )?;

        let total: i64 = tx.query_row("SELECT COUNT(*) FROM stream_reports", [], |row| row.get(0))?;
        let over = total - limits.max_rows;
        if over > 0 {
            let freeze_cutoff = format_day(received_day_num - limits.freeze_after_days);
            freeze_unfrozen_before_tx(&tx, &freeze_cutoff)?;
            tx.execute(
                "DELETE FROM stream_reports WHERE seq IN (SELECT seq FROM stream_reports ORDER BY day ASC, seq ASC LIMIT ?1)",
                [over],
            )?;
        }

        tx.commit()?;
        Ok(AddOutcome::Inserted { day })
    }

    /// Deletes all rows in `stream_reports` for `reporter_hash`. Frozen `health_days` stay untouched.
    pub(crate) fn stream_report_forget(&self, reporter_hash: &str) -> rusqlite::Result<usize> {
        self.c().execute("DELETE FROM stream_reports WHERE reporter_hash = ?1", [reporter_hash])
    }

    /// Freezes days older than `freeze_after_days` into `health_days`, deletes rows older than
    /// `retain_days`, and enforces `max_rows`.
    pub(crate) fn stream_report_sweep(&self, today_num: i64, limits: &super::Limits) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let freeze_before = format_day(today_num - limits.freeze_after_days);
        freeze_unfrozen_before_tx(&tx, &freeze_before)?;
        let prune_before = format_day(today_num - limits.retain_days);
        tx.execute("DELETE FROM stream_reports WHERE day < ?1", [&prune_before])?;
        let total: i64 = tx.query_row("SELECT COUNT(*) FROM stream_reports", [], |row| row.get(0))?;
        let over = total - limits.max_rows;
        if over > 0 {
            tx.execute(
                "DELETE FROM stream_reports WHERE seq IN (SELECT seq FROM stream_reports ORDER BY day ASC, seq ASC LIMIT ?1)",
                [over],
            )?;
        }
        tx.commit()
    }

    pub(crate) fn health_github_done(&self, day: &str) -> rusqlite::Result<bool> {
        self.c().query_row(
            "SELECT EXISTS(SELECT 1 FROM health_days WHERE day = ?1 AND name = 'github_downloads' AND value = 'total')",
            [day],
            |r| r.get(0),
        )
    }

    pub(crate) fn health_save_github_downloads(
        &self,
        day: &str,
        total: i64,
        by_version: BTreeMap<String, i64>,
    ) -> rusqlite::Result<()> {
        let mut c = self.c();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO health_days (day, name, value, count) VALUES (?1, 'github_downloads', 'total', ?2)
             ON CONFLICT (day, name, value) DO UPDATE SET count = excluded.count",
            params![day, total],
        )?;
        for (value, count) in cap_bucket_values(by_version, MAX_HEALTH_VALUES_PER_DAY) {
            tx.execute(
                "INSERT INTO health_days (day, name, value, count) VALUES (?1, 'github_downloads_version', ?2, ?3)
                 ON CONFLICT (day, name, value) DO UPDATE SET count = excluded.count",
                params![day, value, count],
            )?;
        }
        tx.commit()
    }

    /// Lists reports matching filters, tie-safe ordered by `day DESC, seq DESC`.
    pub(crate) fn stream_reports_list(&self, f: &ReportFilter) -> rusqlite::Result<Vec<StoredReport>> {
        let c = self.c();
        let problem_pat = f.problem.as_ref().map(|p| format!("\"{p}\""));
        let (b_day, b_seq) = match &f.before {
            Some((d, s)) => (Some(d.as_str()), Some(*s)),
            None => (None, None),
        };
        let mut st = c.prepare(&format!(
            "SELECT {REPORT_COLS} FROM stream_reports
             WHERE (?1 IS NULL OR instr(problems, ?1) > 0)
               AND (?2 IS NULL OR version = ?2)
               AND (?3 IS NULL OR os = ?3)
               AND (?4 IS NULL OR day < ?4 OR (day = ?4 AND seq < ?5))
             ORDER BY day DESC, seq DESC LIMIT ?6"
        ))?;
        let rows = st.query_map(params![problem_pat, f.version, f.os, b_day, b_seq, f.limit + 1], stored_report_row)?;
        rows.collect()
    }

    pub(crate) fn stream_report_get(&self, id: &str) -> rusqlite::Result<Option<StoredReport>> {
        self.c()
            .query_row(
                &format!("SELECT {REPORT_COLS} FROM stream_reports WHERE report_id = ?1"),
                [id],
                stored_report_row,
            )
            .optional()
    }

    pub(crate) fn health_summary(&self, today_num: i64, days: i64, min_compare_people: i64) -> rusqlite::Result<Value> {
        let start_num = today_num - (days - 1);
        let end_num = today_num;
        let from_day = format_day(start_num);
        let to_day = format_day(end_num);
        let prev_day = format_day(start_num - 1);
        let scan_start = format_day(start_num - 27);

        let c = self.c();
        let health_map = load_health_days_map(&c, &prev_day, &to_day)?;

        let mut interner: HashMap<String, usize> = HashMap::new();
        let mut day_reporters: HashMap<i64, HashSet<usize>> = HashMap::new();
        {
            let mut st =
                c.prepare("SELECT DISTINCT day, reporter_hash FROM stream_reports WHERE day >= ?1 AND day < ?2")?;
            let mut rows = st.query(params![scan_start, from_day])?;
            while let Some(r) = rows.next()? {
                let d_str: String = r.get(0)?;
                let rep: String = r.get(1)?;
                if let Some(d_num) = parse_day(&d_str) {
                    let uid = intern(&mut interner, &rep);
                    day_reporters.entry(d_num).or_default().insert(uid);
                }
            }
        }

        let mut live_day_streams: HashMap<i64, i64> = HashMap::new();
        let mut live_day_minutes: HashMap<i64, i64> = HashMap::new();
        let mut window_people: HashSet<usize> = HashSet::new();
        let mut versions: HashMap<String, FacetStat> = HashMap::new();
        let mut os_stats: HashMap<String, FacetStat> = HashMap::new();
        let mut plat_stats: HashMap<String, FacetStat> = HashMap::new();
        let mut live_prob_hits = [0i64; 8];
        let mut live_prob_elig = [0i64; 8];
        let mut prob_people: [HashSet<usize>; 8] = Default::default();
        let mut prob_elig_people: [HashSet<usize>; 8] = Default::default();
        let mut ver_details: HashMap<String, VersionDetail> = HashMap::new();

        {
            let mut st = c.prepare(
                "SELECT day, reporter_hash, version, os, minutes, end_reason, frames, late, skipped, cpu_avg, gpu_avg, destinations
                 FROM stream_reports WHERE day >= ?1 AND day <= ?2",
            )?;
            let mut rows = st.query(params![from_day, to_day])?;
            while let Some(row) = rows.next()? {
                let d_str: String = row.get(0)?;
                let Some(d_num) = parse_day(&d_str) else { continue };
                let rep: String = row.get(1)?;
                let version: String = row.get(2)?;
                let os: String = row.get(3)?;
                let minutes: i64 = row.get(4)?;
                let end_reason: String = row.get(5)?;
                let frames: Option<i64> = row.get(6)?;
                let late: Option<i64> = row.get(7)?;
                let skipped: Option<i64> = row.get(8)?;
                let cpu_avg: Option<i64> = row.get(9)?;
                let gpu_avg: Option<i64> = row.get(10)?;
                let dest_json: String = row.get(11)?;
                let dests: Vec<Destination> = serde_json::from_str(&dest_json).unwrap_or_default();

                let uid = intern(&mut interner, &rep);
                day_reporters.entry(d_num).or_default().insert(uid);
                window_people.insert(uid);

                let is_frozen = health_map.get(&d_str).is_some_and(|h| h.frozen);
                if !is_frozen {
                    *live_day_streams.entry(d_num).or_default() += 1;
                    *live_day_minutes.entry(d_num).or_default() += minutes;
                }

                let v_entry = versions.entry(version.clone()).or_default();
                if !is_frozen {
                    v_entry.streams += 1;
                }
                v_entry.people.insert(uid);

                let os_entry = os_stats.entry(os).or_default();
                if !is_frozen {
                    os_entry.streams += 1;
                }
                os_entry.people.insert(uid);

                let mut seen_plats = HashSet::new();
                for d in &dests {
                    if seen_plats.insert(d.platform.as_str()) {
                        let p_entry = plat_stats.entry(d.platform.clone()).or_default();
                        if !is_frozen {
                            p_entry.streams += 1;
                        }
                        p_entry.people.insert(uid);
                    }
                }

                let (elig, hit) = evaluate_problems(frames, late, skipped, cpu_avg, gpu_avg, &end_reason, &dests);
                let vd = ver_details.entry(version).or_default();
                vd.streams += 1;
                vd.people.insert(uid);

                for i in 0..8 {
                    if elig[i] {
                        if !is_frozen {
                            live_prob_elig[i] += 1;
                        }
                        prob_elig_people[i].insert(uid);
                        vd.prob_elig_people[i].insert(uid);
                    }
                    if hit[i] {
                        if !is_frozen {
                            live_prob_hits[i] += 1;
                        }
                        prob_people[i].insert(uid);
                        vd.prob_people[i].insert(uid);
                    }
                }
            }
        }

        let live_7d = build_rolling_people(&day_reporters, start_num, end_num, 7);
        let live_28d = build_rolling_people(&day_reporters, start_num, end_num, 28);

        let mut total_streams: i64 = 0;
        let mut total_minutes: i64 = 0;
        let mut total_prob_hits = live_prob_hits;
        let mut total_prob_elig = live_prob_elig;
        let mut latest_downloads: Option<i64> = None;
        let mut per_day = Vec::with_capacity(usize::try_from(days).unwrap_or(30));

        let mut prev_dl = health_map.get(&prev_day).and_then(|h| h.downloads);

        for d_num in start_num..=end_num {
            let d_str = format_day(d_num);
            let h = health_map.get(&d_str);
            let frozen = h.is_some_and(|x| x.frozen);
            let downloads = h.and_then(|x| x.downloads);
            if let Some(dl) = downloads {
                latest_downloads = Some(dl);
            }
            let new_downloads = match (downloads, prev_dl) {
                (Some(cur), Some(prev)) => Some((cur - prev).max(0)),
                _ => None,
            };
            prev_dl = downloads;

            let (streams, minutes, people, p7, p28) = if let Some(hx) = h.filter(|x| x.frozen) {
                for (v, cnt) in &hx.versions {
                    versions.entry(v.clone()).or_default().streams += *cnt;
                }
                for (o, cnt) in &hx.os {
                    os_stats.entry(o.clone()).or_default().streams += *cnt;
                }
                for (p, cnt) in &hx.platforms {
                    plat_stats.entry(p.clone()).or_default().streams += *cnt;
                }
                for i in 0..8 {
                    total_prob_hits[i] += hx.problem_hits[i];
                    total_prob_elig[i] += hx.problem_elig[i];
                }
                (hx.reports, hx.minutes, hx.people_day, hx.people_week, hx.people_28d)
            } else {
                let s = live_day_streams.get(&d_num).copied().unwrap_or(0);
                let m = live_day_minutes.get(&d_num).copied().unwrap_or(0);
                let p = i64::try_from(day_reporters.get(&d_num).map_or(0, HashSet::len)).unwrap_or(i64::MAX);
                let p7 = live_7d.get(&d_num).copied().unwrap_or(0);
                let p28 = live_28d.get(&d_num).copied().unwrap_or(0);
                (s, m, p, p7, p28)
            };

            total_streams += streams;
            total_minutes += minutes;

            per_day.push(json!({
                "day": d_str,
                "frozen": frozen,
                "streams": streams,
                "hours": round4(minutes as f64 / 60.0),
                "people": people,
                "people_7d": p7,
                "people_28d": p28,
                "downloads": downloads,
                "new_downloads": new_downloads,
            }));
        }

        // People over the window are counted from the reports still kept (90 days, as long as the
        // window can be): different people can't be added up from the frozen days.
        let total_people = i64::try_from(window_people.len()).unwrap_or(i64::MAX);
        let today_h = health_map.get(&to_day).filter(|h| h.frozen);
        let total_people_7d = today_h.map_or_else(|| live_7d.get(&end_num).copied().unwrap_or(0), |h| h.people_week);
        let total_people_28d = today_h.map_or_else(|| live_28d.get(&end_num).copied().unwrap_or(0), |h| h.people_28d);

        let mut probs: Vec<Value> = PROBLEMS
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let ps = total_prob_hits[i];
                let es = total_prob_elig[i];
                let pp = i64::try_from(prob_people[i].len()).unwrap_or(i64::MAX);
                let ep = i64::try_from(prob_elig_people[i].len()).unwrap_or(i64::MAX);
                json!({
                    "problem": *p,
                    "streams": ps,
                    "eligible_streams": es,
                    "stream_share": share_opt(ps, es),
                    "people": pp,
                    "eligible_people": ep,
                    "people_share": share_opt(pp, ep),
                })
            })
            .collect();
        probs.sort_by(|a, b| {
            b["people"]
                .as_i64()
                .cmp(&a["people"].as_i64())
                .then_with(|| b["streams"].as_i64().cmp(&a["streams"].as_i64()))
                .then_with(|| a["problem"].as_str().cmp(&b["problem"].as_str()))
        });

        Ok(json!({
            "days": days,
            "from": from_day,
            "to": to_day,
            "totals": {
                "streams": total_streams,
                "hours": round4(total_minutes as f64 / 60.0),
                "people": total_people,
                "people_7d": total_people_7d,
                "people_28d": total_people_28d,
                "downloads": latest_downloads,
            },
            "per_day": per_day,
            "versions": facet_list(versions, 50),
            "os": facet_list(os_stats, 10),
            "platforms": facet_list(plat_stats, 10),
            "problems": probs,
            "version_comparison": version_comparison_json(ver_details, min_compare_people),
        }))
    }

    pub(crate) fn health_problems(&self, today_num: i64, days: i64, version: Option<&str>) -> rusqlite::Result<Value> {
        let start_num = today_num - (days - 1);
        let from_day = format_day(start_num);
        let to_day = format_day(today_num);

        let c = self.c();
        let health_map = if version.is_none() { load_health_days_map(&c, &from_day, &to_day)? } else { HashMap::new() };

        let mut interner: HashMap<String, usize> = HashMap::new();
        let mut total_people_set: HashSet<usize> = HashSet::new();
        let mut live_total_streams: i64 = 0;

        let mut live_hits = [0i64; 8];
        let mut live_elig = [0i64; 8];
        let mut prob_people: [HashSet<usize>; 8] = Default::default();
        let mut prob_elig_people: [HashSet<usize>; 8] = Default::default();
        let mut prob_errors: [HashMap<String, FacetStat>; 8] = Default::default();
        let mut prob_versions: [HashMap<String, FacetStat>; 8] = Default::default();
        let mut prob_os: [HashMap<String, FacetStat>; 8] = Default::default();

        {
            let mut st = c.prepare(
                "SELECT day, reporter_hash, version, os, end_reason, frames, late, skipped, cpu_avg, gpu_avg, destinations
                 FROM stream_reports
                 WHERE day >= ?1 AND day <= ?2 AND (?3 IS NULL OR version = ?3)",
            )?;
            let mut rows = st.query(params![from_day, to_day, version])?;
            while let Some(row) = rows.next()? {
                let d_str: String = row.get(0)?;
                let rep: String = row.get(1)?;
                let ver: String = row.get(2)?;
                let os: String = row.get(3)?;
                let end_reason: String = row.get(4)?;
                let frames: Option<i64> = row.get(5)?;
                let late: Option<i64> = row.get(6)?;
                let skipped: Option<i64> = row.get(7)?;
                let cpu_avg: Option<i64> = row.get(8)?;
                let gpu_avg: Option<i64> = row.get(9)?;
                let dest_json: String = row.get(10)?;
                let dests: Vec<Destination> = serde_json::from_str(&dest_json).unwrap_or_default();

                let uid = intern(&mut interner, &rep);
                total_people_set.insert(uid);

                let is_frozen = version.is_none() && health_map.get(&d_str).is_some_and(|h| h.frozen);
                if !is_frozen {
                    live_total_streams += 1;
                }

                let (elig, hit) = evaluate_problems(frames, late, skipped, cpu_avg, gpu_avg, &end_reason, &dests);

                let mut err_codes = HashSet::new();
                for d in &dests {
                    for code in &d.errors {
                        err_codes.insert(code.as_str());
                    }
                }

                for i in 0..8 {
                    if elig[i] {
                        if !is_frozen {
                            live_elig[i] += 1;
                        }
                        prob_elig_people[i].insert(uid);
                    }
                    if hit[i] {
                        if !is_frozen {
                            live_hits[i] += 1;
                        }
                        prob_people[i].insert(uid);

                        let vs = prob_versions[i].entry(ver.clone()).or_default();
                        vs.streams += 1;
                        vs.people.insert(uid);

                        let os_e = prob_os[i].entry(os.clone()).or_default();
                        os_e.streams += 1;
                        os_e.people.insert(uid);

                        for code in &err_codes {
                            let es = prob_errors[i].entry((*code).to_string()).or_default();
                            es.streams += 1;
                            es.people.insert(uid);
                        }
                    }
                }
            }
        }

        let mut total_streams = live_total_streams;
        let mut total_hits = live_hits;
        let mut total_elig = live_elig;

        if version.is_none() {
            for h in health_map.values().filter(|h| h.frozen) {
                total_streams += h.reports;
                for i in 0..8 {
                    total_hits[i] += h.problem_hits[i];
                    total_elig[i] += h.problem_elig[i];
                }
            }
        }

        let mut items: Vec<Value> = PROBLEMS
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let s = total_hits[i];
                let es = total_elig[i];
                let pp = i64::try_from(prob_people[i].len()).unwrap_or(i64::MAX);
                let ep = i64::try_from(prob_elig_people[i].len()).unwrap_or(i64::MAX);
                let errors = facet_list(std::mem::take(&mut prob_errors[i]), 10);
                let by_ver = facet_list(std::mem::take(&mut prob_versions[i]), 10);
                let by_os = facet_list(std::mem::take(&mut prob_os[i]), 10);
                json!({
                    "problem": *p,
                    "streams": s,
                    "eligible_streams": es,
                    "stream_share": share_opt(s, es),
                    "people": pp,
                    "eligible_people": ep,
                    "people_share": share_opt(pp, ep),
                    "top_errors": errors,
                    "by_version": by_ver,
                    "by_os": by_os,
                })
            })
            .collect();
        items.sort_by(|a, b| {
            b["people"]
                .as_i64()
                .cmp(&a["people"].as_i64())
                .then_with(|| b["streams"].as_i64().cmp(&a["streams"].as_i64()))
                .then_with(|| a["problem"].as_str().cmp(&b["problem"].as_str()))
        });

        Ok(json!({
            "days": days,
            "from": from_day,
            "to": to_day,
            "version": version,
            "total_streams": total_streams,
            "total_people": i64::try_from(total_people_set.len()).unwrap_or(i64::MAX),
            "items": items,
        }))
    }

    #[cfg(test)]
    pub(crate) fn stream_reports_count(&self) -> rusqlite::Result<i64> {
        self.c().query_row("SELECT COUNT(*) FROM stream_reports", [], |r| r.get(0))
    }

    #[cfg(test)]
    pub(crate) fn health_day_rows(&self, day: &str) -> rusqlite::Result<HashMap<(String, String), i64>> {
        let c = self.c();
        let mut st = c.prepare("SELECT name, value, count FROM health_days WHERE day = ?1")?;
        let rows = st
            .query_map(params![day], |r| Ok(((r.get::<_, String>(0)?, r.get::<_, String>(1)?), r.get::<_, i64>(2)?)))?;
        rows.collect()
    }
}
