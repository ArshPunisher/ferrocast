//! Opt-in stream reports and Health admin views: `POST /v1/stream-reports`,
//! `POST /v1/stream-reports/forget`, and `/admin/v1/health/...` (contract in
//! `docs/plan/STREAM-REPORTS.md` and `docs/ADMIN-API.md`).
//!
//! Privacy and trust boundaries:
//! - Install auth stops abuse, but the install id is NEVER stored with a report and NEVER
//!   logged together with a report id or reporter. Body contents are never logged.
//! - Body reads are streamed and capped at 8 KB with an idle/total timeout.
//! - `reporter` is stored only as its SHA-256 hex digest (`reporter_hash`).
//! - Only the stream day (`received_day - age_days`) is stored, never a time of day.
//! - Database caps (`global_day`, `per_reporter_day`, `max_rows`) are checked and written inside
//!   one immediate transaction so concurrent uploads cannot pass any cap.

pub(crate) mod store;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::net::IpAddr;
use std::ops::RangeInclusive;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use rsa::sha2::{Digest, Sha256};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use store::{
    AddOutcome, DAY_MS, Destination, OS_LIST, PROBLEMS, ReportFilter, StoredReport, ValidReport, compute_problems,
    day_num_from_ms, format_day, parse_day, parse_semver,
};

pub(crate) use store::SCHEMA;

use crate::admin_pro::{self, Peer};
use crate::{ApiError, AppState, authed, client_ip, now_ms};

const HOUR_MS: i64 = 3_600_000;

/// Largest accepted JSON upload body (8 KB).
pub const MAX_BODY: usize = 8 * 1024;

const MAX_DESTINATIONS: usize = 8;
const MAX_ERRORS_PER_DEST: usize = 8;

const ARCHES: [&str; 2] = ["aarch64", "x86_64"];
const GPU_VENDORS: [&str; 6] = ["apple", "nvidia", "amd", "intel", "other", "software"];
const VIAS: [&str; 2] = ["ferrocast", "obs"];
const ENDS: [&str; 3] = ["normal", "failed_start", "unclean"];
const ENCODERS: [&str; 2] = ["hardware", "software"];
const CODECS: [&str; 3] = ["h264", "hevc", "av1"];
const DEST_RESULTS: [&str; 3] = ["ok", "gave_up", "refused"];
const DEST_ERRORS: [&str; 10] = [
    "network_lost",
    "connect_failed",
    "timeout",
    "dns",
    "tls",
    "refused_key",
    "refused_other",
    "server_closed",
    "slow_upload",
    "other",
];

const TOP_KEYS: [&str; 32] = [
    "schema",
    "report_id",
    "reporter",
    "version",
    "os",
    "os_version",
    "arch",
    "cpu_cores",
    "memory_gb",
    "gpu",
    "gpu_vendor",
    "via",
    "age_days",
    "minutes",
    "end",
    "width",
    "height",
    "fps",
    "vertical",
    "encoder",
    "codec",
    "frames",
    "late",
    "skipped",
    "engine_restarts",
    "source_restarts",
    "cpu_avg",
    "cpu_peak",
    "gpu_avg",
    "gpu_peak",
    "memory_peak_mb",
    "destinations",
];

const DEST_KEYS: [&str; 8] = ["platform", "reached", "sent", "dropped", "reconnects", "kbps_avg", "result", "errors"];

/// Caps for stream reports, configurable for tests.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_body: usize,
    pub per_install_day: usize,
    pub per_ip_hour: usize,
    pub global_day: i64,
    pub per_reporter_day: i64,
    pub max_rows: i64,
    pub freeze_after_days: i64,
    pub retain_days: i64,
    pub min_compare_people: i64,
    pub body_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_body: MAX_BODY,
            per_install_day: 20,
            per_ip_hour: 60,
            global_day: 5_000,
            per_reporter_day: 30,
            max_rows: 500_000,
            freeze_after_days: 15,
            retain_days: 90,
            min_compare_people: 20,
            body_timeout: Duration::from_secs(30),
        }
    }
}

