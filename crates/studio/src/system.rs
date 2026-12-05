//! What the Studio's stats show about this computer, with no libobs: free disk space where
//! recordings go, and Ferrocast's own CPU and memory use.

use std::path::Path;
use std::sync::Mutex;

/// Free space on the disk holding `dir`, in megabytes (0 if it can't be told).
pub fn free_disk_mb(dir: &Path) -> u64 {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    // Windows's full form (\\?\C:\…) doesn't match how disks are listed (C:\): plain it.
    #[cfg(windows)]
    let dir = std::path::PathBuf::from(dir.display().to_string().trim_start_matches(r"\\?\"));
    // The disk mounted deepest above the folder.
    disks
        .list()
        .iter()
        .filter(|d| dir.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map_or(0, |d| d.available_space() / (1024 * 1024))
}

const USAGE_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(500);

fn usage_cache_interval() -> std::time::Duration {
    sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(USAGE_CACHE_TTL)
}

/// Refreshes of a process whose CPU figure is not real yet: sysinfo works a CPU share out from the
/// time between two refreshes, and on Windows the first one after the baseline compares with nothing
/// (it divides the process's whole life by the computer's uptime). None is better than that, so the
/// CPU reads 0 until a refresh with a real earlier one to compare with.
const WARMUP_REFRESHES: u32 = if cfg!(windows) { 2 } else { 1 };

struct UsageCache {
    sys: sysinfo::System,
    pid: sysinfo::Pid,
    updated_at: std::time::Instant,
    cached: (f64, u64),
    cores: f64,
    /// Refreshes made after the baseline one.
    refreshed: u32,
    #[cfg(test)]
    refreshes: u64,
}

impl UsageCache {
    fn refresh_kind() -> sysinfo::ProcessRefreshKind {
        // Only what is read: not the disk, tasks or environment of every refresh.
        sysinfo::ProcessRefreshKind::nothing().with_cpu().with_memory()
    }

    fn new(pid: sysinfo::Pid) -> Self {
        let mut sys = sysinfo::System::new();
        sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::Some(&[pid]), true, Self::refresh_kind());
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get) as f64;
        let mb = sys.process(pid).map_or(0, |p| p.memory() / (1024 * 1024));
        Self {
            sys,
            pid,
            // After the refresh: sysinfo's own clock starts there too.
            updated_at: std::time::Instant::now(),
            cached: (0.0, mb),
            cores,
            refreshed: 0,
            #[cfg(test)]
            refreshes: 1,
        }
    }

    /// What `usage()` says: the CPU only once it is a real figure.
    fn reported(cpu: f64, refreshed: u32) -> f64 {
        if refreshed >= WARMUP_REFRESHES { cpu } else { 0.0 }
    }

    fn sample_at(&mut self, now: std::time::Instant) -> (f64, u64) {
        if now.saturating_duration_since(self.updated_at) >= usage_cache_interval() {
            self.sys.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(&[self.pid]),
                true,
                Self::refresh_kind(),
            );
            // After the refresh, as sysinfo's clock is (a `now` taken before a wait for the lock
            // or a slow refresh would make the next one come early).
            self.updated_at = std::time::Instant::now().max(now);
            self.refreshed = self.refreshed.saturating_add(1);
            let refreshed = self.refreshed;
            self.cached = self.sys.process(self.pid).map_or((0.0, 0), |p| {
                (Self::reported(f64::from(p.cpu_usage()) / self.cores, refreshed), p.memory() / (1024 * 1024))
            });
            #[cfg(test)]
            {
                self.refreshes += 1;
            }
        }
        self.cached
    }
}

/// Ferrocast's CPU use (since the last ask) as a share of the whole computer, as libobs's meter
/// (and OBS's status bar) gives it: one core busy on a 10-core Mac is 10%. Measured per core it
/// read ten times OBS's figure for the same work, and the 85%/90% warnings meant the machine.
/// And its memory (MB). The CPU is 0 until it is a real figure (the first half second, a second
/// on Windows).
///
/// Cached for at least 500 ms so multiple callers (`Stage::stats`, `health_tick`, WS pollers)
/// do not call `sysinfo::refresh_processes` faster than `MINIMUM_CPU_UPDATE_INTERVAL` and
/// skew the CPU delta denominator.
pub fn usage() -> (f64, u64) {
    static SYS: Mutex<Option<UsageCache>> = Mutex::new(None);
    let Ok(pid) = sysinfo::get_current_pid() else { return (0.0, 0) };
    let mut guard = SYS.lock().unwrap_or_else(|e| e.into_inner());
    // The time is taken inside the lock: a caller that waited for it must not use an older one.
    let cache = guard.get_or_insert_with(|| UsageCache::new(pid));
    cache.sample_at(std::time::Instant::now())
}

