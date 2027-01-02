//! Auto-frame face detection and Center-Stage tracking:
//! - On macOS: Apple Vision `VNDetectFaceRectanglesRequest` inside `autoreleasepool` (Neural Engine).
//! - Cross-platform fallback: optional `tract-onnx` YuNet loader (`FERROCAST_FACE_MODEL` or
//!   `<data_dir>/models/face_yunet.onnx`), gracefully returning `None` when absent.
//! - Pure-Rust `AutoFrameTracker` with hysteresis, deadzone, `dt_s`-scaled EMA smoothing,
//!   missing-face recentering (>3.0 s), and strict `[0.0, 1.0]` aspect-preserving clamping.

use std::path::{Path, PathBuf};

/// A detected face bounding box in normalized `[0.0, 1.0]` coordinates (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub score: f32,
}

impl FaceBox {
    /// Returns the clamped center `(cx, cy)` in `[0.0, 1.0]`.
    #[must_use]
    pub fn center(self) -> [f32; 2] {
        [(self.x + self.w * 0.5).clamp(0.0, 1.0), (self.y + self.h * 0.5).clamp(0.0, 1.0)]
    }

    /// Returns normalized box area (`w * h`), or `0.0` if invalid.
    #[must_use]
    pub fn area(self) -> f32 {
        if self.is_valid() { self.w * self.h } else { 0.0 }
    }

    fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.score.is_finite()
            && self.w > 0.005
            && self.h > 0.005
            && self.score >= 0.0
            && self.x + self.w > 0.0
            && self.y + self.h > 0.0
            && self.x < 1.0
            && self.y < 1.0
    }
}

/// Configuration for [`AutoFrameTracker`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoFrameConfig {
    /// Crop zoom factor (`1.0..=2.0`, default `1.35`).
    pub zoom: f32,
    /// Tracking responsiveness (`0.05..=1.0`, default `0.25`).
    pub speed: f32,
    /// Vertical headroom offset (`-0.2..=0.2`, default `0.08`). Positive shifts crop up so more
    /// space stays above the head.
    pub headroom: f32,
    /// Minimum normalized target movement before easing starts (`0.0..=0.25`, default `0.04`).
    pub deadzone: f32,
}

impl Default for AutoFrameConfig {
    fn default() -> Self {
        Self { zoom: 1.35, speed: 0.25, headroom: 0.08, deadzone: 0.04 }
    }
}

impl AutoFrameConfig {
    /// Clamps every field into its valid range, replacing non-finite values with defaults.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let clean = |v: f32, lo: f32, hi: f32, fallback: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { fallback }
        };
        Self {
            zoom: clean(self.zoom, 1.0, 2.0, d.zoom),
            speed: clean(self.speed, 0.05, 1.0, d.speed),
            headroom: clean(self.headroom, -0.2, 0.2, d.headroom),
            deadzone: clean(self.deadzone, 0.0, 0.25, d.deadzone),
        }
    }
}

/// Seconds without a detected face before smoothly recentering to the default centered crop.
const RECENTER_TIMEOUT_S: f32 = 3.0;

/// Area hysteresis multiplier favoring the previously tracked primary face so two similar faces
/// do not cause camera ping-ponging.
const HYSTERESIS_BOOST: f32 = 1.35;

/// Max normalized center distance to count as the same tracked face for hysteresis.
const HYSTERESIS_RADIUS: f32 = 0.18;

/// Reference tick rate (8 Hz) used to scale `speed` across variable `dt_s` intervals.
const REF_HZ: f32 = 8.0;

/// Stateful "Center Stage" tracker that converts raw [`FaceBox`] detections into a smooth,
/// aspect-ratio-preserving normalized crop rectangle `[x, y, w, h]` inside `[0.0, 1.0]`.
#[derive(Debug, Clone)]
pub struct AutoFrameTracker {
    config: AutoFrameConfig,
    /// Current smoothed crop center `[cx, cy]` in normalized `[0.0, 1.0]`.
    center: [f32; 2],
    /// Deadzone-filtered goal crop center `[cx, cy]`.
    goal: [f32; 2],
    /// Center of the primary face locked on by hysteresis, if any.
    primary_face: Option<[f32; 2]>,
    /// Elapsed time without a valid face detection.
    missing_s: f32,
    /// Whether a face has ever been locked in this session.
    has_locked: bool,
}

