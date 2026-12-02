//! Where a frame's time goes: cheap per-stage timing of the frame loop, for the "frames missed"
//! log line (a slow frame with a low CPU is a frame that waited: this says on what).
//!
//! The loop adds each stage's time with [`add`] (several adds to one stage in a frame sum up),
//! and [`end_frame`] files the frame's totals in a ring of the last [`RING`] frames. Other threads
//! (the preview's, a web page's snapshot) file single samples with [`sample`]. A report
//! ([`take_report`]) gives mean, 99th percentile and maximum per stage and starts again. No
//! allocation per frame: fixed arrays behind one lock held for a few additions.

use std::sync::Mutex;
use std::time::Duration;

/// Frames kept per stage (more than a 5 s report period at 60 fps).
pub const RING: usize = 512;

/// A part of the frame loop (or a thread working beside it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Waiting for the engine's state lock (the frame's own start to holding it).
    Lock,
    /// Sources: new pictures and sound taken in, delays, watchdog bookkeeping.
    Gather,
    /// New pictures sent to the card (copies, texture writes, zero-copy imports, unpinning).
    Upload,
    /// Drawing the sources that draw themselves, and the rest up to the canvases.
    Misc,
    /// Canvases built and sent to the card (command encoding and submit, not the card's work).
    Draw,
    /// The loop waiting for the card to finish a canvas (a blocking wait, not a poll).
    GpuWait,
    /// Non-blocking poll of the card's finished work.
    Poll,
    /// Encoders taking the frames (sum over outputs).
    Encode,
    /// What the frame does after the engine's lock is let go and before the next wait: the
    /// loop's own submit and poll.
    Tail,
    /// A whole frame, from its start to the end of the engine's work in it (what `frame_ms` is).
    Total,
    /// The preview thread's whole turn: the state lock, the scene taken from it and the drawing
    /// (separate thread; one sample each).
    Preview,
    /// Of that, the card's drawing and presenting in the window (`get_current_texture` waits here).
    PreviewPresent,
    /// A web page's snapshot, from asked to handed back (separate thread; one sample each).
    WebSnapshot,
    /// A web page's snapshot copied into pixels (separate thread; one sample each).
    WebCopy,
}

const NAMES: [&str; 14] = [
    "lock",
    "gather",
    "upload",
    "misc",
    "draw",
    "gpu_wait",
    "poll",
    "encode",
    "tail",
    "total",
    "preview",
    "preview_present",
    "web_snapshot",
    "web_copy",
];

const N: usize = NAMES.len();

/// The ring of one stage.
#[derive(Debug, Clone)]
struct Series {
    /// Filed so far in the running frame.
    cur: f32,
    samples: [f32; RING],
    /// Samples filed since the last report (the ring holds the last `RING` of them).
    count: usize,
    sum: f64,
    max: f32,
}

impl Series {
    const fn new() -> Self {
        Self { cur: 0.0, samples: [0.0; RING], count: 0, sum: 0.0, max: 0.0 }
    }

    fn push(&mut self, ms: f32) {
        self.samples[self.count % RING] = ms;
        self.count += 1;
        self.sum += f64::from(ms);
        self.max = self.max.max(ms);
    }

    fn reset(&mut self) {
        self.cur = 0.0;
        self.count = 0;
        self.sum = 0.0;
        self.max = 0.0;
    }
}

/// One stage's numbers over a report period.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageStats {
    pub name: &'static str,
    pub samples: usize,
    pub mean_ms: f32,
    pub p99_ms: f32,
    pub max_ms: f32,
}

#[derive(Debug)]
struct Stages {
    series: [Series; N],
    /// Canvases the loop had to wait for the card on, since the last report.
    forced_waits: u64,
}

impl Stages {
    const fn new() -> Self {
        Self { series: [const { Series::new() }; N], forced_waits: 0 }
    }

    fn end_frame(&mut self) {
        for (i, s) in self.series.iter_mut().enumerate() {
            // Sample-only stages (other threads) keep their own count.
            if matches!(i, 10..=13) {
                continue;
            }
            let v = std::mem::take(&mut s.cur);
            s.push(v);
        }
    }

    fn report(&mut self) -> (Vec<StageStats>, u64) {
        let mut out = Vec::with_capacity(N);
        for (i, s) in self.series.iter_mut().enumerate() {
            let n = s.count.min(RING);
            if n == 0 {
                s.reset();
                continue;
            }
            let mut v = [0.0f32; RING];
            v[..n].copy_from_slice(&s.samples[..n]);
            v[..n].sort_unstable_by(f32::total_cmp);
            // Nearest-rank 99th percentile.
            let rank = ((n as f32) * 0.99).ceil() as usize;
            out.push(StageStats {
                name: NAMES[i],
                samples: s.count,
                mean_ms: (s.sum / s.count as f64) as f32,
                p99_ms: v[rank.clamp(1, n) - 1],
                max_ms: s.max,
            });
            s.reset();
        }
        let forced = std::mem::take(&mut self.forced_waits);
        (out, forced)
    }
}

static STAGES: Mutex<Stages> = Mutex::new(Stages::new());

fn lock() -> std::sync::MutexGuard<'static, Stages> {
    STAGES.lock().unwrap_or_else(|e| e.into_inner())
}

fn ms(d: Duration) -> f32 {
    d.as_secs_f32() * 1000.0
}

/// Adds `d` to `stage` in the running frame.
pub fn add(stage: Stage, d: Duration) {
    lock().series[stage as usize].cur += ms(d);
}

/// Files `d` as one sample of `stage` (for stages of other threads).
pub fn sample(stage: Stage, d: Duration) {
    lock().series[stage as usize].push(ms(d));
}

/// Counts a canvas the loop had to wait for the card on (it was not finished in time).
pub fn note_forced_wait() {
    lock().forced_waits += 1;
}

