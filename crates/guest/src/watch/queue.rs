use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use str0m::bwe::Bitrate;
use str0m::media::{Frequency, MediaTime};

use super::sdp::{INITIAL_BITRATE_KBPS, MAX_BITRATE_KBPS, MIN_BITRATE_KBPS};

/// Maximum buffered video frames waiting to enter str0m (~0.5 s at 30 fps).
pub(crate) const MAX_VIDEO_QUEUE: usize = 16;
/// Maximum buffered video bytes waiting to enter str0m.
const MAX_VIDEO_BYTES: usize = 4 * 1024 * 1024;
/// Maximum real-time age of the oldest queued video frame before dropping to the next keyframe.
const MAX_VIDEO_QUEUE_AGE: Duration = Duration::from_millis(750);

/// Short bounded queue for outgoing Opus packets (~320 ms at 20 ms/packet).
pub(crate) const MAX_AUDIO_QUEUE: usize = 16;
/// Maximum buffered Opus bytes.
const MAX_AUDIO_BYTES: usize = 64 * 1024;
/// Maximum single Opus packet accepted (`RFC 6716` frames are <= ~1275 B, allow multi-frame packets).
pub(crate) const MAX_AUDIO_PACKET_BYTES: usize = 8 * 1024;

/// Gap larger than this in capture time or wall time resets audio pacing so pauses never burst.
const AUDIO_PAUSE_THRESHOLD: Duration = Duration::from_millis(200);

/// Shared timeline base offset so minor capture-time skew between audio and video at startup
/// stays non-negative without wrapping RTP timestamps.
const BASE_MEDIA_OFFSET: Duration = Duration::from_secs(10);

/// Minimum interval between keyframe requests delivered to the encoder.
const KEYFRAME_MIN_INTERVAL_MS: u64 = 1000;

/// Maximum upward ramp rate for the video target bitrate (kbps per second).
const MAX_BITRATE_RAMP_UP_KBPS_PER_SEC: f64 = 150.0;