impl AutoFrameTracker {
    #[must_use]
    pub fn new(config: AutoFrameConfig) -> Self {
        let config = config.sanitized();
        Self { config, center: [0.5, 0.5], goal: [0.5, 0.5], primary_face: None, missing_s: 0.0, has_locked: false }
    }

    pub fn set_config(&mut self, config: AutoFrameConfig) {
        self.config = config.sanitized();
    }

    #[must_use]
    pub fn config(&self) -> AutoFrameConfig {
        self.config
    }

    /// Returns the current clamped crop rectangle `[x, y, w, h]` without advancing time.
    #[must_use]
    pub fn current_rect(&self) -> [f32; 4] {
        clamp_rect_around(self.center, self.config.sanitized().zoom)
    }

    /// Advances the tracker by `dt_s` seconds given the latest `faces` and returns the clamped
    /// normalized crop rect `[x, y, w, h]` strictly inside `[0.0, 1.0]`.
    pub fn update(&mut self, faces: &[FaceBox], dt_s: f32) -> [f32; 4] {
        let cfg = self.config.sanitized();
        let dt = if dt_s.is_finite() && dt_s > 0.0 { dt_s } else { 0.0 };
        let span = 1.0 / cfg.zoom;
        let max_off = (1.0 - span).max(0.0);

        if let Some(face) = self.pick_primary(faces) {
            self.missing_s = 0.0;
            let fc = face.center();
            self.primary_face = Some(fc);

            let desired_x = (fc[0] - span * 0.5).clamp(0.0, max_off) + span * 0.5;
            let desired_y = ((fc[1] - cfg.headroom) - span * 0.5).clamp(0.0, max_off) + span * 0.5;
            let desired = [desired_x, desired_y];

            if !self.has_locked {
                self.goal = desired;
                self.has_locked = true;
            } else {
                let dist = (desired[0] - self.goal[0]).hypot(desired[1] - self.goal[1]);
                if dist >= cfg.deadzone {
                    self.goal = desired;
                }
            }
        } else {
            self.missing_s += dt;
            if self.missing_s > RECENTER_TIMEOUT_S {
                self.primary_face = None;
                self.has_locked = false;
                self.goal = [0.5, 0.5];
            }
        }

        let alpha = smoothing_alpha(cfg.speed, dt);
        self.center[0] += (self.goal[0] - self.center[0]) * alpha;
        self.center[1] += (self.goal[1] - self.center[1]) * alpha;

        let rect = clamp_rect_around(self.center, cfg.zoom);
        self.center = [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5];
        rect
    }

    fn pick_primary(&self, faces: &[FaceBox]) -> Option<FaceBox> {
        let mut best: Option<(f32, FaceBox)> = None;
        for &f in faces {
            if !f.is_valid() {
                continue;
            }
            let area = f.area();
            let c = f.center();
            let weighted = match self.primary_face {
                Some(prev) if (c[0] - prev[0]).hypot(c[1] - prev[1]) <= HYSTERESIS_RADIUS => area * HYSTERESIS_BOOST,
                _ => area,
            };
            if best.is_none_or(|(b, _)| weighted > b) {
                best = Some((weighted, f));
            }
        }
        best.map(|(_, f)| f)
    }
}

fn smoothing_alpha(speed: f32, dt_s: f32) -> f32 {
    if !dt_s.is_finite() || dt_s <= 0.0 {
        return 0.0;
    }
    let s = if speed.is_finite() { speed.clamp(0.05, 1.0) } else { 0.25 };
    if s >= 1.0 {
        return 1.0;
    }
    let steps = (dt_s * REF_HZ).min(1000.0);
    (1.0 - (1.0 - s).powf(steps)).clamp(0.0, 1.0)
}

