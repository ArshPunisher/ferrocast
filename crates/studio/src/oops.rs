//! Oops state machine, cover builder, and wrapping timestamp helpers (docs/plan/OOPS.md).
//!
//! All state transitions accept an explicit `Instant` so unit tests run against a deterministic
//! clock with no sleeps and without opening any devices.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ferrocast_golive::flv as go_flv;
use ferrocore::audio::{AAC_FRAME, AudioConfig, AudioEncoder};
use ferrocore::flv as core_flv;
use ferrocore::pipeline::Tag;
use ferrocore::video::{Frame, PixelFormat, VideoConfig, VideoEncoder};
use serde::{Deserialize, Serialize};

/// Result of pressing Oops on an armed live stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OopsCut {
    /// Milliseconds of buffered content cut across the outputs.
    pub cut_ms: u32,
    /// Estimated milliseconds until the live stream returns on air (0 when no cover plays).
    pub back_ms: u32,
}

/// Why an Oops press was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum OopsRefused {
    #[error("Oops isn't turned on or ready for this stream.")]
    NotArmed,
    #[error("Nothing is streaming right now.")]
    NotLive,
}

/// Current Oops availability and countdown for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OopsState {
    pub armed: bool,
    pub ready: bool,
    pub back_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why_not_ready: Option<String>,
}

/// One encoded video frame in a closed cover GOP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverFrame {
    pub offset_us: u64,
    pub key: bool,
    pub body: Vec<u8>,
}

/// One extra video track's cover GOP (Twitch Enhanced Broadcasting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverVideoTrack {
    pub track: u8,
    pub header: Vec<u8>,
    pub frames: Vec<CoverFrame>,
    pub group_dur_us: u64,
}

/// One audio track's silent cover frame and codec header (`track == 0` is main).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CoverAudioTrack {
    pub track: u8,
    pub header: Vec<u8>,
    pub frame: Vec<u8>,
    pub sample_rate: u32,
}

/// Pre-encoded cover material matching the live stream's codec headers byte for byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cover {
    pub video_header: Vec<u8>,
    pub frames: Vec<CoverFrame>,
    pub group_dur_us: u64,
    pub extra_video: Vec<CoverVideoTrack>,
    pub audio: Vec<CoverAudioTrack>,
}

/// Inputs needed to encode a cover off the live path.
#[derive(Debug, Clone)]
pub(crate) struct CoverSpec {
    pub video: VideoConfig,
    pub audio: AudioConfig,
    pub extra_audio_tracks: usize,
    pub video_tracks: Vec<(u32, u32, u32)>,
    pub rgba: Vec<u8>,
}

/// Plain dark RGBA pixels (`width * height * 4`) used until custom cover images arrive.
pub(crate) fn dark_rgba(width: u32, height: u32) -> Vec<u8> {
    let n = usize::try_from(width).unwrap_or(0).saturating_mul(usize::try_from(height).unwrap_or(0));
    let mut px = vec![0u8; n.saturating_mul(4)];
    for chunk in px.as_chunks_mut::<4>().0 {
        chunk[3] = 255;
    }
    px
}

/// True when `a` is strictly before `b` in wrapping 32-bit milliseconds.
pub(crate) fn ts_before(a: u32, b: u32) -> bool {
    let diff = b.wrapping_sub(a);
    diff != 0 && diff < u32::MAX / 2
}

/// True when `a` is at or before `b` in wrapping 32-bit milliseconds.
pub(crate) fn ts_at_or_before(a: u32, b: u32) -> bool {
    b.wrapping_sub(a) < u32::MAX / 2
}

/// Extract timestamp (ms) from a `Tag`.
pub(crate) fn tag_ms(t: &Tag) -> u32 {
    match t {
        Tag::Video { ms, .. } | Tag::Audio { ms, .. } => *ms,
    }
}

/// True for any codec sequence header tag (main or extra video/audio).
pub(crate) fn is_header(t: &Tag) -> bool {
    match t {
        Tag::Video { body, .. } => {
            go_flv::video_is_header(body) || go_flv::video_extra_track(body).is_some_and(|(_, header)| header)
        }
        Tag::Audio { body, .. } => {
            go_flv::audio_is_header(body) || go_flv::audio_extra_track(body).is_some_and(|(_, header)| header)
        }
    }
}

#[cfg(test)]
/// True for a main-track coded keyframe (not a header, not an extra track).
pub(crate) fn is_main_keyframe(t: &Tag) -> bool {
    matches!(
        t,
        Tag::Video { body, .. }
            if !is_header(t)
                && go_flv::video_extra_track(body).is_none()
                && go_flv::video_is_keyframe(body)
    )
}

#[derive(Debug, Clone)]
struct Covering {
    cover: Cover,
    start_at: Instant,
    base_ms: u32,
    video_index: usize,
    extra_video_index: Vec<usize>,
    audio_index: Vec<u64>,
    sent_headers: bool,
    est_back_at: Instant,
}

/// Clock-driven Oops state machine for one armed delayed output.
#[derive(Debug)]
pub(crate) struct Oops {
    delay: Duration,
    gop: Duration,
    live_sent: bool,
    /// The latest time sent on any track. Sound goes out ahead of the picture (which waits in the
    /// encoder), so this is often not the time of the last tag.
    newest_sent_ms: Option<u32>,
    sent_video_header: Option<Vec<u8>>,
    sent_audio_headers: Vec<(u8, Vec<u8>)>,
    sent_extra_video_headers: Vec<(u8, Vec<u8>)>,
    stream_video_header: Option<Vec<u8>>,
    stream_audio_headers: Vec<(u8, Vec<u8>)>,
    stream_extra_video_headers: Vec<(u8, Vec<u8>)>,
    cover: Option<Cover>,
    cover_error: Option<String>,
    cover_building: bool,
    expecting_video_header: bool,
    mismatch_logged: bool,
    need_key: [u64; 4],
    /// The newest time the encoder has made for the main picture, kept or not.
    newest_made_ms: Option<u32>,
    /// The main keyframe the stream returns on: no other track may return before it.
    return_key_ms: Option<u32>,
    audio_drop_floor: Option<u32>,
    audio_cleared: [u64; 4],
    covering: Option<Covering>,
}

impl Oops {
    pub(crate) fn new(delay: Duration, gop: Duration, cover_building: bool) -> Self {
        Self {
            delay,
            gop,
            live_sent: false,
            newest_sent_ms: None,
            sent_video_header: None,
            sent_audio_headers: Vec::new(),
            sent_extra_video_headers: Vec::new(),
            stream_video_header: None,
            stream_audio_headers: Vec::new(),
            stream_extra_video_headers: Vec::new(),
            cover: None,
            cover_error: None,
            cover_building,
            expecting_video_header: cover_building,
            mismatch_logged: false,
            need_key: [0; 4],
            newest_made_ms: None,
            return_key_ms: None,
            audio_drop_floor: None,
            audio_cleared: [0; 4],
            covering: None,
        }
    }

    pub(crate) fn set_cover(&mut self, cover: Cover) {
        self.cover_building = false;
        self.cover_error = None;
        self.mismatch_logged = false;
        self.cover = Some(cover);
        self.log_mismatch();
    }

