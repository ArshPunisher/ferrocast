//! Smart vertical (plan item 8, 29 Oct): an item in a vertical scene (a camera, or the whole
//! wide picture as a nested scene) slides sideways so the face in it stays in the middle. The
//! item is made to fill the picture's height, and is never moved so far that an edge shows.
//! Finding the face uses Apple's Vision on a Mac (`ffi::vision`) and embedded YuNet elsewhere
//! (`face_track::FaceDetector`); the rest works anywhere.
//! The stage moves the item (`stage::Stage::start_follow`).

use serde::Serialize;

use super::Transform;
#[cfg(target_os = "macos")]
use crate::ffi;

/// How wide the snapshot faces are looked for in is (small: a face fills plenty of it).
pub(crate) const LOOK_WIDTH: u32 = 320;

/// A move smaller than this share of the picture's width isn't made (no jitter).
const DEAD_ZONE: f32 = 0.03;

/// How much of the way to the face each step goes (eased, not a jump).
const EASE: f32 = 0.25;

/// A face's box, 0 to 1 of the picture it was found in, from its top left.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Face {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[cfg(not(target_os = "macos"))]
fn detector() -> &'static std::sync::Mutex<crate::face_track::FaceDetector> {
    static DETECTOR: std::sync::OnceLock<std::sync::Mutex<crate::face_track::FaceDetector>> =
        std::sync::OnceLock::new();
    DETECTOR.get_or_init(|| std::sync::Mutex::new(crate::face_track::FaceDetector::new()))
}

/// Faces in an RGBA picture (rows top first), biggest first.
pub fn find_faces(rgba: &[u8], w: u32, h: u32) -> Vec<Face> {
    #[cfg(target_os = "macos")]
    {
        ffi::vision::faces(rgba, w, h).into_iter().map(|f| Face { x: f.x, y: f.y, w: f.w, h: f.h }).collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        if w == 0 || h == 0 || rgba.len() != (w as usize).saturating_mul(h as usize).saturating_mul(4) {
            return Vec::new();
        }
        let model = {
            let mut guard = detector().lock().unwrap_or_else(|e| e.into_inner());
            guard.prepare()
        };
        let Some(model) = model else {
            return Vec::new();
        };
        let mut out: Vec<Face> = model
            .detect(rgba, w, h)
            .into_iter()
            .map(|f| Face { x: f64::from(f.x), y: f64::from(f.y), w: f64::from(f.w), h: f64::from(f.h) })
            .collect();
        out.sort_by(|a, b| (b.w * b.h).total_cmp(&(a.w * a.h)));
        out
    }
}

/// Where the eye goes in an RGBA picture (what stands out: the action in a game), biggest
/// first; none where Vision isn't.
pub fn find_busy(rgba: &[u8], w: u32, h: u32) -> Vec<Face> {
    #[cfg(target_os = "macos")]
    {
        ffi::vision::busy(rgba, w, h).into_iter().map(|f| Face { x: f.x, y: f.y, w: f.w, h: f.h }).collect()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (rgba, w, h);
        Vec::new()
    }
}

/// A face at least this share of the picture's width is the subject (a camera filling it);
/// a smaller one is a facecam in a corner, and the action is followed instead.
const BIG_FACE: f64 = 0.12;

/// Minimum secondary-to-primary face area ratio for 2-person framing in a 9:16 vertical crop.
const TWO_PERSON_MIN_RATIO: f64 = 0.35;

/// Maximum combined horizontal span (`max_right - min_left`) that fits comfortably in 9:16 (~0.3164 of 16:9).
const TWO_PERSON_MAX_SPAN: f64 = 0.34;

fn clip_prominent_face(f: &Face) -> Option<Face> {
    if !f.x.is_finite() || !f.y.is_finite() || !f.w.is_finite() || !f.h.is_finite() {
        return None;
    }
    if f.x >= 0.0 && f.y >= 0.0 && f.w >= BIG_FACE && f.h > 0.0 && f.x + f.w <= 1.0 && f.y + f.h <= 1.0 {
        return Some(*f);
    }
    let x0 = f.x.clamp(0.0, 1.0);
    let y0 = f.y.clamp(0.0, 1.0);
    let x1 = (f.x + f.w).clamp(0.0, 1.0);
    let y1 = (f.y + f.h).clamp(0.0, 1.0);
    let w = x1 - x0;
    let h = y1 - y0;
    (w >= BIG_FACE && h > 0.0).then_some(Face { x: x0, y: y0, w, h })
}