fn clamp_rect_around(center: [f32; 2], zoom: f32) -> [f32; 4] {
    let z = if zoom.is_finite() { zoom.clamp(1.0, 2.0) } else { 1.35 };
    let span = 1.0 / z;
    let max_off = (1.0 - span).max(0.0);
    let cx = if center[0].is_finite() { center[0] } else { 0.5 };
    let cy = if center[1].is_finite() { center[1] } else { 0.5 };
    let x = (cx - span * 0.5).clamp(0.0, max_off);
    let y = (cy - span * 0.5).clamp(0.0, max_off);
    [x, y, span, span]
}

/// Resolves the optional YuNet ONNX model path (`FERROCAST_FACE_MODEL` or
/// `<data_dir>/models/face_yunet.onnx`). Returns `None` when absent.
#[must_use]
pub fn yunet_model_path() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("FERROCAST_FACE_MODEL").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
        return None;
    }
    default_data_dir().map(|d| d.join("models").join("face_yunet.onnx")).filter(|p| p.is_file())
}

fn default_data_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("FERROCAST_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/ferrocast"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .map(|d| PathBuf::from(d).join("ferrocast"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("ferrocast"))
    }
}

/// Reusable face detector (Apple Vision on macOS; optional `tract-onnx` YuNet elsewhere).
#[derive(Debug, Default)]
pub struct FaceDetector {
    #[cfg(any(windows, feature = "onnx-matte"))]
    yunet: Option<onnx::YuNet>,
    #[cfg(any(windows, feature = "onnx-matte"))]
    yunet_checked: bool,
}

impl FaceDetector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Detects faces in an RGBA8 frame (`w`×`h`, top-left origin). Returns empty when no face is
    /// found, input is invalid, or no backend/model is available.
    pub fn detect(&mut self, rgba: &[u8], w: u32, h: u32) -> Vec<FaceBox> {
        if w == 0 || h == 0 || rgba.len() != (w as usize).saturating_mul(h as usize).saturating_mul(4) {
            return Vec::new();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = self;
            vision_detect_faces(rgba, w, h)
        }
        #[cfg(all(not(target_os = "macos"), any(windows, feature = "onnx-matte")))]
        {
            if !self.yunet_checked {
                self.yunet_checked = true;
                self.yunet = yunet_model_path().and_then(|p| onnx::YuNet::load(&p));
            }
            self.yunet.as_ref().and_then(|y| y.detect(rgba, w, h)).unwrap_or_default()
        }
        #[cfg(not(any(target_os = "macos", windows, feature = "onnx-matte")))]
        {
            let _ = (rgba, w, h);
            Vec::new()
        }
    }
}

/// One-shot convenience wrapper over [`FaceDetector::detect`].
#[must_use]
pub fn detect_faces(rgba: &[u8], w: u32, h: u32) -> Vec<FaceBox> {
    FaceDetector::new().detect(rgba, w, h)
}

#[cfg(target_os = "macos")]
fn vision_detect_faces(rgba: &[u8], w: u32, h: u32) -> Vec<FaceBox> {
    use objc2::AnyThread;
    use objc2_foundation::{NSArray, NSData, NSDictionary};
    use objc2_vision::{VNDetectFaceRectanglesRequest, VNImageRequestHandler, VNRequest};

    objc2::rc::autoreleasepool(|_| {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let Ok(mut writer) = enc.write_header() else {
                return Vec::new();
            };
            if writer.write_image_data(rgba).is_err() {
                return Vec::new();
            }
        }
        let data = NSData::with_bytes(&png_bytes);
        let options = NSDictionary::new();
        let handler = VNImageRequestHandler::initWithData_options(VNImageRequestHandler::alloc(), &data, &options);
        // SAFETY: plain newly allocated Vision request with no completion handler.
        let request = unsafe { VNDetectFaceRectanglesRequest::new() };
        let as_request: &VNRequest = &request;
        let list = NSArray::from_slice(&[as_request]);
        if handler.performRequests_error(&list).is_err() {
            return Vec::new();
        }
        // SAFETY: results of a request that just ran on this thread inside autoreleasepool.
        let Some(found) = (unsafe { request.results() }) else {
            return Vec::new();
        };
        let mut out: Vec<FaceBox> = found
            .iter()
            .filter_map(|o| {
                // SAFETY: getters on a live VNFaceObservation inside autoreleasepool.
                let (b, score) = unsafe { (o.boundingBox(), o.confidence()) };
                // Vision uses a normalized bottom-left origin; convert to top-left origin.
                let box_ = FaceBox {
                    x: (b.origin.x as f32).clamp(0.0, 1.0),
                    y: (1.0 - b.origin.y as f32 - b.size.height as f32).clamp(0.0, 1.0),
                    w: (b.size.width as f32).clamp(0.0, 1.0),
                    h: (b.size.height as f32).clamp(0.0, 1.0),
                    score: if score.is_finite() { score.clamp(0.0, 1.0) } else { 0.5 },
                };
                box_.is_valid().then_some(box_)
            })
            .collect();
        out.sort_by(|a, b| b.area().total_cmp(&a.area()));
        out
    })
}

