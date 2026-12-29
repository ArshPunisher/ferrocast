//! Sanitized report body types, field cleaning, and relay contract rules for stream reports.

use std::time::Duration;

use ferrocast_core::event::Platform;
use ferrocast_golive::ErrorCode;
use ferrocast_golive::probe::Service;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Relay maximum upload size (8 KB). Keep preview (`age_days: 0`) under `MAX_BODY - 1` so filling
/// `age_days` up to `14` (one extra byte) never crosses `8192`.
pub(crate) const MAX_BODY: usize = 8 * 1024;
pub(crate) const MAX_DESTINATIONS: usize = 8;
pub(crate) const MAX_ERRORS_PER_DEST: usize = 8;
const QUICK_TEST_SECS: u64 = 30;
const DAY_MINUTES_CAP: u32 = 43_200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceState {
    #[default]
    Unset,
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionVia {
    Ferrocast,
    Obs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    Normal,
    FailedStart,
    Unclean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestPlatform {
    Twitch,
    Youtube,
    Kick,
    Custom,
}

impl From<Service> for DestPlatform {
    fn from(s: Service) -> Self {
        match s {
            Service::Twitch => Self::Twitch,
            Service::Youtube => Self::Youtube,
            Service::Kick => Self::Kick,
            Service::Custom => Self::Custom,
        }
    }
}

impl DestPlatform {
    pub(crate) fn from_event_platform(p: Platform) -> Option<Self> {
        match p {
            Platform::Twitch => Some(Self::Twitch),
            Platform::Youtube => Some(Self::Youtube),
            Platform::Kick => Some(Self::Kick),
            Platform::Facebook => Some(Self::Custom),
            Platform::Tips | Platform::Ferrocast => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestResult {
    Ok,
    GaveUp,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportEncoder {
    Hardware,
    Software,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Apple,
    Nvidia,
    Amd,
    Intel,
    Other,
    Software,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportDestination {
    pub platform: DestPlatform,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconnects: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kbps_avg: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<DestResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<ErrorCode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportBody {
    pub schema: u8,
    pub report_id: String,
    pub reporter: String,
    pub version: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vendor: Option<GpuVendor>,
    pub via: SessionVia,
    pub age_days: u32,
    pub minutes: u32,
    pub end: EndReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vertical: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder: Option<ReportEncoder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<ReportCodec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub late: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_restarts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_restarts: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_avg: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_peak: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_avg: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_peak: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_mb: Option<u64>,
    pub destinations: Vec<ReportDestination>,
}

/// Sanitized host hardware/OS metadata snapshot cached across sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemProfile {
    pub version: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_vendor: Option<GpuVendor>,
}

/// Sanitized session totals used to build both checkpoints and final reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportSnapshot {
    pub report_id: String,
    pub via: SessionVia,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vertical: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder: Option<ReportEncoder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<ReportCodec>,
    pub stats_observed: bool,
    pub frames: u64,
    pub late: u64,
    pub skipped: u64,
    pub engine_restarts: u32,
    pub source_restarts: u32,
    pub cpu_sum: u64,
    pub cpu_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_peak: Option<u32>,
    pub gpu_sum: u64,
    pub gpu_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_peak: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_peak_mb: Option<u64>,
    pub destinations: Vec<ReportDestination>,
}

pub(crate) fn is_hex_32(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn is_valid_semver(s: &str) -> bool {
    if s.is_empty() || s.len() > 32 {
        return false;
    }
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let Some(maj) = parts.next() else { return false };
    let Some(min) = parts.next() else { return false };
    let Some(pat) = parts.next() else { return false };
    if parts.next().is_some() {
        return false;
    }
    let valid_num = |p: &str| {
        !p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && !(p.len() > 1 && p.starts_with('0'))
            && p.parse::<u32>().is_ok()
    };
    if !(valid_num(maj) && valid_num(min) && valid_num(pat)) {
        return false;
    }
    if let Some(pre_s) = pre {
        if pre_s.is_empty() {
            return false;
        }
        for seg in pre_s.split('.') {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return false;
            }
        }
    }
    true
}

pub(crate) fn clean_semver(raw: &str) -> String {
    let trimmed = raw.trim().split('+').next().unwrap_or("");
    if is_valid_semver(trimmed) { trimmed.to_string() } else { "0.0.0".to_string() }
}

pub(crate) fn clean_os(raw: &str) -> String {
    match raw {
        "macos" | "windows" | "linux" => raw.to_string(),
        _ => "linux".to_string(),
    }
}

pub(crate) fn clean_arch(raw: &str) -> String {
    match raw {
        "aarch64" | "x86_64" => raw.to_string(),
        _ => "x86_64".to_string(),
    }
}

pub(crate) fn clean_os_version(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_sep = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_sep = false;
        } else if matches!(ch, '.' | '-' | '_') {
            if !out.is_empty() && !prev_sep {
                out.push(ch);
                prev_sep = true;
            }
        } else if ch.is_whitespace() {
            if !out.is_empty() && !prev_sep {
                out.push('-');
                prev_sep = true;
            }
        } else {
            break;
        }
        if out.len() >= 24 {
            break;
        }
    }
    while out.ends_with(['.', '-', '_']) {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

/// Cleans a graphics card name to at most 64 non-control characters (trimmed), or `None` if empty.
pub fn clean_gpu_name(raw: &str) -> Option<String> {
    let mut collapsed = String::with_capacity(raw.len().min(64));
    let mut prev_space = false;
    for c in raw.chars() {
        let mapped = if c.is_control() || c == '\u{FFFD}' { ' ' } else { c };
        if mapped.is_whitespace() {
            if !collapsed.is_empty() && !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(mapped);
            prev_space = false;
        }
    }
    let truncated: String = collapsed.trim().chars().take(64).collect();
    let final_str = truncated.trim();
    (!final_str.is_empty()).then(|| final_str.to_string())
}

pub(crate) fn detect_gpu_vendor(name: &str, driver: &str, backend: &str, is_software: bool) -> Option<GpuVendor> {
    if is_software {
        return Some(GpuVendor::Software);
    }
    let combined = format!("{name} {driver} {backend}").to_ascii_lowercase();
    if combined.contains("apple") {
        Some(GpuVendor::Apple)
    } else if combined.contains("nvidia")
        || combined.contains("geforce")
        || combined.contains("quadro")
        || combined.contains("rtx")
    {
        Some(GpuVendor::Nvidia)
    } else if combined.contains("amd") || combined.contains("radeon") || combined.contains("ati ") {
        Some(GpuVendor::Amd)
    } else if combined.contains("intel")
        || combined.contains("uhd graphics")
        || combined.contains("iris")
        || combined.contains("arc ")
    {
        Some(GpuVendor::Intel)
    } else if !name.trim().is_empty() {
        Some(GpuVendor::Other)
    } else {
        None
    }
}

/// Rounds stream duration to `0..=4` under 5 minutes, and nearest 5 minutes at or above 5 minutes.
pub fn round_minutes(duration: Duration) -> u32 {
    let secs = duration.as_secs();
    if secs < 300 {
        (secs / 60) as u32
    } else {
        let mins = secs as f64 / 60.0;
        let blocks = (mins / 5.0).round() as u32;
        blocks.saturating_mul(5).clamp(5, DAY_MINUTES_CAP)
    }
}

/// Sessions under 30 s that reached every platform without error are not reported; all others are.
pub fn should_report(duration: Duration, via: SessionVia, end: EndReason, dests: &[ReportDestination]) -> bool {
    if end != EndReason::Normal || duration >= Duration::from_secs(QUICK_TEST_SECS) {
        return true;
    }
    if dests.is_empty() {
        return false;
    }
    match via {
        SessionVia::Obs => false,
        SessionVia::Ferrocast => {
            !dests.iter().all(|d| d.reached == Some(true) && d.result == Some(DestResult::Ok) && d.errors.is_empty())
        }
    }
}

/// Builds a strictly validated report body capped under `8 KB` (`<= 8190` bytes at `age_days = 0`).
pub(crate) fn build_report_body(
    snap: &ReportSnapshot,
    sys: &SystemProfile,
    reporter: &str,
    end: EndReason,
) -> ReportBody {
    let duration = Duration::from_millis(snap.duration_ms);
    let (frames, late, skipped, engine_restarts, source_restarts) =
        if snap.via == SessionVia::Ferrocast && snap.stats_observed {
            (
                Some(snap.frames.min(1_000_000_000)),
                Some(snap.late.min(1_000_000_000)),
                Some(snap.skipped.min(1_000_000_000)),
                Some(snap.engine_restarts.min(10_000)),
                Some(snap.source_restarts.min(100_000)),
            )
        } else {
            (None, None, None, None, None)
        };

    let (cpu_avg, cpu_peak) = if snap.via == SessionVia::Ferrocast && snap.cpu_count > 0 {
        let avg = ((snap.cpu_sum as f64 / snap.cpu_count as f64).round() as u32).min(100);
        (Some(avg), snap.cpu_peak.map(|p| p.min(100)))
    } else {
        (None, None)
    };

    let (gpu_avg, gpu_peak) = if snap.via == SessionVia::Ferrocast && snap.gpu_count > 0 {
        let avg = ((snap.gpu_sum as f64 / snap.gpu_count as f64).round() as u32).min(100);
        (Some(avg), snap.gpu_peak.map(|p| p.min(100)))
    } else {
        (None, None)
    };

    let memory_peak_mb = if snap.via == SessionVia::Ferrocast {
        snap.memory_peak_mb.filter(|&m| (1..=16_777_216).contains(&m))
    } else {
        None
    };

    let (width, height, fps, vertical, encoder, codec) = if snap.via == SessionVia::Ferrocast {
        let w = snap.width.filter(|&x| (1..=16_384).contains(&x));
        let h = snap.height.filter(|&x| (1..=16_384).contains(&x));
        let f = snap.fps.filter(|&x| (1..=1_000).contains(&x));
        let vert = match (w, h, snap.vertical) {
            (Some(wv), Some(hv), _) => Some(hv > wv),
            (_, _, v) => v,
        };
        (w, h, f, vert, snap.encoder, snap.codec)
    } else {
        (None, None, None, None, None, None)
    };

    let mut destinations: Vec<ReportDestination> = snap
        .destinations
        .iter()
        .take(MAX_DESTINATIONS)
        .map(|d| {
            let mut copy = d.clone();
            copy.sent = copy.sent.map(|v| v.min(1_000_000_000));
            copy.dropped = copy.dropped.map(|v| v.min(1_000_000_000));
            copy.reconnects = copy.reconnects.map(|v| v.min(10_000));
            copy.kbps_avg = copy.kbps_avg.filter(|&v| v > 0).map(|v| v.min(1_000_000));
            copy.errors.truncate(MAX_ERRORS_PER_DEST);
            copy
        })
        .collect();

    if snap.via == SessionVia::Obs {
        for d in &mut destinations {
            d.reached = None;
            d.sent = None;
            d.dropped = None;
            d.reconnects = None;
            d.kbps_avg = None;
            d.result = None;
            d.errors.clear();
        }
    }

    let mut body = ReportBody {
        schema: 1,
        report_id: snap.report_id.clone(),
        reporter: reporter.to_string(),
        version: sys.version.clone(),
        os: sys.os.clone(),
        os_version: sys.os_version.clone(),
        arch: sys.arch.clone(),
        cpu_cores: sys.cpu_cores.filter(|&c| (1..=1024).contains(&c)),
        memory_gb: sys.memory_gb.filter(|&m| (1..=16_384).contains(&m)),
        gpu: sys.gpu.as_deref().and_then(clean_gpu_name),
        gpu_vendor: sys.gpu_vendor,
        via: snap.via,
        age_days: 0,
        minutes: round_minutes(duration),
        end,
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
    };

    fit_within_8kb(&mut body);
    body
}

fn fit_within_8kb(body: &mut ReportBody) {
    let fits = |b: &ReportBody| serde_json::to_vec(b).is_ok_and(|bytes| bytes.len() < MAX_BODY);
    if fits(body) {
        return;
    }
    for idx in 0..body.destinations.len() {
        body.destinations[idx].errors.clear();
        if fits(body) {
            return;
        }
    }
    while body.destinations.len() > 1 {
        body.destinations.pop();
        if fits(body) {
            return;
        }
    }
    if !fits(body) {
        body.destinations.clear();
    }
}

/// Applies `age_days` (`0..=14`) onto a stored preview Value and returns compact JSON upload bytes.
pub(crate) fn encode_upload_bytes(body: &Value, age_days: u32) -> Option<Vec<u8>> {
    let mut clone = body.clone();
    let obj = clone.as_object_mut()?;
    obj.insert("age_days".to_string(), Value::from(age_days.min(14)));
    let bytes = serde_json::to_vec(&clone).ok()?;
    (bytes.len() <= MAX_BODY).then_some(bytes)
}

/// Returns compact/pretty JSON text for preview (`age_days: 0`).
pub(crate) fn format_preview_text(body: &Value) -> Option<String> {
    serde_json::to_string_pretty(body).ok()
}