// ----- GPU use -----
//
// How busy the graphics card is is not something the process can ask for in a moment: a Mac
// answers through the registry (a tool run for the purpose), Windows through performance
// counters, an NVIDIA card through its own tool. So a thread of its own looks every couple of
// seconds, and only while someone has asked in the last little while; `gpu_percent` reads what it
// found and never waits for it. A computer that can't say (no tool, another make of card, a
// refusal) gives None, always.

/// How long between two looks, how long to wait after repeated misses, and how long after the last
/// ask they go on.
const GPU_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
const GPU_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const GPU_WHILE_ASKED: std::time::Duration = std::time::Duration::from_secs(20);
/// Looks that find nothing before switching to [`GPU_RETRY_AFTER`].
const GPU_GIVE_UP_AFTER: u32 = 3;
/// What the cell holds before the first look, and when it can't say.
const GPU_UNKNOWN: u64 = u64::MAX;

struct AskState {
    /// When it was last asked for (ms since the sampler started; 0 means never asked).
    asked_ms: u64,
    /// True while the background thread is parked waiting to be asked again.
    parked: bool,
    #[cfg(test)]
    stop: bool,
}

struct GpuSampler {
    /// The last look, as `f64` bits (`GPU_UNKNOWN` when there was none).
    value: std::sync::atomic::AtomicU64,
    started: std::time::Instant,
    /// Set when the sampler thread failed to spawn.
    gave_up: std::sync::atomic::AtomicBool,
    ask: (Mutex<AskState>, std::sync::Condvar),
}

impl GpuSampler {
    fn new(asked_ms: u64) -> Self {
        Self {
            value: std::sync::atomic::AtomicU64::new(GPU_UNKNOWN),
            started: std::time::Instant::now(),
            gave_up: std::sync::atomic::AtomicBool::new(false),
            ask: (
                Mutex::new(AskState {
                    asked_ms,
                    parked: false,
                    #[cfg(test)]
                    stop: false,
                }),
                std::sync::Condvar::new(),
            ),
        }
    }

    fn start(read: fn() -> Option<f64>) -> std::sync::Arc<Self> {
        use std::sync::atomic::Ordering;
        // Initialize `asked_ms` before spawning so the sampler reads at once instead of parking.
        let s = std::sync::Arc::new(Self::new(1));
        let t = s.clone();
        // No thread (a refusal): the sampler stays with no look, so None.
        if std::thread::Builder::new().name("ferrocast-gpu-use".into()).spawn(move || gpu_loop(&t, read)).is_err() {
            s.gave_up.store(true, Ordering::Relaxed);
        }
        s
    }

    fn record_ask(&self, now_ms: u64) {
        let mut guard = self.ask.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.asked_ms = now_ms;
        if guard.parked {
            guard.parked = false;
            self.ask.1.notify_one();
        }
    }

    fn current(&self) -> Option<f64> {
        let bits = self.value.load(std::sync::atomic::Ordering::Acquire);
        (bits != GPU_UNKNOWN).then(|| f64::from_bits(bits))
    }

    fn percent(&self) -> Option<f64> {
        if self.gave_up.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        self.record_ask(self.started.elapsed().as_millis() as u64 + 1);
        self.current()
    }
}

/// The graphics card's use now, in % (0 to 100), as last looked at: None while there is no look
/// yet (the first ask starts the thread) or when this computer can't say. Never blocks.
pub fn gpu_percent() -> Option<f64> {
    static SAMPLER: std::sync::OnceLock<std::sync::Arc<GpuSampler>> = std::sync::OnceLock::new();
    SAMPLER.get_or_init(|| GpuSampler::start(read_gpu_percent)).percent()
}

fn wait_step(s: &GpuSampler, delay: std::time::Duration) -> bool {
    if delay.is_zero() {
        #[cfg(test)]
        return !s.ask.0.lock().unwrap_or_else(|e| e.into_inner()).stop;
        #[cfg(not(test))]
        return true;
    }
    let deadline = std::time::Instant::now() + delay;
    let mut guard = s.ask.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        #[cfg(test)]
        if guard.stop {
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        let (g, res) = s.ask.1.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner());
        guard = g;
        if res.timed_out() {
            return true;
        }
    }
}