/// Settings for fetching public GitHub release download counts once a day.
#[derive(Debug, Clone)]
pub struct GithubConfig {
    pub enabled: bool,
    pub api_base: String,
    pub repo: String,
    pub timeout: Duration,
    pub max_bytes: usize,
    pub max_pages: usize,
}

impl Default for GithubConfig {
    fn default() -> Self {
        GithubConfig {
            enabled: false,
            api_base: "https://api.github.com".to_string(),
            repo: "ArshPunisher/ferrocast".to_string(),
            timeout: Duration::from_secs(15),
            max_bytes: 4 * 1024 * 1024,
            max_pages: 50,
        }
    }
}

impl GithubConfig {
    /// Enabled only when `HEALTH_GITHUB_COUNTS=1` is set in the environment.
    pub fn from_env() -> Self {
        let enabled = std::env::var("HEALTH_GITHUB_COUNTS").ok().is_some_and(|v| v.trim() == "1");
        GithubConfig { enabled, ..Default::default() }
    }
}

/// Bounded in-memory sliding-window rate limiter.
#[derive(Debug)]
struct SlidingLimiter<K> {
    window_ms: i64,
    max_keys: usize,
    entries: Mutex<HashMap<K, VecDeque<i64>>>,
}

impl<K: Eq + Hash + Clone> SlidingLimiter<K> {
    fn new(window_ms: i64, max_keys: usize) -> Self {
        Self { window_ms, max_keys, entries: Mutex::default() }
    }

    fn take(&self, key: K, limit: usize, now: i64) -> Result<(), i64> {
        let mut map = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() >= self.max_keys && !map.contains_key(&key) {
            map.retain(|_, v| v.back().is_some_and(|t| now - *t < self.window_ms));
            // Still full: the longest unused key goes, so nobody can shut others out by filling
            // it. The caps in the database hold either way.
            if map.len() >= self.max_keys
                && let Some(oldest) = map.iter().min_by_key(|(_, v)| v.back().copied()).map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        let q = map.entry(key).or_default();
        while q.front().is_some_and(|t| now - *t >= self.window_ms) {
            q.pop_front();
        }
        if q.len() >= limit {
            let first = q.front().copied().unwrap_or(now);
            return Err(((first + self.window_ms - now) / 1000).max(1));
        }
        q.push_back(now);
        Ok(())
    }
}

/// Limits, GitHub settings, and in-memory rate windows (never persisted).
#[derive(Debug)]
pub(crate) struct Runtime {
    pub(crate) limits: Limits,
    pub(crate) github: GithubConfig,
    ips: SlidingLimiter<IpAddr>,
    installs: SlidingLimiter<String>,
    forget_ips: SlidingLimiter<IpAddr>,
    forget_installs: SlidingLimiter<String>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new(Limits::default(), GithubConfig::default())
    }
}

impl Runtime {
    pub(crate) fn new(limits: Limits, github: GithubConfig) -> Self {
        Self {
            limits,
            github,
            ips: SlidingLimiter::new(HOUR_MS, 10_000),
            installs: SlidingLimiter::new(DAY_MS, 50_000),
            forget_ips: SlidingLimiter::new(HOUR_MS, 10_000),
            forget_installs: SlidingLimiter::new(HOUR_MS, 10_000),
        }
    }
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/v1/stream-reports", post(upload))
        .route("/v1/stream-reports/forget", post(forget))
        .route("/admin/v1/health/summary", get(summary))
        .route("/admin/v1/health/problems", get(problems))
        .route("/admin/v1/health/reports", get(list_reports))
        .route("/admin/v1/health/reports/{id}", get(get_report))
}

// ── Errors & Validation Helpers ──────────────────────────────────────────────────────

fn invalid(field: &str, why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_field", format!("{field} {why}."))
}

fn too_large(max: usize) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        format!("A stream report can be at most {} KB.", max / 1024),
    )
}

