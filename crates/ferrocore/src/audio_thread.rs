//! Dedicated real-time audio mixing thread (`ferrocast-audio`, D1 Commit 3).
//!
//! `Mixer`, `Tone` generation, `Monitor::Feeder`, and audio `Tap`s are thread-confined to
//! `AudioRunner<C: AudioClock>`, ticking every 1024 frames (`21.333 ms` at 48 kHz) independently
//! of the video compositor and GPU readback stalls. Heavy `AudioFilter` plugins (`Denoise`, VST)
//! are constructed and dropped on a dedicated background worker (`ferrocast-afx-bg`) so real-time
//! audio ticks never block.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread::JoinHandle;

use crate::afx::{AudioEffect, AudioFilter, SoundPlugin};
use crate::level::Ducking;
use crate::mix::{BLOCK, Block, Levels, Mixer, OutputCapture, SourceSettings, push_tap_interleaved};
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
use crate::monitor::Feeder;
use crate::rt::{AtomicLevels, AudioClock, AudioConsumer, PopError, SystemClock};

/// Maximum catch-up horizon for tone generators and audio thread pacing after OS sleep (ns).
const MAX_CATCH_UP_NS: u64 = 2_000_000_000;
const MAX_TICK_CATCH_UP_NS: u64 = 1_000_000_000;
/// Temporary Commit 3 bridge capacity (~5.4 s of 1024-frame blocks at 48 kHz).
const BRIDGE_CAP: usize = 256;
/// Block pool return channel capacity (matches `mix::MAX_POOL * 2`).
const RECYCLE_CAP: usize = 128;
/// Initial pre-sized scratch capacity when popping pieces from per-source SPSC rings.
const INITIAL_RING_SCRATCH_SAMPLES: usize = 48_000 * 2;

/// Definition of a synthesized test tone source owned by the audio thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToneSpec {
    pub hz: f32,
    pub every_ns: u64,
    pub beep_ns: u64,
}

struct ToneState {
    spec: ToneSpec,
    pushed_to: Option<u64>,
}

/// Commands sent from `Engine` / control threads / `ferrocast-afx-bg` to `ferrocast-audio`.
#[allow(clippy::large_enum_variant)] // rare messages; boxing would free on the audio thread
pub enum AudioCmd {
    /// A source entry made ahead (see `AfxJob::MakeSpare`).
    Spare(crate::mix::SpareSource),
    /// Sound at this input rate is coming: have a resampler made.
    WantResampler(u32),
    /// A resampler made ahead (see `AfxJob::MakeResampler`).
    SpareResampler(crate::mix::SpareResampler),
    /// Making a resampler for this rate failed on the background worker.
    ResamplerFailed(u32),
    EnsureSource {
        id: u64,
        levels: Arc<AtomicLevels>,
    },
    RemoveSource(u64),
    ScheduleRemove {
        id: u64,
        after_ns: u64,
    },
    AttachRing {
        id: u64,
        consumer: AudioConsumer,
    },
    FlushSource(u64),
    SetTone {
        id: u64,
        tone: Option<ToneSpec>,
        levels: Option<Arc<AtomicLevels>>,
    },
    SetSettings {
        id: u64,
        settings: SourceSettings,
        levels: Arc<AtomicLevels>,
    },
    SetOutputCapture {
        id: u64,
        capture: Option<OutputCapture>,
    },
    /// A push-to-talk (`talk`) or push-to-mute key went down or up.
    PushKey {
        id: u64,
        talk: bool,
        down: bool,
    },
    SetEffects {
        id: u64,
        effects: Vec<AudioEffect>,
        levels: Option<Arc<AtomicLevels>>,
    },
    AttachPlugins {
        id: u64,
        built: Vec<(u64, AudioEffect, Box<dyn SoundPlugin>)>,
    },
    SetHeard(Arc<[u64]>),
    /// The sources the vertical canvas's mix hears, sorted; empty when no output sends it.
    SetVertical(Arc<[u64]>),
    /// The sources the vertical canvas's meters read while no output sends that mix, sorted;
    /// empty when the vertical canvas is off.
    SetVerticalMeter(Arc<[u64]>),
    SetLowLatency(bool),
    SetTruePeak(bool),
    SetDucking(Option<Ducking>),
    SetLoudness(Option<f32>),
    AttachTap {
        id: u64,
        tap: Weak<Mutex<VecDeque<f32>>>,
    },
    AttachMasterTap(Weak<Mutex<VecDeque<f32>>>),
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    SetMonitor {
        feeder: Option<Feeder>,
        dev_id: Option<String>,
        epoch: u64,
    },
    #[cfg(test)]
    QuerySettings {
        id: u64,
        reply: mpsc::SyncSender<Option<SourceSettings>>,
    },
    /// How far behind the clock the mixer makes its blocks now, in ns (tests).
    #[cfg(test)]
    QueryLatency(mpsc::SyncSender<u64>),
}

impl std::fmt::Debug for AudioCmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spare(_) => f.write_str("Spare"),
            Self::WantResampler(r) => f.debug_tuple("WantResampler").field(r).finish(),
            Self::SpareResampler(_) => f.write_str("SpareResampler"),
            Self::ResamplerFailed(r) => f.debug_tuple("ResamplerFailed").field(r).finish(),
            Self::EnsureSource { id, .. } => f.debug_struct("EnsureSource").field("id", id).finish(),
            Self::RemoveSource(id) => f.debug_tuple("RemoveSource").field(id).finish(),
            Self::ScheduleRemove { id, after_ns } => {
                f.debug_struct("ScheduleRemove").field("id", id).field("after_ns", after_ns).finish()
            }
            Self::AttachRing { id, .. } => f.debug_struct("AttachRing").field("id", id).finish(),
            Self::FlushSource(id) => f.debug_tuple("FlushSource").field(id).finish(),
            Self::SetTone { id, tone, .. } => f.debug_struct("SetTone").field("id", id).field("tone", tone).finish(),
            Self::SetSettings { id, settings, .. } => {
                f.debug_struct("SetSettings").field("id", id).field("settings", settings).finish()
            }
            Self::PushKey { id, talk, down } => {
                f.debug_struct("PushKey").field("id", id).field("talk", talk).field("down", down).finish()
            }
            Self::SetOutputCapture { id, capture } => {
                f.debug_struct("SetOutputCapture").field("id", id).field("capture", capture).finish()
            }
            Self::SetEffects { id, effects, .. } => {
                f.debug_struct("SetEffects").field("id", id).field("effects_len", &effects.len()).finish()
            }
            Self::AttachPlugins { id, built } => {
                f.debug_struct("AttachPlugins").field("id", id).field("count", &built.len()).finish()
            }
            Self::SetHeard(h) => f.debug_tuple("SetHeard").field(&h.len()).finish(),
            Self::SetVertical(h) => f.debug_tuple("SetVertical").field(&h.len()).finish(),
            Self::SetVerticalMeter(h) => f.debug_tuple("SetVerticalMeter").field(&h.len()).finish(),
            Self::SetLowLatency(on) => f.debug_tuple("SetLowLatency").field(on).finish(),
            Self::SetTruePeak(on) => f.debug_tuple("SetTruePeak").field(on).finish(),
            Self::SetDucking(d) => f.debug_tuple("SetDucking").field(d).finish(),
            Self::SetLoudness(l) => f.debug_tuple("SetLoudness").field(l).finish(),
            Self::AttachTap { id, .. } => f.debug_struct("AttachTap").field("id", id).finish(),
            Self::AttachMasterTap(_) => f.write_str("AttachMasterTap"),
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            Self::SetMonitor { dev_id, epoch, .. } => {
                f.debug_struct("SetMonitor").field("dev_id", dev_id).field("epoch", epoch).finish()
            }
            #[cfg(test)]
            Self::QuerySettings { id, .. } => f.debug_struct("QuerySettings").field("id", id).finish(),
            #[cfg(test)]
            Self::QueryLatency(_) => f.write_str("QueryLatency"),
        }
    }
}

/// Jobs dispatched from `ferrocast-audio` to `ferrocast-afx-bg` so heavy plugin setup and teardown
/// never happen on the real-time audio thread.
#[allow(clippy::large_enum_variant)] // as AudioCmd
pub(crate) enum AfxJob {
    Build {
        id: u64,
        rate: u32,
        items: Vec<(u64, AudioEffect)>,
    },
    DropFilters(Vec<AudioFilter>),
    /// The list of heard sources a newer one replaced.
    DropHeard(Arc<[u64]>),
    /// A removed source's mixer entry (its buffers free here, not on the audio thread).
    DropSource(crate::mix::SpareSource),
    /// A source's level meter, when the audio thread held its last reference.
    DropLevels(Arc<AtomicLevels>),
    /// A ring a source left or replaced.
    DropRing(AudioConsumer),
    /// A resampler a source stopped using.
    DropResampler(crate::mix::SpareResampler),
    /// Make a resampler from `in_rate` to `out_rate` ahead (same rate: what following drift
    /// needs; another: a source at that rate has appeared).
    MakeResampler {
        in_rate: u32,
        out_rate: u32,
    },
    /// Make `n` source entries ahead for sources that appear.
    MakeSpare {
        rate: u32,
        n: usize,
    },
    DropPlugins(Vec<Box<dyn SoundPlugin>>),
    DropEffects(Vec<AudioEffect>),
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    DropString(String),
    DropOutputCapture(OutputCapture),
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    DropFeeder(Feeder),
}

/// Jobs that may wait for the background thread. A bounded channel so the audio thread's `try_send`
/// never allocates; overflow is buffered in `AudioRunner::afx_retry` (preallocated) and retried
/// each tick so critical work (`Build`, `MakeResampler`, `MakeSpare`, `DropFeeder`) is never lost.
const AFX_QUEUE: usize = 256;
const AFX_RETRY_CAP: usize = 128;

