use std::collections::HashSet;
use std::net::{IpAddr, UdpSocket};
use std::time::{Duration, Instant};

use str0m::bwe::Bitrate;
use str0m::change::SdpOffer;
use str0m::format::{Codec, PayloadParams};
use str0m::media::{Direction, Frequency, MediaKind, Mid, Pt};
use str0m::{Candidate, Rtc};

use crate::{GuestError, local_address, public_address};

/// Upper bound on incoming SDP offer JSON size to reject memory/parser abuse early.
const MAX_OFFER_BYTES: usize = 64 * 1024;
/// Upper bound on payload types per m-line (prevents O(n^2) SDP matching abuse and PT exhaustion).
const MAX_PTS_PER_MEDIA: usize = 64;
/// Upper bound on attribute lines per m-line.
const MAX_ATTRS_PER_MEDIA: usize = 512;

/// Initial bandwidth estimate (kbps) given to str0m BWE before TWCC feedback refines it.
pub(crate) const INITIAL_BITRATE_KBPS: u32 = 800;
/// Minimum encoder target bitrate (kbps).
pub(crate) const MIN_BITRATE_KBPS: u32 = 250;
/// Maximum encoder target bitrate (kbps).
pub(crate) const MAX_BITRATE_KBPS: u32 = 1500;
/// Interval for periodic `PeerStats` / `MediaEgressStats` events.
const STATS_INTERVAL: Duration = Duration::from_millis(500);

/// Negotiated media endpoints returned by [`prepare_session`].
pub(crate) struct Negotiated {
    pub(crate) rtc: Rtc,
    pub(crate) answer_json: String,
    pub(crate) video_mid: Mid,
    pub(crate) video_pt: Pt,
    pub(crate) audio_mid: Mid,
    pub(crate) audio_pt: Pt,
}

/// Binds a socket on `host` (or `local_address()` if `None`) and runs [`prepare_session_with`].
pub(crate) fn prepare_session(offer_json: &str, host: Option<IpAddr>) -> Result<(Negotiated, UdpSocket), GuestError> {
    let host = host.unwrap_or_else(local_address);
    let socket = UdpSocket::bind((host, 0))?;
    let negotiated = prepare_session_with(offer_json, &socket)?;
    Ok((negotiated, socket))
}

/// Validates a browser's recvonly H.264 + Opus offer, configures str0m (host + srflx candidates,
/// BWE, stats, constrained-baseline/baseline packetization-mode=1 + Opus), and produces the JSON answer.
pub(crate) fn prepare_session_with(offer_json: &str, socket: &UdpSocket) -> Result<Negotiated, GuestError> {
    if offer_json.len() > MAX_OFFER_BYTES {
        return Err(GuestError::BadOffer(format!("offer exceeds {} byte limit", MAX_OFFER_BYTES)));
    }

    let offer: SdpOffer = serde_json::from_str(offer_json).map_err(|e| GuestError::BadOffer(e.to_string()))?;
    validate_offer(&offer)?;

    let mut cfg = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        .enable_bwe(Some(Bitrate::kbps(u64::from(INITIAL_BITRATE_KBPS))))
        .set_stats_interval(Some(STATS_INTERVAL))
        .set_rtcp_report_interval_audio(Duration::from_secs(1));

    // Prefer Constrained Baseline (0x42e01f) and allow Baseline (0x42001f), strictly packetization-mode=1.
    cfg.codec_config().add_h264(108.into(), Some(109.into()), true, 0x42e01f);
    cfg.codec_config().add_h264(127.into(), Some(121.into()), true, 0x42001f);

    let mut rtc = cfg.build(Instant::now());

    // The worker and STUN wait on read timeouts, which a non-blocking socket ignores.
    socket.set_nonblocking(false)?;
    let base = socket.local_addr()?;
    let host_cand = Candidate::host(base, "udp").map_err(|e| GuestError::Answer(e.to_string()))?;
    rtc.add_local_candidate(host_cand);

    // Avoid external DNS/STUN traffic on loopback (localhost tests or offline fallback).
    if !base.ip().is_loopback()
        && let Some(public) = public_address(socket)
        && public != base
        && let Ok(srflx) = Candidate::server_reflexive(public, base, "udp")
    {
        rtc.add_local_candidate(srflx);
    }

    let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| GuestError::Answer(e.to_string()))?;
    rtc.bwe().set_desired_bitrate(Bitrate::kbps(u64::from(MAX_BITRATE_KBPS)));

    let (video_mid, video_pt, audio_mid, audio_pt) = resolve_negotiated_media(&mut rtc, &answer)?;

    let answer_json = serde_json::to_string(&answer).map_err(|e| GuestError::Answer(e.to_string()))?;

    Ok(Negotiated { rtc, answer_json, video_mid, video_pt, audio_mid, audio_pt })
}

