//! Ferrocast's own engine (docs/plan/ENGINE.md, Part 2). A GPU compositor on `wgpu` (Metal,
//! D3D12, Vulkan) that draws scenes as libobs does, checked against libobs pixel by pixel
//! (`ferrocast-studio`'s `engine_match` example); hardware encoders, FLV for streaming and
//! crash-safe MP4 recording (`video`, `audio`, `flv`, `mp4`, `pipeline`). libobs keeps doing the
//! rest until each part here takes its job over.

#[cfg(target_os = "macos")]
mod apple;
/// Cameras and microphones (macOS: AVFoundation).
#[cfg(target_os = "macos")]
pub use apple::camera;
/// Video and sound files (macOS: AVFoundation).
#[cfg(target_os = "macos")]
pub use apple::media;
/// Screen and window capture (macOS: ScreenCaptureKit).
#[cfg(target_os = "macos")]
pub use apple::screen;
#[cfg(target_os = "windows")]
mod win;
// Built for its tests elsewhere too (format picking, pacing, monitor matching).
#[cfg(any(target_os = "windows", test))]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
mod win_logic;
/// Cameras and microphones (Windows: DirectShow through FFmpeg, WASAPI).
#[cfg(target_os = "windows")]
pub use win::camera;
/// Video and sound files (Windows: through FFmpeg).
#[cfg(target_os = "windows")]
pub use win::media;
/// Screen and window capture (Windows: Desktop Duplication or GDI through FFmpeg).
#[cfg(target_os = "windows")]
pub use win::screen;
// Linux only: its Wayland screen sharing (portal.rs) needs zbus, a Linux-only dependency, so
// its tests run in the Linux CI job.
#[cfg(target_os = "linux")]
mod linux;
/// Cameras and microphones (Linux: Video4Linux and PulseAudio through FFmpeg).
#[cfg(target_os = "linux")]
pub use linux::camera;
/// Video and sound files (Linux: through FFmpeg).
#[cfg(target_os = "linux")]
pub use linux::media;
/// Screen capture (Linux: X11 through FFmpeg).
#[cfg(target_os = "linux")]
pub use linux::screen;
pub mod afx;
pub mod audio;
pub mod audio_thread;
pub mod camera_retry;
mod compose;
pub mod dcblock;
pub mod delay;
pub mod diagnostics_probe;
pub mod engine;
pub mod ffenc;
pub mod ffsrc;
pub mod flv;
pub mod fonts;
pub mod frame_stages;
pub mod level;
pub mod lut;
pub mod miss_window;
pub mod mix;
pub mod mkv;
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub mod monitor;
pub mod mp4;
pub mod notices;
pub mod obs;
pub mod pipeline;
pub mod preview;
pub mod rnnoise;
pub mod rt;
pub mod shaderfx;
mod sleep;
/// Sound in through cpal: microphones, and the computer's own sound (Windows).
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod sound_in;
pub mod sound_pump;
pub mod source;
pub mod sponsor;
mod transform;
pub mod video;

pub use compose::bt709_limited;
pub use compose::{Compositor, Drawn, PendingNv12, SHADER_TIME_WRAP_MS, shader_time_s};
pub use level::LoudnessReading;
pub use transform::{Affine, BOTTOM, Bounds, LEFT, Placement, RIGHT, TOP, cropped, draw_transform, output_scale};

/// Sleeps for `dur` with sub-millisecond timer granularity on Windows (a high-resolution waitable
/// timer instead of the 15.625 ms default `Sleep` tick) and `std::thread::sleep` elsewhere.
pub(crate) fn sleep_precise(dur: std::time::Duration) {
    #[cfg(target_os = "windows")]
    win::timer::sleep(dur);
    #[cfg(not(target_os = "windows"))]
    std::thread::sleep(dur);
}

/// Reads a file a collection names, safely: a plain file only (never a device or a pipe, which
/// could be read forever) and at most `max` bytes (more is an error saying so).
pub fn read_file(path: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("it isn't a file"));
    }
    let mut out = Vec::new();
    std::fs::File::open(path)?.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(std::io::Error::other(format!("it's bigger than {} MB", max / 1_000_000)));
    }
    Ok(out)
}

/// Why drawing or encoding failed.
#[derive(Debug, thiserror::Error)]
pub enum AvError {
    #[error("no graphics card could be used ({0})")]
    NoGpu(String),
    #[error("a picture is {0}x{1}: it must be 1 to 16384 pixels each way")]
    BadSize(u32, u32),
    #[error("a picture's pixels don't fill {0}x{1} (RGBA, 4 bytes each)")]
    BadPixels(u32, u32),
    #[error("the frame couldn't be read back from the graphics card ({0})")]
    Readback(String),
    #[error("{0}")]
    Encoder(String),
    #[error("{0}")]
    Source(String),
    #[error("picture {0} isn't on the graphics card (upload it first), or its size changed")]
    NotUploaded(u64),
}