#[derive(Debug, Clone)]
pub(crate) struct QueuedVideo {
    pub(crate) data: Arc<[u8]>,
    pub(crate) capture: Instant,
    pub(crate) key: bool,
    enqueued_at: Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedAudio {
    pub(crate) data: Arc<[u8]>,
    pub(crate) capture: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoPushOutcome {
    Queued,
    Discarded,
    Dropped { count: u64, ask_keyframe: bool },
}

#[derive(Debug)]
pub(crate) enum AudioPop {
    Empty,
    WaitUntil,
    Ready { data: Arc<[u8]>, capture: Instant, rtp_time: MediaTime },
}

#[derive(Debug, Default)]
struct SharedClock {
    origin: Option<Instant>,
    last_video_ticks: Option<u64>,
    last_audio_ticks: Option<u64>,
}

impl SharedClock {
    fn video_time(&mut self, capture: Instant) -> MediaTime {
        let ticks = self.ticks_for(capture, Frequency::NINETY_KHZ.get(), true);
        MediaTime::new(ticks, Frequency::NINETY_KHZ)
    }

    fn audio_time(&mut self, capture: Instant) -> MediaTime {
        let ticks = self.ticks_for(capture, Frequency::FORTY_EIGHT_KHZ.get(), false);
        MediaTime::new(ticks, Frequency::FORTY_EIGHT_KHZ)
    }

    fn ticks_for(&mut self, capture: Instant, freq_hz: u32, is_video: bool) -> u64 {
        let origin = *self.origin.get_or_insert(capture);
        let delta_nanos: i128 = if capture >= origin {
            i128::try_from(capture.duration_since(origin).as_nanos()).unwrap_or(i128::MAX / 2)
        } else {
            -i128::try_from(origin.duration_since(capture).as_nanos()).unwrap_or(i128::MAX / 2)
        };
        let shifted_nanos = (BASE_MEDIA_OFFSET.as_nanos() as i128).saturating_add(delta_nanos).max(0) as u128;
        let ticks = (shifted_nanos.saturating_mul(u128::from(freq_hz)) + 500_000_000) / 1_000_000_000;
        let mut ticks_u64 = u64::try_from(ticks).unwrap_or(u64::MAX);

        let last = if is_video { &mut self.last_video_ticks } else { &mut self.last_audio_ticks };
        if let Some(prev) = *last
            && ticks_u64 <= prev
        {
            ticks_u64 = prev.saturating_add(1);
        }
        *last = Some(ticks_u64);
        ticks_u64
    }
}

#[derive(Debug)]
pub(crate) struct MediaQueues {
    video: VecDeque<QueuedVideo>,
    video_bytes: usize,
    audio: VecDeque<QueuedAudio>,
    audio_bytes: usize,
    awaiting_keyframe: bool,
    blank: bool,
    clock: SharedClock,
    audio_pace: Option<(Instant, Instant)>,
    last_audio_capture: Option<Instant>,
}

impl Default for MediaQueues {
    fn default() -> Self {
        Self {
            video: VecDeque::with_capacity(MAX_VIDEO_QUEUE),
            video_bytes: 0,
            audio: VecDeque::with_capacity(MAX_AUDIO_QUEUE),
            audio_bytes: 0,
            awaiting_keyframe: true,
            blank: false,
            clock: SharedClock::default(),
            audio_pace: None,
            last_audio_capture: None,
        }
    }
}

impl MediaQueues {
    pub(crate) fn set_blank(&mut self, blanked: bool) {
        self.blank = blanked;
        self.awaiting_keyframe = true;
        self.audio_pace = None;
        self.last_audio_capture = None;
        if blanked {
            self.video.clear();
            self.video_bytes = 0;
            self.audio.clear();
            self.audio_bytes = 0;
        }
    }

    pub(crate) fn reset_audio_pace(&mut self) {
        self.audio_pace = None;
        self.last_audio_capture = None;
    }

    pub(crate) fn is_blank_or_awaiting_non_key(&self, key: bool) -> bool {
        self.blank || (self.awaiting_keyframe && !key)
    }

    pub(crate) fn push_video(
        &mut self,
        data: Arc<[u8]>,
        capture: Instant,
        key: bool,
        now: Instant,
    ) -> VideoPushOutcome {
        if self.blank {
            return VideoPushOutcome::Discarded;
        }
        if self.awaiting_keyframe && !key {
            return VideoPushOutcome::Discarded;
        }

        let too_many = self.video.len() >= MAX_VIDEO_QUEUE;
        let too_large = !self.video.is_empty() && self.video_bytes.saturating_add(data.len()) > MAX_VIDEO_BYTES;
        let too_old = self
            .video
            .front()
            .is_some_and(|front| now.saturating_duration_since(front.enqueued_at) >= MAX_VIDEO_QUEUE_AGE);

        if too_many || too_large || too_old {
            return self.drop_to_keyframe_and_push(data, capture, key, now);
        }

        if key {
            self.awaiting_keyframe = false;
        }
        self.video_bytes = self.video_bytes.saturating_add(data.len());
        self.video.push_back(QueuedVideo { data, capture, key, enqueued_at: now });
        VideoPushOutcome::Queued
    }

    fn drop_to_keyframe_and_push(
        &mut self,
        data: Arc<[u8]>,
        capture: Instant,
        key: bool,
        now: Instant,
    ) -> VideoPushOutcome {
        // Incoming frame is itself a keyframe: discard all older queued frames at once.
        if key {
            let dropped = self.video.len() as u64;
            self.video.clear();
            self.video_bytes = 0;
            self.awaiting_keyframe = false;
            self.video_bytes = data.len();
            self.video.push_back(QueuedVideo { data, capture, key: true, enqueued_at: now });
            return VideoPushOutcome::Dropped { count: dropped, ask_keyframe: dropped > 0 };
        }

        // Otherwise check if a later keyframe already sits inside the queue (idx > 0) so we can
        // drop the stale prefix up to it without ever breaking P-frame dependencies in the middle.
        if let Some(key_idx) = self.video.iter().rposition(|f| f.key)
            && key_idx > 0
        {
            let mut dropped = 0u64;
            for _ in 0..key_idx {
                if let Some(old) = self.video.pop_front() {
                    self.video_bytes = self.video_bytes.saturating_sub(old.data.len());
                    dropped += 1;
                }
            }
            let fits_len = self.video.len() < MAX_VIDEO_QUEUE;
            let fits_bytes = self.video_bytes.saturating_add(data.len()) <= MAX_VIDEO_BYTES;
            let fresh_enough = self
                .video
                .front()
                .is_some_and(|front| now.saturating_duration_since(front.enqueued_at) < MAX_VIDEO_QUEUE_AGE);
            if fits_len && fits_bytes && fresh_enough {
                self.video_bytes = self.video_bytes.saturating_add(data.len());
                self.video.push_back(QueuedVideo { data, capture, key: false, enqueued_at: now });
                return VideoPushOutcome::Dropped { count: dropped, ask_keyframe: true };
            }
            // Even the remaining GOP is too big/old: discard everything and wait for next keyframe.
            dropped += self.video.len() as u64 + 1;
            self.video.clear();
            self.video_bytes = 0;
            self.awaiting_keyframe = true;
            return VideoPushOutcome::Dropped { count: dropped, ask_keyframe: true };
        }

        // No later keyframe in the queue: drop the whole stalled GOP plus this P-frame, then
        // wait until a fresh keyframe arrives.
        let dropped = self.video.len() as u64 + 1;
        self.video.clear();
        self.video_bytes = 0;
        self.awaiting_keyframe = true;
        VideoPushOutcome::Dropped { count: dropped, ask_keyframe: true }
    }

    pub(crate) fn pop_video(&mut self) -> Option<(Arc<[u8]>, Instant, MediaTime)> {
        if self.blank {
            return None;
        }
        let frame = self.video.pop_front()?;
        self.video_bytes = self.video_bytes.saturating_sub(frame.data.len());
        let rtp_time = self.clock.video_time(frame.capture);
        Some((frame.data, frame.capture, rtp_time))
    }

    /// Drops oldest Opus packets when the short queue is full and returns how many were dropped.
    pub(crate) fn push_audio(&mut self, data: Arc<[u8]>, capture: Instant) -> u64 {
        if self.blank {
            return 0;
        }
        let mut dropped = 0u64;
        while self.audio.len() >= MAX_AUDIO_QUEUE
            || (!self.audio.is_empty() && self.audio_bytes.saturating_add(data.len()) > MAX_AUDIO_BYTES)
        {
            let Some(old) = self.audio.pop_front() else {
                break;
            };
            self.audio_bytes = self.audio_bytes.saturating_sub(old.data.len());
            dropped += 1;
        }
        self.audio_bytes = self.audio_bytes.saturating_add(data.len());
        self.audio.push_back(QueuedAudio { data, capture });
        dropped
    }

    pub(crate) fn pop_audio_ready(&mut self, now: Instant) -> AudioPop {
        if self.blank {
            return AudioPop::Empty;
        }
        let Some(front) = self.audio.front() else {
            return AudioPop::Empty;
        };
        let capture = front.capture;

        let reanchor = match (self.audio_pace, self.last_audio_capture) {
            (Some((base_cap, base_wall)), Some(prev_cap)) => {
                if capture < prev_cap || capture.saturating_duration_since(prev_cap) > AUDIO_PAUSE_THRESHOLD {
                    true
                } else {
                    let target = base_wall + capture.saturating_duration_since(base_cap);
                    if now >= target + AUDIO_PAUSE_THRESHOLD {
                        true
                    } else if now < target {
                        return AudioPop::WaitUntil;
                    } else {
                        false
                    }
                }
            }
            _ => true,
        };

        let Some(packet) = self.audio.pop_front() else {
            return AudioPop::Empty;
        };
        self.audio_bytes = self.audio_bytes.saturating_sub(packet.data.len());
        if reanchor {
            self.audio_pace = Some((packet.capture, now));
        }
        self.last_audio_capture = Some(packet.capture);
        let rtp_time = self.clock.audio_time(packet.capture);
        AudioPop::Ready { data: packet.data, capture: packet.capture, rtp_time }
    }

    pub(crate) fn has_ready_audio(&self, now: Instant) -> bool {
        if self.blank {
            return false;
        }
        let Some(front) = self.audio.front() else {
            return false;
        };
        match (self.audio_pace, self.last_audio_capture) {
            (Some((base_cap, base_wall)), Some(prev_cap)) => {
                if front.capture < prev_cap || front.capture.saturating_duration_since(prev_cap) > AUDIO_PAUSE_THRESHOLD
                {
                    return true;
                }
                let target = base_wall + front.capture.saturating_duration_since(base_cap);
                now >= target
            }
            _ => true,
        }
    }

    pub(crate) fn next_audio_wake(&self) -> Option<Instant> {
        if self.blank {
            return None;
        }
        let front = self.audio.front()?;
        let (base_cap, base_wall) = self.audio_pace?;
        let prev_cap = self.last_audio_capture?;
        if front.capture < prev_cap || front.capture.saturating_duration_since(prev_cap) > AUDIO_PAUSE_THRESHOLD {
            return None;
        }
        Some(base_wall + front.capture.saturating_since_or_zero(base_cap))
    }

    pub(crate) fn has_video(&self) -> bool {
        !self.blank && !self.video.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn video_len(&self) -> usize {
        self.video.len()
    }

    #[cfg(test)]
    pub(crate) fn audio_len(&self) -> usize {
        self.audio.len()
    }
}

trait InstantDeltaExt {
    fn saturating_since_or_zero(self, earlier: Instant) -> Duration;
}

impl InstantDeltaExt for Instant {
    fn saturating_since_or_zero(self, earlier: Instant) -> Duration {
        self.saturating_duration_since(earlier)
    }
}

/// Lock-free, consume-on-read keyframe request flag rate-limited to at most once per second.
#[derive(Debug, Default)]
pub(crate) struct KeyframeGate {
    pending: AtomicBool,
    /// `0` means never granted; otherwise `born.elapsed().as_millis() + 1`.
    last_taken_ms: AtomicU64,
}

impl KeyframeGate {
    /// Remembers that a keyframe is needed; asked too soon after the last one, it waits.
    pub(crate) fn trigger(&self) {
        self.pending.store(true, Ordering::Release);
    }

    pub(crate) fn take(&self, born: Instant) -> bool {
        if !self.pending.load(Ordering::Acquire) {
            return false;
        }
        let now_ms = elapsed_ms_nonzero(born);
        let prev = self.last_taken_ms.load(Ordering::Acquire);
        if prev != 0 && now_ms.saturating_sub(prev) < KEYFRAME_MIN_INTERVAL_MS {
            return false;
        }
        // One caller wins; the others see the new time next.
        if self.last_taken_ms.compare_exchange(prev, now_ms, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return false;
        }
        self.pending.swap(false, Ordering::AcqRel)
    }
}

fn elapsed_ms_nonzero(born: Instant) -> u64 {
    u64::try_from(born.elapsed().as_millis()).unwrap_or(u64::MAX - 1).saturating_add(1)
}

/// Clamps str0m's BWE into `[250, 1500]` kbps, dropping immediately and climbing gradually.
#[derive(Debug)]
pub(crate) struct BitrateController {
    current_kbps: f64,
    last_up_at: Instant,
}

impl BitrateController {
    pub(crate) fn new(now: Instant) -> Self {
        Self { current_kbps: f64::from(INITIAL_BITRATE_KBPS), last_up_at: now }
    }

    pub(crate) fn current_kbps(&self) -> u32 {
        self.current_kbps.round() as u32
    }

    pub(crate) fn update(&mut self, estimate: Bitrate, now: Instant) -> u32 {
        if !estimate.is_valid() {
            return self.current_kbps();
        }
        let raw_kbps = (estimate.as_f64() / 1000.0).clamp(f64::from(MIN_BITRATE_KBPS), f64::from(MAX_BITRATE_KBPS));

        if raw_kbps <= self.current_kbps {
            self.current_kbps = raw_kbps;
            self.last_up_at = now;
        } else {
            let dt = now.saturating_duration_since(self.last_up_at).as_secs_f64();
            let max_step = (dt * MAX_BITRATE_RAMP_UP_KBPS_PER_SEC).max(0.0);
            if max_step > 0.0 {
                let exp_step = ((raw_kbps - self.current_kbps) * 0.25).max(dt * 20.0);
                let stepped = (self.current_kbps + exp_step.min(max_step)).min(raw_kbps);
                self.current_kbps = stepped.clamp(f64::from(MIN_BITRATE_KBPS), f64::from(MAX_BITRATE_KBPS));
                self.last_up_at = now;
            }
        }

        self.current_kbps()
    }
}

/// Sliding 1-second meter over actual transmitted RTP datagram bytes.
#[derive(Debug, Default)]
pub(crate) struct SendMeter {
    samples: VecDeque<(Instant, usize)>,
    total_bytes: usize,
}

impl SendMeter {
    pub(crate) fn record(&mut self, now: Instant, bytes: usize) {
        self.samples.push_back((now, bytes));
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.prune(now);
    }

    pub(crate) fn kbps(&mut self, now: Instant) -> u32 {
        self.prune(now);
        if self.total_bytes == 0 {
            return 0;
        }
        let span = self
            .samples
            .front()
            .map_or(Duration::from_secs(1), |(t, _)| now.saturating_duration_since(*t))
            .clamp(Duration::from_millis(250), Duration::from_secs(1));
        ((self.total_bytes as f64 * 8.0) / (span.as_secs_f64() * 1000.0)).round() as u32
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
        self.total_bytes = 0;
    }

    fn prune(&mut self, now: Instant) {
        while let Some((ts, bytes)) = self.samples.front().copied() {
            if now.duration_since(ts) > Duration::from_secs(1) {
                self.samples.pop_front();
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            } else {
                break;
            }
        }
    }
}
