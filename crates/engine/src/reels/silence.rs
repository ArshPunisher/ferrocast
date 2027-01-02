//! Neural VAD silence analyzer and non-destructive timeline cutter for Reels.
//!
//! Uses `ferrocore::afx::VoiceDetector` (wrapping `nnnoiseless` RNNoise VAD at 48 kHz) combined
//! with an RMS energy floor and boundary padding so short natural pauses between words are kept
//! while dead air, steady room hum, and impulsive clicks are identified and cut cleanly from a
//! [`ReelDoc`].

use std::collections::{HashMap, HashSet};

use ferrocore::afx::VoiceDetector;
use serde::{Deserialize, Serialize};

use super::doc::{AudioItem, MAX_REEL, MIN_SEGMENT, Marker, Ms, Overlay, ReelDoc, Segment, TextItem, Word, Zoom};

/// Expected sample rate (Hz) for [`find_silences_pcm`].
pub const ANALYSIS_SAMPLE_RATE: u32 = 48_000;
/// Samples per 10 ms analysis frame at 48 kHz (`nnnoiseless::FRAME_SIZE`).
pub const FRAME_SAMPLES: usize = 480;
/// Duration (ms) of one 480-sample frame at 48 kHz.
pub const FRAME_MS: Ms = 10;

const MAX_SEGMENTS: usize = 200;
const MAX_ITEMS: usize = 300;
const MAX_KEYS: usize = 100;
const MAX_SOURCE: Ms = 48 * 3_600_000;

/// Configuration for [`find_silences_pcm`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SilenceConfig {
    /// Minimum contiguous non-speech pause duration (ms) to treat as cuttable silence.
    pub min_pause_ms: u64,
    /// Padding (ms) preserved before speech starts and after speech ends so word edges aren't clipped.
    pub pad_ms: u64,
    /// Neural VAD probability threshold (`0.0..=1.0`) above which a frame is treated as speech.
    pub speech_prob_threshold: f32,
    /// Minimum RMS energy floor (dBFS) required for a frame to be considered speech.
    pub energy_floor_db: f32,
}

impl Default for SilenceConfig {
    fn default() -> Self {
        Self { min_pause_ms: 400, pad_ms: 120, speech_prob_threshold: 0.50, energy_floor_db: -45.0 }
    }
}

/// A detected or cuttable silence span `[start_ms, end_ms)` on the reel timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilenceSpan {
    pub start_ms: Ms,
    pub end_ms: Ms,
}