/// How an item's picture is scaled: OBS's scale filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    /// OBS's "Disable": drawn directly, bilinear.
    #[default]
    Disable,
    Point,
    Bilinear,
    Bicubic,
    Lanczos,
    Area,
}

impl Filter {
    /// The downscale filters a stream can be sent with, by name (OBS's: bilinear, bicubic, lanczos,
    /// area); None for anything else.
    pub fn downscale_named(name: &str) -> Option<Self> {
        match name {
            "bilinear" => Some(Self::Bilinear),
            "bicubic" => Some(Self::Bicubic),
            "lanczos" => Some(Self::Lanczos),
            "area" => Some(Self::Area),
            _ => None,
        }
    }
}

impl Filter {
    /// From the names Ferrocast's API uses (`ferrocast_studio::SCALE_FILTERS`).
    pub fn from_name(name: &str) -> Self {
        match name {
            "point" => Self::Point,
            "bilinear" => Self::Bilinear,
            "bicubic" => Self::Bicubic,
            "lanczos" => Self::Lanczos,
            "area" => Self::Area,
            _ => Self::Disable,
        }
    }
}

/// How an item mixes with what's under it: OBS's blend modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Blend {
    #[default]
    Normal,
    Additive,
    Subtract,
    Screen,
    Multiply,
    Lighten,
    Darken,
}

impl Blend {
    /// From the names Ferrocast's API uses (`ferrocast_studio::BLENDS`).
    pub fn from_name(name: &str) -> Self {
        match name {
            "additive" => Self::Additive,
            "subtract" => Self::Subtract,
            "screen" => Self::Screen,
            "multiply" => Self::Multiply,
            "lighten" => Self::Lighten,
            "darken" => Self::Darken,
            _ => Self::Normal,
        }
    }
}

/// A picture: RGBA rows in sRGB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Colours already multiplied by alpha: libobs's image files (multiplied as stored, in
    /// sRGB) and whatever libobs hands over drawn. Else straight, as a Color source's colour.
    pub premultiplied: bool,
}

/// Big pictures' pixel buffers kept for the next one (a 1440p clip frame is 15 MB, a fresh buffer
/// a frame was page faults and zero-filling every frame). Only Mac capture copies (and tests) use it.
#[cfg(any(target_os = "macos", test))]
struct PooledBuffer {
    buf: Vec<u8>,
    last_used_seq: u64,
    last_used_at: std::time::Instant,
}

#[cfg(any(target_os = "macos", test))]
struct PixelPool {
    entries: Vec<PooledBuffer>,
    seq: u64,
    drops_since_req: u64,
}

#[cfg(any(target_os = "macos", test))]
impl PixelPool {
    const fn new() -> Self {
        Self { entries: Vec::new(), seq: 0, drops_since_req: 0 }
    }

    fn prune_stale(&mut self, now: std::time::Instant) {
        let seq = self.seq;
        self.entries.retain(|e| {
            seq.saturating_sub(e.last_used_seq) < POOL_MISS_LIMIT
                && now.saturating_duration_since(e.last_used_at) < POOL_TTL
        });
    }
}

#[cfg(any(target_os = "macos", test))]
static PIXELS: std::sync::Mutex<PixelPool> = std::sync::Mutex::new(PixelPool::new());
#[cfg(any(target_os = "macos", test))]
static POOL_HAS_ITEMS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Smallest buffer worth keeping, most kept, most bytes kept (fits 4x4K or 2x5K), and idle limits.
#[cfg(any(target_os = "macos", test))]
const POOL_MIN: usize = 1 << 20;
#[cfg(any(target_os = "macos", test))]
const POOL_MAX: usize = 4;
#[cfg(any(target_os = "macos", test))]
const POOL_BYTES: usize = 128 << 20;
#[cfg(any(target_os = "macos", test))]
const POOL_MISS_LIMIT: u64 = 60;
#[cfg(any(target_os = "macos", test))]
const POOL_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// A pixel buffer of exactly `len` bytes whose contents are not defined (the caller writes every
/// byte): a kept one when it fits, else a new zeroed one. Only the Mac's capture copies use it.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn pixel_buffer(len: usize) -> Vec<u8> {
    if (len >= POOL_MIN || POOL_HAS_ITEMS.load(std::sync::atomic::Ordering::Relaxed))
        && let Ok(mut pool) = PIXELS.lock()
    {
        let now = std::time::Instant::now();
        pool.seq = pool.seq.saturating_add(1);
        pool.drops_since_req = 0;
        let hit = if len >= POOL_MIN {
            pool.entries
                .iter()
                .position(|e| e.buf.capacity() >= len && e.buf.capacity() <= len + len / 4)
                .map(|i| pool.entries.remove(i).buf)
        } else {
            None
        };
        pool.prune_stale(now);
        POOL_HAS_ITEMS.store(!pool.entries.is_empty(), std::sync::atomic::Ordering::Release);
        drop(pool);
        if let Some(mut b) = hit {
            // Cut to size or grown within what it has: bytes the caller overwrites anyway.
            b.resize(len, 0);
            return b;
        }
    }
    vec![0u8; len]
}

