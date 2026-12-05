//! The one stream coming in, shared with every destination. The publisher's packets go out on a
//! broadcast channel; the codec headers and metadata are kept so a destination that connects (or
//! reconnects) mid-stream can start with them. A destination that falls behind loses its oldest
//! packets, never slowing the publisher or the others.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
pub use rml_rtmp::sessions::StreamMetadata;
use serde::Serialize;
use tokio::sync::{broadcast, watch};

use crate::flv;

/// Hard packet cap on the broadcast channel (video and audio together, about ten seconds at
/// 60 fps). A safety ceiling: RTMP destinations bound latency much tighter (~900 ms) by
/// dropping stale non-keyframe video before the channel ever overflows.
pub const BACKLOG: usize = 1024;

/// No packet for this long: the measured rate is 0.
#[cfg(not(test))]
const KBPS_STALE: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const KBPS_STALE: std::time::Duration = std::time::Duration::from_millis(300);

/// Sentinel in `Hub::newest_video_ts` when no main-track video frame has arrived yet.
const NO_TS: u64 = u64::MAX;

/// One packet of the stream, as the publisher sent it.
#[derive(Debug, Clone)]
pub enum Frame {
    Video {
        ts: u32,
        data: Bytes,
        key: bool,
    },
    Audio {
        ts: u32,
        data: Bytes,
    },
    Metadata(Arc<StreamMetadata>),
    /// The publisher stopped: destinations end their stream.
    End,
}

/// What a destination needs before the first packet.
#[derive(Debug, Clone, Default)]
pub struct Headers {
    pub metadata: Option<Arc<StreamMetadata>>,
    pub video: Option<Bytes>,
    pub audio: Option<Bytes>,
    /// Extra audio tracks' codec headers, by track (Twitch's VOD track).
    pub extra_audio: Vec<(u8, Bytes)>,
    /// Extra video tracks' codec headers, by track (Twitch Enhanced Broadcasting).
    pub extra_video: Vec<(u8, Bytes)>,
}

/// Which stream is on. Every new publish gets the next number, so a destination can tell a
/// stream that ended and started again apart from the one it was sending.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Live {
    pub stream: u64,
    pub on: bool,
}

/// What a destination gets when it starts sending: the stream it joined, the headers so far
/// and every packet from then on, with nothing missed in between.
#[derive(Debug)]
pub struct Subscription {
    pub live: Live,
    pub headers: Headers,
    pub rx: broadcast::Receiver<Frame>,
}

/// The shared stream. Cheap to clone through `Arc`.
#[derive(Debug)]
pub struct Hub {
    tx: broadcast::Sender<Frame>,
    state: Mutex<State>,
    live: watch::Sender<Live>,
    /// Newest main-track video frame timestamp (ms), or `NO_TS` before the first frame.
    newest_video_ts: AtomicU64,
    /// Previous main-track keyframe timestamp (ms) before [`Self::newest_key_ts`], or `NO_TS`.
    prev_key_ts: AtomicU64,
    /// Newest main-track keyframe timestamp (ms), or `NO_TS` before the first keyframe.
    newest_key_ts: AtomicU64,
    /// Counts keyframe intervals measured (never reset: a stream that starts again goes on from it),
    /// moved with `StreamStats::keyframe_interval_ms` under the hub's lock.
    keyframe_seq: AtomicU64,
    /// Monotonic counter bumped whenever the source encoder emits a main-track coded IDR frame,
    /// including while a stream delay holds packets before [`Self::start`].
    encoded_idr: watch::Sender<u64>,
}

#[derive(Debug, Default)]
struct State {
    headers: Headers,
    live: Live,
    stats: StreamStats,
    /// Bitrate window: its first packet's timestamp and the bytes since.
    window: Option<(u32, u64)>,
    last_key: Option<u32>,
    /// When a packet last arrived (the rate is 0 once none has for a while).
    last_packet: Option<std::time::Instant>,
}

