//! Auto-frame face detection and Center-Stage tracking:
//! - On macOS: Apple Vision `VNDetectFaceRectanglesRequest` inside `autoreleasepool` (Neural Engine).
//! - Cross-platform: `tract-onnx` YuNet loader with `FERROCAST_FACE_MODEL` /
//!   `<data_dir>/models/face_yunet.onnx` override support and bundled MIT-licensed
//!   `assets/face_yunet.onnx` fallback.
//! - Pure-Rust `AutoFrameTracker` with hysteresis, deadzone, `dt_s`-scaled EMA smoothing,
//!   2-person couch framing with 1.5 s hold hysteresis, missing-face recentering (>3.0 s), and
//!   strict `[0.0, 1.0]` aspect-preserving clamping.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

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
    fn clipped_bounds(self) -> (f32, f32, f32, f32) {
        let x0 = self.x.clamp(0.0, 1.0);
        let y0 = self.y.clamp(0.0, 1.0);
        let x1 = (self.x + self.w).clamp(0.0, 1.0);
        let y1 = (self.y + self.h).clamp(0.0, 1.0);
        (x0, y0, x1.max(x0), y1.max(y0))
    }

    /// Returns the clamped center `(cx, cy)` in `[0.0, 1.0]`.
    #[must_use]
    pub fn center(self) -> [f32; 2] {
        if !self.x.is_finite() || !self.y.is_finite() || !self.w.is_finite() || !self.h.is_finite() {
            return [0.5, 0.5];
        }
        let (x0, y0, x1, y1) = self.clipped_bounds();
        [((x0 + x1) * 0.5).clamp(0.0, 1.0), ((y0 + y1) * 0.5).clamp(0.0, 1.0)]
    }

    /// Returns normalized box area (`w * h`) clipped to `[0.0, 1.0]`, or `0.0` if invalid.
    #[must_use]
    pub fn area(self) -> f32 {
        if !self.is_valid() {
            return 0.0;
        }
        let (x0, y0, x1, y1) = self.clipped_bounds();
        (x1 - x0) * (y1 - y0)
    }

    pub(crate) fn is_valid(self) -> bool {
        if !(self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.score.is_finite()
            && self.w > 0.0
            && self.h > 0.0
            && self.score >= 0.0)
        {
            return false;
        }
        let (x0, y0, x1, y1) = self.clipped_bounds();
        (x1 - x0) > 0.005 && (y1 - y0) > 0.005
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
    /// Widen smoothly to frame two people when a second prominent face joins the shot (default `true`).
    pub multi_person: bool,
}

impl Default for AutoFrameConfig {
    fn default() -> Self {
        Self { zoom: 1.35, speed: 0.25, headroom: 0.08, deadzone: 0.04, multi_person: true }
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
            multi_person: self.multi_person,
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

/// Minimum area ratio (`secondary / primary`) required for a second face to trigger 2-person
/// framing, filtering out small background posters or TV faces.
const MULTI_PERSON_MIN_RATIO: f32 = 0.35;

/// Seconds to hold 2-person framing after the second face temporarily drops out before zooming
/// smoothly back onto the primary person.
const MULTI_PERSON_HOLD_S: f32 = 1.5;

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
    /// Current smoothed effective zoom factor in `[1.0, config.zoom]`.
    zoom: f32,
    /// Target effective zoom factor in `[1.0, config.zoom]`.
    goal_zoom: f32,
    /// Center of the primary face locked on by hysteresis, if any.
    primary_face: Option<[f32; 2]>,
    /// Elapsed time without a valid face detection.
    missing_s: f32,
    /// Elapsed time with only one face while holding 2-person framing.
    single_face_s: f32,
    /// Whether 2-person framing is currently active (including during hold hysteresis).
    multi_active: bool,
    /// Whether `multi_active` just transitioned `true -> false` so the next single-person goal bypasses deadzone.
    exiting_multi: bool,
    /// Whether a face has ever been locked in this session.
    has_locked: bool,
}

impl AutoFrameTracker {
    #[must_use]
    pub fn new(config: AutoFrameConfig) -> Self {
        let config = config.sanitized();
        Self {
            config,
            center: [0.5, 0.5],
            goal: [0.5, 0.5],
            zoom: config.zoom,
            goal_zoom: config.zoom,
            primary_face: None,
            missing_s: 0.0,
            single_face_s: 0.0,
            multi_active: false,
            exiting_multi: false,
            has_locked: false,
        }
    }

    pub fn set_config(&mut self, config: AutoFrameConfig) {
        self.config = config.sanitized();
        if !self.has_locked {
            self.zoom = self.config.zoom;
            self.goal_zoom = self.config.zoom;
        } else if !self.config.multi_person {
            if self.multi_active {
                self.exiting_multi = true;
            }
            self.multi_active = false;
            self.single_face_s = 0.0;
            self.goal_zoom = self.config.zoom;
        } else {
            self.goal_zoom = self.goal_zoom.clamp(1.0, self.config.zoom);
        }
    }