#[cfg(any(target_os = "macos", test))]
impl Drop for Picture {
    fn drop(&mut self) {
        if self.rgba.capacity() < POOL_MIN || self.rgba.capacity() > POOL_BYTES {
            return;
        }
        let buf = std::mem::take(&mut self.rgba);
        if let Ok(mut pool) = PIXELS.lock() {
            let now = std::time::Instant::now();
            pool.drops_since_req = pool.drops_since_req.saturating_add(1);
            pool.prune_stale(now);
            if pool.drops_since_req >= POOL_MISS_LIMIT {
                pool.entries.clear();
                POOL_HAS_ITEMS.store(false, std::sync::atomic::Ordering::Release);
                return;
            }
            let mut kept: usize = pool.entries.iter().map(|e| e.buf.capacity()).sum();
            while !pool.entries.is_empty() && (pool.entries.len() >= POOL_MAX || kept + buf.capacity() > POOL_BYTES) {
                let evicted = pool.entries.remove(0);
                kept = kept.saturating_sub(evicted.buf.capacity());
            }
            let seq = pool.seq;
            pool.entries.push(PooledBuffer { buf, last_used_seq: seq, last_used_at: now });
            POOL_HAS_ITEMS.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

impl Picture {
    /// One colour, `width`×`height` (OBS's Color source).
    pub fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        Self { width, height, rgba: rgba.repeat(width as usize * height as usize), premultiplied: false }
    }

    /// An image file's pixels (straight alpha), multiplied as libobs's image loader does: on
    /// the stored sRGB values, rounded.
    pub fn image(width: u32, height: u32, mut rgba: Vec<u8>) -> Self {
        for px in rgba.as_chunks_mut::<4>().0 {
            let a = u32::from(px[3]);
            for c in &mut px[..3] {
                *c = ((u32::from(*c) * a + 127) / 255) as u8;
            }
        }
        Self { width, height, rgba, premultiplied: true }
    }

    /// Resizes proportionally so width is at most `max_width` (bilinear/triangle filter).
    pub fn scaled_to_width(&self, max_width: u32) -> Self {
        let max_w = max_width.clamp(16, 1280);
        if self.width <= max_w || self.width == 0 || self.height == 0 {
            return self.clone();
        }
        let target_h = ((u64::from(self.height) * u64::from(max_w)) / u64::from(self.width)).max(1) as u32;
        let Some(img) = image::RgbaImage::from_raw(self.width, self.height, self.rgba.clone()) else {
            return self.clone();
        };
        let resized = image::imageops::resize(&img, max_w, target_h, image::imageops::FilterType::Triangle);
        Self { width: max_w, height: target_h, rgba: resized.into_raw(), premultiplied: self.premultiplied }
    }

    /// Encodes RGBA pixels over opaque black as JPEG bytes (`quality` clamped to 40..=95).
    pub fn encode_jpeg_rgba(
        rgba: &[u8],
        width: u32,
        height: u32,
        premultiplied: bool,
        quality: u8,
    ) -> Result<Vec<u8>, AvError> {
        if width == 0 || height == 0 || rgba.len() < width as usize * height as usize * 4 {
            return Err(AvError::BadPixels(width, height));
        }
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for px in rgba.as_chunks::<4>().0.iter().take(width as usize * height as usize) {
            if premultiplied {
                rgb.extend_from_slice(&px[..3]);
            } else {
                let a = u16::from(px[3]);
                rgb.push(((u16::from(px[0]) * a + 127) / 255) as u8);
                rgb.push(((u16::from(px[1]) * a + 127) / 255) as u8);
                rgb.push(((u16::from(px[2]) * a + 127) / 255) as u8);
            }
        }
        let mut out = Vec::with_capacity((width as usize * height as usize) / 4);
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(40, 95));
        enc.encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
            .map_err(|e| AvError::Encoder(format!("jpeg thumbnail encode failed ({e})")))?;
        Ok(out)
    }
}

/// One-shot still of a display or window across platforms, stopping immediately after the first
/// frame or early if `cancel` flips to `true`.
pub fn screen_still_cancel(
    target: screen::Target,
    width: u32,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Picture, AvError> {
    // Wayland: a still would open the desktop's screen picker; the picker chooses the screen
    // when the source is added, so there's no still to show before that.
    #[cfg(target_os = "linux")]
    if linux::portal::is_wayland() {
        return Err(AvError::Source("On Wayland the screen is picked when you add it.".into()));
    }
    let w = width.clamp(64, 320);
    let cap = screen::ScreenCapture::start(target, w, w, 4, false)?;
    let until = std::time::Instant::now() + std::time::Duration::from_millis(1200);
    while std::time::Instant::now() < until {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(AvError::Source("thumbnail request cancelled".into()));
        }
        if let Some(p) = cap.take() {
            return Ok(p.scaled_to_width(w));
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    Err(AvError::Source("the screen gave no picture in time".into()))
}

/// One-shot still of a camera or capture card across platforms, stopping immediately after the
/// first frame or early if `cancel` flips to `true`.
pub fn camera_still_cancel(id: &str, width: u32, cancel: &std::sync::atomic::AtomicBool) -> Result<Picture, AvError> {
    let w = width.clamp(64, 320);
    let spec = engine::CameraSpec { id: id.to_string(), size: None, fps: None };
    let cap = camera::Capture::camera(&spec)?;
    let until = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while std::time::Instant::now() < until {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(AvError::Source("thumbnail request cancelled".into()));
        }
        if let Some((p, _)) = cap.take_frame() {
            return Ok(p.scaled_to_width(w));
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    Err(AvError::Source("the camera gave no picture in time".into()))
}

/// Outcome of probing a camera or capture card for a single picker still frame.
#[derive(Debug)]
pub enum CameraStill {
    /// Captured frame ready to encode.
    Picture(Picture),
    /// Disconnected, locked/warming up, or timed out waiting for the first frame.
    Waiting,
    /// Permission denied, device busy/in use, or hard capture failure.
    Error(String),
}

/// Classifies a camera capture error into transient [`CameraStill::Waiting`] vs hard [`CameraStill::Error`].
pub fn classify_camera_still_error(msg: &str) -> CameraStill {
    if msg.contains("isn't connected")
        || msg.contains("isn't a camera")
        || msg.contains("gave no picture in time")
        || msg.contains("timed out opening")
    {
        CameraStill::Waiting
    } else {
        CameraStill::Error(msg.to_string())
    }
}

/// One-shot still of a camera or capture card that classifies disconnects and timeouts as
/// [`CameraStill::Waiting`] while preserving permission/in-use errors as [`CameraStill::Error`].
pub fn camera_still_status_cancel(id: &str, width: u32, cancel: &std::sync::atomic::AtomicBool) -> CameraStill {
    match camera_still_cancel(id, width, cancel) {
        Ok(pic) => CameraStill::Picture(pic),
        Err(e) => classify_camera_still_error(&e.to_string()),
    }
}

/// Ferrocast's own picture filters, applied to an item's picture in order before it's placed
/// (as libobs runs a source's filters). Colours are red, green, blue, alpha, 0 to 1.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    RoundedCorners {
        radius: f32,
    },
    Border {
        width: f32,
        rgba: [f32; 4],
        radius: f32,
    },
    /// Drawn past the picture's edges: the picture grows by `pad()` on every side.
    Shadow {
        rgba: [f32; 4],
        blur: f32,
        x: f32,
        y: f32,
        /// The shadow spills past the item's box and the picture keeps its size (new filters);
        /// off, the grown picture is fitted into the box, so the picture shrinks (as before).
        outside: bool,
    },
    /// 0 circle, 1 hexagon, 2 diamond, 3 star, 4 heart.
    Shape {
        shape: u32,
        feather: f32,
        stretch: bool,
    },
    /// The area in percent of the picture: left, top, width, height.
    BlurArea {
        pixelate: bool,
        strength: f32,
        area: [f32; 4],
    },
    /// 0 warm, 1 cool, 2 teal and orange, 3 black and white, 4 vintage, 5 punchy, 6 soft fade;
    /// strength in percent.
    Look {
        look: u32,
        strength: f32,
    },
    /// Ferrocast's Adjust, as a photo app's sliders (owner, 15 Nov: "like a proper photo app"):
    /// exposure in stops (-3 to 3); the rest -100 to 100, 0 leaving it as it is. Worked in
    /// linear light (white balance and exposure) and on a perceptual curve (the rest), each
    /// keeping colours' hue: contrast is an S-curve round mid-grey that never clips, highlights
    /// and shadows move only their own part, vibrance lifts dull colours more than bright ones.
    Adjust {
        exposure: f32,
        contrast: f32,
        highlights: f32,
        shadows: f32,
        saturation: f32,
        vibrance: f32,
        temperature: f32,
        tint: f32,
    },
    /// OBS's Chroma Key (its settings as OBS keeps them: similarity, smoothness and spill 1 to
    /// 1000, contrast, brightness and gamma -1 to 1, opacity 0 to 1; the key colour as RGB).
    ChromaKey {
        key: [u8; 3],
        similarity: f32,
        smoothness: f32,
        spill: f32,
        opacity: f32,
        contrast: f32,
        brightness: f32,
        gamma: f32,
    },
    /// OBS's Color Correction (its settings: gamma -3 to 3, contrast -4 to 4, brightness -1 to 1,
    /// saturation -1 to 5, hue shift in degrees, opacity 0 to 1; colours as libobs keeps them,
    /// 0xAABBGGRR).
    ColorCorrection {
        gamma: f32,
        contrast: f32,
        brightness: f32,
        saturation: f32,
        hue_shift: f32,
        opacity: f32,
        multiply: u32,
        add: u32,
    },
    /// OBS's Color Key (similarity and smoothness 1 to 1000, opacity, contrast, brightness,
    /// gamma as OBS keeps them; the key as RGB).
    ColorKey {
        key: [u8; 3],
        similarity: f32,
        smoothness: f32,
        opacity: f32,
        contrast: f32,
        brightness: f32,
        gamma: f32,
    },
    /// OBS's Luma Key (luminance 0 to 1: kept between `min` and `max`, softened by the two
    /// smoothness widths).
    LumaKey {
        max: f32,
        min: f32,
        max_smooth: f32,
        min_smooth: f32,
    },
    /// OBS's Crop/Pad: pixels off each side (negative pads with transparency), or with `size`
    /// that size from the left and top offsets (OBS's absolute mode).
    Crop {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
        size: Option<(u32, u32)>,
    },
    /// OBS's Image Mask/Blend: a picture uploaded under `image` masks or blends with this
    /// one, tinted by `rgba` (straight, 0 to 1); fitted to keep its shape unless `stretch`.
    Mask {
        kind: MaskKind,
        image: u64,
        rgba: [f32; 4],
        stretch: bool,
    },
    /// OBS's Apply LUT: `amount` 0 to 1; `passthrough_alpha` reads colours as they are,
    /// without undoing their alpha first.
    Lut {
        lut: std::sync::Arc<lut::Lut>,
        amount: f32,
        passthrough_alpha: bool,
    },
    /// OBS's Scroll: moving `speed` pixels a second each way, optionally shown at a size of its
    /// own, wrapping round when `looping` (else it scrolls away); `elapsed_ms` since it was shown
    /// (the engine sets it each frame).
    Scroll {
        speed_x: f32,
        speed_y: f32,
        width: Option<u32>,
        height: Option<u32>,
        looping: bool,
        elapsed_ms: u64,
    },
    /// A shader effect of one's own (`shaderfx`): its WGSL, its four sliders, and how long the
    /// scene has been on (the engine sets it each frame).
    Custom {
        code: std::sync::Arc<str>,
        params: [f32; 4],
        elapsed_ms: u64,
    },
    /// Holds the source's last picture: new ones aren't taken in while it's on (Exeldro's Freeze
    /// filter). It draws nothing itself; turning it off lets new pictures in again.
    Freeze,
    /// Video Delay (OBS's Render Delay and Video Delay Async): the source's pictures shown `ms`
    /// late (0 to 20 000), and with `audio` its sound too. Draws nothing itself: the engine
    /// holds the pictures back.
    Delay {
        ms: u32,
        audio: bool,
    },
    /// OBS's Sharpen (0 to 1).
    Sharpen {
        sharpness: f32,
    },
    /// Ferrocast's Remove background: the person in the picture kept by the mask uploaded under
    /// `mask` (its red: 1 a person, 0 not; stretched over the picture), the rest taken out, or
    /// blurred `blur_px` when `blur`; `soft` (0 to 0.4) softens the edge.
    Cutout {
        mask: u64,
        blur: bool,
        blur_px: f32,
        soft: f32,
    },
    /// Ferrocast's Auto-frame ("Center Stage"): crops and zooms the picture to the normalized
    /// rectangle `[x, y, w, h]` inside `[0.0, 1.0]` (top-left origin), clamped safely on the GPU.
    /// `[0.0, 0.0, 1.0, 1.0]` leaves the picture as it is.
    AutoFrame {
        rect: [f32; 4],
    },
}

/// What OBS's Image Mask/Blend does with its picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskKind {
    /// Its alpha.
    Alpha,
    /// Its brightness (the average of red, green and blue).
    Color,
    Multiply,
    Add,
    Subtract,
}

impl Effect {
    /// OBS's own filters run in linear light (they're sRGB-aware); Ferrocast's in gamma space.
    pub fn linear(&self) -> bool {
        matches!(
            self,
            Self::ChromaKey { .. }
                | Self::Adjust { .. }
                | Self::ColorCorrection { .. }
                | Self::ColorKey { .. }
                | Self::LumaKey { .. }
                | Self::Sharpen { .. }
                | Self::Crop { .. }
                | Self::Mask { .. }
                | Self::Lut { .. }
                | Self::Scroll { .. }
        )
    }

