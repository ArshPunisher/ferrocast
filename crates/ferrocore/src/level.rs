//! Sound that looks after itself: ducking (music quieter while you talk) and loudness (each
//! track steered to a target, as platforms measure it: ITU-R BS.1770 K-weighting, 3 s windows,
//! then a peak limiter).

/// Music quieter while the voices are heard.
#[derive(Debug, Clone, PartialEq)]
pub struct Ducking {
    /// The voices (mics) that duck, and the sounds (music) they duck.
    pub voices: Vec<u64>,
    pub music: Vec<u64>,
    /// How much quieter the music goes (dB, below 0).
    pub depth_db: f32,
    /// A voice above this (dBFS peak) counts as talking.
    pub threshold_db: f32,
}

impl Default for Ducking {
    fn default() -> Self {
        Ducking { voices: Vec::new(), music: Vec::new(), depth_db: -12.0, threshold_db: -40.0 }
    }
}

/// Ducking running: the music's gain now, and how long since a voice was heard.
#[derive(Debug, Clone)]
pub(crate) struct Ducker {
    pub cfg: Ducking,
    gain: f32,
    quiet_s: f32,
}

/// How quickly the music goes down, how long it waits after the last word, how quickly it comes back.
const DUCK_ATTACK_S: f32 = 0.08;
const DUCK_HOLD_S: f32 = 0.5;
const DUCK_RELEASE_S: f32 = 0.6;

impl Ducker {
    pub fn new(cfg: Ducking) -> Self {
        Ducker { cfg, gain: 1.0, quiet_s: DUCK_HOLD_S }
    }

    /// One block of `secs`: whether a voice is heard → the music's gain at its start and end.
    pub fn step(&mut self, talking: bool, secs: f32) -> (f32, f32) {
        let from = self.gain;
        self.quiet_s = if talking { 0.0 } else { (self.quiet_s + secs).min(DUCK_HOLD_S + 1.0) };
        let low = 10f32.powf(self.cfg.depth_db.min(0.0) / 20.0);
        let (want, take) = if self.quiet_s < DUCK_HOLD_S { (low, DUCK_ATTACK_S) } else { (1.0, DUCK_RELEASE_S) };
        // The whole way down (or up) in `take`, evenly: it arrives, no long tail.
        let step = (1.0 - low) * secs / take;
        self.gain += (want - self.gain).clamp(-step, step);
        (from, self.gain)
    }
}

/// A biquad, one channel.
#[derive(Debug, Clone, Copy, Default)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    z: [f64; 2],
}

/// Flushes tiny `f64` biquad decay tails well above IEEE 754 `f64` subnormal range (`2.2e-308`)
/// so silent audio tracks never incur x86 denormal stalls (M2-06).
#[inline]
fn flush_denormal_f64(x: f64) -> f64 {
    if x.abs() < 1e-30 { 0.0 } else { x }
}

/// Flushes tiny `f32` decay/input tails well above IEEE 754 `f32` subnormal range (`1.175e-38`)
/// so silent audio tracks never incur x86 denormal stalls (A-13).
#[inline]
fn flush_denormal_f32(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0.0 } else { x }
}

/// Sanitizes an incoming sample before K-weighting or gain multiplication: non-finite samples
/// become `0.0`, subnormals flush to `0.0`, and extreme upstream values clamp to `[-16.0, 16.0]`.
#[inline]
fn sanitize_sample(x: f32) -> f32 {
    if x.is_finite() { flush_denormal_f32(x).clamp(-16.0, 16.0) } else { 0.0 }
}

impl Biquad {
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }

    fn flush(&mut self) {
        self.z[0] = flush_denormal_f64(self.z[0]);
        self.z[1] = flush_denormal_f64(self.z[1]);
    }

    fn is_zero(&self) -> bool {
        self.z[0] == 0.0 && self.z[1] == 0.0
    }
}