impl SilenceSpan {
    /// Duration of this silence span in milliseconds.
    #[must_use]
    pub fn dur_ms(&self) -> Ms {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

/// Summary of timeline changes produced by [`cut_silence_from_doc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CutSummary {
    pub original_ms: Ms,
    pub cut_ms: Ms,
    pub remaining_ms: Ms,
    pub spans_cut: usize,
    pub segments_before: usize,
    pub segments_after: usize,
    /// True when cutting all pauses would exceed the reel segment/item limit and the edit was
    /// skipped to avoid dropping trailing clips.
    #[serde(default)]
    pub hit_segment_cap: bool,
}

/// Analyzes 48 kHz mono PCM samples (`-1.0..=1.0`) with neural VAD + RMS energy floor and returns
/// sorted, non-overlapping [`SilenceSpan`]s exceeding `cfg.min_pause_ms` with `cfg.pad_ms`
/// preserved around speech boundaries.
///
/// Empty, very short, or NaN/Inf-containing buffers are handled safely without panicking.
#[must_use]
pub fn find_silences_pcm(samples_mono_48k: &[f32], cfg: &SilenceConfig) -> Vec<SilenceSpan> {
    if samples_mono_48k.is_empty() {
        return Vec::new();
    }
    let total_ms = (samples_mono_48k.len() as u64).saturating_mul(1000) / u64::from(ANALYSIS_SAMPLE_RATE);
    if total_ms == 0 {
        return Vec::new();
    }
    let min_pause_ms = cfg.min_pause_ms.max(1);
    if total_ms < min_pause_ms {
        return Vec::new();
    }

    let prob_thresh =
        if cfg.speech_prob_threshold.is_finite() { cfg.speech_prob_threshold.clamp(0.0, 1.0) } else { 0.50 };
    let floor_db = if cfg.energy_floor_db.is_finite() { cfg.energy_floor_db.clamp(-120.0, 0.0) } else { -45.0 };
    let floor_rms = 10f32.powf(floor_db / 20.0);

    let mut vad = VoiceDetector::new(prob_thresh, ANALYSIS_SAMPLE_RATE);
    let num_chunks = samples_mono_48k.len().div_ceil(FRAME_SAMPLES);
    let mut frames: Vec<(Ms, Ms, bool)> = Vec::with_capacity(num_chunks);
    let mut scratch = [0.0f32; FRAME_SAMPLES];

    for (idx, chunk) in samples_mono_48k.chunks(FRAME_SAMPLES).enumerate() {
        let start_ms = idx as u64 * FRAME_MS;
        let end_ms = ((idx as u64 + 1) * FRAME_MS).min(total_ms);
        if end_ms <= start_ms {
            break;
        }
        scratch.fill(0.0);
        let mut sum_sq = 0.0f64;
        for (dst, &s) in scratch.iter_mut().zip(chunk) {
            let clean = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
            *dst = clean;
            sum_sq += f64::from(clean) * f64::from(clean);
        }
        let rms = (sum_sq / chunk.len().max(1) as f64).sqrt() as f32;
        let prob = vad.process_mono_frame(&scratch);
        let is_speech = rms >= floor_rms && prob >= prob_thresh;
        frames.push((start_ms, end_ms, is_speech));
    }

    if frames.is_empty() {
        return Vec::new();
    }

    // Suppress isolated single-frame (10 ms) speech blips inside non-speech runs so transient
    // artifacts cannot fragment an otherwise continuous dead-air pause.
    if frames.len() >= 3 {
        let prev_speech: Vec<bool> = frames.iter().map(|f| f.2).collect();
        for i in 1..frames.len() - 1 {
            if prev_speech[i] && !prev_speech[i - 1] && !prev_speech[i + 1] {
                frames[i].2 = false;
            }
        }
    }

    // Collect contiguous non-speech intervals, filter by `min_pause_ms`, then apply `pad_ms`
    // only on edges adjacent to speech.
    let mut raw_silences: Vec<SilenceSpan> = Vec::new();
    let mut cur_start: Option<Ms> = None;
    let mut cur_end: Ms = 0;

    for &(s, e, speech) in &frames {
        if !speech {
            if cur_start.is_none() {
                cur_start = Some(s);
            }
            cur_end = e;
        } else if let Some(rs) = cur_start.take() {
            push_padded_silence(&mut raw_silences, rs, cur_end, total_ms, min_pause_ms, cfg.pad_ms);
        }
    }
    if let Some(rs) = cur_start {
        push_padded_silence(&mut raw_silences, rs, cur_end, total_ms, min_pause_ms, cfg.pad_ms);
    }

    merge_spans(&raw_silences, total_ms)
}

fn push_padded_silence(
    out: &mut Vec<SilenceSpan>,
    raw_start: Ms,
    raw_end: Ms,
    total_ms: Ms,
    min_pause_ms: u64,
    pad_ms: u64,
) {
    if raw_end.saturating_sub(raw_start) < min_pause_ms {
        return;
    }
    let start_ms = if raw_start > 0 { raw_start.saturating_add(pad_ms) } else { 0 };
    let end_ms = if raw_end < total_ms { raw_end.saturating_sub(pad_ms) } else { total_ms };
    if end_ms > start_ms {
        out.push(SilenceSpan { start_ms, end_ms });
    }
}

fn merge_spans(spans: &[SilenceSpan], limit_ms: Ms) -> Vec<SilenceSpan> {
    let mut cleaned: Vec<SilenceSpan> = spans
        .iter()
        .filter_map(|s| {
            let start_ms = s.start_ms.min(limit_ms);
            let end_ms = s.end_ms.min(limit_ms);
            (end_ms > start_ms).then_some(SilenceSpan { start_ms, end_ms })
        })
        .collect();
    cleaned.sort_by_key(|s| (s.start_ms, s.end_ms));
    let mut merged: Vec<SilenceSpan> = Vec::with_capacity(cleaned.len());
    for span in cleaned {
        if let Some(last) = merged.last_mut()
            && span.start_ms <= last.end_ms
        {
            last.end_ms = last.end_ms.max(span.end_ms);
        } else {
            merged.push(span);
        }
    }
    merged
}

fn complement_intervals(total_ms: Ms, cuts: &[SilenceSpan]) -> Vec<(Ms, Ms)> {
    let mut kept = Vec::new();
    let mut cursor = 0;
    for c in cuts {
        if c.start_ms > cursor {
            kept.push((cursor, c.start_ms));
        }
        cursor = cursor.max(c.end_ms);
    }
    if cursor < total_ms {
        kept.push((cursor, total_ms));
    }
    kept
}

fn map_timeline(t: Ms, anchors: &[(Ms, Ms, Ms)]) -> Ms {
    // `anchors` is sorted by `(orig_start, orig_end)` with `(orig_start, orig_end, new_start)`.
    // For transition overlaps where two adjacent anchors share `[orig_start, orig_end]`, the
    // earlier anchor covers up to its end and subsequent anchors cover past it, keeping
    // the mapping monotonically non-decreasing.
    if anchors.is_empty() {
        return t;
    }
    let mut best = 0;
    for &(oa, ob, na) in anchors {
        if t <= oa {
            best = best.max(na);
            break;
        }
        if t <= ob {
            let mapped = na.saturating_add(t - oa);
            best = best.max(mapped);
            return best;
        }
        best = best.max(na.saturating_add(ob - oa));
    }
    best
}

fn unique_id(base: &str, suffix_idx: usize, used: &mut HashSet<String>) -> String {
    let prefix30: String = base.chars().take(30).collect();
    let candidate = format!("{prefix30}_{suffix_idx}");
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let prefix26: String = base.chars().take(26).collect();
    let mut n = suffix_idx + 1;
    loop {
        let alt = format!("{prefix26}_{n}");
        if used.insert(alt.clone()) {
            return alt;
        }
        n += 1;
    }
}

fn slice_zooms(zooms: &[Zoom], rel_start: Ms, rel_end: Ms) -> Vec<Zoom> {
    let new_seg_len = rel_end.saturating_sub(rel_start);
    let mut out = Vec::new();
    for z in zooms {
        let z_end = z.at.saturating_add(z.dur);
        let is = z.at.max(rel_start);
        let ie = z_end.min(rel_end);
        if ie <= is {
            continue;
        }
        let dur = ie - is;
        let new_at = is - rel_start;
        if new_at.saturating_add(dur) > new_seg_len {
            continue;
        }
        let (in_dur, out_dur) = clamp_pair(z.in_dur, z.out_dur, dur);
        out.push(Zoom { at: new_at, dur, in_dur, out_dur, ..*z });
        if out.len() >= MAX_KEYS {
            break;
        }
    }
    out
}

fn clamp_pair(a: Ms, b: Ms, total: Ms) -> (Ms, Ms) {
    let sum = a.saturating_add(b);
    if sum <= total {
        return (a, b);
    }
    if sum == 0 {
        return (0, 0);
    }
    let a_new = ((u128::from(a) * u128::from(total)) / u128::from(sum)) as Ms;
    let b_new = total.saturating_sub(a_new).min(b);
    (a_new, b_new)
}

/// Removes `silences` from `doc` cleanly, splitting/trimming segments while preserving
/// [`MIN_SEGMENT`] (100 ms), remapping captions, overlays, text items, audio items, and markers,
/// and guaranteeing the returned [`ReelDoc`] passes [`ReelDoc::validate`].
#[must_use]
pub fn cut_silence_from_doc(doc: &ReelDoc, silences: &[SilenceSpan]) -> (ReelDoc, CutSummary) {
    let (orig_starts, original_ms) = doc.layout_main();
    let segments_before = doc.main.len();
    let no_op = |hit_segment_cap: bool| {
        (
            doc.clone(),
            CutSummary {
                original_ms,
                cut_ms: 0,
                remaining_ms: original_ms,
                spans_cut: 0,
                segments_before,
                segments_after: segments_before,
                hit_segment_cap,
            },
        )
    };

    if doc.main.is_empty() || original_ms == 0 || silences.is_empty() {
        return no_op(false);
    }

    let req_cuts = merge_spans(silences, original_ms);
    if req_cuts.is_empty() {
        return no_op(false);
    }
    let kept = complement_intervals(original_ms, &req_cuts);
    if kept.is_empty() {
        return no_op(false);
    }

    let mut used_ids: HashSet<String> = HashSet::new();
    for s in &doc.main {
        used_ids.insert(s.id.clone());
    }
    for o in &doc.overlays {
        used_ids.insert(o.id.clone());
    }
    for t in &doc.texts {
        used_ids.insert(t.id.clone());
    }
    for a in &doc.audio {
        used_ids.insert(a.id.clone());
    }
    for m in &doc.markers {
        used_ids.insert(m.id.clone());
    }

    let mut new_main: Vec<Segment> = Vec::with_capacity(doc.main.len());
    let mut surviving_segments: Vec<(String, Ms, Ms)> = Vec::new();
    let mut piece_counter = 1usize;

    for (seg_idx, seg) in doc.main.iter().enumerate() {
        let seg_start = orig_starts[seg_idx];
        let seg_len = seg.len_ms();
        let seg_end = seg_start.saturating_add(seg_len);

        let mut seg_pieces: Vec<(Ms, Ms)> = Vec::new();
        for &(ka, kb) in &kept {
            let ia = seg_start.max(ka);
            let ib = seg_end.min(kb);
            if ib > ia && ib - ia >= MIN_SEGMENT {
                seg_pieces.push((ia, ib));
            }
        }

        for (piece_idx, (ia, ib)) in seg_pieces.into_iter().enumerate() {
            let rel_a = ia - seg_start;
            let rel_b = ib - seg_start;
            let new_start = seg.start.saturating_add((rel_a as f64 * seg.speed).round() as Ms);
            let new_end = seg.start.saturating_add((rel_b as f64 * seg.speed).round() as Ms).min(seg.end);
            if new_end <= new_start {
                continue;
            }
            let candidate_len = (new_end.saturating_sub(new_start) as f64 / seg.speed).round() as Ms;
            if candidate_len < MIN_SEGMENT {
                continue;
            }
            // Refuse to silently drop trailing timeline content when splitting exceeds the document cap.
            if new_main.len() >= MAX_SEGMENTS {
                return no_op(true);
            }

            let id = if piece_idx == 0 {
                seg.id.clone()
            } else {
                let id = unique_id(&seg.id, piece_counter, &mut used_ids);
                piece_counter += 1;
                id
            };
            // Keep incoming transition only on the first piece if its start wasn't trimmed.
            let transition = if piece_idx == 0 && rel_a == 0 { seg.transition } else { None };
            let zooms = slice_zooms(&seg.zooms, rel_a, rel_b);

            new_main.push(Segment {
                id,
                media: seg.media.clone(),
                cam: seg.cam.clone(),
                cam_area: seg.cam_area,
                start: new_start,
                end: new_end,
                speed: seg.speed,
                volume: seg.volume,
                detached: seg.detached,
                layout: seg.layout.clone(),
                zooms,
                colour: seg.colour.clone(),
                transition,
            });
            surviving_segments.push((seg.id.clone(), ia, ib));
        }
    }

    if new_main.is_empty() {
        return no_op(false);
    }

    // Sanitize transitions so validate() holds even after segment trims.
    new_main[0].transition = None;
    for i in 1..new_main.len() {
        if let Some(mut tr) = new_main[i].transition {
            let room = new_main[i - 1].len_ms().min(new_main[i].len_ms()) / 2;
            if room < 60 {
                new_main[i].transition = None;
            } else {
                tr.dur = tr.dur.clamp(60, room);
                new_main[i].transition = Some(tr);
            }
        }
    }

    // Build effective cuts as the complement of the union of surviving timeline intervals.
    let mut sorted_surviving: Vec<(Ms, Ms)> = surviving_segments.iter().map(|&(_, a, b)| (a, b)).collect();
    sorted_surviving.sort_by_key(|&(a, b)| (a, b));
    let mut merged_surviving: Vec<(Ms, Ms)> = Vec::with_capacity(sorted_surviving.len());
    for (a, b) in sorted_surviving {
        if let Some(last) = merged_surviving.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
        } else {
            merged_surviving.push((a, b));
        }
    }
    let mut effective_cuts = Vec::new();
    let mut cur = 0;
    for &(sa, sb) in &merged_surviving {
        if sa > cur {
            effective_cuts.push(SilenceSpan { start_ms: cur, end_ms: sa });
        }
        cur = cur.max(sb);
    }
    if cur < original_ms {
        effective_cuts.push(SilenceSpan { start_ms: cur, end_ms: original_ms });
    }
    let effective_cuts = merge_spans(&effective_cuts, original_ms);

