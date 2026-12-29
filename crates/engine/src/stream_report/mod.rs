//! Opt-in stream health and reliability reports (contract in `docs/plan/STREAM-REPORTS.md`).
//!
//! Collects anonymous session, encoder, frame, and Go live destination metrics per stream
//! (one report per stream), persists atomic checkpoints every 30 s for crash recovery, asks
//! at most once after the first stream ends on the PC window only, and uploads only after opt-in
//! while nothing is streaming (and in debug builds only when `FERROCAST_STREAM_REPORTS_DEV=1`
//! targets a loopback relay).

pub(crate) mod body;
pub(crate) mod store;
pub(crate) mod upload;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrocast_core::event::Platform;
use ferrocast_golive::probe::Service;
use ferrocast_golive::{ErrorCode, Health, PushState, PushTelemetry, VideoCodec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sysinfo::{MemoryRefreshKind, RefreshKind, System};
use tokio::sync::{Notify, watch};

use self::body::{
    ChoiceState, DestPlatform, DestResult, EndReason, MAX_ERRORS_PER_DEST, ReportCodec, ReportDestination,
    ReportEncoder, ReportSnapshot, SessionVia, SystemProfile, build_report_body, clean_arch, clean_gpu_name, clean_os,
    clean_os_version, clean_semver, detect_gpu_vendor, format_preview_text, should_report,
};
use self::store::{
    CheckpointRecord, ChoiceLoad, ChoiceRecord, StoredReport, clear_queue, day_from_ms, generate_hex_id,
    is_current_reporter, load_choice, load_preview, load_queue, persist_completed_report, prune_queue,
    remove_checkpoint, remove_preview, save_choice, save_queue, stream_reports_dir, take_checkpoint, write_checkpoint,
};
use crate::frames::LiveFrame;
use crate::{Engine, EngineError, now};

const SAMPLE_EVERY: Duration = Duration::from_secs(5);
const CHECKPOINT_EVERY: Duration = Duration::from_secs(30);
const STATS_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct StreamReportPreview {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamReportsState {
    pub choice: ChoiceState,
    pub ask: bool,
    pub report: Option<StreamReportPreview>,
    pub forgetting: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseKind {
    GoliveNormal,
    GoliveFailedStart,
    ObsOffline,
}

#[derive(Debug, Clone, Copy, Default)]
struct CounterSample {
    frames: u64,
    lagged: u64,
    skipped: u64,
    restarts: u64,
}

#[derive(Debug, Clone)]
struct DestAccum {
    run_id: u64,
    service: Service,
    reached: bool,
    sent: u64,
    dropped: u64,
    reconnects: u64,
    errors: Vec<ErrorCode>,
    kbps_sum: u64,
    kbps_samples: u32,
    last_result: Option<DestResult>,
}

impl DestAccum {
    fn new(service: Service, run_id: u64) -> Self {
        Self {
            run_id,
            service,
            reached: false,
            sent: 0,
            dropped: 0,
            reconnects: 0,
            errors: Vec::new(),
            kbps_sum: 0,
            kbps_samples: 0,
            last_result: None,
        }
    }

    fn push_errors(&mut self, incoming: &[ErrorCode]) {
        for &code in incoming {
            if !self.errors.contains(&code) && self.errors.len() < MAX_ERRORS_PER_DEST {
                self.errors.push(code);
            }
        }
    }

    fn to_report(&self) -> ReportDestination {
        let kbps_avg = if self.kbps_samples > 0 {
            Some(u32::try_from(self.kbps_sum / u64::from(self.kbps_samples)).unwrap_or(1_000_000))
        } else {
            None
        };
        ReportDestination {
            platform: DestPlatform::from(self.service),
            reached: Some(self.reached),
            sent: Some(self.sent),
            dropped: Some(self.dropped),
            reconnects: Some(u32::try_from(self.reconnects).unwrap_or(10_000)),
            kbps_avg,
            result: self.last_result,
            errors: self.errors.clone(),
        }
    }
}

#[derive(Debug)]
struct ActiveSession {
    report_id: String,
    via: SessionVia,
    started_at: Instant,
    obs_platforms: Vec<DestPlatform>,
    dest_order: Vec<String>,
    retired_dests: HashMap<String, DestAccum>,
    live_dests: HashMap<String, DestAccum>,
    retired_run_ids: HashSet<u64>,
    /// Counted in the report before this one (see `RuntimeInner::run_bases`).
    run_bases: HashMap<u64, PushTelemetry>,
    /// The Studio streamed during this report, so its counters belong here.
    studio_seen: bool,
    last_counters: Option<CounterSample>,
    stats_observed: bool,
    frames: u64,
    late: u64,
    skipped: u64,
    engine_restarts: u32,
    source_restarts: u32,
    cpu_sum: u64,
    cpu_count: u32,
    cpu_peak: Option<u32>,
    gpu_sum: u64,
    gpu_count: u32,
    gpu_peak: Option<u32>,
    memory_peak_mb: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    vertical: Option<bool>,
    encoder: Option<ReportEncoder>,
    codec: Option<ReportCodec>,
    sampler_cancel: watch::Sender<bool>,
    #[cfg(test)]
    extra_duration: Duration,
}

impl ActiveSession {
    fn new(via: SessionVia) -> Option<Self> {
        let report_id = generate_hex_id().ok()?;
        let (sampler_cancel, _) = watch::channel(false);
        Some(Self {
            report_id,
            via,
            started_at: Instant::now(),
            obs_platforms: Vec::new(),
            dest_order: Vec::new(),
            retired_dests: HashMap::new(),
            live_dests: HashMap::new(),
            retired_run_ids: HashSet::new(),
            run_bases: HashMap::new(),
            studio_seen: false,
            last_counters: None,
            stats_observed: false,
            frames: 0,
            late: 0,
            skipped: 0,
            engine_restarts: 0,
            source_restarts: 0,
            cpu_sum: 0,
            cpu_count: 0,
            cpu_peak: None,
            gpu_sum: 0,
            gpu_count: 0,
            gpu_peak: None,
            memory_peak_mb: None,
            width: None,
            height: None,
            fps: None,
            vertical: None,
            encoder: None,
            codec: None,
            sampler_cancel,
            #[cfg(test)]
            extra_duration: Duration::ZERO,
        })
    }

    fn ensure_dest_order(&mut self, id: &str) {
        if !self.dest_order.iter().any(|d| d == id) {
            self.dest_order.push(id.to_string());
        }
    }

    fn note_obs_platform(&mut self, p: Platform) {
        if let Some(dp) = DestPlatform::from_event_platform(p)
            && !self.obs_platforms.contains(&dp)
        {
            self.obs_platforms.push(dp);
        }
    }

    /// `closing`: the Studio's stream is already off, so an engine that starts from 0 has stopped
    /// with it and isn't a restart.
    fn record_engine_stats(&mut self, engine_val: &Value, closing: bool) {
        let cur_frames = engine_val.get("frames").and_then(Value::as_u64);
        let cur_lagged = engine_val.get("lagged").and_then(Value::as_u64);
        let cur_skipped = engine_val.get("skipped").and_then(Value::as_u64);
        let cur_restarts = engine_val.get("restarts").and_then(Value::as_u64);

        if let (Some(f), Some(l), Some(s), Some(r)) = (cur_frames, cur_lagged, cur_skipped, cur_restarts) {
            let cur = CounterSample { frames: f, lagged: l, skipped: s, restarts: r };
            if let Some(prev) = self.last_counters {
                let restarted = cur.frames < prev.frames
                    || cur.lagged < prev.lagged
                    || cur.skipped < prev.skipped
                    || cur.restarts < prev.restarts;
                if restarted && closing {
                    return;
                }
                if restarted {
                    self.engine_restarts = self.engine_restarts.saturating_add(1);
                    self.frames = self.frames.saturating_add(cur.frames);
                    self.late = self.late.saturating_add(cur.lagged);
                    self.skipped = self.skipped.saturating_add(cur.skipped);
                    self.source_restarts =
                        self.source_restarts.saturating_add(u32::try_from(cur.restarts).unwrap_or(u32::MAX));
                } else {
                    self.frames = self.frames.saturating_add(cur.frames - prev.frames);
                    self.late = self.late.saturating_add(cur.lagged - prev.lagged);
                    self.skipped = self.skipped.saturating_add(cur.skipped - prev.skipped);
                    self.source_restarts = self
                        .source_restarts
                        .saturating_add(u32::try_from(cur.restarts - prev.restarts).unwrap_or(u32::MAX));
                }
            } else {
                self.stats_observed = true;
            }
            self.last_counters = Some(cur);
        }

        if let Some(cpu) = engine_val.get("cpu").and_then(Value::as_f64)
            && cpu.is_finite()
            && cpu >= 0.0
        {
            let pct = cpu.clamp(0.0, 100.0).round() as u32;
            self.cpu_sum = self.cpu_sum.saturating_add(u64::from(pct));
            self.cpu_count = self.cpu_count.saturating_add(1);
            self.cpu_peak = Some(self.cpu_peak.map_or(pct, |p| p.max(pct)));
        }

        if let Some(gpu) = engine_val.get("gpu_pct").and_then(Value::as_f64)
            && gpu.is_finite()
            && gpu >= 0.0
        {
            let pct = gpu.clamp(0.0, 100.0).round() as u32;
            self.gpu_sum = self.gpu_sum.saturating_add(u64::from(pct));
            self.gpu_count = self.gpu_count.saturating_add(1);
            self.gpu_peak = Some(self.gpu_peak.map_or(pct, |p| p.max(pct)));
        }

        if let Some(mem) = engine_val.get("memory_mb").and_then(Value::as_u64)
            && mem > 0
        {
            self.memory_peak_mb = Some(self.memory_peak_mb.map_or(mem, |p| p.max(mem)));
        }
    }

    /// What a sender counted during this report only.
    fn since_base(&self, run_id: u64, telem: &PushTelemetry, health: &Health) -> PushTelemetry {
        let mut t = telem.clone();
        t.dropped = t.dropped.max(health.dropped);
        if let Some(base) = self.run_bases.get(&run_id) {
            t.sent = t.sent.saturating_sub(base.sent);
            t.dropped = t.dropped.saturating_sub(base.dropped);
            t.reconnects = t.reconnects.saturating_sub(base.reconnects);
            t.errors.retain(|e| !base.errors.contains(e));
        }
        t
    }

    /// The totals of the senders still running at the end of this report.
    fn bases_for_next(&self) -> HashMap<u64, PushTelemetry> {
        // OBS's report counts no senders: what it was handed goes on to the next one.
        if self.via == SessionVia::Obs {
            return self.run_bases.clone();
        }
        self.live_dests
            .values()
            .map(|d| {
                let mut t = self.run_bases.get(&d.run_id).cloned().unwrap_or_default();
                t.sent = t.sent.saturating_add(d.sent);
                t.dropped = t.dropped.saturating_add(d.dropped);
                t.reconnects = t.reconnects.saturating_add(d.reconnects);
                t.errors.extend(d.errors.iter().copied());
                (d.run_id, t)
            })
            .collect()
    }

    fn update_live_dests(&mut self, live_runs: &[(String, u64, Service, PushTelemetry, Health)], sample_kbps: bool) {
        for (id, run_id, service, telem, health) in live_runs {
            if self.retired_run_ids.contains(run_id) {
                continue;
            }
            self.ensure_dest_order(id);
            let telem = self.since_base(*run_id, telem, health);
            let entry = self.live_dests.entry(id.clone()).or_insert_with(|| DestAccum::new(*service, *run_id));
            if entry.run_id != *run_id {
                *entry = DestAccum::new(*service, *run_id);
            }
            entry.service = *service;
            let live_now = matches!(health.state, PushState::Live);
            entry.reached = entry.reached || telem.reached || live_now;
            entry.sent = telem.sent;
            entry.dropped = telem.dropped;
            entry.reconnects = telem.reconnects;
            entry.push_errors(&telem.errors);
            if sample_kbps && live_now && health.kbps > 0 {
                entry.kbps_sum = entry.kbps_sum.saturating_add(u64::from(health.kbps));
                entry.kbps_samples = entry.kbps_samples.saturating_add(1);
            }
            entry.last_result = result_from_health(health, entry.reached);
        }
        // One that isn't running any more stays until `retire_dest` takes its totals over.
    }

    fn retire_dest(&mut self, id: &str, run_id: u64, service: Service, telem: &PushTelemetry, health: &Health) {
        if !self.retired_run_ids.insert(run_id) {
            return;
        }
        self.ensure_dest_order(id);
        let telem = self.since_base(run_id, telem, health);
        let live_kbps = if self.live_dests.get(id).is_some_and(|l| l.run_id == run_id) {
            self.live_dests.remove(id).map(|l| (l.kbps_sum, l.kbps_samples)).unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let acc = self.retired_dests.entry(id.to_string()).or_insert_with(|| DestAccum::new(service, run_id));
        acc.service = service;
        let run_reached = telem.reached || matches!(health.state, PushState::Live);
        acc.reached |= run_reached;
        acc.sent = acc.sent.saturating_add(telem.sent);
        acc.dropped = acc.dropped.saturating_add(telem.dropped);
        acc.reconnects = acc.reconnects.saturating_add(telem.reconnects);
        acc.push_errors(&telem.errors);
        acc.kbps_sum = acc.kbps_sum.saturating_add(live_kbps.0);
        acc.kbps_samples = acc.kbps_samples.saturating_add(live_kbps.1);
        if let Some(res) = result_from_health(health, acc.reached) {
            acc.last_result = Some(match (acc.last_result, res) {
                // If an earlier paused run reached the platform and the new pause ends, preserve ok unless failed.
                (Some(DestResult::Ok), DestResult::Ok) => DestResult::Ok,
                _ => res,
            });
        }
    }

    fn record_blocked_dest(&mut self, id: &str, service: Service, code: ErrorCode, refused: bool) {
        self.ensure_dest_order(id);
        let acc = self.retired_dests.entry(id.to_string()).or_insert_with(|| DestAccum::new(service, 0));
        acc.service = service;
        acc.push_errors(&[code]);
        if !acc.reached {
            acc.last_result = Some(if refused { DestResult::Refused } else { DestResult::GaveUp });
        }
    }

    fn snapshot_destinations(&self) -> Vec<ReportDestination> {
        if self.via == SessionVia::Obs && self.dest_order.is_empty() {
            return self
                .obs_platforms
                .iter()
                .map(|&p| ReportDestination {
                    platform: p,
                    reached: None,
                    sent: None,
                    dropped: None,
                    reconnects: None,
                    kbps_avg: None,
                    result: None,
                    errors: Vec::new(),
                })
                .collect();
        }
        let mut out = Vec::with_capacity(self.dest_order.len());
        for id in &self.dest_order {
            let ret = self.retired_dests.get(id);
            let cur = self.live_dests.get(id);
            match (ret, cur) {
                (None, None) => {}
                (Some(a), None) | (None, Some(a)) => out.push(a.to_report()),
                (Some(r), Some(c)) => {
                    let mut merged = r.clone();
                    merged.service = c.service;
                    merged.reached |= c.reached;
                    merged.sent = merged.sent.saturating_add(c.sent);
                    merged.dropped = merged.dropped.saturating_add(c.dropped);
                    merged.reconnects = merged.reconnects.saturating_add(c.reconnects);
                    merged.push_errors(&c.errors);
                    merged.kbps_sum = merged.kbps_sum.saturating_add(c.kbps_sum);
                    merged.kbps_samples = merged.kbps_samples.saturating_add(c.kbps_samples);
                    if let Some(res) = c.last_result {
                        merged.last_result = Some(res);
                    } else if merged.reached && merged.last_result.is_none() {
                        merged.last_result = Some(DestResult::Ok);
                    }
                    out.push(merged.to_report());
                }
            }
        }
        out
    }

    fn snapshot(&self) -> ReportSnapshot {
        let mut dests = self.snapshot_destinations();
        for d in &mut dests {
            if d.reached == Some(true) && d.result.is_none() {
                d.result = Some(DestResult::Ok);
            }
        }
        let elapsed = {
            #[cfg(test)]
            {
                self.started_at.elapsed().saturating_add(self.extra_duration)
            }
            #[cfg(not(test))]
            {
                self.started_at.elapsed()
            }
        };
        ReportSnapshot {
            report_id: self.report_id.clone(),
            via: self.via,
            duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            width: self.width,
            height: self.height,
            fps: self.fps,
            vertical: self.vertical,
            encoder: self.encoder,
            codec: self.codec,
            stats_observed: self.stats_observed,
            frames: self.frames,
            late: self.late,
            skipped: self.skipped,
            engine_restarts: self.engine_restarts,
            source_restarts: self.source_restarts,
            cpu_sum: self.cpu_sum,
            cpu_count: self.cpu_count,
            cpu_peak: self.cpu_peak,
            gpu_sum: self.gpu_sum,
            gpu_count: self.gpu_count,
            gpu_peak: self.gpu_peak,
            memory_peak_mb: self.memory_peak_mb,
            destinations: dests,
        }
    }
}

fn result_from_health(health: &Health, reached: bool) -> Option<DestResult> {
    match &health.state {
        PushState::Failed { refused, .. } => Some(if *refused { DestResult::Refused } else { DestResult::GaveUp }),
        PushState::Live | PushState::Paused { .. } => Some(DestResult::Ok),
        _ if reached => Some(DestResult::Ok),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct RuntimeInner {
    active: Option<ActiveSession>,
    cached_system: Option<SystemProfile>,
    retry_until: Option<Instant>,
    /// The report a crash left open, read before anything can go live (`stream_report_load_leftover`).
    leftover: Option<CheckpointRecord>,
    /// What senders that outlived the last report had counted by its end, by run.
    run_bases: HashMap<u64, PushTelemetry>,
    #[cfg(test)]
    test_dev_env: Option<Option<&'static str>>,
}

#[derive(Debug)]
pub(crate) struct StreamReportRuntime {
    inner: Mutex<RuntimeInner>,
    /// Serializes reads/writes to `<data_dir>/stream-reports/*.json`. Never held across network calls.
    io_lock: tokio::sync::Mutex<()>,
    /// Serializes relay upload requests so `choice = off` awaits any in-flight upload cleanly.
    upload_op: tokio::sync::Mutex<()>,
    /// Non-zero while `PUT /choice { choice: "off" }` is waiting to stop further uploads after any
    /// in-flight request completes.
    off_pending: AtomicUsize,
    /// Fail-closed in-memory opt-out flag set when persisting `choice = "off"` failed on disk.
    opt_out_blocked: AtomicBool,
    sampler_tasks: Arc<AtomicUsize>,
    sampler_done: Arc<Notify>,
    shutdown: watch::Sender<bool>,
    started: AtomicBool,
}

impl Default for StreamReportRuntime {
    fn default() -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            inner: Mutex::new(RuntimeInner::default()),
            io_lock: tokio::sync::Mutex::new(()),
            upload_op: tokio::sync::Mutex::new(()),
            off_pending: AtomicUsize::new(0),
            opt_out_blocked: AtomicBool::new(false),
            sampler_tasks: Arc::new(AtomicUsize::new(0)),
            sampler_done: Arc::new(Notify::new()),
            shutdown,
            started: AtomicBool::new(false),
        }
    }
}

impl StreamReportRuntime {
    pub(crate) fn is_sending_blocked(&self) -> bool {
        self.off_pending.load(Ordering::SeqCst) > 0 || self.opt_out_blocked.load(Ordering::SeqCst)
    }

    pub(crate) fn is_opt_out_blocked(&self) -> bool {
        self.opt_out_blocked.load(Ordering::SeqCst)
    }

    pub(crate) fn is_session_open(&self) -> bool {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).active.is_some()
    }

    pub(crate) fn retry_until(&self) -> Option<Instant> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).retry_until
    }

    pub(crate) fn set_retry_until(&self, until: Instant) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).retry_until = Some(until);
    }

    #[cfg(test)]
    pub(crate) fn test_dev_env(&self) -> Option<Option<&'static str>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).test_dev_env
    }

    #[cfg(test)]
    pub(crate) fn set_test_dev_env(&self, val: Option<Option<&'static str>>) {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).test_dev_env = val;
    }
}