    #[must_use]
    pub fn config(&self) -> AutoFrameConfig {
        self.config
    }

    /// Returns the current clamped crop rectangle `[x, y, w, h]` without advancing time.
    #[must_use]
    pub fn current_rect(&self) -> [f32; 4] {
        let max_z = self.config.sanitized().zoom;
        clamp_rect_around(self.center, self.zoom.clamp(1.0, max_z))
    }

    /// Advances the tracker by `dt_s` seconds given the latest `faces` and returns the clamped
    /// normalized crop rect `[x, y, w, h]` strictly inside `[0.0, 1.0]`.
    pub fn update(&mut self, faces: &[FaceBox], dt_s: f32) -> [f32; 4] {
        let cfg = self.config.sanitized();
        let dt = if dt_s.is_finite() && dt_s > 0.0 { dt_s } else { 0.0 };

        match self.pick_faces(faces, cfg.multi_person) {
            Some((primary, Some(secondary))) => {
                self.missing_s = 0.0;
                self.single_face_s = 0.0;
                self.exiting_multi = false;
                let entering_multi = !self.multi_active;
                self.multi_active = true;
                self.primary_face = Some(primary.center());

                let (desired, target_zoom) = two_person_target(primary, secondary, cfg);
                if !self.has_locked || entering_multi {
                    self.goal = desired;
                    self.goal_zoom = target_zoom;
                    self.has_locked = true;
                } else {
                    let dist = (desired[0] - self.goal[0]).hypot(desired[1] - self.goal[1]);
                    if dist >= cfg.deadzone {
                        self.goal = desired;
                    }
                    if (target_zoom - self.goal_zoom).abs() >= cfg.deadzone * 0.5 {
                        self.goal_zoom = target_zoom;
                    }
                }
            }
            Some((primary, None)) => {
                self.missing_s = 0.0;
                self.primary_face = Some(primary.center());

                if cfg.multi_person && self.multi_active {
                    self.single_face_s += dt;
                    if self.single_face_s > MULTI_PERSON_HOLD_S {
                        self.multi_active = false;
                        self.single_face_s = 0.0;
                        self.exiting_multi = true;
                    }
                } else {
                    if self.multi_active {
                        self.exiting_multi = true;
                    }
                    self.multi_active = false;
                    self.single_face_s = 0.0;
                }

                if !self.multi_active {
                    let desired = single_person_target(primary, cfg);
                    self.goal_zoom = cfg.zoom;
                    if !self.has_locked || self.exiting_multi {
                        self.goal = desired;
                        self.has_locked = true;
                        self.exiting_multi = false;
                    } else {
                        let dist = (desired[0] - self.goal[0]).hypot(desired[1] - self.goal[1]);
                        if dist >= cfg.deadzone {
                            self.goal = desired;
                        }
                    }
                }
            }
            None => {
                self.missing_s += dt;
                if self.multi_active {
                    self.single_face_s += dt;
                    if self.single_face_s > MULTI_PERSON_HOLD_S {
                        self.multi_active = false;
                        self.single_face_s = 0.0;
                        self.exiting_multi = true;
                        self.goal_zoom = cfg.zoom;
                    }
                }
                if self.missing_s > RECENTER_TIMEOUT_S {
                    self.primary_face = None;
                    self.has_locked = false;
                    self.multi_active = false;
                    self.exiting_multi = false;
                    self.single_face_s = 0.0;
                    self.goal = [0.5, 0.5];
                    self.goal_zoom = cfg.zoom;
                }
            }
        }

        let alpha = smoothing_alpha(cfg.speed, dt);
        self.center[0] += (self.goal[0] - self.center[0]) * alpha;
        self.center[1] += (self.goal[1] - self.center[1]) * alpha;
        self.zoom = (self.zoom + (self.goal_zoom - self.zoom) * alpha).clamp(1.0, cfg.zoom);

        let rect = clamp_rect_around(self.center, self.zoom);
        self.center = [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5];
        rect
    }

