use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::change::SdpAnswer;
use str0m::media::{KeyframeRequestKind, MediaData, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc};

use super::h264::normalize_to_annex_b;
use super::queue::{BitrateController, MAX_AUDIO_QUEUE, MAX_VIDEO_QUEUE, MediaQueues, VideoPushOutcome};
use super::sdp::{MAX_BITRATE_KBPS, MIN_BITRATE_KBPS};
use super::*;

#[derive(Debug, Clone)]
struct ReceivedItem {
    data: Vec<u8>,
    is_keyframe: bool,
    media_time_micros: u64,
    media_time_denom: u32,
    arrived_at: Instant,
}

#[derive(Default)]
struct BrowserInbox {
    connected: bool,
    video: Vec<ReceivedItem>,
    audio: Vec<ReceivedItem>,
    pending_keyframe: Option<KeyframeRequestKind>,
}

struct TestBrowser {
    inbox: Arc<Mutex<BrowserInbox>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestBrowser {
    fn connect_default() -> (Watcher, String, Self) {
        Self::connect_with_cfg(Rtc::builder(), GONE_AFTER)
    }

    fn connect_with_gone_after(gone_after: Duration) -> (Watcher, String, Self) {
        Self::connect_with_cfg(Rtc::builder(), gone_after)
    }

    fn connect_with_cfg(cfg: str0m::RtcConfig, gone_after: Duration) -> (Watcher, String, Self) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let local = socket.local_addr().unwrap();
        let mut rtc = cfg.build(Instant::now());
        rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());

        let mut changes = rtc.sdp_api();
        let video_mid = changes.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
        let _audio_mid = changes.add_media(MediaKind::Audio, str0m::media::Direction::RecvOnly, None, None, None);
        let (offer, pending) = changes.apply().unwrap();
        let offer_json = serde_json::to_string(&offer).unwrap();

        let watcher_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (answer_json, watcher) = Watcher::accept_with_gone_after(&offer_json, watcher_socket, gone_after).unwrap();

        let answer: SdpAnswer = serde_json::from_str(&answer_json).unwrap();
        rtc.sdp_api().accept_answer(pending, answer).unwrap();

        let inbox = Arc::new(Mutex::new(BrowserInbox::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let inbox_c = Arc::clone(&inbox);
        let stop_c = Arc::clone(&stop);

        let thread = std::thread::spawn(move || {
            run_browser(rtc, socket, local, video_mid, inbox_c, stop_c);
        });

        let browser = Self { inbox, stop, thread: Some(thread) };
        assert!(wait_until(Duration::from_secs(3), || watcher.status().connected && browser.is_connected()));
        (watcher, answer_json, browser)
    }

    fn is_connected(&self) -> bool {
        self.inbox.lock().unwrap().connected
    }

    fn video(&self) -> Vec<ReceivedItem> {
        self.inbox.lock().unwrap().video.clone()
    }

    fn audio(&self) -> Vec<ReceivedItem> {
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
}

impl Drop for TestBrowser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run_browser(
    mut rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    video_mid: Mid,
    inbox: Arc<Mutex<BrowserInbox>>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = vec![0u8; 2048];
    loop {
        if stop.load(Ordering::Acquire) {
            rtc.disconnect();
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
            if rtc.handle_input(Input::Timeout(now)).is_err() {
                return;
            }
            continue;
        }

        let _ = socket.set_read_timeout(Some(wait.max(Duration::from_millis(1))));
        let input = match socket.recv_from(&mut buf) {
            Ok((n, source)) => match buf[..n].try_into() {
                Ok(contents) => Input::Receive(
                    Instant::now(),
                    Receive { proto: Protocol::Udp, source, destination: local, contents },
                ),
                Err(_) => continue,
            },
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
    let item = ReceivedItem {
        data: md.data.to_vec(),
        is_keyframe: md.is_keyframe(),
        media_time_micros: md.time.as_micros(),
        media_time_denom: md.time.denom(),
        arrived_at: Instant::now(),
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
        std::thread::sleep(Duration::from_millis(5));
    }
    cond()
}

fn encode_tag(seq: u32) -> [u8; 6] {
    // High bit set on spacer bytes so H.264 RBSP payloads never collide with Annex B 00 00 01 start codes.
    let [b0, b1, b2, b3] = seq.to_be_bytes();
    [0x80, b0, 0x80 | b1, b2, 0x80, b3]
}

fn decode_tag(bytes: &[u8]) -> u32 {
    let tail = &bytes[bytes.len() - 6..];
    u32::from_be_bytes([tail[1], tail[2] & 0x7f, tail[3], tail[5]])
}

fn make_sps_pps_idr_nalus(seq: u32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    // Valid Constrained Baseline Level 3.1 SPS and PPS plus an IDR slice tagged with `seq`.
    let sps = vec![0x67, 0x42, 0xe0, 0x1f, 0x8d, 0x68, 0x50, 0x5a, 0x80];
    let pps = vec![0x68, 0xce, 0x3c, 0x80];
    let mut idr = vec![0x65, 0x88, 0x84, 0x21];
    idr.extend_from_slice(&encode_tag(seq));
    (sps, pps, idr)
}

fn make_p_nalu(seq: u32) -> Vec<u8> {
    let mut p = vec![0x41, 0x9a, 0x24, 0x6c];
    p.extend_from_slice(&encode_tag(seq));
    p
}

fn make_annex_b_keyframe(seq: u32) -> Vec<u8> {
    let (sps, pps, idr) = make_sps_pps_idr_nalus(seq);
    let mut out = Vec::new();
    for nalu in [&sps, &pps, &idr] {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nalu);
    }
    out
}

fn make_annex_b_pframe(seq: u32) -> Vec<u8> {
    let p = make_p_nalu(seq);
    let mut out = Vec::with_capacity(4 + p.len());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(&p);
    out
}

fn make_avcc_keyframe(seq: u32) -> Vec<u8> {
    let (sps, pps, idr) = make_sps_pps_idr_nalus(seq);
    let mut out = Vec::new();
    for nalu in [&sps, &pps, &idr] {
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(nalu);
    }
    out
}

fn make_avcc_pframe(seq: u32) -> Vec<u8> {
    let p = make_p_nalu(seq);
    let mut out = Vec::with_capacity(4 + p.len());
    out.extend_from_slice(&(p.len() as u32).to_be_bytes());
    out.extend_from_slice(&p);
    out
}

fn make_opus_packet(seq: u32) -> Vec<u8> {
    let mut pkt = vec![0xf8, 0xff, 0xfe];
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt
}

fn extract_annex_b_nalus(bytes: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i..i + 4] == [0x00, 0x00, 0x00, 0x01] {
            starts.push((i, 4usize));
            i += 4;
        } else if bytes[i..i + 3] == [0x00, 0x00, 0x01] {
            starts.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let begin = starts[idx].0 + starts[idx].1;
        let end = starts.get(idx + 1).map_or(bytes.len(), |s| s.0);
        nalus.push(&bytes[begin..end]);
    }
    nalus
}

fn frame_seq(item: &ReceivedItem) -> u32 {
    let nalus = extract_annex_b_nalus(&item.data);
    let last = nalus.last().unwrap();
    decode_tag(last)
}

fn opus_seq(item: &ReceivedItem) -> u32 {
    u32::from_be_bytes(item.data[3..7].try_into().unwrap())
}

fn make_offer_from_sdp(sdp: &str) -> String {
    serde_json::json!({ "type": "offer", "sdp": sdp }).to_string()
}

fn minimal_valid_sdp_offer(video_section: &str, audio_section: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 123456 2 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         t=0 0\r\n\
         a=group:BUNDLE 0 1\r\n\
         a=ice-ufrag:ufrag1234\r\n\
         a=ice-pwd:password12345678901234\r\n\
         a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
         a=setup:actpass\r\n\
         {video_section}\
         {audio_section}"
    )
}

#[test]
fn watcher_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Watcher>();
    assert_send_sync::<Status>();
}

