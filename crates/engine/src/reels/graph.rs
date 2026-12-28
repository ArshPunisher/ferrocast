//! Pure FFmpeg filter-graph and argument builder for [`ReelDoc`].
//!
//! Produces deterministic `-filter_complex` graphs and strict file-only FFmpeg input arguments
//! (`-protocol_whitelist file` + explicit `-f <demuxer>`). Performs no disk I/O and invokes no shell.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::ass::FontKey;
use super::doc::{
    AudioItem, Back, Canvas, Ease, Key, MAX_REEL, MediaKind, Ms, Overlay, PaneFrom, Rect, ReelDoc, TransitionKind, Zoom,
};
use crate::EngineError;
use crate::clips::{filter_text, input_args};

/// Checked container/demuxer format for a resolved input file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    Video,
    Png,
    Webp,
    Apng,
    Jpeg,
    Ogg,
    Wav,
    Mp3,
    Flac,
    Aac,
    M4a,
    Webm,
}

impl InputFormat {
    /// Infers an [`InputFormat`] from a file path's extension when a caller has not supplied one
    /// from magic-byte inspection.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "mp4" | "mov" | "mkv" => Some(Self::Video),
            "png" => Some(Self::Png),
            "webp" => Some(Self::Webp),
            "apng" => Some(Self::Apng),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "ogg" | "opus" => Some(Self::Ogg),
            "wav" => Some(Self::Wav),
            "mp3" => Some(Self::Mp3),
            "flac" => Some(Self::Flac),
            "aac" => Some(Self::Aac),
            "m4a" => Some(Self::M4a),
            "webm" => Some(Self::Webm),
            _ => None,
        }
    }

    fn is_still_image(self) -> bool {
        matches!(self, Self::Png | Self::Webp | Self::Jpeg)
    }

    fn demuxer(self) -> &'static str {
        match self {
            Self::Video => "mov",
            Self::Png => "png_pipe",
            Self::Webp => "webp_pipe",
            Self::Apng => "apng",
            Self::Jpeg => "jpeg_pipe",
            Self::Ogg => "ogg",
            Self::Wav => "wav",
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
            Self::Aac => "aac",
            Self::M4a => "mov",
            Self::Webm => "matroska",
        }
    }
}

/// Probed properties and safe local path for one entry in `doc.media`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMedia {
    pub path: PathBuf,
    pub format: InputFormat,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    pub start_s: f64,
}

/// Resolved font family name and optional font binary path for a [`FontRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFont {
    pub family: String,
    pub path: Option<PathBuf>,
}

/// All external assets resolved by the caller for a [`ReelDoc`].
#[derive(Debug, Clone, Default)]
pub struct ResolvedInputs {
    pub media: BTreeMap<String, ResolvedMedia>,
    /// Keyed by `(kind_tag, ref_name)` where `0 = Clip, 1 = Import, 2 = Pack`.
    pub luts: BTreeMap<(u8, String), PathBuf>,
    pub fonts: BTreeMap<FontKey, ResolvedFont>,
}

impl ResolvedInputs {
    pub fn lut_key(kind: MediaKind, name: &str) -> (u8, String) {
        let tag = match kind {
            MediaKind::Clip => 0,
            MediaKind::Import => 1,
            MediaKind::Pack => 2,
        };
        (tag, name.to_string())
    }
}

/// Plain relative filenames generated inside the private FFmpeg working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphAssets {
    pub ass_file: Option<String>,
    pub fonts_dir: Option<String>,
    pub segment_luts: BTreeMap<usize, String>,
}

/// Output resolution, frame rate, and graph mode options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphOptions {
    /// Target output height (`1920`, `1280`, or `None` to keep `canvas.h`).
    pub height: Option<u32>,
    /// Target output fps (`30`, `60`, or `None` to keep `canvas.fps`).
    pub fps: Option<u32>,
    /// Omit audio filter chains when rendering a single preview frame.
    pub video_only: bool,
}

/// Video encoder backend selected for MP4 export.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    VideoToolbox,
    Libx264,
}

/// Output of [`build_graph`]: ordered FFmpeg inputs, filter graph text, output pad names, and total duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltGraph {
    pub input_groups: Vec<Vec<OsString>>,
    pub filter_complex: String,
    pub video_pad: String,
    pub audio_pad: Option<String>,
    pub out_w: u32,
    pub out_h: u32,
    pub out_fps: u32,
    pub total_ms: Ms,
}

fn missing_input(id: &str) -> EngineError {
    EngineError::Refused {
        status: 422,
        code: "missing_media",
        message: format!("A file used by this reel (\"{id}\") isn't available."),
        hint: "Check all clips, images, and sounds in the reel still exist.".to_string(),
        retry_after: None,
    }
}

fn bad_media_kind(id: &str, expected: &str) -> EngineError {
    EngineError::Refused {
        status: 422,
        code: "bad_media_kind",
        message: format!("\"{id}\" does not have {expected}."),
        hint: "Pick a file that has that stream.".to_string(),
        retry_after: None,
    }
}

/// The most pixels a side an overlay or a pane is drawn at. A full picture zoomed four times on a
/// 1080x1920 canvas fits; what doesn't would take gigabytes of memory a frame.
const MAX_DRAWN: u32 = 8_192;

fn check_drawn(w: u32, h: u32) -> Result<(), EngineError> {
    if w <= MAX_DRAWN && h <= MAX_DRAWN {
        return Ok(());
    }
    Err(refused("too_big_to_draw", "Something in this reel is too big to draw.", "Make it smaller."))
}

fn refused(code: &'static str, message: &str, hint: &str) -> EngineError {
    EngineError::Refused { status: 422, code, message: message.into(), hint: hint.into(), retry_after: None }
}

/// A part of the main line, or its camera, is a video that reaches as far as where it starts.
fn check_video(m: &ResolvedMedia, from_ms: Option<u64>) -> Result<(), EngineError> {
    if m.format.is_still_image() {
        return Err(refused("bad_media_kind", "A picture can't be a part of the reel.", "Add it over the video."));
    }
    if m.duration_ms > 0 && from_ms.is_some_and(|f| f >= m.duration_ms) {
        return Err(refused("past_the_end", "A part starts after its video ends.", "Trim that part again."));
    }
    Ok(())
}