    /// How far what draws outside the box (an outside Shadow) still reaches past the picture
    /// after all of `effects`, on each side (left, top, right, bottom), from the picture's size
    /// `w`×`h` before them: a later Crop takes off what it cuts (review: a 10 px shadow, then a
    /// 10 px crop, is back to the picture alone).
    pub fn outside_sides(effects: &[Effect], w: u32, h: u32) -> [u32; 4] {
        let (mut w, mut h) = (i64::from(w), i64::from(h));
        let mut sides = [0i64; 4];
        for e in effects {
            let (nw, nh) = e.out_size(w as u32, h as u32);
            let (nw, nh) = (i64::from(nw), i64::from(nh));
            match e {
                Self::Shadow { outside: true, .. } => {
                    for s in &mut sides {
                        *s += i64::from(e.pad());
                    }
                }
                Self::Crop { left, top, .. } => {
                    let (l, t) = (i64::from(*left), i64::from(*top));
                    for (s, cut) in sides.iter_mut().zip([l, t, w - l - nw, h - t - nh]) {
                        *s = (*s - cut.max(0)).max(0);
                    }
                }
                // A scroll's own size: what's outside is no longer at its edges.
                Self::Scroll { width, height, .. } if width.is_some() || height.is_some() => sides = [0; 4],
                _ => {}
            }
            (w, h) = (nw, nh);
        }
        sides.map(|s| u32::try_from(s).unwrap_or(0))
    }