/// BS.1770's K-weighting at `rate`: the head's shelf, then the RLB high-pass.
fn k_weighting(rate: f64) -> [Biquad; 2] {
    use std::f64::consts::PI;
    let (g, fc, q) = (3.999_843_853_973_347, 1_681.974_450_955_533, 0.707_175_236_955_419_6);
    let k = (PI * fc / rate).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.499_666_774_154_541_6);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad {
        b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        z: [0.0; 2],
    };
    let (fc, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
    let k = (PI * fc / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let rlb = Biquad { b: [1.0, -2.0, 1.0], a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0], z: [0.0; 2] };
    [shelf, rlb]
}

/// Number of 100 ms hops in a BS.1770 3 s short-term loudness window.
const SHORT_TERM_HOPS: usize = 30;
/// Taps per phase of the 4x oversampled true-peak FIR filter.
pub(crate) const TP_TAPS: usize = 12;

/// Fixed-capacity ring buffer for 3 s of 100 ms windows (zero heap allocations).
#[derive(Debug, Clone, Copy)]
struct WindowRing<T: Copy> {
    buf: [T; SHORT_TERM_HOPS],
    len: usize,
    head: usize,
}

impl<T: Copy> WindowRing<T> {
    fn new(fill: T) -> Self {
        Self { buf: [fill; SHORT_TERM_HOPS], len: 0, head: 0 }
    }

    fn push(&mut self, value: T) {
        if self.len < SHORT_TERM_HOPS {
            self.buf[self.len] = value;
            self.len += 1;
        } else {
            self.buf[self.head] = value;
            self.head = (self.head + 1) % SHORT_TERM_HOPS;
        }
    }

    fn slice(&self) -> &[T] {
        &self.buf[..self.len]
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn len(&self) -> usize {
        self.len
    }
}

/// Live broadcast loudness & true-peak reading on Track 1 (master bus).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LoudnessReading {
    /// BS.1770 short-term loudness over the last 3 s (LUFS), or `None` when silent.
    pub short_term_lufs: Option<f32>,
    /// 4x oversampled true peak over the last 3 s (dBTP), or `None` when silent.
    pub true_peak_db: Option<f32>,
    /// Active auto-master target (e.g. `-14.0` LUFS), or `None` when off.
    pub target_lufs: Option<f32>,
    /// Gain currently applied by auto-master (dB; `0.0` when off).
    pub gain_db: f32,
}

/// Below this (LUFS) it's silence: the gain holds rather than lifting the noise.
const GATE_LUFS: f64 = -50.0;
/// ITU-R BS.1770 absolute silence gate: readings below -70 LUFS / -70 dBTP report as silence.
const ABS_GATE_LUFS: f32 = -70.0;
const ABS_GATE_TP_DB: f32 = -70.0;
/// Smooth ramp duration when turning Auto-Master off (`None`), matching mixer's 8 ms de-click.
const GAIN_RAMP_S: f64 = 0.008;
/// The gain's range and how fast it may move (dB per second): slow enough not to pump.
const MAX_GAIN_DB: f64 = 12.0;
const GAIN_DB_PER_S: f64 = 1.5;
/// The limiter's ceiling (-1 dBFS) and its release.
const CEILING: f32 = 0.891;
const LIMIT_RELEASE_S: f32 = 0.08;

/// One track steered to a loudness, then 4x true-peak limited.
#[derive(Debug, Clone)]
pub(crate) struct Loudness {
    target: Option<f64>,
    rate: f64,
    k: [[Biquad; 2]; 2],
    /// Mean squares of the last 3 s, 100 ms at a time.
    windows: WindowRing<f64>,
    acc: f64,
    acc_n: usize,
    gain_db: f64,
    limit: f32,
    tp_hist: [[f32; TP_TAPS]; 2],
    off_rem: usize,
    settled: bool,
}