#[test]
fn browser_receives_decodable_h264_and_opus_in_order() {
    let (watcher, answer_json, browser) = TestBrowser::connect_default();

    // Answer must negotiate Constrained Baseline / Baseline packetization-mode=1 and Opus only.
    assert!(answer_json.contains("H264/90000"));
    assert!(answer_json.contains("packetization-mode=1"));
    assert!(!answer_json.contains("64001f"), "High profile must not be negotiated");
    assert!(!answer_json.contains("4d001f"), "Main profile must not be negotiated");
    assert!(answer_json.contains("opus/48000/2"));

    let t0 = Instant::now();
    // Alternate Annex B and AVCC access units, plus Opus packets.
    watcher.send_video(&make_annex_b_keyframe(1), t0, true);
    watcher.send_video(&make_avcc_pframe(2), t0 + Duration::from_millis(33), false);
    watcher.send_video(&make_annex_b_pframe(3), t0 + Duration::from_millis(66), false);
    watcher.send_video(&make_avcc_keyframe(4), t0 + Duration::from_millis(99), true);
    watcher.send_video(&make_annex_b_pframe(5), t0 + Duration::from_millis(132), false);

    for i in 1..=6u32 {
        watcher.send_audio(&make_opus_packet(i), t0 + Duration::from_millis(20 * u64::from(i - 1)));
    }

    assert!(
        wait_until(Duration::from_secs(3), || browser.video().len() >= 5 && browser.audio().len() >= 6),
        "expected 5 video + 6 audio, got video={} audio={}",
        browser.video().len(),
        browser.audio().len()
    );

    let video = browser.video();
    assert_eq!(video.len(), 5);
    for (idx, item) in video.iter().enumerate() {
        let seq = (idx + 1) as u32;
        assert_eq!(frame_seq(item), seq, "video arrived out of order");
        let nalus = extract_annex_b_nalus(&item.data);
        let types: Vec<u8> = nalus.iter().map(|n| n[0] & 0x1f).collect();
        if seq == 1 || seq == 4 {
            assert!(item.is_keyframe, "frame {seq} must be keyframe");
            assert_eq!(types, vec![7, 8, 5], "keyframe must carry SPS+PPS+IDR");
        } else {
            assert!(!item.is_keyframe, "frame {seq} must be inter frame");
            assert_eq!(types, vec![1], "P-frame must carry non-IDR slice");
        }
    }

    let audio = browser.audio();
    assert_eq!(audio.len(), 6);
    for (idx, item) in audio.iter().enumerate() {
        let seq = (idx + 1) as u32;
        assert_eq!(opus_seq(item), seq, "audio arrived out of order");
        assert_eq!(item.data, make_opus_packet(seq));
    }

    assert!(watcher.target_bitrate_kbps() >= MIN_BITRATE_KBPS);
    assert!(watcher.target_bitrate_kbps() <= MAX_BITRATE_KBPS);
}