fn run_afx_bg<F>(rx: mpsc::Receiver<AfxJob>, cmd_tx: mpsc::Sender<AudioCmd>, mut builder: F)
where
    F: FnMut(AudioEffect, u32) -> Option<Box<dyn SoundPlugin>>,
{
    while let Ok(job) = rx.recv() {
        match job {
            AfxJob::Build { id, rate, items } => {
                let mut built = Vec::with_capacity(items.len());
                for (build_id, effect) in items {
                    if let Some(plugin) = builder(effect, rate) {
                        built.push((build_id, effect, plugin));
                    }
                }
                if !built.is_empty() {
                    let _ = cmd_tx.send(AudioCmd::AttachPlugins { id, built });
                }
            }
            AfxJob::DropFilters(filters) => drop(filters),
            AfxJob::DropHeard(old) => drop(old),
            AfxJob::DropSource(src) => drop(src),
            AfxJob::DropRing(ring) => drop(ring),
            AfxJob::DropLevels(l) => drop(l),
            AfxJob::DropResampler(r) => drop(r),
            AfxJob::MakeResampler { in_rate, out_rate } => {
                if let Some(r) = Mixer::make_spare_resampler(in_rate, out_rate) {
                    let _ = cmd_tx.send(AudioCmd::SpareResampler(r));
                } else {
                    let _ = cmd_tx.send(AudioCmd::ResamplerFailed(in_rate));
                }
            }
            AfxJob::MakeSpare { rate, n } => {
                for _ in 0..n {
                    let _ = cmd_tx.send(AudioCmd::Spare(Mixer::make_spare(rate)));
                }
            }
            AfxJob::DropPlugins(plugins) => drop(plugins),
            AfxJob::DropEffects(effects) => drop(effects),
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            AfxJob::DropString(s) => drop(s),
            AfxJob::DropOutputCapture(oc) => drop(oc),
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            AfxJob::DropFeeder(feeder) => drop(feeder),
        }
    }
}

/// The last blocks' mixing times and wake errors, in microseconds, in fixed arrays.
struct TimingWindow {
    mix_us: [u32; Self::LEN],
    late_us: [u32; Self::LEN],
    n: usize,
}

impl TimingWindow {
    /// About 5.5 s of 21.3 ms blocks.
    const LEN: usize = 256;

    fn new() -> Self {
        Self { mix_us: [0; Self::LEN], late_us: [0; Self::LEN], n: 0 }
    }

    fn add(&mut self, mix: std::time::Duration, late_ns: u64) {
        self.mix_us[self.n] = u32::try_from(mix.as_micros()).unwrap_or(u32::MAX);
        self.late_us[self.n] = u32::try_from(late_ns / 1000).unwrap_or(u32::MAX);
        self.n += 1;
        if self.n == Self::LEN {
            self.n = 0;
            let (mix, late) = (Self::stats(&mut self.mix_us), Self::stats(&mut self.late_us));
            // Said at warn when mixing nears the real-time budget or the wake is late (a demotion
            // shows as the wake error growing back to milliseconds), else only at debug: a normal
            // stream does not log every 5.5 s for hours.
            macro_rules! say {
                ($level:ident) => {
                    tracing::$level!(
                        mix_avg_us = mix.0,
                        mix_p99_us = mix.1,
                        mix_max_us = mix.2,
                        late_p50_us = late.3,
                        late_p99_us = late.1,
                        late_max_us = late.2,
                        "audio thread timing over {} blocks",
                        Self::LEN
                    )
                };
            }
            if Self::anomaly(mix.1, late.1) {
                say!(warn);
            } else {
                say!(debug);
            }
        }
    }

    /// Whether a window's p99 mixing time is over half the real-time budget, or its p99 wake error is
    /// over 5 ms (half the 10 ms real-time constraint: normal 1-3 ms OS jitter stays at debug).
    fn anomaly(mix_p99_us: u32, late_p99_us: u32) -> bool {
        u64::from(mix_p99_us) * 1000 > crate::engine::AUDIO_COMPUTATION_NS / 2 || late_p99_us > 5000
    }

    /// (average, p99, max, median) of the window; sorts it.
    fn stats(a: &mut [u32; Self::LEN]) -> (u32, u32, u32, u32) {
        let avg = (a.iter().map(|&x| u64::from(x)).sum::<u64>() / Self::LEN as u64) as u32;
        a.sort_unstable();
        (avg, a[Self::LEN * 99 / 100], a[Self::LEN - 1], a[Self::LEN / 2])
    }
}

/// Pure tick state machine for the dedicated audio thread, parameterized over [`AudioClock`] so
/// production uses [`SystemClock`] and tests drive [`crate::rt::SimClock`] deterministically.
pub struct AudioRunner<C: AudioClock> {
    clock: C,
    rate: u32,
    step_ns: u64,
    next_tick_ns: u64,
    mixer: Mixer,
    tones: crate::rt::PreMap<ToneState>,
    rings: crate::rt::PreMap<AudioConsumer>,
    levels: crate::rt::PreMap<Arc<AtomicLevels>>,
    pending_removals: crate::rt::PreMap<u64>,
    heard: Arc<[u64]>,
    /// The sources the vertical meters read (sorted; a copy of the mixer's list): their sound is
    /// taken in though they are not heard on air, and the mixer keeps it out of the main mix.
    vmeter: Arc<[u64]>,
    /// The sources the vertical mix is made of (sorted; a copy of the mixer's list), taken in the
    /// same way: what only the vertical picture shows is no longer in the main heard list.
    vbus: Arc<[u64]>,
    master_taps: Vec<Weak<Mutex<VecDeque<f32>>>>,
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    monitor: Option<Feeder>,
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    monitor_epoch: u64,
    cmd_rx: mpsc::Receiver<AudioCmd>,
    recycle_rx: mpsc::Receiver<Block>,
    bridge_tx: Option<mpsc::SyncSender<Block>>,
    afx_tx: Option<mpsc::SyncSender<AfxJob>>,
    afx_retry: VecDeque<AfxJob>,
    needs_plugin: fn(AudioEffect, u32) -> bool,
    next_build_id: u64,
    ring_scratch: Vec<f32>,
    tone_scratch: Vec<f32>,
    blocks_scratch: Vec<Block>,
}

impl<C: AudioClock> std::fmt::Debug for AudioRunner<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioRunner")
            .field("rate", &self.rate)
            .field("step_ns", &self.step_ns)
            .field("next_tick_ns", &self.next_tick_ns)
            .field("sources", &self.levels.len())
            .finish_non_exhaustive()
    }
}