fn gpu_loop(s: &GpuSampler, read: fn() -> Option<f64>) {
    gpu_loop_with(
        s,
        (GPU_EVERY, GPU_RETRY_AFTER),
        GPU_WHILE_ASKED,
        || s.started.elapsed().as_millis() as u64,
        || {},
        |d| wait_step(s, d),
        read,
    );
}

fn gpu_loop_with(
    s: &GpuSampler,
    (every, retry_after): (std::time::Duration, std::time::Duration),
    while_asked: std::time::Duration,
    now_ms: impl Fn() -> u64,
    on_park: impl Fn(),
    mut wait: impl FnMut(std::time::Duration) -> bool,
    mut read: impl FnMut() -> Option<f64>,
) {
    use std::sync::atomic::Ordering;
    let mut misses = 0u32;
    let while_ms = while_asked.as_millis() as u64;
    loop {
        {
            let mut guard = s.ask.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                #[cfg(test)]
                if guard.stop {
                    return;
                }
                let recent = guard.asked_ms > 0 && now_ms() <= guard.asked_ms.saturating_add(while_ms);
                if recent {
                    break;
                }
                // Clear any stale percentage before parking so a later session waits for a fresh read.
                s.value.store(GPU_UNKNOWN, Ordering::Release);
                guard.parked = true;
                on_park();
                guard = s.ask.1.wait(guard).unwrap_or_else(|e| e.into_inner());
                guard.parked = false;
                misses = 0;
            }
        }
        match read() {
            Some(v) if v.is_finite() => {
                misses = 0;
                s.value.store(v.clamp(0.0, 100.0).to_bits(), Ordering::Release);
            }
            _ => {
                misses = misses.saturating_add(1);
                s.value.store(GPU_UNKNOWN, Ordering::Release);
            }
        }
        let delay = if misses >= GPU_GIVE_UP_AFTER { retry_after } else { every };
        if !wait(delay) {
            return;
        }
    }
}

/// One look at the card, on this computer's own way; None when it can't be told.
#[allow(clippy::needless_return)] // each system's block ends in its own `return`
fn read_gpu_percent() -> Option<f64> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/ioreg")
            .args(["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"])
            .output()
            .ok()?;
        return out.status.success().then(|| parse_macos_gpu(&String::from_utf8_lossy(&out.stdout))).flatten();
    }
    #[cfg(target_os = "windows")]
    {
        // The counters Task Manager reads: every 3D engine, summed per card, the busiest card.
        // `typeperf` uses English counter names, so non-English Windows without `nvidia-smi` shows
        // no GPU percentage (we leave that out rather than adding PDH bindings).
        let ours = hidden(std::process::Command::new("typeperf").args([
            "\\GPU Engine(*engtype_3D)\\Utilization Percentage",
            "-sc",
            "1",
        ]))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_typeperf_gpu(&String::from_utf8_lossy(&o.stdout)));
        return ours.or_else(read_nvidia_smi);
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        read_nvidia_smi().or_else(read_amd_sysfs)
    }
}

#[cfg(not(target_os = "macos"))]
fn read_nvidia_smi() -> Option<f64> {
    let out = hidden(
        std::process::Command::new("nvidia-smi").args(["--query-gpu=utilization.gpu", "--format=csv,noheader,nounits"]),
    )
    .output()
    .ok()?;
    out.status.success().then(|| parse_nvidia_smi(&String::from_utf8_lossy(&out.stdout))).flatten()
}

#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
fn read_amd_sysfs() -> Option<f64> {
    read_amd_sysfs_in(Path::new("/sys/class/drm"))
}

#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
fn read_amd_sysfs_in(drm: &Path) -> Option<f64> {
    // `gpu_busy_percent` of the busiest card that has one (AMD's driver).
    std::fs::read_dir(drm)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.starts_with("card") && !n.contains('-'))
                .then(|| std::fs::read_to_string(e.path().join("device/gpu_busy_percent")).ok())
                .flatten()
                .and_then(|t| t.trim().parse::<f64>().ok())
                .filter(|v| (0.0..=100.0).contains(v))
        })
        .max_by(f64::total_cmp)
}

