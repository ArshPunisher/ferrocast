//! Hook-frame selection and full-resolution PNG cover export for Reels.
//!
//! Scores rendered candidate frames locally with zero cloud calls: Laplacian variance for
//! sharpness, a mid-luma bell curve to reject dark/blown-out frames, and luma standard deviation
//! for contrast.

use serde::{Deserialize, Serialize};

use super::doc::{Ms, ReelDoc};
use crate::EngineError;

/// Maximum PNG buffer accepted when decoding a rendered candidate frame (16 MiB).
const MAX_CANDIDATE_PNG_BYTES: usize = 16 * 1024 * 1024;
/// Minimum spacing between keyword-prioritized candidate timestamps (ms).
const MIN_KEYWORD_GAP_MS: Ms = 600;
/// Maximum edge length used while scoring frames for fast deterministic evaluation.
const SCORE_GRID_MAX: u32 = 160;

/// Quality breakdown for one candidate reel frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameScore {
    pub total: f64,
    pub sharpness: f64,
    pub exposure: f64,
    pub contrast: f64,
}

/// One ranked hook-frame candidate returned to the export dialog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookFrame {
    pub at_ms: Ms,
    pub score: f64,
    pub label: String,
    pub image: String,
}

/// Metadata returned after saving a full-resolution cover PNG into the clips folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedThumbnail {
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

/// Computes sharpness, exposure, and contrast scores from an RGBA buffer.
/// Returns all zeros for empty, degenerate, or mismatched buffers.
pub fn score_frame_rgba(rgba: &[u8], w: u32, h: u32) -> FrameScore {
    let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    if w < 3 || h < 3 || expected == 0 || rgba.len() != expected {
        return FrameScore::default();
    }

    let step = w.max(h).div_ceil(SCORE_GRID_MAX).max(1) as usize;
    let gw = (w as usize) / step;
    let gh = (h as usize) / step;
    if gw < 3 || gh < 3 {
        return FrameScore::default();
    }

    let mut luma = Vec::with_capacity(gw * gh);
    let mut sum = 0.0_f64;
    let stride = w as usize * 4;
    for gy in 0..gh {
        let row = gy * step * stride;
        for gx in 0..gw {
            let idx = row + gx * step * 4;
            let r = rgba[idx] as f64 / 255.0;
            let g = rgba[idx + 1] as f64 / 255.0;
            let b = rgba[idx + 2] as f64 / 255.0;
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            luma.push(y);
            sum += y;
        }
    }

    let n = luma.len() as f64;
    let mean = sum / n;
    let var = luma.iter().map(|y| (y - mean) * (y - mean)).sum::<f64>() / n;
    let std_dev = var.sqrt();

    let mut lap_sum = 0.0_f64;
    let mut lap_sq = 0.0_f64;
    let mut lap_n = 0.0_f64;
    for gy in 1..(gh - 1) {
        let row = gy * gw;
        for gx in 1..(gw - 1) {
            let c = luma[row + gx];
            let lap = luma[row - gw + gx] + luma[row + gw + gx] + luma[row + gx - 1] + luma[row + gx + 1] - 4.0 * c;
            lap_sum += lap;
            lap_sq += lap * lap;
            lap_n += 1.0;
        }
    }
    let lap_mean = lap_sum / lap_n.max(1.0);
    let lap_var = (lap_sq / lap_n.max(1.0) - lap_mean * lap_mean).max(0.0);
    // Normalize Laplacian variance gently onto 0..=1 so sharp images stand out without saturating early.
    let sharpness = (lap_var / (lap_var + 0.015)).clamp(0.0, 1.0);

    // Favor mid-luma frames (0.20..=0.80) and penalize near-black (< 0.08) or blown-out (> 0.94) frames.
    let exposure = if mean < 0.08 {
        (mean / 0.08) * 0.15
    } else if mean > 0.94 {
        ((1.0 - mean) / 0.06).clamp(0.0, 1.0) * 0.15
    } else {
        let dist = (mean - 0.5).abs() / 0.44;
        (1.0 - dist * dist * 0.55).clamp(0.25, 1.0)
    };

    let contrast = (std_dev / 0.28).clamp(0.0, 1.0);
    let total = (sharpness * 0.50 + exposure * 0.30 + contrast * 0.20) * 100.0;
    FrameScore { total: (total * 10.0).round() / 10.0, sharpness, exposure, contrast }
}

/// Decodes a rendered PNG buffer and returns `(score, width, height)`.
pub fn score_png_bytes(png: &[u8]) -> Result<(FrameScore, u32, u32), EngineError> {
    if png.is_empty() || png.len() > MAX_CANDIDATE_PNG_BYTES {
        return Err(EngineError::Invalid("Candidate frame image is empty or too large.".into()));
    }
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| EngineError::Internal(format!("Couldn't decode rendered frame PNG: {e}")))?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((score_frame_rgba(rgba.as_raw(), w, h), w, h))
}