    let mut out = doc.clone();
    out.main = new_main;
    let (new_starts, new_total) = out.layout_main();
    if new_total > MAX_REEL {
        return no_op(false);
    }

    // Build exact piecewise `(orig_start, orig_end, new_start)` anchors from the final
    // `layout_main()` positions so caption/overlay/audio/marker timestamps stay exact even when
    // segment transitions shrink or drop. Also index anchors by original segment ID so linked
    // audio maps through its own segment's surviving piece even across clamped transitions.
    let mut anchors: Vec<(Ms, Ms, Ms)> = Vec::with_capacity(surviving_segments.len());
    let mut seg_anchors: HashMap<String, Vec<(Ms, Ms, Ms)>> = HashMap::new();
    for ((orig_seg_id, oa, ob), &na) in surviving_segments.iter().zip(&new_starts) {
        anchors.push((*oa, *ob, na));
        seg_anchors.entry(orig_seg_id.clone()).or_default().push((*oa, *ob, na));
    }

    // Remap caption words.
    if let Some(cap) = &mut out.captions {
        let mut new_words: Vec<Word> = Vec::with_capacity(cap.words.len());
        for w in &cap.words {
            let na = map_timeline(w.at, &anchors);
            let nb = map_timeline(w.end, &anchors);
            if nb > na && nb <= MAX_SOURCE {
                new_words.push(Word { at: na, end: nb, text: w.text.clone(), key: w.key, line: w.line });
            }
        }
        cap.words = new_words;
    }