impl Loudness {
    #[cfg(test)]
    pub fn new(target_lufs: f32, rate: u32) -> Self {
        let k = k_weighting(f64::from(rate));
        let target = (target_lufs.is_finite()).then(|| f64::from(target_lufs.clamp(-30.0, -8.0)));
        Loudness {
            target,
            rate: f64::from(rate),
            k: [k, k],
            windows: WindowRing::new(0.0),
            acc: 0.0,
            acc_n: 0,
            gain_db: 0.0,
            limit: 1.0,
            tp_hist: [[0.0; TP_TAPS]; 2],
            off_rem: 0,
            settled: target.is_none(),
        }
    }

    pub fn new_off(rate: u32) -> Self {
        let k = k_weighting(f64::from(rate));
        Loudness {
            target: None,
            rate: f64::from(rate),
            k: [k, k],
            windows: WindowRing::new(0.0),
            acc: 0.0,
            acc_n: 0,
            gain_db: 0.0,
            limit: 1.0,
            tp_hist: [[0.0; TP_TAPS]; 2],
            off_rem: 0,
            settled: true,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.target.is_some() || !self.settled
    }

    fn reset_state(&mut self) {
        let k = k_weighting(self.rate);
        self.k = [k, k];
        self.windows = WindowRing::new(0.0);
        self.acc = 0.0;
        self.acc_n = 0;
        self.gain_db = 0.0;
        self.limit = 1.0;
        self.tp_hist = [[0.0; TP_TAPS]; 2];
        self.off_rem = 0;
    }

    /// Updates target loudness in-place without allocating or clearing K-weighting / gain state.
    /// Turning off (`None`) arms a smooth `GAIN_RAMP_S` ramp back to `0.0 dB` with zero click.
    pub fn set_target(&mut self, target_lufs: Option<f32>) {
        match target_lufs.filter(|t| t.is_finite()).map(|t| t.clamp(-30.0, -8.0)) {
            Some(t) => {
                self.target = Some(f64::from(t));
                self.off_rem = 0;
                self.settled = false;
            }
            None => {
                if self.target.is_some() {
                    self.target = None;
                    if self.gain_db == 0.0 && (1.0 - self.limit).abs() < 1e-6 {
                        self.reset_state();
                        self.settled = true;
                    } else {
                        self.off_rem = (self.rate * GAIN_RAMP_S).round().max(1.0) as usize;
                        self.settled = false;
                    }
                }
            }
        }
    }

    /// The short-term loudness now (LUFS), from what came in before the gain.
    pub fn lufs(&self) -> Option<f64> {
        if self.windows.is_empty() {
            return None;
        }
        let ms = self.windows.slice().iter().sum::<f64>() / self.windows.len() as f64;
        (ms > 0.0 && ms.is_finite()).then(|| -0.691 + 10.0 * ms.log10())
    }

    /// The gain it applies now (dB).
    pub(crate) fn gain_db(&self) -> f64 {
        self.gain_db
    }

    fn drain_tp_hist(&mut self, frames: usize) {
        if frames >= TP_TAPS {
            self.tp_hist = [[0.0; TP_TAPS]; 2];
        } else {
            for h in &mut self.tp_hist {
                h.rotate_left(frames);
                h[TP_TAPS - frames..].fill(0.0);
            }
        }
    }

    /// One interleaved stereo block, in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        if self.target.is_none() && self.settled {
            return;
        }
        let hop = (self.rate * 0.1).max(1.0) as usize;
        let frames = buf.len() / 2;
        let silent = buf.iter().all(|&s| s == 0.0);
        let secs = frames as f64 / self.rate;