fn secs(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

fn round_even(v: f64) -> u32 {
    ((v / 2.0).round() as u32).max(1) * 2
}

/// Computes even output `(width, height, fps)` from `canvas` and optional request overrides.
pub fn output_geometry(canvas: Canvas, req_height: Option<u32>, req_fps: Option<u32>) -> (u32, u32, u32) {
    let fps = req_fps.unwrap_or(canvas.fps).clamp(1, 120);
    let h = req_height.unwrap_or(canvas.h).clamp(16, 3840) & !1;
    if h == canvas.h {
        return ((canvas.w.clamp(16, 3840) + 1) & !1, h, fps);
    }
    let w = round_even(f64::from(canvas.w) * f64::from(h) / f64::from(canvas.h));
    if w <= 3840 {
        return (w.max(16), h, fps);
    }
    // A wide canvas stops at 3840 across: the height comes down with it, so nothing is stretched.
    (3840, round_even(3840.0 * f64::from(canvas.h) / f64::from(canvas.w)).clamp(16, 3840), fps)
}

/// The part of the crop that has the pane's shape, trimmed evenly, so a picture is never stretched
/// (the player's `paneSource`).
fn trim_to_shape(crop: Rect, src_w: u32, src_h: u32, dst: Rect) -> Rect {
    let (sw, sh) = (f64::from(src_w), f64::from(src_h));
    let (w, h, want) = (crop.w * sw, crop.h * sh, dst.w / dst.h);
    if w / h > want {
        let next = h * want / sw;
        Rect { x: crop.x + (crop.w - next) / 2.0, w: next, ..crop }
    } else {
        let next = w / want / sh;
        Rect { y: crop.y + (crop.h - next) / 2.0, h: next, ..crop }
    }
}

/// Converts normalized `[0, 1]` crop fractions into even source pixel `(w, h, x, y)`.
pub fn crop_pixels(crop: Rect, src_w: u32, src_h: u32) -> (u32, u32, u32, u32) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    let cw = round_even(crop.w * f64::from(src_w)).clamp(2, sw);
    let ch = round_even(crop.h * f64::from(src_h)).clamp(2, sh);
    let max_x = sw.saturating_sub(cw);
    let max_y = sh.saturating_sub(ch);
    let cx = (((crop.x * f64::from(src_w)).round() as u32) & !1).min(max_x);
    let cy = (((crop.y * f64::from(src_h)).round() as u32) & !1).min(max_y);
    (cw, ch, cx, cy)
}

/// Builds strict file-only FFmpeg input arguments for `media`, prefixed by `pre_input`.
pub fn strict_input_args(path: &Path, format: InputFormat, pre_input: &[&str]) -> Vec<OsString> {
    let mut a: Vec<OsString> = pre_input.iter().map(OsString::from).collect();
    if format == InputFormat::Video {
        a.extend(input_args(path));
    } else {
        a.push("-protocol_whitelist".into());
        a.push("file".into());
        a.push("-f".into());
        a.push(format.demuxer().into());
        if format == InputFormat::M4a {
            a.push("-enable_drefs".into());
            a.push("0".into());
        }
        a.push("-i".into());
        a.push(path.as_os_str().to_owned());
    }
    a
}

fn xfade_name(kind: TransitionKind) -> &'static str {
    match kind {
        TransitionKind::Fade => "fade",
        TransitionKind::FadeBlack => "fadeblack",
        TransitionKind::FadeWhite => "fadewhite",
        TransitionKind::SlideLeft => "slideleft",
        TransitionKind::SlideRight => "slideright",
        TransitionKind::SlideUp => "slideup",
        TransitionKind::SlideDown => "slidedown",
        TransitionKind::WipeLeft => "wipeleft",
        TransitionKind::WipeRight => "wiperight",
        TransitionKind::WipeUp => "wipeup",
        TransitionKind::WipeDown => "wipedown",
        TransitionKind::CircleOpen => "circleopen",
        TransitionKind::CircleClose => "circleclose",
        TransitionKind::ZoomIn => "zoomin",
        TransitionKind::Dissolve => "dissolve",
        TransitionKind::Pixelize => "pixelize",
        TransitionKind::Radial => "radial",
        TransitionKind::CircleCrop => "circlecrop",
        TransitionKind::RectCrop => "rectcrop",
        TransitionKind::SmoothLeft => "smoothleft",
        TransitionKind::SmoothRight => "smoothright",
        TransitionKind::SmoothUp => "smoothup",
        TransitionKind::SmoothDown => "smoothdown",
        TransitionKind::VertOpen => "vertopen",
        TransitionKind::VertClose => "vertclose",
        TransitionKind::HorzOpen => "horzopen",
        TransitionKind::HorzClose => "horzclose",
        TransitionKind::DiagTl => "diagtl",
        TransitionKind::DiagTr => "diagtr",
        TransitionKind::DiagBl => "diagbl",
        TransitionKind::DiagBr => "diagbr",
        TransitionKind::SliceLeft => "hlslice",
        TransitionKind::SliceRight => "hrslice",
        TransitionKind::SliceUp => "vuslice",
        TransitionKind::SliceDown => "vdslice",
        TransitionKind::FadeGrays => "fadegrays",
        TransitionKind::WipeTl => "wipetl",
        TransitionKind::WipeTr => "wipetr",
        TransitionKind::WipeBl => "wipebl",
        TransitionKind::WipeBr => "wipebr",
        TransitionKind::SqueezeH => "squeezeh",
        TransitionKind::SqueezeV => "squeezev",
        TransitionKind::FadeFast => "fadefast",
        TransitionKind::FadeSlow => "fadeslow",
    }
}

/// Chains `atempo` filters for any speed in `0.25..=4.0` so each stage stays within `[0.5, 2.0]`.
pub fn atempo_chain(speed: f64) -> Vec<String> {
    if (speed - 1.0).abs() < 1e-6 {
        return Vec::new();
    }
    let mut s = speed.clamp(0.25, 4.0);
    let mut filters = Vec::new();
    while s > 2.0 + 1e-6 {
        filters.push("atempo=2.0".to_string());
        s /= 2.0;
    }
    // atempo takes nothing under 0.5, however close.
    while s < 0.5 {
        filters.push("atempo=0.5".to_string());
        s /= 0.5;
    }
    filters.push(format!("atempo={:.6}", s.min(2.0)));
    filters
}

/// The terms added up as a balanced tree: FFmpeg 8 and newer refuse an expression nested as deep
/// as a long `a+b+c…` is.
fn sum(terms: &[String]) -> String {
    match terms {
        [one] => one.clone(),
        _ => {
            let (a, b) = terms.split_at(terms.len() / 2);
            format!("({}+{})", sum(a), sum(b))
        }
    }
}

fn ease_in_expr(ease: Ease, p: &str) -> String {
    match ease {
        Ease::Linear => p.to_string(),
        Ease::Out => format!("(1-pow(1-({p}),3))"),
        Ease::InOut => format!("(pow({p},2)*(3-2*({p})))"),
        Ease::Hold => "1".to_string(),
    }
}

fn ease_out_expr(ease: Ease, q: &str) -> String {
    match ease {
        Ease::Linear => format!("(1-({q}))"),
        Ease::Out => format!("pow(1-({q}),3)"),
        Ease::InOut => format!("(1-pow({q},2)*(3-2*({q})))"),
        Ease::Hold => "1".to_string(),
    }
}