/// How long the end of a stream waits for the PC's profile when nothing has read it yet.
const PROFILE_WAIT: Duration = Duration::from_secs(1);

/// What is known without asking the PC anything.
fn bare_system_profile() -> SystemProfile {
    SystemProfile {
        version: clean_semver(env!("CARGO_PKG_VERSION")),
        os: clean_os(std::env::consts::OS),
        os_version: None,
        arch: clean_arch(std::env::consts::ARCH),
        cpu_cores: None,
        memory_gb: None,
        gpu: None,
        gpu_vendor: None,
    }
}

pub(crate) fn probe_system_profile_blocking() -> SystemProfile {
    let os = clean_os(std::env::consts::OS);
    let arch = clean_arch(std::env::consts::ARCH);
    let version = clean_semver(env!("CARGO_PKG_VERSION"));
    let os_version = System::os_version().as_deref().and_then(clean_os_version);
    let cpu_cores = System::physical_core_count()
        .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
        .and_then(|c| u32::try_from(c).ok())
        .map(|c| c.clamp(1, 1024));
    let sys = System::new_with_specifics(RefreshKind::nothing().with_memory(MemoryRefreshKind::everything()));
    let mem_bytes = sys.total_memory();
    let memory_gb = if mem_bytes > 0 {
        let gb = ((mem_bytes as f64) / (1024.0 * 1024.0 * 1024.0)).round() as u64;
        Some(gb.clamp(1, 16_384))
    } else {
        None
    };

    let gpu_probe = ferrocore::diagnostics_probe::probe_gpu();
    let gpu = clean_gpu_name(&gpu_probe.name);
    let gpu_vendor = detect_gpu_vendor(&gpu_probe.name, &gpu_probe.driver, &gpu_probe.backend, gpu_probe.is_software);

    SystemProfile { version, os, os_version, arch, cpu_cores, memory_gb, gpu, gpu_vendor }
}