/// A tool run for a look at the card must not flash a console window on Windows (the stream
/// would show it).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn hidden(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// `ioreg -r -d 1 -w 0 -c IOAccelerator`: the busiest card's "Device Utilization %" (an Apple
/// GPU's), else the busiest renderer's.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn parse_macos_gpu(out: &str) -> Option<f64> {
    for key in ["\"Device Utilization %\"=", "\"Renderer Utilization %\"="] {
        if let Some(v) = out
            .split(key)
            .skip(1)
            .filter_map(|part| {
                let digits: String = part.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
                digits.parse::<f64>().ok()
            })
            .filter(|v| (0.0..=100.0).contains(v))
            .max_by(f64::total_cmp)
        {
            return Some(v);
        }
    }
    None
}

/// `nvidia-smi --query-gpu=utilization.gpu --format=csv,noheader,nounits`: one number a line (a
/// card each); the busiest.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn parse_nvidia_smi(out: &str) -> Option<f64> {
    out.lines()
        .filter_map(|l| l.trim().parse::<f64>().ok())
        .filter(|v| (0.0..=100.0).contains(v))
        .max_by(f64::total_cmp)
}

/// `typeperf "\GPU Engine(*engtype_3D)\Utilization Percentage" -sc 1`: a CSV with the counters'
/// names (each has its card, `luid_0x…_0x…`) and a line of values. Summed per card (each process
/// has an engine of its own), the busiest card, at most 100.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn parse_typeperf_gpu(out: &str) -> Option<f64> {
    let mut lines = out.lines().map(str::trim).filter(|l| l.starts_with('"'));
    let names = lines.next()?;
    let values = lines.next()?;
    let cells = |l: &str| -> Vec<String> { l.trim_matches('"').split("\",\"").map(str::to_string).collect() };
    let (names, values) = (cells(names), cells(values));
    let mut per_card: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    for (name, v) in names.iter().zip(&values).skip(1) {
        let Ok(v) = v.trim().parse::<f64>() else { continue };
        if !v.is_finite() || v < 0.0 {
            continue;
        }
        let Some(i) = name.find("luid_") else { continue };
        let rest = &name[i..];
        let card = rest.split("_phys").next().unwrap_or(rest).to_string();
        *per_card.entry(card).or_insert(0.0) += v;
    }
    per_card.into_values().max_by(f64::total_cmp).map(|v| v.clamp(0.0, 100.0))
}