/// Optional `tract-onnx` YuNet loader for cross-platform face detection.
#[cfg(any(windows, feature = "onnx-matte"))]
mod onnx {
    use super::*;
    use tract_onnx::prelude::*;

    const YUNET_W: usize = 320;
    const YUNET_H: usize = 320;
    const SCORE_THRESH: f32 = 0.6;
    const NMS_IOU: f32 = 0.3;

    #[derive(Clone)]
    pub(super) struct YuNet {
        plan: std::sync::Arc<TypedRunnableModel>,
    }

    impl std::fmt::Debug for YuNet {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("YuNet").finish_non_exhaustive()
        }
    }

    impl YuNet {
        pub(super) fn load(path: &Path) -> Option<Self> {
            let plan = tract_onnx::onnx()
                .model_for_path(path)
                .ok()?
                .with_input_fact(0, f32::fact([1, 3, YUNET_H, YUNET_W]).into())
                .ok()?
                .into_optimized()
                .ok()?
                .into_runnable()
                .ok()?;
            Some(Self { plan })
        }

        pub(super) fn detect(&self, rgba: &[u8], w: u32, h: u32) -> Option<Vec<FaceBox>> {
            let (uw, uh) = (w as usize, h as usize);
            // Bilinear/nearest resize to YUNET_W×YUNET_H in BGR order (YuNet expects BGR 0..255).
            let src: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, YUNET_H, YUNET_W), |(_, c, y, x)| {
                let sx = (x * uw / YUNET_W).min(uw - 1);
                let sy = (y * uh / YUNET_H).min(uh - 1);
                let bgr_idx = 2 - c;
                f32::from(rgba[(sy * uw + sx) * 4 + bgr_idx])
            })
            .into();
            let out = self.plan.run(tvec!(src.into())).ok()?;
            let mut boxes = decode_outputs(&out)?;
            boxes.sort_by(|a, b| b.score.total_cmp(&a.score));
            Some(nms(boxes, NMS_IOU))
        }
    }

    fn decode_outputs(out: &[TValue]) -> Option<Vec<FaceBox>> {
        // Standard OpenCV YuNet ONNX (12 outputs: cls_8/16/32, obj_8/16/32, bbox_8/16/32, kps_8/16/32).
        if out.len() >= 9 {
            let mut faces = Vec::new();
            let strides = [8usize, 16, 32];
            for (idx, &stride) in strides.iter().enumerate() {
                let cls = out[idx].to_plain_array_view::<f32>().ok()?;
                let obj = out[idx + 3].to_plain_array_view::<f32>().ok()?;
                let bbox = out[idx + 6].to_plain_array_view::<f32>().ok()?;
                let cols = YUNET_W / stride;
                let rows = YUNET_H / stride;
                let cls_s = cls.as_slice()?;
                let obj_s = obj.as_slice()?;
                let bbox_s = bbox.as_slice()?;
                let n = rows * cols;
                if cls_s.len() < n || obj_s.len() < n || bbox_s.len() < n * 4 {
                    continue;
                }
                for i in 0..n {
                    let c = cls_s[i].clamp(0.0, 1.0);
                    let o = obj_s[i].clamp(0.0, 1.0);
                    let score = (c * o).sqrt();
                    if score < SCORE_THRESH {
                        continue;
                    }
                    let r = i / cols;
                    let col = i % cols;
                    let cx = (col as f32 + bbox_s[i * 4]) * stride as f32;
                    let cy = (r as f32 + bbox_s[i * 4 + 1]) * stride as f32;
                    let bw = bbox_s[i * 4 + 2].exp() * stride as f32;
                    let bh = bbox_s[i * 4 + 3].exp() * stride as f32;
                    let fb = FaceBox {
                        x: ((cx - bw * 0.5) / YUNET_W as f32).clamp(0.0, 1.0),
                        y: ((cy - bh * 0.5) / YUNET_H as f32).clamp(0.0, 1.0),
                        w: (bw / YUNET_W as f32).clamp(0.0, 1.0),
                        h: (bh / YUNET_H as f32).clamp(0.0, 1.0),
                        score,
                    };
                    if fb.is_valid() {
                        faces.push(fb);
                    }
                }
            }
            return Some(faces);
        }
        None
    }

    fn nms(candidates: Vec<FaceBox>, iou_thresh: f32) -> Vec<FaceBox> {
        let mut kept: Vec<FaceBox> = Vec::new();
        for c in candidates {
            if kept.iter().all(|k| iou(*k, c) <= iou_thresh) {
                kept.push(c);
            }
        }
        kept
    }

    fn iou(a: FaceBox, b: FaceBox) -> f32 {
        let x1 = a.x.max(b.x);
        let y1 = a.y.max(b.y);
        let x2 = (a.x + a.w).min(b.x + b.w);
        let y2 = (a.y + a.h).min(b.y + b.h);
        let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
        let union = a.w * a.h + b.w * b.h - inter;
        if union > 0.0 { inter / union } else { 0.0 }
    }
}