    // Remap overlays.
    let mut new_overlays: Vec<Overlay> = Vec::with_capacity(out.overlays.len());
    for o in &out.overlays {
        let na = map_timeline(o.at, &anchors);
        let nb = map_timeline(o.at.saturating_add(o.dur), &anchors).min(new_total);
        if nb <= na || na >= new_total {
            continue;
        }
        let dur = (nb - na).min(MAX_REEL);
        let (fade_in, fade_out) = clamp_pair(o.fade_in, o.fade_out, dur);
        let mut keys = Vec::with_capacity(o.keys.len());
        let mut last_at: Option<Ms> = None;
        for k in &o.keys {
            let kat = map_timeline(o.at.saturating_add(k.at), &anchors).saturating_sub(na).min(dur);
            if last_at.is_none_or(|prev| kat > prev) {
                last_at = Some(kat);
                keys.push(super::doc::Key { at: kat, ..*k });
            }
        }
        new_overlays.push(Overlay {
            id: o.id.clone(),
            media: o.media.clone(),
            lane: o.lane,
            at: na,
            dur,
            w: o.w,
            h: o.h,
            place: o.place,
            opacity: o.opacity,
            sprite: o.sprite,
            keys,
            fade_in,
            fade_out,
        });
    }
    out.overlays = new_overlays;