    /// The size an item is placed by, from its picture's size `w`×`h` before `effects`: what
    /// they make of it, less what draws outside the box (an outside Shadow). The drawing, the
    /// preview's outlines and the item's frame all use this, so they can't drift apart.
    pub fn placed_size(effects: &[Effect], w: u32, h: u32) -> (u32, u32) {
        let (ow, oh) = effects.iter().fold((w, h), |(w, h), e| e.out_size(w, h));
        let [l, t, r, b] = Self::outside_sides(effects, w, h);
        if l + r + t + b > 0 && ow > l + r && oh > t + b { (ow - l - r, oh - t - b) } else { (ow, oh) }
    }

    /// How far it draws past the picture on every side, in pixels.
    pub fn pad(&self) -> u32 {
        match self {
            Self::Shadow { blur, x, y, .. } => (blur + x.abs().max(y.abs())).ceil().clamp(0.0, 1000.0) as u32,
            _ => 0,
        }
    }

    /// The picture's size after this filter, from its size before (at least 1×1 for a crop, as
    /// OBS's).
    pub fn out_size(&self, w: u32, h: u32) -> (u32, u32) {
        match self {
            Self::Scroll { width, height, .. } => {
                (width.unwrap_or(w).clamp(1, 16_384), height.unwrap_or(h).clamp(1, 16_384))
            }
            Self::Crop { size: Some((cw, ch)), .. } => ((*cw).clamp(1, 16_384), (*ch).clamp(1, 16_384)),
            Self::Crop { left, top, right, bottom, size: None } => (
                (i64::from(w) - i64::from(*left) - i64::from(*right)).clamp(1, 16_384) as u32,
                (i64::from(h) - i64::from(*top) - i64::from(*bottom)).clamp(1, 16_384) as u32,
            ),
            _ => (w + 2 * self.pad(), h + 2 * self.pad()),
        }
    }

