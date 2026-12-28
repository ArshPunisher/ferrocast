//! Sending half of Ferrocast's Producer Seat: answers a browser's recvonly WebRTC offer and
//! streams the program's H.264 video (Constrained Baseline / Baseline, packetization-mode=1) and
//! Opus audio straight from this PC using str0m.

mod h264;
mod queue;
mod sdp;

#[cfg(test)]
mod tests;

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::bwe::BweKind;
use str0m::media::{Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc};

use crate::{GONE_AFTER, GuestError};

use h264::normalize_to_annex_b;
use queue::{
    AudioPop, BitrateController, KeyframeGate, MAX_AUDIO_PACKET_BYTES, MediaQueues, SendMeter, VideoPushOutcome,
};
use sdp::{INITIAL_BITRATE_KBPS, Negotiated, prepare_session, prepare_session_with};

/// Sentinel stored in `Shared::rtt_ms` before any round-trip measurement arrives.
const RTT_UNKNOWN: u64 = u64::MAX;

/// What's known of a producer's watch connection now.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Status {
    /// ICE, DTLS, and SRTP are up and the browser is reachable.
    pub connected: bool,
    /// The connection ended (browser closed, unreachable for 15 s, or `Watcher` dropped).
    pub ended: bool,
    /// Media bitrate currently being sent over the network, in kbps.
    pub kbps: u32,
    /// Frames or audio packets dropped locally because the send queue fell behind.
    pub lost_frames: u64,
    /// Cumulative RTP packets reported lost by the browser in RTCP receiver reports.
    pub lost_packets: u64,
    /// Round-trip time to the browser in milliseconds, if known.
    pub rtt_ms: Option<u32>,
}

#[derive(Debug)]
struct Shared {
    connected: AtomicBool,
    ended: AtomicBool,
    stop: AtomicBool,
    blank: AtomicBool,
    blank_seq: AtomicU64,
    sleeping: AtomicBool,
    kbps: AtomicU32,
    target_kbps: AtomicU32,
    lost_frames: AtomicU64,
    lost_packets: AtomicU64,
    rtt_ms: AtomicU64,
    keyframe: KeyframeGate,
    /// Held by the worker only while polling str0m and sending on the socket (never while waiting on
    /// `recv_from`), and briefly by `blank()` so no queued program RTP packet leaves after return.
    tx_gate: Mutex<()>,
    queues: Mutex<MediaQueues>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            connected: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            blank: AtomicBool::new(false),
            blank_seq: AtomicU64::new(0),
            sleeping: AtomicBool::new(false),
            kbps: AtomicU32::new(0),
            target_kbps: AtomicU32::new(INITIAL_BITRATE_KBPS),
            lost_frames: AtomicU64::new(0),
            lost_packets: AtomicU64::new(0),
            rtt_ms: AtomicU64::new(RTT_UNKNOWN),
            keyframe: KeyframeGate::default(),
            tx_gate: Mutex::new(()),
            queues: Mutex::new(MediaQueues::default()),
        }
    }
}

/// Non-blocking UDP wakeup signal to interrupt the worker's `recv_from` immediately on new
/// media, `blank()`, or `Drop`.
#[derive(Debug)]
struct WakeSignal {
    sender: Option<UdpSocket>,
    target: SocketAddr,
    sender_addr: Option<SocketAddr>,
}

impl WakeSignal {
    fn new(target: SocketAddr) -> Self {
        let sender = UdpSocket::bind((target.ip(), 0)).ok().and_then(|s| {
            s.set_nonblocking(true).ok()?;
            Some(s)
        });
        let sender_addr = sender.as_ref().and_then(|s| s.local_addr().ok());
        Self { sender, target, sender_addr }
    }

    fn wake(&self) {
        if let Some(s) = &self.sender {
            let _ = s.send_to(&[0], self.target);
        }
    }
}