fn infer_encoder_and_codec(
    encoder_setting: Option<&str>,
    video_encoder: Option<&str>,
    hub_codec: Option<VideoCodec>,
) -> (Option<ReportEncoder>, Option<ReportCodec>) {
    let enc = if let Some(id) = video_encoder.filter(|s| !s.is_empty()) {
        let low = id.to_ascii_lowercase();
        if low.contains("x264") || low.contains("svt") || low.contains("aom") || low.contains("software") {
            Some(ReportEncoder::Software)
        } else {
            Some(ReportEncoder::Hardware)
        }
    } else {
        match encoder_setting {
            Some("software") => Some(ReportEncoder::Software),
            Some("hardware") => Some(ReportEncoder::Hardware),
            _ => None,
        }
    };

    let codec = if let Some(id) = video_encoder.filter(|s| !s.is_empty()) {
        let low = id.to_ascii_lowercase();
        if low.contains("av1") {
            Some(ReportCodec::Av1)
        } else if low.contains("hevc") || low.contains("h265") {
            Some(ReportCodec::Hevc)
        } else {
            Some(ReportCodec::H264)
        }
    } else if let Some(hc) = hub_codec {
        match hc {
            VideoCodec::H264 => Some(ReportCodec::H264),
            VideoCodec::Hevc => Some(ReportCodec::Hevc),
            VideoCodec::Av1 => Some(ReportCodec::Av1),
            VideoCodec::Vp9 => None,
        }
    } else {
        None
    };
    (enc, codec)
}