    /// Says once that the cover doesn't fit the stream (never while a reshaped header or another
    /// track's is still on its way).
    fn log_mismatch(&mut self) {
        if let Some(why) = self.cover_header_mismatch()
            && !self.expecting_video_header
            && !self.mismatch_logged
        {
            self.mismatch_logged = true;
            tracing::warn!(reason = why, "Oops cover header does not match the stream; Oops stays unavailable");
        }
    }

    pub(crate) fn set_cover_error(&mut self, reason: String) {
        self.cover_building = false;
        self.cover = None;
        self.cover_error = Some(reason);
    }

    pub(crate) fn begin_cover_build(&mut self, gop: Duration) {
        self.gop = gop;
        self.cover_building = true;
        self.expecting_video_header = true;
        self.cover_error = None;
        self.mismatch_logged = false;
    }

    /// The cover's headers are the stream's own (or the stream hasn't sent any yet).
    pub(crate) fn fits_stream(&self) -> bool {
        self.cover_header_mismatch().is_none()
    }

    pub(crate) fn is_covering(&self) -> bool {
        self.covering.is_some()
    }

    pub(crate) fn is_building(&self) -> bool {
        self.cover_building
    }

    pub(crate) fn mark_all_need_key(&mut self) {
        self.need_key = [u64::MAX; 4];
    }

    fn is_track_need_key(&self, track: u8) -> bool {
        (self.need_key[(track / 64) as usize] & (1u64 << (track % 64))) != 0
    }

    fn clear_track_need_key(&mut self, track: u8) {
        self.need_key[(track / 64) as usize] &= !(1u64 << (track % 64));
    }

    fn is_audio_cleared(&self, track: u8) -> bool {
        (self.audio_cleared[(track / 64) as usize] & (1u64 << (track % 64))) != 0
    }

    fn mark_audio_cleared(&mut self, track: u8) {
        self.audio_cleared[(track / 64) as usize] |= 1u64 << (track % 64);
    }

    /// Observe an incoming codec header tag from the live encoder.
    /// Returns `true` when the stream changed its header and the cover no longer fits. A cover that
    /// doesn't fit the first header, or the same one again, stays: another with the same settings
    /// would come out the same.
    pub(crate) fn on_header(&mut self, t: &Tag) -> bool {
        match t {
            Tag::Video { body, .. } => {
                if let Some((track, true)) = go_flv::video_extra_track(body) {
                    let changed = upsert_header(&mut self.stream_extra_video_headers, track, body);
                    if !changed {
                        self.log_mismatch();
                    } else if self
                        .cover
                        .as_ref()
                        .and_then(|c| c.extra_video.iter().find(|v| v.track == track))
                        .is_some_and(|v| v.header.as_slice() != body.as_slice())
                    {
                        self.cover = None;
                        self.mismatch_logged = false;
                        return true;
                    }
                    return false;
                }
                if go_flv::video_is_header(body) {
                    self.expecting_video_header = false;
                    let before = self.stream_video_header.replace(body.clone());
                    if before.is_none_or(|b| b.as_slice() == body.as_slice()) {
                        self.log_mismatch();
                    } else if self.cover.as_ref().is_some_and(|c| c.video_header.as_slice() != body.as_slice()) {
                        self.cover = None;
                        self.mismatch_logged = false;
                        return true;
                    }
                }
                false
            }
            Tag::Audio { body, .. } => {
                if let Some((track, true)) = go_flv::audio_extra_track(body) {
                    let changed = upsert_header(&mut self.stream_audio_headers, track, body);
                    if !changed {
                        self.log_mismatch();
                    } else if self
                        .cover
                        .as_ref()
                        .and_then(|c| c.audio.iter().find(|a| a.track == track))
                        .is_some_and(|a| a.header.as_slice() != body.as_slice())
                    {
                        self.cover = None;
                        self.mismatch_logged = false;
                        return true;
                    }
                    return false;
                }
                if go_flv::audio_is_header(body) {
                    let changed = upsert_header(&mut self.stream_audio_headers, 0, body);
                    if !changed {
                        self.log_mismatch();
                    } else if self
                        .cover
                        .as_ref()
                        .and_then(|c| c.audio.iter().find(|a| a.track == 0))
                        .is_some_and(|a| a.header.as_slice() != body.as_slice())
                    {
                        self.cover = None;
                        self.mismatch_logged = false;
                        return true;
                    }
                }
                false
            }
        }
    }

