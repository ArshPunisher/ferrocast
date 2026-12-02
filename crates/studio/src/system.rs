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