/// The running frame is over: its stage totals go into their rings.
pub fn end_frame() {
    lock().end_frame();
}

/// The numbers since the last report, and the forced waits; starts the next period.
pub fn take_report() -> (Vec<StageStats>, u64) {
    lock().report()
}

/// A report as one log field: `lock 0.0/0.1/0.3 gather ...` (mean/p99/max in ms per stage).
pub fn summary(stats: &[StageStats], forced_waits: u64) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    for st in stats {
        if st.max_ms < 0.05 {
            continue;
        }
        let _ = write!(s, "{}={:.1}/{:.1}/{:.1}", st.name, st.mean_ms, st.p99_ms, st.max_ms);
        if matches!(st.name, "preview" | "preview_present" | "web_snapshot" | "web_copy") {
            let _ = write!(s, "(n={})", st.samples);
        }
        s.push(' ');
    }
    let _ = write!(s, "forced_gpu_waits={forced_waits}");
    s
}

/// Times a stage of the frame loop: `let t = Timer::start(); ...; t.add(Stage::Draw);`.
#[derive(Debug, Clone, Copy)]
pub struct Timer(std::time::Instant);

impl Timer {
    pub fn start() -> Self {
        Self(std::time::Instant::now())
    }

    /// Adds the time since the start to `stage` (in the running frame) and restarts; the time
    /// it added.
    pub fn lap(&mut self, stage: Stage) -> Duration {
        let now = std::time::Instant::now();
        let took = now.duration_since(self.0);
        add(stage, took);
        self.0 = now;
        took
    }

    /// Adds the time since the start to `stage` in the running frame, once.
    pub fn sample_into_frame(self, stage: Stage) {
        add(stage, self.0.elapsed());
    }

    /// Files the time since the start as a sample of `stage`.
    pub fn sample(self, stage: Stage) {
        sample(stage, self.0.elapsed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frames_adds_sum_and_the_report_gives_mean_p99_and_max() {
        let mut s = Stages::new();
        // 100 frames: draw 2 ms (in two parts) except one frame of 20 ms.
        for i in 0..100 {
            let total = if i == 50 { 20.0 } else { 2.0 };
            s.series[Stage::Draw as usize].cur += total / 2.0;
            s.series[Stage::Draw as usize].cur += total / 2.0;
            s.end_frame();
        }
        let (stats, forced) = s.report();
        assert_eq!(forced, 0);
        let draw = stats.iter().find(|x| x.name == "draw").unwrap();
        assert_eq!(draw.samples, 100);
        assert!((draw.mean_ms - 2.18).abs() < 0.01, "{draw:?}");
        // Nearest rank: the 99th of 100 sorted samples is still a 2 ms frame; the maximum shows the spike.
        assert!((draw.p99_ms - 2.0).abs() < 0.01, "{draw:?}");
        assert!((draw.max_ms - 20.0).abs() < 0.01, "{draw:?}");
    }

    #[test]
    fn a_report_starts_the_next_period_afresh() {
        let mut s = Stages::new();
        s.series[Stage::Encode as usize].cur = 3.0;
        s.end_frame();
        s.forced_waits = 4;
        let (first, forced) = s.report();
        assert_eq!(forced, 4);
        assert!(first.iter().any(|x| x.name == "encode" && x.samples == 1));
        let (second, forced) = s.report();
        assert_eq!(forced, 0);
        assert!(second.is_empty(), "{second:?}");
    }

    #[test]
    fn the_ring_keeps_only_the_last_frames_but_the_mean_covers_the_period() {
        let mut s = Stages::new();
        for _ in 0..RING {
            s.series[Stage::Lock as usize].cur = 100.0;
            s.end_frame();
        }
        for _ in 0..RING {
            s.series[Stage::Lock as usize].cur = 1.0;
            s.end_frame();
        }
        let (stats, _) = s.report();
        let lock = stats.iter().find(|x| x.name == "lock").unwrap();
        assert_eq!(lock.samples, 2 * RING);
        assert!((lock.p99_ms - 1.0).abs() < 0.01, "ring holds only the 1 ms frames: {lock:?}");
        assert!((lock.mean_ms - 50.5).abs() < 0.1, "{lock:?}");
        assert!((lock.max_ms - 100.0).abs() < 0.01);
    }

    #[test]
    fn single_sample_stages_are_not_filled_by_frames() {
        let mut s = Stages::new();
        s.series[Stage::Preview as usize].push(4.0);
        s.end_frame();
        s.end_frame();
        let (stats, _) = s.report();
        let p = stats.iter().find(|x| x.name == "preview").unwrap();
        assert_eq!(p.samples, 1);
    }

    #[test]
    fn the_summary_leaves_out_stages_that_took_no_time() {
        let stats = [
            StageStats { name: "lock", samples: 10, mean_ms: 0.0, p99_ms: 0.0, max_ms: 0.0 },
            StageStats { name: "draw", samples: 10, mean_ms: 2.0, p99_ms: 3.0, max_ms: 4.0 },
            StageStats { name: "preview", samples: 7, mean_ms: 1.0, p99_ms: 2.0, max_ms: 2.5 },
        ];
        assert_eq!(summary(&stats, 3), "draw=2.0/3.0/4.0 preview=1.0/2.0/2.5(n=7) forced_gpu_waits=3");
    }

    #[test]
    fn a_timer_files_what_elapsed() {
        let mut t = Timer::start();
        std::thread::sleep(Duration::from_millis(3));
        t.lap(Stage::Gather);
        let (stats, _) = {
            end_frame();
            take_report()
        };
        let g = stats.iter().find(|x| x.name == "gather").unwrap();
        assert!(g.max_ms >= 2.5, "{g:?}");
    }
}