    /// A libobs colour (0xAABBGGRR) as red, green, blue, alpha.
    pub fn rgba(v: u32) -> [f32; 4] {
        let c = |shift: u32| ((v >> shift) & 0xff) as f32 / 255.0;
        [c(0), c(8), c(16), c(24)]
    }
}

/// What an item shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Content {
    Picture(Picture),
    /// A picture already on the graphics card (`Compositor::upload`), drawn without sending it
    /// again: a background, a logo, a camera updated in place.
    Uploaded {
        id: u64,
        width: u32,
        height: u32,
        premultiplied: bool,
    },
    /// Another scene shown inside this one (drawn at its own size first, as libobs does).
    Scene(Scene),
    /// A group: its items, placed inside its own box of this size.
    Group {
        width: u32,
        height: u32,
        items: Vec<Item>,
    },
}

impl Content {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Picture(p) => (p.width, p.height),
            Self::Uploaded { width, height, .. } => (*width, *height),
            Self::Scene(s) => (s.width, s.height),
            Self::Group { width, height, .. } => (*width, *height),
        }
    }
}

/// An item in a scene: what it shows and how.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub content: Content,
    /// Filters on its picture, first to last.
    pub effects: Vec<Effect>,
    pub placement: Placement,
    pub filter: Filter,
    pub blend: Blend,
    /// OBS's "SRGB Off" blending method: mixed in gamma space even when sRGB-aware.
    pub srgb_off: bool,
    /// Mixed in linear light (OBS's sRGB-aware sources: colours, images, cameras); else in
    /// gamma space, as libobs mixes older sources (Text on macOS and Linux, for one).
    pub linear: bool,
    /// 0 (gone) to 1 (as is). Below 1 the item is drawn on its own first, so a group fades as one.
    pub opacity: f32,
}

impl Item {
    /// A picture placed plainly: normal blending, no scale filter, sRGB-aware.
    pub fn picture(picture: Picture, placement: Placement) -> Self {
        Self {
            content: Content::Picture(picture),
            effects: Vec::new(),
            placement,
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        }
    }
}

