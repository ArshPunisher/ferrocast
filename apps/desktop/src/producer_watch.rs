//! Producer Seat media sender (`P4`, `P5`, `P7`): feeds H.264 Baseline video (`<= 960x540`,
//! `<= 30 fps`) and 48 kHz Opus audio from an isolated [`StageOutput`] into [`Watcher`], while
//! keeping WebRTC STUN/ICE off the main and async worker threads.

use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ferrocast_golive::aac_opus::Sound;
use ferrocast_golive::flv::{VideoCodec, audio_extra_track, video_codec, video_is_header};
use ferrocast_golive::hub::{Frame, Hub};
use ferrocast_golive::ts::{VideoSetup, annex_b, video_setup};
use ferrocast_guest::watch::{Status, Watcher};
use ferrocast_studio::stage::StageOutput;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, oneshot};

/// Watch bitrate limits matching `ferrocast_guest::watch`.
const WATCH_START_KBPS: u32 = 800;
const WATCH_MIN_KBPS: u32 = 250;
const WATCH_MAX_KBPS: u32 = 1500;
const OPUS_KBPS: u32 = 128;
/// Address lookups at once: each can take seconds, and a browser may ask again meanwhile.
const MAX_ACCEPTING: usize = 4;

/// How often the feeder wakes to check browser exit, keyframe asks, and 1 Hz bitrate updates.
const CONTROL_TICK: Duration = Duration::from_millis(100);
const BITRATE_INTERVAL: Duration = Duration::from_secs(1);

/// Boxed future returned by [`WatchBackend::start_output`].
pub type WatchStartFuture<'a> = Pin<Box<dyn Future<Output = Result<Box<dyn WatchOutputHandle>, String>> + Send + 'a>>;

/// Minimal encoder output handle driven by the watch session feeder.
pub trait WatchOutputHandle: Send + fmt::Debug {
    fn request_keyframe(&self);
    fn set_video_kbps(&self, kbps: u32);
}

impl WatchOutputHandle for StageOutput {
    fn request_keyframe(&self) {
        StageOutput::request_keyframe(self);
    }

    fn set_video_kbps(&self, kbps: u32) {
        StageOutput::set_video_kbps(self, kbps);
    }
}

/// Abstracts starting an isolated `Stage::watch_output` for a `Hub`.
pub trait WatchBackend: Send + Sync + fmt::Debug {
    fn start_output(&self, hub: Arc<Hub>) -> WatchStartFuture<'_>;
}

#[derive(Debug)]
struct ActiveSession {
    generation: u64,
    watcher: Arc<Watcher>,
    hub: Arc<Hub>,
    stop: Arc<AtomicBool>,
    notify: Arc<Notify>,
    thread: Option<JoinHandle<()>>,
}

impl ActiveSession {
    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.notify.notify_one();
        self.hub.end();
    }

    fn shutdown(mut self) {
        self.signal_stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Default, Debug)]
struct WatchState {
    active: Option<ActiveSession>,
    last_status: Option<Status>,
}

struct Inner {
    backend: Arc<dyn WatchBackend>,
    generation: AtomicU64,
    blanked: AtomicBool,
    start_gate: tokio::sync::Mutex<()>,
    cancel_notify: Notify,
    /// Threads still asking for this PC's address, also for a start that was given up.
    accepting: AtomicUsize,
    state: Mutex<WatchState>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.state.lock().ok();
        f.debug_struct("ProducerWatch")
            .field("backend", &self.backend)
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .field("blanked", &self.blanked.load(Ordering::Relaxed))
            .field("watching", &st.as_ref().is_some_and(|s| s.active.is_some()))
            .finish()
    }
}

/// One running accept thread.
struct Accepting(Arc<Inner>);

impl Accepting {
    fn begin(inner: &Arc<Inner>) -> Result<Self, String> {
        let one = Self(Arc::clone(inner));
        if inner.accepting.fetch_add(1, Ordering::AcqRel) >= MAX_ACCEPTING {
            return Err("The picture is still connecting. Try again in a moment.".into());
        }
        Ok(one)
    }
}