#[test]
fn baseline_offer_accepted_and_high_or_mode0_excluded() {
    // Offer has High (64001f), Constrained Baseline mode=0 (42e01f), and Baseline mode=1 (42001f).
    let sdp = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 96 98 100\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:0\r\n\
         a=recvonly\r\n\
         a=rtcp-mux\r\n\
         a=rtpmap:96 H264/90000\r\n\
         a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f\r\n\
         a=rtpmap:98 H264/90000\r\n\
         a=fmtp:98 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f\r\n\
         a=rtpmap:100 H264/90000\r\n\
         a=fmtp:100 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
         c=IN IP4 0.0.0.0\r\n\
         a=mid:1\r\n\
         a=recvonly\r\n\
         a=rtcp-mux\r\n\
         a=rtpmap:111 opus/48000/2\r\n",
    );
    let offer = make_offer_from_sdp(&sdp);
    let (answer_json, watcher) = Watcher::accept(&offer, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).unwrap();
    let answer: SdpAnswer = serde_json::from_str(&answer_json).unwrap();
    let video_line = &answer.media_lines[0];
    assert!(!video_line.disabled);
    let answer_sdp = answer.to_sdp_string();
    assert!(answer_sdp.contains("42001f"), "Baseline mode=1 must be negotiated: {answer_sdp}");
    assert!(!answer_sdp.contains("64001f"), "High profile must be excluded: {answer_sdp}");
    assert!(!answer_sdp.contains("packetization-mode=0"), "mode=0 must be excluded: {answer_sdp}");
    drop(watcher);
}

#[test]
fn keyframe_request_reaches_owner_and_is_limited() {
    let (watcher, _answer, browser) = TestBrowser::connect_default();

    // Initial connection raises a keyframe request.
    assert!(wait_until(Duration::from_secs(2), || watcher.keyframe_wanted()));
    assert!(!watcher.keyframe_wanted(), "consuming keyframe_wanted must clear flag");

    // Send one keyframe so browser learns the remote SSRC for RTCP feedback.
    watcher.send_video(&make_annex_b_keyframe(1), Instant::now(), true);
    assert!(wait_until(Duration::from_secs(2), || !browser.video().is_empty()));

    // Wait past the 1s rate limit, then trigger PLI from browser.
    std::thread::sleep(Duration::from_millis(1050));
    browser.request_keyframe(KeyframeRequestKind::Pli);
    assert!(wait_until(Duration::from_secs(2), || watcher.keyframe_wanted()), "PLI must reach owner");

    // Immediate back-to-back PLI + FIR within 1s must be suppressed.
    browser.request_keyframe(KeyframeRequestKind::Pli);
    std::thread::sleep(Duration::from_millis(80));
    browser.request_keyframe(KeyframeRequestKind::Fir);
    std::thread::sleep(Duration::from_millis(80));
    assert!(!watcher.keyframe_wanted(), "requests within 1s must be rate-limited");

    // They aren't lost: one keyframe is asked for once the second is over, and only one.
    std::thread::sleep(Duration::from_millis(1050));
    assert!(watcher.keyframe_wanted(), "a request made too soon must wait, not vanish");
    assert!(!watcher.keyframe_wanted(), "the waiting requests are answered by one keyframe");
}

#[test]
fn a_quick_blank_right_after_a_keyframe_still_gets_its_own() {
    let (watcher, _answer, _browser) = TestBrowser::connect_default();
    assert!(wait_until(Duration::from_secs(2), || watcher.keyframe_wanted()));
    watcher.send_video(&make_annex_b_keyframe(1), Instant::now(), true);

    // A private scene for a moment, inside the second after that keyframe.
    watcher.blank(true);
    watcher.blank(false);
    assert!(!watcher.keyframe_wanted(), "still within a second of the last one");
    assert!(wait_until(Duration::from_secs(2), || watcher.keyframe_wanted()), "the picture would stay frozen");
}