impl Engine {
    pub(crate) fn stream_report_is_streaming(&self) -> bool {
        self.inner.stream_report.is_session_open()
            || self.golive_stream_running()
            || self.state().live.values().any(|l| *l)
    }

    pub(crate) async fn stream_report_system_profile(&self) -> SystemProfile {
        if let Some(cached) =
            self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).cached_system.clone()
        {
            return cached;
        }
        let probed =
            tokio::task::spawn_blocking(probe_system_profile_blocking).await.unwrap_or_else(|_| bare_system_profile());
        let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.cached_system.get_or_insert_with(|| probed.clone()).clone()
    }

    /// Takes the checkpoint a crash left behind out of the file, before a new stream can write its
    /// own there. The file goes before the report is queued, so one stream never reports twice.
    pub(crate) async fn stream_report_load_leftover(&self) {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let left = tokio::task::spawn_blocking(move || take_checkpoint(&dir)).await.ok().flatten();
        self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).leftover = left;
    }

    /// Startup hook: recovers any unended checkpoint as `unclean`, prunes expired reports, retries
    /// any pending `forget` request on the relay, and flushes queued reports if opted in.
    pub(crate) async fn stream_report_startup(&self) {
        if self.inner.stream_report.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let dir = stream_reports_dir(&self.inner.data_dir);
        let today_day = day_from_ms(now().0);

        let (to_forget, ask_due, should_flush) = {
            let _io = self.inner.stream_report.io_lock.lock().await;
            let streaming = self.stream_report_is_streaming();
            let opt_out_blocked = self.inner.stream_report.is_opt_out_blocked();
            let recovered_cp = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).leftover.take();
            tokio::task::spawn_blocking(move || {
                let choice_load = load_choice(&dir);
                let ChoiceLoad::Loaded(mut rec) = choice_load else {
                    return (false, false, false);
                };

                if rec.choice == ChoiceState::Off || opt_out_blocked {
                    let _ = clear_queue(&dir);
                    let _ = remove_preview(&dir);
                    return (rec.has_pending_forgets(), false, false);
                }

                if let Some(cp) = recovered_cp {
                    let reporter = match &rec.reporter {
                        Some(r) => Some(r.clone()),
                        None => match generate_hex_id() {
                            Ok(fresh) => {
                                rec.reporter = Some(fresh.clone());
                                if save_choice(&dir, &rec) { Some(fresh) } else { None }
                            }
                            Err(()) => None,
                        },
                    };
                    if let Some(reporter) = reporter {
                        let body = build_report_body(&cp.snap, &cp.sys, &reporter, EndReason::Unclean);
                        if let Ok(val) = serde_json::to_value(&body) {
                            let stored = StoredReport { id: cp.snap.report_id, ended_day: today_day, body: val };
                            persist_completed_report(&dir, &stored, today_day, rec.choice == ChoiceState::On);
                        }
                    }
                }

                let mut queue = load_queue(&dir, today_day);
                if rec.choice == ChoiceState::On {
                    let pruned = prune_queue(queue, today_day);
                    let _ = save_queue(&dir, &pruned);
                    queue = pruned;
                } else {
                    let _ = clear_queue(&dir);
                    queue.clear();
                }

                let preview = load_preview(&dir, today_day);
                let ask_due = rec.choice == ChoiceState::Unset && !rec.asked && preview.is_some() && !streaming;
                let should_flush = rec.choice == ChoiceState::On && !queue.is_empty();
                (rec.has_pending_forgets(), ask_due, should_flush)
            })
            .await
            .unwrap_or((false, false, false))
        };

        if ask_due {
            self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": true })));
        }

        if to_forget || should_flush {
            self.stream_report_sync().await;
        }
    }

    pub(crate) fn spawn_stream_report_startup(&self) {
        let engine = self.clone();
        tokio::spawn(async move { engine.stream_report_startup().await });
    }

    /// Stops any active sampler task cleanly on engine shutdown and finalizes any open session as
    /// `normal` (e.g. an active external OBS session when the desktop closes cleanly) so the next
    /// startup never misreports a clean quit as `unclean`.
    pub(crate) fn stream_report_shutdown(&self) {
        let _ = self.inner.stream_report.shutdown.send(true);
        let taken = {
            let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = guard.active.take() {
                let _ = active.sampler_cancel.send(true);
                Some((active.snapshot(), guard.cached_system.clone()))
            } else {
                None
            }
        };
        let Some((snap, cached_sys)) = taken else {
            return;
        };
        let dir = stream_reports_dir(&self.inner.data_dir);
        let _ = remove_checkpoint(&dir);
        let sys = cached_sys.unwrap_or_else(|| SystemProfile {
            version: clean_semver(env!("CARGO_PKG_VERSION")),
            os: clean_os(std::env::consts::OS),
            os_version: None,
            arch: clean_arch(std::env::consts::ARCH),
            cpu_cores: None,
            memory_gb: None,
            gpu: None,
            gpu_vendor: None,
        });
        let end = match snap.via {
            SessionVia::Obs => EndReason::Normal,
            SessionVia::Ferrocast => infer_golive_end_reason(&snap.destinations),
        };
        if !should_report(Duration::from_millis(snap.duration_ms), snap.via, end, &snap.destinations) {
            return;
        }
        let ChoiceLoad::Loaded(mut rec) = load_choice(&dir) else {
            return;
        };
        if rec.choice == ChoiceState::Off || self.inner.stream_report.is_opt_out_blocked() {
            return;
        }
        let reporter = match &rec.reporter {
            Some(r) => r.clone(),
            None => {
                let Ok(fresh) = generate_hex_id() else {
                    return;
                };
                rec.reporter = Some(fresh.clone());
                if !save_choice(&dir, &rec) {
                    return;
                }
                fresh
            }
        };
        let body = build_report_body(&snap, &sys, &reporter, end);
        let Ok(val) = serde_json::to_value(&body) else {
            return;
        };
        let today_day = day_from_ms(now().0);
        let stored = StoredReport { id: snap.report_id, ended_day: today_day, body: val };
        persist_completed_report(&dir, &stored, today_day, rec.choice == ChoiceState::On);
    }

    /// Opens or upgrades the active session to `via: "ferrocast"` when the first Go live
    /// destination starts trying or sending. Idempotent if a `ferrocast` session is already open.
    pub(crate) fn stream_report_golive_open(&self) {
        let cancel_to_spawn = {
            let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = guard.active.as_mut() {
                if active.via == SessionVia::Obs {
                    active.via = SessionVia::Ferrocast;
                }
                None
            } else if let Some(mut sess) = ActiveSession::new(SessionVia::Ferrocast) {
                sess.run_bases = std::mem::take(&mut guard.run_bases);
                let cancel = sess.sampler_cancel.subscribe();
                guard.active = Some(sess);
                Some(cancel)
            } else {
                None
            }
        };

        if let Some(cancel) = cancel_to_spawn {
            let engine = self.clone();
            tokio::spawn(async move {
                engine.run_session_sampler(cancel).await;
            });
        }
    }

    /// Records a Studio start failure when Go live destinations were enabled, without disturbing the
    /// report of a stream that is already running.
    pub(crate) async fn stream_report_record_studio_failed_start(&self) {
        let obs_owns_active = {
            let guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.active.as_ref().is_some_and(|a| a.via == SessionVia::Obs)
        };
        // OBS can be streaming through Ferrocast meanwhile: that report belongs to its stream.
        if obs_owns_active || self.golive_stream_running() {
            return;
        }
        self.stream_report_golive_open();
        self.stream_report_close(CloseKind::GoliveFailedStart).await;
    }

    /// Opens (or adds an external live platform to) a `via: "obs"` session when a platform says
    /// live and Go live is not active. Never overrides an active `ferrocast` session.
    pub(crate) fn stream_report_obs_online(&self, platform: Platform) {
        if self.golive_stream_running() {
            return;
        }
        let cancel_to_spawn = {
            let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = guard.active.as_mut() {
                if active.via == SessionVia::Obs {
                    active.note_obs_platform(platform);
                }
                None
            } else if let Some(mut sess) = ActiveSession::new(SessionVia::Obs) {
                sess.note_obs_platform(platform);
                sess.run_bases = std::mem::take(&mut guard.run_bases);
                let cancel = sess.sampler_cancel.subscribe();
                guard.active = Some(sess);
                Some(cancel)
            } else {
                None
            }
        };

        if let Some(cancel) = cancel_to_spawn {
            let engine = self.clone();
            tokio::spawn(async move {
                engine.run_session_sampler(cancel).await;
            });
        }
    }

    /// Archives telemetry of a single Go live forwarder run before it is stopped or replaced,
    /// so `sent`, `dropped`, `reconnects`, and `errors` add up cleanly across destination restarts.
    pub(crate) fn stream_report_golive_dest_retire(
        &self,
        dest_id: &str,
        run_id: u64,
        service: Service,
        telem: &PushTelemetry,
        health: &Health,
    ) {
        let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.active.as_mut()
            && active.via == SessionVia::Ferrocast
        {
            active.retire_dest(dest_id, run_id, service, telem, health);
        }
    }

    /// Records a destination that failed to start before spawning a forwarder (e.g. missing key).
    pub(crate) fn stream_report_golive_dest_blocked(
        &self,
        dest_id: &str,
        service: Service,
        code: ErrorCode,
        refused: bool,
    ) {
        let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(active) = guard.active.as_mut()
            && active.via == SessionVia::Ferrocast
        {
            active.record_blocked_dest(dest_id, service, code, refused);
        }
    }

    async fn run_session_sampler(&self, mut cancel: watch::Receiver<bool>) {
        struct SamplerCountGuard {
            tasks: Arc<AtomicUsize>,
            done: Arc<Notify>,
        }
        impl Drop for SamplerCountGuard {
            fn drop(&mut self) {
                self.tasks.fetch_sub(1, Ordering::SeqCst);
                self.done.notify_waiters();
            }
        }
        self.inner.stream_report.sampler_tasks.fetch_add(1, Ordering::SeqCst);
        let _sampler_guard = SamplerCountGuard {
            tasks: self.inner.stream_report.sampler_tasks.clone(),
            done: self.inner.stream_report.sampler_done.clone(),
        };

        let mut shutdown = self.inner.stream_report.shutdown.subscribe();
        let sys = self.stream_report_system_profile().await;
        self.sample_session_once(false, false).await;
        self.write_session_checkpoint(&sys).await;

        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        // Consume immediate first tick; we already sampled & wrote initial checkpoint above.
        tick.tick().await;
        let mut last_cp = Instant::now();

        loop {
            tokio::select! {
                res = cancel.changed() => {
                    if res.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    if *cancel.borrow() || *shutdown.borrow() {
                        break;
                    }
                    self.sample_session_once(true, false).await;
                    if last_cp.elapsed() >= CHECKPOINT_EVERY {
                        self.write_session_checkpoint(&sys).await;
                        last_cp = Instant::now();
                    }
                }
            }
        }
    }

    /// `closing`: the last sample of a report, when the Studio's stream is already off.
    async fn sample_session_once(&self, sample_kbps: bool, closing: bool) {
        let (expected_report_id, studio_seen) = {
            let guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            let Some(active) = guard.active.as_ref() else {
                return;
            };
            (active.report_id.clone(), active.studio_seen)
        };
        let studio_live = self.is_studio_live();
        let studio_owns = studio_live || (closing && studio_seen);
        let live_dests = self.golive_dest_telemetry_snapshot();
        let hub_stats = self.golive_primary_hub_stats();

        let (studio_stats, studio_settings) = if studio_owns && let Ok(host) = self.studio_host() {
            let st_fut = tokio::time::timeout(STATS_TIMEOUT, host.stats());
            let cfg_fut = tokio::time::timeout(STATS_TIMEOUT, host.settings());
            let (st_res, cfg_res) = tokio::join!(st_fut, cfg_fut);
            (st_res.ok().and_then(|r| r.ok()), cfg_res.ok())
        } else {
            (None, None)
        };

        let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(active) = guard.active.as_mut().filter(|a| a.report_id == expected_report_id) else {
            return;
        };

        active.studio_seen |= studio_live;
        if !live_dests.is_empty() && active.via == SessionVia::Ferrocast {
            active.update_live_dests(&live_dests, sample_kbps);
        }

        if let Some(st) = studio_stats.as_ref() {
            if let Some(engine_val) = st.get("engine") {
                active.record_engine_stats(engine_val, !studio_live);
            }
            if active.width.is_none() || active.height.is_none() {
                let cw = st
                    .get("canvas")
                    .and_then(|c| c.get("width"))
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                let ch = st
                    .get("canvas")
                    .and_then(|c| c.get("height"))
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                if let (Some(w), Some(h)) = (cw.filter(|&x| x > 0), ch.filter(|&x| x > 0)) {
                    active.width = Some(w);
                    active.height = Some(h);
                    active.vertical = Some(h > w);
                }
            }
        }

        if let Some(cfg) = studio_settings.as_ref() {
            let (w, h) = match cfg.scale {
                Some([sw, sh]) if sw > 0 && sh > 0 => (sw, sh),
                _ => (cfg.width, cfg.height),
            };
            if w > 0 && h > 0 {
                active.width = Some(w);
                active.height = Some(h);
                active.vertical = Some(h > w);
            }
            if cfg.fps > 0 {
                active.fps = Some(cfg.fps);
            }
            let (enc, codec) = infer_encoder_and_codec(
                Some(cfg.encoder.as_str()),
                cfg.video_encoder.as_deref(),
                hub_stats.as_ref().and_then(|s| s.video_codec),
            );
            if enc.is_some() {
                active.encoder = enc;
            }
            if codec.is_some() {
                active.codec = codec;
            }
        } else if let Some(hs) = hub_stats.as_ref() {
            if active.width.is_none()
                && let (Some(w), Some(h)) = (hs.width.filter(|&x| x > 0), hs.height.filter(|&x| x > 0))
            {
                active.width = Some(w);
                active.height = Some(h);
                active.vertical = Some(h > w);
            }
            if active.fps.is_none()
                && let Some(fps) = hs.fps.map(|f| f.round() as u32).filter(|&x| x > 0)
            {
                active.fps = Some(fps);
            }
            if active.codec.is_none() {
                let (_, codec) = infer_encoder_and_codec(None, None, hs.video_codec);
                active.codec = codec;
            }
        }
    }

    async fn write_session_checkpoint(&self, sys: &SystemProfile) {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let _io = self.inner.stream_report.io_lock.lock().await;
        let snap = {
            let guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            guard.active.as_ref().map(|a| a.snapshot())
        };
        let Some(snap) = snap else {
            return;
        };
        let sys = sys.clone();
        let quitting = self.inner.stream_report.shutdown.subscribe();
        let _ = tokio::task::spawn_blocking(move || {
            match load_choice(&dir) {
                ChoiceLoad::Loaded(rec) if rec.choice != ChoiceState::Off => {
                    let cp = CheckpointRecord { snap, sys };
                    let _ = write_checkpoint(&dir, &cp);
                    // A clean quit already wrote this stream's report: nothing is left to recover.
                    if *quitting.borrow() {
                        let _ = remove_checkpoint(&dir);
                    }
                }
                _ => {
                    // Choice is `off` or damaged: never keep a checkpoint.
                    let _ = remove_checkpoint(&dir);
                }
            }
        })
        .await;
    }

    /// Closes an active stream session, removes any checkpoint BEFORE queueing the finished report,
    /// checks the `< 30 s` filter, saves preview/queue cleanly, emits `stream_reports` live frame if
    /// due, and triggers background upload if opted in.
    pub(crate) async fn stream_report_close(&self, kind: CloseKind) {
        // Perform one fast final stats capture before detaching active session if still open.
        let need_sample = {
            let guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            match (kind, guard.active.as_ref()) {
                (CloseKind::ObsOffline, Some(a)) => a.via == SessionVia::Obs,
                (CloseKind::GoliveNormal | CloseKind::GoliveFailedStart, Some(a)) => a.via == SessionVia::Ferrocast,
                (_, None) => false,
            }
        };
        if !need_sample {
            return;
        }

        if !matches!(kind, CloseKind::ObsOffline) {
            self.sample_session_once(false, true).await;
        }

        let taken = {
            let mut guard = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner());
            let should_take = match (kind, guard.active.as_ref()) {
                (CloseKind::ObsOffline, Some(a)) => a.via == SessionVia::Obs,
                (CloseKind::GoliveNormal | CloseKind::GoliveFailedStart, Some(a)) => a.via == SessionVia::Ferrocast,
                (_, None) => false,
            };
            if should_take && let Some(active) = guard.active.take() {
                let _ = active.sampler_cancel.send(true);
                let snap = active.snapshot();
                guard.run_bases = active.bases_for_next();
                Some((snap, guard.cached_system.clone()))
            } else {
                None
            }
        };

        let Some((snap, cached_sys)) = taken else {
            return;
        };

        let end = match kind {
            CloseKind::GoliveFailedStart => EndReason::FailedStart,
            CloseKind::ObsOffline => EndReason::Normal,
            CloseKind::GoliveNormal => infer_golive_end_reason(&snap.destinations),
        };
        let duration = Duration::from_millis(snap.duration_ms);
        let dir = stream_reports_dir(&self.inner.data_dir);

        // Quick-check `< 30 s` filter before touching system probe or reporter id, EXCEPT always remove checkpoint.
        if !should_report(duration, snap.via, end, &snap.destinations) {
            let _io = self.inner.stream_report.io_lock.lock().await;
            let _ = tokio::task::spawn_blocking(move || remove_checkpoint(&dir)).await;
            return;
        }
        // Stopping (and the next start) waits for this: a slow graphics driver must not hold it up.
        let sys = match cached_sys {
            Some(s) => s,
            None => tokio::time::timeout(PROFILE_WAIT, self.stream_report_system_profile())
                .await
                .unwrap_or_else(|_| bare_system_profile()),
        };
        let today_day = day_from_ms(now().0);

        let (ask_due, should_upload) = {
            let _io = self.inner.stream_report.io_lock.lock().await;
            let streaming = self.stream_report_is_streaming();
            let opt_out_blocked = self.inner.stream_report.is_opt_out_blocked();
            tokio::task::spawn_blocking(move || {
                // Critical crash invariant: checkpoint is ALWAYS removed before queueing.
                let _ = remove_checkpoint(&dir);

                let ChoiceLoad::Loaded(mut rec) = load_choice(&dir) else {
                    return (false, false);
                };
                if rec.choice == ChoiceState::Off || opt_out_blocked {
                    return (false, false);
                }
                let reporter = match &rec.reporter {
                    Some(r) => r.clone(),
                    None => {
                        let Ok(fresh) = generate_hex_id() else {
                            return (false, false);
                        };
                        rec.reporter = Some(fresh.clone());
                        if !save_choice(&dir, &rec) {
                            return (false, false);
                        }
                        fresh
                    }
                };

                let body = build_report_body(&snap, &sys, &reporter, end);
                let Ok(val) = serde_json::to_value(&body) else {
                    tracing::warn!("stream_report: failed to encode built report");
                    return (false, false);
                };
                let stored = StoredReport { id: snap.report_id, ended_day: today_day, body: val };
                persist_completed_report(&dir, &stored, today_day, rec.choice == ChoiceState::On);

                let ask_due = rec.choice == ChoiceState::Unset && !rec.asked && !streaming;
                let should_upload = rec.choice == ChoiceState::On;
                (ask_due, should_upload)
            })
            .await
            .unwrap_or((false, false))
        };

        if ask_due {
            self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": true })));
        }
        if should_upload && !self.inner.stream_report.is_sending_blocked() {
            let engine = self.clone();
            tokio::spawn(async move { engine.stream_report_sync().await });
        }
    }

    /// The last platform went offline. Platforms keep saying "live" for a while after Ferrocast
    /// stops sending, so a report closed before that could neither ask nor upload yet.
    pub(crate) async fn stream_report_platforms_offline(&self) {
        self.stream_report_close(CloseKind::ObsOffline).await;
        if self.stream_report_is_streaming() {
            return;
        }
        let state = self.stream_reports_state().await;
        if state.ask {
            self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": true })));
        }
        if state.choice == ChoiceState::On {
            let engine = self.clone();
            tokio::spawn(async move { engine.stream_report_sync().await });
        }
    }

    // ── Local API Routes (PC's own window only) ───────────────────────────────────────────

    /// `GET /api/v1/stream-reports`
    pub async fn stream_reports_state(&self) -> StreamReportsState {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let today_day = day_from_ms(now().0);
        let streaming = self.stream_report_is_streaming();
        let opt_out_blocked = self.inner.stream_report.is_opt_out_blocked();
        let _io = self.inner.stream_report.io_lock.lock().await;
        tokio::task::spawn_blocking(move || build_state_view(&dir, today_day, streaming, opt_out_blocked))
            .await
            .unwrap_or(StreamReportsState { choice: ChoiceState::Off, ask: false, report: None, forgetting: false })
    }

    /// `POST /api/v1/stream-reports/asked`
    pub async fn stream_reports_asked(&self) -> Result<(), EngineError> {
        let dir = stream_reports_dir(&self.inner.data_dir);
        let updated = {
            let _io = self.inner.stream_report.io_lock.lock().await;
            tokio::task::spawn_blocking(move || {
                let ChoiceLoad::Loaded(mut rec) = load_choice(&dir) else {
                    return Ok(false);
                };
                if rec.asked {
                    return Ok(false);
                }
                rec.asked = true;
                if save_choice(&dir, &rec) { Ok(true) } else { Err(()) }
            })
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?
            .map_err(|()| EngineError::Internal("couldn't save that the question was asked".into()))?
        };
        if updated {
            self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": false })));
        }
        Ok(())
    }

    /// `PUT /api/v1/stream-reports/choice`
    pub async fn stream_reports_set_choice(
        &self,
        raw_choice: &str,
        report_id: Option<&str>,
    ) -> Result<StreamReportsState, EngineError> {
        let target_choice = match raw_choice {
            "on" => ChoiceState::On,
            "off" => ChoiceState::Off,
            _ => return Err(EngineError::Invalid("choice must be \"on\" or \"off\".".into())),
        };
        if let Some(id) = report_id
            && !body::is_hex_32(id)
        {
            return Err(EngineError::Invalid("report_id must be 32 lowercase hex characters.".into()));
        }

        let dir = stream_reports_dir(&self.inner.data_dir);
        let today_day = day_from_ms(now().0);
        let streaming = self.stream_report_is_streaming();

        if target_choice == ChoiceState::On {
            let requested_id = report_id.map(str::to_string);
            let saved_on = {
                let _io = self.inner.stream_report.io_lock.lock().await;
                let saved = tokio::task::spawn_blocking(move || {
                    let prev = match load_choice(&dir) {
                        ChoiceLoad::Loaded(r) => r,
                        ChoiceLoad::Corrupt => ChoiceRecord::default(),
                    };
                    let rec = ChoiceRecord {
                        choice: ChoiceState::On,
                        asked: true,
                        reporter: prev.reporter,
                        to_forget: prev.to_forget,
                        to_forget_list: prev.to_forget_list,
                    };
                    if !save_choice(&dir, &rec) {
                        return Err(());
                    }

                    let mut q = load_queue(&dir, today_day);
                    q.retain(|r| is_current_reporter(r, &rec));
                    if let Some(id) = requested_id
                        && let Some(preview) = load_preview(&dir, today_day)
                        && preview.id == id
                        && is_current_reporter(&preview, &rec)
                    {
                        q.push(preview);
                    }
                    let _ = save_queue(&dir, &prune_queue(q, today_day));
                    Ok(build_state_view(&dir, today_day, streaming, false))
                })
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))?;
                // Under the same lock as the file: an older "on" never clears a newer "off".
                if saved.is_ok() {
                    self.inner.stream_report.opt_out_blocked.store(false, Ordering::SeqCst);
                }
                saved
            };
            let state =
                saved_on.map_err(|()| EngineError::Internal("couldn't persist stream reports preference".into()))?;

            self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": false })));
            if !self.stream_report_is_streaming() {
                let engine = self.clone();
                tokio::spawn(async move { engine.stream_report_sync().await });
            }
            return Ok(state);
        }

        // Choosing `off` sets `off_pending` immediately so no queued second upload can start behind
        // any in-flight HTTP POST while waiting for `upload_op`, then clears & forgets safely.
        struct OffGuard<'a>(&'a AtomicUsize);
        impl Drop for OffGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.inner.stream_report.off_pending.fetch_add(1, Ordering::SeqCst);
        let _off_guard = OffGuard(&self.inner.stream_report.off_pending);
        let _upload = self.inner.stream_report.upload_op.lock().await;

        let persist_result = {
            let dir_c = dir.clone();
            let _io = self.inner.stream_report.io_lock.lock().await;
            self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).leftover = None;
            let done = tokio::task::spawn_blocking(move || {
                let prev = match load_choice(&dir_c) {
                    ChoiceLoad::Loaded(r) => r,
                    ChoiceLoad::Corrupt => ChoiceRecord::default(),
                };
                let mut all_forgets = prev.pending_forgets();
                if let Some(cur) = prev.reporter
                    && !all_forgets.iter().any(|existing| existing == &cur)
                {
                    all_forgets.push(cur);
                }
                let mut rec = ChoiceRecord {
                    choice: ChoiceState::Off,
                    asked: true,
                    reporter: None,
                    to_forget: None,
                    to_forget_list: Vec::new(),
                };
                rec.set_pending_forgets(all_forgets.clone());
                let saved = save_choice(&dir_c, &rec);
                let _ = remove_checkpoint(&dir_c);
                let _ = clear_queue(&dir_c);
                let _ = remove_preview(&dir_c);
                (saved, all_forgets)
            })
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?;
            self.inner.stream_report.opt_out_blocked.store(!done.0, Ordering::SeqCst);
            done
        };

        let (saved, to_forget) = persist_result;
        if !saved {
            return Err(EngineError::Internal("couldn't persist stream reports opt-out".into()));
        }
        if !to_forget.is_empty() {
            self.try_forget_reporters_locked(&to_forget).await;
        }

        let opt_out_blocked = self.inner.stream_report.is_opt_out_blocked();
        let state = {
            let dir_c = dir;
            let _io = self.inner.stream_report.io_lock.lock().await;
            tokio::task::spawn_blocking(move || build_state_view(&dir_c, today_day, streaming, opt_out_blocked))
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))?
        };
        self.send_live(LiveFrame::new("stream_reports", &json!({ "ask": false })));
        Ok(state)
    }
}