fn rate_limited(wait: i64, what: &str) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", format!("Too many stream reports {what}."))
        .hint(format!("Try again in {wait} seconds."))
        .header(header::RETRY_AFTER, wait.to_string())
}

fn bad_query(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "bad_query", message)
}

pub(crate) fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn is_safe_token(s: &str, extra: &[char], min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

fn reject_unknown_keys(obj: &Map<String, Value>, allowed: &[&str], scope: &str) -> Result<(), ApiError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(scope, &format!("has unknown field '{key}'")));
        }
    }
    Ok(())
}

fn req_str<'a>(obj: &'a Map<String, Value>, name: &str) -> Result<&'a str, ApiError> {
    obj.get(name).and_then(Value::as_str).ok_or_else(|| invalid(name, "must be text"))
}

fn req_enum(obj: &Map<String, Value>, name: &str, allowed: &[&str]) -> Result<String, ApiError> {
    let s = req_str(obj, name)?;
    if !allowed.contains(&s) {
        return Err(invalid(name, &format!("must be one of: {}", allowed.join(", "))));
    }
    Ok(s.to_string())
}

fn opt_enum(obj: &Map<String, Value>, name: &str, allowed: &[&str]) -> Result<Option<String>, ApiError> {
    match obj.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if !allowed.contains(&s.as_str()) {
                return Err(invalid(name, &format!("must be one of: {}", allowed.join(", "))));
            }
            Ok(Some(s.clone()))
        }
        Some(_) => Err(invalid(name, "must be text")),
    }
}

fn req_int(obj: &Map<String, Value>, name: &str, range: RangeInclusive<i64>) -> Result<i64, ApiError> {
    match obj.get(name).and_then(Value::as_i64) {
        Some(n) if range.contains(&n) => Ok(n),
        _ => Err(invalid(name, &format!("must be a whole number from {} to {}", range.start(), range.end()))),
    }
}

fn opt_int(obj: &Map<String, Value>, name: &str, range: RangeInclusive<i64>) -> Result<Option<i64>, ApiError> {
    match obj.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_i64() {
            Some(n) if range.contains(&n) => Ok(Some(n)),
            _ => Err(invalid(name, &format!("must be a whole number from {} to {}", range.start(), range.end()))),
        },
    }
}

fn opt_bool(obj: &Map<String, Value>, name: &str) -> Result<Option<bool>, ApiError> {
    match obj.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid(name, "must be true or false")),
    }
}

fn check_destination(idx: usize, val: &Value) -> Result<Destination, ApiError> {
    let prefix = format!("destinations[{idx}]");
    let obj = val.as_object().ok_or_else(|| invalid(&prefix, "must be an object"))?;
    reject_unknown_keys(obj, &DEST_KEYS, &prefix)?;

    let platform = req_enum(obj, "platform", &store::PLATFORMS)?;
    let reached = opt_bool(obj, "reached")?;
    let sent = opt_int(obj, "sent", 0..=1_000_000_000)?;
    let dropped = opt_int(obj, "dropped", 0..=1_000_000_000)?;
    let reconnects = opt_int(obj, "reconnects", 0..=10_000)?;
    let kbps_avg = opt_int(obj, "kbps_avg", 0..=1_000_000)?;
    let result = opt_enum(obj, "result", &DEST_RESULTS)?;

    let mut errors = Vec::new();
    match obj.get("errors") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            if arr.len() > MAX_ERRORS_PER_DEST {
                return Err(invalid(&format!("{prefix}.errors"), "can have at most 8 entries"));
            }
            for item in arr {
                let code = item.as_str().ok_or_else(|| invalid(&format!("{prefix}.errors"), "must be text"))?;
                if !DEST_ERRORS.contains(&code) {
                    return Err(invalid(
                        &format!("{prefix}.errors"),
                        &format!("entries must be one of: {}", DEST_ERRORS.join(", ")),
                    ));
                }
                errors.push(code.to_string());
            }
        }
        Some(_) => return Err(invalid(&format!("{prefix}.errors"), "must be a list")),
    }

    Ok(Destination { platform, reached, sent, dropped, reconnects, kbps_avg, result, errors })
}