        if let Some(target) = self.target {
            let biquads_zero = self.k.iter().flatten().all(Biquad::is_zero);
            if silent && biquads_zero {
                // Fast path for silent/unused tracks (tracks 2–6 when empty): advance window counts
                // identically without running 4 f64 biquads per frame.
                let mut rem = frames;
                while rem > 0 {
                    let take = (hop - self.acc_n).min(rem);
                    self.acc_n += take;
                    rem -= take;
                    if self.acc_n == hop {
                        self.windows.push(self.acc / hop as f64);
                        self.acc = 0.0;
                        self.acc_n = 0;
                    }
                }
            } else {
                for f in buf.as_chunks::<2>().0 {
                    let mut sum = 0.0;
                    for (c, x) in f.iter().enumerate() {
                        let s = sanitize_sample(*x);
                        let y = self.k[c].iter_mut().fold(f64::from(s), |v, b| b.run(v));
                        sum += y * y;
                    }
                    self.acc += sum;
                    self.acc_n += 1;
                    if self.acc_n == hop {
                        self.windows.push(self.acc / hop as f64);
                        self.acc = 0.0;
                        self.acc_n = 0;
                    }
                }
                for ch in &mut self.k {
                    for b in ch {
                        b.flush();
                    }
                }
                self.acc = flush_denormal_f64(self.acc);
            }
            if let Some(l) = self.lufs().filter(|l| *l > GATE_LUFS) {
                let want = (target - l).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
                let step = GAIN_DB_PER_S * secs;
                self.gain_db += (want - self.gain_db).clamp(-step, step);
            }
        }

        if silent {
            if self.target.is_none() {
                self.off_rem = self.off_rem.saturating_sub(frames);
                if self.off_rem == 0 {
                    self.gain_db = 0.0;
                }
            }
            self.drain_tp_hist(frames);
            if self.limit < 1.0 {
                let decay = (-secs as f32 / LIMIT_RELEASE_S).exp();
                self.limit = 1.0 - (1.0 - self.limit) * decay;
                if (1.0 - self.limit).abs() < 1e-6 {
                    self.limit = 1.0;
                }
            }
            if self.target.is_none() && self.off_rem == 0 && self.gain_db == 0.0 && (1.0 - self.limit).abs() < 1e-6 {
                self.reset_state();
                self.settled = true;
            }
            return;
        }

        let tp_phases = crate::mix::tp_phases();
        let release = 1.0 - (-1.0 / (LIMIT_RELEASE_S * self.rate as f32)).exp();
        for i in 0..frames {
            let (in_l, in_r) = (sanitize_sample(buf[i * 2]), sanitize_sample(buf[i * 2 + 1]));
            if self.target.is_none() && self.off_rem > 0 {
                self.gain_db += (0.0 - self.gain_db) / self.off_rem as f64;
                self.limit += (1.0 - self.limit) / self.off_rem as f32;
                self.off_rem -= 1;
                if self.off_rem == 0 {
                    self.gain_db = 0.0;
                    self.limit = 1.0;
                }
            }
            let g = 10f32.powf(self.gain_db as f32 / 20.0);
            let (l, r) = (in_l * g, in_r * g);

            for (c, s) in [l, r].into_iter().enumerate() {
                let h = &mut self.tp_hist[c];
                h.rotate_left(1);
                h[TP_TAPS - 1] = flush_denormal_f32(s);
            }

            let mut peak = l.abs().max(r.abs());
            for (c, h) in self.tp_hist.iter().enumerate() {
                for ph in tp_phases {
                    let at: f32 = ph.iter().zip(h.iter()).map(|(a, b)| a * b).sum();
                    peak = peak.max(at.abs());
                }
                let mut win = [0.0f32; TP_TAPS];
                win[..6].copy_from_slice(&h[6..12]);
                for k in 1..=6 {
                    if i + k < frames {
                        let fut = sanitize_sample(buf[(i + k) * 2 + c]) * g;
                        win[5 + k] = flush_denormal_f32(fut);
                    }
                }
                for ph in tp_phases {
                    let at: f32 = ph.iter().zip(win.iter()).map(|(a, b)| a * b).sum();
                    peak = peak.max(at.abs());
                }
            }

            // Down at once to fit under the 4x true-peak ceiling, back up gently.
            // When disabling Auto-Master, ramp the limiter smoothly to unity bypass instead of re-limiting.
            let need = if self.target.is_none() {
                1.0
            } else if !peak.is_finite() {
                0.0
            } else if peak * self.limit > CEILING {
                CEILING / peak
            } else {
                1.0
            };
            self.limit = if need < self.limit { need } else { self.limit + (need - self.limit) * release };
            if !self.limit.is_finite() {
                self.limit = 1.0;
            }
            buf[i * 2] = crate::mix::clip(l * self.limit);
            buf[i * 2 + 1] = crate::mix::clip(r * self.limit);
        }
        if (1.0 - self.limit).abs() < 1e-6 {
            self.limit = 1.0;
        }
        if self.target.is_none() && self.off_rem == 0 && self.gain_db == 0.0 && (1.0 - self.limit).abs() < 1e-6 {
            self.reset_state();
            self.settled = true;
        }
    }

    #[cfg(test)]
    fn has_subnormal(&self) -> bool {
        self.k.iter().flatten().any(|b| b.z[0].is_subnormal() || b.z[1].is_subnormal())
            || self.acc.is_subnormal()
            || self.gain_db.is_subnormal()
            || self.limit.is_subnormal()
            || self.windows.slice().iter().any(|w| w.is_subnormal())
            || self.tp_hist.iter().flatten().any(|s| s.is_subnormal())
    }
}