/// What the incoming stream really is, measured from its packets (not OBS's settings), for
/// the upload check and the platform rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct StreamStats {
    /// Audio and video together over the last two seconds.
    pub kbps: u32,
    /// The latest gap between two keyframes.
    pub keyframe_interval_ms: Option<u32>,
    pub video_codec: Option<flv::VideoCodec>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f32>,
}

/// The bitrate window's length, in stream milliseconds.
const RATE_WINDOW_MS: u32 = 2_000;

impl Hub {
    pub fn new() -> Arc<Self> {
        let (tx, _) = broadcast::channel(BACKLOG);
        let (live, _) = watch::channel(Live::default());
        let (encoded_idr, _) = watch::channel(0u64);
        Arc::new(Self {
            tx,
            state: Mutex::new(State::default()),
            live,
            newest_video_ts: AtomicU64::new(NO_TS),
            prev_key_ts: AtomicU64::new(NO_TS),
            newest_key_ts: AtomicU64::new(NO_TS),
            keyframe_seq: AtomicU64::new(0),
            encoded_idr,
        })
    }

    /// Notes that the upstream encoder emitted a coded main-track IDR keyframe (even before
    /// a stream delay releases packets onto this hub).
    pub fn note_encoded_idr(&self) {
        self.encoded_idr.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Monotonic count of main-track coded IDR frames emitted for this hub.
    pub fn encoded_idr_count(&self) -> u64 {
        *self.encoded_idr.borrow()
    }

    /// Watch receiver notified whenever a coded main-track IDR is encoded for this hub.
    pub fn encoded_idr_rx(&self) -> watch::Receiver<u64> {
        self.encoded_idr.subscribe()
    }

    /// The newest main-track video frame's timestamp (ms) in the current stream, if any has
    /// arrived. Codec headers and extra tracks don't move this, so destinations can measure how
    /// far behind live video they are without locking.
    pub fn newest_video_ts(&self) -> Option<u32> {
        u32::try_from(self.newest_video_ts.load(Ordering::Acquire)).ok()
    }

    /// The newest main-track keyframe timestamp (ms) in the current stream, if any has arrived.
    pub fn newest_key_ts(&self) -> Option<u32> {
        u32::try_from(self.newest_key_ts.load(Ordering::Acquire)).ok()
    }

    /// The previous main-track keyframe timestamp (ms) before [`Self::newest_key_ts`], if at
    /// least two main keyframes have arrived in the current stream.
    pub fn prev_key_ts(&self) -> Option<u32> {
        u32::try_from(self.prev_key_ts.load(Ordering::Acquire)).ok()
    }

    /// Which stream is on; changes when a publisher starts or stops.
    pub fn live(&self) -> watch::Receiver<Live> {
        self.live.subscribe()
    }

    /// The incoming stream's measured numbers (all empty while nothing streams).
    pub fn stats(&self) -> StreamStats {
        Self::stats_of(&self.lock())
    }

    fn stats_of(st: &State) -> StreamStats {
        if !st.live.on {
            return StreamStats::default();
        }
        let mut stats = st.stats;
        // The rate is measured when packets arrive; with none arriving it must fall to 0, not stay at
        // the last measurement (upload protection saw a "healthy" 6000 kbps from a stream that had
        // stopped, then paused a destination for the wrong reason).
        if st.last_packet.is_none_or(|at| at.elapsed() >= KBPS_STALE) {
            stats.kbps = 0;
        }
        stats
    }

    /// [`Self::stats`] and which keyframe's interval it carries (a number that only goes up; None
    /// before any interval was measured), read together under the hub's lock so a judge can't pair
    /// one keyframe's interval with another's identity.
    pub fn stats_keyed(&self) -> (StreamStats, Option<u64>) {
        let st = self.lock();
        let stats = Self::stats_of(&st);
        let seq = self.keyframe_seq.load(Ordering::Acquire);
        (stats, (stats.keyframe_interval_ms.is_some() && seq > 0).then_some(seq))
    }

    pub fn subscribe(&self) -> Subscription {
        let st = self.lock();
        Subscription { live: st.live, headers: st.headers.clone(), rx: self.tx.subscribe() }
    }

    // A publisher's side: the local RTMP ingest (OBS), or Ferrocast's own encoders sending
    // straight in (ENGINE.md E1). One publisher at a time: start, packets, end.

    /// A new stream begins: headers from before are forgotten.
    pub fn start(&self) {
        let mut st = self.lock();
        let stream = st.live.stream + 1;
        *st = State { live: Live { stream, on: true }, ..State::default() };
        self.newest_video_ts.store(NO_TS, Ordering::Release);
        self.prev_key_ts.store(NO_TS, Ordering::Release);
        self.newest_key_ts.store(NO_TS, Ordering::Release);
        self.live.send_replace(st.live);
    }

    /// The stream ended: destinations finish theirs.
    pub fn end(&self) {
        let mut st = self.lock();
        st.live.on = false;
        let _ = self.tx.send(Frame::End);
        self.live.send_replace(st.live);
    }

    pub fn metadata(&self, m: StreamMetadata) {
        let m = Arc::new(m);
        let mut st = self.lock();
        st.stats.width = m.video_width;
        st.stats.height = m.video_height;
        st.stats.fps = m.video_frame_rate;
        st.headers.metadata = Some(m.clone());
        let _ = self.tx.send(Frame::Metadata(m));
    }

    /// Changes the kept metadata (a stream whose picture changed while live) for destinations
    /// that join or rejoin from now on. Those already sending aren't sent it again: they get
    /// the new codec header and a keyframe, as a stream changing resolution sends.
    pub fn metadata_changed(&self, f: impl FnOnce(&mut StreamMetadata)) {
        let mut st = self.lock();
        let Some(old) = st.headers.metadata.as_deref() else { return };
        let mut m = old.clone();
        f(&mut m);
        st.stats.width = m.video_width;
        st.stats.height = m.video_height;
        st.stats.fps = m.video_frame_rate;
        st.headers.metadata = Some(Arc::new(m));
    }

    /// An FLV video tag body (a codec header, or a frame) at `ts` milliseconds.
    pub fn video(&self, ts: u32, data: Bytes) {
        let mut st = self.lock();
        let extra = flv::video_extra_track(&data);
        // Only the main track's coded keyframes are where a joining destination may start.
        let key = flv::video_is_coded_keyframe(&data);
        if let Some((track, header)) = extra {
            if header {
                st.headers.extra_video.retain(|(t, _)| *t != track);
                st.headers.extra_video.push((track, data.clone()));
            }
        } else if flv::video_is_header(&data) {
            st.stats.video_codec = flv::video_codec(&data);
            if let Some((w, h)) = flv::avcc_sps_dimensions(&data) {
                st.stats.width = Some(w);
                st.stats.height = Some(h);
            }
            st.headers.video = Some(data.clone());
        } else {
            if key {
                if let Some(prev) = st.last_key {
                    st.stats.keyframe_interval_ms = Some(ts.wrapping_sub(prev));
                    self.keyframe_seq.fetch_add(1, Ordering::AcqRel);
                    self.prev_key_ts.store(u64::from(prev), Ordering::Release);
                }
                st.last_key = Some(ts);
                self.newest_key_ts.store(u64::from(ts), Ordering::Release);
                self.note_encoded_idr();
            }
            self.newest_video_ts.store(u64::from(ts), Ordering::Release);
        }
        st.count(ts, data.len());
        let _ = self.tx.send(Frame::Video { ts, data, key });
    }

    /// An FLV audio tag body at `ts` milliseconds.
    pub fn audio(&self, ts: u32, data: Bytes) {
        let mut st = self.lock();
        if flv::audio_is_header(&data) {
            st.headers.audio = Some(data.clone());
        } else if let Some((track, true)) = flv::audio_extra_track(&data) {
            st.headers.extra_audio.retain(|(t, _)| *t != track);
            st.headers.extra_audio.push((track, data.clone()));
        }
        st.count(ts, data.len());
        let _ = self.tx.send(Frame::Audio { ts, data });
    }

    /// Headers and the live state change, and packets are sent, under one lock, so `subscribe`
    /// never sees one without the other. A poisoned lock still holds a valid state.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl State {
    /// Adds a packet to the bitrate window; every two seconds of stream time, the rate.
    fn count(&mut self, ts: u32, len: usize) {
        self.last_packet = Some(std::time::Instant::now());
        let (start, bytes) = self.window.get_or_insert((ts, 0));
        *bytes += len as u64;
        let span = ts.wrapping_sub(*start);
        if (RATE_WINDOW_MS..u32::MAX / 2).contains(&span) {
            self.stats.kbps = (*bytes * 8 / u64::from(span)) as u32;
            self.window = Some((ts, 0));
        } else if span >= u32::MAX / 2 {
            // Time went backwards (a timestamp reset): start again.
            self.window = Some((ts, 0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_measured_rate_falls_to_zero_when_packets_stop() {
        let hub = Hub::new();
        hub.start();
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        for i in 0..=30u32 {
            let mut d = vec![if i % 20 == 0 { 0x17 } else { 0x27 }, 0x01];
            d.resize(75_000, 0);
            hub.video(i * 100, Bytes::from(d));
        }
        assert!(hub.stats().kbps > 1_000, "measured: {}", hub.stats().kbps);
        std::thread::sleep(std::time::Duration::from_millis(400));
        assert_eq!(hub.stats().kbps, 0, "nothing arrives: the rate is 0, not the last measurement");
    }

    #[test]
    fn stats_measure_the_real_stream() {
        let hub = Hub::new();
        hub.start();
        let mut m = StreamMetadata::new();
        m.video_width = Some(1920);
        m.video_height = Some(1080);
        m.video_frame_rate = Some(60.0);
        hub.metadata(m);
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        // 750 kB/s of video for 4 s, a keyframe every 2 s: 6000 kbps.
        for i in 0..=40u32 {
            let ts = i * 100;
            let mut d = vec![if i % 20 == 0 { 0x17 } else { 0x27 }, 0x01];
            d.resize(75_000, 0);
            hub.video(ts, Bytes::from(d));
        }
        let s = hub.stats();
        assert_eq!(s.video_codec, Some(flv::VideoCodec::H264));
        assert_eq!(s.keyframe_interval_ms, Some(2000));
        assert!((5900..=6100).contains(&s.kbps), "{}", s.kbps);
        assert_eq!((s.width, s.height, s.fps), (Some(1920), Some(1080), Some(60.0)));
        // Ended: nothing to report. A new stream starts with empty numbers.
        hub.end();
        assert_eq!(hub.stats(), StreamStats::default());
        hub.start();
        assert_eq!(hub.stats(), StreamStats::default());
    }

    #[test]
    fn newest_video_ts_tracks_only_main_video_frames() {
        let hub = Hub::new();
        assert_eq!(hub.newest_video_ts(), None);
        hub.start();
        assert_eq!(hub.newest_video_ts(), None);

        // Headers, audio and extra video tracks don't move the main video clock.
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        hub.audio(500, Bytes::from_static(&[0xAF, 0x01, 0x21]));
        hub.video(900, Bytes::from_static(b"\x96\x00avc1\x01\x01\x64"));
        hub.video(950, Bytes::from_static(b"\xA6\x03avc1\x01\x00\x00\x00\x02"));
        assert_eq!(hub.newest_video_ts(), None);

        // Main keyframe and inter frame advance it, including ts=0 and u32::MAX.
        hub.video(0, Bytes::from_static(&[0x17, 0x01, 0, 0, 0]));
        assert_eq!(hub.newest_video_ts(), Some(0));
        hub.video(1234, Bytes::from_static(&[0x27, 0x01, 0, 0, 0]));
        assert_eq!(hub.newest_video_ts(), Some(1234));
        // Mid-stream codec header at ts=0 must not drag it backwards.
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        assert_eq!(hub.newest_video_ts(), Some(1234));
        hub.video(u32::MAX, Bytes::from_static(&[0x27, 0x01, 0, 0, 0]));
        assert_eq!(hub.newest_video_ts(), Some(u32::MAX));

        // A new stream clears it.
        hub.start();
        assert_eq!(hub.newest_video_ts(), None);
        assert_eq!(hub.newest_key_ts(), None);
        assert_eq!(hub.prev_key_ts(), None);
    }

    #[test]
    fn key_timestamps_track_last_two_main_keyframes_only() {
        let hub = Hub::new();
        hub.start();
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (None, None));

        // Headers, inter frames and extra track keyframes never count as main keyframes.
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        hub.video(50, Bytes::from_static(&[0x27, 0x01, 0, 0, 0]));
        hub.video(100, Bytes::from_static(b"\x96\x01avc1\x01\x00\x00\x00\x01"));
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (None, None));

        hub.video(0, Bytes::from_static(&[0x17, 0x01, 0, 0, 0]));
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (None, Some(0)));
        hub.video(1000, Bytes::from_static(&[0x17, 0x01, 0, 0, 0]));
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (Some(0), Some(1000)));
        hub.video(2000, Bytes::from_static(&[0x17, 0x01, 0, 0, 0]));
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (Some(1000), Some(2000)));

        hub.start();
        assert_eq!((hub.prev_key_ts(), hub.newest_key_ts()), (None, None));
    }