#[test]
fn slow_or_stalled_owner_thread_stays_connected_and_updates_stats() {
    let (watcher, _answer, browser) = TestBrowser::connect_default();

    // Owner stalls for 1.2s without calling send_video / send_audio / keyframe_wanted.
    let t0 = Instant::now();
    watcher.send_video(&make_annex_b_keyframe(1), t0, true);
    watcher.send_audio(&make_opus_packet(1), t0);
    std::thread::sleep(Duration::from_millis(1200));

    let st = watcher.status();
    assert!(st.connected, "connection must stay alive while owner stalls");
    assert!(!st.ended);
    assert!(st.rtt_ms.is_some(), "expected RTT after 1.2s stats intervals, got {st:?}");

    // Owner resumes slowly after the stall and media still flows cleanly.
    let t1 = Instant::now();
    watcher.send_video(&make_annex_b_pframe(2), t1, false);
    watcher.send_audio(&make_opus_packet(2), t1);
    assert!(wait_until(Duration::from_secs(2), || browser.video().len() >= 2 && browser.audio().len() >= 2));
}

#[test]
fn queue_overflow_drops_to_keyframe_and_audio_drops_oldest() {
    // 1. Unit-level GOP-safe overflow check.
    let mut q = MediaQueues::default();
    let t0 = Instant::now();

    // Push K1, P2..P4, K5, P6..P16 (16 frames = full).
    assert_eq!(q.push_video(Arc::from([0, 0, 0, 1, 0x65]), t0, true, t0), VideoPushOutcome::Queued);
    for i in 2..=4 {
        assert_eq!(
            q.push_video(Arc::from([0, 0, 0, 1, 0x41]), t0 + Duration::from_millis(i * 33), false, t0),
            VideoPushOutcome::Queued
        );
    }
    assert_eq!(
        q.push_video(Arc::from([0, 0, 0, 1, 0x65]), t0 + Duration::from_millis(5 * 33), true, t0),
        VideoPushOutcome::Queued
    );
    for i in 6..=MAX_VIDEO_QUEUE as u64 {
        assert_eq!(
            q.push_video(Arc::from([0, 0, 0, 1, 0x41]), t0 + Duration::from_millis(i * 33), false, t0),
            VideoPushOutcome::Queued
        );
    }
    assert_eq!(q.video_len(), MAX_VIDEO_QUEUE);

    // Overflow with P17: must drop K1..P4 (4 frames) up to K5, keeping K5..P17 intact!
    let outcome = q.push_video(
        Arc::from([0, 0, 0, 1, 0x41]),
        t0 + Duration::from_millis((MAX_VIDEO_QUEUE as u64 + 1) * 33),
        false,
        t0,
    );
    assert_eq!(outcome, VideoPushOutcome::Dropped { count: 4, ask_keyframe: true });
    assert_eq!(q.video_len(), MAX_VIDEO_QUEUE - 4 + 1);
    let (_, first_kept_cap, _) = q.pop_video().unwrap();
    assert_eq!(first_kept_cap, t0 + Duration::from_millis(5 * 33), "must resume on K5");

    // 2. Overflow with no keyframe inside queue: drops whole GOP and rejects orphan P-frames until next K.
    let mut q2 = MediaQueues::default();
    assert_eq!(q2.push_video(Arc::from([0, 0, 0, 1, 0x65]), t0, true, t0), VideoPushOutcome::Queued);
    for i in 2..=MAX_VIDEO_QUEUE as u64 {
        assert_eq!(
            q2.push_video(Arc::from([0, 0, 0, 1, 0x41]), t0 + Duration::from_millis(i * 33), false, t0),
            VideoPushOutcome::Queued
        );
    }
    let overflow = q2.push_video(Arc::from([0, 0, 0, 1, 0x41]), t0 + Duration::from_millis(900), false, t0);
    assert_eq!(overflow, VideoPushOutcome::Dropped { count: MAX_VIDEO_QUEUE as u64 + 1, ask_keyframe: true });
    assert_eq!(q2.video_len(), 0);
    // Subsequent P-frame while awaiting keyframe must be discarded, not queued!
    assert_eq!(
        q2.push_video(Arc::from([0, 0, 0, 1, 0x41]), t0 + Duration::from_millis(933), false, t0),
        VideoPushOutcome::Discarded
    );
    // Next keyframe recovers cleanly.
    assert_eq!(
        q2.push_video(Arc::from([0, 0, 0, 1, 0x65]), t0 + Duration::from_millis(966), true, t0),
        VideoPushOutcome::Queued
    );
    assert_eq!(q2.video_len(), 1);

    // 3. Audio short queue drops oldest first.
    for i in 1..=(MAX_AUDIO_QUEUE as u64 + 5) {
        let dropped = q2.push_audio(Arc::from(make_opus_packet(i as u32)), t0 + Duration::from_millis(i * 20));
        if i > MAX_AUDIO_QUEUE as u64 {
            assert_eq!(dropped, 1);
        } else {
            assert_eq!(dropped, 0);
        }
    }
    assert_eq!(q2.audio_len(), MAX_AUDIO_QUEUE);
    match q2.pop_audio_ready(t0) {
        AudioPop::Ready { data, .. } => {
            assert_eq!(&*data, make_opus_packet(6).as_slice(), "oldest 5 packets must have been dropped");
        }
        other => panic!("expected Ready audio, got {other:?}"),
    }

    // 4. End-to-end overflow on Watcher before browser finishes connecting.
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let local = socket.local_addr().unwrap();
    let mut browser_rtc = Rtc::builder().build(Instant::now());
    browser_rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
    let mut changes = browser_rtc.sdp_api();
    changes.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
    changes.add_media(MediaKind::Audio, str0m::media::Direction::RecvOnly, None, None, None);
    let (offer, pending) = changes.apply().unwrap();
    let offer_json = serde_json::to_string(&offer).unwrap();
    let (answer_json, watcher) = Watcher::accept(&offer_json, Some(IpAddr::V4(Ipv4Addr::LOCALHOST))).unwrap();

    // Consume initial state and overflow video queue while browser isn't connected yet.
    assert!(!watcher.keyframe_wanted());
    let base = Instant::now();
    watcher.send_video(&make_annex_b_keyframe(1), base, true);
    for seq in 2..=25u32 {
        watcher.send_video(&make_annex_b_pframe(seq), base + Duration::from_millis(u64::from(seq) * 33), false);
    }
    watcher.send_video(&make_annex_b_keyframe(100), base + Duration::from_millis(900), true);
    watcher.send_video(&make_annex_b_pframe(101), base + Duration::from_millis(933), false);
    for seq in 1..=24u32 {
        watcher.send_audio(&make_opus_packet(seq), base + Duration::from_millis(u64::from(seq) * 20));
    }

    assert!(watcher.keyframe_wanted(), "overflow drop must request a keyframe");
    assert!(watcher.status().lost_frames > 0);

    // Connect browser now and verify it only receives decodable frames starting at K100 and newest audio.
    let answer: SdpAnswer = serde_json::from_str(&answer_json).unwrap();
    browser_rtc.sdp_api().accept_answer(pending, answer).unwrap();
    let inbox = Arc::new(Mutex::new(BrowserInbox::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let inbox_c = Arc::clone(&inbox);
    let stop_c = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        run_browser(browser_rtc, socket, local, Mid::new(), inbox_c, stop_c);
    });

    assert!(wait_until(Duration::from_secs(3), || {
        let g = inbox.lock().unwrap();
        g.video.len() >= 2 && g.audio.len() >= MAX_AUDIO_QUEUE
    }));

    {
        let g = inbox.lock().unwrap();
        assert_eq!(frame_seq(&g.video[0]), 100, "must drop up to keyframe 100");
        assert!(g.video[0].is_keyframe);
        assert_eq!(frame_seq(&g.video[1]), 101);
        assert_eq!(opus_seq(&g.audio[0]), 24 - MAX_AUDIO_QUEUE as u32 + 1);
    }

    stop.store(true, Ordering::Release);
    let _ = handle.join();
}