fn check_report(body: &[u8]) -> Result<ValidReport, ApiError> {
    let val: Value = serde_json::from_slice(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "bad_json", "The report isn't a JSON object."))?;
    let obj = val.as_object().ok_or_else(|| invalid("report", "must be an object"))?;
    reject_unknown_keys(obj, &TOP_KEYS, "report")?;

    let schema_version = req_int(obj, "schema", 1..=1)?;
    let report_id = req_str(obj, "report_id")?;
    if !is_hex_32(report_id) {
        return Err(invalid("report_id", "must be 32 lowercase hex characters"));
    }
    let reporter = req_str(obj, "reporter")?;
    if !is_hex_32(reporter) {
        return Err(invalid("reporter", "must be 32 lowercase hex characters"));
    }
    let reporter_hash = sha256_hex(reporter);

    let version = req_str(obj, "version")?;
    if parse_semver(version).is_none() {
        return Err(invalid("version", "must be a valid version like 4.5.0"));
    }
    let os = req_enum(obj, "os", &OS_LIST)?;
    let os_version = match obj.get("os_version") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if !is_safe_token(s, &['.', '-', '_'], 1, 24) {
                return Err(invalid("os_version", "must be 1 to 24 letters, digits or . - _"));
            }
            Some(s.clone())
        }
        Some(_) => return Err(invalid("os_version", "must be text")),
    };
    let arch = req_enum(obj, "arch", &ARCHES)?;
    let cpu_cores = opt_int(obj, "cpu_cores", 1..=1024)?;
    let memory_gb = opt_int(obj, "memory_gb", 1..=16_384)?;
    let gpu = match obj.get("gpu") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 64 || s.chars().any(char::is_control) {
                return Err(invalid("gpu", "must be 1 to 64 characters without control characters"));
            }
            Some(trimmed.to_string())
        }
        Some(_) => return Err(invalid("gpu", "must be text")),
    };
    let gpu_vendor = opt_enum(obj, "gpu_vendor", &GPU_VENDORS)?;

    let via = req_enum(obj, "via", &VIAS)?;
    let age_days = req_int(obj, "age_days", 0..=14)?;
    let minutes = req_int(obj, "minutes", 0..=43_200)?;
    let end_reason = req_enum(obj, "end", &ENDS)?;

    let width = opt_int(obj, "width", 1..=16_384)?;
    let height = opt_int(obj, "height", 1..=16_384)?;
    let fps = opt_int(obj, "fps", 1..=1_000)?;
    let vertical = opt_bool(obj, "vertical")?;
    let encoder = opt_enum(obj, "encoder", &ENCODERS)?;
    let codec = opt_enum(obj, "codec", &CODECS)?;

    let frames = opt_int(obj, "frames", 0..=1_000_000_000)?;
    let late = opt_int(obj, "late", 0..=1_000_000_000)?;
    let skipped = opt_int(obj, "skipped", 0..=1_000_000_000)?;
    let engine_restarts = opt_int(obj, "engine_restarts", 0..=10_000)?;
    let source_restarts = opt_int(obj, "source_restarts", 0..=100_000)?;
    let cpu_avg = opt_int(obj, "cpu_avg", 0..=100)?;
    let cpu_peak = opt_int(obj, "cpu_peak", 0..=100)?;
    let gpu_avg = opt_int(obj, "gpu_avg", 0..=100)?;
    let gpu_peak = opt_int(obj, "gpu_peak", 0..=100)?;
    let memory_peak_mb = opt_int(obj, "memory_peak_mb", 1..=16_777_216)?;

    let dest_arr =
        obj.get("destinations").and_then(Value::as_array).ok_or_else(|| invalid("destinations", "must be a list"))?;
    if dest_arr.len() > MAX_DESTINATIONS {
        return Err(invalid("destinations", "can have at most 8 entries"));
    }
    let mut destinations = Vec::with_capacity(dest_arr.len());
    for (idx, item) in dest_arr.iter().enumerate() {
        destinations.push(check_destination(idx, item)?);
    }

    let problems = compute_problems(frames, late, skipped, cpu_avg, gpu_avg, &end_reason, &destinations);

    Ok(ValidReport {
        report_id: report_id.to_string(),
        reporter_hash,
        schema_version,
        version: version.to_string(),
        os,
        os_version,
        arch,
        cpu_cores,
        memory_gb,
        gpu,
        gpu_vendor,
        via,
        age_days,
        minutes,
        end_reason,
        width,
        height,
        fps,
        vertical,
        encoder,
        codec,
        frames,
        late,
        skipped,
        engine_restarts,
        source_restarts,
        cpu_avg,
        cpu_peak,
        gpu_avg,
        gpu_peak,
        memory_peak_mb,
        destinations,
        problems,
    })
}