    #[test]
    fn encoded_idr_counts_only_coded_keyframes_and_survives_deferred_start() {
        let hub = Hub::new();
        assert_eq!(hub.encoded_idr_count(), 0);
        // Sequence headers never trigger encoded_idr (even though frame type nibble is 1).
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        assert_eq!(hub.encoded_idr_count(), 0);
        // Pre-delay coded IDR can be signalled before `hub.start()` and survives `hub.start()`.
        hub.note_encoded_idr();
        assert_eq!(hub.encoded_idr_count(), 1);
        hub.start();
        assert_eq!(hub.encoded_idr_count(), 1);
        hub.video(0, Bytes::from_static(&[0x17, 0x00, 1, 2]));
        assert_eq!(hub.encoded_idr_count(), 1);
        hub.video(0, Bytes::from_static(&[0x17, 0x01, 0, 0, 0]));
        assert_eq!(hub.encoded_idr_count(), 2);
    }

    /// The interval and which keyframe it is come out together, and the number goes up with every
    /// keyframe (also over a stream that starts again).
    #[test]
    fn the_keyframe_interval_and_its_number_are_read_together() {
        let hub = Hub::new();
        hub.start();
        assert_eq!(hub.stats_keyed().1, None);
        let key = |ts: u32| hub.video(ts, Bytes::from_static(&[0x17, 0x01, 0x00, 0x00, 0x01]));
        key(0);
        assert_eq!(hub.stats_keyed().1, None, "one keyframe has no interval yet");
        key(2_000);
        let (stats, first) = hub.stats_keyed();
        assert_eq!((stats.keyframe_interval_ms, first), (Some(2_000), Some(1)));
        key(4_500);
        let (stats, second) = hub.stats_keyed();
        assert_eq!((stats.keyframe_interval_ms, second), (Some(2_500), Some(2)));
        hub.start();
        key(0);
        key(2_000);
        assert_eq!(hub.stats_keyed().1, Some(3), "the number is not reused after a restart");
    }
}