/// Overall CPU usage across the entire machine (`0..=100` %), for auto-config benchmarking.
pub fn machine_cpu_pct() -> f64 {
    static SYS: Mutex<Option<(sysinfo::System, std::time::Instant, f64)>> = Mutex::new(None);
    let mut guard = SYS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard.get_or_insert_with(|| {
        let mut s = sysinfo::System::new();
        s.refresh_cpu_usage();
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        s.refresh_cpu_usage();
        let pct = f64::from(s.global_cpu_usage()).clamp(0.0, 100.0);
        (s, std::time::Instant::now(), pct)
    });
    if entry.1.elapsed() >= sysinfo::MINIMUM_CPU_UPDATE_INTERVAL {
        entry.0.refresh_cpu_usage();
        entry.1 = std::time::Instant::now();
        entry.2 = f64::from(entry.0.global_cpu_usage()).clamp(0.0, 100.0);
    }
    entry.2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disk_and_this_process_are_measured() {
        assert!(free_disk_mb(&std::env::temp_dir()) > 0, "the temp folder's disk has room");
        let (_, mb) = usage();
        assert!(mb > 0, "this process uses some memory");
    }

    #[test]
    fn the_cards_use_is_read_from_each_ones_own_words() {
        let mac = "+-o AGXAcceleratorG14X  <class AGXAcceleratorG14X>\n    {\n      \"PerformanceStatistics\" = {\"Renderer Utilization %\"=12,\"Device Utilization %\"=37,\"Tiler Utilization %\"=9}\n    }\n";
        assert_eq!(parse_macos_gpu(mac), Some(37.0));
        assert_eq!(parse_macos_gpu("{\"Renderer Utilization %\"=12}"), Some(12.0), "the renderer's when no device's");
        assert_eq!(
            parse_macos_gpu("{\"Device Utilization %\"=3}\n{\"Device Utilization %\"=94}"),
            Some(94.0),
            "the busiest Mac GPU wins"
        );
        assert_eq!(
            parse_macos_gpu("{\"Renderer Utilization %\"=5}\n{\"Renderer Utilization %\"=82}"),
            Some(82.0),
            "the busiest renderer wins when no device utilization is reported"
        );
        assert_eq!(parse_macos_gpu("nothing here"), None);
        assert_eq!(parse_macos_gpu("{\"Device Utilization %\"=250}"), None, "not a percentage");

        assert_eq!(parse_nvidia_smi("41\n"), Some(41.0));
        assert_eq!(parse_nvidia_smi("12\n88\n"), Some(88.0), "the busiest card");
        assert_eq!(parse_nvidia_smi("[N/A]\n"), None);
        assert_eq!(parse_nvidia_smi(""), None);

        let typeperf = "\"(PDH-CSV 4.0)\",\"\\\\PC\\GPU Engine(pid_10_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_20_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_30_luid_0x00000000_0x0000BBBB_phys_0_eng_0_engtype_3D)\\Utilization Percentage\"\n\"12/01/2026 10:00:00.000\",\"30.5\",\"20.5\",\"9.0\"\n\nThe command completed successfully.\n";
        assert_eq!(parse_typeperf_gpu(typeperf), Some(51.0), "per card summed, the busiest");
        let typeperf_bad = "\"(PDH-CSV 4.0)\",\"\\\\PC\\GPU Engine(pid_10_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_20_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_30_luid_0x00000000_0x0000BBBB_phys_0_eng_0_engtype_3D)\\Utilization Percentage\"\n\"12/01/2026 10:00:00.000\",\"40.0\",\"-1.0\",\"NaN\"\n";
        assert_eq!(parse_typeperf_gpu(typeperf_bad), Some(40.0), "non-finite and negative PDH sentinels are ignored");
        let typeperf_only_bad = "\"(PDH-CSV 4.0)\",\"\\\\PC\\GPU Engine(pid_10_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_20_luid_0x00000000_0x0000BBBB_phys_0_eng_0_engtype_3D)\\Utilization Percentage\"\n\"12/01/2026 10:00:00.000\",\"-1.0\",\"NaN\"\n";
        assert_eq!(parse_typeperf_gpu(typeperf_only_bad), None);
        let typeperf_zero = "\"(PDH-CSV 4.0)\",\"\\\\PC\\GPU Engine(pid_10_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D)\\Utilization Percentage\"\n\"12/01/2026 10:00:00.000\",\"0.0\"\n";
        assert_eq!(parse_typeperf_gpu(typeperf_zero), Some(0.0));
        assert_eq!(parse_typeperf_gpu("Error: no counters"), None);

        let drm = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(drm.path().join("card0/device")).unwrap();
        std::fs::create_dir_all(drm.path().join("card1/device")).unwrap();
        std::fs::create_dir_all(drm.path().join("card0-DP-1/device")).unwrap();
        std::fs::write(drm.path().join("card0/device/gpu_busy_percent"), "4\n").unwrap();
        std::fs::write(drm.path().join("card1/device/gpu_busy_percent"), "91\n").unwrap();
        std::fs::write(drm.path().join("card0-DP-1/device/gpu_busy_percent"), "99\n").unwrap();
        assert_eq!(read_amd_sysfs_in(drm.path()), Some(91.0), "the busiest AMD sysfs card wins");
    }

    /// The sampler's thread reads what it is given, only while asked, clears stale figures on
    /// pause and parks without waking, and backs off to a 5-minute retry after repeated misses
    /// instead of stopping for good; the reader never waits for it.
    #[test]
    fn the_sampler_loop_keeps_the_last_look_and_backs_off_on_misses() {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::time::Duration;

        // `asked_ms` is set to 1 before the loop starts so the first read happens immediately.
        let s = Arc::new(GpuSampler::new(1));
        assert_eq!(s.ask.0.lock().unwrap().asked_ms, 1);

        let clock = Arc::new(AtomicU64::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (step_tx, step_rx) = std::sync::mpsc::channel();
        let (park_tx, park_rx) = std::sync::mpsc::channel();

        let t = s.clone();
        let c = clock.clone();
        let r = reads.clone();
        let h = std::thread::spawn(move || {
            gpu_loop_with(
                &t,
                (Duration::ZERO, GPU_RETRY_AFTER),
                GPU_WHILE_ASKED,
                || c.load(Ordering::Acquire),
                || {
                    let _ = park_tx.send(());
                },
                |d| wait_step(&t, d),
                || {
                    let n = r.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = done_tx.send(n);
                    step_rx.recv().unwrap_or(None)
                },
            );
        });

        let wait = Duration::from_secs(5);
        assert_eq!(done_rx.recv_timeout(wait).unwrap(), 1);
        step_tx.send(Some(95.0)).unwrap();
        // Wait for read #2 to begin so read #1's store has definitely completed.
        assert_eq!(done_rx.recv_timeout(wait).unwrap(), 2);
        assert_eq!(s.current(), Some(95.0), "keeps the last look while asked");

        // Advance past GPU_WHILE_ASKED: after read #2 finishes, the sampler clears stale value and parks.
        clock.store(GPU_WHILE_ASKED.as_millis() as u64 + 100, Ordering::Release);
        step_tx.send(Some(95.0)).unwrap();
        park_rx.recv_timeout(wait).unwrap();
        assert_eq!(s.current(), None, "stale reading must clear after an idle pause");
        assert!(done_rx.try_recv().is_err(), "parked sampler must not wake while nobody asks");
        assert_eq!(reads.load(Ordering::Acquire), 2);

        // Asking again wakes the parked thread and reads a fresh percentage.
        s.record_ask(clock.load(Ordering::Acquire));
        assert_eq!(done_rx.recv_timeout(wait).unwrap(), 3);
        step_tx.send(Some(42.0)).unwrap();
        assert_eq!(done_rx.recv_timeout(wait).unwrap(), 4);
        assert_eq!(s.current(), Some(42.0));

        {
            let mut g = s.ask.0.lock().unwrap();
            g.stop = true;
            s.ask.1.notify_one();
        }
        step_tx.send(Some(42.0)).unwrap();
        h.join().unwrap();

        // Repeated misses switch to a 5-minute retry interval without giving up, and recover on a good read.
        let s2 = GpuSampler::new(1);
        let mut sequence = VecDeque::from([None, Some(f64::NAN), None, None, Some(64.0)]);
        let mut waits = Vec::new();
        gpu_loop_with(
            &s2,
            (GPU_EVERY, GPU_RETRY_AFTER),
            GPU_WHILE_ASKED,
            || 0,
            || {},
            |d| {
                waits.push(d);
                waits.len() < 5
            },
            || sequence.pop_front().flatten(),
        );
        assert!(!s2.gave_up.load(Ordering::Relaxed), "misses must not permanently stop sampling");
        assert_eq!(s2.current(), Some(64.0));
        assert_eq!(GPU_RETRY_AFTER, Duration::from_secs(5 * 60));
        assert_eq!(waits, vec![GPU_EVERY, GPU_EVERY, GPU_RETRY_AFTER, GPU_RETRY_AFTER, GPU_EVERY]);
    }

    #[test]
    fn gpu_sampler_resets_misses_when_waking_from_park() {
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Duration;

        let s = Arc::new(GpuSampler::new(1));
        let clock = Arc::new(AtomicU64::new(0));
        let (park_tx, park_rx) = std::sync::mpsc::channel();
        let (wait_tx, wait_rx) = std::sync::mpsc::channel();

        let t = s.clone();
        let c = clock.clone();
        let h = std::thread::spawn(move || {
            let mut reads = VecDeque::from([None, None, None, None, None]);
            let mut seen_waits = 0usize;
            gpu_loop_with(
                &t,
                (GPU_EVERY, GPU_RETRY_AFTER),
                GPU_WHILE_ASKED,
                || c.load(Ordering::Acquire),
                || {
                    let _ = park_tx.send(());
                },
                |d| {
                    seen_waits += 1;
                    let _ = wait_tx.send(d);
                    if seen_waits == 2 {
                        c.store(GPU_WHILE_ASKED.as_millis() as u64 + 100, Ordering::Release);
                    }
                    seen_waits < 5
                },
                || reads.pop_front().flatten(),
            );
        });

        let timeout = Duration::from_secs(5);
        assert_eq!(wait_rx.recv_timeout(timeout).unwrap(), GPU_EVERY);
        assert_eq!(wait_rx.recv_timeout(timeout).unwrap(), GPU_EVERY);
        park_rx.recv_timeout(timeout).unwrap();

        s.record_ask(clock.load(Ordering::Acquire));
        assert_eq!(wait_rx.recv_timeout(timeout).unwrap(), GPU_EVERY);
        assert_eq!(wait_rx.recv_timeout(timeout).unwrap(), GPU_EVERY);
        assert_eq!(wait_rx.recv_timeout(timeout).unwrap(), GPU_RETRY_AFTER);
        h.join().unwrap();
    }

    #[test]
    fn h3_machine_cpu_pct_first_call_samples_real_delta() {
        let cpu = machine_cpu_pct();
        assert!(cpu > 0.0 && cpu <= 100.0, "cold first call to machine_cpu_pct() returned {cpu} (0 ms refresh bug)");
    }

    /// The cache is asked on synthetic times (no sleeping): polls inside 500 ms use the cached
    /// value, one after refreshes once, and the CPU reads 0 until it is a real figure.
    #[test]
    fn usage_caches_for_at_least_500ms_and_reports_cpu_only_when_it_is_real() {
        use std::time::Duration;

        let Ok(pid) = sysinfo::get_current_pid() else {
            panic!("current pid unavailable");
        };
        let mut cache = UsageCache::new(pid);
        let t0 = cache.updated_at;
        assert_eq!(cache.refreshes, 1);
        let (cpu, mem) = cache.sample_at(t0 + Duration::from_millis(300));
        assert_eq!((cpu, cache.refreshes), (0.0, 1), "inside 500 ms: the cache");
        assert!(mem > 0);
        cache.sample_at(t0 + Duration::from_millis(520));
        assert_eq!(cache.refreshes, 2);
        // The next poll is counted from the refresh, not from before it: 100 ms later is still cached.
        let after = cache.updated_at;
        cache.sample_at(after + Duration::from_millis(100));
        assert_eq!(cache.refreshes, 2, "a poll soon after a refresh uses it");
        cache.sample_at(after + Duration::from_millis(520));
        assert_eq!(cache.refreshes, 3);
        // The public call works, and says no CPU outside 0..=100.
        let (cpu, mem) = usage();
        assert!((0.0..=100.0).contains(&cpu) && mem > 0, "{cpu} {mem}");
    }

    /// The first refreshes' CPU is not a figure (on Windows the first compares with nothing):
    /// reported as 0 until `WARMUP_REFRESHES` have been made.
    #[test]
    fn the_cpu_reads_zero_until_a_real_figure() {
        assert_eq!(UsageCache::reported(37.5, 0), 0.0);
        assert_eq!(UsageCache::reported(37.5, WARMUP_REFRESHES), 37.5);
        if cfg!(windows) {
            assert_eq!(UsageCache::reported(37.5, 1), 0.0, "Windows needs a second refresh");
        }
    }
}

/// About how many pixels a second one of the Mac's video encode engines does in H.264 or HEVC:
/// one 3840×2160 picture at 60 fps (measured on an M4, 19 Nov: one 4K60 at 1.0x, two at 0.5x
/// each, H.264 and HEVC alike).
pub const MPX_PER_ENGINE: f64 = 3840.0 * 2160.0 * 60.0 / 1e6;

/// The Mac's video encode engines (Apple's specs: one on M1-M4 and their Pro, two on Max, four
/// on Ultra); None off Apple silicon, where it isn't known.
pub fn video_engines() -> Option<u32> {
    static N: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let out = std::process::Command::new("sysctl").args(["-n", "machdep.cpu.brand_string"]).output().ok()?;
        engines_of(&String::from_utf8_lossy(&out.stdout))
    })
}