fn check_forget(body: &[u8]) -> Result<String, ApiError> {
    let val: Value = serde_json::from_slice(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "bad_json", "The request isn't a JSON object."))?;
    let obj = val.as_object().ok_or_else(|| invalid("request", "must be an object"))?;
    reject_unknown_keys(obj, &["reporter"], "request")?;
    let reporter = req_str(obj, "reporter")?;
    if !is_hex_32(reporter) {
        return Err(invalid("reporter", "must be 32 lowercase hex characters"));
    }
    Ok(sha256_hex(reporter))
}

// ── Streaming Body Reader ────────────────────────────────────────────────────────────

async fn read_body_capped(headers: &HeaderMap, body: Body, max: usize, timeout: Duration) -> Result<Vec<u8>, ApiError> {
    if let Some(declared) =
        headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok())
        && declared > max
    {
        crate::blob::drain(body).await;
        return Err(too_large(max));
    }
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    let read = tokio::time::timeout(timeout, async {
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad_body", "The body didn't arrive whole."));
            };
            if buf.len() + chunk.len() > max {
                return Err(too_large(max));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(())
    })
    .await;
    match read {
        Ok(Ok(())) => Ok(buf),
        Ok(Err(e)) => {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                crate::blob::drain_stream(stream).await;
            }
            Err(e)
        }
        Err(_) => {
            Err(ApiError::new(StatusCode::REQUEST_TIMEOUT, "request_timeout", "The report took too long to arrive."))
        }
    }
}

// ── Public App Endpoints ─────────────────────────────────────────────────────────────

async fn upload(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let now = now_ms();
    let rt = &st.stream_reports;
    let pass = (|| -> Result<(), ApiError> {
        let install = authed(&st, &headers)?;
        if let Err(wait) = rt.ips.take(client_ip(peer, &headers), rt.limits.per_ip_hour, now) {
            return Err(rate_limited(wait, "from this network"));
        }
        if let Err(wait) = rt.installs.take(install, rt.limits.per_install_day, now) {
            return Err(rate_limited(wait, "from this install today"));
        }
        Ok(())
    })();
    if let Err(e) = pass {
        crate::blob::drain(body).await;
        return Err(e);
    }

    let buf = read_body_capped(&headers, body, rt.limits.max_body, rt.limits.body_timeout).await?;
    let report = check_report(&buf)?;
    drop(buf);

    let accepted_now = now_ms();
    let received_day_num = day_num_from_ms(accepted_now);
    let outcome = st.db.stream_report_add(&report, received_day_num, &rt.limits).map_err(ApiError::db)?;

    let day = match outcome {
        AddOutcome::Inserted { day } | AddOutcome::DuplicateSameReporter { day } => day,
        AddOutcome::ConflictOtherReporter => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "report_id_conflict",
                "That report_id already belongs to another reporter.",
            ));
        }
        AddOutcome::GlobalCap => {
            let wait = (((received_day_num + 1) * DAY_MS - accepted_now) / 1000).max(1);
            return Err(rate_limited(wait, "today"));
        }
        AddOutcome::ReporterCap => {
            let wait = (((received_day_num + 1) * DAY_MS - accepted_now) / 1000).max(1);
            return Err(rate_limited(wait, "from this reporter today"));
        }
    };

    let mut res = (StatusCode::CREATED, axum::Json(json!({ "id": report.report_id, "day": day }))).into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