fn zoom_expressions(zooms: &[Zoom]) -> Option<(String, String, String)> {
    let active: Vec<&Zoom> = zooms.iter().filter(|z| z.dur > 0 && z.scale > 1.0001).collect();
    if active.is_empty() {
        return None;
    }
    let mut z_terms = Vec::new();
    let mut cx_terms = Vec::new();
    let mut cy_terms = Vec::new();

    for z in active {
        let t0 = z.at as f64 / 1000.0;
        let dur_s = z.dur as f64 / 1000.0;
        let in_s = z.in_dur as f64 / 1000.0;
        let out_s = z.out_dur as f64 / 1000.0;
        let t1 = t0 + in_s;
        let t3 = t0 + dur_s;
        let t2 = (t3 - out_s).max(t1);

        let mut parts = Vec::new();
        if in_s > 0.0005 {
            let p = format!("clip((t-{t0:.4})/{in_s:.4},0,1)");
            parts.push(format!("gte(t,{t0:.4})*lt(t,{t1:.4})*{}", ease_in_expr(z.ease, &p)));
        }
        if t2 > t1 + 0.0005 {
            parts.push(format!("gte(t,{t1:.4})*lt(t,{t2:.4})"));
        }
        if out_s > 0.0005 {
            let q = format!("clip((t-{t2:.4})/{out_s:.4},0,1)");
            parts.push(format!("gte(t,{t2:.4})*lt(t,{t3:.4})*{}", ease_out_expr(z.ease, &q)));
        }
        if !parts.is_empty() {
            let w = parts.join("+");
            z_terms.push(format!("({:.4})*({w})", z.scale - 1.0));
        }
        if (z.cx - 0.5).abs() > 1e-4 {
            cx_terms.push(format!("gte(t,{t0:.4})*lt(t,{t3:.4})*({:.4})", z.cx - 0.5));
        }
        if (z.cy - 0.5).abs() > 1e-4 {
            cy_terms.push(format!("gte(t,{t0:.4})*lt(t,{t3:.4})*({:.4})", z.cy - 0.5));
        }
    }

    if z_terms.is_empty() {
        return None;
    }
    let z_expr = format!("1+{}", sum(&z_terms));
    let cx_expr = if cx_terms.is_empty() { "0.5".to_string() } else { format!("0.5+{}", sum(&cx_terms)) };
    let cy_expr = if cy_terms.is_empty() { "0.5".to_string() } else { format!("0.5+{}", sum(&cy_terms)) };
    Some((z_expr, cx_expr, cy_expr))
}

fn keyframe_expr(keys: &[Key], time_var: &str, extract: fn(&Key) -> f64, fallback: f64) -> String {
    if keys.is_empty() {
        return format!("{fallback:.4}");
    }
    if keys.len() == 1 {
        return format!("{:.4}", extract(&keys[0]));
    }
    let first_t = keys[0].at as f64 / 1000.0;
    let first_v = extract(&keys[0]);
    let last = &keys[keys.len() - 1];
    let last_t = last.at as f64 / 1000.0;
    let last_v = extract(last);

    let mut terms =
        vec![format!("lt({time_var},{first_t:.4})*{first_v:.4}"), format!("gte({time_var},{last_t:.4})*{last_v:.4}")];
    for pair in keys.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let ta = a.at as f64 / 1000.0;
        let tb = b.at as f64 / 1000.0;
        let span = tb - ta;
        if span <= 0.0001 {
            continue;
        }
        let va = extract(a);
        let vb = extract(b);
        let p = format!("clip(({time_var}-{ta:.4})/{span:.4},0,1)");
        // `Hold` stays where it is until the next key; a zoom that holds is there at once.
        let eased = if a.ease == Ease::Hold { "0".into() } else { ease_in_expr(a.ease, &p) };
        terms.push(format!("gte({time_var},{ta:.4})*lt({time_var},{tb:.4})*({va:.4}+({:.4})*{eased})", vb - va));
    }
    sum(&terms)
}

fn hex_to_0x(hex: &str) -> String {
    let clean = hex.strip_prefix('#').unwrap_or(hex);
    if clean.len() == 6 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("0x{clean}")
    } else {
        "0x000000".to_string()
    }
}