/// [`video_engines`] from the chip's name ("Apple M4 Max").
fn engines_of(chip: &str) -> Option<u32> {
    let chip = chip.trim();
    if !chip.starts_with("Apple M") {
        return None;
    }
    Some(if chip.ends_with("Ultra") {
        4
    } else if chip.ends_with("Max") {
        2
    } else {
        1
    })
}

/// Cached hardware and GPU encoder telemetry used to derive cross-OS encode budgets and cache signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareTelemetry {
    pub os: String,
    pub cpu_cores: u32,
    pub engines: Option<u32>,
    pub hw_backend: Option<String>,
    pub gpu_name: String,
    pub nvidia_driver: Option<(u32, u32)>,
    pub host_sig: String,
}

/// Parses an NVIDIA driver `(major, minor)` version from `nvidia-smi` or graphics driver strings
/// such as `"551.23"`, `"555.85.02"`, or `"NVIDIA 531.79"`.
pub fn parse_nvidia_driver_version(text: &str) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32)> = None;
    for token in text.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let mut parts = token.split('.').filter(|p| !p.is_empty());
        let Some(maj_s) = parts.next() else { continue };
        let Some(min_s) = parts.next() else { continue };
        let Ok(maj) = maj_s.parse::<u32>() else { continue };
        let Ok(min) = min_s.parse::<u32>() else { continue };
        // Real NVIDIA display/NVENC branches are R300+; reject small API versions like `12.0`.
        if (300..=9999).contains(&maj) && min <= 999 {
            best = Some((maj, min));
            break;
        }
    }
    best
}