impl Drop for Accepting {
    fn drop(&mut self) {
        self.0.accepting.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Single-session Producer Seat sender bridging `Stage::watch_output` and `Watcher`.
#[derive(Clone, Debug)]
pub struct ProducerWatch {
    inner: Arc<Inner>,
}

impl Drop for ProducerWatch {
    fn drop(&mut self) {
        if Arc::strong_count(&self.inner) == 1 {
            self.stop();
        }
    }
}

impl ProducerWatch {
    pub fn new(backend: Arc<dyn WatchBackend>) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                generation: AtomicU64::new(0),
                blanked: AtomicBool::new(false),
                start_gate: tokio::sync::Mutex::new(()),
                cancel_notify: Notify::new(),
                accepting: AtomicUsize::new(0),
                state: Mutex::new(WatchState::default()),
            }),
        }
    }

    /// Starts watching for a browser's SDP offer JSON, ending any previous session first.
    ///
    /// Runs `Watcher::accept` on a dedicated blocking thread so neither the main thread nor an
    /// async worker stalls on STUN.
    pub async fn start(&self, offer: &str) -> Result<String, String> {
        self.start_on(offer, None).await
    }

    /// Same as [`ProducerWatch::start`], binding `Watcher` to `host` when specified (`127.0.0.1`
    /// in local tests).
    pub async fn start_on(&self, offer: &str, host: Option<IpAddr>) -> Result<String, String> {
        let my_gen = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.inner.cancel_notify.notify_waiters();

        // Stop any already running session right away before queuing behind start_gate.
        let prev_immediate = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            st.last_status = None;
            st.active.take()
        };
        if let Some(prev) = prev_immediate {
            prev.signal_stop();
            let _ = tokio::task::spawn_blocking(move || prev.shutdown()).await;
        }

        let _gate = self.inner.start_gate.lock().await;
        if self.inner.generation.load(Ordering::Acquire) != my_gen {
            return Err("Producer watch was cancelled before starting.".into());
        }

        // Defensively drain any session installed right before start_gate settled.
        let prev = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            st.last_status = None;
            st.active.take()
        };
        if let Some(prev) = prev {
            prev.signal_stop();
            let _ = tokio::task::spawn_blocking(move || prev.shutdown()).await;
        }

        // Listening before the check: a stop right after it still ends the wait below.
        let cancelled = self.inner.cancel_notify.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        if self.inner.generation.load(Ordering::Acquire) != my_gen {
            return Err("Producer watch was cancelled before accepting.".into());
        }

        // `Watcher::accept` can block on UDP/STUN for seconds: keep it off both the main thread
        // and Tokio's async workers.
        let offer_owned = offer.to_string();
        let (accept_tx, accept_rx) = oneshot::channel();
        let accepting = Accepting::begin(&self.inner)?;
        std::thread::Builder::new()
            .name("producer-watch-accept".into())
            .spawn(move || {
                let _accepting = accepting;
                let _ = accept_tx.send(Watcher::accept(&offer_owned, host));
            })
            .map_err(|e| format!("Producer watch accept thread couldn't start: {e}"))?;

        let accepted = tokio::select! {
            _ = &mut cancelled => return Err("Producer watch was cancelled.".into()),
            res = accept_rx => res,
        };
        let (answer, watcher) = accepted
            .map_err(|_| "Producer watch accept thread exited unexpectedly.".to_string())?
            .map_err(|e| e.to_string())?;
        let watcher = Arc::new(watcher);

        if self.inner.generation.load(Ordering::Acquire) != my_gen {
            return Err("Producer watch was cancelled during negotiation.".into());
        }
        if self.inner.blanked.load(Ordering::Acquire) {
            watcher.blank(true);
        }

        let hub = Hub::new();
        let output = match self.inner.backend.start_output(hub.clone()).await {
            Ok(out) => out,
            Err(e) => {
                hub.end();
                return Err(e);
            }
        };

        if self.inner.generation.load(Ordering::Acquire) != my_gen {
            let _ = tokio::task::spawn_blocking(move || {
                drop(output);
                hub.end();
            })
            .await;
            return Err("Producer watch was stopped while opening output.".into());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let feed_inner = Arc::clone(&self.inner);
        let feed_watcher = Arc::clone(&watcher);
        let feed_hub = Arc::clone(&hub);
        let feed_stop = Arc::clone(&stop);
        let feed_notify = Arc::clone(&notify);

        let thread = match std::thread::Builder::new().name("producer-watch-feed".into()).spawn(move || {
            run_feed(my_gen, feed_inner, feed_watcher, feed_hub, output, feed_stop, feed_notify);
        }) {
            Ok(t) => t,
            Err(e) => {
                hub.end();
                return Err(format!("Producer watch feeder thread couldn't start: {e}"));
            }
        };

        let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.inner.generation.load(Ordering::Acquire) != my_gen {
            drop(st);
            stop.store(true, Ordering::Release);
            notify.notify_one();
            hub.end();
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
            return Err("Producer watch was stopped while starting.".into());
        }
        // Either way: shown again while the output was opening, it must not stay black. `blank`
        // sets the flag before it takes this lock, so no change is missed.
        watcher.blank(self.inner.blanked.load(Ordering::Acquire));
        st.active = Some(ActiveSession { generation: my_gen, watcher, hub, stop, notify, thread: Some(thread) });
        Ok(answer)
    }

    /// Stops any active watch session and tears down its output encoder.
    ///
    /// Never waits for an in-flight STUN probe; joins the feeder thread so any existing
    /// `StageOutput` is dropped before returning (safe across Studio stop and collection switch).
    pub fn stop(&self) {
        self.inner.generation.fetch_add(1, Ordering::AcqRel);
        self.inner.cancel_notify.notify_waiters();
        let active = {
            let mut st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            st.last_status = None;
            st.active.take()
        };
        if let Some(session) = active {
            session.shutdown();
        }
    }

    /// Blanks or unblanks the Producer Seat stream; `blank(true)` is in force before returning.
    pub fn blank(&self, blanked: bool) {
        self.inner.blanked.store(blanked, Ordering::Release);
        let watcher = {
            let st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            st.active.as_ref().map(|s| Arc::clone(&s.watcher))
        };
        if let Some(w) = watcher {
            w.blank(blanked);
        }
    }

    /// True while a Producer Seat session is live and its browser connection has not ended.
    pub fn watching(&self) -> bool {
        let st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        st.active.as_ref().is_some_and(|s| !s.watcher.status().ended)
    }

    /// Latest `Watcher` status, or default idle status when stopped.
    #[cfg(test)]
    pub fn status(&self) -> Status {
        let st = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = &st.active { s.watcher.status() } else { st.last_status.clone().unwrap_or_default() }
    }
}