/// One producer browser watching the program over WebRTC (`sendonly` H.264 + Opus).
///
/// Dropping `Watcher` disconnects immediately and joins its worker thread.
#[derive(Debug)]
pub struct Watcher {
    shared: Arc<Shared>,
    born: Instant,
    wake: WakeSignal,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    /// Answers a browser's recvonly WebRTC offer (`{"type":"offer","sdp":…}`) with one H.264
    /// video m-line (constrained baseline / baseline, `packetization-mode=1`) and one Opus audio
    /// m-line, starting the sender on its own thread.
    ///
    /// `host` is the local IP to bind (`None` picks the computer's default route via
    /// [`crate::local_address`]). Host and (when non-loopback) STUN server-reflexive candidates are
    /// added to the answer.
    pub fn accept(offer_json: &str, host: Option<IpAddr>) -> Result<(String, Self), GuestError> {
        let (negotiated, socket) = prepare_session(offer_json, host)?;
        Self::spawn_worker(negotiated, socket, GONE_AFTER)
    }

    /// Like [`Watcher::accept`], using a UDP socket already bound by the caller.
    pub fn accept_with(offer_json: &str, socket: UdpSocket) -> Result<(String, Self), GuestError> {
        let negotiated = prepare_session_with(offer_json, &socket)?;
        Self::spawn_worker(negotiated, socket, GONE_AFTER)
    }

    #[cfg(test)]
    pub(crate) fn accept_with_gone_after(
        offer_json: &str,
        socket: UdpSocket,
        gone_after: Duration,
    ) -> Result<(String, Self), GuestError> {
        let negotiated = prepare_session_with(offer_json, &socket)?;
        Self::spawn_worker(negotiated, socket, gone_after)
    }

    fn spawn_worker(
        negotiated: Negotiated,
        socket: UdpSocket,
        gone_after: Duration,
    ) -> Result<(String, Self), GuestError> {
        let local = socket.local_addr()?;
        let wake = WakeSignal::new(local);
        let wake_addr = wake.sender_addr;
        let shared = Arc::new(Shared::default());
        let born = Instant::now();
        let s = Arc::clone(&shared);
        let answer_json = negotiated.answer_json.clone();

        let thread = std::thread::Builder::new().name("ferrocast-watch".into()).spawn(move || {
            let mut worker = Worker::new(negotiated, socket, local, wake_addr, s.clone(), born, gone_after);
            if let Err(e) = worker.run() {
                tracing::info!(error = %e, "producer watch connection ended");
            }
            s.ended.store(true, Ordering::Release);
            s.connected.store(false, Ordering::Release);
            s.kbps.store(0, Ordering::Relaxed);
            if let Ok(mut q) = s.queues.lock() {
                q.set_blank(true);
            }
        })?;

        Ok((answer_json, Self { shared, born, wake, thread: Some(thread) }))
    }

    /// Queues an encoded H.264 access unit (`Annex B` or `AVCC`) captured at `capture`.
    ///
    /// Never blocks the caller and bounds memory by dropping queued pictures up to the next
    /// keyframe when behind, asking the encoder for a keyframe when frames are dropped.
    pub fn send_video(&self, frame: &[u8], capture: Instant, key: bool) {
        if self.shared.ended.load(Ordering::Acquire) || self.shared.blank.load(Ordering::Acquire) {
            return;
        }
        // Fast check before copying/converting so orphan P-frames avoid allocation.
        if !key
            && let Ok(q) = self.shared.queues.lock()
            && q.is_blank_or_awaiting_non_key(false)
        {
            return;
        }

        let Some(annex_b) = normalize_to_annex_b(frame) else {
            return;
        };

        let outcome = {
            let Ok(mut q) = self.shared.queues.lock() else { return };
            q.push_video(annex_b, capture, key, Instant::now())
        };

        match outcome {
            VideoPushOutcome::Queued => self.wake_worker(),
            VideoPushOutcome::Dropped { count, ask_keyframe } => {
                if count > 0 {
                    self.shared.lost_frames.fetch_add(count, Ordering::Relaxed);
                }
                if ask_keyframe {
                    self.shared.keyframe.trigger();
                }
                self.wake_worker();
            }
            VideoPushOutcome::Discarded => {}
        }
    }