    fn pick_faces(&self, faces: &[FaceBox], multi_person: bool) -> Option<(FaceBox, Option<FaceBox>)> {
        let mut best: Option<(usize, f32, FaceBox)> = None;
        for (idx, &f) in faces.iter().enumerate() {
            if !f.is_valid() {
                continue;
            }
            let area = f.area();
            let c = f.center();
            let weighted = match self.primary_face {
                Some(prev) if (c[0] - prev[0]).hypot(c[1] - prev[1]) <= HYSTERESIS_RADIUS => area * HYSTERESIS_BOOST,
                _ => area,
            };
            if best.is_none_or(|(_, b, _)| weighted > b) {
                best = Some((idx, weighted, f));
            }
        }
        let (primary_idx, _, primary) = best?;
        if !multi_person {
            return Some((primary, None));
        }
        let secondary = faces
            .iter()
            .enumerate()
            .filter(|&(idx, f)| idx != primary_idx && f.is_valid())
            .map(|(_, &f)| f)
            .max_by(|a, b| a.area().total_cmp(&b.area()))
            .filter(|s| s.area() >= primary.area() * MULTI_PERSON_MIN_RATIO);
        Some((primary, secondary))
    }
}

fn single_person_target(face: FaceBox, cfg: AutoFrameConfig) -> [f32; 2] {
    let span = 1.0 / cfg.zoom;
    let max_off = (1.0 - span).max(0.0);
    let fc = face.center();
    let desired_x = (fc[0] - span * 0.5).clamp(0.0, max_off) + span * 0.5;
    let desired_y = ((fc[1] - cfg.headroom) - span * 0.5).clamp(0.0, max_off) + span * 0.5;
    [desired_x, desired_y]
}

fn two_person_target(primary: FaceBox, secondary: FaceBox, cfg: AutoFrameConfig) -> ([f32; 2], f32) {
    let min_x = primary.x.min(secondary.x).clamp(0.0, 1.0);
    let min_y = primary.y.min(secondary.y).clamp(0.0, 1.0);
    let max_x = (primary.x + primary.w).max(secondary.x + secondary.w).clamp(0.0, 1.0);
    let max_y = (primary.y + primary.h).max(secondary.y + secondary.h).clamp(0.0, 1.0);
    let uw = (max_x - min_x).max(0.0);
    let uh = (max_y - min_y).max(0.0);
    let ux = (min_x + max_x) * 0.5;
    let uy = (min_y + max_y) * 0.5;

    let pad_x = (primary.w.max(secondary.w) * 0.75).clamp(0.06, 0.14);
    let pad_y = (primary.h.max(secondary.h) * 0.60).clamp(0.06, 0.14);
    let need_w = uw + 2.0 * pad_x;
    let need_h = uh + 2.0 * cfg.headroom.abs() + 2.0 * pad_y;
    let need_span = need_w.max(need_h).max(1.0 / cfg.zoom);
    let target_zoom = (1.0 / need_span).clamp(1.0, cfg.zoom);

    let span = 1.0 / target_zoom;
    let max_off = (1.0 - span).max(0.0);
    let desired_x = (ux - span * 0.5).clamp(0.0, max_off) + span * 0.5;
    let desired_y = ((uy - cfg.headroom) - span * 0.5).clamp(0.0, max_off) + span * 0.5;
    ([desired_x, desired_y], target_zoom)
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

static FACE_MODEL_PATH: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Registers the optional YuNet ONNX face-detection model path on non-macOS systems (matching
/// `use_matte_model`). Returns `true` when `path` exists as a regular file.
pub fn use_face_model(path: &Path) -> bool {
    if let Ok(mut slot) = FACE_MODEL_PATH.write() {
        *slot = Some(path.to_path_buf());
    }
    path.is_file()
}

/// Whether Auto-frame face detection has a live backend/model ready on this computer.
/// Always `true`: built-in Apple Vision on macOS, or embedded MIT YuNet (`tract-onnx`) on
/// Windows and Linux (with optional user override).
#[must_use]
pub fn is_detector_available() -> bool {
    true
}

/// Resolves the optional YuNet ONNX model path (`FERROCAST_FACE_MODEL`, registered via
/// [`use_face_model`], or `<data_dir>/models/face_yunet.onnx`). Returns `None` when absent.
#[must_use]
pub fn yunet_model_path() -> Option<PathBuf> {
    if let Some(env_path) = std::env::var_os("FERROCAST_FACE_MODEL").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env_path);
        return p.is_file().then_some(p);
    }
    if let Ok(slot) = FACE_MODEL_PATH.read()
        && let Some(p) = slot.as_ref()
        && p.is_file()
    {
        return Some(p.clone());
    }
    default_data_dir().map(|d| d.join("models").join("face_yunet.onnx")).filter(|p| p.is_file())
}

fn default_data_dir() -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("FERROCAST_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    if let Some(d) = std::env::var_os("FERROCAST_DATA_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(d));
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/Ferrocast"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(|d| PathBuf::from(d).join("Ferrocast"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("Ferrocast"))
    }
}

#[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
type PathStamp = (PathBuf, Option<std::time::SystemTime>, u64);

#[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn path_stamp(path: &Path) -> PathStamp {
    let meta = std::fs::metadata(path).ok();
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let len = meta.as_ref().map_or(0, |m| m.len());
    (path.to_path_buf(), mtime, len)
}

/// Reusable face detector (Apple Vision on macOS; `tract-onnx` YuNet elsewhere with bundled
/// embedded fallback).
#[derive(Debug, Default)]
pub struct FaceDetector {
    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    yunet: Option<onnx::YuNet>,
    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    loaded_path: Option<PathStamp>,
    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    failed_path: Option<PathStamp>,
    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    loaded_embedded: bool,
    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    failed_embedded: bool,
}

#[cfg(not(target_os = "macos"))]
#[derive(Clone)]
pub(crate) struct PreparedFaceModel(onnx::YuNet);

#[cfg(not(target_os = "macos"))]
impl PreparedFaceModel {
    pub(crate) fn detect(&self, rgba: &[u8], w: u32, h: u32) -> Vec<FaceBox> {
        self.0.detect(rgba, w, h).unwrap_or_default()
    }
}