fn infer_golive_end_reason(destinations: &[ReportDestination]) -> EndReason {
    let any_reached = destinations.iter().any(|d| d.reached == Some(true));
    let any_failed = destinations
        .iter()
        .any(|d| !d.errors.is_empty() || matches!(d.result, Some(DestResult::GaveUp | DestResult::Refused)));
    if !any_reached && any_failed { EndReason::FailedStart } else { EndReason::Normal }
}

fn build_state_view(
    dir: &std::path::Path,
    today_day: i64,
    streaming: bool,
    opt_out_blocked: bool,
) -> StreamReportsState {
    if opt_out_blocked {
        return StreamReportsState { choice: ChoiceState::Off, ask: false, report: None, forgetting: false };
    }
    let ChoiceLoad::Loaded(rec) = load_choice(dir) else {
        // Damaged or unreadable choice file: fail closed ("send nothing").
        return StreamReportsState { choice: ChoiceState::Off, ask: false, report: None, forgetting: false };
    };
    let rep = if rec.choice == ChoiceState::Off {
        None
    } else {
        load_preview(dir, today_day).filter(|r| is_current_reporter(r, &rec))
    };
    let preview = rep.and_then(|r| format_preview_text(&r.body).map(|text| StreamReportPreview { id: r.id, text }));
    let ask = rec.choice == ChoiceState::Unset && !rec.asked && preview.is_some() && !streaming;
    StreamReportsState { choice: rec.choice, ask, report: preview, forgetting: rec.has_pending_forgets() }
}