/// Builds a complete FFmpeg input list and `-filter_complex` graph for `doc`.
pub fn build_graph(
    doc: &ReelDoc,
    inputs: &ResolvedInputs,
    assets: &GraphAssets,
    options: GraphOptions,
) -> Result<BuiltGraph, EngineError> {
    let (out_w, out_h, out_fps) = output_geometry(doc.canvas, options.height, options.fps);
    let sx = f64::from(out_w) / f64::from(doc.canvas.w);
    let sy = f64::from(out_h) / f64::from(doc.canvas.h);
    let r_scale = (sx + sy) * 0.5;

    let mut input_groups: Vec<Vec<OsString>> = Vec::new();
    let mut stmts: Vec<String> = Vec::new();
    let mut seg_dur_secs: Vec<f64> = Vec::with_capacity(doc.main.len());

    for (si, seg) in doc.main.iter().enumerate() {
        let main_m = inputs.media.get(&seg.media).ok_or_else(|| missing_input(&seg.media))?;
        let raw_dur_ms = seg.end.saturating_sub(seg.start);
        let raw_dur_s = raw_dur_ms as f64 / 1000.0;
        let seg_dur_ms = seg.len_ms();
        let seg_dur_s = seg_dur_ms as f64 / 1000.0;
        seg_dur_secs.push(seg_dur_s);

        let main_pane_indices: Vec<usize> =
            seg.layout.panes.iter().enumerate().filter_map(|(k, p)| (p.from == PaneFrom::Main).then_some(k)).collect();
        let cam_pane_indices: Vec<usize> =
            seg.layout.panes.iter().enumerate().filter_map(|(k, p)| (p.from == PaneFrom::Cam).then_some(k)).collect();
        let cam_from_main = seg.cam.is_none() && seg.cam_area.is_some() && !cam_pane_indices.is_empty();
        let blur_back = matches!(seg.layout.back, Back::Blur);
        let need_main_v = blur_back || !main_pane_indices.is_empty() || cam_from_main;
        if need_main_v && (main_m.width == 0 || main_m.height == 0) {
            return Err(bad_media_kind(&seg.media, "a video picture"));
        }
        let gain = doc.part_gain(seg);
        let need_main_a = !options.video_only && main_m.has_audio && gain > 0.0;
        check_video(main_m, Some(seg.start))?;

        let main_idx = if need_main_v || need_main_a {
            let idx = input_groups.len();
            let ss = secs(seg.start);
            input_groups.push(strict_input_args(&main_m.path, main_m.format, &["-ss", &ss]));
            Some(idx)
        } else {
            None
        };

        let mut main_v_pads: Vec<String> = Vec::new();
        if need_main_v && let Some(idx) = main_idx {
            let n_copies = usize::from(blur_back)
                + main_pane_indices.len()
                + if cam_from_main { cam_pane_indices.len() } else { 0 };
            let speed_expr = if (seg.speed - 1.0).abs() < 1e-6 {
                "PTS-STARTPTS".to_string()
            } else {
                format!("(PTS-STARTPTS)/{:.6}", seg.speed)
            };
            let base = format!(
                "[{idx}:v]trim=0:{raw_dur_s:.6},setpts={speed_expr},fps={out_fps},setsar=1,\
                 scale=in_color_matrix=auto:out_color_matrix=bt709:out_range=tv,format=yuv420p,\
                 setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
            );
            if n_copies == 1 {
                let pad = format!("[s{si}_mv0]");
                stmts.push(format!("{base}{pad}"));
                main_v_pads.push(pad);
            } else {
                let pads: Vec<String> = (0..n_copies).map(|c| format!("[s{si}_mv{c}]")).collect();
                stmts.push(format!("{base},split={n_copies}{}", pads.join("")));
                main_v_pads = pads;
            }
        }

        let mut cam_v_pads: Vec<String> = Vec::new();
        let mut cam_timing: Option<(f64, f64, &ResolvedMedia)> = None;

        if !cam_pane_indices.is_empty()
            && let Some(cam) = &seg.cam
        {
            let cam_m = inputs.media.get(&cam.media).ok_or_else(|| missing_input(&cam.media))?;
            if cam_m.width == 0 || cam_m.height == 0 {
                return Err(bad_media_kind(&cam.media, "a video picture"));
            }
            // A camera that has ended shows the background (D15).
            check_video(cam_m, None)?;
            let cam_start_i = seg.start as i64 - cam.offset;
            let cam_end_i = seg.end as i64 - cam.offset;
            let ov_start = cam_start_i.max(0);
            let ov_end = cam_end_i.min(cam_m.duration_ms as i64);
            if ov_start < ov_end {
                let seek_ms = ov_start as u64;
                let ov_raw_ms = (ov_end - ov_start) as u64;
                let delay_ms = (ov_start - cam_start_i) as u64;
                let ov_raw_s = ov_raw_ms as f64 / 1000.0;
                let delay_s = delay_ms as f64 / 1000.0 / seg.speed;
                let dur_out_s = (ov_raw_ms as f64 / 1000.0 / seg.speed).min(seg_dur_s - delay_s);

                let idx = input_groups.len();
                let ss = secs(seek_ms);
                input_groups.push(strict_input_args(&cam_m.path, cam_m.format, &["-ss", &ss]));

                let speed_expr = if (seg.speed - 1.0).abs() < 1e-6 {
                    "PTS-STARTPTS".to_string()
                } else {
                    format!("(PTS-STARTPTS)/{:.6}", seg.speed)
                };
                let base = format!(
                    "[{idx}:v]trim=0:{ov_raw_s:.6},setpts={speed_expr},fps={out_fps},setsar=1,\
                     scale=in_color_matrix=auto:out_color_matrix=bt709:out_range=tv,format=yuv420p,\
                     setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv"
                );
                let n = cam_pane_indices.len();
                if n == 1 {
                    let pad = format!("[s{si}_cv0]");
                    stmts.push(format!("{base}{pad}"));
                    cam_v_pads.push(pad);
                } else {
                    let pads: Vec<String> = (0..n).map(|c| format!("[s{si}_cv{c}]")).collect();
                    stmts.push(format!("{base},split={n}{}", pads.join("")));
                    cam_v_pads = pads;
                }
                cam_timing = Some((delay_s, delay_s + dur_out_s, cam_m));
            }
        }

        // Background
        let mut mv_cursor = 0usize;
        let mut cv_cursor = 0usize;
        let bg_pad = format!("[s{si}_bg]");
        match &seg.layout.back {
            Back::Color { color } => {
                let c = hex_to_0x(color);
                stmts.push(format!(
                    "color=c={c}:s={out_w}x{out_h}:r={out_fps}:d={seg_dur_s:.6},\
                     format=rgb24,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,\
                     setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv,setsar=1{bg_pad}"
                ));
            }
            Back::Blur => {
                let src = &main_v_pads[mv_cursor];
                mv_cursor += 1;
                stmts.push(format!(
                    "{src}scale={out_w}:{out_h}:force_original_aspect_ratio=increase,\
                     crop={out_w}:{out_h},boxblur=20:2,setsar=1,format=yuv420p{bg_pad}"
                ));
            }
        }

        // Panes composited in order
        let mut cur_pad = bg_pad;
        for (k, pane) in seg.layout.panes.iter().enumerate() {
            let (src_pad, src_m, eff_crop, enable_bounds) = match pane.from {
                PaneFrom::Main => {
                    let p = main_v_pads[mv_cursor].clone();
                    mv_cursor += 1;
                    (p, main_m, pane.crop, None)
                }
                PaneFrom::Cam => {
                    if let Some((delay_s, end_s, cam_m)) = cam_timing {
                        let p = cam_v_pads[cv_cursor].clone();
                        cv_cursor += 1;
                        (p, cam_m, pane.crop, Some((delay_s, end_s)))
                    } else if let Some(area) = seg.cam_area
                        && seg.cam.is_none()
                    {
                        let p = main_v_pads[mv_cursor].clone();
                        mv_cursor += 1;
                        let mapped = Rect {
                            x: area.x + pane.crop.x * area.w,
                            y: area.y + pane.crop.y * area.h,
                            w: pane.crop.w * area.w,
                            h: pane.crop.h * area.h,
                        };
                        (p, main_m, mapped, None)
                    } else {
                        // Camera has no picture for this segment: background remains visible (D15).
                        continue;
                    }
                }
            };

            let (cw, ch, cx, cy) =
                crop_pixels(trim_to_shape(eff_crop, src_m.width, src_m.height, pane.dst), src_m.width, src_m.height);
            let dst_w = round_even(pane.dst.w * sx);
            let dst_h = round_even(pane.dst.h * sy);
            check_drawn(dst_w, dst_h)?;
            let dst_x = (pane.dst.x * sx).round() as i32;
            let dst_y = (pane.dst.y * sy).round() as i32;
            let radius = (pane.radius * r_scale).min(f64::from(dst_w.min(dst_h)) * 0.5);

            // A pixel's centre is half a pixel in: without this the straight edges come half clear.
            let inner = radius - 0.5;
            let mut pane_pad = format!("[s{si}_p{k}]");
            if radius >= 1.0 {
                let raw_pad = format!("[s{si}_pr{k}]");
                let mask_pad = format!("[s{si}_pm{k}]");
                stmts.push(format!(
                    "{src_pad}crop={cw}:{ch}:{cx}:{cy}:exact=1,scale={dst_w}:{dst_h},setsar=1,format=rgba{raw_pad}"
                ));
                stmts.push(format!(
                    "color=c=black:s={dst_w}x{dst_h}:r={out_fps}:d=0.1,format=gray,trim=end_frame=1,\
                     geq=lum='clip(255*(0.5+{radius:.2}-hypot(max(0,{inner:.2}-min(X,{dst_w}-1-X)),max(0,{inner:.2}-min(Y,{dst_h}-1-Y)))),0,255)',\
                     loop=-1:size=1:start=0,setpts=N/{out_fps}/TB{mask_pad}"
                ));
                let merged_pad = if enable_bounds.is_some() { format!("[s{si}_pa{k}]") } else { pane_pad.clone() };
                stmts.push(format!("{raw_pad}{mask_pad}alphamerge=shortest=1{merged_pad}"));
                if let Some((delay_s, _)) = enable_bounds
                    && delay_s > 0.0005
                {
                    stmts.push(format!("{merged_pad}setpts=PTS-STARTPTS+{delay_s:.6}/TB{pane_pad}"));
                } else {
                    pane_pad = merged_pad;
                }
            } else {
                let delay_suffix = match enable_bounds {
                    Some((delay_s, _)) if delay_s > 0.0005 => format!(",setpts=PTS-STARTPTS+{delay_s:.6}/TB"),
                    _ => String::new(),
                };
                stmts.push(format!(
                    "{src_pad}crop={cw}:{ch}:{cx}:{cy}:exact=1,scale={dst_w}:{dst_h},setsar=1{delay_suffix}{pane_pad}"
                ));
            }

            let next_pad = format!("[s{si}_comp{k}]");
            let enable_opt = match enable_bounds {
                Some((delay_s, end_s)) => format!(":enable='gte(t,{delay_s:.6})*lt(t,{end_s:.6})'"),
                None => String::new(),
            };
            stmts.push(format!("{cur_pad}{pane_pad}overlay=x={dst_x}:y={dst_y}:eof_action=pass{enable_opt}{next_pad}"));
            cur_pad = next_pad;
        }

        // Zooms
        if let Some((z_expr, cx_expr, cy_expr)) = zoom_expressions(&seg.zooms) {
            let zoomed_pad = format!("[s{si}_zoom]");
            stmts.push(format!(
                "{cur_pad}scale=w='trunc({out_w}*({z_expr})/2)*2':h='trunc({out_h}*({z_expr})/2)*2':eval=frame,\
                 crop=w={out_w}:h={out_h}:x='(trunc({out_w}*({z_expr})/2)*2-{out_w})*({cx_expr})':y='(trunc({out_h}*({z_expr})/2)*2-{out_h})*({cy_expr})'{zoomed_pad}"
            ));
            cur_pad = zoomed_pad;
        }

        // Colour LUT
        if let Some(lut_name) = assets.segment_luts.get(&si) {
            let lut_pad = format!("[s{si}_lut]");
            stmts.push(format!(
                "{cur_pad}scale=in_color_matrix=auto:out_color_matrix=bt709:out_range=full,\
                 format=gbrp,lut3d=file={}:interp=trilinear,\
                 scale=in_color_matrix=bt709:in_range=full:out_color_matrix=bt709:out_range=tv,format=yuv420p{lut_pad}",
                filter_text(lut_name)
            ));
            cur_pad = lut_pad;
        }

        // Normalize timebase, fps, format, and exact segment duration
        stmts.push(format!(
            "{cur_pad}fps={out_fps},settb=1/90000,setsar=1,format=yuv420p,\
             tpad=stop_mode=clone:stop_duration={seg_dur_s:.6},trim=0:{seg_dur_s:.6},setpts=PTS-STARTPTS[sv{si}]"
        ));

        // Segment Audio
        if !options.video_only {
            if need_main_a && let Some(idx) = main_idx {
                let mut chain = format!(
                    "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
                     aresample=async=1:first_pts=0,atrim=0:{raw_dur_s:.6},asetpts=PTS-STARTPTS"
                );
                for tempo in atempo_chain(seg.speed) {
                    let _ = write!(chain, ",{tempo}");
                }
                let _ = write!(chain, ",apad,atrim=0:{seg_dur_s:.6},asetpts=PTS-STARTPTS");
                if (gain - 1.0).abs() > 0.0001 {
                    let _ = write!(chain, ",volume={gain:.4}");
                }
                let _ = write!(chain, "[sa{si}]");
                stmts.push(chain);
            } else {
                stmts.push(format!(
                    "anullsrc=r=48000:cl=stereo,atrim=0:{seg_dur_s:.6},\
                     aformat=sample_fmts=fltp:channel_layouts=stereo,asetpts=PTS-STARTPTS[sa{si}]"
                ));
            }
        }
    }

    // Join main segments into runs connected by xfade/acrossfade, then concat across hard cuts.
    let mut run_v: Vec<String> = Vec::new();
    let mut run_a: Vec<String> = Vec::new();
    let mut cur_v = "[sv0]".to_string();
    let mut cur_a = "[sa0]".to_string();
    let mut acc_dur = seg_dur_secs[0];

    for (si, seg) in doc.main.iter().enumerate().skip(1) {
        if let Some(tr) = &seg.transition {
            let fade_s = tr.dur as f64 / 1000.0;
            let offset_s = (acc_dur - fade_s).max(0.0);
            let xv = format!("[xv{si}]");
            stmts.push(format!(
                "{cur_v}[sv{si}]xfade=transition={}:duration={fade_s:.6}:offset={offset_s:.6}{xv}",
                xfade_name(tr.kind)
            ));
            cur_v = xv;
            if !options.video_only {
                let xa = format!("[xa{si}]");
                stmts.push(format!("{cur_a}[sa{si}]acrossfade=d={fade_s:.6}:c1=tri:c2=tri{xa}"));
                cur_a = xa;
            }
            acc_dur += seg_dur_secs[si] - fade_s;
        } else {
            run_v.push(cur_v);
            run_a.push(cur_a);
            cur_v = format!("[sv{si}]");
            cur_a = format!("[sa{si}]");
            acc_dur = seg_dur_secs[si];
        }
    }
    run_v.push(cur_v);
    run_a.push(cur_a);

    let (mut v_cur, main_a_pad) = if run_v.len() == 1 {
        (run_v[0].clone(), (!options.video_only).then(|| run_a[0].clone()))
    } else if options.video_only {
        let inputs_str = run_v.join("");
        stmts.push(format!("{inputs_str}concat=n={}:v=1:a=0[main_v]", run_v.len()));
        ("[main_v]".to_string(), None)
    } else {
        let mut inputs_str = String::new();
        for (v, a) in run_v.iter().zip(&run_a) {
            inputs_str.push_str(v);
            inputs_str.push_str(a);
        }
        stmts.push(format!("{inputs_str}concat=n={}:v=1:a=1[main_v][main_a]", run_v.len()));
        ("[main_v]".to_string(), Some("[main_a]".to_string()))
    };

    if doc.video_hidden() {
        stmts.push(format!("{v_cur}drawbox=x=0:y=0:w=iw:h=ih:color=black:t=fill[v_black]"));
        v_cur = "[v_black]".to_string();
    }

    let (_, total_ms) = doc.layout_main();
    let total_s = total_ms as f64 / 1000.0;

    // Overlays sorted stably by lane ascending
    let mut overlays: Vec<&Overlay> = doc.overlays.iter().filter(|o| o.dur > 0 && o.at < total_ms).collect();
    overlays.sort_by_key(|o| o.lane);

    for (oi, ov) in overlays.into_iter().enumerate() {
        let ov_m = inputs.media.get(&ov.media).ok_or_else(|| missing_input(&ov.media))?;
        if ov_m.width == 0 || ov_m.height == 0 {
            return Err(bad_media_kind(&ov.media, "a picture or video"));
        }
        let eff_dur_ms = ov.dur.min(total_ms - ov.at);
        let eff_dur_s = eff_dur_ms as f64 / 1000.0;
        let at_s = ov.at as f64 / 1000.0;
        let end_s = (ov.at + eff_dur_ms) as f64 / 1000.0;

        let idx = input_groups.len();
        let (loop_pre, start_filter) = if ov.sprite.is_some() || ov_m.format.is_still_image() {
            (
                Vec::new(),
                // Pictures come with a 1/25 s clock, which can't hold 30 or 60 frames a second.
                format!(
                    "loop=-1:size=1:start=0,settb=1/90000,setpts=N/{out_fps}/TB,trim=0:{eff_dur_s:.6},\
                     setpts=PTS-STARTPTS"
                ),
            )
        } else {
            (vec!["-stream_loop", "-1"], format!("fps={out_fps},trim=0:{eff_dur_s:.6},setpts=PTS-STARTPTS"))
        };
        input_groups.push(strict_input_args(&ov_m.path, ov_m.format, &loop_pre));

        let mut chain = format!("[{idx}:v]{start_filter}");
        if let Some(sp) = &ov.sprite {
            let cols = u32::from(sp.cols.max(1));
            let frames = u32::from(sp.frames.max(1));
            let rows = frames.div_ceil(cols).max(1);
            let cell_w = ov_m.width / cols;
            let cell_h = ov_m.height / rows;
            if cell_w == 0 || cell_h == 0 {
                return Err(refused("bad_sticker", "That sticker can't be played.", "Pick another one."));
            }
            let fi = format!("mod(floor(t*{:.4}+0.0001),{frames})", sp.fps);
            let _ = write!(
                chain,
                ",crop=w={cell_w}:h={cell_h}:x='mod({fi},{cols})*{cell_w}':y='floor({fi}/{cols})*{cell_h}':exact=1"
            );
        }
        chain.push_str(",format=rgba");

        let base_w = ov.w * sx;
        let base_h = ov.h * sy;
        let scale_varies = ov.keys.len() >= 2 && ov.keys.windows(2).any(|w| (w[0].scale - w[1].scale).abs() > 1e-4);
        let max_scale = ov.keys.iter().map(|k| k.scale).fold(ov.place.scale, f64::max).max(0.01);
        let rot_varies = ov.keys.len() >= 2 && ov.keys.windows(2).any(|w| (w[0].rotation - w[1].rotation).abs() > 1e-4);
        let has_rot = rot_varies || ov.keys.iter().any(|k| k.rotation.abs() > 1e-4) || ov.place.rotation.abs() > 1e-4;

        check_drawn((base_w * max_scale).round() as u32, (base_h * max_scale).round() as u32)?;
        // A size that changes is drawn once at its biggest and brought down frame by frame at the
        // very end: `rotate` (and FFmpeg 8 on) can't take pictures whose size changes under it.
        let const_scale = if scale_varies { max_scale } else { ov.keys.first().map_or(ov.place.scale, |k| k.scale) };
        let sw = (base_w * const_scale).round().max(2.0);
        let sh = (base_h * const_scale).round().max(2.0);
        let _ = write!(chain, ",scale={sw}:{sh}");

        let (half_w, half_h) = if has_rot {
            let box_side = ((base_w * max_scale).hypot(base_h * max_scale).ceil() as u32 + 4).max(4);
            let box_even = (box_side + 1) & !1;
            let rot_expr = keyframe_expr(&ov.keys, "t", |k| k.rotation, ov.place.rotation);
            let _ = write!(chain, ",rotate=a='({rot_expr})*PI/180':ow={box_even}:oh={box_even}:c=black@0");
            (f64::from(box_even) * 0.5, f64::from(box_even) * 0.5)
        } else {
            (sw * 0.5, sh * 0.5)
        };
        let (half_w, half_h) = if scale_varies {
            ("overlay_w/2".to_string(), "overlay_h/2".to_string())
        } else {
            (format!("{half_w:.2}"), format!("{half_h:.2}"))
        };

        if ov.opacity < 99.99 {
            let _ = write!(chain, ",colorchannelmixer=aa={:.4}", (ov.opacity / 100.0).clamp(0.0, 1.0));
        }
        if ov.fade_in > 0 {
            let d = ov.fade_in.min(eff_dur_ms) as f64 / 1000.0;
            let _ = write!(chain, ",fade=t=in:st=0:d={d:.4}:alpha=1");
        }
        // Timed from the item's own end, as the player does, even when the reel ends first.
        let out_at = ov.dur.saturating_sub(ov.fade_out);
        if ov.fade_out > 0 && out_at < eff_dur_ms {
            let (st, d) = (out_at as f64 / 1000.0, ov.fade_out as f64 / 1000.0);
            let _ = write!(chain, ",fade=t=out:st={st:.4}:d={d:.4}:alpha=1");
        }

        if scale_varies {
            let s_expr = keyframe_expr(&ov.keys, "t", |k| k.scale, ov.place.scale);
            let _ = write!(
                chain,
                ",scale=w='max(2,round(iw*({s_expr})/{max_scale:.4}))':h='max(2,round(ih*({s_expr})/{max_scale:.4}))':eval=frame"
            );
        }

        let ov_pad = format!("[ov{oi}]");
        let _ = write!(chain, ",setpts=PTS-STARTPTS+{at_s:.6}/TB{ov_pad}");
        stmts.push(chain);

        let t_local = format!("(t-{at_s:.6})");
        let x_expr = if ov.keys.is_empty() {
            format!("{:.2}", ov.place.x * sx)
        } else {
            let raw_x = keyframe_expr(&ov.keys, &t_local, |k| k.x, ov.place.x);
            if (sx - 1.0).abs() < 1e-6 { raw_x } else { format!("({raw_x})*{sx:.6}") }
        };
        let y_expr = if ov.keys.is_empty() {
            format!("{:.2}", ov.place.y * sy)
        } else {
            let raw_y = keyframe_expr(&ov.keys, &t_local, |k| k.y, ov.place.y);
            if (sy - 1.0).abs() < 1e-6 { raw_y } else { format!("({raw_y})*{sy:.6}") }
        };

        let next_v = format!("[v_ov{oi}]");
        stmts.push(format!(
            "{v_cur}{ov_pad}overlay=x='({x_expr})-{half_w}':y='({y_expr})-{half_h}':eof_action=pass:enable='gte(t,{at_s:.6})*lt(t,{end_s:.6})'{next_v}"
        ));
        v_cur = next_v;
    }

    // ASS subtitles & captions
    if let Some(ass_file) = &assets.ass_file {
        let fonts_opt = assets.fonts_dir.as_ref().map(|d| format!(":fontsdir={}", filter_text(d))).unwrap_or_default();
        stmts.push(format!(
            "{v_cur}format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv,\
             ass=filename={}{fonts_opt}[v_sub]",
            filter_text(ass_file)
        ));
        v_cur = "[v_sub]".to_string();
    }

    let video_pad = "[v_out]".to_string();
    if options.video_only {
        stmts.push(format!(
            "{v_cur}format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv,\
             scale=in_color_matrix=bt709:in_range=tv,format=rgb24{video_pad}"
        ));
    } else {
        stmts.push(format!(
            "{v_cur}format=yuv420p,setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv{video_pad}"
        ));
    }

    // Extra audio items + ducking under speech + EBU R128 loudness
    let audio_pad = if let Some(speech_pad) = main_a_pad {
        let mut unducked: Vec<String> = Vec::new();
        let mut ducked: Vec<String> = Vec::new();
        // The stream's sound that was taken out of its parts: speech, like theirs (D28).
        let mut voices: Vec<String> = Vec::new();

        for (ai, item) in doc.audio.iter().enumerate() {
            let gain = doc.item_gain(item);
            if item.dur == 0 || item.at >= total_ms || gain <= 0.0 {
                continue;
            }
            let am = inputs.media.get(&item.media).ok_or_else(|| missing_input(&item.media))?;
            if !am.has_audio {
                return Err(bad_media_kind(&item.media, "audio"));
            }
            // Looping from past the end would never find a sample.
            if am.duration_ms > 0 && item.start >= am.duration_ms {
                return Err(refused("past_the_end", "A sound starts after its file ends.", "Trim it again."));
            }
            let eff_dur_ms = item.dur.min(total_ms - item.at);
            let eff_dur_s = eff_dur_ms as f64 / 1000.0;
            let mut chain = build_audio_source(ai, item, am, eff_dur_ms, eff_dur_s, &mut input_groups, &mut stmts);
            if (gain - 1.0).abs() > 0.0001 {
                let _ = write!(chain, ",volume={gain:.4}");
            }
            if item.fade_in > 0 {
                let d = item.fade_in.min(eff_dur_ms) as f64 / 1000.0;
                let _ = write!(chain, ",afade=t=in:st=0:d={d:.4}");
            }
            let out_at = item.dur.saturating_sub(item.fade_out);
            if item.fade_out > 0 && out_at < eff_dur_ms {
                let (st, d) = (out_at as f64 / 1000.0, item.fade_out as f64 / 1000.0);
                let _ = write!(chain, ",afade=t=out:st={st:.4}:d={d:.4}");
            }
            if item.at > 0 {
                // `adelay` emits NOPTS on leading silence frames; `first_pts=0` restores monotonic PTS before `atrim`.
                let _ = write!(chain, ",adelay=delays={}:all=1,aresample=48000:first_pts=0", item.at);
            }
            let apad = format!("[au{ai}]");
            let _ = write!(chain, ",apad,atrim=0:{total_s:.6},asetpts=PTS-STARTPTS{apad}");
            stmts.push(chain);

            if item.voice {
                voices.push(apad);
            } else if item.duck {
                ducked.push(apad);
            } else {
                unducked.push(apad);
            }
        }

        let speech_pad = if voices.is_empty() {
            speech_pad
        } else {
            stmts.push(format!(
                "{speech_pad}{}amix=inputs={}:duration=first:normalize=0[a_speech]",
                voices.join(""),
                1 + voices.len()
            ));
            "[a_speech]".to_string()
        };

        let mixed = if ducked.is_empty() && unducked.is_empty() {
            speech_pad
        } else if ducked.is_empty() {
            let count = 1 + unducked.len();
            stmts.push(format!(
                "{speech_pad}{}amix=inputs={count}:duration=first:normalize=0[a_mix]",
                unducked.join("")
            ));
            "[a_mix]".to_string()
        } else {
            let duck_bus = if ducked.len() == 1 {
                ducked[0].clone()
            } else {
                stmts.push(format!(
                    "{}amix=inputs={}:duration=first:normalize=0[a_duck_bus]",
                    ducked.join(""),
                    ducked.len()
                ));
                "[a_duck_bus]".to_string()
            };
            stmts.push(format!("{speech_pad}asplit=2[a_sp_mix][a_sp_sc]"));
            stmts.push(format!(
                "{duck_bus}[a_sp_sc]sidechaincompress=threshold=0.02:ratio=6:attack=20:release=300:makeup=1[a_ducked]"
            ));
            let count = 2 + unducked.len();
            stmts.push(format!(
                "[a_sp_mix][a_ducked]{}amix=inputs={count}:duration=first:normalize=0[a_mix]",
                unducked.join("")
            ));
            "[a_mix]".to_string()
        };

        let out_a = if doc.loudness {
            stmts.push(format!("{mixed}loudnorm=I=-14:TP=-1.5:LRA=11,aresample=48000[a_out]"));
            "[a_out]".to_string()
        } else {
            mixed
        };
        Some(out_a)
    } else {
        None
    };

    Ok(BuiltGraph {
        input_groups,
        filter_complex: stmts.join(";"),
        video_pad,
        audio_pad,
        out_w,
        out_h,
        out_fps,
        total_ms,
    })
}