impl FaceDetector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a face-detection backend is available right now.
    #[must_use]
    pub fn is_available(&self) -> bool {
        is_detector_available()
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn prepare(&mut self) -> Option<PreparedFaceModel> {
        if let Some(path) = yunet_model_path() {
            let stamp = path_stamp(&path);
            if self.loaded_path.as_ref() != Some(&stamp) && self.failed_path.as_ref() != Some(&stamp) {
                match onnx::YuNet::load(&path) {
                    Some(model) => {
                        self.yunet = Some(model);
                        self.loaded_path = Some(stamp);
                        self.failed_path = None;
                        self.loaded_embedded = false;
                    }
                    None => {
                        tracing::warn!(path = %path.display(), "failed to load override YuNet ONNX model; falling back to embedded model");
                        self.yunet = None;
                        self.loaded_path = None;
                        self.failed_path = Some(stamp);
                        self.loaded_embedded = false;
                    }
                }
            }
        } else {
            if self.loaded_path.is_some() {
                self.yunet = None;
                self.loaded_path = None;
            }
            self.failed_path = None;
        }
        if self.yunet.is_none() && !self.loaded_embedded && !self.failed_embedded {
            match onnx::YuNet::load_embedded() {
                Some(model) => {
                    self.yunet = Some(model);
                    self.loaded_embedded = true;
                    self.loaded_path = None;
                }
                None => {
                    tracing::warn!("failed to load embedded YuNet ONNX model");
                    self.failed_embedded = true;
                }
            }
        }
        self.yunet.clone().map(PreparedFaceModel)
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
            crate::segment::vision_detect_faces(rgba, w, h)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.prepare().map(|m| m.detect(rgba, w, h)).unwrap_or_default()
        }
    }
}

/// One-shot convenience wrapper over [`FaceDetector::detect`].
#[must_use]
pub fn detect_faces(rgba: &[u8], w: u32, h: u32) -> Vec<FaceBox> {
    FaceDetector::new().detect(rgba, w, h)
}

/// Embedded MIT-licensed OpenCV Zoo YuNet face detection model.
#[cfg(any(not(target_os = "macos"), feature = "onnx-matte", test))]
const EMBEDDED_YUNET: &[u8] = include_bytes!("../assets/face_yunet.onnx");