fn run_feed(
    my_gen: u64,
    inner: Arc<Inner>,
    watcher: Arc<Watcher>,
    hub: Arc<Hub>,
    output: Box<dyn WatchOutputHandle>,
    stop: Arc<AtomicBool>,
    notify: Arc<Notify>,
) {
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_time().build() else {
        tracing::warn!("Producer watch runtime couldn't start");
        drop(output);
        hub.end();
        cleanup_ended(my_gen, &inner, &watcher);
        return;
    };

    rt.block_on(async {
        let mut sub = hub.subscribe();
        let mut video =
            sub.headers.video.as_deref().filter(|h| video_codec(h) == Some(VideoCodec::H264)).and_then(video_setup);
        let mut sound = sub
            .headers
            .audio
            .as_deref()
            .filter(|h| {
                audio_extra_track(h).is_none() && h.first().is_some_and(|b| b >> 4 == 10) && h.get(1) == Some(&0)
            })
            .and_then(|h| Sound::new(h.get(2..).unwrap_or_default(), OPUS_KBPS).ok());

        let mut waiting_for_key = true;
        let mut was_blanked = inner.blanked.load(Ordering::Acquire);
        let mut flv_origin: Option<u32> = None;
        let mut wall_origin: Option<Instant> = None;
        let mut audio_origin: Option<(Instant, u64)> = None;
        let mut last_kbps_set = WATCH_START_KBPS;
        let mut last_kbps_check = Instant::now();
        let mut ticker = tokio::time::interval(CONTROL_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if stop.load(Ordering::Acquire) || inner.generation.load(Ordering::Acquire) != my_gen {
                break;
            }
            if watcher.status().ended {
                tracing::info!("Producer watch browser gone; stopping watch output");
                break;
            }

            let is_blanked = inner.blanked.load(Ordering::Acquire);
            if is_blanked {
                waiting_for_key = true;
            } else if was_blanked && watcher.keyframe_wanted() {
                output.request_keyframe();
            }
            was_blanked = is_blanked;

            tokio::select! {
                biased;
                _ = notify.notified() => break,
                _ = ticker.tick() => {
                    if watcher.status().ended {
                        tracing::info!("Producer watch browser gone on tick; stopping watch output");
                        break;
                    }
                    if !is_blanked && watcher.keyframe_wanted() {
                        output.request_keyframe();
                    }
                    if last_kbps_check.elapsed() >= BITRATE_INTERVAL {
                        let target = watcher.target_bitrate_kbps().clamp(WATCH_MIN_KBPS, WATCH_MAX_KBPS);
                        if target != last_kbps_set {
                            output.set_video_kbps(target);
                            last_kbps_set = target;
                        }
                        last_kbps_check = Instant::now();
                    }
                }
                recv = sub.rx.recv() => {
                    match recv {
                        Ok(Frame::End) | Err(RecvError::Closed) => break,
                        Ok(Frame::Metadata(_)) => {}
                        Err(RecvError::Lagged(_)) => {
                            waiting_for_key = true;
                            output.request_keyframe();
                        }
                        Ok(Frame::Video { ts, data, .. }) => {
                            handle_video(
                                &data,
                                ts,
                                &inner,
                                &watcher,
                                &*output,
                                &mut video,
                                &mut waiting_for_key,
                                &mut flv_origin,
                                &mut wall_origin,
                            );
                        }
                        Ok(Frame::Audio { ts, data }) => {
                            handle_audio(
                                &data,
                                ts,
                                &inner,
                                &watcher,
                                &mut sound,
                                &mut flv_origin,
                                &mut wall_origin,
                                &mut audio_origin,
                            );
                        }
                    }
                }
            }
        }
    });

    drop(output);
    hub.end();
    cleanup_ended(my_gen, &inner, &watcher);
}