/// Builds input group(s) and normalized 48 kHz stereo filter chain up to duration trimming
/// for an audio item, keeping `start` (`in`) as the loop anchor and advancing by `loop_offset`.
fn build_audio_source(
    ai: usize,
    item: &AudioItem,
    am: &ResolvedMedia,
    eff_dur_ms: Ms,
    eff_dur_s: f64,
    input_groups: &mut Vec<Vec<OsString>>,
    stmts: &mut Vec<String>,
) -> String {
    let push_seek = |start_ms: Ms, stream_loop: bool, groups: &mut Vec<Vec<OsString>>| -> usize {
        let idx = groups.len();
        let ss = secs(start_ms);
        let mut pre: Vec<&str> = Vec::new();
        if stream_loop {
            pre.extend(["-stream_loop", "-1"]);
        }
        if start_ms > 0 {
            pre.extend(["-ss", &ss]);
        }
        groups.push(strict_input_args(&am.path, am.format, &pre));
        idx
    };

    if !item.repeat {
        let idx = push_seek(item.start, false, input_groups);
        // A recording's sound can start late or have holes: kept in time, as in the parts.
        let in_time = if am.format == InputFormat::Video { "aresample=async=1:first_pts=0," } else { "" };
        let used_s = eff_dur_s * item.speed;
        let mut chain = format!(
            "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             {in_time}atrim=0:{used_s:.6},asetpts=PTS-STARTPTS"
        );
        let tempo = atempo_chain(item.speed);
        for t in &tempo {
            let _ = write!(chain, ",{t}");
        }
        if !tempo.is_empty() {
            let _ = write!(chain, ",apad,atrim=0:{eff_dur_s:.6},asetpts=PTS-STARTPTS");
        }
        return chain;
    }

    if am.duration_ms == 0 {
        let start_ms = item.start.saturating_add_signed(item.loop_offset);
        let idx = push_seek(start_ms, true, input_groups);
        return format!(
            "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             atrim=0:{eff_dur_s:.6},asetpts=PTS-STARTPTS"
        );
    }

    let span_ms = am.duration_ms.saturating_sub(item.start).max(1);
    let phase_ms = item.loop_offset.rem_euclid(i64::try_from(span_ms).unwrap_or(i64::MAX)).unsigned_abs();
    let phase_end_ms = phase_ms.saturating_add(eff_dur_ms);

    // Long tracks (> MAX_REEL) avoid buffering the full loop in aloop.
    if span_ms > MAX_REEL && eff_dur_ms <= span_ms {
        if phase_end_ms <= span_ms {
            let idx = push_seek(item.start.saturating_add(phase_ms), false, input_groups);
            return format!(
                "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
                 atrim=0:{eff_dur_s:.6},asetpts=PTS-STARTPTS"
            );
        }
        let first_ms = span_ms - phase_ms;
        let rem_ms = eff_dur_ms - first_ms;
        let idx0 = push_seek(item.start.saturating_add(phase_ms), false, input_groups);
        let idx1 = push_seek(item.start, false, input_groups);
        let first_s = first_ms as f64 / 1000.0;
        let rem_s = rem_ms as f64 / 1000.0;
        stmts.push(format!(
            "[{idx0}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             atrim=0:{first_s:.6},asetpts=PTS-STARTPTS[au{ai}_h0]"
        ));
        stmts.push(format!(
            "[{idx1}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             atrim=0:{rem_s:.6},asetpts=PTS-STARTPTS[au{ai}_h1]"
        ));
        return format!("[au{ai}_h0][au{ai}_h1]concat=n=2:v=0:a=1");
    }

    // Bounded loops: seek once to `item.start` so all split pieces share sample-exact alignment.
    let idx = push_seek(item.start, false, input_groups);
    let phase_s = phase_ms as f64 / 1000.0;
    let phase_end_s = phase_end_ms as f64 / 1000.0;
    if phase_end_ms.saturating_add(100) <= span_ms {
        format!(
            "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             asetpts=PTS-STARTPTS,atrim={phase_s:.6}:{phase_end_s:.6},asetpts=PTS-STARTPTS"
        )
    } else {
        let loop_samples = span_ms.saturating_mul(48).saturating_add(48_000);
        format!(
            "[{idx}:a]aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,\
             asetpts=PTS-STARTPTS,aloop=loop=-1:size={loop_samples},atrim={phase_s:.6}:{phase_end_s:.6},asetpts=PTS-STARTPTS"
        )
    }
}