/// Picks the target [`Face`] for 9:16 Smart Vertical tracking from detected faces:
/// - Filters out tiny/non-prominent faces (`w < BIG_FACE`).
/// - When two prominent faces (`second.area >= first.area * 0.35`) fit inside the 9:16 crop window
///   (`max_right - min_left <= 0.34`), returns their combined bounding box so both stay in frame.
/// - Otherwise returns the largest prominent face so 9:16 never frames empty wall between two wide speakers.
pub fn pick_follow_face(faces: &[Face]) -> Option<Face> {
    let mut prominent: Vec<Face> = faces.iter().filter_map(clip_prominent_face).collect();
    if prominent.is_empty() {
        return None;
    }
    prominent.sort_by(|a, b| (b.w * b.h).total_cmp(&(a.w * a.h)));
    match prominent.as_slice() {
        [first, second, ..] => {
            let area1 = first.w * first.h;
            let area2 = second.w * second.h;
            let min_left = first.x.min(second.x);
            let max_right = (first.x + first.w).max(second.x + second.w);
            let fits_vertical = (max_right - min_left) <= TWO_PERSON_MAX_SPAN;
            if area2 >= area1 * TWO_PERSON_MIN_RATIO && fits_vertical {
                let min_top = first.y.min(second.y);
                let max_bottom = (first.y + first.h).max(second.y + second.h);
                Some(Face { x: min_left, y: min_top, w: max_right - min_left, h: max_bottom - min_top })
            } else {
                Some(*first)
            }
        }
        [first] => Some(*first),
        [] => None,
    }
}

/// Picks the horizontal focus (`0.0..=1.0`) from detected faces for 9:16 framing.
pub(crate) fn focus_x_from_faces(faces: &[Face]) -> Option<f32> {
    pick_follow_face(faces).map(|f| (f.x + f.w * 0.5).clamp(0.0, 1.0) as f32)
}

/// Where to keep the eye in an RGBA picture, across (0 to 1): a face big enough to be the
/// subject (or midpoint of 2 close prominent faces), else what stands out; None when nothing does.
pub fn focus_x(rgba: &[u8], w: u32, h: u32) -> Option<f32> {
    let faces = find_faces(rgba, w, h);
    focus_x_from_faces(&faces).or_else(|| {
        find_busy(rgba, w, h)
            .first()
            .filter(|f| f.x.is_finite() && f.w.is_finite())
            .map(|f| (f.x + f.w * 0.5).clamp(0.0, 1.0) as f32)
    })
}