    /// Queues an encoded Opus packet captured at `capture`.
    ///
    /// Never blocks the caller and keeps a short bounded queue by dropping oldest packets first.
    pub fn send_audio(&self, packet: &[u8], capture: Instant) {
        if self.shared.ended.load(Ordering::Acquire) || self.shared.blank.load(Ordering::Acquire) {
            return;
        }
        if packet.is_empty() || packet.len() > MAX_AUDIO_PACKET_BYTES {
            return;
        }

        let data: Arc<[u8]> = Arc::from(packet);
        let dropped = {
            let Ok(mut q) = self.shared.queues.lock() else { return };
            q.push_audio(data, capture)
        };
        if dropped > 0 {
            self.shared.lost_frames.fetch_add(dropped, Ordering::Relaxed);
        }
        self.wake_worker();
    }

    /// Cheap lock-free check returning `true` (at most once per second) when the encoder should
    /// produce a keyframe (browser PLI/FIR, new or recovered connection, queue drop, or unblank).
    pub fn keyframe_wanted(&self) -> bool {
        self.shared.keyframe.take(self.born)
    }

    /// Current encoder video bitrate target in kbps (`250..=1500`), dropping immediately on
    /// congestion and climbing gradually when bandwidth recovers.
    pub fn target_bitrate_kbps(&self) -> u32 {
        self.shared.target_kbps.load(Ordering::Relaxed)
    }

    /// Blanks or unblanks program media (`P5`).
    ///
    /// While `true`, no picture or sound leaves the crate (including anything still queued) from
    /// the moment this call returns. When turned off, video resumes only on a keyframe.
    pub fn blank(&self, blanked: bool) {
        let _tx_guard = self.shared.tx_gate.lock();
        self.shared.blank.store(blanked, Ordering::Release);
        if blanked {
            self.shared.blank_seq.fetch_add(1, Ordering::AcqRel);
            self.shared.kbps.store(0, Ordering::Relaxed);
        }
        if let Ok(mut q) = self.shared.queues.lock() {
            q.set_blank(blanked);
        }
        if !blanked {
            self.shared.keyframe.trigger();
        }
        drop(_tx_guard);
        self.wake.wake();
    }

    /// Whether the picture and sound are held back right now.
    pub fn blanked(&self) -> bool {
        self.shared.blank.load(Ordering::Acquire)
    }

    /// Snapshot of connection state, bitrate, packet/frame loss, and round-trip time.
    pub fn status(&self) -> Status {
        let s = &self.shared;
        let rtt_raw = s.rtt_ms.load(Ordering::Relaxed);
        Status {
            connected: s.connected.load(Ordering::Acquire),
            ended: s.ended.load(Ordering::Acquire),
            kbps: s.kbps.load(Ordering::Relaxed),
            lost_frames: s.lost_frames.load(Ordering::Relaxed),
            lost_packets: s.lost_packets.load(Ordering::Relaxed),
            rtt_ms: (rtt_raw != RTT_UNKNOWN).then_some(u32::try_from(rtt_raw).unwrap_or(u32::MAX)),
        }
    }