#[test]
fn blank_stops_queued_media_immediately_and_resumes_on_keyframe() {
    let (watcher, _answer, browser) = TestBrowser::connect_default();
    let _ = watcher.keyframe_wanted();

    let t0 = Instant::now();
    watcher.send_video(&make_annex_b_keyframe(1), t0, true);
    watcher.send_audio(&make_opus_packet(1), t0);
    assert!(wait_until(Duration::from_secs(2), || !browser.video().is_empty() && !browser.audio().is_empty()));

    // 1. Queued paced audio packets still inside Watcher must be wiped immediately by blank(true).
    browser.clear_media();
    let t_q = Instant::now();
    for seq in 20..=35u32 {
        // 16 packets * 20ms = 300ms pacing span, so most remain queued when blank(true) returns.
        watcher.send_audio(&make_opus_packet(seq), t_q + Duration::from_millis(u64::from(seq - 20) * 20));
    }
    std::thread::sleep(Duration::from_millis(15));
    watcher.blank(true);
    // A busy computer sleeps longer than asked: what was due before the blank may have left.
    let first_held = 24 + u32::try_from(t_q.elapsed().as_millis() / 20).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    let audio_after_blank = browser.audio();
    assert!(
        !audio_after_blank.iter().any(|a| opus_seq(a) >= first_held),
        "queued audio packets must not leave after blank(true); held from {first_held}, got {:?}",
        audio_after_blank.iter().map(opus_seq).collect::<Vec<_>>()
    );

    // 2. Also verify sending video/audio while blanked emits nothing.
    browser.clear_media();
    let t2 = Instant::now();
    watcher.send_video(&make_annex_b_keyframe(7), t2, true);
    watcher.send_audio(&make_opus_packet(7), t2);
    std::thread::sleep(Duration::from_millis(200));

    assert!(browser.video().is_empty(), "video sent while blanked must never leave");
    assert!(browser.audio().is_empty(), "audio sent while blanked must never leave");
    assert_eq!(watcher.status().kbps, 0);

    // Wait past keyframe cooldown, unblank, and push P-frames before next keyframe.
    std::thread::sleep(Duration::from_millis(1050));
    browser.clear_media();
    watcher.blank(false);
    assert!(watcher.keyframe_wanted(), "unblanking should ask encoder for a keyframe");

    let t3 = Instant::now();
    watcher.send_video(&make_annex_b_pframe(8), t3, false);
    watcher.send_video(&make_annex_b_pframe(9), t3 + Duration::from_millis(33), false);
    std::thread::sleep(Duration::from_millis(100));
    assert!(browser.video().is_empty(), "orphan P-frames after unblank must be dropped until keyframe");

    // Next keyframe + audio resume cleanly!
    watcher.send_video(&make_annex_b_keyframe(10), t3 + Duration::from_millis(66), true);
    watcher.send_video(&make_annex_b_pframe(11), t3 + Duration::from_millis(99), false);
    watcher.send_audio(&make_opus_packet(10), t3 + Duration::from_millis(66));

    assert!(wait_until(Duration::from_secs(2), || browser.video().len() >= 2 && !browser.audio().is_empty()));
    let video = browser.video();
    assert!(video[0].is_keyframe);
    assert_eq!(frame_seq(&video[0]), 10);
    assert_eq!(frame_seq(&video[1]), 11);
    assert_eq!(opus_seq(&browser.audio()[0]), 10);
}