    // Remap texts.
    let mut new_texts: Vec<TextItem> = Vec::with_capacity(out.texts.len());
    for t in &out.texts {
        let na = map_timeline(t.at, &anchors);
        let nb = map_timeline(t.at.saturating_add(t.dur), &anchors).min(new_total);
        if nb <= na || na >= new_total {
            continue;
        }
        let dur = (nb - na).min(MAX_REEL);
        let (enter_dur, exit_dur) = clamp_pair(t.enter_dur, t.exit_dur, dur);
        new_texts.push(TextItem {
            id: t.id.clone(),
            lane: t.lane,
            at: na,
            dur,
            text: t.text.clone(),
            style: t.style.clone(),
            place: t.place,
            align: t.align,
            enter: t.enter,
            enter_dur,
            exit: t.exit,
            exit_dur,
        });
    }
    out.texts = new_texts;

    // Remap audio items: voice/linked items split along kept intervals to stay synced;
    // background/music items trim cleanly to the shortened timeline.
    let kept_effective = complement_intervals(original_ms, &effective_cuts);
    let mut new_audio: Vec<AudioItem> = Vec::with_capacity(out.audio.len());
    let base_items = out.overlays.len() + out.texts.len();
    for a in &out.audio {
        if a.voice || a.link.is_some() {
            let a_end = a.at.saturating_add(a.dur);
            let mut sub_spans: Vec<(Ms, Ms)> = Vec::new();
            for &(ka, kb) in &kept_effective {
                let ia = a.at.max(ka);
                let ib = a_end.min(kb);
                if ib > ia {
                    sub_spans.push((ia, ib));
                }
            }
            let link_anchors = a.link.as_deref().and_then(|id| seg_anchors.get(id)).map(Vec::as_slice);
            let total_pieces = sub_spans.len();
            for (p_idx, (ia, ib)) in sub_spans.into_iter().enumerate() {
                let na = map_timeline(ia, link_anchors.unwrap_or(&anchors));
                if na >= new_total {
                    continue;
                }
                let dur = (ib - ia).min(new_total - na).min(MAX_REEL);
                if dur == 0 {
                    continue;
                }
                let delta_src = ((ia - a.at) as f64 * a.speed).round() as Ms;
                let new_start = a.start.saturating_add(delta_src);
                let src_end = new_start.saturating_add((dur as f64 * a.speed).round() as Ms);
                if new_start > MAX_SOURCE || (!a.repeat && src_end > MAX_SOURCE) {
                    continue;
                }
                if base_items + new_audio.len() >= MAX_ITEMS {
                    return no_op(true);
                }
                let id = if p_idx == 0 {
                    a.id.clone()
                } else {
                    let id = unique_id(&a.id, piece_counter, &mut used_ids);
                    piece_counter += 1;
                    id
                };
                let raw_fi = if p_idx == 0 { a.fade_in } else { 0 };
                let raw_fo = if p_idx + 1 == total_pieces { a.fade_out } else { 0 };
                let (fade_in, fade_out) = clamp_pair(raw_fi, raw_fo, dur);
                new_audio.push(AudioItem {
                    id,
                    media: a.media.clone(),
                    lane: a.lane,
                    at: na,
                    start: new_start,
                    dur,
                    volume: a.volume,
                    fade_in,
                    fade_out,
                    repeat: a.repeat,
                    loop_offset: a.loop_offset,
                    duck: a.duck,
                    speed: a.speed,
                    voice: a.voice,
                    link: a.link.clone(),
                });
            }
        } else {
            let na = map_timeline(a.at, &anchors);
            let nb = map_timeline(a.at.saturating_add(a.dur), &anchors).min(new_total);
            if nb <= na || na >= new_total {
                continue;
            }
            if base_items + new_audio.len() >= MAX_ITEMS {
                return no_op(true);
            }
            let dur = (nb - na).min(MAX_REEL);
            let (fade_in, fade_out) = clamp_pair(a.fade_in, a.fade_out, dur);
            new_audio.push(AudioItem {
                id: a.id.clone(),
                media: a.media.clone(),
                lane: a.lane,
                at: na,
                start: a.start,
                dur,
                volume: a.volume,
                fade_in,
                fade_out,
                repeat: a.repeat,
                loop_offset: a.loop_offset,
                duck: a.duck,
                speed: a.speed,
                voice: a.voice,
                link: a.link.clone(),
            });
        }
    }
    out.audio = new_audio;