#[cfg(test)]
impl Engine {
    pub(crate) fn stream_report_has_active_session_for_test(&self) -> bool {
        self.inner.stream_report.is_session_open()
    }

    pub(crate) fn set_stream_report_dev_send_for_test(&self, val: Option<Option<&'static str>>) {
        self.inner.stream_report.set_test_dev_env(val);
    }

    pub(crate) fn set_stream_report_system_for_test(&self, sys: SystemProfile) {
        self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).cached_system = Some(sys);
    }

    pub(crate) fn add_stream_report_duration_for_test(&self, extra: Duration) {
        if let Some(active) = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).active.as_mut() {
            active.extra_duration = active.extra_duration.saturating_add(extra);
        }
    }

    /// Only the sampler: what a crash leaves behind stays (a clean quit is `shutdown`).
    pub(crate) async fn stop_stream_report_sampler_for_test(&self) {
        if let Some(active) = self.inner.stream_report.inner.lock().unwrap_or_else(|p| p.into_inner()).active.as_ref() {
            let _ = active.sampler_cancel.send(true);
        }
        loop {
            let notified = self.inner.stream_report.sampler_done.notified();
            if self.inner.stream_report.sampler_tasks.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    }

    pub(crate) async fn write_stream_report_checkpoint_for_test(&self) {
        let sys = self.stream_report_system_profile().await;
        self.write_session_checkpoint(&sys).await;
    }

    pub(crate) async fn flush_stream_reports_for_test(&self) {
        self.flush_stream_reports().await;
    }

    pub(crate) async fn sample_stream_report_for_test(&self, sample_kbps: bool) {
        self.sample_session_once(sample_kbps, false).await;
    }
}