fn validate_offer(offer: &SdpOffer) -> Result<(), GuestError> {
    if offer.media_lines.len() != 2 {
        return Err(GuestError::BadOffer(format!(
            "expected 2 media lines (1 video, 1 audio), got {}",
            offer.media_lines.len()
        )));
    }

    let mut seen_video = false;
    let mut seen_audio = false;
    let mut claimed_pts = HashSet::new();
    let mut offer_mids = Vec::with_capacity(2);

    for m in &offer.media_lines {
        if m.disabled {
            return Err(GuestError::BadOffer("disabled (port=0) media line in offer".into()));
        }
        if !m.typ.is_media() || m.proto.proto_line() != "UDP/TLS/RTP/SAVPF" {
            return Err(GuestError::BadOffer(format!("unsupported media line: {} {}", m.typ, m.proto)));
        }
        if m.pts.len() > MAX_PTS_PER_MEDIA || m.attrs.len() > MAX_ATTRS_PER_MEDIA {
            return Err(GuestError::BadOffer("media line has too many payload types or attributes".into()));
        }
        if let Some(err) = m.check_consistent() {
            return Err(GuestError::BadOffer(err));
        }
        if m.direction() != Direction::RecvOnly {
            return Err(GuestError::BadOffer(format!(
                "expected recvonly media line for mid {}, got {:?}",
                m.mid(),
                m.direction()
            )));
        }
        if m.simulcast().is_some() {
            return Err(GuestError::BadOffer("simulcast is not supported for recvonly watcher".into()));
        }

        offer_mids.push(m.mid());

        // Check declared PT list for range and duplicates before calling rtp_params().
        let mut line_pts = HashSet::new();
        for pt in &m.pts {
            if *(*pt) >= 128 {
                return Err(GuestError::BadOffer(format!("payload type out of range: {}", pt)));
            }
            if !line_pts.insert(*(*pt)) {
                return Err(GuestError::BadOffer(format!("duplicate payload type {} in m-line", pt)));
            }
        }

        let params = m.rtp_params();
        for p in &params {
            claim_unique_pt(&mut claimed_pts, *p.pt())?;
            if let Some(rtx) = p.resend() {
                claim_unique_pt(&mut claimed_pts, *rtx)?;
            }
            if let Some(red) = p.red() {
                claim_unique_pt(&mut claimed_pts, *red)?;
            }
        }

        match m.typ.to_string().as_str() {
            "video" => {
                if seen_video {
                    return Err(GuestError::BadOffer("offer has more than one video m-line".into()));
                }
                seen_video = true;
                if !params.iter().any(is_negotiable_h264) {
                    return Err(GuestError::BadOffer(
                        "video m-line has no H.264 constrained baseline or baseline with packetization-mode=1".into(),
                    ));
                }
            }
            "audio" => {
                if seen_audio {
                    return Err(GuestError::BadOffer("offer has more than one audio m-line".into()));
                }
                seen_audio = true;
                if !params.iter().any(is_negotiable_opus) {
                    return Err(GuestError::BadOffer("audio m-line has no Opus codec".into()));
                }
            }
            other => {
                return Err(GuestError::BadOffer(format!("unexpected media kind: {other}")));
            }
        }
    }

    if !seen_video || !seen_audio {
        return Err(GuestError::BadOffer("offer must include one video and one audio m-line".into()));
    }
    if offer_mids[0] == offer_mids[1] {
        return Err(GuestError::BadOffer("duplicate mid across media lines".into()));
    }

    validate_bundle_group(&offer.to_sdp_string(), &offer_mids)?;
    Ok(())
}

fn claim_unique_pt(claimed: &mut HashSet<u8>, pt: u8) -> Result<(), GuestError> {
    if pt >= 128 {
        return Err(GuestError::BadOffer(format!("payload type out of range: {pt}")));
    }
    if !claimed.insert(pt) {
        return Err(GuestError::BadOffer(format!("duplicate or colliding payload type {pt}")));
    }
    Ok(())
}

/// Guards against str0m's `do_assert_consistency` length-comparison precedence bug (`!mids.len() == ...`)
/// by verifying `a=group:BUNDLE` names the exact two mids in order.
fn validate_bundle_group(sdp: &str, expected_mids: &[Mid]) -> Result<(), GuestError> {
    let mut bundle_mids: Option<Vec<&str>> = None;
    for line in sdp.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("a=group:") {
            let mut parts = rest.split_whitespace();
            let typ = parts.next();
            if typ == Some("BUNDLE") {
                bundle_mids = Some(parts.collect());
                break;
            }
            return Err(GuestError::BadOffer("expected BUNDLE group in offer".into()));
        }
    }

    let Some(mids) = bundle_mids else {
        return Err(GuestError::BadOffer("missing a=group:BUNDLE in offer".into()));
    };
    if mids.len() != expected_mids.len() {
        return Err(GuestError::BadOffer("a=group:BUNDLE mid count does not match m-lines".into()));
    }
    for (got, expected) in mids.iter().zip(expected_mids.iter()) {
        if *got != &**expected {
            return Err(GuestError::BadOffer(format!("a=group:BUNDLE mid {got} does not match m-line {expected}")));
        }
    }
    Ok(())
}