/// Reads `(width, height)` from a PNG header without enforcing the smaller candidate-scoring cap.
pub fn png_dimensions(png: &[u8]) -> Result<(u32, u32), EngineError> {
    if png.is_empty() {
        return Err(EngineError::Invalid("Rendered cover PNG is empty.".into()));
    }
    let reader = image::ImageReader::with_format(std::io::Cursor::new(png), image::ImageFormat::Png);
    reader.into_dimensions().map_err(|e| EngineError::Internal(format!("Couldn't read cover PNG dimensions: {e}")))
}

/// Picks up to `count` (clamped to `1..=8`) well-spaced candidate timestamps in `doc`.
/// Prioritizes up to half the slots on highlighted caption keywords (`w.key == true`),
/// then fills the remaining slots evenly across the usable timeline window.
pub fn pick_candidate_timestamps(doc: &ReelDoc, count: usize) -> Vec<Ms> {
    let want = count.clamp(1, 8);
    let (_, dur) = doc.layout_main();
    if dur == 0 {
        return Vec::new();
    }
    let start = 250.min(dur / 4);
    let end = dur.saturating_sub(250).max(start);
    let span = end.saturating_sub(start);

    let mut picked: Vec<(Ms, bool)> = Vec::with_capacity(want);
    let max_keywords = (want / 2).max(usize::from(want >= 2));
    if let Some(caps) = &doc.captions {
        for w in &caps.words {
            if !w.key {
                continue;
            }
            let mid = w.at.saturating_add(w.end.saturating_sub(w.at) / 2).clamp(start, end);
            if picked.iter().any(|(t, _)| t.abs_diff(mid) < MIN_KEYWORD_GAP_MS) {
                continue;
            }
            picked.push((mid, true));
            if picked.len() >= max_keywords {
                break;
            }
        }
    }

    if span == 0 {
        if picked.is_empty() {
            return vec![start];
        }
        return picked.into_iter().map(|(t, _)| t).collect();
    }

    let step = span / (want as u64 + 1).max(1);
    for idx in 1..=want {
        if picked.len() >= want {
            break;
        }
        let ts = start + step * idx as u64;
        if picked.iter().any(|(t, _)| t.abs_diff(ts) < (step / 2).max(1)) {
            continue;
        }
        picked.push((ts, false));
    }

    picked.sort_by_key(|(t, _)| *t);
    picked.truncate(want);
    picked.into_iter().map(|(t, _)| t).collect()
}

/// Returns candidate timestamp pairs `(at_ms, is_keyword)` for ranking/labeling.
pub fn pick_candidate_slots(doc: &ReelDoc, count: usize) -> Vec<(Ms, bool)> {
    let keyword_mids: Vec<Ms> = doc
        .captions
        .as_ref()
        .map(|c| {
            c.words.iter().filter(|w| w.key).map(|w| w.at.saturating_add(w.end.saturating_sub(w.at) / 2)).collect()
        })
        .unwrap_or_default();
    pick_candidate_timestamps(doc, count)
        .into_iter()
        .map(|t| {
            let is_kw = keyword_mids.iter().any(|k| k.abs_diff(t) <= 250);
            (t, is_kw)
        })
        .collect()
}

/// Ranks scored candidate frames and picks the top 3 with calm descriptive labels.
pub fn select_top_frames(mut scored: Vec<(Ms, bool, FrameScore, String)>) -> Vec<HookFrame> {
    scored.sort_by(|a, b| b.2.total.total_cmp(&a.2.total).then_with(|| b.1.cmp(&a.1)).then_with(|| a.0.cmp(&b.0)));
    let mut chosen: Vec<(Ms, bool, FrameScore, String)> = Vec::with_capacity(3);
    for cand in &scored {
        if chosen.len() >= 3 {
            break;
        }
        if chosen.iter().any(|c| c.0.abs_diff(cand.0) < 400) {
            continue;
        }
        chosen.push(cand.clone());
    }
    if chosen.len() < 3 {
        for cand in scored {
            if chosen.len() >= 3 {
                break;
            }
            if chosen.iter().any(|c| c.0 == cand.0) {
                continue;
            }
            chosen.push(cand);
        }
    }
    chosen
        .into_iter()
        .enumerate()
        .map(|(i, (at_ms, is_kw, sc, image))| {
            let label = if i == 0 {
                "Sharpest"
            } else if is_kw {
                "Key moment"
            } else {
                "Balanced"
            };
            HookFrame { at_ms, score: sc.total, label: label.to_string(), image }
        })
        .collect()
}