    // Remap markers.
    out.markers = out
        .markers
        .iter()
        .map(|m| Marker {
            id: m.id.clone(),
            at: map_timeline(m.at, &anchors).min(new_total).min(MAX_REEL),
            colour: m.colour,
            label: m.label.clone(),
        })
        .collect();

    if out.validate().is_err() {
        return no_op(false);
    }

    let cut_ms = original_ms.saturating_sub(new_total);
    let summary = CutSummary {
        original_ms,
        cut_ms,
        remaining_ms: new_total,
        spans_cut: effective_cuts.len(),
        segments_before,
        segments_after: out.main.len(),
        hit_segment_cap: false,
    };
    (out, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_to_mul(db: f32) -> f32 {
        10f32.powf(db / 20.0)
    }

    fn voiced_speech_48k(secs: f32, target_rms: f32) -> Vec<f32> {
        let rate = ANALYSIS_SAMPLE_RATE as usize;
        let n = (rate as f32 * secs) as usize;
        let mut out = Vec::with_capacity(n);
        let mut phase = 0.0f64;
        for i in 0..n {
            let t = i as f64 / f64::from(ANALYSIS_SAMPLE_RATE);
            let f0 = 135.0 + 12.0 * (std::f64::consts::TAU * 0.65 * t).sin();
            phase += std::f64::consts::TAU * f0 / f64::from(ANALYSIS_SAMPLE_RATE);
            let f1 = 550.0 + 150.0 * (std::f64::consts::TAU * 0.9 * t).sin();
            let f2 = 1650.0 + 350.0 * (std::f64::consts::TAU * 0.7 * t).cos();
            let mut s = 0.0f64;
            for k in 1..=20 {
                let fk = f0 * f64::from(k);
                let g1 = 1.0 / ((fk - f1).powi(2) + 45.0f64.powi(2)).sqrt();
                let g2 = 0.6 / ((fk - f2).powi(2) + 65.0f64.powi(2)).sqrt();
                s += (phase * f64::from(k)).sin() * (g1 + g2) / f64::from(k).powf(0.5);
            }
            let syll = 0.65 + 0.35 * (0.5 + 0.5 * (std::f64::consts::TAU * 3.5 * t).sin());
            out.push((s * syll) as f32);
        }
        let rms = (out.iter().map(|v| v * v).sum::<f32>() / out.len().max(1) as f32).sqrt().max(1e-9);
        for v in &mut out {
            *v *= target_rms / rms;
        }
        out
    }

    fn full_doc() -> ReelDoc {
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")).expect("valid fixture")
    }

    #[test]
    fn find_silences_handles_empty_short_and_nan_inputs() {
        let cfg = SilenceConfig::default();
        assert!(find_silences_pcm(&[], &cfg).is_empty());
        assert!(find_silences_pcm(&vec![0.0; 480 * 5], &cfg).is_empty());

        let nan_pcm = vec![f32::NAN; 48_000];
        let spans = find_silences_pcm(&nan_pcm, &cfg);
        assert_eq!(spans, vec![SilenceSpan { start_ms: 0, end_ms: 1000 }]);
    }

    #[test]
    fn find_silences_keeps_short_pauses_and_cuts_long_dead_air_even_with_clicks() {
        let r = ANALYSIS_SAMPLE_RATE as usize;
        let speech_1 = voiced_speech_48k(1.0, db_to_mul(-18.0));
        let short_pause = vec![0.0f32; r * 200 / 1000]; // 200 ms < 400 ms min_pause
        let speech_2 = voiced_speech_48k(1.0, db_to_mul(-18.0));
        // 1200 ms pause with a mechanical keyboard click right in the middle
        let mut long_pause = vec![0.0f32; r * 1200 / 1000];
        let mut seed = 42u32;
        for k in 0..240 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let w = ((seed >> 8) as f32 / 8_388_608.0) - 1.0;
            long_pause[r * 600 / 1000 + k] = w * 0.4 * (-6.0 * k as f32 / 240.0).exp();
        }
        let speech_3 = voiced_speech_48k(1.0, db_to_mul(-18.0));

        let mut pcm = Vec::new();
        pcm.extend(&speech_1);
        pcm.extend(&short_pause);
        pcm.extend(&speech_2);
        pcm.extend(&long_pause);
        pcm.extend(&speech_3);

        let spans = find_silences_pcm(&pcm, &SilenceConfig::default());
        assert_eq!(spans.len(), 1, "expected only the long pause to be detected: {spans:?}");
        // Speech 1+2 ends around 2200 ms, Speech 3 starts around 3400 ms; with 120 ms pad, cut ~[2320, 3280].
        assert!(spans[0].start_ms >= 2250 && spans[0].start_ms <= 2450, "start_ms={}", spans[0].start_ms);
        assert!(spans[0].end_ms >= 3150 && spans[0].end_ms <= 3350, "end_ms={}", spans[0].end_ms);
    }