fn is_negotiable_h264(p: &PayloadParams) -> bool {
    let spec = p.spec();
    if spec.codec != Codec::H264 || spec.clock_rate != Frequency::NINETY_KHZ || spec.channels.is_some() {
        return false;
    }
    if spec.format.packetization_mode != Some(1) {
        return false;
    }
    match spec.format.profile_level_id {
        None => true,
        Some(id) => is_baseline_or_constrained_baseline(id),
    }
}

fn is_baseline_or_constrained_baseline(profile_level_id: u32) -> bool {
    let bytes = profile_level_id.to_be_bytes();
    if bytes[0] != 0 {
        return false;
    }
    let profile_idc = bytes[1];
    let profile_iop = bytes[2];
    let level_idc = bytes[3];

    let valid_level = matches!(level_idc, 0 | 10..=13 | 20..=22 | 30..=32 | 40..=42 | 50..=52);
    if !valid_level {
        return false;
    }

    match profile_idc {
        // RFC 6184 Table 5: Constrained Baseline (x1xx0000) and Baseline (x0xx0000).
        0x42 => (profile_iop & 0b0000_1111) == 0,
        // Constrained Baseline signaled with profile_idc=0x4D (1xxx0000).
        0x4d => (profile_iop & 0b1000_1111) == 0b1000_0000,
        // Constrained Baseline (11xx0000) or Baseline (10xx0000) signaled with profile_idc=0x58.
        0x58 => (profile_iop & 0b1000_1111) == 0b1000_0000,
        _ => false,
    }
}

fn is_negotiable_opus(p: &PayloadParams) -> bool {
    let spec = p.spec();
    spec.codec == Codec::Opus && spec.clock_rate == Frequency::FORTY_EIGHT_KHZ && spec.channels == Some(2)
}

fn resolve_negotiated_media(
    rtc: &mut Rtc,
    answer: &str0m::change::SdpAnswer,
) -> Result<(Mid, Pt, Mid, Pt), GuestError> {
    let mut video_mid = None;
    let mut audio_mid = None;

    for m in &answer.media_lines {
        if m.disabled {
            return Err(GuestError::BadOffer("media line could not be negotiated".into()));
        }
        let mid = m.mid();
        let Some(media) = rtc.media(mid) else {
            return Err(GuestError::Answer(format!("negotiated media missing for mid {mid}")));
        };
        if media.disabled() || !media.direction().is_sending() {
            return Err(GuestError::BadOffer(format!("media {mid} is not sendable")));
        }
        match media.kind() {
            MediaKind::Video => video_mid = Some(mid),
            MediaKind::Audio => audio_mid = Some(mid),
        }
    }

    let video_mid = video_mid.ok_or_else(|| GuestError::BadOffer("no negotiated video media".into()))?;
    let audio_mid = audio_mid.ok_or_else(|| GuestError::BadOffer("no negotiated audio media".into()))?;

    let video_pt = {
        let writer =
            rtc.writer(video_mid).ok_or_else(|| GuestError::Answer("missing video writer after accept".into()))?;
        writer
            .payload_params()
            .filter(|p| is_negotiable_h264(p))
            // Prefer Constrained Baseline if both Constrained Baseline and Baseline negotiated.
            .max_by_key(|p| is_constrained_baseline(p.spec().format.profile_level_id))
            .map(|p| p.pt())
            .ok_or_else(|| {
                GuestError::BadOffer(
                    "no H.264 constrained baseline or baseline (packetization-mode=1) negotiated".into(),
                )
            })?
    };

    let audio_pt = {
        let writer =
            rtc.writer(audio_mid).ok_or_else(|| GuestError::Answer("missing audio writer after accept".into()))?;
        writer
            .payload_params()
            .find(|p| is_negotiable_opus(p))
            .map(|p| p.pt())
            .ok_or_else(|| GuestError::BadOffer("no Opus codec negotiated".into()))?
    };

    Ok((video_mid, video_pt, audio_mid, audio_pt))
}

fn is_constrained_baseline(profile_level_id: Option<u32>) -> u8 {
    let Some(id) = profile_level_id else { return 0 };
    let bytes = id.to_be_bytes();
    let is_cb = match bytes[1] {
        0x42 => (bytes[2] & 0b0100_1111) == 0b0100_0000,
        0x4d => (bytes[2] & 0b1000_1111) == 0b1000_0000,
        0x58 => (bytes[2] & 0b1100_1111) == 0b1100_0000,
        _ => false,
    };
    u8::from(is_cb)
}