#[test]
fn times_rise_and_picture_and_sound_agree() {
    let (watcher, _answer, browser) = TestBrowser::connect_default();

    let t0 = Instant::now();
    let offsets_ms = [0u64, 40, 80, 2080, 2120, 2160];
    for (idx, &ms) in offsets_ms.iter().enumerate() {
        let cap = t0 + Duration::from_millis(ms);
        watcher.send_video(&make_annex_b_keyframe(idx as u32 + 1), cap, true);
        watcher.send_audio(&make_opus_packet(idx as u32 + 1), cap);
        std::thread::sleep(Duration::from_millis(15));
    }

    assert!(wait_until(Duration::from_secs(3), || {
        browser.video().len() == offsets_ms.len() && browser.audio().len() == offsets_ms.len()
    }));

    let video = browser.video();
    let audio = browser.audio();

    for i in 1..offsets_ms.len() {
        assert!(video[i].media_time_micros > video[i - 1].media_time_micros, "video timestamps must rise");
        assert!(audio[i].media_time_micros > audio[i - 1].media_time_micros, "audio timestamps must rise");
    }

    for (i, &ms) in offsets_ms.iter().enumerate() {
        let v_us = video[i].media_time_micros;
        let a_us = audio[i].media_time_micros;
        assert_eq!(video[i].media_time_denom, 90_000);
        assert_eq!(audio[i].media_time_denom, 48_000);
        assert!(
            v_us.abs_diff(a_us) <= 100,
            "picture ({v_us} us) and sound ({a_us} us) must share one clock at offset {ms}ms"
        );
        if i > 0 {
            let expected_delta_us = (ms - offsets_ms[i - 1]) * 1000;
            let actual_v_delta = video[i].media_time_micros - video[i - 1].media_time_micros;
            let actual_a_delta = audio[i].media_time_micros - audio[i - 1].media_time_micros;
            assert!(actual_v_delta.abs_diff(expected_delta_us) <= 200);
            assert!(actual_a_delta.abs_diff(expected_delta_us) <= 200);
        }
    }
}

#[test]
fn audio_after_pause_is_paced_at_realtime_not_faster_or_slower() {
    let (watcher, _answer, browser) = TestBrowser::connect_default();

    let t0 = Instant::now();
    for i in 0..3u32 {
        watcher.send_audio(&make_opus_packet(i + 1), t0 + Duration::from_millis(u64::from(i) * 20));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_until(Duration::from_secs(2), || browser.audio().len() >= 3));

    // Pause for 350ms, then enqueue a burst of 8 packets stamped 20ms apart.
    std::thread::sleep(Duration::from_millis(350));
    browser.clear_media();

    let resume = Instant::now();
    for i in 0..8u32 {
        watcher.send_audio(&make_opus_packet(100 + i), resume + Duration::from_millis(u64::from(i) * 20));
    }

    assert!(wait_until(Duration::from_secs(2), || browser.audio().len() >= 8));
    let audio = browser.audio();
    assert_eq!(audio.len(), 8);
    let first_arrived = audio[0].arrived_at;
    let last_arrived = audio[7].arrived_at;
    let span = last_arrived.saturating_duration_since(first_arrived);

    // 7 intervals * 20ms = 140ms real time; must neither burst in <80ms nor lag >350ms.
    assert!(
        span >= Duration::from_millis(100) && span <= Duration::from_millis(320),
        "post-pause audio span was {span:?}, expected ~140ms real time"
    );
}