/// Which way a slide or swipe goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Direction {
    #[default]
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    /// OBS's names ("left", "right", "up", "down"); anything else is left, as OBS reads it.
    pub fn from_name(name: &str) -> Self {
        match name {
            "right" => Self::Right,
            "up" => Self::Up,
            "down" => Self::Down,
            _ => Self::Left,
        }
    }

    /// OBS's direction vector for it.
    fn vector(self) -> (f32, f32) {
        match self {
            Self::Left => (1.0, 0.0),
            Self::Right => (-1.0, 0.0),
            Self::Up => (0.0, 1.0),
            Self::Down => (0.0, -1.0),
        }
    }
}

/// OBS's transitions, with their settings.
#[derive(Debug, Clone, PartialEq)]
pub enum TransitionKind {
    Cut,
    Fade,
    /// Through a colour (RGB), switching scenes at `switch_point` (0 to 1).
    FadeToColor {
        rgb: [u8; 3],
        switch_point: f32,
    },
    Slide(Direction),
    Swipe {
        direction: Direction,
        swipe_in: bool,
    },
    /// Sources in both scenes glide to their new places; the rest fade (OBS's Move plugin,
    /// built in). Needs both scenes' items, so the engine draws it; the compositor alone fades.
    Move,
    /// The new scene comes in where `luma` (a greyscale picture, stretched over the canvas) is
    /// darkest first.
    LumaWipe {
        luma: Picture,
        invert: bool,
        softness: f32,
    },
}

/// Two scenes mid-transition: `t` from 0 (all `from`) to 1 (all `to`).
#[derive(Debug, Clone, PartialEq)]
pub struct Transition {
    pub kind: TransitionKind,
    pub t: f32,
    pub from: Scene,
    pub to: Scene,
}

/// OBS's `cubic_ease_in_out`, which slides and swipes move by.
pub fn cubic_ease_in_out(t: f32) -> f32 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let k = 2.0 * t - 2.0;
        (t - 1.0) * k * k + 1.0
    }
}

fn smoothstep(min: f32, max: f32, x: f32) -> f32 {
    let x = ((x - min) / (max - min)).clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// A frame in NV12 (what hardware encoders take): the Y plane, then the interleaved CbCr plane
/// at half size, rows packed (no padding).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nv12 {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
}

/// A scene: its canvas and its items, bottom first.
#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    pub width: u32,
    pub height: u32,
    pub items: Vec<Item>,
}

#[cfg(test)]
mod placed {
    use super::Effect;

    fn shadow(outside: bool) -> Effect {
        Effect::Shadow { rgba: [0.0, 0.0, 0.0, 0.5], blur: 10.0, x: 0.0, y: 0.0, outside }
    }

    fn crop(n: i32) -> Effect {
        Effect::Crop { left: n, top: n, right: n, bottom: n, size: None }
    }

    /// An outside shadow keeps the item's box; a crop after it that cuts the shadow off takes
    /// it out of the reckoning too, so the picture isn't shrunk and moved for padding gone.
    #[test]
    fn what_reaches_outside_is_counted_after_every_filter() {
        assert_eq!(Effect::placed_size(&[shadow(true)], 100, 100), (100, 100));
        assert_eq!(Effect::outside_sides(&[shadow(true)], 100, 100), [10; 4]);
        assert_eq!(Effect::placed_size(&[shadow(false)], 100, 100), (120, 120));
        // Shadow then a 10 px crop: back to the picture alone, nothing outside.
        assert_eq!(Effect::outside_sides(&[shadow(true), crop(10)], 100, 100), [0; 4]);
        assert_eq!(Effect::placed_size(&[shadow(true), crop(10)], 100, 100), (100, 100));
        // A 4 px crop leaves 6 px of shadow outside on each side.
        assert_eq!(Effect::outside_sides(&[shadow(true), crop(4)], 100, 100), [6; 4]);
        assert_eq!(Effect::placed_size(&[shadow(true), crop(4)], 100, 100), (100, 100));
        // A crop into the picture after the shadow: all of the shadow goes, the box shrinks.
        assert_eq!(Effect::placed_size(&[shadow(true), crop(20)], 100, 100), (80, 80));
    }
}

#[cfg(test)]
mod pixel_pool {
    use super::{Picture, pixel_buffer};
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn clear_pool() {
        if let Ok(mut pool) = super::PIXELS.lock() {
            pool.entries.clear();
            pool.seq = 0;
            pool.drops_since_req = 0;
            super::POOL_HAS_ITEMS.store(false, std::sync::atomic::Ordering::Release);
        }
    }

    fn pool_count() -> usize {
        super::PIXELS.lock().map_or(0, |p| p.entries.len())
    }