/// Passive, zero-allocation BS.1770 short-term loudness + 4x true-peak meter for Track 1.
#[derive(Debug, Clone)]
pub(crate) struct LoudnessMeter {
    rate: f64,
    k: [[Biquad; 2]; 2],
    windows: WindowRing<f64>,
    acc: f64,
    acc_n: usize,
    tp_hist: [[f32; TP_TAPS]; 2],
    tp_windows: WindowRing<f32>,
    tp_acc: f32,
}

impl LoudnessMeter {
    pub fn new(rate: u32) -> Self {
        let k = k_weighting(f64::from(rate));
        Self {
            rate: f64::from(rate),
            k: [k, k],
            windows: WindowRing::new(0.0),
            acc: 0.0,
            acc_n: 0,
            tp_hist: [[0.0; TP_TAPS]; 2],
            tp_windows: WindowRing::new(0.0),
            tp_acc: 0.0,
        }
    }

    pub fn lufs(&self) -> Option<f32> {
        if self.windows.is_empty() {
            return None;
        }
        let ms = self.windows.slice().iter().sum::<f64>() / self.windows.len() as f64;
        if !(ms > 0.0 && ms.is_finite()) {
            return None;
        }
        let lufs = (-0.691 + 10.0 * ms.log10()) as f32;
        (lufs.is_finite() && lufs >= ABS_GATE_LUFS).then_some(lufs)
    }

    pub fn true_peak_db(&self) -> Option<f32> {
        let peak = self.tp_windows.slice().iter().copied().fold(self.tp_acc, f32::max);
        if !(peak > 0.0 && peak.is_finite()) {
            return None;
        }
        let db = 20.0 * peak.log10();
        (db.is_finite() && db >= ABS_GATE_TP_DB).then_some(db)
    }