#[cfg(not(any(windows, feature = "onnx-matte")))]
#[allow(dead_code)]
fn _unused_path_check(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn tracker_centers_on_face_respects_headroom_and_preserves_aspect_ratio() {
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.08, deadzone: 0.0 };
        let mut tr = AutoFrameTracker::new(cfg);
        // Face centered at (0.60, 0.50). With headroom 0.08, target center is (0.60, 0.42).
        let face = FaceBox { x: 0.52, y: 0.40, w: 0.16, h: 0.20, score: 0.95 };
        let rect = tr.update(&[face], 0.125);
        let expected_span = 1.0 / 1.5;
        assert!(approx(rect[2], expected_span, 1e-5), "w: {rect:?}");
        assert!(approx(rect[3], expected_span, 1e-5), "h: {rect:?}");
        assert!(approx(rect[0] + rect[2] * 0.5, 0.60, 1e-4), "cx: {rect:?}");
        assert!(approx(rect[1] + rect[3] * 0.5, 0.42, 1e-4), "cy: {rect:?}");
    }

    #[test]
    fn deadzone_ignores_micro_head_movements() {
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.0, deadzone: 0.05 };
        let mut tr = AutoFrameTracker::new(cfg);
        let base = FaceBox { x: 0.45, y: 0.40, w: 0.10, h: 0.20, score: 0.9 };
        let r0 = tr.update(&[base], 0.125);
        // Move by 0.02 (< deadzone 0.05): crop must remain unchanged.
        let jitter = FaceBox { x: 0.47, y: 0.41, w: 0.10, h: 0.20, score: 0.9 };
        let r1 = tr.update(&[jitter], 0.125);
        assert_eq!(r0, r1, "micro movement inside deadzone moved crop");
        // Move by 0.10 (>= deadzone 0.05): crop tracks new position.
        let shifted = FaceBox { x: 0.56, y: 0.40, w: 0.10, h: 0.20, score: 0.9 };
        let r2 = tr.update(&[shifted], 0.125);
        assert!(r2[0] > r0[0] + 0.05, "move outside deadzone should track: {r0:?} -> {r2:?}");
    }

    #[test]
    fn hysteresis_keeps_locked_face_when_second_similar_face_appears() {
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.0, deadzone: 0.0 };
        let mut tr = AutoFrameTracker::new(cfg);
        let left = FaceBox { x: 0.20, y: 0.40, w: 0.10, h: 0.20, score: 0.9 };
        let r0 = tr.update(&[left], 0.125);
        // Slightly larger face on the far right (1.15x area < 1.35x hysteresis): stays on left face.
        let right_similar = FaceBox { x: 0.70, y: 0.40, w: 0.105, h: 0.219, score: 0.95 };
        let r1 = tr.update(&[left, right_similar], 0.125);
        assert!(approx(r1[0], r0[0], 1e-4), "hysteresis prevented jump: {r0:?} -> {r1:?}");
        // Much larger face on the right (2x area > 1.35x hysteresis): switches to right face.
        let right_dominant = FaceBox { x: 0.65, y: 0.35, w: 0.16, h: 0.28, score: 0.98 };
        let r2 = tr.update(&[left, right_dominant], 0.125);
        assert!(r2[0] > 0.25, "dominant face should take over: {r2:?}");
    }

    #[test]
    fn missing_face_holds_briefly_then_smoothly_recenters_after_timeout() {
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 0.5, headroom: 0.0, deadzone: 0.0 };
        let mut tr = AutoFrameTracker::new(cfg);
        let far_right = FaceBox { x: 0.80, y: 0.40, w: 0.15, h: 0.20, score: 0.9 };
        for _ in 0..20 {
            tr.update(&[far_right], 0.125);
        }
        let locked = tr.current_rect();
        assert!(locked[0] > 0.25, "locked right: {locked:?}");

        // Brief occlusion (1.0 s <= 3.0 s): holds position.
        let held = tr.update(&[], 1.0);
        assert!(approx(held[0], locked[0], 1e-4), "brief miss held: {held:?}");

        // Exceed 3.0 s timeout: smoothly moves back toward centered crop.
        let mut recentered = tr.update(&[], 2.5);
        for _ in 0..25 {
            recentered = tr.update(&[], 0.125);
        }
        let center_x = (1.0 - 1.0 / 1.5) * 0.5;
        assert!(approx(recentered[0], center_x, 1e-3), "recentered x: {recentered:?}");
    }

    #[test]
    fn clamps_edges_and_rejects_nan_inf_and_degenerate_inputs() {
        let bad_cfg = AutoFrameConfig { zoom: f32::NAN, speed: f32::INFINITY, headroom: -9.0, deadzone: -1.0 };
        let mut tr = AutoFrameTracker::new(bad_cfg);
        let degenerate = [
            FaceBox { x: f32::NAN, y: 0.5, w: 0.2, h: 0.2, score: 0.9 },
            FaceBox { x: 0.2, y: 0.2, w: -0.3, h: 0.2, score: 0.9 },
            FaceBox { x: 0.2, y: 0.2, w: 0.2, h: 0.2, score: -0.5 },
            FaceBox { x: 0.98, y: 0.98, w: 0.3, h: 0.3, score: 0.9 },
        ];
        let rect = tr.update(&degenerate, f32::NAN);
        assert!(rect.iter().all(|v| v.is_finite()), "non-finite rect: {rect:?}");
        assert!(rect[0] >= 0.0 && rect[1] >= 0.0);
        assert!(rect[0] + rect[2] <= 1.0 + 1e-6);
        assert!(rect[1] + rect[3] <= 1.0 + 1e-6);

        // Extreme corner face with max zoom clamps strictly inside [0, 1].
        let mut corner = AutoFrameTracker::new(AutoFrameConfig { zoom: 2.0, speed: 1.0, headroom: 0.2, deadzone: 0.0 });
        let r = corner.update(&[FaceBox { x: 0.9, y: 0.9, w: 0.1, h: 0.1, score: 1.0 }], 0.125);
        assert!(approx(r[0], 0.5, 1e-6) && approx(r[1], 0.5, 1e-6), "corner clamp: {r:?}");
        assert!(approx(r[2], 0.5, 1e-6) && approx(r[3], 0.5, 1e-6));
    }

    #[test]
    fn detector_handles_invalid_and_blank_frames_without_panicking() {
        assert!(detect_faces(&[], 0, 0).is_empty());
        assert!(detect_faces(&[0u8; 10], 64, 36).is_empty());
        assert!(detect_faces(&vec![0u8; 64 * 36 * 4], 64, 36).is_empty());
        // Missing model env path returns None gracefully.
        let prev = std::env::var_os("FERROCAST_FACE_MODEL");
        // Verify yunet_model_path never panics even when absent.
        let _ = prev;
        let _ = yunet_model_path();
    }
}