/// Builds a safe cover stem (`<stem>-thumb.png`), rejecting path traversal characters.
pub fn sanitize_thumb_stem(raw: Option<&str>, fallback_title: &str) -> String {
    let pick = |s: &str| -> String {
        let trimmed = s.trim();
        let cleaned: String = trimmed.chars().filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_')).collect();
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join("-");
        let limited: String = collapsed.chars().take(60).collect();
        limited.trim_matches(['-', '_', '.']).to_string()
    };
    let base = raw.and_then(|r| {
        let trimmed = r.trim();
        if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
            return None;
        }
        let s = pick(trimmed);
        (!s.is_empty()).then_some(s)
    });
    let stem = base.or_else(|| {
        let s = pick(fallback_title);
        (!s.is_empty()).then_some(s)
    });
    format!("{}-thumb", stem.unwrap_or_else(|| "reel-cover".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reels::doc::{Back, Captions, Layout, LayoutKind, Segment, TextStyle, Word};

    fn test_doc(dur_ms: Ms, words: Vec<Word>) -> ReelDoc {
        let style = TextStyle {
            font: crate::reels::doc::FontRef { kind: crate::reels::doc::FontKind::Builtin, name: "Anton".into() },
            size: 120.0,
            colour: "#ffffff".into(),
            outline: 6.0,
            outline_colour: "#000000".into(),
            shadow: 0.0,
            shadow_colour: "#000000".into(),
            plate: None,
            spacing: 0.0,
            upper: false,
        };
        let mut doc = ReelDoc {
            v: 1,
            title: "Clutch".into(),
            hashtags: Vec::new(),
            canvas: crate::reels::doc::Canvas { w: 1080, h: 1920, fps: 60 },
            style: None,
            media: Default::default(),
            main: vec![Segment {
                id: "s1".into(),
                media: "rec".into(),
                cam: None,
                cam_area: None,
                start: 0,
                end: dur_ms,
                speed: 1.0,
                volume: 100.0,
                detached: false,
                layout: Layout { kind: LayoutKind::Full, back: Back::Blur, panes: Vec::new() },
                zooms: Vec::new(),
                colour: None,
                transition: None,
            }],
            overlays: Vec::new(),
            texts: Vec::new(),
            captions: Some(Captions {
                on: true,
                style,
                mode: crate::reels::doc::CaptionMode::Colour,
                active: "#ffa424".into(),
                key: "#33d4ff".into(),
                x: 540.0,
                y: 1300.0,
                max_words: 3,
                words,
            }),
            audio: Vec::new(),
            loudness: true,
            markers: Vec::new(),
            tracks: Default::default(),
        };
        if dur_ms == 0 {
            doc.main.clear();
        }
        doc
    }

    #[test]
    fn score_frame_prefers_sharp_mid_exposure_over_flat_black_and_white() {
        let (w, h) = (64_u32, 64_u32);
        let solid = |v: u8| -> Vec<u8> { [v, v, v, 255].repeat((w * h) as usize) };
        let black = score_frame_rgba(&solid(5), w, h);
        let white = score_frame_rgba(&solid(252), w, h);
        let mid_flat = score_frame_rgba(&solid(128), w, h);

        let mut checker = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let v = if ((x / 4) + (y / 4)) % 2 == 0 { 200 } else { 60 };
                checker.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let sharp = score_frame_rgba(&checker, w, h);

        assert!(sharp.total > mid_flat.total, "{sharp:?} vs {mid_flat:?}");
        assert!(mid_flat.total > black.total, "{mid_flat:?} vs {black:?}");
        assert!(mid_flat.total > white.total, "{mid_flat:?} vs {white:?}");
        assert_eq!(score_frame_rgba(&[], 10, 10).total, 0.0);
        assert_eq!(score_frame_rgba(&[0; 16], 2, 2).total, 0.0);
    }

    #[test]
    fn pick_candidate_timestamps_prioritizes_keywords_and_handles_empty_doc() {
        assert!(pick_candidate_timestamps(&test_doc(0, Vec::new()), 6).is_empty());

        let words = vec![
            Word { at: 1000, end: 1400, text: "CLUTCH".into(), key: true, line: None },
            Word { at: 1200, end: 1500, text: "NOW".into(), key: true, line: None }, // too close (<600 ms)
            Word { at: 5000, end: 5400, text: "WIN".into(), key: true, line: None },
        ];
        let ts = pick_candidate_timestamps(&test_doc(10_000, words), 6);
        assert_eq!(ts.len(), 6);
        assert!(ts.contains(&1200), "missing first keyword midpoint: {ts:?}");
        assert!(ts.contains(&5200), "missing second keyword midpoint: {ts:?}");
    }

    #[test]
    fn sanitize_thumb_stem_blocks_traversal_and_falls_back_cleanly() {
        assert_eq!(sanitize_thumb_stem(Some("../../etc/passwd"), "Clutch"), "Clutch-thumb");
        assert_eq!(sanitize_thumb_stem(Some("My Best Win!"), "Clutch"), "My-Best-Win-thumb");
        assert_eq!(sanitize_thumb_stem(Some("   "), "///"), "reel-cover-thumb");
    }

    #[test]
    fn score_png_bytes_round_trips_real_png() {
        let mut buf = std::io::Cursor::new(Vec::new());
        let img = image::RgbaImage::from_fn(24, 24, |x, y| {
            let v = if (x + y) % 2 == 0 { 210 } else { 45 };
            image::Rgba([v, v, v, 255])
        });
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        let (sc, w, h) = score_png_bytes(&buf.into_inner()).unwrap();
        assert_eq!((w, h), (24, 24));
        assert!(sc.total > 50.0, "{sc:?}");
        assert!(score_png_bytes(&[]).is_err());
    }
}