    pub fn process(&mut self, buf: &[f32], tp_phases: &[[f32; TP_TAPS]; 4]) {
        let hop = (self.rate * 0.1).max(1.0) as usize;
        let frames = buf.len() / 2;
        let silent = buf.iter().all(|&s| s == 0.0);
        let biquads_zero = self.k.iter().flatten().all(Biquad::is_zero);
        let tp_zero = self.tp_hist.iter().flatten().all(|&s| s == 0.0);
        if silent && biquads_zero && tp_zero {
            let mut rem = frames;
            while rem > 0 {
                let take = (hop - self.acc_n).min(rem);
                self.acc_n += take;
                rem -= take;
                if self.acc_n == hop {
                    self.windows.push(self.acc / hop as f64);
                    self.tp_windows.push(flush_denormal_f32(self.tp_acc));
                    self.acc = 0.0;
                    self.tp_acc = 0.0;
                    self.acc_n = 0;
                }
            }
            return;
        }

        for f in buf.as_chunks::<2>().0 {
            let mut sum = 0.0;
            for (c, x) in f.iter().enumerate() {
                let sample = if x.is_finite() { flush_denormal_f32(*x) } else { 0.0 };
                let y = self.k[c].iter_mut().fold(f64::from(sample), |v, b| b.run(v));
                sum += y * y;

                let h = &mut self.tp_hist[c];
                h.rotate_left(1);
                h[TP_TAPS - 1] = sample;
                self.tp_acc = self.tp_acc.max(sample.abs());
                for ph in tp_phases {
                    let at: f32 = ph.iter().zip(h.iter()).map(|(a, b)| a * b).sum();
                    self.tp_acc = self.tp_acc.max(at.abs());
                }
            }
            self.tp_acc = flush_denormal_f32(self.tp_acc);
            self.acc += sum;
            self.acc_n += 1;
            if self.acc_n == hop {
                self.windows.push(self.acc / hop as f64);
                self.tp_windows.push(flush_denormal_f32(self.tp_acc));
                self.acc = 0.0;
                self.tp_acc = 0.0;
                self.acc_n = 0;
            }
        }
        for ch in &mut self.k {
            for b in ch {
                b.flush();
            }
        }
        self.acc = flush_denormal_f64(self.acc);
        self.tp_acc = flush_denormal_f32(self.tp_acc);
    }