#[test]
fn bad_and_hostile_offers_are_refused_without_panic() {
    let host = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));

    // 1. Garbage / bad JSON / wrong type.
    for bad in
        ["", "not json", "{}", "{\"type\":\"answer\",\"sdp\":\"v=0\"}", "{\"type\":\"offer\",\"sdp\":\"garbage\"}"]
    {
        assert!(Watcher::accept(bad, host).is_err(), "must reject {bad}");
    }

    // 2. Huge offer (> 64 KiB).
    let huge_pad = "a=unused:".to_string() + &"x".repeat(80 * 1024) + "\r\n";
    let huge_sdp = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 108\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n",
        &format!(
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n{huge_pad}"
        ),
    );
    assert!(Watcher::accept(&make_offer_from_sdp(&huge_sdp), host).is_err(), "must reject huge offer");

    // 3. No H.264 (VP8 only).
    let vp8_only = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:96 VP8/90000\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n",
    );
    assert!(Watcher::accept(&make_offer_from_sdp(&vp8_only), host).is_err());

    // 4. Only High profile H.264 (64001f) or Main profile (4d001f) or packetization-mode=0.
    for (pt, fmtp) in [
        (114, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=64001f"),
        (123, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=4d001f"),
        (124, "level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f"),
        (125, "profile-level-id=42e01f"),
    ] {
        let sdp = minimal_valid_sdp_offer(
            &format!(
                "m=video 9 UDP/TLS/RTP/SAVPF {pt}\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:{pt} H264/90000\r\na=fmtp:{pt} {fmtp}\r\n"
            ),
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n",
        );
        assert!(Watcher::accept(&make_offer_from_sdp(&sdp), host).is_err(), "must reject fmtp {fmtp}");
    }

    // 5. No audio m-line (video only) or PCMU-only audio (no Opus).
    let no_audio = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n\
         a=ice-ufrag:ufrag1234\r\na=ice-pwd:password12345678901234\r\n\
         a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF 108\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n";
    assert!(Watcher::accept(&make_offer_from_sdp(no_audio), host).is_err());

    let pcmu_only = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 108\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 0\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\n",
    );
    assert!(Watcher::accept(&make_offer_from_sdp(&pcmu_only), host).is_err());

    // 6. Wrong direction (sendonly / inactive / sendrecv).
    for dir in ["sendonly", "inactive", "sendrecv"] {
        let wrong_dir = minimal_valid_sdp_offer(
            &format!(
                "m=video 9 UDP/TLS/RTP/SAVPF 108\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na={dir}\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n"
            ),
            "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n",
        );
        assert!(Watcher::accept(&make_offer_from_sdp(&wrong_dir), host).is_err(), "must reject {dir}");
    }

    // 7. Hostile PT collisions and BUNDLE mid mismatch with missing a=mid (str0m panic guards!).
    let pt_collision = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:111 H264/90000\r\na=fmtp:111 packetization-mode=1;profile-level-id=42e01f\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n",
    );
    assert!(Watcher::accept(&make_offer_from_sdp(&pt_collision), host).is_err());

    let shared_rtx = minimal_valid_sdp_offer(
        "m=video 9 UDP/TLS/RTP/SAVPF 108 127 109\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\n\
         a=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n\
         a=rtpmap:127 H264/90000\r\na=fmtp:127 packetization-mode=1;profile-level-id=42001f\r\n\
         a=rtpmap:109 rtx/90000\r\na=fmtp:109 apt=108;apt=127\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=mid:1\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n",
    );
    assert!(Watcher::accept(&make_offer_from_sdp(&shared_rtx), host).is_err());

    let bad_bundle_missing_mid = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n\
         a=ice-ufrag:ufrag1234\r\na=ice-pwd:password12345678901234\r\n\
         a=fingerprint:sha-256 00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF\r\n\
         m=video 9 UDP/TLS/RTP/SAVPF 108\r\nc=IN IP4 0.0.0.0\r\na=mid:0\r\na=recvonly\r\na=rtpmap:108 H264/90000\r\na=fmtp:108 packetization-mode=1;profile-level-id=42e01f\r\n\
         m=audio 9 UDP/TLS/RTP/SAVPF 111\r\nc=IN IP4 0.0.0.0\r\na=recvonly\r\na=rtpmap:111 opus/48000/2\r\n";
    assert!(Watcher::accept(&make_offer_from_sdp(bad_bundle_missing_mid), host).is_err());
}

#[test]
fn browser_gone_ends_the_watcher() {
    assert_eq!(GONE_AFTER, Duration::from_secs(15));

    // Case 1: Connected browser suddenly vanishes (dropped without close_notify).
    let (watcher, _answer, browser) = TestBrowser::connect_with_gone_after(Duration::from_millis(300));
    assert!(watcher.status().connected);
    drop(browser);

    assert!(
        wait_until(Duration::from_secs(2), || watcher.status().ended),
        "watcher must end automatically when browser becomes unreachable"
    );
    assert!(!watcher.status().connected);

    // Case 2: Browser never reaches the watcher at all.
    let mut dummy_rtc = Rtc::builder().build(Instant::now());
    let mut ch = dummy_rtc.sdp_api();
    ch.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
    ch.add_media(MediaKind::Audio, str0m::media::Direction::RecvOnly, None, None, None);
    let (offer, _) = ch.apply().unwrap();
    let offer_json = serde_json::to_string(&offer).unwrap();
    let sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (_answer, watcher2) = Watcher::accept_with_gone_after(&offer_json, sock, Duration::from_millis(250)).unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || watcher2.status().ended),
        "watcher must end automatically if browser never connects"
    );
}

#[test]
fn drop_is_quick() {
    let (watcher, _answer, _browser) = TestBrowser::connect_default();
    let t0 = Instant::now();
    watcher.send_video(&make_annex_b_keyframe(1), t0, true);
    watcher.send_audio(&make_opus_packet(1), t0);

    let start = Instant::now();
    drop(watcher);
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(200), "drop took {elapsed:?}, expected < 200ms");
}