fn physical_cpu_cores() -> u32 {
    let logical = std::thread::available_parallelism().map_or(1, std::num::NonZero::get) as u32;
    let phys = sysinfo::System::physical_core_count().map(|n| n as u32).unwrap_or(logical);
    phys.max(1)
}

#[cfg(not(target_os = "macos"))]
fn detect_non_apple_gpu() -> (Option<String>, String, Option<(u32, u32)>) {
    let gpu = ferrocore::diagnostics_probe::probe_gpu();
    let combined = format!("{} {} {}", gpu.name, gpu.driver, gpu.driver_info).to_ascii_lowercase();
    let backend = if combined.contains("nvidia") {
        Some("nvenc".to_string())
    } else if combined.contains("intel") {
        Some("qsv".to_string())
    } else if combined.contains("amd") || combined.contains("radeon") {
        Some("amf".to_string())
    } else if !gpu.is_software && !gpu.name.is_empty() {
        Some("hw".to_string())
    } else {
        None
    };

    let mut nv = if combined.contains("nvidia") {
        parse_nvidia_driver_version(&gpu.driver_info).or_else(|| parse_nvidia_driver_version(&gpu.driver))
    } else {
        None
    };
    if nv.is_none() {
        let mut cmd = std::process::Command::new("nvidia-smi");
        cmd.args(["--query-gpu=driver_version", "--format=csv,noheader"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            nv = parse_nvidia_driver_version(&txt);
        }
    }
    let hw_backend = if backend.is_none() && nv.is_some() { Some("nvenc".to_string()) } else { backend };
    (hw_backend, gpu.name, nv)
}

/// Returns cached OS/CPU/GPU telemetry and a deterministic `host_sig` for `studio_bench` invalidation.
pub fn hardware_telemetry() -> &'static HardwareTelemetry {
    static TELEM: std::sync::OnceLock<HardwareTelemetry> = std::sync::OnceLock::new();
    TELEM.get_or_init(|| {
        let os = std::env::consts::OS.to_string();
        let cpu_cores = physical_cpu_cores();
        let engines = video_engines();
        #[cfg(target_os = "macos")]
        let (hw_backend, gpu_name, nvidia_driver) = (engines.map(|_| "apple".to_string()), String::new(), None);
        #[cfg(not(target_os = "macos"))]
        let (hw_backend, gpu_name, nvidia_driver) = detect_non_apple_gpu();

        let nv_sig = nvidia_driver.map_or_else(|| "none".into(), |(maj, min)| format!("{maj}.{min}"));
        let eng_sig = engines.map_or_else(|| "none".into(), |e| e.to_string());
        let be_sig = hw_backend.as_deref().unwrap_or("none");
        let host_sig = format!("{os}|cores={cpu_cores}|eng={eng_sig}|be={be_sig}|gpu={gpu_name}|nv={nv_sig}");
        HardwareTelemetry { os, cpu_cores, engines, hw_backend, gpu_name, nvidia_driver, host_sig }
    })
}