    fn cover_header_mismatch(&self) -> Option<&'static str> {
        let cover = self.cover.as_ref()?;
        if let Some(vh) = &self.stream_video_header
            && vh.as_slice() != cover.video_header.as_slice()
        {
            return Some("The cover's codec header doesn't match the stream.");
        }
        for (track, h) in &self.stream_extra_video_headers {
            match cover.extra_video.iter().find(|v| v.track == *track) {
                Some(cv) if cv.header.as_slice() == h.as_slice() => {}
                Some(_) => return Some("The cover's quality track header doesn't match the stream."),
                None => return Some("The cover doesn't match the stream's quality tracks."),
            }
        }
        for (track, h) in &self.stream_audio_headers {
            match cover.audio.iter().find(|a| a.track == *track) {
                Some(ca) if ca.header.as_slice() == h.as_slice() => {}
                Some(_) => return Some("The cover's audio header doesn't match the stream."),
                None => return Some("The cover doesn't match the stream's audio tracks."),
            }
        }
        None
    }

    fn check_cover_match(&self) -> Result<(), String> {
        if let Some(err) = &self.cover_error {
            return Err(err.clone());
        }
        let Some(cover) = &self.cover else {
            return if self.cover_building {
                Err("Preparing the Oops cover.".into())
            } else {
                Err("Oops cover isn't ready.".into())
            };
        };
        let Some(vh) = &self.stream_video_header else {
            return Err("Waiting for the stream's first frame.".into());
        };
        if vh.as_slice() != cover.video_header.as_slice() {
            return Err("The cover's codec header doesn't match the stream.".into());
        }
        for ev in &cover.extra_video {
            match self.stream_extra_video_headers.iter().find(|(t, _)| *t == ev.track) {
                Some((_, h)) if h.as_slice() == ev.header.as_slice() => {}
                Some(_) => return Err("The cover's quality track header doesn't match the stream.".into()),
                None => return Err("Waiting for the stream's quality track headers.".into()),
            }
        }
        for ca in &cover.audio {
            match self.stream_audio_headers.iter().find(|(t, _)| *t == ca.track) {
                Some((_, h)) if h.as_slice() == ca.header.as_slice() => {}
                Some(_) => return Err("The cover's audio header doesn't match the stream.".into()),
                None => return Err("Waiting for the stream's audio headers.".into()),
            }
        }
        for (track, h) in &self.stream_audio_headers {
            match cover.audio.iter().find(|a| a.track == *track) {
                Some(ca) if ca.header.as_slice() == h.as_slice() => {}
                _ => return Err("The cover doesn't match the stream's audio tracks.".into()),
            }
        }
        for (track, h) in &self.stream_extra_video_headers {
            match cover.extra_video.iter().find(|v| v.track == *track) {
                Some(cv) if cv.header.as_slice() == h.as_slice() => {}
                _ => return Err("The cover doesn't match the stream's quality tracks.".into()),
            }
        }
        Ok(())
    }

    pub(crate) fn readiness(&self) -> Result<(), String> {
        self.check_cover_match()
    }

    /// True if an Oops press is currently valid on this output.
    pub(crate) fn can_cut(&self) -> bool {
        // A cover that is already showing needs nothing new, even if the next one failed.
        if self.covering.is_some() {
            return true;
        }
        if self.cover_error.is_some() {
            return false;
        }
        if !self.live_sent {
            // Before the first tag goes out, cutting drops held tags without needing a cover (O7).
            return true;
        }
        self.check_cover_match().is_ok()
    }

    /// Apply an Oops press at `now` with `oldest_held_at` (before non-headers are purged).
    pub(crate) fn cut(&mut self, now: Instant, oldest_held_at: Option<Instant>) -> Result<OopsCut, OopsRefused> {
        if !self.can_cut() {
            return Err(OopsRefused::NotArmed);
        }
        let cut_ms = oldest_held_at
            .map_or(0, |at| u32::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u32::MAX));
        self.mark_all_need_key();
        if !self.live_sent {
            return Ok(OopsCut { cut_ms, back_ms: 0 });
        }
        if let Some(c) = &mut self.covering {
            c.est_back_at = now + self.delay + self.gop;
        } else {
            let cover = self.cover.clone().ok_or(OopsRefused::NotArmed)?;
            let base_ms = self.newest_sent_ms.unwrap_or(0).wrapping_add(1);
            let extra_len = cover.extra_video.len();
            let audio_len = cover.audio.len();
            self.covering = Some(Covering {
                cover,
                start_at: now,
                base_ms,
                video_index: 0,
                extra_video_index: vec![0; extra_len],
                audio_index: vec![0; audio_len],
                sent_headers: false,
                est_back_at: now + self.delay + self.gop,
            });
            self.audio_drop_floor = None;
            self.audio_cleared = [0; 4];
        }
        Ok(OopsCut { cut_ms, back_ms: self.back_ms(now, None) })
    }

    /// Remaining milliseconds until the stream returns from cover, or 0 if not covering.
    pub(crate) fn back_ms(&self, now: Instant, first_kept_at: Option<Instant>) -> u32 {
        let Some(c) = &self.covering else { return 0 };
        let target = first_kept_at.map_or(c.est_back_at, |at| at + self.delay);
        u32::try_from(target.saturating_duration_since(now).as_millis()).unwrap_or(u32::MAX)
    }

    /// Earliest instant the next cover tag becomes due (if covering and before `stop_before_ms`).
    pub(crate) fn next_cover_due(&self, stop_before_ms: Option<u32>) -> Option<Instant> {
        let c = self.covering.as_ref()?;
        let stop_before_ms = self.cover_limit(stop_before_ms);
        let next = next_cover_candidate(c, stop_before_ms)?;
        Some(next.due)
    }

    /// Where the cover must stop. With no keyframe to return on yet, it never passes the newest
    /// picture the encoder has made: after a freeze longer than the delay the stream would come
    /// back with times that viewers have already had.
    fn cover_limit(&self, stop_before_ms: Option<u32>) -> Option<u32> {
        stop_before_ms.or_else(|| self.newest_made_ms.map(|ms| ms.wrapping_add(1)))
    }

    /// Emit all cover tags due at or before `now` whose timestamp is strictly before `stop_before_ms`.
    pub(crate) fn pace_cover(&mut self, now: Instant, stop_before_ms: Option<u32>, out: &mut Vec<Tag>) {
        let stop_before_ms = self.cover_limit(stop_before_ms);
        let Some(c) = &mut self.covering else { return };
        if !c.sent_headers && stop_before_ms.is_none_or(|k| ts_before(c.base_ms, k)) {
            c.sent_headers = true;
            if self.sent_video_header.as_deref() != Some(c.cover.video_header.as_slice()) {
                self.sent_video_header = Some(c.cover.video_header.clone());
                out.push(Tag::Video { ms: c.base_ms, body: c.cover.video_header.clone() });
            }
            for ev in &c.cover.extra_video {
                let same = self
                    .sent_extra_video_headers
                    .iter()
                    .find(|(t, _)| *t == ev.track)
                    .is_some_and(|(_, h)| h.as_slice() == ev.header.as_slice());
                if !same {
                    upsert_header(&mut self.sent_extra_video_headers, ev.track, &ev.header);
                    out.push(Tag::Video { ms: c.base_ms, body: ev.header.clone() });
                }
            }
            for ca in &c.cover.audio {
                let same = self
                    .sent_audio_headers
                    .iter()
                    .find(|(t, _)| *t == ca.track)
                    .is_some_and(|(_, h)| h.as_slice() == ca.header.as_slice());
                if !same {
                    upsert_header(&mut self.sent_audio_headers, ca.track, &ca.header);
                    out.push(Tag::Audio { ms: c.base_ms, body: ca.header.clone() });
                }
            }
        }
        while let Some(cand) = next_cover_candidate(c, stop_before_ms) {
            if cand.due > now {
                break;
            }
            let tag = match cand.kind {
                CandidateKind::MainVideo => {
                    let idx = c.video_index % c.cover.frames.len();
                    c.video_index += 1;
                    Tag::Video { ms: cand.ms, body: c.cover.frames[idx].body.clone() }
                }
                CandidateKind::ExtraVideo(ti) => {
                    let tr = &c.cover.extra_video[ti];
                    let idx = c.extra_video_index[ti] % tr.frames.len();
                    c.extra_video_index[ti] += 1;
                    Tag::Video { ms: cand.ms, body: tr.frames[idx].body.clone() }
                }
                CandidateKind::Audio(ai) => {
                    c.audio_index[ai] += 1;
                    Tag::Audio { ms: cand.ms, body: c.cover.audio[ai].frame.clone() }
                }
            };
            note_sent(&mut self.newest_sent_ms, cand.ms);
            self.live_sent = true;
            out.push(tag);
        }
    }

    /// Stop the active cover when returning to the live stream at `return_key_ms`.
    pub(crate) fn finish_cover(&mut self, return_key_ms: u32) {
        self.covering = None;
        self.audio_drop_floor = Some(return_key_ms);
        self.audio_cleared = [0; 4];
    }

    /// Decide whether an incoming tag from the encoder should be kept in `held`.
    /// Headers are always kept; after a cut, non-headers wait for their track's keyframe
    /// (audio and extra video tracks also wait until the main video keyframe arrives).
    pub(crate) fn accept_incoming(&mut self, t: &Tag) -> bool {
        if is_header(t) {
            return true;
        }
        match t {
            Tag::Video { body, .. } => {
                if let Some((track, false)) = go_flv::video_extra_track(body) {
                    if self.is_track_need_key(0) {
                        return false;
                    }
                    if self.is_track_need_key(track) {
                        // Each quality has its own encoder: one that lags can still hand over a
                        // keyframe from before the main one, which the cover has already passed.
                        let early = self.return_key_ms.is_some_and(|k| ts_before(tag_ms(t), k));
                        if go_flv::video_is_keyframe(body) && !early {
                            self.clear_track_need_key(track);
                            return true;
                        }
                        return false;
                    }
                    return true;
                }
                note_sent(&mut self.newest_made_ms, tag_ms(t));
                if self.is_track_need_key(0) {
                    if go_flv::video_is_keyframe(body) {
                        self.clear_track_need_key(0);
                        self.return_key_ms = Some(tag_ms(t));
                        return true;
                    }
                    return false;
                }
                true
            }
            Tag::Audio { .. } => !self.is_track_need_key(0),
        }
    }

    /// Filter an outgoing tag popped from `held` before sending it to the hub.
    /// Updates `sent_*_header`, `newest_sent_ms`, `live_sent`, and drops stale post-cover audio.
    pub(crate) fn filter_outgoing(&mut self, t: Tag) -> Option<Tag> {
        match &t {
            Tag::Video { ms, body } => {
                if let Some((track, header)) = go_flv::video_extra_track(body) {
                    if header {
                        upsert_header(&mut self.sent_extra_video_headers, track, body);
                        return Some(t);
                    }
                } else if go_flv::video_is_header(body) {
                    self.sent_video_header = Some(body.clone());
                    return Some(t);
                }
                note_sent(&mut self.newest_sent_ms, *ms);
                self.live_sent = true;
                Some(t)
            }
            Tag::Audio { ms, body } => {
                if let Some((track, true)) = go_flv::audio_extra_track(body) {
                    upsert_header(&mut self.sent_audio_headers, track, body);
                    return Some(t);
                }
                if go_flv::audio_is_header(body) {
                    upsert_header(&mut self.sent_audio_headers, 0, body);
                    return Some(t);
                }
                let track = go_flv::audio_extra_track(body).map_or(0, |(tr, _)| tr);
                if let Some(floor) = self.audio_drop_floor
                    && !self.is_audio_cleared(track)
                {
                    if ts_at_or_before(*ms, floor) {
                        return None;
                    }
                    self.mark_audio_cleared(track);
                }
                note_sent(&mut self.newest_sent_ms, *ms);
                self.live_sent = true;
                Some(t)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum CandidateKind {
    MainVideo,
    ExtraVideo(usize),
    Audio(usize),
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    offset_ns: u128,
    due: Instant,
    ms: u32,
    kind: CandidateKind,
}

fn next_cover_candidate(c: &Covering, stop_before_ms: Option<u32>) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    let consider = |best: &mut Option<Candidate>, cand: Candidate| {
        if let Some(limit) = stop_before_ms
            && !ts_before(cand.ms, limit)
        {
            return;
        }
        if best.is_none_or(|b| cand.offset_ns < b.offset_ns) {
            *best = Some(cand);
        }
    };
    if !c.cover.frames.is_empty() && c.cover.group_dur_us > 0 {
        let len = c.cover.frames.len();
        let loop_idx = (c.video_index / len) as u64;
        let frame_idx = c.video_index % len;
        let offset_us =
            u128::from(loop_idx) * u128::from(c.cover.group_dur_us) + u128::from(c.cover.frames[frame_idx].offset_us);
        let offset_ns = offset_us * 1_000;
        let ms = c.base_ms.wrapping_add((offset_us / 1_000) as u32);
        let due = c.start_at + Duration::from_micros(u64::try_from(offset_us).unwrap_or(u64::MAX));
        consider(&mut best, Candidate { offset_ns, due, ms, kind: CandidateKind::MainVideo });
    }
    for (ti, tr) in c.cover.extra_video.iter().enumerate() {
        if tr.frames.is_empty() || tr.group_dur_us == 0 {
            continue;
        }
        let len = tr.frames.len();
        let cur = c.extra_video_index[ti];
        let loop_idx = (cur / len) as u64;
        let frame_idx = cur % len;
        let offset_us = u128::from(loop_idx) * u128::from(tr.group_dur_us) + u128::from(tr.frames[frame_idx].offset_us);
        let offset_ns = offset_us * 1_000;
        let ms = c.base_ms.wrapping_add((offset_us / 1_000) as u32);
        let due = c.start_at + Duration::from_micros(u64::try_from(offset_us).unwrap_or(u64::MAX));
        consider(&mut best, Candidate { offset_ns, due, ms, kind: CandidateKind::ExtraVideo(ti) });
    }
    for (ai, tr) in c.cover.audio.iter().enumerate() {
        let rate = u128::from(tr.sample_rate.max(1));
        let n = u128::from(c.audio_index[ai]);
        let offset_ns = n * u128::from(AAC_FRAME as u64) * 1_000_000_000 / rate;
        let offset_ms = (n * u128::from(AAC_FRAME as u64) * 1_000 / rate) as u32;
        let ms = c.base_ms.wrapping_add(offset_ms);
        let due = c.start_at + Duration::from_nanos(u64::try_from(offset_ns).unwrap_or(u64::MAX));
        consider(&mut best, Candidate { offset_ns, due, ms, kind: CandidateKind::Audio(ai) });
    }
    best
}

fn note_sent(newest: &mut Option<u32>, ms: u32) {
    if newest.is_none_or(|n| ts_before(n, ms)) {
        *newest = Some(ms);
    }
}

/// Keeps a track's header. True when it replaced a different one.
fn upsert_header(list: &mut Vec<(u8, Vec<u8>)>, track: u8, body: &[u8]) -> bool {
    if let Some((_, existing)) = list.iter_mut().find(|(t, _)| *t == track) {
        let changed = existing.as_slice() != body;
        if changed {
            *existing = body.to_vec();
        }
        return changed;
    }
    list.push((track, body.to_vec()));
    false
}

/// Encode a complete cover (one closed video GOP per video track, one steady silent frame per
/// audio track) using a second short encoder session with the stream's exact settings.
pub(crate) fn make_cover(spec: &CoverSpec, cancel: &Arc<AtomicBool>) -> Result<Cover, String> {
    let expected = usize::try_from(spec.video.width).unwrap_or(0) * usize::try_from(spec.video.height).unwrap_or(0) * 4;
    if spec.rgba.len() != expected || expected == 0 {
        return Err("cover picture pixels don't match the stream size".into());
    }
    let (video_header, frames, group_dur_us) = encode_cover_video(spec.video, &spec.rgba, None, cancel)?;

    let mut extra_video = Vec::with_capacity(spec.video_tracks.len());
    for (i, &(w, h, kbps)) in spec.video_tracks.iter().enumerate() {
        let track = u8::try_from(i + 1).map_err(|_| "too many extra video tracks".to_string())?;
        let scaled = scale_rgba_nearest(&spec.rgba, spec.video.width, spec.video.height, w, h);
        let cfg = VideoConfig {
            width: w,
            height: h,
            bitrate_kbps: kbps,
            codec: ferrocore::video::VideoCodec::H264,
            ..spec.video
        };
        let (header, tr_frames, tr_dur) = encode_cover_video(cfg, &scaled, Some(track), cancel)?;
        extra_video.push(CoverVideoTrack { track, header, frames: tr_frames, group_dur_us: tr_dur });
    }

    let audio = encode_cover_audio(spec.audio, spec.extra_audio_tracks, cancel)?;
    Ok(Cover { video_header, frames, group_dur_us, extra_video, audio })
}

fn open_cover_video(cfg: VideoConfig, cancel: Arc<AtomicBool>) -> Result<VideoEncoder, ferrocore::AvError> {
    let use_native =
        cfg!(target_os = "macos") && !cfg.software && std::env::var("FERROCAST_AV_ENCODER").as_deref() != Ok("ffmpeg");
    if use_native {
        VideoEncoder::for_benchmark(cfg, None, Some(8), Some(cancel))
    } else {
        let name = if cfg.software {
            Some("libx264".to_string())
        } else if cfg.codec == ferrocore::video::VideoCodec::H264 {
            ferrocore::ffenc::h264_encoder()
        } else {
            None
        };
        VideoEncoder::for_benchmark(cfg, name.as_deref(), Some(8), Some(cancel))
    }
}

fn encode_cover_video(
    mut cfg: VideoConfig,
    rgba: &[u8],
    track: Option<u8>,
    cancel: &Arc<AtomicBool>,
) -> Result<(Vec<u8>, Vec<CoverFrame>, u64), String> {
    cfg.bframes = false;
    if cancel.load(Ordering::Acquire) {
        return Err("cover encoding was cancelled".into());
    }
    let mut enc = open_cover_video(cfg, cancel.clone()).map_err(|e| e.to_string())?;
    let fps = f64::from(cfg.fps_num) / f64::from(cfg.fps_den.max(1));
    let gop_frames = ((f64::from(cfg.gop_secs()) * fps).round() as u32).max(2);
    let max_frames = gop_frames.saturating_mul(2).saturating_add(16).min(1200);

    let (w, h) = (cfg.width as usize, cfg.height as usize);
    let (y, uv, bgra) = match cfg.input {
        PixelFormat::Nv12 => {
            let (y, uv) = rgba_to_nv12(rgba, w, h);
            (y, uv, Vec::new())
        }
        PixelFormat::Bgra => (Vec::new(), Vec::new(), rgba_to_bgra(rgba)),
    };

    let mut packets = Vec::new();
    for i in 0..max_frames {
        if cancel.load(Ordering::Acquire) {
            return Err("cover encoding was cancelled".into());
        }
        let pts_us =
            (i128::from(i) * 1_000_000 * i128::from(cfg.fps_den.max(1)) / i128::from(cfg.fps_num.max(1))) as i64;
        let frame = match cfg.input {
            PixelFormat::Nv12 => Frame::Nv12 { y: &y, y_stride: w, uv: &uv, uv_stride: w },
            PixelFormat::Bgra => Frame::Bgra { data: &bgra, stride: w * 4 },
        };
        let made = enc.encode(frame, pts_us, i == 0).map_err(|e| e.to_string())?;
        packets.extend(made);
        if two_key_group(&packets).is_some() {
            break;
        }
    }
    if two_key_group(&packets).is_none() {
        packets.extend(enc.flush().map_err(|e| e.to_string())?);
    }
    let header_bytes = enc.header().ok_or_else(|| "cover encoder made no codec header".to_string())?;
    let (k0, k1) = two_key_group(&packets)
        .ok_or_else(|| "cover encoder did not emit a closed group of at least two frames".to_string())?;
    let base_us = packets[k0].dts_us;
    let group_dur_us = u64::try_from(packets[k1].dts_us - base_us)
        .ok()
        .filter(|d| *d > 0)
        .ok_or_else(|| "cover group had non-positive duration".to_string())?;

    let mut frames = Vec::with_capacity(k1 - k0);
    let mut last_us = None;
    for p in &packets[k0..k1] {
        // Some encoders reorder whatever they're told: those pictures can't be looped.
        let in_order = p.pts_us == p.dts_us && last_us.is_none_or(|l| p.dts_us > l) && p.dts_us < packets[k1].dts_us;
        if !in_order {
            return Err("this encoder reorders pictures".into());
        }
        last_us = Some(p.dts_us);
        let offset_us = u64::try_from(p.dts_us - base_us).unwrap_or(0);
        let body = match track {
            Some(tr) => core_flv::video_track_tag(tr, p, base_us).1,
            None => core_flv::video_tag(cfg.codec, p, base_us).1,
        };
        frames.push(CoverFrame { offset_us, key: p.key, body });
    }
    let header = match track {
        Some(tr) => core_flv::video_track_header(tr, &header_bytes),
        None => core_flv::video_header(cfg.codec, &header_bytes),
    };
    Ok((header, frames, group_dur_us))
}

fn two_key_group(packets: &[ferrocore::video::VideoPacket]) -> Option<(usize, usize)> {
    let mut first = None;
    // One picture a second with a keyframe a second: every picture is a keyframe.
    let mut all_keys = None;
    for (i, p) in packets.iter().enumerate() {
        if p.key {
            match first {
                None => first = Some(i),
                Some(k0) if i - k0 >= 2 => return Some((k0, i)),
                Some(k0) => {
                    all_keys = Some((k0, i));
                    first = Some(i);
                }
            }
        }
    }
    all_keys
}

fn encode_cover_audio(
    cfg: AudioConfig,
    extra_audio_tracks: usize,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<CoverAudioTrack>, String> {
    let mut enc = AudioEncoder::new(cfg).map_err(|e| e.to_string())?;
    let silence = vec![0.0f32; AAC_FRAME * cfg.channels as usize];
    let mut packets = Vec::new();
    for _ in 0..16 {
        if cancel.load(Ordering::Acquire) {
            return Err("cover encoding was cancelled".into());
        }
        packets.extend(enc.encode(&silence).map_err(|e| e.to_string())?);
        if packets.len() >= 4 {
            break;
        }
    }
    // Never use a flushed padding frame when steady frames already emerged; only flush as fallback.
    if packets.len() < 2 {
        packets.extend(enc.flush().map_err(|e| e.to_string())?);
    }
    let steady = packets.pop().ok_or_else(|| "audio cover encoder produced no silent frame".to_string())?;
    let asc = enc.header();
    let mut tracks = Vec::with_capacity(1 + extra_audio_tracks);
    tracks.push(CoverAudioTrack {
        track: 0,
        header: core_flv::audio_header(&asc),
        frame: core_flv::audio_tag(&steady.data),
        sample_rate: cfg.sample_rate,
    });
    for i in 0..extra_audio_tracks {
        let track = u8::try_from(i + 1).map_err(|_| "too many extra audio tracks".to_string())?;
        tracks.push(CoverAudioTrack {
            track,
            header: core_flv::audio_track_tag(track, true, &asc),
            frame: core_flv::audio_track_tag(track, false, &steady.data),
            sample_rate: cfg.sample_rate,
        });
    }
    Ok(tracks)
}

fn rgba_to_bgra(rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.as_chunks::<4>().0 {
        out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
    }
    out
}

fn rgba_to_nv12(rgba: &[u8], w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let m = ferrocore::bt709_limited();
    let mut y = vec![0u8; w * h];
    let mut uv = vec![128u8; w * (h / 2)];
    for row in 0..h {
        for col in 0..w {
            let idx = (row * w + col) * 4;
            let (r, g, b) =
                (f32::from(rgba[idx]) / 255.0, f32::from(rgba[idx + 1]) / 255.0, f32::from(rgba[idx + 2]) / 255.0);
            let yv = m[0][0] * r + m[0][1] * g + m[0][2] * b + m[0][3];
            y[row * w + col] = (yv * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    for row in 0..h / 2 {
        for col in 0..w / 2 {
            let mut sum = [0.0f32; 3];
            for dr in 0..2 {
                for dc in 0..2 {
                    let idx = ((row * 2 + dr) * w + (col * 2 + dc)) * 4;
                    sum[0] += f32::from(rgba[idx]) / 255.0;
                    sum[1] += f32::from(rgba[idx + 1]) / 255.0;
                    sum[2] += f32::from(rgba[idx + 2]) / 255.0;
                }
            }
            let (r, g, b) = (sum[0] * 0.25, sum[1] * 0.25, sum[2] * 0.25);
            let cb = m[1][0] * r + m[1][1] * g + m[1][2] * b + m[1][3];
            let cr = m[2][0] * r + m[2][1] * g + m[2][2] * b + m[2][3];
            let out_idx = row * w + col * 2;
            uv[out_idx] = (cb * 255.0).round().clamp(0.0, 255.0) as u8;
            uv[out_idx + 1] = (cr * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    (y, uv)
}

fn scale_rgba_nearest(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let mut out = vec![0u8; dw_u * dh_u * 4];
    for dy in 0..dh_u {
        let sy = (dy * sh_u / dh_u.max(1)).min(sh_u.saturating_sub(1));
        for dx in 0..dw_u {
            let sx = (dx * sw_u / dw_u.max(1)).min(sw_u.saturating_sub(1));
            let s = (sy * sw_u + sx) * 4;
            let d = (dy * dw_u + dx) * 4;
            out[d..d + 4].copy_from_slice(&src[s..s + 4]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrocore::video::{H264Profile, RateControl, VideoCodec};

    fn test_cover_with(extra_audio: usize, extra_video: usize) -> Cover {
        let frames: Vec<CoverFrame> = (0..30)
            .map(|i| CoverFrame {
                offset_us: i * 33_333,
                key: i == 0,
                body: vec![if i == 0 { 0x17 } else { 0x27 }, 1, 0, 0, 0, i as u8],
            })
            .collect();
        let extra_video_tracks = (1..=extra_video as u8)
            .map(|t| CoverVideoTrack {
                track: t,
                header: vec![0x96, 0x00, b'a', b'v', b'c', b'1', t, 1, 2, 3],
                frames: frames
                    .iter()
                    .enumerate()
                    .map(|(i, f)| CoverFrame {
                        offset_us: f.offset_us,
                        key: f.key,
                        body: vec![if f.key { 0x96 } else { 0xA6 }, 0x03, b'a', b'v', b'c', b'1', t, i as u8],
                    })
                    .collect(),
                group_dur_us: 1_000_000,
            })
            .collect();
        let mut audio = vec![CoverAudioTrack {
            track: 0,
            header: vec![0xAF, 0x00, 0x11, 0x90],
            frame: vec![0xAF, 0x01, 0xAA],
            sample_rate: 48_000,
        }];
        for t in 1..=extra_audio as u8 {
            audio.push(CoverAudioTrack {
                track: t,
                header: vec![0x95, 0x00, b'm', b'p', b'4', b'a', t, 0x11, 0x90],
                frame: vec![0x95, 0x01, b'm', b'p', b'4', b'a', t, 0xBB],
                sample_rate: 48_000,
            });
        }
        Cover {
            video_header: vec![0x17, 0x00, 0, 0, 0, 1, 2, 3],
            frames,
            group_dur_us: 1_000_000,
            extra_video: extra_video_tracks,
            audio,
        }
    }

    fn feed_matching_headers(o: &mut Oops, cover: &Cover) {
        assert!(!o.on_header(&Tag::Video { ms: 0, body: cover.video_header.clone() }));
        for ev in &cover.extra_video {
            assert!(!o.on_header(&Tag::Video { ms: 0, body: ev.header.clone() }));
        }
        for a in &cover.audio {
            assert!(!o.on_header(&Tag::Audio { ms: 0, body: a.header.clone() }));
        }
    }

    #[test]
    fn wrapping_ts_comparisons_handle_u32_rollover() {
        assert!(ts_before(10, 20));
        assert!(!ts_before(20, 20));
        assert!(!ts_before(20, 10));
        assert!(ts_before(u32::MAX - 50, 50));
        assert!(!ts_before(50, u32::MAX - 50));
        assert!(ts_at_or_before(u32::MAX - 50, u32::MAX - 50));
        assert!(ts_at_or_before(u32::MAX - 50, 10));
        assert!(!ts_at_or_before(11, 10));
    }

    #[test]
    fn audio_cover_pacing_counts_samples_without_drift() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(1, 0);
        let t0 = Instant::now();
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);
        // Simulate live tag sent at ms = 1000.
        let out_live = o.filter_outgoing(Tag::Video { ms: 1000, body: vec![0x17, 1, 0, 0, 0, 9] });
        assert!(out_live.is_some());
        let cut = o.cut(t0, Some(t0)).unwrap_or_else(|e| panic!("cut failed: {e:?}"));
        assert_eq!(cut.back_ms, 7000);

        let mut emitted = Vec::new();
        // Advance 10.000 seconds in 10ms steps with no drift.
        for step in 0..=1000u64 {
            o.pace_cover(t0 + Duration::from_millis(step * 10), None, &mut emitted);
        }
        let track0: Vec<u32> = emitted
            .iter()
            .filter(|t| !is_header(t))
            .filter_map(|t| match t {
                Tag::Audio { ms, body } if body[0] == 0xAF => Some(*ms),
                _ => None,
            })
            .collect();
        let track1: Vec<u32> = emitted
            .iter()
            .filter(|t| !is_header(t))
            .filter_map(|t| match t {
                Tag::Audio { ms, body } if body[0] == 0x95 && body[6] == 1 => Some(*ms),
                _ => None,
            })
            .collect();
        assert_eq!(track0, track1, "both audio tracks share sample-counted timing");
        // 375 * 1024 / 48000 = 8.000 s exactly -> frame 375 sits at base_ms (1001) + 8000 = 9001.
        assert_eq!(track0[375], 9001);
        // Whole emitted sequence (video + both audio tracks) must be strictly non-decreasing in ms.
        let times: Vec<u32> = emitted.iter().map(tag_ms).collect();
        assert!(times.windows(2).all(|w| ts_at_or_before(w[0], w[1])), "cover tags must never go back");
    }

    #[test]
    fn real_encoders_make_matching_cover_with_h264_x264_and_vt() {
        let mac = cfg!(target_os = "macos") && std::env::var("FERROCAST_AV_ENCODER").as_deref() != Ok("ffmpeg");
        let mut cases = Vec::new();
        if ferrocore::ffenc::available() {
            cases.push((VideoCodec::H264, true));
        }
        if mac {
            cases.push((VideoCodec::H264, false));
            cases.push((VideoCodec::Hevc, false));
        }
        if cases.is_empty() {
            eprintln!("skipped: no encoder here");
            return;
        }
        for (codec, software) in cases {
            let cfg = VideoConfig {
                codec,
                input: PixelFormat::Nv12,
                width: 320,
                height: 180,
                fps_num: 30,
                fps_den: 1,
                bitrate_kbps: 1500,
                rate: RateControl::Cbr,
                keyframe_secs: 1,
                software,
                profile: H264Profile::High,
                bframes: false,
                preset: None,
                tune: None,
            };
            let audio = AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 160 };
            let spec = CoverSpec {
                video: cfg,
                audio,
                extra_audio_tracks: 1,
                video_tracks: Vec::new(),
                rgba: dark_rgba(320, 180),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let cover = make_cover(&spec, &cancel).unwrap_or_else(|e| panic!("{codec:?} sw={software}: {e}"));
            assert!(cover.frames.len() >= 2, "at least two frames in closed group");
            assert!(cover.frames[0].key, "closed group starts on a keyframe");
            assert_eq!(cover.audio.len(), 2, "main and extra audio track");

            // Compare header byte-for-byte with a second fresh encoder with identical config.
            let mut live_enc =
                open_cover_video(cfg, Arc::new(AtomicBool::new(false))).unwrap_or_else(|e| panic!("{e}"));
            let (y, uv) = rgba_to_nv12(&dark_rgba(320, 180), 320, 180);
            for i in 0..5 {
                let _ =
                    live_enc.encode(Frame::Nv12 { y: &y, y_stride: 320, uv: &uv, uv_stride: 320 }, i * 33_333, i == 0);
            }
            let _ = live_enc.flush();
            let Some(raw_hdr) = live_enc.header() else {
                panic!("missing encoder header");
            };
            let live_hdr = core_flv::video_header(codec, &raw_hdr);
            assert_eq!(cover.video_header, live_hdr, "{codec:?} sw={software}: headers must match byte for byte");
        }
    }

    #[test]
    fn bad_cover_pixels_fail_cleanly_without_panicking() {
        let spec = CoverSpec {
            video: VideoConfig {
                codec: VideoCodec::H264,
                input: PixelFormat::Nv12,
                width: 320,
                height: 180,
                fps_num: 30,
                fps_den: 1,
                bitrate_kbps: 1500,
                rate: RateControl::Cbr,
                keyframe_secs: 1,
                software: true,
                profile: H264Profile::High,
                bframes: false,
                preset: None,
                tune: None,
            },
            audio: AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 160 },
            extra_audio_tracks: 0,
            video_tracks: Vec::new(),
            rgba: vec![0; 16],
        };
        let Err(err) = make_cover(&spec, &Arc::new(AtomicBool::new(false))) else {
            panic!("bad pixels must error");
        };
        assert!(err.contains("pixels"));
    }

    #[test]
    fn two_presses_during_cover_keep_cover_unbroken_and_extend_wait() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(1, 0);
        let t0 = Instant::now();
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);
        assert!(o.filter_outgoing(Tag::Video { ms: 500, body: vec![0x17, 1, 0, 0, 0, 1] }).is_some());

        let c1 = o.cut(t0, Some(t0 - Duration::from_secs(3))).unwrap_or_else(|e| panic!("cut1: {e:?}"));
        assert_eq!(c1.cut_ms, 3000);
        assert_eq!(c1.back_ms, 7000);

        let mut emitted = Vec::new();
        o.pace_cover(t0 + Duration::from_millis(200), None, &mut emitted);
        let before_second = emitted.len();
        assert!(before_second > 0);
        assert!(o.is_covering());

        let t2 = t0 + Duration::from_millis(250);
        let c2 = o.cut(t2, Some(t0 + Duration::from_millis(100))).unwrap_or_else(|e| panic!("cut2: {e:?}"));
        assert_eq!(c2.cut_ms, 150);
        assert_eq!(c2.back_ms, 7000);
        // Same cover continues smoothly rather than restarting or re-sending headers.
        o.pace_cover(t0 + Duration::from_millis(400), None, &mut emitted);
        let times: Vec<u32> = emitted.iter().map(tag_ms).collect();
        assert!(times.windows(2).all(|w| ts_at_or_before(w[0], w[1])), "second press must not rewind cover timestamps");
    }

    #[test]
    fn press_before_start_drops_without_needing_cover() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), true);
        let t0 = Instant::now();
        assert!(o.can_cut(), "before anything went live, cutting needs no cover");
        let cut = o.cut(t0 + Duration::from_secs(2), Some(t0)).unwrap_or_else(|e| panic!("cut: {e:?}"));
        assert_eq!(cut.cut_ms, 2000);
        assert_eq!(cut.back_ms, 0);
        assert!(!o.is_covering());
        // After pre-live cut, non-keyframes are rejected until the main keyframe arrives.
        assert!(!o.accept_incoming(&Tag::Video { ms: 2000, body: vec![0x27, 1, 0, 0, 0] }));
        assert!(!o.accept_incoming(&Tag::Audio { ms: 2000, body: vec![0xAF, 1, 1] }));
        assert!(o.accept_incoming(&Tag::Video { ms: 2033, body: vec![0x17, 1, 0, 0, 0] }));
        assert!(o.accept_incoming(&Tag::Audio { ms: 2040, body: vec![0xAF, 1, 2] }));

        // A build error, however, disables Oops cleanly even before going live.
        o.set_cover_error("encoder init failed".into());
        assert!(!o.can_cut());
        assert_eq!(o.cut(t0 + Duration::from_secs(3), None), Err(OopsRefused::NotArmed));
    }

    #[test]
    fn new_header_drops_old_cover_for_main_extra_video_and_audio() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(1, 1);
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover.clone());
        assert!(o.readiness().is_ok());

        // Same header again stays valid and needs no rebuild.
        assert!(!o.on_header(&Tag::Video { ms: 100, body: cover.video_header.clone() }));
        assert!(o.readiness().is_ok());

        // Changed main video header invalidates cover and requests rebuild.
        let mut bad_main = cover.video_header.clone();
        bad_main.push(0x99);
        assert!(o.on_header(&Tag::Video { ms: 100, body: bad_main }));
        assert!(o.readiness().is_err());

        // Restore cover with updated main header, then test changed extra video header.
        let mut c2 = cover.clone();
        c2.video_header.push(0x99);
        o.set_cover(c2.clone());
        assert!(o.readiness().is_ok());
        let mut bad_ev = c2.extra_video[0].header.clone();
        bad_ev.push(0x77);
        assert!(o.on_header(&Tag::Video { ms: 200, body: bad_ev }));
        assert!(o.readiness().is_err());

        // Restore cover with updated extra video header, then test changed extra audio header.
        let mut c3 = c2;
        c3.extra_video[0].header.push(0x77);
        o.set_cover(c3.clone());
        assert!(o.readiness().is_ok());
        let mut bad_ea = c3.audio[1].header.clone();
        bad_ea.push(0x55);
        assert!(o.on_header(&Tag::Audio { ms: 300, body: bad_ea }));
        assert!(o.readiness().is_err());
    }

    #[test]
    fn audio_drop_floor_across_multiple_tracks_and_u32_wrap() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(1, 0);
        let t0 = Instant::now();
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);

        // Last pre-cut tag sits near u32::MAX; cover base_ms = u32::MAX - 9, return key at ms = 50.
        assert!(o.filter_outgoing(Tag::Audio { ms: u32::MAX - 10, body: vec![0xAF, 1, 1] }).is_some());
        o.cut(t0, Some(t0)).unwrap_or_else(|e| panic!("cut: {e:?}"));
        let mut emitted = Vec::new();
        o.pace_cover(t0 + Duration::from_millis(80), Some(50), &mut emitted);
        o.finish_cover(50);

        // Track 0 drops up through floor=50 (including wrapped u32::MAX - 2 and exact 50), passes 51+.
        assert!(o.filter_outgoing(Tag::Audio { ms: u32::MAX - 2, body: vec![0xAF, 1, 2] }).is_none());
        assert!(o.filter_outgoing(Tag::Audio { ms: 50, body: vec![0xAF, 1, 3] }).is_none());
        assert!(o.filter_outgoing(Tag::Audio { ms: 51, body: vec![0xAF, 1, 4] }).is_some());
        // After track 0 clears, a later tag still passes.
        assert!(o.filter_outgoing(Tag::Audio { ms: 70, body: vec![0xAF, 1, 5] }).is_some());

        // Track 1 clears independently: 49 and 50 are still dropped even though track 0 cleared!
        assert!(
            o.filter_outgoing(Tag::Audio { ms: 49, body: vec![0x95, 0x01, b'm', b'p', b'4', b'a', 1, 1] }).is_none()
        );
        assert!(
            o.filter_outgoing(Tag::Audio { ms: 50, body: vec![0x95, 0x01, b'm', b'p', b'4', b'a', 1, 2] }).is_none()
        );
        assert!(
            o.filter_outgoing(Tag::Audio { ms: 51, body: vec![0x95, 0x01, b'm', b'p', b'4', b'a', 1, 3] }).is_some()
        );
    }

    #[test]
    fn back_ms_counts_down_before_and_after_keyframe() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(0, 0);
        let t0 = Instant::now();
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);
        assert!(o.filter_outgoing(Tag::Video { ms: 100, body: vec![0x17, 1, 0, 0, 0, 1] }).is_some());
        assert_eq!(o.back_ms(t0, None), 0);

        o.cut(t0, Some(t0)).unwrap_or_else(|e| panic!("cut: {e:?}"));
        assert_eq!(o.back_ms(t0 + Duration::from_millis(400), None), 6600);

        // Once K_next arrives at t0 + 1200ms, return target is k_at + 5000ms = t0 + 6200ms.
        let k_at = t0 + Duration::from_millis(1200);
        assert_eq!(o.back_ms(t0 + Duration::from_millis(2200), Some(k_at)), 4000);
        assert_eq!(o.back_ms(t0 + Duration::from_millis(6500), Some(k_at)), 0);
    }

    #[test]
    fn extra_video_track_gates_on_main_and_own_keyframe() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(0, 1);
        let ev_key = cover.extra_video[0].frames[0].body.clone();
        let ev_p = cover.extra_video[0].frames[1].body.clone();
        assert!(is_main_keyframe(&Tag::Video { ms: 0, body: cover.frames[0].body.clone() }));
        assert!(!is_main_keyframe(&Tag::Video { ms: 0, body: ev_key.clone() }));

        let t0 = Instant::now();
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);
        assert!(o.filter_outgoing(Tag::Video { ms: 10, body: vec![0x17, 1, 0, 0, 0, 1] }).is_some());
        o.cut(t0, Some(t0)).unwrap_or_else(|e| panic!("cut: {e:?}"));

        // Extra track keyframe cannot pass before main video keyframe arrives.
        assert!(!o.accept_incoming(&Tag::Video { ms: 100, body: ev_key.clone() }));
        assert!(o.accept_incoming(&Tag::Video { ms: 120, body: vec![0x17, 1, 0, 0, 0, 2] }));
        // After main keyframe arrives, extra track P-frame still waits for extra track's own keyframe.
        assert!(!o.accept_incoming(&Tag::Video { ms: 130, body: ev_p.clone() }));
        assert!(o.accept_incoming(&Tag::Video { ms: 140, body: ev_key }));
        assert!(o.accept_incoming(&Tag::Video { ms: 160, body: ev_p }));
    }

    fn main_tag(ms: u32, key: bool) -> Tag {
        Tag::Video { ms, body: vec![if key { 0x17 } else { 0x27 }, 1, 0, 0, 0, 1] }
    }

    fn live_and_cut(extra_video: usize, t0: Instant) -> Oops {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), false);
        let cover = test_cover_with(0, extra_video);
        feed_matching_headers(&mut o, &cover);
        o.set_cover(cover);
        // The stream is out up to 1000 ms; the encoder is a delay ahead.
        assert!(o.accept_incoming(&main_tag(6000, false)));
        assert!(o.filter_outgoing(main_tag(1000, true)).is_some());
        o.cut(t0, Some(t0)).unwrap_or_else(|e| panic!("cut: {e:?}"));
        o
    }

    #[test]
    fn an_extra_quality_never_returns_before_the_main_keyframe() {
        let mut o = live_and_cut(1, Instant::now());
        let key = |ms| Tag::Video { ms, body: vec![0x96, 0x03, b'a', b'v', b'c', b'1', 1, 0] };
        assert!(o.accept_incoming(&main_tag(7000, true)));
        // Its own encoder runs late and hands over an older keyframe: the cover is past that.
        assert!(!o.accept_incoming(&key(6967)));
        assert!(o.accept_incoming(&key(7000)));
        // Only right after a cut: later keyframes are never held against the old one.
        assert!(o.accept_incoming(&key(6990)));
    }

    #[test]
    fn the_cover_waits_for_a_frozen_encoder_instead_of_passing_it() {
        let t0 = Instant::now();
        let mut o = live_and_cut(0, t0);
        // Nothing comes from the encoder for 20 s: the cover stops at its last picture (6000 ms).
        let mut out = Vec::new();
        o.pace_cover(t0 + Duration::from_secs(20), None, &mut out);
        let last = out.iter().map(tag_ms).max().unwrap_or(0);
        assert!((5_900..=6_000).contains(&last), "{last}");
        // It wakes with a keyframe that follows its own last picture: still ahead of the cover.
        assert!(o.accept_incoming(&main_tag(6033, true)));
        let mut more = Vec::new();
        o.pace_cover(t0 + Duration::from_secs(25), Some(6033), &mut more);
        o.finish_cover(6033);
        assert!(more.iter().all(|t| ts_before(tag_ms(t), 6033)));
        assert!(o.filter_outgoing(main_tag(6033, true)).is_some());
    }

    #[test]
    fn a_cover_that_never_fitted_is_not_made_again_and_again() {
        let mut o = Oops::new(Duration::from_secs(5), Duration::from_secs(2), true);
        let cover = test_cover_with(1, 1);
        o.set_cover(cover.clone());
        let odd = |b: &[u8]| [b, &[0x42]].concat();
        for _ in 0..3 {
            assert!(!o.on_header(&Tag::Video { ms: 0, body: odd(&cover.video_header) }));
            assert!(!o.on_header(&Tag::Video { ms: 0, body: odd(&cover.extra_video[0].header) }));
            assert!(!o.on_header(&Tag::Audio { ms: 0, body: odd(&cover.audio[0].header) }));
            assert!(!o.on_header(&Tag::Audio { ms: 0, body: odd(&cover.audio[1].header) }));
        }
        assert!(o.mismatch_logged, "said once in the log");
        assert!(o.readiness().is_err());
        // The stream really changes: worth another try, once.
        let next = [&cover.video_header[..], &[0x43]].concat();
        assert!(o.on_header(&Tag::Video { ms: 0, body: next.clone() }));
        assert!(!o.on_header(&Tag::Video { ms: 0, body: next }));
    }

    #[test]
    fn a_second_press_works_while_the_next_cover_has_failed() {
        let t0 = Instant::now();
        let mut o = live_and_cut(0, t0);
        o.set_cover_error("no encoder".into());
        assert!(o.can_cut());
        assert!(o.cut(t0 + Duration::from_secs(1), None).is_ok());
        o.finish_cover(9000);
        assert!(!o.can_cut(), "but not a new one after it");
    }
}