    #[test]
    fn cut_silence_from_doc_splits_segments_shifts_captions_and_validates() {
        let mut doc = full_doc();
        let (_, orig_ms) = doc.layout_main();
        assert_eq!(orig_ms, 7600);

        // Cut 1000 ms in middle of first segment [1000..2000] and 500 ms in second [6400..6900]
        // (preserving 800 ms before the cut so the 400 ms transition stays intact).
        let silences = [SilenceSpan { start_ms: 1000, end_ms: 2000 }, SilenceSpan { start_ms: 6400, end_ms: 6900 }];
        let (cut_doc, summary) = cut_silence_from_doc(&doc, &silences);
        cut_doc.validate().expect("cut doc must validate");

        assert_eq!(summary.original_ms, 7600);
        assert_eq!(summary.cut_ms, 1500);
        assert_eq!(summary.remaining_ms, 6100);
        assert_eq!(summary.spans_cut, 2);
        assert!(cut_doc.main.len() > doc.main.len());

        // Word inside [1000..2000] drops; words after 2000 shift earlier by 1000 ms, and
        // words after 6900 shift earlier by 1500 ms.
        doc.captions.as_mut().expect("captions").words.push(Word {
            at: 2500,
            end: 2900,
            text: "after".into(),
            key: false,
            line: None,
        });
        doc.captions.as_mut().expect("captions").words.push(Word {
            at: 7000,
            end: 7400,
            text: "tail".into(),
            key: false,
            line: None,
        });
        let (cut_doc2, _) = cut_silence_from_doc(&doc, &silences);
        cut_doc2.validate().expect("cut doc2 must validate");
        let words = &cut_doc2.captions.as_ref().expect("captions").words;
        let after_word = words.iter().find(|w| w.text == "after").expect("shifted word present");
        assert_eq!((after_word.at, after_word.end), (1500, 1900));
        let tail_word = words.iter().find(|w| w.text == "tail").expect("tail word present");
        assert_eq!((tail_word.at, tail_word.end), (5500, 5900));

        // Cutting right after a transition ([6000..6500]) clamps the transition safely AND keeps
        // downstream words aligned with the clamped transition.
        let (clamped_doc, clamped_sum) = cut_silence_from_doc(
            &doc,
            &[SilenceSpan { start_ms: 1000, end_ms: 2000 }, SilenceSpan { start_ms: 6000, end_ms: 6500 }],
        );
        clamped_doc.validate().expect("transition-clamped doc validates");
        assert_eq!(clamped_sum.cut_ms, 1300);
        assert_eq!(clamped_sum.remaining_ms, 6300);
        let clamped_tail = clamped_doc
            .captions
            .as_ref()
            .expect("captions")
            .words
            .iter()
            .find(|w| w.text == "tail")
            .expect("clamped tail word");
        assert_eq!((clamped_tail.at, clamped_tail.end), (5700, 6100));
    }