    /// A dropped big picture's buffer is the next one's, with no new allocation or zero-fill; a
    /// small one is never kept; a buffer too big for the size asked for is left in the pool.
    #[test]
    fn a_dropped_big_picture_gives_its_buffer_to_the_next() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_pool();
        const LEN: usize = 7_654_320; // a size no other test uses
        let mut buf = pixel_buffer(LEN);
        assert_eq!(buf.len(), LEN);
        buf.fill(0xAB);
        let at = buf.as_ptr();
        drop(Picture { width: 1912, height: 1002, rgba: buf, premultiplied: false });
        let again = pixel_buffer(LEN);
        assert_eq!(again.as_ptr(), at, "the same memory came back");
        assert_eq!(again.len(), LEN);
        assert!(again.iter().all(|b| *b == 0xAB), "kept as it was: the caller overwrites every byte");
        // A little under: cut to size, same memory.
        drop(Picture { width: 1, height: 1, rgba: again, premultiplied: false });
        let smaller = pixel_buffer(LEN - 4);
        assert_eq!(smaller.as_ptr(), at);
        assert_eq!(smaller.len(), LEN - 4);
        drop(Picture { width: 1, height: 1, rgba: smaller, premultiplied: false });
        // Much smaller wanted: a new one, the big one stays for its own size.
        let other = pixel_buffer(LEN / 2);
        assert_ne!(other.as_ptr(), at);
        assert!(other.iter().all(|b| *b == 0), "a new one is zeroed");
        // Small pictures are not kept.
        let small = Picture::solid(8, 8, [1, 2, 3, 4]);
        assert!(small.rgba.capacity() < super::POOL_MIN);
        let again = pixel_buffer(LEN);
        assert_eq!(again.as_ptr(), at, "still the big one");
    }

    #[test]
    fn rev22_p2_evicts_stale_resolutions_so_new_size_hits() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_pool();
        const LEN_1080P: usize = 1920 * 1080 * 4;
        const LEN_1440P: usize = 2560 * 1440 * 4;
        // Fill pool to POOL_MAX with 1080p buffers.
        for _ in 0..4 {
            drop(Picture { width: 1920, height: 1080, rgba: vec![0u8; LEN_1080P], premultiplied: false });
        }
        // New active 1440p resolution must evict an older 1080p entry and reuse its own buffer.
        let mut buf = pixel_buffer(LEN_1440P);
        buf.fill(0xAB);
        let ptr = buf.as_ptr();
        drop(Picture { width: 2560, height: 1440, rgba: buf, premultiplied: false });
        let reused = pixel_buffer(LEN_1440P);
        assert_eq!(reused.as_ptr(), ptr, "new active 1440p resolution must hit after evicting stale 1080p");
        assert!(reused.iter().all(|b| *b == 0xAB), "1440p buffer must come from pool, not a fresh zeroed alloc");

        // Also: 3x 4K (94.9 MiB) followed by 5K (56.25 MiB) must evict stale 4K entries and hit on 5K.
        clear_pool();
        const LEN_4K: usize = 3840 * 2160 * 4;
        const LEN_5K: usize = 5120 * 2880 * 4;
        for _ in 0..3 {
            drop(Picture { width: 3840, height: 2160, rgba: vec![0u8; LEN_4K], premultiplied: false });
        }
        let mut buf5k = pixel_buffer(LEN_5K);
        buf5k.fill(0xCD);
        let ptr5k = buf5k.as_ptr();
        drop(Picture { width: 5120, height: 2880, rgba: buf5k, premultiplied: false });
        let reused5k = pixel_buffer(LEN_5K);
        assert_eq!(reused5k.as_ptr(), ptr5k, "5K capture must evict stale 4K entries instead of 0% hits");
        assert!(reused5k.iter().all(|b| *b == 0xCD), "5K buffer must come from pool, not a fresh zeroed alloc");
    }

    #[test]
    fn rev22_p2_drops_unrequested_buffers_after_n_frames() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_pool();
        const LEN_4K: usize = 3840 * 2160 * 4;
        const LEN_SMALL_BIG: usize = 2_000_000;
        drop(Picture { width: 3840, height: 2160, rgba: vec![0u8; LEN_4K], premultiplied: false });
        assert_eq!(pool_count(), 1);
        // Request a mismatched size for many frames without ever touching 4K again.
        for _ in 0..120 {
            let _ = pixel_buffer(LEN_SMALL_BIG);
        }
        assert_eq!(pool_count(), 0, "stale unrequested 4K buffer must be dropped after N mismatching frames");
    }

    #[test]
    fn camera_still_status_classifies_transient_wait_vs_hard_errors() {
        use crate::{CameraStill, classify_camera_still_error};
        for transient in [
            "the camera isn't connected",
            "that camera isn't connected",
            "\"/dev/video9\" isn't a camera",
            "the camera gave no picture in time",
            "FFmpeg timed out opening the camera",
        ] {
            assert!(
                matches!(classify_camera_still_error(transient), CameraStill::Waiting),
                "expected Waiting for `{transient}`"
            );
        }
        for hard in [
            "the camera couldn't open (Not authorized); allow it for Ferrocast in System Settings → Privacy & Security, or close the app using it",
            "FFmpeg couldn't open it",
            "the camera can't be used this way",
        ] {
            assert!(
                matches!(classify_camera_still_error(hard), CameraStill::Error(ref m) if m == hard),
                "expected Error for `{hard}`"
            );
        }
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        assert!(!crate::camera::is_connected("fc-nonexistent-camera-c6"));
    }
}