impl<C: AudioClock> AudioRunner<C> {
    /// Creates an `AudioRunner` backed by `clock`, mixing at `rate` Hz with initial `latency_ns`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        clock: C,
        rate: u32,
        latency_ns: u64,
        cmd_rx: mpsc::Receiver<AudioCmd>,
        recycle_rx: mpsc::Receiver<Block>,
        bridge_tx: Option<mpsc::SyncSender<Block>>,
        afx_tx: Option<mpsc::SyncSender<AfxJob>>,
        needs_plugin: fn(AudioEffect, u32) -> bool,
    ) -> Self {
        let rate = rate.max(1);
        let step_ns = BLOCK as u64 * 1_000_000_000 / u64::from(rate);
        let next_tick_ns = clock.now_ns();
        Self {
            clock,
            rate,
            step_ns,
            next_tick_ns,
            mixer: {
                let mut m = Mixer::new(rate, latency_ns);
                // The background thread makes the resamplers other rates need.
                m.set_background_resamplers(afx_tx.is_some());
                m
            },
            tones: crate::rt::PreMap::new(),
            rings: crate::rt::PreMap::new(),
            levels: crate::rt::PreMap::new(),
            pending_removals: crate::rt::PreMap::new(),
            heard: Arc::from([]),
            vmeter: Arc::from([]),
            vbus: Arc::from([]),
            master_taps: Vec::new(),
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            monitor: None,
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            monitor_epoch: 0,
            cmd_rx,
            recycle_rx,
            bridge_tx,
            afx_retry: if afx_tx.is_some() { VecDeque::with_capacity(AFX_RETRY_CAP) } else { VecDeque::new() },
            afx_tx,
            needs_plugin,
            next_build_id: 1,
            ring_scratch: Vec::with_capacity(INITIAL_RING_SCRATCH_SAMPLES),
            tone_scratch: Vec::with_capacity(BLOCK * 2),
            // Room for every block one call can catch up on (the mixer restarts past 10 s): a
            // slow moment then mixes several blocks at once without growing this on the audio
            // thread (a CI machine did; ~56 bytes a slot).
            blocks_scratch: Vec::with_capacity(crate::mix::MAX_CATCH_UP_BLOCKS),
        }
    }

    /// Executes one audio cadence step without sleeping.
    pub fn step(&mut self) {
        self.flush_afx_retry();
        while let Ok(b) = self.recycle_rx.try_recv() {
            self.mixer.recycle(b);
        }
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(cmd);
        }
        self.tidy_after_commands();

        let now = self.clock.now_ns();
        self.expire_scheduled_removals(now);
        self.push_tones(now);
        self.drain_rings();
        self.tidy_after_commands();

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Some(f) = &self.monitor {
            let epoch = f.device_epoch();
            if epoch != self.monitor_epoch {
                self.monitor_epoch = epoch;
                self.mixer.set_monitor_device(f.device_id());
            }
        }

        self.blocks_scratch.clear();
        self.mixer.mix_until_into(now, &mut self.blocks_scratch);

        // Every source is stamped on every step, so a reader can tell meters that are kept from
        // ones nobody writes any more. A source the mixer does not have reads as silence.
        let mixed = !self.blocks_scratch.is_empty();
        for (id, atom) in &self.levels {
            atom.touch(now);
            match self.mixer.levels(*id) {
                Some(lvl) if mixed => {
                    atom.store(&lvl);
                    if let Some(fast) = self.mixer.levels_over(*id, crate::mix::METER_FAST_BLOCKS) {
                        atom.store_fast(&fast);
                    }
                    if let Some(v) = self.mixer.levels_vertical(*id) {
                        atom.store_vertical(&v, false);
                    }
                    if let Some(v) = self.mixer.levels_vertical_over(*id, crate::mix::METER_FAST_BLOCKS) {
                        atom.store_vertical(&v, true);
                    }
                }
                Some(_) => {}
                None => {
                    atom.store(&Levels::default());
                    atom.store_fast(&Levels::default());
                    atom.store_vertical(&Levels::default(), false);
                    atom.store_vertical(&Levels::default(), true);
                }
            }
        }
        if mixed && !self.master_taps.is_empty() {
            self.master_taps.retain(|w| w.strong_count() > 0);
            for w in &self.master_taps {
                if let Some(buf) = w.upgrade() {
                    for b in &self.blocks_scratch {
                        push_tap_interleaved(&buf, &b.tracks[0], self.rate);
                    }
                }
            }
        }

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        if let Some(f) = &self.monitor {
            if self.mixer.has_monitored() {
                for b in &self.blocks_scratch {
                    f.push(&b.monitor);
                }
            } else {
                f.idle();
            }
        }

        for b in self.blocks_scratch.drain(..) {
            if let Some(tx) = &self.bridge_tx {
                match tx.try_send(b) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(b) | mpsc::TrySendError::Disconnected(b)) => {
                        self.mixer.recycle(b);
                    }
                }
            } else {
                self.mixer.recycle(b);
            }
        }

        let after = self.clock.now_ns();
        if after.saturating_sub(self.next_tick_ns) > MAX_TICK_CATCH_UP_NS {
            self.next_tick_ns = after + self.step_ns;
        } else {
            while self.next_tick_ns <= after {
                self.next_tick_ns += self.step_ns;
            }
        }
    }

    /// Executes one step and sleeps on the injected clock until the next audio tick target.
    pub fn tick(&mut self) {
        self.step();
        self.clock.sleep_until_ns(self.next_tick_ns);
    }

    /// Runs ticks continuously until `stop` becomes true. Every [`TimingWindow::LEN`] blocks it says
    /// how long mixing took and how late the thread woke (one log line, no allocation to keep it:
    /// two arrays of that length), which is how the real-time class's `computation` is sized and
    /// a demotion (the wake error growing back to milliseconds) is seen.
    pub fn run(&mut self, stop: &AtomicBool) {
        let mut window = TimingWindow::new();
        while !stop.load(Ordering::Acquire) {
            let began = std::time::Instant::now();
            self.step();
            let mix = began.elapsed();
            if stop.load(Ordering::Acquire) {
                break;
            }
            let due = self.next_tick_ns;
            self.clock.sleep_until_ns(due);
            window.add(mix, self.clock.now_ns().saturating_sub(due));
        }
    }

    fn handle_cmd(&mut self, cmd: AudioCmd) {
        match cmd {
            AudioCmd::Spare(s) => {
                self.mixer.add_spare(s);
                while let Some(excess) = self.mixer.pop_retired() {
                    self.send_afx(AfxJob::DropSource(excess));
                }
            }
            AudioCmd::WantResampler(r) => self.mixer.want_resampler(r),
            AudioCmd::SpareResampler(r) => {
                self.mixer.add_spare_resampler(r);
                while let Some(evicted) = self.mixer.pop_retired_resampler() {
                    self.send_afx(AfxJob::DropResampler(evicted));
                }
            }
            AudioCmd::ResamplerFailed(r) => self.mixer.fail_resampler(r),
            AudioCmd::EnsureSource { id, levels } => {
                self.pending_removals.remove(&id);
                self.mixer.ensure(id);
                if let Some(old) = self.levels.insert(id, levels) {
                    self.send_afx(AfxJob::DropLevels(old));
                }
            }
            AudioCmd::RemoveSource(id) => self.remove_source_now(id),
            AudioCmd::ScheduleRemove { id, after_ns } => {
                self.pending_removals.insert(id, after_ns);
            }
            AudioCmd::AttachRing { id, consumer } => {
                self.pending_removals.remove(&id);
                self.mixer.ensure(id);
                if let Some(old) = self.rings.insert(id, consumer) {
                    self.send_afx(AfxJob::DropRing(old));
                }
            }
            AudioCmd::FlushSource(id) => {
                if let Some(c) = self.rings.get_mut(&id) {
                    c.clear();
                }
                self.mixer.flush_source(id);
            }
            AudioCmd::SetTone { id, tone, levels } => {
                self.pending_removals.remove(&id);
                match tone {
                    Some(spec) => {
                        self.mixer.ensure(id);
                        if let Some(l) = levels
                            && let Some(old) = self.levels.insert(id, l)
                        {
                            self.send_afx(AfxJob::DropLevels(old));
                        }
                        self.tones.insert(id, ToneState { spec, pushed_to: None });
                    }
                    None => {
                        self.tones.remove(&id);
                    }
                }
            }
            AudioCmd::SetSettings { id, settings, levels } => {
                self.pending_removals.remove(&id);
                self.mixer.set(id, settings);
                if let Some(old) = self.levels.insert(id, levels) {
                    self.send_afx(AfxJob::DropLevels(old));
                }
            }
            AudioCmd::PushKey { id, talk, down } => self.mixer.push_key(id, talk, down),
            AudioCmd::SetOutputCapture { id, capture } => {
                if let Some(old) = self.mixer.replace_output_capture(id, capture) {
                    self.send_afx(AfxJob::DropOutputCapture(old));
                }
            }
            AudioCmd::SetEffects { id, effects, levels } => {
                self.pending_removals.remove(&id);
                if let Some(l) = levels
                    && let Some(old) = self.levels.insert(id, l)
                {
                    self.send_afx(AfxJob::DropLevels(old));
                }
                let next_id = &mut self.next_build_id;
                let mut gen_id = || {
                    let cur = *next_id;
                    *next_id += 1;
                    cur
                };
                let (evicted, missing) =
                    self.mixer.set_effects_nonblocking(id, &effects, &mut gen_id, &self.needs_plugin);
                if effects.capacity() > 0 {
                    self.send_afx(AfxJob::DropEffects(effects));
                }
                if !evicted.is_empty() {
                    self.send_afx(AfxJob::DropFilters(evicted));
                }
                if !missing.is_empty() {
                    self.send_afx(AfxJob::Build { id, rate: self.rate, items: missing });
                }
            }
            AudioCmd::AttachPlugins { id, built } => {
                let out = self.mixer.attach_plugins(id, built);
                if !out.rejected.is_empty() {
                    self.send_afx(AfxJob::DropPlugins(out.rejected));
                }
                if !out.rebuild.is_empty() {
                    self.send_afx(AfxJob::Build { id, rate: self.rate, items: out.rebuild });
                }
            }
            AudioCmd::SetHeard(heard) => {
                self.mixer.sync_active_sorted(&heard);
                // The list it had is freed on the background thread, not here (a scene switch
                // must not free memory on the real-time thread).
                let old = std::mem::replace(&mut self.heard, heard);
                self.send_afx(AfxJob::DropHeard(old));
            }
            AudioCmd::SetVertical(ids) => {
                // The list it had is freed on the background thread, as `SetHeard`'s.
                let old = self.mixer.set_vertical(Arc::clone(&ids));
                self.send_afx(AfxJob::DropHeard(old));
                let old = std::mem::replace(&mut self.vbus, ids);
                self.send_afx(AfxJob::DropHeard(old));
            }
            AudioCmd::SetVerticalMeter(ids) => {
                let old = self.mixer.set_vertical_meter(Arc::clone(&ids));
                self.send_afx(AfxJob::DropHeard(old));
                let old = std::mem::replace(&mut self.vmeter, ids);
                self.send_afx(AfxJob::DropHeard(old));
            }
            AudioCmd::SetLowLatency(on) => self.mixer.set_low_latency(on),
            AudioCmd::SetTruePeak(on) => self.mixer.set_true_peak(on),
            AudioCmd::SetDucking(ducking) => self.mixer.set_ducking(ducking),
            AudioCmd::SetLoudness(target) => self.mixer.set_loudness(target),
            AudioCmd::AttachTap { id, tap } => self.mixer.attach_tap(id, tap),
            AudioCmd::AttachMasterTap(tap) => {
                self.master_taps.retain(|w| w.strong_count() > 0);
                self.master_taps.push(tap);
            }
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            AudioCmd::SetMonitor { feeder, dev_id, epoch } => {
                self.monitor_epoch = epoch;
                if let Some(old_dev) = self.mixer.replace_monitor_device(dev_id) {
                    self.send_afx(AfxJob::DropString(old_dev));
                }
                if let Some(old) = std::mem::replace(&mut self.monitor, feeder) {
                    self.send_afx(AfxJob::DropFeeder(old));
                }
            }
            #[cfg(test)]
            AudioCmd::QuerySettings { id, reply } => {
                let _ = reply.send(self.mixer.settings(id));
            }
            #[cfg(test)]
            AudioCmd::QueryLatency(reply) => {
                let _ = reply.send(self.mixer.latency_ns());
            }
        }
    }

    fn remove_source_now(&mut self, id: u64) {
        self.pending_removals.remove(&id);
        self.tones.remove(&id);
        if let Some(ring) = self.rings.remove(&id) {
            self.send_afx(AfxJob::DropRing(ring));
        }
        if let Some(l) = self.levels.remove(&id) {
            self.send_afx(AfxJob::DropLevels(l));
        }
        if let Some(evicted) = self.mixer.remove(id)
            && (!evicted.is_empty() || evicted.capacity() > 0)
        {
            self.send_afx(AfxJob::DropFilters(evicted));
        }
        while let Some(src) = self.mixer.pop_retired() {
            self.send_afx(AfxJob::DropSource(src));
        }
    }

    fn is_critical_afx_job(job: &AfxJob) -> bool {
        match job {
            AfxJob::Build { .. } | AfxJob::MakeResampler { .. } | AfxJob::MakeSpare { .. } => true,
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            AfxJob::DropFeeder(_) => true,
            _ => false,
        }
    }

    fn flush_afx_retry(&mut self) {
        let Some(afx) = &self.afx_tx else {
            self.afx_retry.clear();
            return;
        };
        while let Some(job) = self.afx_retry.pop_front() {
            match afx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(job)) => {
                    self.afx_retry.push_front(job);
                    break;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.afx_retry.clear();
                    break;
                }
            }
        }
    }

    fn queue_afx_retry(&mut self, job: AfxJob) {
        if self.afx_retry.len() < AFX_RETRY_CAP {
            self.afx_retry.push_back(job);
            return;
        }
        if Self::is_critical_afx_job(&job) {
            if let Some(idx) = self.afx_retry.iter().position(|j| !Self::is_critical_afx_job(j)) {
                let _ = self.afx_retry.remove(idx);
            }
            self.afx_retry.push_back(job);
        }
    }

    /// Sends work/drop jobs to the background thread without blocking or losing critical work.
    fn send_afx(&mut self, job: AfxJob) {
        if self.afx_tx.is_none() {
            return;
        }
        if !self.afx_retry.is_empty() {
            self.flush_afx_retry();
        }
        if let Some(afx) = &self.afx_tx
            && self.afx_retry.is_empty()
        {
            match afx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(j)) => self.queue_afx_retry(j),
                Err(mpsc::TrySendError::Disconnected(_)) => {}
            }
        } else {
            self.queue_afx_retry(job);
        }
    }

    /// After commands or ring drains: retired entries go off-thread, held sound releases, and
    /// resampler / spare requests are sent (leaving unsent requests pending if `afx_tx` is full).
    fn tidy_after_commands(&mut self) {
        self.flush_afx_retry();
        while let Some(src) = self.mixer.pop_retired() {
            self.send_afx(AfxJob::DropSource(src));
        }
        while let Some(rs) = self.mixer.pop_retired_resampler() {
            self.send_afx(AfxJob::DropResampler(rs));
        }
        self.mixer.release_held();
        let out_rate = self.mixer.resampler_out_rate();
        while let Some(in_rate) = self.mixer.pop_resampler_request() {
            if self.afx_tx.is_none() {
                continue;
            }
            if !self.afx_retry.is_empty() {
                self.flush_afx_retry();
            }
            if let Some(afx) = &self.afx_tx
                && self.afx_retry.is_empty()
            {
                match afx.try_send(AfxJob::MakeResampler { in_rate, out_rate }) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        self.mixer.requeue_resampler_request(in_rate);
                        break;
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                }
            } else {
                self.mixer.requeue_resampler_request(in_rate);
                break;
            }
        }
        let n = self.mixer.take_spare_request();
        if n > 0 && self.afx_tx.is_some() {
            if !self.afx_retry.is_empty() {
                self.flush_afx_retry();
            }
            if let Some(afx) = &self.afx_tx
                && self.afx_retry.is_empty()
            {
                match afx.try_send(AfxJob::MakeSpare { rate: self.rate, n }) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        self.mixer.restore_spare_request(n);
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {}
                }
            } else {
                self.mixer.restore_spare_request(n);
            }
        }
    }

    fn expire_scheduled_removals(&mut self, now: u64) {
        if self.pending_removals.is_empty() {
            return;
        }
        let lat = self.mixer.latency_ns();
        // One at a time (no list made here): each removal changes the map.
        loop {
            let due =
                self.pending_removals.iter().find_map(|(&id, &after)| (now >= after.saturating_add(lat)).then_some(id));
            let Some(id) = due else { break };
            self.remove_source_now(id);
        }
    }

    /// Whether a source's sound is taken into the mixer: heard on the main canvas's air, or in
    /// the vertical canvas's scene (for its mix or its meters). The mixer keeps the second kind
    /// out of the main mix.
    fn takes_in(lists: [&[u64]; 3], id: u64) -> bool {
        lists.iter().any(|l| l.binary_search(&id).is_ok())
    }

    fn push_tones(&mut self, now: u64) {
        let rate = self.rate;
        let tau = std::f32::consts::TAU;
        for (&id, tone) in &mut self.tones {
            let every = tone.spec.every_ns.max(1);
            let fresh = now - now % every;
            let mut at = tone.pushed_to.filter(|p| *p + MAX_CATCH_UP_NS >= now).unwrap_or(fresh);
            let heard = Self::takes_in([&self.heard, &self.vmeter, &self.vbus], id);
            while at < now + 500_000_000 {
                if heard {
                    let n = (u128::from(tone.spec.beep_ns) * u128::from(rate) / 1_000_000_000) as usize;
                    if n > 0 {
                        self.tone_scratch.clear();
                        self.tone_scratch.reserve(n * 2);
                        let step = tone.spec.hz * tau / rate as f32;
                        for i in 0..n {
                            let v = (i as f32 * step).sin() * 0.5;
                            self.tone_scratch.push(v);
                            self.tone_scratch.push(v);
                        }
                        self.mixer.push(id, &self.tone_scratch, 2, rate, at);
                    }
                }
                at += every;
            }
            tone.pushed_to = Some(at);
        }
    }

    fn drain_rings(&mut self) {
        for (&id, consumer) in &mut self.rings {
            let heard =
                Self::takes_in([&self.heard, &self.vmeter, &self.vbus], id) || self.pending_removals.contains_key(&id);
            while let Some(piece) = consumer.peek() {
                let needed = piece.samples();
                if self.ring_scratch.len() < needed {
                    self.ring_scratch.resize(needed, 0.0);
                }
                match consumer.pop_into(&mut self.ring_scratch) {
                    Ok(p) => {
                        if heard {
                            self.mixer.push(
                                id,
                                &self.ring_scratch[..p.samples()],
                                usize::from(p.channels),
                                p.rate,
                                p.ts_ns,
                            );
                        }
                    }
                    Err(PopError::TooSmall { needed }) => {
                        self.ring_scratch.resize(needed, 0.0);
                    }
                    Err(PopError::Empty) => break,
                }
            }
        }
    }

    #[cfg(test)]
    fn blocks_allocated(&self) -> usize {
        self.mixer.blocks_allocated()
    }
}