fn capture_instant(ts: u32, flv_origin: &mut Option<u32>, wall_origin: &mut Option<Instant>) -> Instant {
    let base_ts = *flv_origin.get_or_insert(ts);
    let wall0 = *wall_origin.get_or_insert_with(Instant::now);
    let delta_ms = (ts as i32).wrapping_sub(base_ts as i32);
    if delta_ms >= 0 {
        wall0 + Duration::from_millis(delta_ms as u64)
    } else {
        wall0.checked_sub(Duration::from_millis(delta_ms.unsigned_abs() as u64)).unwrap_or(wall0)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_video(
    data: &[u8],
    ts: u32,
    inner: &Inner,
    watcher: &Watcher,
    output: &dyn WatchOutputHandle,
    video: &mut Option<VideoSetup>,
    waiting_for_key: &mut bool,
    flv_origin: &mut Option<u32>,
    wall_origin: &mut Option<Instant>,
) {
    if video_is_header(data) {
        if video_codec(data) == Some(VideoCodec::H264) {
            *video = video_setup(data);
        }
        *waiting_for_key = true;
        return;
    }
    if inner.blanked.load(Ordering::Acquire) {
        *waiting_for_key = true;
        return;
    }
    if watcher.keyframe_wanted() {
        output.request_keyframe();
    }
    let Some(setup) = video.as_ref() else { return };
    if setup.hevc {
        return;
    }
    let Some((key, cts, es)) = annex_b(setup, data, false) else { return };
    if (*waiting_for_key && !key) || cts != 0 {
        return;
    }
    *waiting_for_key = false;
    let capture = capture_instant(ts, flv_origin, wall_origin);
    watcher.send_video(&es, capture, key);
}

#[allow(clippy::too_many_arguments)]
fn handle_audio(
    data: &[u8],
    ts: u32,
    inner: &Inner,
    watcher: &Watcher,
    sound: &mut Option<Sound>,
    flv_origin: &mut Option<u32>,
    wall_origin: &mut Option<Instant>,
    audio_origin: &mut Option<(Instant, u64)>,
) {
    if audio_extra_track(data).is_some() || data.first().map(|b| b >> 4) != Some(10) {
        return;
    }
    if data.get(1) == Some(&0) {
        match Sound::new(data.get(2..).unwrap_or_default(), OPUS_KBPS) {
            Ok(s) => *sound = Some(s),
            Err(e) => tracing::warn!(error = %e, "Producer watch AAC config rejected"),
        }
        *audio_origin = None;
        return;
    }
    if inner.blanked.load(Ordering::Acquire) {
        return;
    }
    let Some(s) = sound.as_mut() else { return };
    let block_wall = capture_instant(ts, flv_origin, wall_origin);
    for (sample_at, packet) in s.push(data.get(2..).unwrap_or_default()) {
        let (a_wall, a_sample0) = *audio_origin.get_or_insert((block_wall, sample_at));
        let delta_us = sample_at.saturating_sub(a_sample0).saturating_mul(1_000_000) / 48_000;
        watcher.send_audio(&packet, a_wall + Duration::from_micros(delta_us));
    }
}

fn cleanup_ended(my_gen: u64, inner: &Inner, watcher: &Watcher) {
    let final_st = watcher.status();
    let mut st = inner.state.lock().unwrap_or_else(|p| p.into_inner());
    if st.active.as_ref().is_some_and(|a| a.generation == my_gen) {
        st.active = None;
        if final_st.ended {
            st.last_status = Some(final_st);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::sync::atomic::AtomicUsize;

    use ferrocast_golive::str0m::change::SdpAnswer;
    use ferrocast_golive::str0m::format::Codec;
    use ferrocast_golive::str0m::media::{Direction, KeyframeRequestKind, MediaData, MediaKind, Mid};
    use ferrocast_golive::str0m::net::{Protocol, Receive};
    use ferrocast_golive::str0m::{Candidate, Event, Input, Output, Rtc};
    use ferrocast_studio::Canvas;
    use ferrocast_studio::stage::Stage;
    use serde_json::json;

    #[derive(Clone, Debug)]
    struct ReceivedMedia {
        codec: Codec,
        data: Vec<u8>,
        is_keyframe: bool,
        media_time_micros: u64,
        media_time_denom: u32,
    }

    #[derive(Default)]
    struct BrowserInbox {
        connected: bool,
        video: Vec<ReceivedMedia>,
        audio: Vec<ReceivedMedia>,
        pending_keyframe: Option<KeyframeRequestKind>,
    }

    struct TestBrowser {
        inbox: Arc<Mutex<BrowserInbox>>,
        stop: Arc<AtomicBool>,
        drop_every_nth_rtp: Arc<AtomicUsize>,
        send_close_on_drop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl TestBrowser {
        fn start_pair() -> (Rtc, str0m_pending::SdpPendingOffer, UdpSocket, SocketAddr, Mid, String) {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let local = socket.local_addr().unwrap();
            let mut rtc = Rtc::builder().build(Instant::now());
            rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());

            let mut changes = rtc.sdp_api();
            let video_mid = changes.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
            let _audio_mid = changes.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
            let (offer, pending) = changes.apply().unwrap();
            let offer_json = serde_json::to_string(&offer).unwrap();
            (rtc, pending, socket, local, video_mid, offer_json)
        }

        fn complete(
            mut rtc: Rtc,
            pending: str0m_pending::SdpPendingOffer,
            socket: UdpSocket,
            local: SocketAddr,
            video_mid: Mid,
            answer_json: &str,
        ) -> Self {
            let answer: SdpAnswer = serde_json::from_str(answer_json).unwrap();
            rtc.sdp_api().accept_answer(pending, answer).unwrap();

            let inbox = Arc::new(Mutex::new(BrowserInbox::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let drop_every_nth_rtp = Arc::new(AtomicUsize::new(0));
            let send_close_on_drop = Arc::new(AtomicBool::new(false));

            let thread = {
                let inbox = Arc::clone(&inbox);
                let stop = Arc::clone(&stop);
                let drop_nth = Arc::clone(&drop_every_nth_rtp);
                let send_close = Arc::clone(&send_close_on_drop);
                std::thread::spawn(move || {
                    run_browser(rtc, socket, local, video_mid, inbox, stop, drop_nth, send_close);
                })
            };

            Self { inbox, stop, drop_every_nth_rtp, send_close_on_drop, thread: Some(thread) }
        }

        fn is_connected(&self) -> bool {
            self.inbox.lock().unwrap().connected
        }

        fn video(&self) -> Vec<ReceivedMedia> {
            self.inbox.lock().unwrap().video.clone()
        }

        fn audio(&self) -> Vec<ReceivedMedia> {
            self.inbox.lock().unwrap().audio.clone()
        }

        fn clear_media(&self) {
            let mut g = self.inbox.lock().unwrap();
            g.video.clear();
            g.audio.clear();
        }

        fn request_keyframe(&self, kind: KeyframeRequestKind) {
            self.inbox.lock().unwrap().pending_keyframe = Some(kind);
        }

        fn set_drop_every_nth_rtp(&self, nth: usize) {
            self.drop_every_nth_rtp.store(nth, Ordering::Release);
        }

        fn disconnect_cleanly(&mut self) {
            self.send_close_on_drop.store(true, Ordering::Release);
            self.stop.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    impl Drop for TestBrowser {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    // Re-export alias type for str0m's `SdpPendingOffer`.
    mod str0m_pending {
        pub use ferrocast_golive::str0m::change::SdpPendingOffer;
    }

    #[allow(clippy::too_many_arguments)]
    fn run_browser(
        mut rtc: Rtc,
        socket: UdpSocket,
        local: SocketAddr,
        video_mid: Mid,
        inbox: Arc<Mutex<BrowserInbox>>,
        stop: Arc<AtomicBool>,
        drop_every_nth_rtp: Arc<AtomicUsize>,
        send_close_on_drop: Arc<AtomicBool>,
    ) {
        let mut buf = vec![0u8; 2048];
        let mut rx_packets = 0usize;
        loop {
            if stop.load(Ordering::Acquire) {
                if send_close_on_drop.load(Ordering::Acquire) {
                    rtc.disconnect();
                    while let Ok(out) = rtc.poll_output() {
                        match out {
                            Output::Transmit(t) => {
                                let _ = socket.send_to(&t.contents, t.destination);
                            }
                            Output::Timeout(_) => break,
                            Output::Event(_) => {}
                        }
                    }
                } else {
                    rtc.disconnect();
                }
                return;
            }

            let timeout = loop {
                match rtc.poll_output().unwrap() {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) => {
                        let _ = socket.send_to(&t.contents, t.destination);
                    }
                    Output::Event(ev) => match ev {
                        Event::Connected => {
                            inbox.lock().unwrap().connected = true;
                        }
                        Event::MediaData(md) => {
                            record_media_data(&inbox, md);
                        }
                        Event::Closed => return,
                        _ => {}
                    },
                }
            };

            let pending_kf = inbox.lock().unwrap().pending_keyframe.take();
            if let Some(kind) = pending_kf
                && let Some(mut writer) = rtc.writer(video_mid)
            {
                let _ = writer.request_keyframe(None, kind);
                continue;
            }

            let now = Instant::now();
            let wait = timeout.saturating_duration_since(now).min(Duration::from_millis(10));
            if wait.is_zero() {
                let _ = rtc.handle_input(Input::Timeout(now));
                continue;
            }

            let _ = socket.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
            let input = match socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    let nth = drop_every_nth_rtp.load(Ordering::Acquire);
                    let is_rtp = n > 2 && (128..192).contains(&buf[0]) && !(64..96).contains(&(buf[1] & 0x7f));
                    if is_rtp && nth > 0 {
                        rx_packets += 1;
                        if rx_packets.is_multiple_of(nth) {
                            continue;
                        }
                    }
                    match buf[..n].try_into() {
                        Ok(contents) => Input::Receive(
                            Instant::now(),
                            Receive { proto: Protocol::Udp, source, destination: local, contents },
                        ),
                        Err(_) => continue,
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    Input::Timeout(Instant::now())
                }
                Err(_) => return,
            };
            if rtc.handle_input(input).is_err() {
                return;
            }
        }
    }

    fn record_media_data(inbox: &Arc<Mutex<BrowserInbox>>, md: MediaData) {
        let item = ReceivedMedia {
            codec: md.params.spec().codec,
            data: md.data.to_vec(),
            is_keyframe: md.is_keyframe(),
            media_time_micros: md.time.as_micros(),
            media_time_denom: md.time.denom(),
        };
        let mut g = inbox.lock().unwrap();
        if md.params.spec().codec.is_video() {
            g.video.push(item);
        } else {
            g.audio.push(item);
        }
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        cond()
    }

    /// Parses Annex B NAL units (`00 00 01` or `00 00 00 01` start codes) from H.264 access unit.
    fn annex_b_nals(mut data: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
                starts.push((i, 4));
                i += 4;
            } else if data[i..i + 3] == [0, 0, 1] {
                starts.push((i, 3));
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut out = Vec::new();
        for w in 0..starts.len() {
            let (s, len) = starts[w];
            let end = starts.get(w + 1).map_or(data.len(), |(ns, _)| *ns);
            if s + len < end {
                out.push(&data[s + len..end]);
            }
        }
        let _ = &mut data;
        out
    }

    fn write_test_wav_tone(path: &std::path::Path, secs: u32, hz: f64) {
        let rate = 48_000u32;
        let channels = 2u16;
        let frames = rate * secs;
        let data_bytes = frames * u32::from(channels) * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        wav.extend_from_slice(&(channels * 2).to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for n in 0..frames {
            let sample = (2.0 * std::f64::consts::PI * hz * f64::from(n) / f64::from(rate)).sin();
            let s = (sample * 12_000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
            wav.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, wav).unwrap();
    }

    #[derive(Debug)]
    struct TrackedOutput {
        inner: StageOutput,
        active_encoders: Arc<AtomicUsize>,
        seq_id: usize,
        events: Arc<Mutex<Vec<String>>>,
        keyframes: Arc<AtomicUsize>,
        kbps_updates: Arc<Mutex<Vec<(Instant, u32)>>>,
    }

    impl WatchOutputHandle for TrackedOutput {
        fn request_keyframe(&self) {
            self.keyframes.fetch_add(1, Ordering::Relaxed);
            self.inner.request_keyframe();
        }

        fn set_video_kbps(&self, kbps: u32) {
            self.kbps_updates.lock().unwrap().push((Instant::now(), kbps));
            self.inner.set_video_kbps(kbps);
        }
    }

    impl Drop for TrackedOutput {
        fn drop(&mut self) {
            self.active_encoders.fetch_sub(1, Ordering::AcqRel);
            self.events.lock().unwrap().push(format!("drop:{}", self.seq_id));
        }
    }

    type MainJob = Box<dyn FnOnce(&Stage) + Send>;

    struct StageWatchBackend {
        main_tx: std::sync::mpsc::Sender<MainJob>,
        main_thread_id: std::thread::ThreadId,
        active_encoders: Arc<AtomicUsize>,
        next_seq: AtomicUsize,
        events: Arc<Mutex<Vec<String>>>,
        keyframes: Arc<AtomicUsize>,
        kbps_updates: Arc<Mutex<Vec<(Instant, u32)>>>,
    }

    impl fmt::Debug for StageWatchBackend {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("StageWatchBackend").finish()
        }
    }

    impl StageWatchBackend {
        /// GitHub's Linux and Windows machines have no graphics or no H.264 encoder.
        async fn can_encode(&self) -> bool {
            let (tx, rx) = oneshot::channel();
            let _ = self.main_tx.send(Box::new(move |stage: &Stage| {
                let _ = tx.send(stage.ensure_engine().is_ok());
            }));
            rx.await.unwrap_or(false) && (cfg!(target_os = "macos") || ferrocore::ffenc::h264_encoder().is_some())
        }

        fn spawn(width: u32, height: u32, fps: u32) -> (Arc<Self>, tempfile::TempDir, JoinHandle<()>) {
            let dir = tempfile::tempdir().unwrap();
            let wav_path = dir.path().join("tone.wav");
            write_test_wav_tone(&wav_path, 3, 440.0);

            let (tx, rx) = std::sync::mpsc::channel::<MainJob>();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<std::thread::ThreadId, String>>();
            let wav_str = wav_path.to_string_lossy().into_owned();
            let handle = std::thread::spawn(move || {
                let stage = match Stage::new(Canvas { width, height, fps }, "Main") {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                if let Err(e) =
                    stage.add_source("Main", "color_source_v3", "Pic", &json!({ "color": 0xFF33_88CCu32 }), false)
                {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
                let _ = stage.add_source(
                    "Main",
                    "ffmpeg_source",
                    "Tone",
                    &json!({ "local_file": wav_str, "looping": true }),
                    false,
                );
                let _ = ready_tx.send(Ok(std::thread::current().id()));
                while let Ok(job) = rx.recv() {
                    job(&stage);
                }
            });

            let main_thread_id = ready_rx.recv().unwrap().unwrap();
            let backend = Arc::new(Self {
                main_tx: tx,
                main_thread_id,
                active_encoders: Arc::new(AtomicUsize::new(0)),
                next_seq: AtomicUsize::new(1),
                events: Arc::new(Mutex::new(Vec::new())),
                keyframes: Arc::new(AtomicUsize::new(0)),
                kbps_updates: Arc::new(Mutex::new(Vec::new())),
            });
            (backend, dir, handle)
        }
    }

    impl WatchBackend for StageWatchBackend {
        fn start_output(&self, hub: Arc<Hub>) -> WatchStartFuture<'_> {
            let main_tx = self.main_tx.clone();
            let main_id = self.main_thread_id;
            let active = Arc::clone(&self.active_encoders);
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let events = Arc::clone(&self.events);
            let keyframes = Arc::clone(&self.keyframes);
            let kbps_updates = Arc::clone(&self.kbps_updates);

            Box::pin(async move {
                let (res_tx, res_rx) = oneshot::channel();
                main_tx
                    .send(Box::new(move |stage: &Stage| {
                        assert_eq!(std::thread::current().id(), main_id, "watch_output must run on stage main thread");
                        let res = stage.watch_output(hub).map(|out| {
                            active.fetch_add(1, Ordering::AcqRel);
                            events.lock().unwrap().push(format!("start:{seq}"));
                            Box::new(TrackedOutput {
                                inner: out,
                                active_encoders: active,
                                seq_id: seq,
                                events,
                                keyframes,
                                kbps_updates,
                            }) as Box<dyn WatchOutputHandle>
                        });
                        let _ = res_tx.send(res.map_err(|e| e.to_string()));
                    }))
                    .map_err(|_| "Stage main thread stopped".to_string())?;
                res_rx.await.map_err(|_| "Stage reply cancelled".to_string())?
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn end_to_end_real_encoder_watcher_str0m_client() {
        let (backend, _dir, _stage_thread) = StageWatchBackend::spawn(1280, 720, 60);
        if !backend.can_encode().await {
            eprintln!("skipped: no graphics or no H.264 encoder here");
            return;
        }
        let pw = ProducerWatch::new(backend.clone());
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 0, "nothing encodes when nobody watches");
        assert!(!pw.watching());

        let (rtc, pending, sock, local, vmid, offer) = TestBrowser::start_pair();
        let cpu_before = ferrocast_studio::system::usage().0;
        let answer = pw.start_on(&offer, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).await.unwrap();
        let browser = TestBrowser::complete(rtc, pending, sock, local, vmid, &answer);

        assert!(wait_until(Duration::from_secs(4), || pw.watching()
            && browser.is_connected()
            && pw.status().connected));
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 1);

        // Wait for both H.264 Baseline frames and Opus audio packets to arrive.
        assert!(
            wait_until(Duration::from_secs(4), || browser.video().len() >= 12 && browser.audio().len() >= 10),
            "timed out waiting for media: video={} audio={}",
            browser.video().len(),
            browser.audio().len()
        );
        let cpu_during = ferrocast_studio::system::usage().0;
        eprintln!("ProducerWatch CPU sample: before={cpu_before:.1}% during={cpu_during:.1}%");

        let video = browser.video();
        let audio = browser.audio();
        assert!(video[0].is_keyframe, "decode must start with a keyframe");

        // Verify SPS says H.264 Baseline (`profile_idc == 66`) and timestamps never reorder.
        let mut saw_baseline_sps = false;
        for (i, frame) in video.iter().enumerate() {
            assert_eq!(frame.codec, Codec::H264);
            for nal in annex_b_nals(&frame.data) {
                if nal[0] & 0x1F == 7 && nal.len() >= 2 {
                    assert_eq!(nal[1], 66, "SPS must signal Baseline (66), got {}", nal[1]);
                    saw_baseline_sps = true;
                }
            }
            if i > 0 {
                assert!(
                    frame.media_time_micros >= video[i - 1].media_time_micros,
                    "timestamps must never reorder: frame {i} {} < {}",
                    frame.media_time_micros,
                    video[i - 1].media_time_micros
                );
            }
        }
        assert!(saw_baseline_sps, "expected SPS NAL unit in received H.264 keyframe");

        // Verify audio arrives as 48 kHz Opus packets.
        for (i, pkt) in audio.iter().enumerate() {
            assert_eq!(pkt.codec, Codec::Opus);
            assert_eq!(pkt.media_time_denom, 48_000);
            assert!(!pkt.data.is_empty());
            if i > 0 {
                assert!(pkt.media_time_micros >= audio[i - 1].media_time_micros);
            }
        }

        // Verify PLI keyframe-on-demand reaches encoder.
        let kf_before = backend.keyframes.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1050));
        browser.request_keyframe(KeyframeRequestKind::Pli);
        assert!(wait_until(Duration::from_secs(2), || backend.keyframes.load(Ordering::Relaxed) > kf_before));

        // Blank stops both video and audio before blank(true) returns!
        pw.blank(true);
        // What was sent just before is still on its way to the browser, longer on a busy PC.
        std::thread::sleep(Duration::from_millis(250));
        browser.clear_media();
        std::thread::sleep(Duration::from_millis(450));
        assert!(browser.video().is_empty(), "blank(true) must stop video before returning");
        assert!(browser.audio().is_empty(), "blank(true) must stop audio before returning");

        // Unblank resumes both, starting video with a keyframe.
        pw.blank(false);
        assert!(
            wait_until(Duration::from_secs(3), || !browser.video().is_empty() && !browser.audio().is_empty()),
            "media must resume after blank(false)"
        );
        assert!(browser.video()[0].is_keyframe, "unblanked video must start with a keyframe");

        // Simulate packet loss on UDP so str0m TWCC BWE drops target bitrate below 800 kbps.
        browser.set_drop_every_nth_rtp(4);
        let kbps_changed = wait_until(Duration::from_secs(5), || !backend.kbps_updates.lock().unwrap().is_empty());
        assert!(kbps_changed, "expected BWE target bitrate update on encoder");
        let updates = backend.kbps_updates.lock().unwrap().clone();
        assert!(
            updates.iter().all(|(_, k)| (WATCH_MIN_KBPS..=WATCH_MAX_KBPS).contains(k) && *k != WATCH_START_KBPS),
            "bitrate updates must stay clamped in 250..=1500: {updates:?}"
        );
        for w in updates.windows(2) {
            assert!(
                w[1].0.duration_since(w[0].0) >= Duration::from_millis(900),
                "bitrate updates must be at most once per second: {:?}",
                w[1].0.duration_since(w[0].0)
            );
        }

        // Stop ends the encoder completely.
        pw.stop();
        assert!(!pw.watching());
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 0, "stop() must end encoder");

        // Replacing session via new start ends any prior session first.
        let (r1, p1, s1, l1, v1, o1) = TestBrowser::start_pair();
        let a1 = pw.start_on(&o1, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).await.unwrap();
        let _b1 = TestBrowser::complete(r1, p1, s1, l1, v1, &a1);
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 1);

        let (r2, p2, s2, l2, v2, o2) = TestBrowser::start_pair();
        let a2 = pw.start_on(&o2, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).await.unwrap();
        let mut b2 = TestBrowser::complete(r2, p2, s2, l2, v2, &a2);
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 1, "new start must replace old session cleanly");

        // Check browser disconnect tears down output within 2 s after `status().ended`.
        assert!(wait_until(Duration::from_secs(3), || b2.is_connected() && pw.status().connected));
        b2.disconnect_cleanly();
        drop(b2);
        let ended_deadline = Instant::now() + Duration::from_secs(20);
        let mut ended_at: Option<Instant> = None;
        while Instant::now() < ended_deadline {
            if ended_at.is_none() && pw.status().ended {
                ended_at = Some(Instant::now());
            }
            if backend.active_encoders.load(Ordering::Acquire) == 0 && pw.status().ended {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let ended_at = ended_at.expect("Watcher must mark status().ended after browser vanishes (GONE_AFTER=15s)");
        assert!(
            wait_until(Duration::from_secs(2), || backend.active_encoders.load(Ordering::Acquire) == 0),
            "output must be removed within 2 s after status().ended (elapsed {:?})",
            ended_at.elapsed()
        );
        assert!(ended_at.elapsed() <= Duration::from_secs(2));
        assert!(!pw.watching());
        assert!(pw.status().ended);

        drop(browser);
        pw.stop();
        assert_eq!(backend.active_encoders.load(Ordering::Acquire), 0);
        let events = backend.events.lock().unwrap().clone();
        // Verify sequential lifecycle: each previous session dropped before the next started.
        assert!(events.len() >= 6, "unexpected lifecycle sequence: {events:?}");
        for pair in events.chunks(2) {
            assert!(
                pair[0].starts_with("start:") && pair[1].starts_with("drop:"),
                "expected start/drop order: {events:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn watcher_accept_does_not_block_async_worker_or_main_thread() {
        // Test with an invalid-but-slow or standard offer: even with 1 Tokio worker thread, a concurrent
        // async task yields and resolves while `pw.start_on` awaits `accept` + `start_output`.
        #[derive(Debug)]
        struct NoopBackend;
        impl WatchBackend for NoopBackend {
            fn start_output(&self, _hub: Arc<Hub>) -> WatchStartFuture<'_> {
                Box::pin(async { Err("intentional stop".to_string()) })
            }
        }
        let pw = ProducerWatch::new(Arc::new(NoopBackend));
        let (_r, _p, _s, _l, _v, offer) = TestBrowser::start_pair();

        let (ping_tx, ping_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = ping_tx.send(());
        });
        let res = pw.start(&offer).await;
        assert!(res.is_err());
        assert!(ping_rx.await.is_ok(), "single async worker must stay free while start() awaits");
    }

    /// The Studio left the private scene while the output was still opening: the friend sees the
    /// picture, not black for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unblanked_while_opening_it_is_not_left_black() {
        #[derive(Debug)]
        struct NoOutput;
        impl WatchOutputHandle for NoOutput {
            fn request_keyframe(&self) {}
            fn set_video_kbps(&self, _kbps: u32) {}
        }
        #[derive(Debug, Default)]
        struct SlowBackend {
            opening: Notify,
            go_on: Notify,
        }
        impl WatchBackend for SlowBackend {
            fn start_output(&self, _hub: Arc<Hub>) -> WatchStartFuture<'_> {
                Box::pin(async {
                    self.opening.notify_one();
                    self.go_on.notified().await;
                    Ok(Box::new(NoOutput) as Box<dyn WatchOutputHandle>)
                })
            }
        }
        for (during, after) in [(false, false), (true, true)] {
            let backend = Arc::new(SlowBackend::default());
            let pw = ProducerWatch::new(backend.clone());
            let (_r, _p, _s, _l, _v, offer) = TestBrowser::start_pair();
            pw.blank(!during);
            let starting = pw.clone();
            let start =
                tokio::spawn(async move { starting.start_on(&offer, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).await });
            backend.opening.notified().await;
            pw.blank(during);
            backend.go_on.notify_one();
            start.await.unwrap().unwrap();
            let blanked = {
                let st = pw.inner.state.lock().unwrap();
                st.active.as_ref().expect("a session").watcher.blanked()
            };
            assert_eq!(blanked, after);
            pw.stop();
        }
    }
}