async fn forget(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    let now = now_ms();
    let rt = &st.stream_reports;
    let pass = (|| -> Result<(), ApiError> {
        let install = authed(&st, &headers)?;
        if let Err(wait) = rt.forget_ips.take(client_ip(peer, &headers), rt.limits.per_ip_hour, now) {
            return Err(rate_limited(wait, "from this network"));
        }
        if let Err(wait) = rt.forget_installs.take(install, 30, now) {
            return Err(rate_limited(wait, "from this install"));
        }
        Ok(())
    })();
    if let Err(e) = pass {
        crate::blob::drain(body).await;
        return Err(e);
    }

    let buf = read_body_capped(&headers, body, rt.limits.max_body, rt.limits.body_timeout).await?;
    let reporter_hash = check_forget(&buf)?;
    drop(buf);

    st.db.stream_report_forget(&reporter_hash).map_err(ApiError::db)?;
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}

// ── Hourly Sweep & GitHub Release Downloads ──────────────────────────────────────────

pub async fn sweep(st: &AppState) {
    sweep_at(st, now_ms()).await;
}

pub(crate) async fn sweep_at(st: &AppState, now: i64) {
    let today_num = day_num_from_ms(now);
    if let Err(e) = st.db.stream_report_sweep(today_num, &st.stream_reports.limits) {
        tracing::warn!(error = %e, "stream reports sweep failed");
    }
    if let Err(e) = sync_github_downloads_at(st, today_num).await {
        tracing::warn!(error = %e, "health github download count sync failed");
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    download_count: u64,
}

/// Whether a release file is an installer a person downloads. Everything else would swamp the
/// count: running apps fetch `latest.json` every few hours, `.app.tar.gz` is the Mac self-update,
/// and the rest are signatures and checksums. The Windows and AppImage files also serve updates,
/// which GitHub can't tell apart.
fn is_installer(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [".dmg", ".exe", ".msi", ".appimage", ".deb", ".rpm"].iter().any(|ext| name.ends_with(ext))
}

async fn read_reqwest_capped(mut res: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Some(len) = res.content_length()
        && len > max_bytes as u64
    {
        return Err(format!("response content-length {len} exceeds {max_bytes} bytes"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("response stream error: {e}"))? {
        if buf.len() + chunk.len() > max_bytes {
            return Err(format!("response exceeded {max_bytes} bytes"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn sync_github_downloads_at(st: &AppState, today_num: i64) -> Result<bool, String> {
    let cfg = &st.stream_reports.github;
    if !cfg.enabled {
        return Ok(false);
    }
    let day = format_day(today_num);
    match st.db.health_github_done(&day) {
        Ok(true) => return Ok(false),
        Ok(false) => {}
        Err(e) => return Err(format!("db check failed: {e}")),
    }

    let client = reqwest::Client::builder()
        .timeout(cfg.timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("http client build failed: {e}"))?;

    let base = cfg.api_base.trim_end_matches('/');
    let mut total: u64 = 0;
    let mut by_version: BTreeMap<String, i64> = BTreeMap::new();

    let mut complete = false;
    for page in 1..=cfg.max_pages {
        let url = format!("{base}/repos/{}/releases?per_page=100&page={page}", cfg.repo);
        let req = client
            .get(&url)
            .header(header::USER_AGENT, "ferrocast-relay")
            .header(header::ACCEPT, "application/vnd.github+json")
            .send();

        let bytes = tokio::time::timeout(cfg.timeout, async {
            let res = req.await.map_err(|e| format!("request failed: {e}"))?;
            if !res.status().is_success() {
                return Err(format!("unexpected HTTP status {}", res.status()));
            }
            read_reqwest_capped(res, cfg.max_bytes).await
        })
        .await
        .map_err(|_| "GitHub request timed out".to_string())??;

        let releases: Vec<GithubRelease> =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid GitHub releases JSON: {e}"))?;
        if releases.is_empty() {
            complete = true;
            break;
        }
        for rel in releases {
            if rel.draft {
                continue;
            }
            let rel_sum: u64 = rel
                .assets
                .iter()
                .filter(|a| is_installer(&a.name))
                .map(|a| a.download_count)
                .fold(0u64, u64::saturating_add);
            total = total.saturating_add(rel_sum);

            let clean_tag = rel.tag_name.trim().strip_prefix(['v', 'V']).unwrap_or(rel.tag_name.trim());
            let ver_key = if parse_semver(clean_tag).is_some() { clean_tag.to_string() } else { "other".to_string() };
            let rel_i64 = i64::try_from(rel_sum).map_err(|_| "download count overflow".to_string())?;
            let entry = by_version.entry(ver_key).or_default();
            *entry = entry.saturating_add(rel_i64);
        }
    }

    if !complete {
        return Err(format!("the release list goes on after {} pages", cfg.max_pages));
    }
    let total_i64 = i64::try_from(total).map_err(|_| "total download count overflow".to_string())?;
    st.db.health_save_github_downloads(&day, total_i64, by_version).map_err(|e| format!("db save failed: {e}"))?;
    Ok(true)
}

// ── Admin Endpoints ──────────────────────────────────────────────────────────────────

fn opt_version_query(q: &HashMap<String, String>) -> Result<Option<String>, ApiError> {
    match q.get("version").map(String::as_str).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => {
            if !is_safe_token(v, &['.', '-', '_'], 1, 32) {
                return Err(bad_query("version must be 1 to 32 letters, digits or . - _."));
            }
            Ok(Some(v.to_string()))
        }
    }
}

fn report_list_json(r: &StoredReport) -> Value {
    let platforms: Vec<&str> = {
        let mut seen = Vec::new();
        for d in &r.destinations {
            if !seen.contains(&d.platform.as_str()) {
                seen.push(d.platform.as_str());
            }
        }
        seen
    };
    json!({
        "id": r.report_id,
        "day": r.day,
        "reporter_hash": r.reporter_hash,
        "version": r.version,
        "os": r.os,
        "os_version": r.os_version,
        "arch": r.arch,
        "gpu": r.gpu,
        "gpu_vendor": r.gpu_vendor,
        "via": r.via,
        "minutes": r.minutes,
        "end": r.end_reason,
        "problems": r.problems,
        "platforms": platforms,
    })
}

fn report_detail_json(r: &StoredReport) -> Value {
    let mut map = Map::new();
    map.insert("id".into(), json!(r.report_id));
    map.insert("day".into(), json!(r.day));
    map.insert("reporter_hash".into(), json!(r.reporter_hash));
    map.insert("schema".into(), json!(r.schema_version));
    map.insert("version".into(), json!(r.version));
    map.insert("os".into(), json!(r.os));
    map.insert("os_version".into(), json!(r.os_version));
    map.insert("arch".into(), json!(r.arch));
    map.insert("cpu_cores".into(), json!(r.cpu_cores));
    map.insert("memory_gb".into(), json!(r.memory_gb));
    map.insert("gpu".into(), json!(r.gpu));
    map.insert("gpu_vendor".into(), json!(r.gpu_vendor));
    map.insert("via".into(), json!(r.via));
    map.insert("age_days".into(), json!(r.age_days));
    map.insert("minutes".into(), json!(r.minutes));
    map.insert("end".into(), json!(r.end_reason));
    map.insert("width".into(), json!(r.width));
    map.insert("height".into(), json!(r.height));
    map.insert("fps".into(), json!(r.fps));
    map.insert("vertical".into(), json!(r.vertical));
    map.insert("encoder".into(), json!(r.encoder));
    map.insert("codec".into(), json!(r.codec));
    map.insert("frames".into(), json!(r.frames));
    map.insert("late".into(), json!(r.late));
    map.insert("skipped".into(), json!(r.skipped));
    map.insert("engine_restarts".into(), json!(r.engine_restarts));
    map.insert("source_restarts".into(), json!(r.source_restarts));
    map.insert("cpu_avg".into(), json!(r.cpu_avg));
    map.insert("cpu_peak".into(), json!(r.cpu_peak));
    map.insert("gpu_avg".into(), json!(r.gpu_avg));
    map.insert("gpu_peak".into(), json!(r.gpu_peak));
    map.insert("memory_peak_mb".into(), json!(r.memory_peak_mb));
    map.insert("destinations".into(), json!(r.destinations));
    map.insert("problems".into(), json!(r.problems));
    Value::Object(map)
}

async fn summary(
    State(st): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let now = admin_pro::reader(&st, peer, &headers)?;
    let days = admin_pro::page_arg(&q, "days", 30, 1..=90)?;
    let today_num = day_num_from_ms(now);
    let min_people = st.stream_reports.limits.min_compare_people;
    let body = st.db.health_summary(today_num, days, min_people).map_err(ApiError::db)?;
    admin_pro::ok(body)
}

async fn problems(
    State(st): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let now = admin_pro::reader(&st, peer, &headers)?;
    let days = admin_pro::page_arg(&q, "days", 30, 1..=90)?;
    let version = opt_version_query(&q)?;
    let today_num = day_num_from_ms(now);
    let body = st.db.health_problems(today_num, days, version.as_deref()).map_err(ApiError::db)?;
    admin_pro::ok(body)
}

async fn list_reports(
    State(st): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    admin_pro::reader(&st, peer, &headers)?;
    let mut f = ReportFilter { limit: 50, ..ReportFilter::default() };

    if let Some(p) = q.get("problem").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        if !PROBLEMS.contains(&p) {
            return Err(bad_query(format!("problem must be one of: {}.", PROBLEMS.join(", "))));
        }
        f.problem = Some(p.to_string());
    }
    f.version = opt_version_query(&q)?;
    if let Some(o) = q.get("os").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        if !OS_LIST.contains(&o) {
            return Err(bad_query("os must be macos, windows or linux."));
        }
        f.os = Some(o.to_string());
    }
    f.limit = admin_pro::page_arg(&q, "limit", 50, 1..=200)?;
    if let Some(c) = q.get("before").map(|v| v.trim()).filter(|v| !v.is_empty()) {
        f.before = c.split_once(':').and_then(|(d, seq)| {
            let seq = seq.parse::<i64>().ok().filter(|s| *s > 0)?;
            parse_day(d)?;
            Some((d.to_string(), seq))
        });
        if f.before.is_none() {
            return Err(bad_query("before isn't a cursor this API gave."));
        }
    }

    let limit = f.limit as usize;
    let mut rows = st.db.stream_reports_list(&f).map_err(ApiError::db)?;
    let next = (rows.len() > limit).then(|| {
        rows.truncate(limit);
        rows.last().map(|r| format!("{}:{}", r.day, r.seq))
    });
    let items: Vec<Value> = rows.iter().map(report_list_json).collect();
    admin_pro::ok(json!({ "items": items, "next": next.flatten() }))
}

async fn get_report(
    State(st): State<AppState>,
    peer: Peer,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    admin_pro::reader(&st, peer, &headers)?;
    if !is_hex_32(&id) {
        return Err(admin_pro::not_found("stream report"));
    }
    let report =
        st.db.stream_report_get(&id).map_err(ApiError::db)?.ok_or_else(|| admin_pro::not_found("stream report"))?;
    admin_pro::ok(report_detail_json(&report))
}