/// Owned handle to the running `ferrocast-audio` and `ferrocast-afx-bg` threads.
pub struct AudioHandle {
    cmd_tx: mpsc::Sender<AudioCmd>,
    recycle_tx: mpsc::SyncSender<Block>,
    stop: Arc<AtomicBool>,
    audio_thread: Option<JoinHandle<()>>,
    afx_thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for AudioHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioHandle").field("stopped", &self.stop.load(Ordering::Relaxed)).finish_non_exhaustive()
    }
}

impl AudioHandle {
    /// Spawns `ferrocast-afx-bg` and `ferrocast-audio` (`AudioRunner<SystemClock>`), returning the
    /// handle alongside the temporary Commit 3 bridge receiver for mixed blocks.
    pub fn spawn(rate: u32, latency_ns: u64) -> Result<(Self, mpsc::Receiver<Block>), crate::AvError> {
        let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCmd>();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Block>(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel::<Block>(BRIDGE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel::<AfxJob>(AFX_QUEUE);

        let afx_cmd = cmd_tx.clone();
        let afx_thread = std::thread::Builder::new()
            .name("ferrocast-afx-bg".into())
            .spawn(move || run_afx_bg(afx_rx, afx_cmd, AudioFilter::build_plugin))
            .map_err(|e| crate::AvError::Source(format!("audio plugin worker didn't start ({e})")))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_audio = stop.clone();
        let audio_thread = match std::thread::Builder::new().name("ferrocast-audio".into()).spawn(move || {
            let _priority_guard = crate::engine::raise_audio_thread();
            let mut runner = AudioRunner::new(
                SystemClock,
                rate,
                latency_ns,
                cmd_rx,
                recycle_rx,
                Some(bridge_tx),
                Some(afx_tx),
                AudioFilter::effect_needs_plugin,
            );
            runner.run(&stop_audio);
        }) {
            Ok(t) => t,
            Err(e) => {
                let _ = afx_thread.join();
                return Err(crate::AvError::Source(format!("the audio thread didn't start ({e})")));
            }
        };

        Ok((
            Self { cmd_tx, recycle_tx, stop, audio_thread: Some(audio_thread), afx_thread: Some(afx_thread) },
            bridge_rx,
        ))
    }

    /// Sends a command to `ferrocast-audio` without blocking.
    pub fn send(&self, cmd: AudioCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Clones a non-blocking handle for returning mixed `Block`s to the mixer's pool.
    #[must_use]
    pub fn recycle_sender(&self) -> mpsc::SyncSender<Block> {
        self.recycle_tx.clone()
    }

    /// Clones the command sender for background workers (`open_soon`, `watchdog`, `media-open`).
    #[must_use]
    pub fn cmd_sender(&self) -> mpsc::Sender<AudioCmd> {
        self.cmd_tx.clone()
    }

    /// Stops and joins `ferrocast-audio` and then `ferrocast-afx-bg` cleanly.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.audio_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.afx_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mix::Monitoring;
    use crate::rt::{SimClock, SpscAudioRing};
    use std::time::{Duration, Instant};

    const RATE: u32 = 48_000;
    const STEP_NS: u64 = BLOCK as u64 * 1_000_000_000 / RATE as u64;

    /// A normal stream's windows (mixing 0.2 ms, normal 1-3 ms scheduler wake jitter inside the
    /// 21.3 ms block / 10 ms constraint) stay at debug; mixing over half the 4 ms budget, or a
    /// wake over 5 ms at p99, is said at warn.
    #[test]
    fn the_timing_line_is_a_warning_only_for_an_anomaly() {
        assert!(!TimingWindow::anomaly(350, 700), "the soak's normal windows");
        assert!(!TimingWindow::anomaly(350, 1500), "normal OS wake jitter must not spam warnings");
        assert!(!TimingWindow::anomaly(1481, 3110), "sub-5ms wake jitter inside 10ms deadline stays debug");
        assert!(!TimingWindow::anomaly(2000, 5000), "the bounds are not over");
        assert!(TimingWindow::anomaly(2100, 10), "mixing over half the budget");
        assert!(TimingWindow::anomaly(200, 5001), "a wake over 5 ms late");
    }

    /// Gate: a 250 ms video stall leaves `AudioRunner<SimClock>` cadence steady (exact 21.33 ms
    /// blocks, 0 monitor underruns, 0 dropped blocks) and `AtomicLevels::load()` non-blocking
    /// even while a simulated `Engine::state` lock is held across the entire stall.
    #[test]
    fn simclock_250ms_video_stall_keeps_audio_cadence_steady_and_levels_nonblocking() {
        let t0 = 10_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);

        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            None,
            AudioFilter::effect_needs_plugin,
        );

        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetSettings {
                id: 1,
                settings: SourceSettings { monitoring: Monitoring::AndOutput, ..Default::default() },
                levels: levels.clone(),
            })
            .unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        let mon = crate::monitor::TestMonitor::new(RATE, RATE, 2);
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        cmd_tx
            .send(AudioCmd::SetMonitor { feeder: Some(mon.feeder.clone()), dev_id: Some("test".into()), epoch: 1 })
            .unwrap_or_else(|e| panic!("{e}"));

        let mut mon_out = [0.0f32; BLOCK * 2];
        let mut pull_monitor = |_tick: usize| {
            #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
            if mon.queued_frames() >= BLOCK + 1920 {
                mon.pull(&mut mon_out);
            }
            let _ = &mut mon_out;
        };

        let mut push_piece = |at_ns: u64, phase: &mut usize| {
            let mut pcm = [0.0f32; 960 * 2];
            for (i, f) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let v = ((*phase + i) as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.5;
                f[0] = v;
                f[1] = v;
            }
            *phase += 960;
            prod.push(&pcm, 2, RATE, at_ns).unwrap_or_else(|e| panic!("{e:?}"));
        };

        let mut phase = 0usize;
        let mut feed_up_to = |now_ns: u64, next_piece: &mut u64| {
            while *next_piece <= now_ns {
                push_piece(*next_piece, &mut phase);
                *next_piece += 20_000_000;
            }
        };
        let mut next_piece = t0;
        let mut seen_ts = Vec::new();

        // Warm-up: 20 ticks (~426 ms) with video draining bridge every 2 ticks.
        for k in 0..20 {
            feed_up_to(clock.now_ns(), &mut next_piece);
            runner.tick();
            pull_monitor(k);
            if k % 2 == 1 {
                while let Ok(b) = bridge_rx.try_recv() {
                    seen_ts.push(b.ts_ns);
                    let _ = recycle_tx.try_send(b);
                }
            }
        }
        assert!(runner.blocks_allocated() <= 8, "pool settled: {}", runner.blocks_allocated());

        // Simulated 250 ms video stall: another thread holds the `State` mutex for the whole stall
        // and never touches `bridge_rx`.
        let fake_state_lock = Arc::new(Mutex::new(()));
        let held_guard = fake_state_lock.lock().unwrap_or_else(|e| e.into_inner());
        let stall_start = clock.now_ns();
        let before_stall_count = seen_ts.len();

        let mut stall_blocks_read_from_levels = Vec::new();
        for k in 20..32 {
            // 12 audio ticks = 256 ms (> 250 ms) while video is completely wedged.
            feed_up_to(clock.now_ns(), &mut next_piece);
            runner.tick();
            pull_monitor(k);
            // `levels()` reads `AtomicLevels` directly without touching `fake_state_lock` or `AudioRunner`.
            let t_read = Instant::now();
            let lv = levels.load();
            assert!(t_read.elapsed() < Duration::from_millis(5), "levels() must be wait-free");
            stall_blocks_read_from_levels.push(lv.peak[0]);
        }
        assert!(clock.now_ns() - stall_start >= 250_000_000, "simulated > 250 ms stall");
        assert!(
            stall_blocks_read_from_levels.iter().all(|p| *p > -12.0),
            "levels stayed active during video stall: {stall_blocks_read_from_levels:?}"
        );
        drop(held_guard);

        // Video resumes and drains all blocks produced during the 250 ms stall.
        while let Ok(b) = bridge_rx.try_recv() {
            seen_ts.push(b.ts_ns);
            let _ = recycle_tx.try_send(b);
        }
        let stall_blocks = seen_ts.len() - before_stall_count;
        assert_eq!(stall_blocks, 12, "all 12 audio blocks queued during 250 ms stall without drop");
        assert!(
            seen_ts.windows(2).all(|w| w[1] - w[0] == STEP_NS),
            "steady 1024-frame cadence across stall: {seen_ts:?}"
        );

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            let (short, played) = mon.stats();
            assert_eq!(short, 0, "0 monitor underruns during 250 ms video stall");
            assert!(played > 0, "monitor kept playing through video stall");
        }
    }

    /// The vertical canvas's list reaches the mixer through `SetVertical`: the block's vertical
    /// mix has the listed source at its own fader, the main track is as it was, and the source's
    /// meters (wait-free atomics) read both ways.
    #[test]
    fn the_vertical_list_and_fader_reach_the_mix_and_the_meters() {
        let t0 = 10_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            None,
            AudioFilter::effect_needs_plugin,
        );
        let send = |c: AudioCmd| cmd_tx.send(c).unwrap_or_else(|e| panic!("{e}"));
        let (voice, music) = (AtomicLevels::shared(), AtomicLevels::shared());
        let (mut prod_v, cons_v) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        let (mut prod_m, cons_m) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        send(AudioCmd::EnsureSource { id: 1, levels: voice.clone() });
        send(AudioCmd::EnsureSource { id: 2, levels: music.clone() });
        // The voice: quieter on the vertical canvas. The music is not in its scene.
        send(AudioCmd::SetSettings {
            id: 1,
            settings: SourceSettings { vertical_volume: Some(0.5), ..Default::default() },
            levels: voice.clone(),
        });
        send(AudioCmd::AttachRing { id: 1, consumer: cons_v });
        send(AudioCmd::AttachRing { id: 2, consumer: cons_m });
        send(AudioCmd::SetHeard(Arc::from([1, 2])));
        send(AudioCmd::SetVertical(Arc::from([1])));
        let piece = [0.4f32; 960 * 2];
        let mut next_piece = t0;
        let mut seen = Vec::new();
        for _ in 0..40 {
            while next_piece <= clock.now_ns() {
                prod_v.push(&piece, 2, RATE, next_piece).unwrap_or_else(|e| panic!("{e:?}"));
                prod_m.push(&piece, 2, RATE, next_piece).unwrap_or_else(|e| panic!("{e:?}"));
                next_piece += 20_000_000;
            }
            runner.tick();
            while let Ok(b) = bridge_rx.try_recv() {
                seen.push(b);
            }
        }
        let b = seen.last().unwrap_or_else(|| panic!("blocks came"));
        assert!((b.tracks[0][BLOCK] - 0.8).abs() < 1e-4, "main track: both sources, {}", b.tracks[0][BLOCK]);
        assert!(
            (b.tracks[crate::mix::VERTICAL_BUS][BLOCK] - 0.2).abs() < 1e-4,
            "vertical: the voice at half, {}",
            b.tracks[crate::mix::VERTICAL_BUS][BLOCK]
        );
        let now = clock.now_ns();
        let db = |v: f32| 20.0 * v.log10();
        assert!((voice.load_fresh(now).peak[0] - db(0.4)).abs() < 0.1);
        assert!((voice.load_vertical_fresh(now, false).peak[0] - db(0.2)).abs() < 0.1);
        assert!((voice.load_vertical_fresh(now, true).peak[0] - db(0.2)).abs() < 0.1);
        assert_eq!(music.load_vertical_fresh(now, false).peak[0], f32::NEG_INFINITY, "not in its scene");
        assert!((music.load_fresh(now).peak[0] - db(0.4)).abs() < 0.1, "but on the main track");
        for b in seen {
            let _ = recycle_tx.try_send(b);
        }
    }

    /// With no vertical mix made, `SetVerticalMeter` makes the audio thread take in the listed
    /// sound though it is not heard on air: its vertical meter reads it at the vertical fader, no
    /// vertical bus is built, and the main track and main meter never hear it.
    #[test]
    fn the_vertical_meter_list_reads_a_sound_the_main_mix_does_not_hear() {
        let t0 = 10_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            None,
            AudioFilter::effect_needs_plugin,
        );
        let send = |c: AudioCmd| cmd_tx.send(c).unwrap_or_else(|e| panic!("{e}"));
        let (main_only, tall_only) = (AtomicLevels::shared(), AtomicLevels::shared());
        // Source 2 has its headphone button on.
        let monitored = SourceSettings {
            vertical_volume: Some(0.5),
            monitoring: crate::mix::Monitoring::AndOutput,
            ..Default::default()
        };
        let (mut prod_a, cons_a) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        let (mut prod_b, cons_b) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        send(AudioCmd::EnsureSource { id: 1, levels: main_only.clone() });
        send(AudioCmd::EnsureSource { id: 2, levels: tall_only.clone() });
        send(AudioCmd::SetSettings { id: 2, settings: monitored, levels: tall_only.clone() });
        send(AudioCmd::AttachRing { id: 1, consumer: cons_a });
        send(AudioCmd::AttachRing { id: 2, consumer: cons_b });
        // Source 1 is on air; source 2 is only in the vertical scene.
        send(AudioCmd::SetHeard(Arc::from([1])));
        send(AudioCmd::SetVerticalMeter(Arc::from([2])));
        let piece = [0.4f32; 960 * 2];
        let mut next_piece = t0;
        let mut seen = Vec::new();
        for _ in 0..40 {
            while next_piece <= clock.now_ns() {
                prod_a.push(&piece, 2, RATE, next_piece).unwrap_or_else(|e| panic!("{e:?}"));
                prod_b.push(&piece, 2, RATE, next_piece).unwrap_or_else(|e| panic!("{e:?}"));
                next_piece += 20_000_000;
            }
            runner.tick();
            while let Ok(b) = bridge_rx.try_recv() {
                seen.push(b);
            }
        }
        let b = seen.last().unwrap_or_else(|| panic!("blocks came"));
        assert!((b.tracks[0][BLOCK] - 0.4).abs() < 1e-4, "main track: only the one on air, {}", b.tracks[0][BLOCK]);
        assert!(b.tracks[crate::mix::VERTICAL_BUS].iter().all(|v| *v == 0.0), "no vertical bus is built");
        assert!((b.monitor[BLOCK] - 0.4).abs() < 1e-4, "the headphones hear it: {}", b.monitor[BLOCK]);
        let now = clock.now_ns();
        let db = |v: f32| 20.0 * v.log10();
        assert!((tall_only.load_vertical_fresh(now, false).peak[0] - db(0.2)).abs() < 0.1, "read at half");
        assert_eq!(tall_only.load_fresh(now).peak[0], f32::NEG_INFINITY, "the main meter never hears it");
        assert!((main_only.load_fresh(now).peak[0] - db(0.4)).abs() < 0.1);
        assert_eq!(main_only.load_vertical_fresh(now, false).peak[0], f32::NEG_INFINITY, "not in its scene");
        for b in seen {
            let _ = recycle_tx.try_send(b);
        }
    }

    /// Gate: a 500 ms slow plugin constructor on `ferrocast-afx-bg` never stalls `AudioRunner`
    /// ticks; audio ticks complete in microseconds and attach the plugin once construction ends.
    /// Lets a blocked background builder finish when dropped (a test that fails before its own release
    /// would leave the thread blocked for good).
    struct ReleaseOnDrop(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let (lk, cv) = &*self.0;
            *lk.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
    }

    #[test]
    fn slow_plugin_ctor_does_not_stall_audio_ticks() {
        use std::sync::Condvar;

        #[derive(Debug)]
        struct SlowGainPlugin;
        impl SoundPlugin for SlowGainPlugin {
            fn process(&mut self, ch: [&mut [f32]; 2]) -> bool {
                let [l, r] = ch;
                for s in l.iter_mut().chain(r.iter_mut()) {
                    *s *= 0.25;
                }
                true
            }
        }

        fn test_needs_plugin(effect: AudioEffect, _rate: u32) -> bool {
            matches!(effect, AudioEffect::Plugin { slot: 77 })
        }

        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let allow_finish = Arc::new((Mutex::new(false), Condvar::new()));
        // If an assertion fails first, the blocked builder is let go as the test unwinds.
        let _release = ReleaseOnDrop(Arc::clone(&allow_finish));
        let started_bg = Arc::clone(&started);
        let allow_bg = Arc::clone(&allow_finish);

        let t0 = 5_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel(AFX_QUEUE);

        let afx_cmd = cmd_tx.clone();
        let afx_thread = std::thread::Builder::new()
            .name("test-afx-bg".into())
            .spawn(move || {
                run_afx_bg(afx_rx, afx_cmd, move |effect, _rate| {
                    if matches!(effect, AudioEffect::Plugin { slot: 77 }) {
                        {
                            let (lk, cv) = &*started_bg;
                            *lk.lock().unwrap_or_else(|e| e.into_inner()) = true;
                            cv.notify_all();
                        }
                        let (lk, cv) = &*allow_bg;
                        let mut ok = lk.lock().unwrap_or_else(|e| e.into_inner());
                        while !*ok {
                            ok = cv.wait(ok).unwrap_or_else(|e| e.into_inner());
                        }
                        Some(Box::new(SlowGainPlugin))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|e| panic!("{e}"));

        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            0,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            Some(afx_tx),
            test_needs_plugin,
        );

        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(2, RATE, 2, 1024);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetEffects { id: 1, effects: vec![AudioEffect::Plugin { slot: 77 }], levels: None })
            .unwrap_or_else(|e| panic!("{e}"));

        // Wait until the background builder has started and is blocked on `allow_finish`.
        runner.tick();
        let (lk, cv) = &*started;
        let guard = lk.lock().unwrap_or_else(|e| e.into_inner());
        let (started_guard, wait_res) =
            cv.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done).unwrap_or_else(|e| e.into_inner());
        assert!(!wait_res.timed_out() && *started_guard, "plugin builder never started");
        drop(started_guard);

        // Immediately tick 10 times while ctor is blocked off-thread: every tick must stay < 50 ms.
        let mut worst_tick = Duration::ZERO;
        let mut t = t0 + STEP_NS;
        for _ in 0..10 {
            prod.push(&[0.8f32; BLOCK * 2], 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            let s = Instant::now();
            runner.tick();
            worst_tick = worst_tick.max(s.elapsed());
            t += STEP_NS;
        }
        assert!(worst_tick < Duration::from_millis(50), "audio tick stalled on plugin ctor: {worst_tick:?}");
        // While building, dry audio passed through (~0.8).
        let mut initial_samples = Vec::new();
        while let Ok(b) = bridge_rx.try_recv() {
            initial_samples.extend(b.tracks[0].iter().copied());
        }
        assert!(initial_samples.iter().any(|v| (*v - 0.8).abs() < 1e-4), "passthrough while building");

        // Unblock background ctor and tick until AttachPlugins is processed and mixed.
        {
            let (lk, cv) = &*allow_finish;
            *lk.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut scaled = None;
        while Instant::now() < deadline {
            prod.push(&[0.8f32; BLOCK * 2], 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            runner.tick();
            t += STEP_NS;
            while let Ok(b) = bridge_rx.try_recv() {
                if (b.tracks[0][0] - 0.2).abs() < 1e-4 {
                    scaled = Some(b.tracks[0][0]);
                }
            }
            if scaled.is_some() {
                break;
            }
            std::thread::yield_now();
        }
        assert!(scaled.is_some(), "attached SlowGainPlugin should scale 0.8 -> 0.2 once background build completes");

        drop(runner);
        drop(cmd_tx);
        afx_thread.join().unwrap_or_else(|_| panic!("afx thread panicked"));
    }

    /// Reordering or dragging filter sliders while an off-thread plugin build is in flight keeps
    /// the build matched by `build_id` and retunes/attaches cleanly without spawning redundant builds.
    #[test]
    fn slider_drag_and_reorder_during_plugin_build_attaches_and_retunes() {
        use std::sync::Condvar;
        use std::sync::atomic::AtomicU32;

        #[derive(Debug)]
        struct RetunableDenoise(u32);
        impl SoundPlugin for RetunableDenoise {
            fn process(&mut self, ch: [&mut [f32]; 2]) -> bool {
                let scale = self.0 as f32 / 100.0;
                let [l, r] = ch;
                for s in l.iter_mut().chain(r.iter_mut()) {
                    *s *= scale;
                }
                true
            }
            fn retune(&mut self, effect: &AudioEffect) -> bool {
                if let AudioEffect::Denoise { strength } = effect {
                    self.0 = *strength;
                    true
                } else {
                    false
                }
            }
        }

        fn needs(effect: AudioEffect, rate: u32) -> bool {
            rate == 48_000 && matches!(effect, AudioEffect::Denoise { .. })
        }

        let builds = Arc::new(AtomicU32::new(0));
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let allow_finish = Arc::new((Mutex::new(false), Condvar::new()));
        // If an assertion fails first, the blocked builder is let go as the test unwinds.
        let _release = ReleaseOnDrop(Arc::clone(&allow_finish));
        let builds_bg = Arc::clone(&builds);
        let entered_bg = Arc::clone(&entered);
        let allow_bg = Arc::clone(&allow_finish);

        let t0 = 2_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel(AFX_QUEUE);
        let afx_cmd = cmd_tx.clone();
        let afx_thread = std::thread::Builder::new()
            .name("test-afx-retune".into())
            .spawn(move || {
                run_afx_bg(afx_rx, afx_cmd, move |effect, _rate| {
                    if let AudioEffect::Denoise { strength } = effect {
                        builds_bg.fetch_add(1, Ordering::SeqCst);
                        {
                            let (lk, cv) = &*entered_bg;
                            *lk.lock().unwrap_or_else(|e| e.into_inner()) = true;
                            cv.notify_all();
                        }
                        let (lk, cv) = &*allow_bg;
                        let mut ok = lk.lock().unwrap_or_else(|e| e.into_inner());
                        while !*ok {
                            ok = cv.wait(ok).unwrap_or_else(|e| e.into_inner());
                        }
                        Some(Box::new(RetunableDenoise(strength)))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|e| panic!("{e}"));

        let mut runner = AudioRunner::new(clock, RATE, 0, cmd_rx, recycle_rx, Some(bridge_tx), Some(afx_tx), needs);
        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(2, RATE, 2, 1024);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetEffects { id: 1, effects: vec![AudioEffect::Denoise { strength: 50 }], levels: None })
            .unwrap_or_else(|e| panic!("{e}"));
        runner.tick();

        // Wait until the initial Denoise(50) build is deterministically in flight.
        {
            let (lk, cv) = &*entered;
            let guard = lk.lock().unwrap_or_else(|e| e.into_inner());
            let (g, res) =
                cv.wait_timeout_while(guard, Duration::from_secs(5), |v| !*v).unwrap_or_else(|e| e.into_inner());
            assert!(!res.timed_out() && *g, "denoise builder never entered");
        }

        // Drag slider to 25 and reorder behind Gain while the build is still paused.
        cmd_tx
            .send(AudioCmd::SetEffects {
                id: 1,
                effects: vec![AudioEffect::Gain { db: 0.0 }, AudioEffect::Denoise { strength: 25 }],
                levels: None,
            })
            .unwrap_or_else(|e| panic!("{e}"));
        runner.tick();

        // Release the in-flight build and drive audio ticks until retuned output (0.2) arrives.
        {
            let (lk, cv) = &*allow_finish;
            *lk.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        let mut t = t0 + STEP_NS * 2;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut retuned = None;
        while Instant::now() < deadline {
            prod.push(&[0.8f32; BLOCK * 2], 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            runner.tick();
            t += STEP_NS;
            while let Ok(b) = bridge_rx.try_recv() {
                if (b.tracks[0][0] - 0.2).abs() < 1e-4 {
                    retuned = Some(b.tracks[0][0]);
                }
            }
            if retuned.is_some() {
                break;
            }
            std::thread::yield_now();
        }

        assert!(retuned.is_some(), "expected retuned block scaling 0.8 * 0.25 = 0.2");

        drop(runner);
        drop(cmd_tx);
        afx_thread.join().unwrap_or_else(|_| panic!("afx thread panicked"));
        // Counted after the worker has drained its queue: a second build queued by a regression
        // can't still be waiting there.
        assert_eq!(builds.load(Ordering::SeqCst), 1, "slider drag + reorder reused the in-flight build");
    }

    /// Master tap (`AttachMasterTap`) and source tap (`AttachTap`) both receive audio directly
    /// from `AudioRunner`.
    #[test]
    fn master_and_source_taps_receive_audio_from_audio_runner() {
        let t0 = 1_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let mut runner =
            AudioRunner::new(clock, RATE, 0, cmd_rx, recycle_rx, None, None, AudioFilter::effect_needs_plugin);

        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(1, RATE, 2, 1024);
        let src_tap_buf = Arc::new(Mutex::new(VecDeque::new()));
        let master_tap_buf = Arc::new(Mutex::new(VecDeque::new()));

        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachTap { id: 1, tap: Arc::downgrade(&src_tap_buf) }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachMasterTap(Arc::downgrade(&master_tap_buf))).unwrap_or_else(|e| panic!("{e}"));

        prod.push(&[0.5f32; BLOCK * 2], 2, RATE, t0).unwrap_or_else(|e| panic!("{e:?}"));
        runner.tick();
        runner.tick();

        let src_samples: Vec<f32> = src_tap_buf.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        let master_samples: Vec<f32> = master_tap_buf.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        assert_eq!(src_samples.len(), BLOCK);
        assert!(src_samples.iter().all(|v| (*v - 0.5).abs() < 1e-6));
        assert!(master_samples.len() >= BLOCK);
        assert!(master_samples.iter().any(|v| (*v - 0.5).abs() < 1e-6));
    }

    /// `FlushSource` empties both the SPSC ring and the mixer's queued sound immediately.
    #[test]
    fn flush_source_clears_ring_and_mixer_queue() {
        let t0 = 1_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let mut runner = AudioRunner::new(
            clock,
            RATE,
            0,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            None,
            AudioFilter::effect_needs_plugin,
        );

        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(1, RATE, 2, 1024);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));

        prod.push(&[0.9f32; BLOCK * 4], 2, RATE, t0).unwrap_or_else(|e| panic!("{e:?}"));
        runner.tick();
        while bridge_rx.try_recv().is_ok() {}
        cmd_tx.send(AudioCmd::FlushSource(1)).unwrap_or_else(|e| panic!("{e}"));
        runner.tick();

        let b = bridge_rx.try_recv().unwrap_or_else(|e| panic!("{e}"));
        assert!(b.tracks[0].iter().all(|v| *v == 0.0), "flushed source emitted silence");
    }

    /// Sidechain compression runs on `ferrocast-audio` via `AudioCmd::SetEffects`: source 2's
    /// signal keys source 1's compressor in topological order, and `AudioCmd::RemoveSource(2)`
    /// cleanly falls back to a silent key so source 1 recovers without crashing.
    #[test]
    fn sidechain_ducks_music_under_voice_and_recovers_on_remove() {
        let t0 = 4_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let mut runner = AudioRunner::new(
            clock,
            RATE,
            0,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            None,
            AudioFilter::effect_needs_plugin,
        );

        let music_levels = AtomicLevels::shared();
        let voice_levels = AtomicLevels::shared();
        let (mut music_prod, music_cons) = SpscAudioRing::for_seconds(2, RATE, 2, 1024);
        let (mut voice_prod, voice_cons) = SpscAudioRing::for_seconds(2, RATE, 2, 1024);

        // Music (id 1) goes to track 1; Voice (id 2) goes to track 2 (so track 1 isolates Music).
        cmd_tx
            .send(AudioCmd::SetSettings {
                id: 1,
                settings: SourceSettings { tracks: 0b01, ..Default::default() },
                levels: music_levels,
            })
            .unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetSettings {
                id: 2,
                settings: SourceSettings { tracks: 0b10, ..Default::default() },
                levels: voice_levels,
            })
            .unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: music_cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 2, consumer: voice_cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1, 2]))).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetEffects {
                id: 1,
                effects: vec![AudioEffect::Compressor {
                    ratio: 10.0,
                    threshold_db: -30.0,
                    attack_ms: 5.0,
                    release_ms: 20.0,
                    output_db: 0.0,
                    sidechain: Some(2),
                }],
                levels: None,
            })
            .unwrap_or_else(|e| panic!("{e}"));

        let music_pcm = [0.5f32; BLOCK * 2];
        let voice_pcm = [0.5f32; BLOCK * 2];
        let mut t = t0;
        let mut last_ducked = 0.0f32;
        for _ in 0..8 {
            music_prod.push(&music_pcm, 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            voice_prod.push(&voice_pcm, 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            runner.tick();
            while let Ok(b) = bridge_rx.try_recv() {
                last_ducked = b.tracks[0][BLOCK - 1].abs();
                let _ = recycle_tx.try_send(b);
            }
            t += STEP_NS;
        }
        assert!(last_ducked < 0.08, "music must duck deeply while voice keys it, got {last_ducked}");

        // Removing the key source switches to silence immediately; music recovers cleanly.
        cmd_tx.send(AudioCmd::RemoveSource(2)).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        let mut last_recovered = 0.0f32;
        for _ in 0..10 {
            music_prod.push(&music_pcm, 2, RATE, t).unwrap_or_else(|e| panic!("{e:?}"));
            runner.tick();
            while let Ok(b) = bridge_rx.try_recv() {
                last_recovered = b.tracks[0][BLOCK - 1].abs();
                let _ = recycle_tx.try_send(b);
            }
            t += STEP_NS;
        }
        assert!(
            (last_recovered - 0.5).abs() < 0.03,
            "music must recover to full level after key removal, got {last_recovered}"
        );
    }

    #[test]
    fn rev22_m2_full_afx_channel_never_loses_critical_jobs() {
        fn needs_slot_77(effect: AudioEffect, _rate: u32) -> bool {
            matches!(effect, AudioEffect::Plugin { slot: 77 })
        }

        let t0 = 6_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (bridge_tx, _bridge_rx) = mpsc::sync_channel(BRIDGE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel(AFX_QUEUE);

        let mut runner = AudioRunner::new(
            clock,
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            Some(bridge_tx),
            Some(afx_tx.clone()),
            needs_slot_77,
        );

        // Fill `afx_tx` completely so `try_send` fails with `Full` for every job.
        for _ in 0..AFX_QUEUE {
            afx_tx.try_send(AfxJob::DropHeard(Arc::from([]))).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // Trigger all 4 critical job kinds while `afx_tx` is completely full:
        // 1. Build (SetEffects needing plugin slot 77)
        let levels = AtomicLevels::shared();
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetEffects { id: 1, effects: vec![AudioEffect::Plugin { slot: 77 }], levels: None })
            .unwrap_or_else(|e| panic!("{e}"));
        // 2. MakeResampler (44.1 kHz ring)
        let (mut prod, cons) = SpscAudioRing::for_seconds(1, 44_100, 2, 441);
        cmd_tx.send(AudioCmd::AttachRing { id: 2, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1, 2]))).unwrap_or_else(|e| panic!("{e}"));
        prod.push(&[0.4f32; 441 * 2], 2, 44_100, t0).unwrap_or_else(|e| panic!("{e:?}"));
        // 3. MakeSpare (consume prefilled spares)
        for id in 10..15u64 {
            cmd_tx.send(AudioCmd::EnsureSource { id, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        }
        // 4. DropFeeder (SetMonitor replacing an existing Feeder)
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        {
            let mon1 = crate::monitor::TestMonitor::new(RATE, RATE, 2);
            let mon2 = crate::monitor::TestMonitor::new(RATE, RATE, 2);
            cmd_tx
                .send(AudioCmd::SetMonitor { feeder: Some(mon1.feeder), dev_id: Some("a".into()), epoch: 1 })
                .unwrap_or_else(|e| panic!("{e}"));
            cmd_tx
                .send(AudioCmd::SetMonitor { feeder: Some(mon2.feeder), dev_id: Some("b".into()), epoch: 2 })
                .unwrap_or_else(|e| panic!("{e}"));
        }

        // Tick multiple times while `afx_tx` remains full (must not block).
        for _ in 0..3 {
            runner.tick();
        }

        // Drain the channel over several ticks and collect every critical job emitted.
        let (mut saw_build, mut saw_resampler, mut saw_spare) = (0usize, 0usize, 0usize);
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        let mut saw_feeder = 0usize;
        for _ in 0..10 {
            while let Ok(job) = afx_rx.try_recv() {
                match job {
                    AfxJob::Build { id: 1, .. } => saw_build += 1,
                    AfxJob::MakeResampler { in_rate: 44_100, out_rate: RATE } => saw_resampler += 1,
                    AfxJob::MakeSpare { n, .. } if n > 0 => saw_spare += 1,
                    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
                    AfxJob::DropFeeder(_) => saw_feeder += 1,
                    _ => {}
                }
            }
            runner.tick();
        }
        assert_eq!(saw_build, 1, "Build job was lost when afx_tx was full");
        assert_eq!(saw_resampler, 1, "MakeResampler job was lost when afx_tx was full");
        assert!(saw_spare >= 1, "MakeSpare job was lost when afx_tx was full");
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        assert_eq!(saw_feeder, 1, "DropFeeder job was lost/dropped on RT thread when afx_tx was full");
    }

    #[test]
    fn rev22_m3_step_dispatches_ring_resampler_request_on_same_tick() {
        let t0 = 1_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel(AFX_QUEUE);
        let mut runner = AudioRunner::new(
            clock,
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            None,
            Some(afx_tx),
            AudioFilter::effect_needs_plugin,
        );
        let (mut prod, cons) = SpscAudioRing::for_seconds(1, 44_100, 2, 441);
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        prod.push(&[0.3f32; 441 * 2], 2, 44_100, t0).unwrap_or_else(|e| panic!("{e:?}"));

        runner.step();
        let mut found = false;
        while let Ok(job) = afx_rx.try_recv() {
            if matches!(job, AfxJob::MakeResampler { in_rate: 44_100, out_rate: RATE }) {
                found = true;
            }
        }
        assert!(found, "MakeResampler from drain_rings should dispatch on the same step, not one tick late");
    }

    #[test]
    fn rev22_m2_retry_overflow_evicts_droppable_jobs_not_critical_and_resampler_fail_unwedges() {
        fn needs_slot_77(effect: AudioEffect, _rate: u32) -> bool {
            matches!(effect, AudioEffect::Plugin { slot: 77 })
        }

        let t0 = 6_000_000_000u64;
        let clock = SimClock::at(t0);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let (afx_tx, afx_rx) = mpsc::sync_channel(AFX_QUEUE);
        let mut runner =
            AudioRunner::new(clock, RATE, 40_000_000, cmd_rx, recycle_rx, None, Some(afx_tx.clone()), needs_slot_77);

        // Fill both afx_tx (256) and afx_retry (128) with droppable DropHeard jobs, then send Build.
        for _ in 0..AFX_QUEUE {
            afx_tx.try_send(AfxJob::DropHeard(Arc::from([]))).unwrap_or_else(|e| panic!("{e:?}"));
        }
        for _ in 0..(AFX_RETRY_CAP + 20) {
            cmd_tx.send(AudioCmd::SetHeard(Arc::from([]))).unwrap_or_else(|e| panic!("{e}"));
        }
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: AtomicLevels::shared() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx
            .send(AudioCmd::SetEffects { id: 1, effects: vec![AudioEffect::Plugin { slot: 77 }], levels: None })
            .unwrap_or_else(|e| panic!("{e}"));
        runner.step();

        let mut saw_build = 0usize;
        for _ in 0..10 {
            while let Ok(job) = afx_rx.try_recv() {
                if matches!(job, AfxJob::Build { id: 1, .. }) {
                    saw_build += 1;
                }
            }
            runner.step();
        }
        assert_eq!(saw_build, 1, "critical Build must evict droppable DropHeard from afx_retry, never drop");

        // ResamplerFailed clears rs_pending and hold without looping.
        let (mut prod, cons) = SpscAudioRing::for_seconds(1, 44_100, 2, 441);
        cmd_tx.send(AudioCmd::AttachRing { id: 2, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([2]))).unwrap_or_else(|e| panic!("{e}"));
        prod.push(&[0.5f32; 441 * 2], 2, 44_100, t0).unwrap_or_else(|e| panic!("{e:?}"));
        runner.step();
        let mut asked = false;
        while let Ok(job) = afx_rx.try_recv() {
            if matches!(job, AfxJob::MakeResampler { in_rate: 44_100, out_rate: RATE }) {
                asked = true;
            }
        }
        assert!(asked, "heard 44.1 kHz ring must request MakeResampler");
        cmd_tx.send(AudioCmd::ResamplerFailed(44_100)).unwrap_or_else(|e| panic!("{e}"));
        runner.step();
        prod.push(&[0.5f32; 441 * 2], 2, 44_100, t0 + 10_000_000).unwrap_or_else(|e| panic!("{e:?}"));
        runner.step();
        let mut looped = false;
        while let Ok(job) = afx_rx.try_recv() {
            if matches!(job, AfxJob::MakeResampler { in_rate: 44_100, .. }) {
                looped = true;
            }
        }
        assert!(!looped, "failed rate must not re-loop MakeResampler requests");
    }

    /// A loud 440 Hz piece for source 1's ring, 20 ms long, starting at `at_ns`.
    fn loud_piece(prod: &mut crate::rt::AudioProducer, at_ns: u64, phase: &mut usize) {
        let mut pcm = [0.0f32; 960 * 2];
        for (i, f) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let v = ((*phase + i) as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * 0.5;
            f[0] = v;
            f[1] = v;
        }
        *phase += 960;
        prod.push(&pcm, 2, RATE, at_ns).unwrap_or_else(|e| panic!("{e:?}"));
    }

    /// A source whose sound stops (a device pulled out, an app closed) reads as silence once it
    /// has been quiet longer than the meter window, and real sound brings the levels straight back.
    #[test]
    fn a_source_whose_sound_stops_reads_silence_and_comes_back_with_the_sound() {
        let clock = SimClock::at(10_000_000_000);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            None,
            None,
            AudioFilter::effect_needs_plugin,
        );
        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));

        let (mut next_piece, mut phase) = (clock.now_ns(), 0usize);
        let mut sound_for = |runner: &mut AudioRunner<SimClock>, ticks: usize, from_now: bool| {
            if from_now {
                next_piece = clock.now_ns();
            }
            for _ in 0..ticks {
                while next_piece <= clock.now_ns() {
                    loud_piece(&mut prod, next_piece, &mut phase);
                    next_piece += 20_000_000;
                }
                runner.tick();
            }
        };
        sound_for(&mut runner, 30, false);
        let live = levels.load_fresh(clock.now_ns());
        assert!(live.peak[0] > -12.0 && live.rms[0] > -12.0, "real sound reads live: {live:?}");
        assert!(levels.load_fast_fresh(clock.now_ns()).peak[0] > -12.0);

        // The sound stops. Past the timeout the meters read silence: peak, magnitude and input.
        let timeout_ticks = (crate::rt::METER_FRESH_NS / STEP_NS) as usize + 2;
        for _ in 0..timeout_ticks {
            runner.tick();
        }
        for l in [levels.load_fresh(clock.now_ns()), levels.load_fast_fresh(clock.now_ns())] {
            assert_eq!(l, Levels::default(), "a source with no sound reads silence");
        }

        // The sound returns: live levels at once, no wait.
        sound_for(&mut runner, 8, true);
        assert!(levels.load_fresh(clock.now_ns()).peak[0] > -12.0, "back with the sound");
    }

    /// The mixing thread itself stops (stalled or gone): nothing refreshes the meters, so they
    /// read silence after the timeout rather than the last loud block, and recover when it runs.
    #[test]
    fn meters_nobody_refreshes_read_silence_after_the_timeout() {
        let clock = SimClock::at(10_000_000_000);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            None,
            None,
            AudioFilter::effect_needs_plugin,
        );
        let levels = AtomicLevels::shared();
        let (mut prod, cons) = SpscAudioRing::for_seconds(3, RATE, 2, 480);
        cmd_tx.send(AudioCmd::EnsureSource { id: 1, levels: levels.clone() }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::AttachRing { id: 1, consumer: cons }).unwrap_or_else(|e| panic!("{e}"));
        cmd_tx.send(AudioCmd::SetHeard(Arc::from([1]))).unwrap_or_else(|e| panic!("{e}"));
        let (mut next_piece, mut phase) = (clock.now_ns(), 0usize);
        for _ in 0..30 {
            while next_piece <= clock.now_ns() {
                loud_piece(&mut prod, next_piece, &mut phase);
                next_piece += 20_000_000;
            }
            runner.tick();
        }
        let now = clock.now_ns();
        assert!(levels.load_fresh(now).peak[0] > -12.0);
        assert!(levels.load_fresh(now + crate::rt::METER_FRESH_NS / 2).peak[0] > -12.0, "a short gap is not silence");
        let later = now + crate::rt::METER_FRESH_NS + 100_000_000;
        assert_eq!(levels.load_fresh(later), Levels::default());
        assert_eq!(levels.load_fast_fresh(later), Levels::default());
        // The raw read is what was last written, as before.
        assert!(levels.load().peak[0] > -12.0);
        runner.step();
        assert!(
            levels.load_fresh(clock.now_ns()).peak[0] > -12.0
                || levels.load_fresh(clock.now_ns()).peak[0].is_infinite()
        );
    }

    /// A meter the thread keeps for an id the mixer does not have shows silence, not the last
    /// values written for an earlier source of that id.
    #[test]
    fn a_meter_for_a_source_the_mixer_does_not_have_is_silent() {
        let clock = SimClock::at(10_000_000_000);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (_recycle_tx, recycle_rx) = mpsc::sync_channel(RECYCLE_CAP);
        let mut runner = AudioRunner::new(
            clock.clone(),
            RATE,
            40_000_000,
            cmd_rx,
            recycle_rx,
            None,
            None,
            AudioFilter::effect_needs_plugin,
        );
        let levels = AtomicLevels::shared();
        let loud = Levels { peak: [-3.0; 2], rms: [-9.0; 2], input_peak: [-3.0; 2], gated: false, speech: true };
        levels.store(&loud);
        levels.store_fast(&loud);
        cmd_tx
            .send(AudioCmd::SetEffects { id: 9, effects: Vec::new(), levels: Some(levels.clone()) })
            .unwrap_or_else(|e| panic!("{e}"));
        for _ in 0..5 {
            runner.tick();
        }
        assert_eq!(levels.load(), Levels::default());
        assert_eq!(levels.load_fast(), Levels::default());
    }
}