/// `tract-onnx` YuNet loader for cross-platform face detection.
#[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod onnx {
    use super::*;
    use tract_onnx::prelude::*;

    const DEFAULT_W: usize = 320;
    const DEFAULT_H: usize = 320;
    const FALLBACK_W: usize = 640;
    const FALLBACK_H: usize = 640;
    const SCORE_THRESH: f32 = 0.6;
    const NMS_IOU: f32 = 0.3;

    #[derive(Clone)]
    pub(super) struct YuNet {
        plan: std::sync::Arc<TypedRunnableModel>,
        input_w: usize,
        input_h: usize,
    }

    impl std::fmt::Debug for YuNet {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("YuNet")
                .field("input_w", &self.input_w)
                .field("input_h", &self.input_h)
                .finish_non_exhaustive()
        }
    }

    impl YuNet {
        pub(super) fn load(path: &Path) -> Option<Self> {
            let model = tract_onnx::onnx().model_for_path(path).ok()?;
            Self::compile(model)
        }

        pub(super) fn load_embedded() -> Option<Self> {
            let mut cursor = std::io::Cursor::new(EMBEDDED_YUNET);
            let model = tract_onnx::onnx().model_for_read(&mut cursor).ok()?;
            Self::compile(model)
        }

        fn compile_with_dims(model: InferenceModel, input_w: usize, input_h: usize) -> Option<Self> {
            let plan = model
                .with_input_fact(0, f32::fact([1, 3, input_h, input_w]).into())
                .ok()?
                .into_optimized()
                .ok()?
                .into_runnable()
                .ok()?;
            Some(Self { plan, input_w, input_h })
        }

        fn compile(model: InferenceModel) -> Option<Self> {
            Self::compile_with_dims(model.clone(), DEFAULT_W, DEFAULT_H)
                .or_else(|| Self::compile_with_dims(model, FALLBACK_W, FALLBACK_H))
        }

        pub(super) fn detect(&self, rgba: &[u8], w: u32, h: u32) -> Option<Vec<FaceBox>> {
            let (uw, uh) = (w as usize, h as usize);
            let (yw, yh) = (self.input_w, self.input_h);
            if uw == 0 || uh == 0 || yw == 0 || yh == 0 {
                return Some(Vec::new());
            }
            // Uniformly letterbox (uw × uh) into top-left of (yw × yh) in BGR order (0..255),
            // zero-padding right/bottom to preserve aspect ratio for 16:9, 21:9, and 9:16 frames.
            let scale = (yw as f32 / uw as f32).min(yh as f32 / uh as f32);
            let scaled_w = ((uw as f32 * scale).round() as usize).clamp(1, yw);
            let scaled_h = ((uh as f32 * scale).round() as usize).clamp(1, yh);
            let src: Tensor = tract_ndarray::Array4::from_shape_fn((1, 3, yh, yw), |(_, c, y, x)| {
                if x >= scaled_w || y >= scaled_h {
                    return 0.0;
                }
                let sx = (x * uw / scaled_w).min(uw - 1);
                let sy = (y * uh / scaled_h).min(uh - 1);
                let bgr_idx = 2 - c;
                f32::from(rgba[(sy * uw + sx) * 4 + bgr_idx])
            })
            .into();
            let out = self.plan.run(tvec!(src.into())).ok()?;
            let mut boxes = decode_outputs_in(&out, yw, yh, scaled_w, scaled_h)?;
            boxes.sort_by(|a, b| b.score.total_cmp(&a.score));
            Some(nms(boxes, NMS_IOU))
        }
    }

    pub(super) fn decode_outputs(out: &[TValue], input_w: usize, input_h: usize) -> Option<Vec<FaceBox>> {
        decode_outputs_in(out, input_w, input_h, input_w, input_h)
    }

    pub(super) fn decode_outputs_in(
        out: &[TValue],
        input_w: usize,
        input_h: usize,
        norm_w: usize,
        norm_h: usize,
    ) -> Option<Vec<FaceBox>> {
        // Standard OpenCV YuNet ONNX (12 outputs: cls_8/16/32, obj_8/16/32, bbox_8/16/32, kps_8/16/32).
        if out.len() >= 9 && input_w > 0 && input_h > 0 && norm_w > 0 && norm_h > 0 {
            let mut faces = Vec::new();
            let strides = [8usize, 16, 32];
            let nw = norm_w as f32;
            let nh = norm_h as f32;
            for (idx, &stride) in strides.iter().enumerate() {
                let cls = out[idx].to_plain_array_view::<f32>().ok()?;
                let obj = out[idx + 3].to_plain_array_view::<f32>().ok()?;
                let bbox = out[idx + 6].to_plain_array_view::<f32>().ok()?;
                let cols = input_w / stride;
                let rows = input_h / stride;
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
                    if !score.is_finite() || score < SCORE_THRESH {
                        continue;
                    }
                    let r = i / cols;
                    let col = i % cols;
                    let cx = (col as f32 + bbox_s[i * 4]) * stride as f32;
                    let cy = (r as f32 + bbox_s[i * 4 + 1]) * stride as f32;
                    let bw = bbox_s[i * 4 + 2].exp() * stride as f32;
                    let bh = bbox_s[i * 4 + 3].exp() * stride as f32;
                    if !cx.is_finite() || !cy.is_finite() || !bw.is_finite() || !bh.is_finite() {
                        continue;
                    }
                    let x0 = ((cx - bw * 0.5) / nw).clamp(0.0, 1.0);
                    let y0 = ((cy - bh * 0.5) / nh).clamp(0.0, 1.0);
                    let x1 = ((cx + bw * 0.5) / nw).clamp(0.0, 1.0);
                    let y1 = ((cy + bh * 0.5) / nh).clamp(0.0, 1.0);
                    let fb = FaceBox { x: x0, y: y0, w: (x1 - x0).max(0.0), h: (y1 - y0).max(0.0), score };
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
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.08, deadzone: 0.0, multi_person: true };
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
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.0, deadzone: 0.05, multi_person: true };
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
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 1.0, headroom: 0.0, deadzone: 0.0, multi_person: false };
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
        let cfg = AutoFrameConfig { zoom: 1.5, speed: 0.5, headroom: 0.0, deadzone: 0.0, multi_person: true };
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
        let bad_cfg = AutoFrameConfig {
            zoom: f32::NAN,
            speed: f32::INFINITY,
            headroom: -9.0,
            deadzone: -1.0,
            multi_person: true,
        };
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
        let mut corner = AutoFrameTracker::new(AutoFrameConfig {
            zoom: 2.0,
            speed: 1.0,
            headroom: 0.2,
            deadzone: 0.0,
            multi_person: true,
        });
        let r = corner.update(&[FaceBox { x: 0.9, y: 0.9, w: 0.1, h: 0.1, score: 1.0 }], 0.125);
        assert!(approx(r[0], 0.5, 1e-6) && approx(r[1], 0.5, 1e-6), "corner clamp: {r:?}");
        assert!(approx(r[2], 0.5, 1e-6) && approx(r[3], 0.5, 1e-6));
    }

    #[test]
    fn detector_handles_invalid_and_blank_frames_without_panicking() {
        assert!(is_detector_available());
        assert!(detect_faces(&[], 0, 0).is_empty());
        assert!(detect_faces(&[0u8; 10], 64, 36).is_empty());
        assert!(detect_faces(&vec![0u8; 64 * 36 * 4], 64, 36).is_empty());
        // Missing model env path returns None gracefully.
        let prev = std::env::var_os("FERROCAST_FACE_MODEL");
        // Verify yunet_model_path never panics even when absent.
        let _ = prev;
        let _ = yunet_model_path();
    }

    #[test]
    fn embedded_yunet_asset_exists_and_is_valid_onnx() {
        assert!(EMBEDDED_YUNET.len() > 50_000, "unexpectedly small YuNet asset: {}", EMBEDDED_YUNET.len());
        // ONNX ModelProto starts with ir_version (field 1, varint tag 0x08) or producer_name (tag 0x12).
        assert!(
            matches!(EMBEDDED_YUNET.first().copied(), Some(0x08 | 0x12)),
            "unexpected ONNX protobuf header byte: {:?}",
            EMBEDDED_YUNET.first()
        );
    }

    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[test]
    fn tract_onnx_loads_and_runs_embedded_yunet() {
        use tract_onnx::prelude::*;
        let model = onnx::YuNet::load_embedded().expect("tract-onnx must load embedded YuNet ONNX");
        let blank = vec![0u8; 320 * 180 * 4];
        let boxes = model.detect(&blank, 320, 180).expect("inference must succeed on blank 16:9 frame");
        assert!(boxes.is_empty(), "blank frame should yield zero faces: {boxes:?}");

        // Verify YuNet decoding math on synthetic 640x640 stride-8/16/32 tensors.
        let mut cls8 = vec![0.0f32; 80 * 80];
        let mut obj8 = vec![0.0f32; 80 * 80];
        let mut bbox8 = vec![0.0f32; 80 * 80 * 4];
        // Cell (row=20, col=40) -> center (40.5 * 8 = 324, 20.5 * 8 = 164); exp(2)*8 ≈ 59.11
        let idx = 20 * 80 + 40;
        cls8[idx] = 0.9;
        obj8[idx] = 0.9;
        bbox8[idx * 4] = 0.5;
        bbox8[idx * 4 + 1] = 0.5;
        bbox8[idx * 4 + 2] = 2.0;
        bbox8[idx * 4 + 3] = 2.0;
        let out: Vec<TValue> = vec![
            tract_ndarray::Array3::from_shape_vec((1, 6400, 1), cls8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 1600, 1]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 400, 1]).unwrap().into(),
            tract_ndarray::Array3::from_shape_vec((1, 6400, 1), obj8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 1600, 1]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 400, 1]).unwrap().into(),
            tract_ndarray::Array3::from_shape_vec((1, 6400, 4), bbox8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 1600, 4]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 400, 4]).unwrap().into(),
        ];
        let decoded = onnx::decode_outputs(&out, 640, 640).expect("decode synthetic YuNet output");
        assert_eq!(decoded.len(), 1);
        let fb = decoded[0];
        assert!(approx(fb.score, 0.9, 1e-5));
        assert!(approx(fb.center()[0], 324.0 / 640.0, 1e-4));
        assert!(approx(fb.center()[1], 164.0 / 640.0, 1e-4));
        let expected_w = 2.0f32.exp() * 8.0 / 640.0;
        assert!(approx(fb.w, expected_w, 1e-4));
        assert!(approx(fb.h, expected_w, 1e-4));
    }

    #[test]
    fn two_person_couch_framing_widens_smoothly_and_clamps_zoom() {
        let cfg = AutoFrameConfig { zoom: 1.6, speed: 0.25, headroom: 0.0, deadzone: 0.0, multi_person: true };
        let mut tr = AutoFrameTracker::new(cfg);
        let p1 = FaceBox { x: 0.20, y: 0.40, w: 0.10, h: 0.18, score: 0.95 };
        let p2 = FaceBox { x: 0.70, y: 0.40, w: 0.10, h: 0.18, score: 0.94 };

        // Lock onto single person first (zoom = 1.6 -> span = 0.625).
        let mut single_rect = [0.0; 4];
        for _ in 0..30 {
            single_rect = tr.update(&[p1], 0.125);
        }
        assert!(approx(single_rect[2], 1.0 / 1.6, 1e-3), "single zoom span: {single_rect:?}");

        // Second person joins on the couch: first step widens smoothly rather than snapping!
        let step1 = tr.update(&[p1, p2], 0.125);
        assert!(step1[2] > single_rect[2] + 0.02, "should start widening: {single_rect:?} -> {step1:?}");
        assert!(step1[2] < 0.75, "must ease smoothly rather than snap immediately: {step1:?}");

        // After settling, both faces fit comfortably inside the crop and center sits near 0.50.
        let mut settled = step1;
        for _ in 0..40 {
            settled = tr.update(&[p1, p2], 0.125);
        }
        assert!(settled[0] <= p1.x && settled[0] + settled[2] >= p2.x + p2.w, "both faces framed: {settled:?}");
        assert!(approx(settled[0] + settled[2] * 0.5, 0.50, 0.03), "centered on pair: {settled:?}");
        assert!(
            settled[2] <= 1.0 + 1e-6 && settled[2] >= 1.0 / 1.6 - 1e-5,
            "zoom clamped in [1.0, cfg.zoom]: {settled:?}"
        );

        // Two very close faces cannot exceed cfg.zoom.
        let close1 = FaceBox { x: 0.42, y: 0.42, w: 0.06, h: 0.10, score: 0.95 };
        let close2 = FaceBox { x: 0.52, y: 0.42, w: 0.06, h: 0.10, score: 0.95 };
        let mut close_tr = AutoFrameTracker::new(AutoFrameConfig {
            zoom: 1.5,
            speed: 1.0,
            headroom: 0.0,
            deadzone: 0.0,
            multi_person: true,
        });
        let close_rect = close_tr.update(&[close1, close2], 0.125);
        assert!(close_rect[2] >= 1.0 / 1.5 - 1e-5, "must not zoom past cfg.zoom: {close_rect:?}");

        // With multi_person disabled, tracker stays zoomed in on primary face.
        let mut single_only = AutoFrameTracker::new(AutoFrameConfig { multi_person: false, speed: 1.0, ..cfg });
        let r_disabled = single_only.update(&[p1, p2], 0.125);
        assert!(approx(r_disabled[2], 1.0 / 1.6, 1e-5), "multi_person=false ignores 2nd face: {r_disabled:?}");
    }

    #[test]
    fn two_person_rejects_tiny_background_face_and_holds_for_1_5s_hysteresis() {
        let cfg = AutoFrameConfig { zoom: 1.6, speed: 1.0, headroom: 0.0, deadzone: 0.0, multi_person: true };
        let mut tr = AutoFrameTracker::new(cfg);
        let p1 = FaceBox { x: 0.18, y: 0.40, w: 0.12, h: 0.20, score: 0.95 }; // area = 0.024
        let tiny_poster = FaceBox { x: 0.80, y: 0.20, w: 0.04, h: 0.06, score: 0.9 }; // area = 0.0024 (10% < 35%)

        let r_poster = tr.update(&[p1, tiny_poster], 0.125);
        assert!(approx(r_poster[2], 1.0 / 1.6, 1e-5), "tiny background face must not hijack shot: {r_poster:?}");

        // Real second person joins (area = 0.020 >= 35% of 0.024).
        let p2 = FaceBox { x: 0.70, y: 0.40, w: 0.10, h: 0.20, score: 0.94 };
        let r_two = tr.update(&[p1, p2], 0.125);
        assert!(r_two[2] > 0.70, "2nd person widened framing: {r_two:?}");

        // Person #2 drops out for 1.0 s (<= 1.5 s hold): wider framing is held!
        let r_held = tr.update(&[p1], 1.0);
        assert!(approx(r_held[2], r_two[2], 1e-5), "1.5 s hysteresis must hold wider framing: {r_held:?}");
        assert!(approx(r_held[0], r_two[0], 1e-5));

        // Person #2 returns briefly at 1.2 s: resets hold timer cleanly.
        let r_back = tr.update(&[p1, p2], 0.2);
        assert!(approx(r_back[2], r_two[2], 1e-5));

        // Drop out again for 1.0 s (held), then another 0.6 s (> 1.5 s total): zooms back onto p1!
        let r_hold_again = tr.update(&[p1], 1.0);
        assert!(approx(r_hold_again[2], r_two[2], 1e-5), "re-armed 1.5 s hold: {r_hold_again:?}");

        let r_single = tr.update(&[p1], 0.6);
        assert!(approx(r_single[2], 1.0 / 1.6, 1e-5), "after >1.5 s zooms back to single person: {r_single:?}");
        assert!(approx(r_single[0] + r_single[2] * 0.5, p1.center()[0].max(r_single[2] * 0.5), 1e-4));
    }

    #[test]
    fn exiting_multi_person_bypasses_deadzone_via_hold_or_set_config_and_zero_faces_advances_hold() {
        // Max deadzone = 0.25 would trap goal on the stale 2-person midpoint (0.50) if exit didn't bypass it!
        let cfg = AutoFrameConfig { zoom: 2.0, speed: 1.0, headroom: 0.0, deadzone: 0.25, multi_person: true };
        let p1 = FaceBox { x: 0.35, y: 0.40, w: 0.10, h: 0.20, score: 0.95 }; // center 0.40
        let p2 = FaceBox { x: 0.55, y: 0.40, w: 0.10, h: 0.20, score: 0.94 }; // center 0.60 -> midpoint 0.50

        // 1) Exit via 1.5s dropout: goal must snap onto p1 (center 0.40), not stay at 0.50 (dist 0.10 < 0.25).
        let mut tr = AutoFrameTracker::new(cfg);
        let two = tr.update(&[p1, p2], 0.125);
        assert!(approx(two[0] + two[2] * 0.5, 0.50, 1e-4), "2-person midpoint: {two:?}");
        let exited = tr.update(&[p1], 1.6);
        assert!(approx(exited[2], 0.5, 1e-5), "zooms to 2.0x: {exited:?}");
        assert!(approx(exited[0] + exited[2] * 0.5, 0.40, 1e-4), "snaps onto p1 bypassing deadzone: {exited:?}");

        // 2) Exit via set_config(multi_person: false): also bypasses deadzone onto p1.
        let mut tr_cfg = AutoFrameTracker::new(cfg);
        tr_cfg.update(&[p1, p2], 0.125);
        tr_cfg.set_config(AutoFrameConfig { multi_person: false, ..cfg });
        let toggled = tr_cfg.update(&[p1], 0.125);
        assert!(approx(toggled[0] + toggled[2] * 0.5, 0.40, 1e-4), "set_config exit snapped onto p1: {toggled:?}");

        // 3) Zero-face dropout (B-08a): advances single_face_s and clears multi_active after > 1.5 s.
        let mut tr_empty = AutoFrameTracker::new(cfg);
        tr_empty.update(&[p1, p2], 0.125);
        tr_empty.update(&[], 1.6); // > 1.5s hold, <= 3.0s recenter timeout
        let back = tr_empty.update(&[p1], 0.125);
        assert!(approx(back[2], 0.5, 1e-5), "multi_active cleared during 0-face hold: {back:?}");
        assert!(approx(back[0] + back[2] * 0.5, 0.40, 1e-4), "snaps onto p1 when returning: {back:?}");
    }

    #[test]
    fn face_box_clips_edge_straddling_bounds_for_center_and_area() {
        // Half off the right edge: raw x=0.90, w=0.20 -> clipped [0.90, 1.00], w=0.10, center=0.95.
        let edge = FaceBox { x: 0.90, y: -0.05, w: 0.20, h: 0.25, score: 0.9 };
        assert!(edge.is_valid());
        assert!(approx(edge.center()[0], 0.95, 1e-6));
        assert!(approx(edge.center()[1], 0.10, 1e-6));
        assert!(approx(edge.area(), 0.10 * 0.20, 1e-6));

        // Sliver almost completely offscreen (clipped width 0.002 <= 0.005) is rejected.
        let sliver = FaceBox { x: 0.998, y: 0.20, w: 0.10, h: 0.20, score: 0.9 };
        assert!(!sliver.is_valid());
        assert_eq!(sliver.area(), 0.0);
    }

    #[cfg(any(not(target_os = "macos"), feature = "onnx-matte"))]
    #[test]
    fn decode_outputs_rejects_exp_overflow_nan_and_normalizes_letterboxed_16_9_coords() {
        use tract_onnx::prelude::*;
        let mut cls8 = vec![0.0f32; 40 * 40];
        let mut obj8 = vec![0.0f32; 40 * 40];
        let mut bbox8 = vec![0.0f32; 40 * 40 * 4];
        // Valid face centered at letterbox pixel (160, 90) inside 320x180 active area of 320x320 grid.
        // Cell (row=11, col=20): (20 + 0)*8 = 160, (11 + 0.25)*8 = 90.
        let ok_idx = 11 * 40 + 20;
        cls8[ok_idx] = 0.95;
        obj8[ok_idx] = 0.95;
        bbox8[ok_idx * 4] = 0.0;
        bbox8[ok_idx * 4 + 1] = 0.25;
        bbox8[ok_idx * 4 + 2] = 1.5; // exp(1.5)*8 ≈ 35.85
        bbox8[ok_idx * 4 + 3] = 1.5;
        // Overflow cell (exp(200) -> +Inf) must be dropped, not turned into [0, 1] box!
        let inf_idx = 5 * 40 + 5;
        cls8[inf_idx] = 0.95;
        obj8[inf_idx] = 0.95;
        bbox8[inf_idx * 4 + 2] = 200.0;
        bbox8[inf_idx * 4 + 3] = 200.0;
        // NaN score cell must be dropped!
        let nan_idx = 2 * 40 + 2;
        cls8[nan_idx] = f32::NAN;
        obj8[nan_idx] = 0.9;
        bbox8[nan_idx * 4 + 2] = 1.0;
        bbox8[nan_idx * 4 + 3] = 1.0;

        let out: Vec<TValue> = vec![
            tract_ndarray::Array3::from_shape_vec((1, 1600, 1), cls8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 400, 1]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 100, 1]).unwrap().into(),
            tract_ndarray::Array3::from_shape_vec((1, 1600, 1), obj8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 400, 1]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 100, 1]).unwrap().into(),
            tract_ndarray::Array3::from_shape_vec((1, 1600, 4), bbox8).unwrap().into_tensor().into(),
            Tensor::zero::<f32>(&[1, 400, 4]).unwrap().into(),
            Tensor::zero::<f32>(&[1, 100, 4]).unwrap().into(),
        ];
        let decoded = onnx::decode_outputs_in(&out, 320, 320, 320, 180).expect("decode letterboxed");
        assert_eq!(decoded.len(), 1, "overflow and NaN boxes must be filtered: {decoded:?}");
        assert!(approx(decoded[0].center()[0], 0.5, 1e-4));
        assert!(approx(decoded[0].center()[1], 0.5, 1e-4));
        // Circular/square box in pixels (35.85 x 35.85) has normalized h = (16/9) * w in 16:9!
        assert!(approx(decoded[0].h / decoded[0].w, 320.0 / 180.0, 1e-3), "{:?}", decoded[0]);
    }
}