/// A small picture of what an item shows, to look for faces in.
#[derive(Debug, Clone)]
pub struct FollowLook {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// One item following a face: how it was before (put back when following stops).
#[derive(Debug, Clone)]
pub struct FaceFollow {
    pub scene: String,
    pub id: i64,
    /// Follows what stands out (the action) instead of a face.
    pub action: bool,
    pub(crate) before: Transform,
    /// Looks in a row without a face.
    pub misses: u32,
}

/// Where the item's left edge goes so the face's middle (`face_mid`, 0 to 1 of the item as
/// shown) sits in the middle of a `canvas_w` picture, when the item shows `shown_w` wide.
/// Never past an edge; an item narrower than the picture stays centred.
pub(crate) fn aim(face_mid: f32, shown_w: f32, canvas_w: f32) -> f32 {
    if shown_w <= canvas_w {
        return (canvas_w - shown_w) / 2.0;
    }
    (canvas_w / 2.0 - face_mid.clamp(0.0, 1.0) * shown_w).clamp(canvas_w - shown_w, 0.0)
}

/// One eased step from `now` toward `to`; none inside the dead zone.
pub(crate) fn ease(now: f32, to: f32, canvas_w: f32) -> f32 {
    if (to - now).abs() < canvas_w * DEAD_ZONE { now } else { now + (to - now) * EASE }
}

/// The face's middle as a share of the item as shown (after its crop), from where it was found
/// in the whole source `src_w` wide.
pub(crate) fn shown_mid(face: &Face, src_w: f32, crop_left: f32, crop_right: f32) -> f32 {
    let shown = (src_w - crop_left - crop_right).max(1.0);
    let px = (face.x + face.w / 2.0) as f32 * src_w;
    ((px - crop_left) / shown).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vision finds what stands out: a bright square on the right of a dark picture.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_eye_goes_to_what_stands_out() {
        let (w, h) = (320u32, 180u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 60..120 {
            for x in 230..290 {
                let i = ((y * w + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[255, 220, 40, 255]);
            }
        }
        let x = focus_x(&rgba, w, h).expect("something stands out");
        // Vision boxes attention loosely: right of the middle is enough.
        assert!(x > 0.55, "{x}");
    }

    #[test]
    fn the_face_goes_to_the_middle_without_showing_an_edge() {
        // A 16:9 picture 3413 wide in a 1080 wide vertical one.
        let w = 3413.0;
        assert_eq!(aim(0.5, w, 1080.0), 540.0 - w / 2.0);
        // A face at the far left or right stops at the edge.
        assert_eq!(aim(0.0, w, 1080.0), 0.0);
        assert_eq!(aim(1.0, w, 1080.0), 1080.0 - w);
        assert_eq!(aim(-3.0, w, 1080.0), 0.0);
        // An item narrower than the picture stays centred.
        assert_eq!(aim(0.9, 800.0, 1080.0), 140.0);
    }

    #[test]
    fn steps_are_eased_and_small_moves_are_skipped() {
        assert_eq!(ease(0.0, -100.0, 1080.0), -25.0);
        assert_eq!(ease(-500.0, -510.0, 1080.0), -500.0);
        // Many steps get there (within the dead zone).
        let mut x = 0.0;
        for _ in 0..40 {
            x = ease(x, -1200.0, 1080.0);
        }
        assert!((x + 1200.0).abs() < 1080.0 * DEAD_ZONE, "{x}");
    }

    #[test]
    fn a_crop_moves_where_the_face_is_on_the_item() {
        let face = Face { x: 0.45, y: 0.2, w: 0.1, h: 0.2 };
        assert!((shown_mid(&face, 1920.0, 0.0, 0.0) - 0.5).abs() < 1e-6);
        // 480 cropped off the left: the face is further right of what shows.
        let m = shown_mid(&face, 1920.0, 480.0, 0.0);
        assert!((m - (960.0 - 480.0) / 1440.0).abs() < 1e-6, "{m}");
        // A face in the cropped-off part pins to the edge, and nothing divides by zero.
        assert_eq!(shown_mid(&Face { x: 0.0, y: 0.0, w: 0.01, h: 0.01 }, 1920.0, 960.0, 0.0), 0.0);
        assert!(shown_mid(&face, 100.0, 60.0, 60.0).is_finite());
    }

    #[test]
    fn focus_x_centers_on_close_two_person_pair_and_falls_back_to_primary_when_wide_or_small() {
        // Two close prominent faces fitting inside the 9:16 window -> midpoint of combined span.
        let close_left = Face { x: 0.30, y: 0.30, w: 0.14, h: 0.22 }; // center 0.37
        let close_right = Face { x: 0.48, y: 0.30, w: 0.14, h: 0.22 }; // center 0.55, span 0.32 <= 0.34
        let mid = focus_x_from_faces(&[close_left, close_right]).expect("midpoint for close two faces");
        assert!((mid - 0.46).abs() < 1e-5, "expected midpoint 0.46, got {mid}");
        let picked = pick_follow_face(&[close_left, close_right]).expect("combined face box");
        assert!((picked.x - 0.30).abs() < 1e-6 && (picked.w - 0.32).abs() < 1e-6, "{picked:?}");

        // Wide apart speakers (> 0.34 span and > 0.22 center distance): MUST pick primary, NOT empty wall!
        let wide_left = Face { x: 0.15, y: 0.30, w: 0.15, h: 0.24 }; // primary (larger), center 0.225
        let wide_right = Face { x: 0.65, y: 0.30, w: 0.14, h: 0.22 }; // center 0.72, dist 0.495
        let primary_only = focus_x_from_faces(&[wide_right, wide_left]).expect("primary face only");
        assert!((primary_only - 0.225).abs() < 1e-5, "expected primary center 0.225, got {primary_only}");
        assert_eq!(pick_follow_face(&[wide_right, wide_left]), Some(wide_left));

        // Close second face with area < 35% of primary (e.g. wide/short background face): picks primary only.
        let big = Face { x: 0.30, y: 0.20, w: 0.18, h: 0.40 }; // area = 0.072, center 0.39
        let small_close = Face { x: 0.50, y: 0.35, w: 0.12, h: 0.15 }; // area = 0.018 (< 0.0252)
        let big_only = focus_x_from_faces(&[big, small_close]).expect("primary when 2nd < 35% area");
        assert!((big_only - 0.39).abs() < 1e-5, "expected 0.39, got {big_only}");

        // Overlapping wide faces with small center distance (0.20) but span 0.50 > 0.34 MUST pick primary only.
        let wide_overlap_a = Face { x: 0.20, y: 0.30, w: 0.30, h: 0.30 }; // center 0.35
        let wide_overlap_b = Face { x: 0.40, y: 0.30, w: 0.30, h: 0.30 }; // center 0.55, span 0.50
        let overlap_pick = pick_follow_face(&[wide_overlap_a, wide_overlap_b]).expect("primary only on wide span");
        assert_eq!(overlap_pick, wide_overlap_a);

        // Tiny background/facecam face (< BIG_FACE = 0.12) does not pull focus away.
        let tiny = Face { x: 0.35, y: 0.10, w: 0.05, h: 0.08 };
        let single = focus_x_from_faces(&[wide_left, tiny]).expect("single prominent face");
        assert!((single - 0.225).abs() < 1e-5, "expected 0.225, got {single}");

        // Only tiny or NaN faces -> None so caller can fall back to saliency.
        assert_eq!(focus_x_from_faces(&[tiny]), None);
        assert_eq!(pick_follow_face(&[Face { x: f64::NAN, y: 0.1, w: 0.2, h: 0.2 }]), None);
    }
}