#[cfg(test)]
mod engine_count_tests {
    use super::*;

    #[test]
    fn the_macs_video_engines_come_from_its_chip() {
        assert_eq!(engines_of("Apple M4"), Some(1));
        assert_eq!(engines_of("Apple M3 Pro"), Some(1));
        assert_eq!(engines_of("Apple M2 Max"), Some(2));
        assert_eq!(engines_of("Apple M1 Ultra\n"), Some(4));
        assert_eq!(engines_of("Intel(R) Core(TM) i9"), None);
    }

    #[test]
    fn nvidia_driver_parser_handles_smi_and_wgpu_strings() {
        assert_eq!(parse_nvidia_driver_version("551.23\n"), Some((551, 23)));
        assert_eq!(parse_nvidia_driver_version("NVIDIA 531.79"), Some((531, 79)));
        assert_eq!(parse_nvidia_driver_version("555.85.02"), Some((555, 85)));
        assert_eq!(parse_nvidia_driver_version("Vulkan 1.3 Direct3D 12.0"), None);
        assert_eq!(parse_nvidia_driver_version(""), None);
    }

    #[test]
    fn hardware_telemetry_populates_os_cores_and_signature() {
        let t = hardware_telemetry();
        assert!(!t.os.is_empty());
        assert!(t.cpu_cores >= 1);
        assert!(t.host_sig.contains(&t.os));
    }
}