    #[cfg(test)]
    fn has_subnormal(&self) -> bool {
        self.k.iter().flatten().any(|b| b.z[0].is_subnormal() || b.z[1].is_subnormal())
            || self.acc.is_subnormal()
            || self.tp_acc.is_subnormal()
            || self.windows.slice().iter().any(|w| w.is_subnormal())
            || self.tp_windows.slice().iter().any(|p| p.is_subnormal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn tone(amp: f32, secs: f32) -> Vec<f32> {
        (0..(RATE as f32 * secs) as usize)
            .flat_map(|i| {
                let v = (i as f32 * 997.0 * std::f32::consts::TAU / RATE as f32).sin() * amp;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn loudness_is_measured_as_bs1770_says() {
        // A 997 Hz tone at 0.1 in both channels reads -20 LUFS.
        let mut l = Loudness::new(-20.0, RATE);
        for block in tone(0.1, 3.0).chunks(2048) {
            let mut b = block.to_vec();
            l.process(&mut b);
        }
        let lufs = l.lufs().unwrap();
        assert!((lufs + 20.0).abs() < 0.3, "{lufs}");
    }

    #[test]
    fn a_quiet_track_is_brought_up_to_the_target_and_peaks_stay_under() {
        let mut l = Loudness::new(-14.0, RATE);
        let mut out = Vec::new();
        for block in tone(0.05, 12.0).chunks(2048) {
            let mut b = block.to_vec();
            l.process(&mut b);
            out = b;
        }
        // -26 LUFS in: up 12 dB (its most), slowly; peaks never over -1 dBFS.
        assert!((l.gain_db() - 12.0).abs() < 0.5, "{}", l.gain_db());
        assert!(out.iter().all(|v| v.abs() <= CEILING + 1e-4));
        // A loud one comes down instead.
        let mut l = Loudness::new(-14.0, RATE);
        for block in tone(0.9, 6.0).chunks(2048) {
            let mut b = block.to_vec();
            l.process(&mut b);
            assert!(b.iter().all(|v| v.abs() <= CEILING + 1e-4));
        }
        assert!(l.gain_db() < -5.0, "{}", l.gain_db());
        // Silence doesn't lift the noise.
        let mut l = Loudness::new(-14.0, RATE);
        let mut quiet = vec![0.0001f32; 96_000];
        l.process(&mut quiet);
        assert_eq!(l.gain_db(), 0.0);
    }

    #[test]
    fn music_ducks_while_talking_and_comes_back_after() {
        let mut d = Ducker::new(Ducking::default());
        let block = 1024.0 / RATE as f32;
        let mut g = 1.0;
        for _ in 0..20 {
            g = d.step(true, block).1;
        }
        assert!((g - 0.251).abs() < 0.02, "down 12 dB: {g}");
        // Still down just after the last word.
        for _ in 0..10 {
            g = d.step(false, block).1;
        }
        assert!(g < 0.3, "held: {g}");
        for _ in 0..100 {
            g = d.step(false, block).1;
        }
        assert!(g > 0.95, "back: {g}");
    }

    /// Loudness K-weighting biquads never decay into `f64` subnormals during extended silence,
    /// and the silent-track fast path still drains the 3 s loudness window cleanly (M2-06).
    #[test]
    fn loudness_never_enters_subnormal_state_on_silence() {
        let mut l = Loudness::new(-14.0, RATE);
        let mut imp = vec![0.0f32; 2048];
        imp[0] = 0.95;
        imp[1] = -0.95;
        l.process(&mut imp);
        let mut zero = vec![0.0f32; 2048];
        for _ in 0..500 {
            zero.fill(0.0);
            l.process(&mut zero);
            assert!(!l.has_subnormal(), "Loudness entered subnormal state during silence");
            assert!(zero.iter().all(|v| *v == 0.0), "silent block stays silent");
        }
        // After ~10 s of silence, K-weighted windows have drained to silence (no phantom LUFS).
        assert!(l.lufs().is_none(), "3 s window drained to silence: {:?}", l.lufs());
    }

    #[test]
    fn ducker_quiet_accumulator_stays_bounded_after_8_hours() {
        let mut d = Ducker::new(Ducking::default());
        let block = 1024.0 / RATE as f32;
        // 8 hours of quiet music: ~1.35M blocks.
        for _ in 0..1_350_000 {
            let _ = d.step(false, block);
        }
        assert!(d.quiet_s <= DUCK_HOLD_S + 1.01, "quiet_s stayed bounded: {}", d.quiet_s);
        // Voice returns: immediately ducks again.
        let (_, g) = d.step(true, block);
        assert!(g < 1.0, "ducker still responds immediately after 8 h: {g}");
    }

    #[test]
    fn passive_loudness_meter_measures_lufs_and_true_peak_without_gain_change() {
        let phases = [[0.0f32; TP_TAPS]; 4];
        let mut meter = LoudnessMeter::new(RATE);
        for block in tone(0.1, 3.0).chunks(2048) {
            meter.process(block, &phases);
        }
        let lufs = meter.lufs().unwrap();
        let tp = meter.true_peak_db().unwrap();
        assert!((lufs + 20.0).abs() < 0.3, "expected ~-20 LUFS, got {lufs}");
        assert!((tp + 20.0).abs() < 0.3, "expected ~-20 dBTP, got {tp}");

        // Over >30 hops (wraparound of WindowRing) + extended silence drains cleanly without subnormals.
        let zero = vec![0.0f32; 2048];
        for _ in 0..400 {
            meter.process(&zero, &phases);
            assert!(!meter.has_subnormal(), "LoudnessMeter entered subnormal state during silence");
        }
        assert!(meter.lufs().is_none(), "3 s window should drain to None: {:?}", meter.lufs());
        assert!(
            meter.true_peak_db().is_none(),
            "3 s true peak window should drain to None: {:?}",
            meter.true_peak_db()
        );
    }

    #[test]
    fn loudness_meter_applies_bs1770_silence_gate_and_flushes_subnormals() {
        let phases = crate::mix::tp_phases();
        let mut meter = LoudnessMeter::new(RATE);

        // Idle noise at -80 dBFS (~1e-4) is below the -70 LUFS / -70 dBTP BS.1770 absolute gate.
        for block in tone(1e-4, 3.2).chunks(2048) {
            meter.process(block, phases);
        }
        assert!(meter.lufs().is_none(), "below -70 LUFS must gate to None: {:?}", meter.lufs());
        assert!(meter.true_peak_db().is_none(), "below -70 dBTP must gate to None: {:?}", meter.true_peak_db());

        // Subnormal inputs never leave subnormal state in tp_acc, tp_windows, or biquads.
        let sub = vec![1e-40_f32; 2048];
        meter.process(&sub, phases);
        assert!(!meter.has_subnormal());
        assert!(meter.lufs().is_none());
        assert!(meter.true_peak_db().is_none());
    }

    #[test]
    fn loudness_limiter_catches_4x_intersample_overshoots_and_survives_extreme_samples() {
        let phases = crate::mix::tp_phases();
        let mut l = Loudness::new(-14.0, RATE);
        let mut meter = LoudnessMeter::new(RATE);

        // 12 kHz signal at 48 kHz with samples ±0.85 (< 0.891 sample ceiling) has 4x true peak ~1.20 (+1.6 dBTP).
        let mut intersample = Vec::with_capacity(48_000 * 2);
        for i in 0..48_000 {
            let v = if (i / 2) % 2 == 0 { 0.85 } else { -0.85 };
            intersample.push(v);
            intersample.push(v);
        }
        for block in intersample.chunks_mut(2048) {
            l.process(block);
            meter.process(block, phases);
        }
        let tp = meter.true_peak_db().expect("true peak measured");
        assert!(tp <= -0.9, "4x true-peak limiter must hold intersample peaks <= -0.9 dBTP, got {tp}");

        // Extreme consecutive samples (1e38) & NaN/Inf must not poison gain_db or limit via Inf*0=NaN.
        let mut extreme = vec![1e38_f32; 2048];
        extreme[2] = f32::NAN;
        extreme[3] = f32::INFINITY;
        extreme[4] = f32::NEG_INFINITY;
        l.process(&mut extreme);
        assert!(extreme.iter().all(|s| s.is_finite()));

        let mut follow = tone(0.1, 0.2);
        l.process(&mut follow);
        assert!(follow.iter().all(|s| s.is_finite()));
        assert!(l.gain_db().is_finite());
        assert!(l.limit.is_finite());
    }

    #[test]
    fn loudness_target_update_preserves_state_and_off_ramps_smoothly() {
        let mut l = Loudness::new(-14.0, RATE);
        for block in tone(0.05, 6.0).chunks(2048) {
            let mut b = block.to_vec();
            l.process(&mut b);
        }
        let prev_gain = l.gain_db();
        assert!(prev_gain > 5.0, "expected positive gain: {prev_gain}");

        // Switching target between two Some values preserves K-weighting & gain_db.
        l.set_target(Some(-16.0));
        assert!((l.gain_db() - prev_gain).abs() < 1e-9);

        // Turning off ramps gain_db smoothly over 8 ms (at 48 kHz, 384 frames), not in 1 step.
        l.set_target(None);
        assert!(l.is_active());
        let mut half_ramp = vec![0.1f32; 192 * 2];
        l.process(&mut half_ramp);
        assert!(l.gain_db() > 0.5 && l.gain_db() < prev_gain, "mid-ramp gain: {}", l.gain_db());

        let mut rest_ramp = vec![0.1f32; 1024 * 2];
        l.process(&mut rest_ramp);
        assert_eq!(l.gain_db(), 0.0);
        assert!(!l.is_active());

        // Hot input (> CEILING) after disabling must ramp the limiter back to unity bypass and settle.
        let mut hot_on = Loudness::new(-14.0, RATE);
        let mut block = vec![1.0f32; 2048 * 2];
        hot_on.process(&mut block);
        assert!(hot_on.limit < 0.95, "limiter should engage on 1.0 input: {}", hot_on.limit);
        hot_on.set_target(None);
        let mut ramp_block = vec![1.0f32; 2048 * 2];
        hot_on.process(&mut ramp_block);
        assert_eq!(hot_on.limit, 1.0);
        assert!(!hot_on.is_active());
        assert!((ramp_block[ramp_block.len() - 1] - 1.0).abs() < 1e-6);
    }
}