    fn wake_worker(&self) {
        if self.shared.sleeping.swap(false, Ordering::SeqCst) {
            self.wake.wake();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.sleeping.store(false, Ordering::SeqCst);
        self.wake.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Worker {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    wake_addr: Option<SocketAddr>,
    video_mid: Mid,
    video_pt: Pt,
    audio_mid: Mid,
    audio_pt: Pt,
    shared: Arc<Shared>,
    gone_after: Duration,
    bitrate: BitrateController,
    send_meter: SendMeter,
    seen_blank_seq: u64,
    draining_pre_blank: bool,
    was_connected: bool,
    lost_since: Option<Instant>,
    last_peer_rx: Instant,
    video_lost_packets: u64,
    audio_lost_packets: u64,
    buf: Vec<u8>,
}

impl Worker {
    fn new(
        negotiated: Negotiated,
        socket: UdpSocket,
        local: SocketAddr,
        wake_addr: Option<SocketAddr>,
        shared: Arc<Shared>,
        born: Instant,
        gone_after: Duration,
    ) -> Self {
        Self {
            rtc: negotiated.rtc,
            socket,
            local,
            wake_addr,
            video_mid: negotiated.video_mid,
            video_pt: negotiated.video_pt,
            audio_mid: negotiated.audio_mid,
            audio_pt: negotiated.audio_pt,
            shared,
            gone_after,
            bitrate: BitrateController::new(born),
            send_meter: SendMeter::default(),
            seen_blank_seq: 0,
            draining_pre_blank: false,
            was_connected: false,
            lost_since: None,
            last_peer_rx: born,
            video_lost_packets: 0,
            audio_lost_packets: 0,
            buf: vec![0u8; 2048],
        }
    }

    fn run(&mut self) -> Result<(), str0m::RtcError> {
        loop {
            if self.shared.stop.load(Ordering::Acquire) {
                self.rtc.disconnect();
                return Ok(());
            }

            self.sync_blank_drain_state();

            let mut timeout = match self.drain_outputs()? {
                Some(t) => t,
                None => return Ok(()),
            };

            let now = Instant::now();
            if timeout <= now {
                self.rtc.handle_input(Input::Timeout(now))?;
                timeout = match self.drain_outputs()? {
                    Some(t) => t,
                    None => return Ok(()),
                };
            }

            if !self.rtc.is_alive() || self.shared.stop.load(Ordering::Acquire) {
                self.rtc.disconnect();
                return Ok(());
            }

            if self.lost_since.is_some_and(|t| t.elapsed() >= self.gone_after)
                || self.last_peer_rx.elapsed() >= self.gone_after
            {
                self.rtc.disconnect();
                return Ok(());
            }

            // If `blank()` fired concurrently while draining, loop to suppress & drain before sending.
            if self.shared.blank_seq.load(Ordering::Acquire) != self.seen_blank_seq {
                continue;
            }
            self.finish_pre_blank_drain_if_empty();

            let cur_blank = self.shared.blank.load(Ordering::Acquire);
            let can_send = self.rtc.is_connected() && !cur_blank && !self.draining_pre_blank;

            if can_send && self.try_write_one_media()? {
                // Obey str0m's single-mutation invariant: loop back to drain_outputs immediately.
                continue;
            }

            let now = Instant::now();
            self.shared.kbps.store(if cur_blank { 0 } else { self.send_meter.kbps(now) }, Ordering::Relaxed);

            let mut next_wake = timeout.min(now + Duration::from_millis(50));
            if can_send
                && let Ok(q) = self.shared.queues.lock()
                && let Some(audio_at) = q.next_audio_wake()
            {
                next_wake = next_wake.min(audio_at);
            }

            let wait = next_wake.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                continue;
            }

            self.shared.sleeping.store(true, Ordering::SeqCst);
            let has_work = self.shared.stop.load(Ordering::Acquire)
                || self.shared.blank_seq.load(Ordering::Acquire) != self.seen_blank_seq
                || (can_send && self.has_ready_queued_media());
            if has_work {
                self.shared.sleeping.store(false, Ordering::SeqCst);
                continue;
            }

            self.socket.set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
            let recv_res = self.socket.recv_from(&mut self.buf);
            self.shared.sleeping.store(false, Ordering::SeqCst);

            match recv_res {
                Ok((n, source)) => {
                    if self.wake_addr == Some(source) {
                        continue;
                    }
                    let recv_now = Instant::now();
                    if let Ok(contents) = self.buf[..n].try_into() {
                        let input = Input::Receive(
                            recv_now,
                            Receive { proto: Protocol::Udp, source, destination: self.local, contents },
                        );
                        if self.rtc.accepts(&input) {
                            self.last_peer_rx = recv_now;
                            self.rtc.handle_input(input)?;
                        }
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => {
                    tracing::debug!(error = %e, "a watcher packet couldn't be read");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn sync_blank_drain_state(&mut self) {
        let cur_blank = self.shared.blank.load(Ordering::Acquire);
        let cur_seq = self.shared.blank_seq.load(Ordering::Acquire);
        if cur_seq != self.seen_blank_seq {
            self.seen_blank_seq = cur_seq;
            self.send_meter.clear();
            self.shared.kbps.store(0, Ordering::Relaxed);
            if self.stream_queued_packets(self.video_mid) > 0 || self.stream_queued_packets(self.audio_mid) > 0 {
                self.draining_pre_blank = true;
            } else {
                self.reset_rtx_caches();
            }
        }
        if cur_blank {
            self.send_meter.clear();
            self.shared.kbps.store(0, Ordering::Relaxed);
        }
        self.finish_pre_blank_drain_if_empty();
    }

    fn finish_pre_blank_drain_if_empty(&mut self) {
        if self.draining_pre_blank
            && self.stream_queued_packets(self.video_mid) == 0
            && self.stream_queued_packets(self.audio_mid) == 0
        {
            self.draining_pre_blank = false;
            self.reset_rtx_caches();
        }
    }

    fn reset_rtx_caches(&mut self) {
        if let Some(stream) = self.rtc.direct_api().stream_tx_by_mid(self.video_mid, None) {
            stream.set_rtx_cache(1000, Duration::from_secs(3), Some(0.15));
        }
        if let Some(stream) = self.rtc.direct_api().stream_tx_by_mid(self.audio_mid, None) {
            stream.set_rtx_cache(50, Duration::from_secs(3), Some(0.15));
        }
    }

    fn stream_queued_packets(&mut self, mid: Mid) -> usize {
        self.rtc.direct_api().stream_tx_by_mid(mid, None).and_then(|s| s.queue_info()).map_or(0, |q| q.packet_count())
    }

    fn has_ready_queued_media(&mut self) -> bool {
        let now = Instant::now();
        let video_ready = self.stream_queued_packets(self.video_mid) == 0;
        let Ok(q) = self.shared.queues.lock() else {
            return false;
        };
        q.has_ready_audio(now) || (video_ready && q.has_video())
    }

    fn try_write_one_media(&mut self) -> Result<bool, str0m::RtcError> {
        let now = Instant::now();
        let audio_action = {
            let Ok(mut q) = self.shared.queues.lock() else {
                return Ok(false);
            };
            q.pop_audio_ready(now)
        };
        if let AudioPop::Ready { data, capture, rtp_time } = audio_action {
            let wallclock = capture.min(now);
            if let Some(writer) = self.rtc.writer(self.audio_mid)
                && let Err(e) = writer.write(self.audio_pt, wallclock, rtp_time, data)
            {
                tracing::debug!(error = %e, "watcher failed to write audio packet");
            }
            return Ok(true);
        }

        if self.stream_queued_packets(self.video_mid) == 0 {
            let maybe_video = {
                let Ok(mut q) = self.shared.queues.lock() else {
                    return Ok(false);
                };
                q.pop_video()
            };
            if let Some((data, capture, rtp_time)) = maybe_video {
                let wallclock = capture.min(now);
                if let Some(writer) = self.rtc.writer(self.video_mid)
                    && let Err(e) = writer.write(self.video_pt, wallclock, rtp_time, data)
                {
                    tracing::debug!(error = %e, "watcher failed to write video frame");
                }
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Drains `rtc.poll_output()` until `Output::Timeout`. Returns `Ok(None)` when the session
    /// closed cleanly.
    fn drain_outputs(&mut self) -> Result<Option<Instant>, str0m::RtcError> {
        let shared = Arc::clone(&self.shared);
        let _tx_guard = shared.tx_gate.lock();
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(t) => return Ok(Some(t)),
                Output::Transmit(t) => {
                    let suppress_rtp = self.shared.blank.load(Ordering::Acquire)
                        || self.shared.blank_seq.load(Ordering::Acquire) != self.seen_blank_seq
                        || self.draining_pre_blank;
                    let is_rtp = is_rtp_datagram(&t.contents);
                    if suppress_rtp && is_rtp {
                        continue;
                    }
                    if is_rtp {
                        let now = Instant::now();
                        self.send_meter.record(now, t.contents.len());
                        self.shared.kbps.store(self.send_meter.kbps(now), Ordering::Relaxed);
                    }
                    if let Err(e) = self.socket.send_to(&t.contents, t.destination) {
                        tracing::debug!(error = %e, "watcher packet wasn't sent");
                    }
                }
                Output::Event(ev) => {
                    if !self.handle_event(ev) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn handle_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Connected => {
                if self.rtc.is_connected() && !self.was_connected {
                    self.was_connected = true;
                    self.shared.connected.store(true, Ordering::Release);
                    self.lost_since = None;
                    self.shared.keyframe.trigger();
                }
            }
            Event::IceConnectionStateChange(state) => match state {
                IceConnectionState::Connected | IceConnectionState::Completed => {
                    self.lost_since = None;
                    if self.rtc.is_connected() && !self.was_connected {
                        self.was_connected = true;
                        self.shared.connected.store(true, Ordering::Release);
                        self.shared.keyframe.trigger();
                    }
                }
                IceConnectionState::Disconnected => {
                    self.was_connected = false;
                    self.shared.connected.store(false, Ordering::Release);
                    self.lost_since.get_or_insert_with(Instant::now);
                    if let Ok(mut q) = self.shared.queues.lock() {
                        q.reset_audio_pace();
                    }
                }
                _ => {}
            },
            Event::Closed => {
                self.was_connected = false;
                self.shared.connected.store(false, Ordering::Release);
                return false;
            }
            Event::KeyframeRequest(_) => {
                self.shared.keyframe.trigger();
            }
            Event::EgressBitrateEstimate(kind) => match kind {
                BweKind::Twcc { estimate, can_probe: true } | BweKind::Remb { estimate, .. } => {
                    let kbps = self.bitrate.update(estimate, Instant::now());
                    self.shared.target_kbps.store(kbps, Ordering::Relaxed);
                }
                BweKind::Twcc { can_probe: false, .. } | _ => {}
            },
            Event::PeerStats(stats) => {
                let rtt = stats
                    .rtt
                    .or_else(|| stats.selected_candidate_pair.as_ref().and_then(|p| p.current_round_trip_time));
                if let Some(rtt) = rtt {
                    let ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX - 1);
                    self.shared.rtt_ms.store(ms, Ordering::Relaxed);
                }
            }
            Event::MediaEgressStats(stats) => {
                if let Some(remote) = stats.remote {
                    if stats.mid == self.video_mid {
                        self.video_lost_packets = remote.packets_lost;
                    } else if stats.mid == self.audio_mid {
                        self.audio_lost_packets = remote.packets_lost;
                    }
                    self.shared
                        .lost_packets
                        .store(self.video_lost_packets.saturating_add(self.audio_lost_packets), Ordering::Relaxed);
                }
                if let Some(rtt) = stats.rtt {
                    let ms = u64::try_from(rtt.as_millis()).unwrap_or(u64::MAX - 1);
                    self.shared.rtt_ms.store(ms, Ordering::Relaxed);
                }
            }
            _ => {}
        }
        true
    }
}

/// Identifies RTP/SRTP datagrams in RFC 5764 + RFC 5761 multiplexed traffic so STUN, DTLS, and
/// RTCP keepalives continue flowing even while program media is blanked.
fn is_rtp_datagram(bytes: &[u8]) -> bool {
    bytes.len() > 2 && (128..192).contains(&bytes[0]) && !(64..96).contains(&(bytes[1] & 0x7f))
}