    #[test]
    fn cut_silence_respects_min_segment_and_full_silence_safety() {
        let doc = full_doc();
        // Cutting everything leaves doc safely intact rather than failing validation with 0 segments.
        let (same, summary) = cut_silence_from_doc(&doc, &[SilenceSpan { start_ms: 0, end_ms: 10_000 }]);
        same.validate().expect("fallback doc validates");
        assert_eq!(summary.cut_ms, 0);
        assert_eq!(same, doc);

        // Two cuts leaving a 40 ms sliver (< MIN_SEGMENT = 100 ms) absorb the sliver cleanly.
        let (merged, sum2) = cut_silence_from_doc(
            &doc,
            &[SilenceSpan { start_ms: 1000, end_ms: 2000 }, SilenceSpan { start_ms: 2040, end_ms: 3000 }],
        );
        merged.validate().expect("sliver-absorbed doc validates");
        assert_eq!(sum2.cut_ms, 2000);
    }

    #[test]
    fn linked_audio_stays_aligned_when_transition_clamps_and_overflow_returns_unchanged() {
        let mut doc = full_doc();
        let (orig_starts, _) = doc.layout_main();
        let seg2_id = doc.main[1].id.clone();
        let seg2_media = doc.main[1].media.clone();
        // Linked audio starting at seg2's original start (5600 ms in full_doc).
        doc.audio.push(AudioItem {
            id: "link_seg2".into(),
            media: seg2_media,
            lane: 0,
            at: orig_starts[1],
            start: doc.main[1].start,
            dur: doc.main[1].len_ms(),
            volume: 1.0,
            fade_in: 0,
            fade_out: 0,
            repeat: false,
            loop_offset: 0,
            duck: false,
            speed: 1.0,
            voice: true,
            link: Some(seg2_id.clone()),
        });
        doc.validate().expect("fixture valid");

        let (clamped, _) = cut_silence_from_doc(
            &doc,
            &[SilenceSpan { start_ms: 1000, end_ms: 2000 }, SilenceSpan { start_ms: 6000, end_ms: 6500 }],
        );
        clamped.validate().expect("clamped valid");
        let (starts, _) = clamped.layout_main();
        let seg2_idx = clamped.main.iter().position(|s| s.id == seg2_id).expect("seg2 survives");
        let linked = clamped.audio.iter().find(|a| a.id == "link_seg2").expect("linked audio survives");
        assert_eq!(linked.at, starts[seg2_idx], "linked audio must align with its own clamped video segment");

        // Overflowing MAX_SEGMENTS must return the unchanged document instead of dropping trailing clips.
        let mut long_doc = full_doc();
        long_doc.main.truncate(1);
        long_doc.main[0].start = 0;
        long_doc.main[0].end = 120_000;
        long_doc.captions = None;
        long_doc.overlays.clear();
        long_doc.texts.clear();
        long_doc.audio.clear();
        long_doc.markers.clear();
        long_doc.validate().expect("long_doc valid");
        let many_cuts: Vec<SilenceSpan> = (0..=MAX_SEGMENTS)
            .map(|i| SilenceSpan { start_ms: (i as Ms) * 400 + 200, end_ms: (i as Ms) * 400 + 300 })
            .collect();
        let (unchanged, sum) = cut_silence_from_doc(&long_doc, &many_cuts);
        assert_eq!(sum.cut_ms, 0);
        assert!(sum.hit_segment_cap, "overflow must report hit_segment_cap=true");
        assert_eq!(unchanged, long_doc);
    }
}