#[test]
fn bitrate_controller_clamps_drops_fast_and_climbs_slowly() {
    let t0 = Instant::now();
    let mut bc = BitrateController::new(t0);

    // Initial bitrate is 800; moves down at once when congestion hits.
    assert_eq!(bc.update(str0m::bwe::Bitrate::kbps(420), t0 + Duration::from_millis(10)), 420);

    // Clamped between 250 and 1500.
    assert_eq!(bc.update(str0m::bwe::Bitrate::kbps(50), t0 + Duration::from_millis(20)), 250);
    // Moves up slowly even when estimate jumps to 5000.
    let up1 = bc.update(str0m::bwe::Bitrate::kbps(5000), t0 + Duration::from_millis(220));
    assert!(up1 > 250 && up1 < 400, "expected slow upward step from 250, got {up1}");

    // Sustained high estimate gradually reaches 1500 cap.
    let mut now = t0 + Duration::from_millis(220);
    for _ in 0..30 {
        now += Duration::from_millis(500);
        bc.update(str0m::bwe::Bitrate::kbps(3000), now);
    }
    assert_eq!(bc.current_kbps(), 1500);

    // From 1500, a drop to 320 happens immediately.
    assert_eq!(bc.update(str0m::bwe::Bitrate::kbps(320), now + Duration::from_millis(10)), 320);
}

#[test]
fn hostile_udp_packets_do_not_panic_or_break_connection() {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let local = socket.local_addr().unwrap();
    let mut rtc = Rtc::builder().build(Instant::now());
    rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());

    let mut changes = rtc.sdp_api();
    let video_mid = changes.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
    let _audio_mid = changes.add_media(MediaKind::Audio, str0m::media::Direction::RecvOnly, None, None, None);
    let (offer, pending) = changes.apply().unwrap();
    let offer_json = serde_json::to_string(&offer).unwrap();

    let watcher_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let watcher_addr = watcher_socket.local_addr().unwrap();
    let (answer_json, watcher) = Watcher::accept_with(&offer_json, watcher_socket).unwrap();
    let answer: SdpAnswer = serde_json::from_str(&answer_json).unwrap();
    rtc.sdp_api().accept_answer(pending, answer).unwrap();

    let inbox = Arc::new(Mutex::new(BrowserInbox::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let inbox_c = Arc::clone(&inbox);
    let stop_c = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        run_browser(rtc, socket, local, video_mid, inbox_c, stop_c);
    });
    assert!(wait_until(Duration::from_secs(3), || watcher.status().connected));

    // Blast stray garbage, truncated STUN, bogus DTLS, and bogus RTP/RTCP at Watcher's UDP port.
    let attacker = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    for payload in [
        &[][..],
        &[0x00],
        &[0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42],
        &[0x16, 0xfe, 0xfd, 0x00, 0x00, 0x00],
        &[0x80, 0xc8, 0x00, 0x01, 0xde, 0xad, 0xbe, 0xef],
        &[0x80, 0x6c, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x12, 0x34, 0x56, 0x78],
        &[0xff; 1400],
    ] {
        let _ = attacker.send_to(payload, watcher_addr);
    }

    watcher.send_video(&make_annex_b_keyframe(99), Instant::now(), true);
    assert!(wait_until(Duration::from_secs(2), || !inbox.lock().unwrap().video.is_empty()));
    assert_eq!(frame_seq(&inbox.lock().unwrap().video[0]), 99);
    assert!(watcher.status().connected);

    stop.store(true, Ordering::Release);
    let _ = handle.join();
}

#[test]
fn h264_normalizes_annex_b_and_avcc() {
    // 4-byte Annex B passes through intact.
    let ab4 = make_annex_b_keyframe(42);
    assert_eq!(&*normalize_to_annex_b(&ab4).unwrap(), ab4.as_slice());

    // 3-byte Annex B passes through intact.
    let ab3 = vec![0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21];
    assert_eq!(&*normalize_to_annex_b(&ab3).unwrap(), ab3.as_slice());

    // Multi-NALU AVCC converts to 4-byte Annex B.
    let avcc = make_avcc_keyframe(42);
    assert_eq!(&*normalize_to_annex_b(&avcc).unwrap(), ab4.as_slice());

    // AVCC NALU with length 260 (`0x00, 0x00, 0x01, 0x04`) must not be confused with 3-byte Annex B!
    let mut avcc_260 = Vec::with_capacity(4 + 260);
    avcc_260.extend_from_slice(&260u32.to_be_bytes());
    avcc_260.push(0x65);
    avcc_260.extend(std::iter::repeat_n(0xaa, 259));
    let converted = normalize_to_annex_b(&avcc_260).unwrap();
    assert_eq!(&converted[..5], &[0x00, 0x00, 0x00, 0x01, 0x65]);
    assert_eq!(converted.len(), 4 + 260);

    // Invalid / empty / truncated AVCC refused safely.
    assert!(normalize_to_annex_b(&[]).is_none());
    assert!(normalize_to_annex_b(&[0x00, 0x00, 0x00, 0x20, 0x65, 0x01]).is_none());
}