/// Assembles full FFmpeg CLI arguments for exporting an MP4 to `part`.
pub fn build_export_args(built: &BuiltGraph, encoder: VideoEncoder, part: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-n".into()];
    for grp in &built.input_groups {
        args.extend(grp.iter().cloned());
    }
    args.push("-filter_complex".into());
    args.push(built.filter_complex.clone().into());
    args.push("-map".into());
    args.push(built.video_pad.clone().into());
    if let Some(a_pad) = &built.audio_pad {
        args.push("-map".into());
        args.push(a_pad.clone().into());
    }
    match encoder {
        VideoEncoder::VideoToolbox => {
            args.extend(["-c:v", "h264_videotoolbox", "-q:v", "65", "-pix_fmt", "yuv420p"].map(OsString::from));
        }
        VideoEncoder::Libx264 => {
            args.extend(
                ["-threads", "2", "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p"]
                    .map(OsString::from),
            );
        }
    }
    args.extend(
        [
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
            "-f",
            "mp4",
        ]
        .map(OsString::from),
    );
    args.push(part.as_os_str().to_owned());
    args
}

/// Assembles FFmpeg CLI arguments for rendering one PNG frame at `at_ms` to `stdout`.
pub fn build_frame_args(built: &BuiltGraph, at_ms: Ms) -> Vec<OsString> {
    let frame_ms = 1000 / u64::from(built.out_fps.max(1));
    let safe_at = at_ms.min(built.total_ms.saturating_sub(frame_ms.max(1)));
    let mut args: Vec<OsString> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-nostdin".into()];
    for grp in &built.input_groups {
        args.extend(grp.iter().cloned());
    }
    args.push("-filter_complex".into());
    args.push(built.filter_complex.clone().into());
    args.push("-map".into());
    args.push(built.video_pad.clone().into());
    args.extend(
        ["-ss", &secs(safe_at), "-frames:v", "1", "-c:v", "png", "-f", "image2pipe", "pipe:1"].map(OsString::from),
    );
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_of_another_shape_is_trimmed_not_stretched() {
        let whole = Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
        let tall = trim_to_shape(whole, 1920, 1080, Rect { x: 0.0, y: 0.0, w: 1080.0, h: 1920.0 });
        assert_eq!(crop_pixels(tall, 1920, 1080), (608, 1080, 656, 0));
        let wide = trim_to_shape(whole, 1080, 1080, Rect { x: 0.0, y: 0.0, w: 1080.0, h: 540.0 });
        assert_eq!(crop_pixels(wide, 1080, 1080), (1080, 540, 0, 270));
        let same = trim_to_shape(whole, 1920, 1080, Rect { x: 5.0, y: 5.0, w: 1280.0, h: 720.0 });
        assert_eq!(crop_pixels(same, 1920, 1080), (1920, 1080, 0, 0));
    }

    #[test]
    fn a_held_key_waits_and_a_held_zoom_is_there_at_once() {
        let key = |at, x| Key { at, ease: Ease::Hold, x, y: 0.0, scale: 1.0, rotation: 0.0 };
        let e = keyframe_expr(&[key(0, 10.0), key(1000, 50.0)], "t", |k| k.x, 0.0);
        assert!(e.contains("(10.0000+(40.0000)*0)"), "{e}");
        assert_eq!(ease_in_expr(Ease::Hold, "p"), "1");
    }
}
