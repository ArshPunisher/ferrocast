//! The compositor: libobs's scene drawing (obs-scene.c `render_item`), step for step, on wgpu.
//!
//! An item is drawn straight onto its scene, unless libobs would first draw it into a texture of
//! its cropped size (a "texrender"): when it's cropped, has a scale filter, isn't blended
//! normally, has sRGB blending off, or is a nested scene. That texture is then drawn with the
//! scale filter's shader and the blend mode. Following the same path keeps every rounding the
//! same, so both engines' pictures match pixel for pixel.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use crate::transform::{Affine, cropped, draw_transform, output_scale};
use crate::{
    AvError, Blend, Content, Effect, Filter, Item, MaskKind, Nv12, Picture, Scene, Transition, TransitionKind,
    cubic_ease_in_out, smoothstep,
};

/// Pictures and canvases are 8-bit RGBA holding sRGB values. Seen through `LINEAR` views the GPU
/// decodes and encodes them, so items mix in linear light (libobs's way since OBS 28); seen
/// through `GAMMA` views, as stored (libobs's way for sources that aren't sRGB-aware).
const GAMMA: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
const LINEAR: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
/// The screen arrives as BGRA: kept so on the card (it reads the colours in the right order),
/// with the same two views (raw, and sRGB-aware) as the RGBA ones.
const BGRA: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const BGRA_SRGB: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
const MAX: u32 = 16_384;
/// libobs's `EPSILON` for "scaled at all".
const EPSILON: f32 = 0.0001;
/// Custom shader pipeline cache cap: live-editing WGSL code can never leak GPU pipelines forever.
const MAX_CUSTOM_PIPELINES: usize = 64;
/// Period at which custom shader `time()` wraps (1 hour in ms) so `f32` retains sub-millisecond
/// precision and trig hashes stay crisp after 4–8+ hours live.
pub const SHADER_TIME_WRAP_MS: u64 = 3_600_000;

/// Shader `time()` in seconds, wrapped modulo [`SHADER_TIME_WRAP_MS`] in `f64` before narrowing
/// to `f32` so 8-hour or week-long streams never lose millisecond step precision.
pub fn shader_time_s(elapsed_ms: u64) -> f32 {
    ((elapsed_ms % SHADER_TIME_WRAP_MS) as f64 / 1000.0) as f32
}

/// Bounded FIFO cache for compiled custom shader pipelines (or `None` when a shader failed validation).
#[derive(Debug, Default)]
struct CustomPipelineCache {
    map: HashMap<u64, Option<wgpu::RenderPipeline>>,
    order: VecDeque<u64>,
}

impl CustomPipelineCache {
    fn get(&self, key: u64) -> Option<Option<wgpu::RenderPipeline>> {
        self.map.get(&key).cloned()
    }

    fn insert(&mut self, key: u64, value: Option<wgpu::RenderPipeline>) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= MAX_CUSTOM_PIPELINES {
            let Some(oldest) = self.order.pop_front() else {
                self.map.clear();
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key);
        self.map.insert(key, value);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

/// Every transition pipeline the compositor makes: the fragment entry and whether it draws the
/// linear view of its target.
const TRANSITION_PIPELINES: [(&str, bool); 5] =
    [("fs_fade", false), ("fs_fade_to_color", false), ("fs_slide", true), ("fs_swipe", true), ("fs_luma", true)];

/// Every filter's fragment entry in `effects.wgsl`.
const EFFECT_ENTRIES: [&str; 26] = [
    "fs_rounded",
    "fs_border",
    "fs_shadow",
    "fs_shadow_half",
    "fs_shadow_blur",
    "fs_shadow_over",
    "fs_shape",
    "fs_blur_area",
    "fs_blur_over",
    "fs_half",
    "fs_look",
    "fs_chroma_key",
    "fs_color_correction",
    "fs_color_key",
    "fs_luma_key",
    "fs_sharpen",
    "fs_crop",
    "fs_mask",
    "fs_cutout",
    "fs_cutout_half",
    "fs_mask_half",
    "fs_cutout_over",
    "fs_auto_frame",
    "fs_lut",
    "fs_scroll",
    "fs_adjust",
];

/// The fragment shaders: libobs's effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Shader {
    Default,
    Bicubic,
    Lanczos,
    Area,
    AreaUpscale,
    Lowres,
}

impl Shader {
    fn entry(self) -> &'static str {
        match self {
            Self::Default => "fs_default",
            Self::Bicubic => "fs_bicubic",
            Self::Lanczos => "fs_lanczos",
            Self::Area => "fs_area",
            Self::AreaUpscale => "fs_area_upscale",
            Self::Lowres => "fs_lowres",
        }
    }
}

/// libobs's `obs_blend_mode_params`. libobs's Metal renderer applies the operation to colour
/// only (alpha always adds); its D3D11 and OpenGL renderers to both. `metal` picks which to match.
fn blend_state(b: Blend, metal: bool) -> wgpu::BlendState {
    use wgpu::{BlendComponent as C, BlendFactor as F, BlendOperation as O};
    let c = |src, dst, op| C { src_factor: src, dst_factor: dst, operation: op };
    let same = |x: C| wgpu::BlendState { color: x, alpha: if metal { C { operation: O::Add, ..x } } else { x } };
    match b {
        Blend::Normal => same(c(F::One, F::OneMinusSrcAlpha, O::Add)),
        Blend::Additive => same(c(F::One, F::One, O::Add)),
        Blend::Subtract => same(c(F::One, F::One, O::ReverseSubtract)),
        Blend::Screen => {
            wgpu::BlendState { color: c(F::One, F::OneMinusSrc, O::Add), alpha: c(F::One, F::OneMinusSrcAlpha, O::Add) }
        }
        Blend::Multiply => wgpu::BlendState {
            color: c(F::Dst, F::OneMinusSrcAlpha, O::Add),
            alpha: c(F::DstAlpha, F::OneMinusSrcAlpha, O::Add),
        },
        Blend::Lighten => same(c(F::One, F::One, O::Max)),
        Blend::Darken => same(c(F::One, F::One, O::Min)),
    }
}

/// Buffers an upload goes through, each with whether it is mapped again and free.
#[derive(Debug)]
struct Staging {
    width: u32,
    height: u32,
    bufs: Vec<(wgpu::Buffer, Arc<AtomicBool>)>,
}

/// A file's NV12 planes on the card (`upload_nv12`), and what reads them, for one size and one
/// way of reading its colours (`key`: width, height, BT.709, full range).
#[derive(Debug)]
struct Planes {
    key: (u32, u32, bool, bool),
    y: wgpu::Texture,
    uv: wgpu::Texture,
    _buf: wgpu::Buffer,
    bind: wgpu::BindGroup,
}

/// NV12 → RGB as three rows, each `dot(row.xyz, (y, u, v)) + row.w` on values 0-1: BT.709's or
/// BT.601's matrix, TV range (Y 16-235, U and V 16-240) or full.
pub(crate) fn yuv_rows(bt709: bool, full: bool) -> [f32; 12] {
    let (kr, kb) = if bt709 { (0.2126_f32, 0.0722_f32) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    // Y' = sy·Y + oy, and each colour difference C = sc·U + oc.
    let (sy, oy, sc, oc) = if full {
        (1.0, 0.0, 1.0, -128.0 / 255.0)
    } else {
        (255.0 / 219.0, -16.0 / 219.0, 255.0 / 224.0, -128.0 / 224.0)
    };
    let (cr_r, cb_b) = (2.0 * (1.0 - kr), 2.0 * (1.0 - kb));
    let (cb_g, cr_g) = (2.0 * kb * (1.0 - kb) / kg, 2.0 * kr * (1.0 - kr) / kg);
    [
        sy,
        0.0,
        cr_r * sc,
        oy + cr_r * oc,
        sy,
        -cb_g * sc,
        -cr_g * sc,
        oy - (cb_g + cr_g) * oc,
        sy,
        cb_b * sc,
        0.0,
        oy + cb_b * oc,
    ]
}

/// What one NV12 frame needs on the card, kept between frames: the canvas drawn into, the two
/// planes it is converted to, their readback buffers and the conversion's constants. Making
/// and freeing these through the driver each frame (35 MB of memory to allocate, zero and give
/// back, 30 or 60 times a second) was most of the engine's system time.
struct Rig {
    /// Shared with the previews that show it: drawn over again only once none does.
    canvas: Arc<Target>,
    y: wgpu::Texture,
    uv: wgpu::Texture,
    ubuf: wgpu::Buffer,
    /// The Y and UV readbacks, with the padded bytes a row takes in each.
    read: [(wgpu::Buffer, u32); 2],
}

/// How a frame's readback is going: planes mapped so far (two when done) and whether any failed.
#[derive(Debug, Default)]
struct Readback {
    mapped: std::sync::atomic::AtomicU8,
    failed: AtomicBool,
}

/// An NV12 frame on its way back from the card ([`Compositor::begin_nv12`]).
#[derive(Debug)]
pub struct PendingNv12 {
    rig: Rig,
    state: Arc<Readback>,
    /// Its own work on the card: waiting for it doesn't wait for frames drawn after it.
    done_at: wgpu::SubmissionIndex,
    /// Drawn straight into this pooled surface (no readback buffers): `state` then turns ready when
    /// the card's work is done.
    #[cfg(target_os = "macos")]
    surface: Option<crate::apple::surface::PixelFrame>,
}

/// A frame the card finished: host planes, or (Mac) a pooled surface shared by reference.
#[derive(Debug)]
pub enum Drawn {
    Host(Nv12),
    #[cfg(target_os = "macos")]
    Surface {
        px: crate::apple::surface::PixelFrame,
        /// Host planes, made once if a consumer needs them.
        host: std::sync::OnceLock<Option<Nv12>>,
    },
}

impl Drawn {
    /// What an encoder takes: the surface itself, or the host planes (`stride` is the row width).
    pub fn as_frame(&self, stride: usize) -> crate::video::Frame<'_> {
        match self {
            Self::Host(f) => crate::video::Frame::Nv12 { y: &f.y, y_stride: stride, uv: &f.uv, uv_stride: stride },
            #[cfg(target_os = "macos")]
            Self::Surface { px, .. } => crate::video::Frame::Surface(px),
        }
    }

    /// Host planes for a consumer that needs the bytes (a tap): made once, counted.
    pub fn host(&self) -> Option<&Nv12> {
        match self {
            Self::Host(f) => Some(f),
            #[cfg(target_os = "macos")]
            Self::Surface { px, host } => host.get_or_init(|| px.to_host()).as_ref(),
        }
    }
}

impl PendingNv12 {
    /// The card is done and the frame can be taken without waiting (after a `poll`).
    pub fn ready(&self) -> bool {
        self.state.failed.load(Ordering::Acquire) || self.state.mapped.load(Ordering::Acquire) >= 2
    }

    pub fn size(&self) -> (u32, u32) {
        (self.rig.canvas.width, self.rig.canvas.height)
    }

    /// The picture drawn (its work is submitted): for a preview to show as it is. It isn't drawn
    /// over while this is held.
    pub fn canvas(&self) -> DrawnCanvas {
        DrawnCanvas(self.rig.canvas.clone())
    }
}

/// A canvas an output drew, for a preview to show without drawing it again. Not drawn over
/// while it is held.
#[derive(Clone)]
pub struct DrawnCanvas(pub(crate) Arc<Target>);

impl DrawnCanvas {
    pub fn size(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }
}

impl std::fmt::Debug for DrawnCanvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DrawnCanvas({}x{})", self.0.width, self.0.height)
    }
}

impl std::fmt::Debug for Rig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Rig({}x{})", self.canvas.width, self.canvas.height)
    }
}

/// Tests: a closure run by the compositor (it has no `Debug`).
#[cfg(test)]
pub(crate) struct TestHook(pub(crate) Box<dyn Fn(&Compositor) + Send>);

#[cfg(test)]
impl std::fmt::Debug for TestHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestHook")
    }
}

/// Rigs kept at most. Each size an output draws at needs one per frame on the card plus the one
/// being drawn ([`crate::engine::IN_FLIGHT`] + 1); this covers eight sizes (main, up to four
/// Twitch Enhanced Broadcasting qualities, a vertical and a virtual-camera canvas) without
/// remaking textures every frame.
const RIGS: usize = 8 * (crate::engine::IN_FLIGHT + 1) + 2;

/// Whether frames are drawn into pooled surfaces (Mac) from the start: on unless
/// FERROCORE_COPY_FRAMES is set (to compare against the copying path).
#[cfg(target_os = "macos")]
fn surfaces_default() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("FERROCORE_COPY_FRAMES").is_none())
}

/// An uploaded source texture kept on the card between frames.
#[derive(Debug)]
struct Upload {
    texture: wgpu::Texture,
    width: u32,
    height: u32,
    /// True when backed by an external OS surface (`zerocopy::texture` pinning a `CVImageBuffer`):
    /// copied onto a private GPU texture when hidden or frozen so buffer pools don't starve.
    pinned: bool,
    /// Which picture it holds: another number with every one sent, never used twice.
    rev: u64,
}

/// The compositor: a graphics card and what drawing needs on it.
#[derive(Debug)]
pub struct Compositor {
    /// The last error the graphics card reported on its own (out of memory, a device lost), in
    /// words: kept so the engine says so instead of only logging it.
    pub(crate) gpu_error: std::sync::Arc<Mutex<Option<String>>>,
    /// Kept for window surfaces (the preview): they must come from the device's own instance.
    #[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
    pub(crate) instance: wgpu::Instance,
    pub(crate) adapter: wgpu::Adapter,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    module: wgpu::ShaderModule,
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: Mutex<HashMap<(Shader, Blend, bool), wgpu::RenderPipeline>>,
    /// Textures kept for the filter chains.
    pool: Arc<TexPool>,
    /// Alpha blends as libobs's Metal renderer does (see `blend_state`).
    metal_alpha: bool,
    pub(crate) bilinear: wgpu::Sampler,
    point: wgpu::Sampler,
    /// Transitions: their shaders, layout and pipelines (by entry point and target view).
    transition_module: wgpu::ShaderModule,
    transition_layout: wgpu::BindGroupLayout,
    transition_pipeline_layout: wgpu::PipelineLayout,
    transition_pipelines: Mutex<HashMap<(&'static str, bool), wgpu::RenderPipeline>>,
    /// Ferrocast's filters: their shaders and pipelines (by entry point).
    effect_module: wgpu::ShaderModule,
    /// Filters read the picture before them and, for Image Mask/Blend, a second one.
    effect_layout: wgpu::BindGroupLayout,
    effect_pipeline_layout: wgpu::PipelineLayout,
    /// What the second picture and the cube are when a filter has none.
    blank: wgpu::Texture,
    blank_cube: wgpu::Texture,
    /// LUTs on the card, by the table they came from (dropped with it).
    luts: Mutex<HashMap<usize, (std::sync::Weak<crate::lut::Lut>, wgpu::Texture)>>,
    effect_pipelines: Mutex<HashMap<(&'static str, bool), wgpu::RenderPipeline>>,
    /// Shader effects of one's own, by their code's key: None when the card refused it.
    custom_pipelines: Mutex<CustomPipelineCache>,
    /// Pictures kept on the card between frames, by the caller's id.
    uploads: Mutex<HashMap<u64, Upload>>,
    /// The last picture's number (`Upload::rev`).
    upload_rev: AtomicU64,
    /// Filter chains' results kept until their source has a new picture (`KeptChain`).
    kept: Mutex<Vec<KeptChain>>,
    /// How much slower the previews draw now, as a shift (0, 1 or 2): set by the frame loop
    /// while the card can't keep up, so the outputs come first.
    pub(crate) preview_rest: std::sync::atomic::AtomicU8,
    /// Buffers kept between frames to send each upload through (see `write_staged`).
    staging: Mutex<HashMap<u64, Staging>>,
    /// NV12 frames' resources, kept between frames (see `Rig`).
    rigs: Mutex<Vec<Rig>>,
    /// Pooled IOSurface frames the card draws into, one pool per size (the newest few).
    #[cfg(target_os = "macos")]
    surfaces: Mutex<Vec<crate::apple::surface::SurfacePool>>,
    /// Tests: run between a frame's submit and its completion callback (other threads submit
    /// there too).
    #[cfg(test)]
    after_submit: Mutex<Option<TestHook>>,
    /// Whether frames go into those (see `surfaces_default`).
    #[cfg(target_os = "macos")]
    surfaces_on: AtomicBool,
    /// NV12 out: the Y and UV pipelines.
    nv12: (wgpu::RenderPipeline, wgpu::RenderPipeline),
    /// NV12 in (a file's pictures, `upload_nv12`): the pipeline and its layout, made when first
    /// needed, and each source's planes on the card.
    yuv_in: std::sync::OnceLock<(wgpu::RenderPipeline, wgpu::BindGroupLayout)>,
    planes: Mutex<HashMap<u64, Planes>>,
    /// The preview's painter, by the window surface's format.
    pub(crate) preview_pipelines: Mutex<HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>>,
    /// Held to submit and to configure a window surface (see `configure`).
    submitting: Mutex<()>,
    /// True once `device` has reported a device-lost event (see `set_device_lost_callback`).
    pub(crate) device_lost: std::sync::Arc<AtomicBool>,
    /// Number of GPU errors reported by `device` or caught by `configure` on this compositor.
    pub(crate) uncaptured_errors: std::sync::Arc<AtomicU64>,
    /// Tests: draw wide shadows whole, and count the ones drawn small.
    #[cfg(test)]
    force_full_shadow: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    small_shadows: std::sync::atomic::AtomicU64,
}

/// What an item draws: a picture, a texture made on the GPU (filtered), or other items.
enum Src<'a> {
    Pic(&'a Picture),
    /// An uploaded picture: its id, and whether it's premultiplied.
    Up(u64, bool),
    Tex(Arc<Target>),
    Items(&'a [Item]),
}

/// A texture drawn into: its two views and size.
pub(crate) struct Target {
    pub(crate) texture: wgpu::Texture,
    pub(crate) linear: wgpu::TextureView,
    pub(crate) gamma: wgpu::TextureView,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The pool it goes back to when dropped (filter intermediates), if it came from one.
    home: Option<Arc<TexPool>>,
    /// Whether the last filter pass that wrote this target rendered in linear light.
    pub(crate) linear_out: bool,
}

type PooledTexture = (wgpu::Texture, wgpu::TextureView, wgpu::TextureView);
type DeferredTarget = (Arc<TexPool>, (u32, u32), PooledTexture);

/// Textures the filter chains draw into, kept between frames by size so each frame reuses
/// them (a fresh texture for every filter of every item every frame was ~hundreds of
/// allocations a second). Only plain render targets (no readback or copy usage), which a
/// chain always clears before drawing.
#[derive(Default)]
struct TexPool {
    free: Mutex<HashMap<(u32, u32), Vec<PooledTexture>>>,
    /// Counters for `Compositor::texture_stats`.
    created: std::sync::atomic::AtomicU64,
    reused: std::sync::atomic::AtomicU64,
    shared: std::sync::atomic::AtomicU64,
    /// Measuring switches (default on): the pool, and one chain shared by identical items.
    pool_off: std::sync::atomic::AtomicBool,
    share_off: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for TexPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TexPool")
    }
}

/// Most textures kept for one size, and in all.
const POOL_PER_SIZE: usize = 8;
const POOL_TOTAL: usize = 48;

fn return_to_pool(pool: &TexPool, size: (u32, u32), tex: PooledTexture) {
    let mut free = pool.free.lock().unwrap_or_else(|e| e.into_inner());
    let total: usize = free.values().map(Vec::len).sum();
    if total >= POOL_TOTAL {
        return;
    }
    let list = free.entry(size).or_default();
    if list.len() < POOL_PER_SIZE {
        list.push(tex);
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        let Some(pool) = self.home.take() else { return };
        let size = (self.width, self.height);
        let tex = (self.texture.clone(), self.linear.clone(), self.gamma.clone());
        // While a command encoder is being recorded inside a `ChainScope`, hold recycled textures
        // until the scope ends (after `submit`), so another thread can't pop and overwrite a
        // texture that our unsubmitted command buffer still writes to or reads from.
        if SCOPES.try_with(std::cell::Cell::get).unwrap_or(0) > 0 {
            let deferred = DEFERRED_FREE.try_with(|d| {
                if let Ok(mut list) = d.try_borrow_mut() {
                    list.push((pool.clone(), size, tex.clone()));
                    true
                } else {
                    false
                }
            });
            if deferred == Ok(true) {
                return;
            }
        }
        return_to_pool(&pool, size, tex);
    }
}

/// What a frame's filter chains made, by what they were made from, so an item with the same
/// picture and the same filters as another (copy-on-add gives a camera in two scenes identical
/// lists) draws the first one's result. Per thread, cleared at the start and end of each render.
#[derive(Clone)]
struct ChainKey {
    id: u64,
    /// Which picture of it, and of each other upload its filters read (a mask): `Upload::rev`.
    revs: Vec<u64>,
    size: (u32, u32),
    premultiplied: bool,
    linear: bool,
    effects: Vec<Effect>,
}

impl ChainKey {
    fn same(&self, o: &Self) -> bool {
        self.id == o.id
            && self.revs == o.revs
            && self.size == o.size
            && self.premultiplied == o.premultiplied
            && self.linear == o.linear
            && same_effects(&self.effects, &o.effects)
    }

    /// Whether what it makes is worth keeping for later frames: not when its filters move by
    /// themselves (another result every frame).
    fn lasts(&self) -> bool {
        !self.effects.iter().any(|e| matches!(e, Effect::Scroll { .. } | Effect::Custom { .. }))
    }
}

/// As `==`, without comparing a LUT's table (hundreds of thousands of numbers) with itself.
fn same_effects(a: &[Effect], b: &[Effect]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (
                Effect::Lut { lut: l, amount: n, passthrough_alpha: c },
                Effect::Lut { lut: m, amount: o, passthrough_alpha: d },
            ) if Arc::ptr_eq(l, m) => n == o && c == d,
            _ => x == y,
        })
}

/// A filter chain's result kept between frames, for every canvas and preview that shows the
/// same picture with the same filters: a camera's filters run once per picture of the camera,
/// not once per canvas per frame (1 Dec: the same blur and shadow ran for the stream, its copy,
/// the vertical picture and both previews, 60 times a second, and filled the card).
///
/// Put here only once the work that draws it was submitted, so a later submit always reads it
/// finished; and whoever reads it holds it until their own submit, so it isn't drawn over
/// before (`ChainScope`).
struct KeptChain {
    key: ChainKey,
    target: Arc<Target>,
    used: std::time::Instant,
}

impl std::fmt::Debug for KeptChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KeptChain({})", self.key.id)
    }
}

/// A kept chain nothing has drawn for this long goes (its source is hidden, or has a new picture).
const CHAIN_UNUSED: std::time::Duration = std::time::Duration::from_millis(150);
/// Most kept at once.
const CHAINS_KEPT: usize = 24;

thread_local! {
    static CHAINS: std::cell::RefCell<Vec<(ChainKey, Arc<Target>)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Pooled targets dropped while a command encoder is open on this thread; returned to their
    /// pool only when the outermost `ChainScope` drops (after `submit`).
    static DEFERRED_FREE: std::cell::RefCell<Vec<DeferredTarget>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Renders in progress on this thread (chains are kept only inside one, or they would go stale).
    static SCOPES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Clears the thread's chain cache when made and when dropped (a render's start and end).
pub(crate) struct ChainScope;

impl ChainScope {
    pub(crate) fn new() -> Self {
        let depth = SCOPES.with(|n| {
            let d = n.get();
            n.set(d + 1);
            d
        });
        if depth == 0 {
            CHAINS.with(|c| c.borrow_mut().clear());
            DEFERRED_FREE.with(|d| d.borrow_mut().clear());
        }
        Self
    }
}

impl Drop for ChainScope {
    fn drop(&mut self) {
        let remaining = SCOPES.with(|n| {
            let next = n.get().saturating_sub(1);
            n.set(next);
            next
        });
        if remaining == 0 {
            CHAINS.with(|c| c.borrow_mut().clear());
            let deferred = DEFERRED_FREE.with(|d| std::mem::take(&mut *d.borrow_mut()));
            for (pool, size, tex) in deferred {
                return_to_pool(&pool, size, tex);
            }
        }
    }
}

/// How many times a picture is halved before it is blurred by `strength` pixels: a wide blur has
/// nothing as fine as a pixel left to keep.
fn blur_halvings(strength: f32) -> u8 {
    match strength {
        s if s >= 32.0 => 2,
        s if s >= 16.0 => 1,
        _ => 0,
    }
}

/// How many times Portrait Bokeh downsamples the background before the 48-tap disc blur,
/// eliminating 199M full-res texture fetches/frame at 1080p and ring stippling at wide radii.
fn bokeh_halvings(blur_px: f32) -> u8 {
    match blur_px {
        s if s >= 64.0 => 3,
        s if s >= 32.0 => 2,
        s if s >= 16.0 => 1,
        _ => 0,
    }
}

/// How a picture drawn `sx` by `sy` times its size is sampled (libobs's render_item_texture).
fn scale_shader(filter: Filter, sx: f32, sy: f32) -> Shader {
    let scaled = (sx - 1.0).abs() > EPSILON || (sy - 1.0).abs() > EPSILON;
    match filter {
        Filter::Bicubic | Filter::Lanczos | Filter::Area if scaled && (sx < 0.5 || sy < 0.5) => Shader::Lowres,
        Filter::Bicubic if scaled => Shader::Bicubic,
        Filter::Lanczos if scaled => Shader::Lanczos,
        Filter::Area if scaled && sx >= 1.0 && sy >= 1.0 => Shader::AreaUpscale,
        Filter::Area if scaled => Shader::Area,
        _ => Shader::Default,
    }
}

/// One quad to draw: where it goes and how.
struct Quad<'a> {
    corners: [(f32, f32); 4],
    view: &'a wgpu::TextureView,
    size: (u32, u32),
    shader: Shader,
    blend: Blend,
    linear: bool,
    straight: bool,
    point: bool,
    /// The item's opacity (1 for every draw but an item's last).
    opacity: f32,
}

impl Compositor {
    /// Sends work to the card. Every submit goes through here, so none lands while a window
    /// surface is being configured (see `configure`).
    pub(crate) fn submit<I: IntoIterator<Item = wgpu::CommandBuffer>>(&self, work: I) -> wgpu::SubmissionIndex {
        let _turn = self.submitting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.queue.submit(work)
    }

    /// Sends work to the card and runs `after` (for attaching `on_submitted_work_done` /
    /// `map_async`, both of which flush pending queue writes in wgpu) under `self.submitting`
    /// so no concurrent `configure` can see a mid-flight flush (`GpuWaitTimeout`). Never blocks on GPU.
    pub(crate) fn submit_with<I, F>(&self, work: I, after: F) -> wgpu::SubmissionIndex
    where
        I: IntoIterator<Item = wgpu::CommandBuffer>,
        F: FnOnce(),
    {
        let _turn = self.submitting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = self.queue.submit(work);
        after();
        idx
    }

    /// Stages a texture write. Not under `submitting`: in wgpu-core 30.0.1 `Queue::write_texture`
    /// and `write_buffer` only record into the queue's pending writes (a staging copy, which for a
    /// 1080p frame is megabytes); they never submit or wait, so they can't race `configure`, and
    /// holding the lock for the copy would only make every upload wait for a preview's resize.
    /// What flushes the pending writes (`submit`, `submit_with`, `present`) takes the lock.
    pub(crate) fn write_texture(
        &self,
        texture: wgpu::TexelCopyTextureInfo<'_>,
        data: &[u8],
        data_layout: wgpu::TexelCopyBufferLayout,
        size: wgpu::Extent3d,
    ) {
        self.queue.write_texture(texture, data, data_layout, size);
    }

    /// Stages a buffer write; not under `submitting` (see [`Self::write_texture`]).
    pub(crate) fn write_buffer(&self, buffer: &wgpu::Buffer, offset: wgpu::BufferAddress, data: &[u8]) {
        self.queue.write_buffer(buffer, offset, data);
    }

    /// Configures a window surface (the preview's) and returns whether configuring succeeded
    /// without a GPU error or device loss. Uses thread-local wgpu error scopes around
    /// `surface.configure` so unrelated errors on other threads never falsely fail a resize, and
    /// forwards any caught error to the compositor's log and error counter. wgpu waits for the card
    /// to be idle first and refuses if another thread submitted meanwhile ("Failed to wait for GPU
    /// to come idle before reconfiguring the Surface"). Submits and presents wait for it.
    pub(crate) fn configure(&self, surface: &wgpu::Surface<'_>, config: &wgpu::SurfaceConfiguration) -> bool {
        let _turn = self.submitting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.device_lost.load(Ordering::Acquire) {
            return false;
        }
        let s_validation = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let s_oom = self.device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let s_internal = self.device.push_error_scope(wgpu::ErrorFilter::Internal);
        surface.configure(&self.device, config);
        // Pop in strict reverse push order so nested thread-local error scopes always balance.
        let e_internal = pollster::block_on(s_internal.pop());
        let e_oom = pollster::block_on(s_oom.pop());
        let e_validation = pollster::block_on(s_validation.pop());
        if let Some(err) = e_internal.or(e_oom).or(e_validation) {
            record_gpu_error(&self.uncaptured_errors, &self.gpu_error, &err);
            return false;
        }
        !self.device_lost.load(Ordering::Acquire)
    }

    /// Presents an acquired preview frame while holding `submitting`: `wgpu::Queue::present`
    /// submits a transition to `PRESENT` on the queue, so holding the lock prevents it from racing
    /// `configure`'s `maintain(Wait)` on another preview or resize (`GpuWaitTimeout`).
    pub(crate) fn present_surface(&self, frame: wgpu::SurfaceTexture) {
        let _turn = self.submitting.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.queue.present(frame);
    }

    /// Opens the system's graphics card, headless (no window needed).
    pub fn new() -> Result<Self, AvError> {
        // One search for a card at a time in the process (see `one_card_search`).
        let (instance, adapter) = {
            let _one = crate::diagnostics_probe::one_card_search();
            pollster::block_on(Self::card())?
        };
        pollster::block_on(Self::open_on(instance, adapter))
    }

    /// The graphics card. On Windows Direct3D 12 first: it's what Windows presents a window's
    /// picture with (the preview, a child window over the web page), where Vulkan's swap chains
    /// over another app's window (WebView2) are left to each driver; any other backend after.
    async fn card() -> Result<(wgpu::Instance, wgpu::Adapter), AvError> {
        #[cfg(target_os = "windows")]
        {
            let mut d = wgpu::InstanceDescriptor::new_without_display_handle();
            d.backends = wgpu::Backends::DX12;
            let instance = wgpu::Instance::new(d);
            // The fast card when there are two: Windows' first is often a laptop's built-in Intel
            // one, which drew and read back each 1080p60 frame in 22-34 ms against 4.6 ms on its
            // GTX 1650 Ti (recordings fell to 24-38 fps).
            let fast = wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                ..Default::default()
            };
            match instance.request_adapter(&fast).await {
                Ok(a) => {
                    tracing::info!(card = %a.get_info().name, "Ferrocore draws on this card");
                    return Ok((instance, a));
                }
                Err(e) => tracing::info!(error = %e, "no Direct3D 12 card: trying the others"),
            }
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions::default())
            .await
            .map_err(|e| AvError::NoGpu(e.to_string()))?;
        Ok((instance, adapter))
    }

    async fn open_on(instance: wgpu::Instance, adapter: wgpu::Adapter) -> Result<Self, AvError> {
        // Every texture is seen two ways (linear and as stored), which basic OpenGL can't do.
        if !adapter.get_downlevel_capabilities().flags.contains(wgpu::DownlevelFlags::VIEW_FORMATS) {
            return Err(AvError::NoGpu(format!(
                "{} can't show a picture both linear and as stored; a Metal, D3D12 or Vulkan graphics card is needed",
                adapter.get_info().name
            )));
        }
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor { label: Some("ferrocore"), ..Default::default() })
            .await
            .map_err(|e| AvError::NoGpu(e.to_string()))?;
        // A graphics card error is logged, never the end of the app: the frame it hit is lost,
        // the engine draws the next (wgpu would otherwise panic on the thread it happened on).
        let gpu_error = std::sync::Arc::new(Mutex::new(None::<String>));
        let error_count = std::sync::Arc::new(AtomicU64::new(0));
        let device_lost = std::sync::Arc::new(AtomicBool::new(false));
        {
            let gpu_error = gpu_error.clone();
            let error_count = error_count.clone();
            device.on_uncaptured_error(std::sync::Arc::new(move |e: wgpu::Error| {
                record_gpu_error(&error_count, &gpu_error, &e);
            }));
        }
        {
            let device_lost = device_lost.clone();
            let gpu_error = gpu_error.clone();
            device.set_device_lost_callback(move |reason, message| {
                device_lost.store(true, Ordering::Release);
                if reason != wgpu::DeviceLostReason::Destroyed {
                    let summary = collapse_whitespace(&message);
                    tracing::error!(?reason, "the graphics card device was lost: {summary}");
                    *gpu_error.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(format!("The graphics card stopped ({summary}). Stop and start the Studio."));
                }
            });
        }
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("draw"),
            source: wgpu::ShaderSource::Wgsl(include_str!("draw.wgsl").into()),
        });
        let entry = |binding, visibility, ty| wgpu::BindGroupLayoutEntry { binding, visibility, ty, count: None };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("item"),
            entries: &[
                entry(
                    0,
                    wgpu::ShaderStages::VERTEX_FRAGMENT,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(
                    1,
                    wgpu::ShaderStages::FRAGMENT,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                ),
                entry(2, wgpu::ShaderStages::FRAGMENT, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("item"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let sampler = |filter| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("pick"),
                address_mode_u: wgpu::AddressMode::ClampToEdge,
                address_mode_v: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter,
                min_filter: filter,
                ..Default::default()
            })
        };
        let bilinear = sampler(wgpu::FilterMode::Linear);
        let point = sampler(wgpu::FilterMode::Nearest);
        let transition_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("transition"),
            source: wgpu::ShaderSource::Wgsl(include_str!("transition.wgsl").into()),
        });
        let tex = |binding| {
            entry(
                binding,
                wgpu::ShaderStages::FRAGMENT,
                wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
            )
        };
        let transition_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("transition"),
            entries: &[
                entry(
                    0,
                    wgpu::ShaderStages::FRAGMENT,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                tex(1),
                tex(2),
                tex(3),
                entry(4, wgpu::ShaderStages::FRAGMENT, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
            ],
        });
        let transition_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("transition"),
            bind_group_layouts: &[Some(&transition_layout)],
            ..Default::default()
        });
        let effect_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("effect"),
            entries: &[
                entry(
                    0,
                    wgpu::ShaderStages::VERTEX_FRAGMENT,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                tex(1),
                entry(2, wgpu::ShaderStages::FRAGMENT, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
                tex(3),
                entry(
                    4,
                    wgpu::ShaderStages::FRAGMENT,
                    wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D3,
                        multisampled: false,
                    },
                ),
                tex(5),
            ],
        });
        let effect_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("effect"),
            bind_group_layouts: &[Some(&effect_layout)],
            ..Default::default()
        });
        let blank = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("blank"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: GAMMA,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[LINEAR],
        });
        let blank_cube = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("blank cube"),
            size: wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: GAMMA,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let effect_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("effects"),
            source: wgpu::ShaderSource::Wgsl(include_str!("effects.wgsl").into()),
        });
        let conv = |entry: &str, format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_full"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some(entry),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let nv12 = (conv("fs_y", wgpu::TextureFormat::R8Unorm), conv("fs_uv", wgpu::TextureFormat::Rg8Unorm));
        let c = Self {
            gpu_error,
            instance,
            adapter,
            preview_pipelines: Mutex::new(HashMap::new()),
            submitting: Mutex::new(()),
            device_lost,
            uncaptured_errors: error_count,
            #[cfg(test)]
            force_full_shadow: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            small_shadows: std::sync::atomic::AtomicU64::new(0),
            uploads: Mutex::new(HashMap::new()),
            upload_rev: AtomicU64::new(0),
            kept: Mutex::new(Vec::new()),
            preview_rest: std::sync::atomic::AtomicU8::new(0),
            staging: Mutex::new(HashMap::new()),
            rigs: Mutex::new(Vec::new()),
            #[cfg(target_os = "macos")]
            surfaces: Mutex::new(Vec::new()),
            #[cfg(target_os = "macos")]
            surfaces_on: AtomicBool::new(surfaces_default()),
            #[cfg(test)]
            after_submit: Mutex::new(None),
            nv12,
            yuv_in: std::sync::OnceLock::new(),
            planes: Mutex::new(HashMap::new()),
            effect_module,
            effect_layout,
            effect_pipeline_layout,
            blank,
            blank_cube,
            luts: Mutex::new(HashMap::new()),
            effect_pipelines: Mutex::new(HashMap::new()),
            custom_pipelines: Mutex::new(CustomPipelineCache::default()),
            transition_module,
            transition_layout,
            transition_pipeline_layout,
            transition_pipelines: Mutex::new(HashMap::new()),
            device,
            queue,
            module,
            layout,
            pipeline_layout,
            pipelines: Mutex::new(HashMap::new()),
            pool: Arc::default(),
            metal_alpha: cfg!(target_os = "macos"),
            bilinear,
            point,
        };
        c.warm_up();
        Ok(c)
    }

    /// Builds the pipelines that were made the first time something used them, so that first use
    /// is no slower than the next: a swipe's built mid-transition cost 85 ms (a late frame and a
    /// hole in the stream, the first time each of a swipe and a slide was used, 20 Nov). The
    /// transitions' and the filters' shaders, and the plain picture's.
    fn warm_up(&self) {
        let began = std::time::Instant::now();
        for (entry, linear) in TRANSITION_PIPELINES {
            let _ = self.transition_pipeline(entry, linear);
        }
        for entry in EFFECT_ENTRIES {
            for linear in [false, true] {
                let _ = self.effect_pipeline(entry, linear);
            }
        }
        for linear in [false, true] {
            let _ = self.pipeline(Shader::Default, Blend::Normal, linear);
        }
        tracing::debug!(ms = began.elapsed().as_millis() as u64, "the compositor's pipelines are built");
    }

    /// Which libobs renderer's alpha blending to match: Metal's (the Mac's default here) or
    /// D3D11's and OpenGL's. They differ only in a picture's alpha under Subtract, Lighten and
    /// Darken, which shows when the scene is drawn inside another.
    pub fn match_libobs_metal(&mut self, metal: bool) {
        if self.metal_alpha != metal {
            self.metal_alpha = metal;
            self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.transition_pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.warm_up();
        }
    }

    fn pipeline(&self, shader: Shader, blend: Blend, linear: bool) -> wgpu::RenderPipeline {
        let key = (shader, blend, linear);
        let mut cache = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry(key)
            .or_insert_with(|| {
                self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(shader.entry()),
                    layout: Some(&self.pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.module,
                        entry_point: Some("vs"),
                        buffers: &[Some(wgpu::VertexBufferLayout {
                            array_stride: 16,
                            step_mode: wgpu::VertexStepMode::Vertex,
                            attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2],
                        })],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.module,
                        entry_point: Some(shader.entry()),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: if linear { LINEAR } else { GAMMA },
                            blend: Some(blend_state(blend, self.metal_alpha)),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    /// Draws a scene on a clear canvas → its RGBA rows (premultiplied, sRGB), as libobs's
    /// screenshot of a scene gives them.
    pub fn render(&self, scene: &Scene) -> Result<Vec<u8>, AvError> {
        check_size(scene.width, scene.height)?;
        self.validate(&scene.items)?;
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let target = self.target(scene.width, scene.height, wgpu::TextureUsages::COPY_SRC);
        self.clear(&mut enc, &target);
        self.draw_items(&mut enc, &target, &scene.items, &Affine::IDENTITY)?;
        self.read_back(enc, &target.texture, scene.width, scene.height)
    }

    /// Draws two scenes mid-transition, as libobs's transition plugins do → RGBA rows.
    pub fn render_transition(&self, tr: &Transition) -> Result<Vec<u8>, AvError> {
        let (w, h) = (tr.from.width, tr.from.height);
        check_size(w, h)?;
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let canvas = self.target(w, h, wgpu::TextureUsages::COPY_SRC);
        self.transition_into(&mut enc, &canvas, tr)?;
        self.read_back(enc, &canvas.texture, w, h)
    }

    /// The same → NV12, for the encoders.
    pub fn render_transition_nv12(&self, tr: &Transition) -> Result<Nv12, AvError> {
        let (w, h) = (tr.from.width, tr.from.height);
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(AvError::BadSize(w, h));
        }
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let rig = self.rig(w, h);
        self.clear(&mut enc, &rig.canvas);
        self.transition_into(&mut enc, &rig.canvas, tr)?;
        self.nv12_out(enc, rig)
    }

    pub(crate) fn transition_into(
        &self,
        enc: &mut wgpu::CommandEncoder,
        canvas: &Target,
        tr: &Transition,
    ) -> Result<(), AvError> {
        let (w, h) = (tr.from.width, tr.from.height);
        check_size(w, h)?;
        self.validate(&tr.from.items)?;
        self.validate(&tr.to.items)?;
        if let TransitionKind::LumaWipe { luma, .. } = &tr.kind {
            self.validate(&[Item::picture(luma.clone(), Default::default())])?;
        }
        self.clear(enc, canvas);
        let t = tr.t.clamp(0.0, 1.0);
        // Each scene drawn on its own at the canvas's size (libobs's render_child; a scene of
        // another size is placed top left, as its default "shrink only" scaling leaves it).
        let draw = |enc: &mut wgpu::CommandEncoder, s: &Scene| -> Result<Target, AvError> {
            let target = self.pooled_target(w, h);
            self.clear(enc, &target);
            self.draw_items(enc, &target, &s.items, &Affine::IDENTITY)?;
            Ok(target)
        };
        if tr.kind == TransitionKind::Cut || t <= 0.0 || t >= 1.0 {
            let s = if t >= 1.0 || (tr.kind == TransitionKind::Cut && t > 0.0) { &tr.to } else { &tr.from };
            self.draw_items(enc, canvas, &s.items, &Affine::IDENTITY)?;
            return Ok(());
        }
        let a = draw(enc, &tr.from)?;
        let b = draw(enc, &tr.to)?;
        let luma_tex;
        // (entry point, textures and target seen linearly, t, softness, invert, a_dir, b_dir,
        // colour, which textures as a and b, the luma picture)
        let mut u = [0f32; 12];
        let (entry, linear, first, second, luma): (&'static str, bool, &Target, &Target, Option<&wgpu::Texture>) =
            match &tr.kind {
                TransitionKind::Fade | TransitionKind::Move => {
                    u[0] = t;
                    ("fs_fade", false, &a, &b, None)
                }
                TransitionKind::FadeToColor { rgb, switch_point } => {
                    let sp = switch_point.clamp(0.0, 1.0);
                    let swp = if t < sp { smoothstep(0.0, sp, t) } else { 1.0 - smoothstep(sp, 1.0, t) };
                    u[0] = swp;
                    u[8..12].copy_from_slice(&[
                        f32::from(rgb[0]) / 255.0,
                        f32::from(rgb[1]) / 255.0,
                        f32::from(rgb[2]) / 255.0,
                        1.0,
                    ]);
                    ("fs_fade_to_color", false, if t < sp { &a } else { &b }, &b, None)
                }
                TransitionKind::Slide(dir) => {
                    let e = cubic_ease_in_out(t);
                    let (dx, dy) = dir.vector();
                    u[4..8].copy_from_slice(&[dx * e, dy * e, dx * (1.0 - e), dy * (1.0 - e)]);
                    ("fs_slide", true, &a, &b, None)
                }
                TransitionKind::Swipe { direction, swipe_in } => {
                    let e = cubic_ease_in_out(t);
                    let (mut dx, mut dy) = direction.vector();
                    if *swipe_in {
                        (dx, dy) = (-dx, -dy);
                    }
                    let k = if *swipe_in { 1.0 - e } else { e };
                    u[4..6].copy_from_slice(&[dx * k, dy * k]);
                    if *swipe_in { ("fs_swipe", true, &b, &a, None) } else { ("fs_swipe", true, &a, &b, None) }
                }
                TransitionKind::LumaWipe { luma, invert, softness } => {
                    u[0] = t;
                    u[1] = *softness;
                    u[2] = if *invert { 1.0 } else { 0.0 };
                    luma_tex = self.new_picture(luma);
                    ("fs_luma", true, &a, &b, Some(&luma_tex))
                }
                // Drawn above as one scene; here only for completeness.
                TransitionKind::Cut => {
                    u[0] = 1.0;
                    ("fs_fade", false, &a, &b, None)
                }
            };
        let ubuf = self.buffer(&floats(&u), wgpu::BufferUsages::UNIFORM);
        fn pick(t: &Target, linear: bool) -> &wgpu::TextureView {
            if linear { &t.linear } else { &t.gamma }
        }
        let luma_view = luma.map(|l| view(l, GAMMA));
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transition"),
            layout: &self.transition_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(pick(first, linear)) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(pick(second, linear)) },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(luma_view.as_ref().unwrap_or(pick(first, linear))),
                },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
            ],
        });
        let pipeline = self.transition_pipeline(entry, linear);
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("transition"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: pick(canvas, linear),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..4, 0..1);
        }
        Ok(())
    }

    /// How many transition pipelines exist. A test's way of seeing that none is built when a
    /// transition is first used (they are built when the compositor is).
    #[doc(hidden)]
    pub fn transition_pipeline_count(&self) -> usize {
        self.transition_pipelines.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn transition_pipeline(&self, entry: &'static str, linear: bool) -> wgpu::RenderPipeline {
        let mut cache = self.transition_pipelines.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry((entry, linear))
            .or_insert_with(|| {
                self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&self.transition_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.transition_module,
                        entry_point: Some("vs"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.transition_module,
                        entry_point: Some(entry),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: if linear { LINEAR } else { GAMMA },
                            // libobs draws transitions with blending one, inverse source alpha.
                            blend: Some(blend_state(Blend::Normal, self.metal_alpha)),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    pub(crate) fn target(&self, width: u32, height: u32, extra: wgpu::TextureUsages) -> Target {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("canvas"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: GAMMA,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | extra,
            view_formats: &[LINEAR],
        });
        Target {
            linear: view(&texture, LINEAR),
            gamma: view(&texture, GAMMA),
            texture,
            width,
            height,
            home: None,
            linear_out: false,
        }
    }

    /// A filter chain's texture: one kept from an earlier frame when there is one (not cleared:
    /// the chain clears it before drawing), else a new one that comes back to the pool when dropped.
    pub(crate) fn pooled_target(&self, width: u32, height: u32) -> Target {
        use std::sync::atomic::Ordering::Relaxed;
        if self.pool.pool_off.load(Relaxed) {
            self.pool.created.fetch_add(1, Relaxed);
            return self.target(width, height, wgpu::TextureUsages::empty());
        }
        // Safe intra-encoder reuse: targets dropped earlier in this thread's open `ChainScope`
        // have finished their final read in this command buffer, so this same thread can reuse
        // them without exposing them to other threads before `submit`.
        let local = if SCOPES.try_with(std::cell::Cell::get).unwrap_or(0) > 0 {
            DEFERRED_FREE
                .try_with(|d| {
                    let mut list = d.borrow_mut();
                    list.iter()
                        .rposition(|(p, sz, _)| *sz == (width, height) && Arc::ptr_eq(p, &self.pool))
                        .map(|i| list.swap_remove(i).2)
                })
                .ok()
                .flatten()
        } else {
            None
        };
        let got = local.or_else(|| {
            self.pool.free.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&(width, height)).and_then(Vec::pop)
        });
        match got {
            Some((texture, linear, gamma)) => {
                self.pool.reused.fetch_add(1, Relaxed);
                Target { texture, linear, gamma, width, height, home: Some(self.pool.clone()), linear_out: false }
            }
            None => {
                self.pool.created.fetch_add(1, Relaxed);
                let mut t = self.target(width, height, wgpu::TextureUsages::empty());
                t.home = Some(self.pool.clone());
                t
            }
        }
    }

    /// (textures made new, reused from the pool, filter chains shared between items) since the
    /// start: what the pool saves, for measuring.
    #[doc(hidden)]
    pub fn texture_stats(&self) -> (u64, u64, u64) {
        use std::sync::atomic::Ordering::Relaxed;
        (self.pool.created.load(Relaxed), self.pool.reused.load(Relaxed), self.pool.shared.load(Relaxed))
    }

    /// Switches the texture pool and the sharing of identical chains off (`true`), as they were
    /// before: for measuring.
    #[doc(hidden)]
    pub fn set_filter_savings_off(&self, off: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        self.pool.pool_off.store(off, Relaxed);
        self.pool.share_off.store(off, Relaxed);
    }

    pub(crate) fn clear(&self, enc: &mut wgpu::CommandEncoder, t: &Target) {
        enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &t.gamma,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
    }

    pub(crate) fn draw_items(
        &self,
        enc: &mut wgpu::CommandEncoder,
        target: &Target,
        items: &[Item],
        parent: &Affine,
    ) -> Result<(), AvError> {
        for item in items {
            self.draw_item(enc, target, item, parent)?;
        }
        Ok(())
    }

    /// libobs's `render_item`.
    fn draw_item(
        &self,
        enc: &mut wgpu::CommandEncoder,
        target: &Target,
        item: &Item,
        parent: &Affine,
    ) -> Result<(), AvError> {
        let (src, w, h, linear) = if item.effects.is_empty() {
            match &item.content {
                Content::Picture(p) => (Src::Pic(p), p.width, p.height, item.linear),
                Content::Uploaded { id, width, height, premultiplied } => {
                    (Src::Up(*id, *premultiplied), *width, *height, item.linear)
                }
                Content::Scene(s) => (Src::Items(&s.items), s.width, s.height, true),
                Content::Group { width, height, items } => (Src::Items(items), *width, *height, true),
            }
        } else {
            // Mix the chain's output in the same colour space that the last executed pass wrote
            // into `t` (linear when Ferrocast/OBS filters ran in linear light, gamma otherwise).
            let t = self.chain_for(enc, item)?;
            let (w, h, linear) = (t.width, t.height, t.linear_out);
            (Src::Tex(t), w, h, linear)
        };
        if w == 0 || h == 0 {
            return Ok(());
        }
        let p = &item.placement;
        let (cw, ch) = cropped(w, h, p.crop);
        if cw == 0 || ch == 0 {
            return Ok(());
        }
        // A shadow drawn outside the box: placed as the picture without it, the shadow around
        // (as much of it as is left after the filters; `Effect::placed_size` uses the same).
        let base = match &item.content {
            Content::Picture(p) => (p.width, p.height),
            Content::Uploaded { width, height, .. } => (*width, *height),
            Content::Scene(s) => (s.width, s.height),
            Content::Group { width, height, .. } => (*width, *height),
        };
        let [l, t, r, b] = Effect::outside_sides(&item.effects, base.0, base.1);
        let m = if l + r + t + b > 0 && w > l + r && h > t + b {
            Affine::translate(-(l as f32), -(t as f32)).then(&draw_transform(p, w - l - r, h - t - b)).then(parent)
        } else {
            draw_transform(p, w, h).then(parent)
        };
        let texrender = p.crop.iter().any(|c| *c > 0)
            || item.filter != Filter::Disable
            || item.srgb_off
            || item.blend != Blend::Normal
            || item.opacity < 1.0
            || matches!(item.content, Content::Scene(_));

        if !texrender {
            return self.draw_src(enc, target, &src, &m, w, h, linear);
        }

        // Drawn into a texture of its cropped size first, moved up and left by the crop.
        let tr = self.pooled_target(cw, ch);
        self.clear(enc, &tr);
        let shift = Affine::translate(-(p.crop[0] as f32), -(p.crop[1] as f32));
        self.draw_src(enc, &tr, &src, &shift, w, h, linear)?;

        // Then drawn with the scale filter and the blend mode (render_item_texture).
        let (sx, sy) = output_scale(p, w, h);
        let shader = scale_shader(item.filter, sx, sy);
        let linear = !item.srgb_off;
        self.quad(
            enc,
            target,
            &Quad {
                corners: corners(&m, cw as f32, ch as f32),
                view: if linear { &tr.linear } else { &tr.gamma },
                size: (cw, ch),
                shader,
                blend: item.blend,
                linear,
                straight: false,
                point: item.filter == Filter::Point,
                opacity: item.opacity.clamp(0.0, 1.0),
            },
        );
        Ok(())
    }

    /// Draws what an item shows through `m`: a w×h picture or texture, or its items.
    #[allow(clippy::too_many_arguments)]
    fn draw_src(
        &self,
        enc: &mut wgpu::CommandEncoder,
        target: &Target,
        src: &Src<'_>,
        m: &Affine,
        w: u32,
        h: u32,
        linear: bool,
    ) -> Result<(), AvError> {
        let quad = |enc: &mut wgpu::CommandEncoder, v: &wgpu::TextureView, straight: bool| {
            self.quad(
                enc,
                target,
                &Quad {
                    corners: corners(m, w as f32, h as f32),
                    view: v,
                    size: (w, h),
                    shader: Shader::Default,
                    blend: Blend::Normal,
                    linear,
                    straight,
                    point: false,
                    opacity: 1.0,
                },
            );
        };
        match src {
            Src::Pic(pic) => {
                let tex = self.new_picture(pic);
                quad(enc, &view(&tex, if linear { LINEAR } else { GAMMA }), !pic.premultiplied);
            }
            Src::Up(id, premultiplied) => {
                let tex = self.uploaded(*id)?;
                quad(enc, &view(&tex, if linear { LINEAR } else { GAMMA }), !premultiplied);
            }
            Src::Tex(t) => quad(enc, if linear { &t.linear } else { &t.gamma }, false),
            Src::Items(items) => self.draw_items(enc, target, items, m)?,
        }
        Ok(())
    }

    /// An item's filter chain's result: the one an item with the same uploaded picture and the
    /// same filters already made this render, else made now.
    fn chain_for(&self, enc: &mut wgpu::CommandEncoder, item: &Item) -> Result<Arc<Target>, AvError> {
        use std::sync::atomic::Ordering::Relaxed;
        let key = match &item.content {
            Content::Uploaded { id, width, height, premultiplied }
                if !self.pool.share_off.load(Relaxed) && SCOPES.with(std::cell::Cell::get) > 0 =>
            {
                self.chain_revs(*id, &item.effects).map(|revs| ChainKey {
                    id: *id,
                    revs,
                    size: (*width, *height),
                    premultiplied: *premultiplied,
                    linear: item.linear,
                    effects: item.effects.clone(),
                })
            }
            _ => None,
        };
        if let Some(k) = &key {
            let mine = CHAINS.with(|c| c.borrow().iter().find(|(o, _)| o.same(k)).map(|(_, t)| t.clone()));
            if let Some(t) = mine {
                self.pool.shared.fetch_add(1, Relaxed);
                return Ok(t);
            }
            let kept = {
                let mut all = self.kept.lock().unwrap_or_else(|e| e.into_inner());
                all.iter_mut().find(|o| o.key.same(k)).map(|o| {
                    o.used = std::time::Instant::now();
                    o.target.clone()
                })
            };
            if let Some(t) = kept {
                self.pool.shared.fetch_add(1, Relaxed);
                // Held until this render's own submit (the scope's end).
                CHAINS.with(|c| c.borrow_mut().push((k.clone(), t.clone())));
                return Ok(t);
            }
        }
        let t = Arc::new(self.apply_effects(enc, item)?);
        if let Some(k) = key {
            CHAINS.with(|c| c.borrow_mut().push((k, t.clone())));
        }
        Ok(t)
    }

    /// The numbers of the pictures an item's filters are drawn from now: the source's own, then
    /// each mask's. None when one isn't there (the drawing says so).
    fn chain_revs(&self, id: u64, effects: &[Effect]) -> Option<Vec<u64>> {
        let ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        std::iter::once(id)
            .chain(effects.iter().filter_map(|e| match e {
                Effect::Cutout { mask, .. } => Some(*mask),
                Effect::Mask { image, .. } => Some(*image),
                _ => None,
            }))
            .map(|id| ups.get(&id).map(|u| u.rev))
            .collect()
    }

    /// Keeps what this thread's render made for the next frames and the other threads. Only
    /// after its work was submitted (see `KeptChain`).
    pub(crate) fn keep_chains(&self) {
        let now = std::time::Instant::now();
        let mut old = Vec::new();
        {
            let mut all = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            CHAINS.with(|c| {
                for (k, t) in c.borrow().iter().filter(|(k, _)| k.lasts()) {
                    if !all.iter().any(|o| o.key.same(k)) {
                        all.push(KeptChain { key: k.clone(), target: t.clone(), used: now });
                    }
                }
            });
            let mut i = 0;
            while i < all.len() {
                if now.duration_since(all[i].used) > CHAIN_UNUSED {
                    old.push(all.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            while all.len() > CHAINS_KEPT {
                let Some(i) = (0..all.len()).min_by_key(|&i| all[i].used) else { break };
                old.push(all.swap_remove(i));
            }
        }
        // Let go outside the lock (their textures go back to the pool).
        drop(old);
    }

    /// Runs an item's filters (libobs's filter chain): its picture drawn raw into a texture, then
    /// each filter into the next, as big as it draws.
    fn apply_effects(&self, enc: &mut wgpu::CommandEncoder, item: &Item) -> Result<Target, AvError> {
        let (w, h) = item.content.size();
        let mut cur = self.pooled_target(w.max(1), h.max(1));
        self.clear(enc, &cur);
        // The picture goes in as the first filter reads it: linear for OBS's, raw for ours.
        // Each filter runs in linear light (OBS's v2 kinds always; Ferrocast's own when the item
        // mixes in linear light, as pictures, cameras and colours do), so the picture stays
        // premultiplied in one way through the chain: ours premultiplied in gamma and then drawn
        // as linear came out darker on anything see-through, and the order of filters changed
        // the result (peer, 18 Nov).
        let in_linear = |e: &Effect| e.linear() || (item.linear && !matches!(e, Effect::Custom { .. }));
        let is_drawn = |e: &&Effect| !matches!(e, Effect::Freeze | Effect::Delay { .. });
        let first_linear = item.effects.iter().find(is_drawn).map_or(item.linear, in_linear);
        let mut cur_linear = match &item.content {
            Content::Scene(_) | Content::Group { .. } => true,
            _ => first_linear,
        };
        let base = if first_linear { LINEAR } else { GAMMA };
        match &item.content {
            Content::Picture(p) => {
                let tex = self.new_picture(p);
                self.quad(
                    enc,
                    &cur,
                    &Quad {
                        corners: corners(&Affine::IDENTITY, w as f32, h as f32),
                        view: &view(&tex, base),
                        size: (w, h),
                        shader: Shader::Default,
                        blend: Blend::Normal,
                        linear: first_linear,
                        straight: !p.premultiplied,
                        point: false,
                        opacity: 1.0,
                    },
                );
            }
            Content::Uploaded { id, premultiplied, .. } => {
                let tex = self.uploaded(*id)?;
                self.quad(
                    enc,
                    &cur,
                    &Quad {
                        corners: corners(&Affine::IDENTITY, w as f32, h as f32),
                        view: &view(&tex, base),
                        size: (w, h),
                        shader: Shader::Default,
                        blend: Blend::Normal,
                        linear: first_linear,
                        straight: !premultiplied,
                        point: false,
                        opacity: 1.0,
                    },
                );
            }
            Content::Scene(s) => self.draw_items(enc, &cur, &s.items, &Affine::IDENTITY)?,
            Content::Group { items, .. } => self.draw_items(enc, &cur, items, &Affine::IDENTITY)?,
        }
        for e in &item.effects {
            // Freeze only holds the picture (the engine stops taking new ones): nothing to draw.
            if matches!(e, Effect::Freeze | Effect::Delay { .. }) {
                continue;
            }
            // A shader effect of one's own that can't run is left out (the picture as it was).
            let custom = match e {
                Effect::Custom { code, .. } => match self.custom_pipeline(code) {
                    Some(p) => Some(p),
                    None => continue,
                },
                _ => None,
            };
            let pad = e.pad();
            let (ow, oh) = e.out_size(cur.width, cur.height);
            check_size(ow, oh)?;
            let small = match e {
                Effect::BlurArea { pixelate: false, strength, .. } if blur_halvings(*strength) > 0 => {
                    Some(self.blurred_small(enc, &cur, *strength, in_linear(e)))
                }
                _ => None,
            };
            // A wide shadow, as a wide blur, is made at a smaller size (the same look).
            let small_shadow = match e {
                Effect::Shadow { blur, .. } if blur_halvings(*blur) > 0 && !self.full_shadow() => {
                    Some(self.shadow_small(enc, &cur, pad, *blur, in_linear(e)))
                }
                _ => None,
            };
            let next = self.pooled_target(ow, oh);
            self.clear(enc, &next);
            let lin = in_linear(e);
            // A colour picked (straight sRGB) is mixed as the picture is: in linear light there.
            let picked = |c: &[f32; 4]| {
                if lin { [srgb_to_linear(c[0]), srgb_to_linear(c[1]), srgb_to_linear(c[2]), c[3]] } else { *c }
            };
            let (mut q, mut r, mut m) = ([0f32; 4], [0f32; 4], [0f32; 16]);
            let mut second: Option<wgpu::Texture> = None;
            let mut cube: Option<wgpu::Texture> = None;
            let mut third_target: Option<Target> = None;
            let (entry, p, color) = match e {
                Effect::Custom { params, elapsed_ms, .. } => {
                    q = *params;
                    ("fx_fs", [shader_time_s(*elapsed_ms), 0.0, 0.0, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::RoundedCorners { radius } => ("fs_rounded", [*radius, 0.0, 0.0, 0.0, 0.0, 0.0], [0.0; 4]),
                Effect::Border { width, rgba, radius } => {
                    ("fs_border", [*width, *radius, 0.0, 0.0, 0.0, 0.0], picked(rgba))
                }
                Effect::Shadow { rgba, x, y, .. } if small_shadow.is_some() => {
                    second = small_shadow.as_ref().map(|t| t.texture.clone());
                    ("fs_shadow_over", [0.0, *x, *y, 0.0, 0.0, 0.0], picked(rgba))
                }
                Effect::Shadow { rgba, blur, x, y, .. } => ("fs_shadow", [*blur, *x, *y, 0.0, 0.0, 0.0], picked(rgba)),
                Effect::Shape { shape, feather, stretch } => {
                    ("fs_shape", [*shape as f32, *feather, if *stretch { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::BlurArea { strength, area, .. } if small.is_some() => {
                    second = small.as_ref().map(|t| t.texture.clone());
                    ("fs_blur_over", [0.0, *strength, area[0], area[1], area[2], area[3]], [0.0; 4])
                }
                Effect::BlurArea { pixelate, strength, area } => (
                    "fs_blur_area",
                    [if *pixelate { 1.0 } else { 0.0 }, *strength, area[0], area[1], area[2], area[3]],
                    [0.0; 4],
                ),
                Effect::Look { look, strength } => {
                    ("fs_look", [*look as f32, *strength, if lin { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::Adjust { exposure, contrast, highlights, shadows, saturation, vibrance, temperature, tint } => {
                    let pct = |v: f32| v.clamp(-100.0, 100.0) / 100.0;
                    q = [pct(*temperature), pct(*tint), 0.0, 0.0];
                    (
                        "fs_adjust",
                        [
                            exposure.clamp(-3.0, 3.0),
                            pct(*contrast),
                            pct(*highlights),
                            pct(*shadows),
                            pct(*saturation),
                            pct(*vibrance),
                        ],
                        [0.0; 4],
                    )
                }
                Effect::ChromaKey { key, similarity, smoothness, spill, opacity, contrast, brightness, gamma } => {
                    let k = [f32::from(key[0]) / 255.0, f32::from(key[1]) / 255.0, f32::from(key[2]) / 255.0, 1.0];
                    let dot = |v: [f32; 4]| k[0] * v[0] + k[1] * v[1] + k[2] * v[2] + k[3] * v[3];
                    q = [
                        dot([-0.100644, -0.338572, 0.439216, 0.501961]),
                        dot([0.439216, -0.398942, -0.040274, 0.501961]),
                        1.0 / cur.width as f32,
                        1.0 / cur.height as f32,
                    ];
                    r = [similarity / 1000.0, smoothness / 1000.0, spill / 1000.0, *opacity];
                    (
                        "fs_chroma_key",
                        [obs_contrast(*contrast), *brightness, obs_gamma(*gamma), 0.0, 0.0, 0.0],
                        [0.0; 4],
                    )
                }
                Effect::ColorKey { key, similarity, smoothness, opacity, contrast, brightness, gamma } => {
                    q = [f32::from(key[0]) / 255.0, f32::from(key[1]) / 255.0, f32::from(key[2]) / 255.0, 1.0];
                    r = [similarity / 1000.0, smoothness / 1000.0, *opacity, 0.0];
                    ("fs_color_key", [obs_contrast(*contrast), *brightness, obs_gamma(*gamma), 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::LumaKey { max, min, max_smooth, min_smooth } => {
                    r = [*max, *min, *max_smooth, *min_smooth];
                    ("fs_luma_key", [0.0; 6], [0.0; 4])
                }
                Effect::Sharpen { sharpness } => ("fs_sharpen", [*sharpness, 0.0, 0.0, 0.0, 0.0, 0.0], [0.0; 4]),
                // Skipped above, before a target is made.
                Effect::Freeze | Effect::Delay { .. } => continue,
                Effect::Crop { left, top, .. } => {
                    ("fs_crop", [*left as f32, *top as f32, 0.0, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::Lut { lut, amount, passthrough_alpha } => {
                    let t = self.lut_texture(lut);
                    let tech = if lut.one_d {
                        second = Some(t);
                        0.0
                    } else {
                        cube = Some(t);
                        if !lut.full_domain() {
                            4.0
                        } else if *amount < 1.0 {
                            3.0
                        } else if *passthrough_alpha {
                            1.0
                        } else {
                            2.0
                        }
                    };
                    let (scale, offset) = lut.scale_offset();
                    q = [scale[0], scale[1], scale[2], 0.0];
                    r = [offset[0], offset[1], offset[2], 0.0];
                    let (lo, hi) = (lut.domain_min, lut.domain_max);
                    m[..3].copy_from_slice(&lo);
                    m[4..7].copy_from_slice(&hi);
                    ("fs_lut", [tech, *amount, 0.0, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::Scroll { speed_x, speed_y, looping, elapsed_ms, .. } => {
                    let (bw, bh) = (cur.width as f32, cur.height as f32);
                    let (ox, oy) = scroll_offset(*speed_x / bw, *speed_y / bh, *elapsed_ms, *looping);
                    q = [ow as f32 / bw, oh as f32 / bh, ox, oy];
                    ("fs_scroll", [if *looping { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0, 0.0, 0.0], [0.0; 4])
                }
                Effect::Cutout { mask, blur, blur_px, soft } => {
                    let mask_tex = self.uploaded(*mask)?;
                    if *blur && bokeh_halvings(*blur_px) > 0 && cur.width >= 8 && cur.height >= 8 {
                        let bokeh_bg = self.cutout_bokeh_small(enc, &cur, &mask_tex, *soft, *blur_px, lin);
                        second = Some(mask_tex);
                        third_target = Some(bokeh_bg);
                        ("fs_cutout_over", [1.0, *soft, *blur_px, 0.0, 0.0, 0.0], [0.0; 4])
                    } else {
                        second = Some(mask_tex);
                        ("fs_cutout", [if *blur { 1.0 } else { 0.0 }, *soft, *blur_px, 0.0, 0.0, 0.0], [0.0; 4])
                    }
                }
                Effect::AutoFrame { rect } => {
                    q = sanitize_auto_frame_rect(*rect);
                    ("fs_auto_frame", [0.0; 6], [0.0; 4])
                }
                Effect::Mask { kind, image, rgba, stretch } => {
                    let t = self.uploaded(*image)?;
                    q = mask_mapping((cur.width, cur.height), (t.width(), t.height()), *stretch);
                    second = Some(t);
                    let k = match kind {
                        MaskKind::Alpha => 0.0,
                        MaskKind::Color => 1.0,
                        MaskKind::Multiply => 2.0,
                        MaskKind::Add => 3.0,
                        MaskKind::Subtract => 4.0,
                    };
                    ("fs_mask", [k, 0.0, 0.0, 0.0, 0.0, 0.0], *rgba)
                }
                Effect::ColorCorrection {
                    gamma,
                    contrast,
                    brightness,
                    saturation,
                    hue_shift,
                    opacity,
                    multiply,
                    add,
                } => {
                    m = color_correction_matrix(
                        *contrast,
                        *brightness,
                        *saturation,
                        *hue_shift,
                        *opacity,
                        *multiply,
                        *add,
                    );
                    ("fs_color_correction", [obs_gamma(*gamma), 0.0, 0.0, 0.0, 0.0, 0.0], [0.0; 4])
                }
            };
            let u = [
                cur.width as f32,
                cur.height as f32,
                ow as f32,
                oh as f32,
                pad as f32,
                p[0],
                p[1],
                p[2],
                p[3],
                p[4],
                p[5],
                0.0,
                color[0],
                color[1],
                color[2],
                color[3],
            ]
            .into_iter()
            .chain(q)
            .chain(r)
            .chain(m)
            .collect::<Vec<f32>>();
            let ubuf = self.buffer(&floats(&u), wgpu::BufferUsages::UNIFORM);
            let second = match &second {
                Some(t) => t.create_view(&wgpu::TextureViewDescriptor {
                    format: Some(lut_view_format(t.format(), lin)),
                    ..Default::default()
                }),
                None => view(&self.blank, if lin { LINEAR } else { GAMMA }),
            };
            let cube = match &cube {
                Some(t) => t.create_view(&wgpu::TextureViewDescriptor {
                    format: Some(lut_view_format(t.format(), true)),
                    ..Default::default()
                }),
                None => self.blank_cube.create_view(&Default::default()),
            };
            let blank_third = view(&self.blank, if lin { LINEAR } else { GAMMA });
            let third = match &third_target {
                Some(t) => {
                    if lin {
                        &t.linear
                    } else {
                        &t.gamma
                    }
                }
                None => &blank_third,
            };
            let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("effect"),
                layout: &self.effect_layout,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(if lin { &cur.linear } else { &cur.gamma }),
                    },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&second) },
                    wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&cube) },
                    wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(third) },
                ],
            });
            let pipeline = match custom {
                Some(p) => p,
                None => self.effect_pipeline(entry, lin),
            };
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("effect"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: if lin { &next.linear } else { &next.gamma },
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..4, 0..1);
            }
            cur = next;
            cur_linear = lin;
        }
        cur.linear_out = cur_linear;
        Ok(cur)
    }

    /// `from` blurred by `strength` pixels, a half or a quarter of its size (`blur_halvings`): the
    /// same look as blurring it whole, at a fraction of the samples.
    fn blurred_small(&self, enc: &mut wgpu::CommandEncoder, from: &Target, strength: f32, lin: bool) -> Target {
        let n = blur_halvings(strength);
        let mut cur: Option<Target> = None;
        for _ in 0..n {
            let src = cur.as_ref().unwrap_or(from);
            let next = self.pooled_target(src.width.div_ceil(2), src.height.div_ceil(2));
            self.clear(enc, &next);
            self.plain_effect(enc, "fs_half", lin, src, &next, [0.0; 6]);
            cur = Some(next);
        }
        let src = cur.as_ref().unwrap_or(from);
        let out = self.pooled_target(src.width, src.height);
        self.clear(enc, &out);
        let small = strength / f32::from(1u8 << n);
        self.plain_effect(enc, "fs_blur_area", lin, src, &out, [0.0, small, 0.0, 0.0, 100.0, 100.0]);
        out
    }

    /// The shadow's picture for a wide `blur`: `from`'s see-through-ness grown by `pad`, made a
    /// half or a quarter of its size and blurred there (the radius shrunk with it), in the grown
    /// picture's uv. `fs_shadow_over` puts it under the crisp picture.
    fn shadow_small(&self, enc: &mut wgpu::CommandEncoder, from: &Target, pad: u32, blur: f32, lin: bool) -> Target {
        let n = blur_halvings(blur).max(1);
        let (pw, ph) = (from.width + 2 * pad, from.height + 2 * pad);
        let mut cur = self.pooled_target(pw.div_ceil(2), ph.div_ceil(2));
        self.clear(enc, &cur);
        self.plain_effect(enc, "fs_shadow_half", lin, from, &cur, [pw as f32, ph as f32, pad as f32, 0.0, 0.0, 0.0]);
        for _ in 1..n {
            let next = self.pooled_target(cur.width.div_ceil(2), cur.height.div_ceil(2));
            self.clear(enc, &next);
            self.plain_effect(enc, "fs_half", lin, &cur, &next, [0.0; 6]);
            cur = next;
        }
        let out = self.pooled_target(cur.width, cur.height);
        self.clear(enc, &out);
        self.plain_effect(
            enc,
            "fs_shadow_blur",
            lin,
            &cur,
            &out,
            [blur / f32::from(1u8 << n), 0.0, 0.0, 0.0, 0.0, 0.0],
        );
        #[cfg(test)]
        self.small_shadows.fetch_add(1, Ordering::Relaxed);
        out
    }

    /// Whether wide shadows are drawn whole, as before they were made small (tests compare).
    fn full_shadow(&self) -> bool {
        #[cfg(test)]
        return self.force_full_shadow.load(Ordering::Relaxed);
        #[cfg(not(test))]
        false
    }

    /// Downsampled Portrait Bokeh background pass for wide `blur_px >= 16`: background-masked
    /// first downsample isolates pure background (`alpha=1`) from foreground (`alpha=0`), later
    /// reductions preserve valid background coverage without max-pooled mask erosion, and the
    /// 48-tap bokeh kernel runs at reduced resolution (4x–64x fewer pixels shaded).
    fn cutout_bokeh_small(
        &self,
        enc: &mut wgpu::CommandEncoder,
        from: &Target,
        mask: &wgpu::Texture,
        soft: f32,
        blur_px: f32,
        lin: bool,
    ) -> Target {
        let n = bokeh_halvings(blur_px).max(1);
        let mask_view = mask.create_view(&wgpu::TextureViewDescriptor {
            format: Some(lut_view_format(mask.format(), lin)),
            ..Default::default()
        });
        let (hw, hh) = (from.width.div_ceil(2), from.height.div_ceil(2));
        let mut cur_bg = self.pooled_target(hw, hh);
        self.clear(enc, &cur_bg);
        self.two_tex_effect(
            enc,
            "fs_cutout_half",
            lin,
            if lin { &from.linear } else { &from.gamma },
            (from.width, from.height),
            &mask_view,
            &cur_bg,
            [0.0, soft, 0.0, 0.0, 0.0, 0.0],
        );
        for _ in 1..n {
            let (nw, nh) = (cur_bg.width.div_ceil(2).max(1), cur_bg.height.div_ceil(2).max(1));
            let next_bg = self.pooled_target(nw, nh);
            self.clear(enc, &next_bg);
            self.plain_effect(enc, "fs_cutout_half", lin, &cur_bg, &next_bg, [1.0, soft, 0.0, 0.0, 0.0, 0.0]);
            cur_bg = next_bg;
        }
        let out = self.pooled_target(cur_bg.width, cur_bg.height);
        self.clear(enc, &out);
        let small_radius = blur_px / f32::from(1u8 << n);
        self.plain_effect(enc, "fs_cutout", lin, &cur_bg, &out, [2.0, soft, small_radius, 0.0, 0.0, 0.0]);
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn two_tex_effect(
        &self,
        enc: &mut wgpu::CommandEncoder,
        entry: &'static str,
        lin: bool,
        first_view: &wgpu::TextureView,
        first_size: (u32, u32),
        second_view: &wgpu::TextureView,
        to: &Target,
        p: [f32; 6],
    ) {
        let mut u = vec![first_size.0 as f32, first_size.1 as f32, to.width as f32, to.height as f32, 0.0];
        u.extend(p);
        u.resize(40, 0.0);
        let ubuf = self.buffer(&floats(&u), wgpu::BufferUsages::UNIFORM);
        let blank = view(&self.blank, if lin { LINEAR } else { GAMMA });
        let cube = self.blank_cube.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect"),
            layout: &self.effect_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(first_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(second_view) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&cube) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&blank) },
            ],
        });
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("effect"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: if lin { &to.linear } else { &to.gamma },
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.effect_pipeline(entry, lin));
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..4, 0..1);
    }

    /// One pass of a filter that needs nothing but its picture and six numbers.
    fn plain_effect(
        &self,
        enc: &mut wgpu::CommandEncoder,
        entry: &'static str,
        lin: bool,
        from: &Target,
        to: &Target,
        p: [f32; 6],
    ) {
        let mut u = vec![from.width as f32, from.height as f32, to.width as f32, to.height as f32, 0.0];
        u.extend(p);
        u.resize(40, 0.0);
        let ubuf = self.buffer(&floats(&u), wgpu::BufferUsages::UNIFORM);
        let blank = view(&self.blank, if lin { LINEAR } else { GAMMA });
        let cube = self.blank_cube.create_view(&Default::default());
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("effect"),
            layout: &self.effect_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(if lin { &from.linear } else { &from.gamma }),
                },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::TextureView(&blank) },
                wgpu::BindGroupEntry { binding: 4, resource: wgpu::BindingResource::TextureView(&cube) },
                wgpu::BindGroupEntry { binding: 5, resource: wgpu::BindingResource::TextureView(&blank) },
            ],
        });
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("effect"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: if lin { &to.linear } else { &to.gamma },
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&self.effect_pipeline(entry, lin));
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..4, 0..1);
    }

    /// A shader effect's pipeline, made once per code; None when it doesn't pass `shaderfx::check`
    /// or the card refuses it (caught, never a crash), and not tried again.
    fn custom_pipeline(&self, code: &str) -> Option<wgpu::RenderPipeline> {
        let key = crate::shaderfx::key(code);
        let mut cache = self.custom_pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get(key) {
            return hit;
        }
        let built = if let Err(e) = crate::shaderfx::check(code) {
            tracing::warn!(error = %e, "a shader effect was left out");
            None
        } else {
            let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("shader effect"),
                source: wgpu::ShaderSource::Wgsl(crate::shaderfx::source(code).into()),
            });
            let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("shader effect"),
                layout: Some(&self.effect_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("fx_vs"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fx_fs"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: GAMMA,
                        blend: Some(blend_state(Blend::Normal, self.metal_alpha)),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            match pollster::block_on(scope.pop()) {
                None => Some(pipeline),
                Some(e) => {
                    tracing::warn!(error = %e, "the graphics card refused a shader effect: left out");
                    None
                }
            }
        };
        cache.insert(key, built.clone());
        built
    }

    fn effect_pipeline(&self, entry: &'static str, linear: bool) -> wgpu::RenderPipeline {
        let mut cache = self.effect_pipelines.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .entry((entry, linear))
            .or_insert_with(|| {
                self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(entry),
                    layout: Some(&self.effect_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &self.effect_module,
                        entry_point: Some("vs"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &self.effect_module,
                        entry_point: Some(entry),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: if linear { LINEAR } else { GAMMA },
                            blend: Some(blend_state(Blend::Normal, self.metal_alpha)),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleStrip,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                })
            })
            .clone()
    }

    /// Keeps a picture on the graphics card under `id`, to draw as `Content::Uploaded` in later
    /// frames without sending it again. The same id again replaces it (in place when the size is
    /// the same: a camera's next frame).
    pub fn upload(&self, id: u64, p: &Picture) -> Result<(), AvError> {
        check_size(p.width, p.height)?;
        if p.rgba.len() != p.width as usize * p.height as usize * 4 {
            return Err(AvError::BadPixels(p.width, p.height));
        }
        let mut ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        match ups.get(&id) {
            Some(Upload { texture: tex, width: w, height: h, pinned: false, .. })
                if *w == p.width && *h == p.height && tex.format() == GAMMA =>
            {
                let sent = self.write_staged(id, tex, (p.width, p.height), |dst| {
                    dst.copy_from_slice(&p.rgba);
                    true
                });
                if !sent {
                    self.write(tex, p);
                }
                self.renew(&mut ups, id);
            }
            _ => {
                let tex = self.new_picture(p);
                let rev = self.next_rev();
                ups.insert(id, Upload { texture: tex, width: p.width, height: p.height, pinned: false, rev });
            }
        }
        drop(ups);
        // Drop any NV12 Y/UV planes left over if this source id previously used `upload_nv12`.
        self.planes.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        Ok(())
    }

    /// A frame of the screen as the system holds it (BGRA, colours multiplied by alpha), sent to
    /// the card with one copy, into a buffer kept between frames: no RGBA copy of ours, no colour
    /// swap on the CPU (the card reads BGRA as RGBA).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    pub fn upload_surface(&self, id: u64, s: &crate::screen::Surface) -> Result<(), AvError> {
        let (w, h) = s.size();
        check_size(w, h)?;
        // Drop any NV12 planes left over if this source id previously uploaded video via NV12.
        self.planes.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        // On a Mac the frame's own memory becomes the texture: no copy at all.
        #[cfg(target_os = "macos")]
        if crate::apple::zerocopy::enabled()
            && let Some(t) = crate::apple::zerocopy::texture(&self.device, s, "screen")
        {
            self.uploads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, Upload { texture: t, width: w, height: h, pinned: true, rev: self.next_rev() });
            // The copying path's buffers for it aren't needed now.
            self.staging.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            return Ok(());
        }
        let mut ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(ups.get(&id), Some(Upload { texture: t, width: tw, height: th, pinned: false, .. }) if (*tw, *th) == (w, h) && t.format() == BGRA)
        {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("screen"),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: BGRA,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[BGRA_SRGB],
            });
            let rev = self.next_rev();
            ups.insert(id, Upload { texture, width: w, height: h, pinned: false, rev });
        }
        let Some(Upload { texture, .. }) = ups.get(&id) else { return Err(AvError::NotUploaded(id)) };
        let texture = texture.clone();
        let row = w as usize * 4;
        let staged = self.write_staged(id, &texture, (w, h), |dst| {
            s.with_bytes(|src, stride| {
                if stride == row {
                    dst.copy_from_slice(&src[..row * h as usize]);
                } else {
                    for y in 0..h as usize {
                        dst.slice(y * row..(y + 1) * row).copy_from_slice(&src[y * stride..y * stride + row]);
                    }
                }
            })
            .is_some()
        });
        if staged {
            self.renew(&mut ups, id);
            return Ok(());
        }
        // No buffer free yet (or rows that don't line up): straight from the system's memory.
        let sent = s.with_bytes(|src, stride| {
            self.write_texture(
                texture.as_image_copy(),
                src,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride as u32), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        });
        self.renew(&mut ups, id);
        sent.ok_or_else(|| AvError::Source("a frame of the screen couldn't be read".into()))
    }

    /// A file's picture as NV12 (`ffsrc::Nv12Picture`), turned into RGB on the card into source
    /// `id`'s texture, the same bytes an RGBA upload of it would give: FFmpeg doesn't make RGBA on
    /// the CPU and sends 1.5 bytes a pixel instead of 4.
    pub fn upload_nv12(&self, id: u64, p: &crate::ffsrc::Nv12Picture) -> Result<(), AvError> {
        let (w, h) = (p.width, p.height);
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) || p.data.len() != w as usize * h as usize * 3 / 2 {
            return Err(AvError::BadPixels(w, h));
        }
        let (pipeline, layout) = self.yuv_in.get_or_init(|| self.yuv_pipeline());
        // Drop any RGBA/BGRA staging ring buffers left over if this source id previously used `upload`.
        self.staging.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        // The picture it becomes: the source's own texture, drawn into here.
        let target = {
            let mut ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
            match ups.get(&id) {
                Some(Upload { texture: t, width: tw, height: th, pinned: false, .. })
                    if (*tw, *th) == (w, h)
                        && t.format() == GAMMA
                        && t.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT) =>
                {
                    t.clone()
                }
                _ => {
                    let t = self.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("video"),
                        size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: GAMMA,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING
                            | wgpu::TextureUsages::COPY_DST
                            | wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[LINEAR],
                    });
                    let rev = self.next_rev();
                    ups.insert(id, Upload { texture: t.clone(), width: w, height: h, pinned: false, rev });
                    t
                }
            }
        };
        let mut planes = self.planes.lock().unwrap_or_else(|e| e.into_inner());
        let key = (w, h, p.bt709, p.full_range);
        if planes.get(&id).is_none_or(|pl| pl.key != key) {
            planes.insert(id, self.new_planes(layout, key));
        }
        let Some(pl) = planes.get(&id) else { return Err(AvError::NotUploaded(id)) };
        let (y, uv) = p.data.split_at(w as usize * h as usize);
        let write = |tex: &wgpu::Texture, bytes: &[u8], row: u32, size: (u32, u32)| {
            self.write_texture(
                tex.as_image_copy(),
                bytes,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: Some(size.1) },
                wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
            );
        };
        write(&pl.y, y, w, (w, h));
        // Interleaved U and V, two bytes each, at half size.
        write(&pl.uv, uv, w, (w / 2, h / 2));
        let view = target.create_view(&wgpu::TextureViewDescriptor { format: Some(GAMMA), ..Default::default() });
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("video") });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("video"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &pl.bind, &[]);
            pass.draw(0..3, 0..1);
        }
        drop(planes);
        self.submit(std::iter::once(enc.finish()));
        // Only now: nothing made before from its texture is this picture's.
        self.renew(&mut self.uploads.lock().unwrap_or_else(|e| e.into_inner()), id);
        Ok(())
    }

    /// The NV12 → RGB pipeline (`yuv.wgsl`), into a gamma-encoded RGBA target.
    fn yuv_pipeline(&self) -> (wgpu::RenderPipeline, wgpu::BindGroupLayout) {
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty,
            count: None,
        };
        let plane = || wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        };
        let layout = self.device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yuv"),
            entries: &[
                entry(
                    0,
                    wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                ),
                entry(1, plane()),
                entry(2, plane()),
                entry(3, wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering)),
            ],
        });
        let pipeline_layout = self.device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yuv"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yuv"),
            source: wgpu::ShaderSource::Wgsl(include_str!("yuv.wgsl").into()),
        });
        let pipeline = self.device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yuv"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_full"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_rgb"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: GAMMA,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        (pipeline, layout)
    }

    /// A source's Y and UV planes on the card, and what reads them, for `key`'s size and colours.
    fn new_planes(&self, layout: &wgpu::BindGroupLayout, key: (u32, u32, bool, bool)) -> Planes {
        let (w, h, bt709, full) = key;
        let plane = |label, size: (u32, u32), format| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = plane("luma", (w, h), wgpu::TextureFormat::R8Unorm);
        let uv = plane("chroma", (w / 2, h / 2), wgpu::TextureFormat::Rg8Unorm);
        let rows = yuv_rows(bt709, full);
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv"),
            size: (rows.len() * 4) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.write_buffer(&buf, 0, &rows.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yuv"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: buf.as_entire_binding() },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
            ],
        });
        Planes { key, y, uv, _buf: buf, bind }
    }

    /// Copies a zero-copy external surface upload onto a GPU-owned texture and drops the
    /// external surface reference without blocking for GPU completion. Callers in a render loop
    /// that already polls the device non-blockingly should use this to avoid stalling inside locks.
    pub fn unpin_surface_async(&self, id: u64) -> Option<wgpu::SubmissionIndex> {
        let (src_tex, w, h) = {
            let ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
            let u = ups.get(&id).filter(|u| u.pinned)?;
            (u.texture.clone(), u.width, u.height)
        };
        let dst = self.target(w, h, wgpu::TextureUsages::COPY_DST);
        let mut enc = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("unpin") });
        self.clear(&mut enc, &dst);
        self.quad(
            &mut enc,
            &dst,
            &Quad {
                corners: corners(&Affine::IDENTITY, w as f32, h as f32),
                view: &view(&src_tex, GAMMA),
                size: (w, h),
                shader: Shader::Default,
                blend: Blend::Normal,
                linear: false,
                straight: false,
                point: true,
                opacity: 1.0,
            },
        );
        let done_at = self.submit(std::iter::once(enc.finish()));
        let mut ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        // The same picture, only elsewhere: what was made from it stays good.
        if let Some(rev) = ups.get(&id).filter(|u| u.pinned && u.width == w && u.height == h).map(|u| u.rev) {
            ups.insert(id, Upload { texture: dst.texture.clone(), width: w, height: h, pinned: false, rev });
        }
        drop(ups);
        drop(src_tex);
        let _ = self.device.poll(wgpu::PollType::Poll);
        Some(done_at)
    }

    /// Copies a zero-copy external surface upload onto a GPU-owned texture and drops the
    /// external surface reference so finite capture buffer pools (Continuity Camera) aren't
    /// starved while hidden or frozen. No-op when `id` isn't uploaded or already GPU-owned.
    pub fn unpin_surface(&self, id: u64) {
        let Some(done_at) = self.unpin_surface_async(id) else { return };
        // Wait briefly for the copy submission so wgpu drops the external HAL texture and
        // releases the CVImageBuffer even when no output or preview is polling the GPU.
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: Some(done_at),
            timeout: Some(std::time::Duration::from_millis(50)),
        });
    }

    /// Lets an uploaded picture go.
    pub fn forget(&self, id: u64) {
        self.uploads.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.kept.lock().unwrap_or_else(|e| e.into_inner()).retain(|k| k.key.id != id);
        self.staging.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        self.planes.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    }

    /// A LUT on the card: a 3D texture (a 1D one for a 1D table), made once per table.
    fn lut_texture(&self, lut: &std::sync::Arc<crate::lut::Lut>) -> wgpu::Texture {
        use crate::lut::LutData;
        let key = std::sync::Arc::as_ptr(lut) as usize;
        let mut luts = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        luts.retain(|_, (w, _)| w.strong_count() > 0);
        if let Some((_, t)) = luts.get(&key) {
            return t.clone();
        }
        let n = lut.size;
        let (format, bytes, px): (_, Vec<u8>, u32) = match &lut.data {
            LutData::Srgb8(d) => (GAMMA, d.clone(), 4),
            LutData::Half(d) => (wgpu::TextureFormat::Rgba16Float, d.iter().flat_map(|h| h.to_le_bytes()).collect(), 8),
        };
        let (size, dimension) = if lut.one_d {
            (wgpu::Extent3d { width: n, height: 1, depth_or_array_layers: 1 }, wgpu::TextureDimension::D2)
        } else {
            (wgpu::Extent3d { width: n, height: n, depth_or_array_layers: n }, wgpu::TextureDimension::D3)
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("lut"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: if format == GAMMA { &[LINEAR] } else { &[] },
        });
        self.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(n * px),
                rows_per_image: Some(if lut.one_d { 1 } else { n }),
            },
            size,
        );
        luts.insert(key, (std::sync::Arc::downgrade(lut), texture.clone()));
        texture
    }

    fn next_rev(&self) -> u64 {
        self.upload_rev.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// `id`'s texture holds another picture now.
    fn renew(&self, ups: &mut HashMap<u64, Upload>, id: u64) {
        if let Some(u) = ups.get_mut(&id) {
            u.rev = self.next_rev();
        }
    }

    fn uploaded(&self, id: u64) -> Result<wgpu::Texture, AvError> {
        let ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        ups.get(&id).map(|u| u.texture.clone()).ok_or(AvError::NotUploaded(id))
    }

    /// Draws a scene → NV12 (BT.709, limited range, as libobs gives its encoders).
    pub fn render_nv12(&self, scene: &Scene) -> Result<Nv12, AvError> {
        let (w, h) = (scene.width, scene.height);
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(AvError::BadSize(w, h));
        }
        self.validate(&scene.items)?;
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let rig = self.rig(w, h);
        self.clear(&mut enc, &rig.canvas);
        self.draw_items(&mut enc, &rig.canvas, &scene.items, &Affine::IDENTITY)?;
        self.nv12_out(enc, rig)
    }

    /// A rig for `w`×`h` frames: one kept from before, or a new one.
    fn rig(&self, w: u32, h: u32) -> Rig {
        {
            let mut rigs = self.rigs.lock().unwrap_or_else(|e| e.into_inner());
            // One whose picture a preview still shows isn't drawn over.
            let free = |r: &Rig| (r.canvas.width, r.canvas.height) == (w, h) && Arc::strong_count(&r.canvas) == 1;
            if let Some(i) = rigs.iter().position(free) {
                return rigs.remove(i);
            }
        }
        let plane = |format, pw, ph| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nv12"),
                size: wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        };
        let mut u = Vec::with_capacity(16);
        for row in bt709_limited() {
            u.extend_from_slice(&row);
        }
        u.extend_from_slice(&[1.0 / w as f32, 0.0, (w / 2) as f32, (h / 2) as f32]);
        let readback = |bytes_per_row: u32, rows: u32| {
            let padded =
                bytes_per_row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("readback"),
                size: u64::from(padded) * u64::from(rows),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            (buf, padded)
        };
        Rig {
            canvas: Arc::new(self.target(w, h, wgpu::TextureUsages::empty())),
            y: plane(wgpu::TextureFormat::R8Unorm, w, h),
            uv: plane(wgpu::TextureFormat::Rg8Unorm, w / 2, h / 2),
            ubuf: self.buffer(&floats(&u), wgpu::BufferUsages::UNIFORM),
            read: [readback(w, h), readback(w, h / 2)],
        }
    }

    /// Converts a drawn canvas (the rig's) to NV12 and reads it back, waiting for the card;
    /// the rig is kept for the next frame unless the readback failed.
    fn nv12_out(&self, enc: wgpu::CommandEncoder, rig: Rig) -> Result<Nv12, AvError> {
        let pending = self.nv12_begin(enc, rig);
        self.nv12_finish(pending)
    }

    /// Converts a drawn canvas (the rig's) to NV12 and starts reading it back, without waiting:
    /// [`Self::nv12_finish`] takes it once [`PendingNv12::ready`] (OBS's staging surfaces: the
    /// frame loop doesn't stall on the card while a game keeps it busy).
    fn nv12_begin(&self, mut enc: wgpu::CommandEncoder, rig: Rig) -> PendingNv12 {
        let (w, h) = (rig.canvas.width, rig.canvas.height);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: rig.ubuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&rig.canvas.gamma) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.bilinear) },
            ],
        });
        #[cfg(target_os = "macos")]
        let (surface, planes) = match self.surface_frame(w, h) {
            Some((px, y, uv)) => (Some(px), Some((y, uv))),
            None => (None, None),
        };
        #[cfg(target_os = "macos")]
        let (tex_y, tex_uv) = planes.as_ref().map_or((&rig.y, &rig.uv), |(y, uv)| (y, uv));
        #[cfg(not(target_os = "macos"))]
        let (tex_y, tex_uv) = (&rig.y, &rig.uv);
        for (tex, pipeline) in [(tex_y, &self.nv12.0), (tex_uv, &self.nv12.1)] {
            let v = tex.create_view(&Default::default());
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nv12"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &v,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &group, &[]);
            pass.draw(0..3, 0..1);
        }
        #[cfg(target_os = "macos")]
        let direct = surface.is_some();
        #[cfg(not(target_os = "macos"))]
        let direct = false;
        for ((buf, padded), (plane, pw, ph, bpp)) in
            rig.read.iter().zip([(&rig.y, w, h, 1u32), (&rig.uv, w / 2, h / 2, 2)]).filter(|_| !direct)
        {
            debug_assert!(*padded >= pw * bpp);
            enc.copy_texture_to_buffer(
                plane.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(*padded),
                        rows_per_image: Some(ph),
                    },
                },
                wgpu::Extent3d { width: pw, height: ph, depth_or_array_layers: 1 },
            );
        }
        let state = Arc::new(Readback::default());
        let done_at = self.submit_with([enc.finish()], || {
            #[cfg(test)]
            if let Some(hook) = self.after_submit.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                (hook.0)(self);
            }
            if direct {
                // No buffers to map: the surface is ready when the card says its work is done.
                let state = state.clone();
                self.queue.on_submitted_work_done(move || state.mapped.store(2, Ordering::Release));
            } else {
                for (buf, _) in &rig.read {
                    let state = state.clone();
                    buf.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                        if r.is_err() {
                            state.failed.store(true, Ordering::Release);
                        }
                        state.mapped.fetch_add(1, Ordering::AcqRel);
                    });
                }
            }
        });
        PendingNv12 {
            rig,
            state,
            done_at,
            #[cfg(target_os = "macos")]
            surface,
        }
    }

    /// Mac: a pooled surface for a `w`x`h` frame and its two planes as render targets, or None
    /// (switched off, pool at its cap, no Metal: the frame is read back the copying way, and
    /// counted). Never waits for a free buffer.
    #[cfg(target_os = "macos")]
    fn surface_frame(
        &self,
        w: u32,
        h: u32,
    ) -> Option<(crate::apple::surface::PixelFrame, wgpu::Texture, wgpu::Texture)> {
        use crate::apple::surface::{Empty, SurfacePool};
        /// Buffers a size's pool may hold: the frames on the card plus what the encoders keep
        /// (VideoToolbox's reorder window and queue), shared by every output of the canvas.
        const MAX_BUFFERS: u32 = 16;
        /// Sizes kept (main, up to four Twitch qualities, a vertical canvas, a camera): the least
        /// recently used goes, so a cycle through them all never evicts the one needed next.
        const SIZES: usize = 8;
        if !self.surfaces_on.load(Ordering::Relaxed) {
            return None;
        }
        let taken = {
            let mut pools = self.surfaces.lock().unwrap_or_else(|e| e.into_inner());
            let at = match pools.iter().position(|p| p.size() == (w, h)) {
                Some(at) => {
                    let used = pools.remove(at);
                    pools.push(used);
                    pools.len() - 1
                }
                None => {
                    let Some(p) = SurfacePool::new(w, h, MAX_BUFFERS) else {
                        crate::video::note_fallback_frame();
                        return None;
                    };
                    if pools.len() >= SIZES {
                        pools.remove(0);
                    }
                    crate::video::note_pool_made();
                    pools.push(p);
                    pools.len() - 1
                }
            };
            pools[at].take()
        };
        match taken {
            Ok(px) => match px.textures(&self.device) {
                Some((y, uv)) => {
                    crate::video::note_zero_copy_frame();
                    Some((px, y, uv))
                }
                None => {
                    crate::video::note_fallback_frame();
                    None
                }
            },
            Err(Empty::Full | Empty::Failed) => {
                crate::video::note_fallback_frame();
                None
            }
        }
    }

    /// The NV12 frame `p` read back: at once when [`PendingNv12::ready`], else after waiting for
    /// the card. Its rig goes back for the next frames. A frame drawn into a pooled surface is
    /// read out of it (a copy, counted).
    fn nv12_finish(&self, p: PendingNv12) -> Result<Nv12, AvError> {
        match self.nv12_drawn(p)? {
            Drawn::Host(f) => Ok(f),
            #[cfg(target_os = "macos")]
            Drawn::Surface { px, .. } => {
                px.to_host().ok_or_else(|| AvError::Readback("the frame couldn't be read".into()))
            }
        }
    }

    /// The frame `p` as the card made it: host planes, or a pooled surface with no copy.
    fn nv12_drawn(&self, p: PendingNv12) -> Result<Drawn, AvError> {
        #[cfg(target_os = "macos")]
        let PendingNv12 { rig, state, done_at, surface } = p;
        #[cfg(not(target_os = "macos"))]
        let PendingNv12 { rig, state, done_at } = p;
        let mut waited = false;
        if !(state.failed.load(Ordering::Acquire) || state.mapped.load(Ordering::Acquire) >= 2) {
            self.device
                .poll(wgpu::PollType::Wait { submission_index: Some(done_at), timeout: None })
                .map_err(|e| AvError::Readback(e.to_string()))?;
            waited = true;
        }
        // A surface frame has no buffers to map: its work being done (the wait above came back) is
        // all it needs. The completion callback may hang on a later submission (another thread
        // submitted between ours and the callback's registering), so it is not waited for.
        #[cfg(target_os = "macos")]
        let finished_without_callback = waited && surface.is_some();
        #[cfg(not(target_os = "macos"))]
        let finished_without_callback = {
            let _ = waited;
            false
        };
        if state.failed.load(Ordering::Acquire)
            || (state.mapped.load(Ordering::Acquire) < 2 && !finished_without_callback)
        {
            // Mapped halfway or not at all: this rig is let go (a new one is made).
            drop(rig);
            return Err(AvError::Readback("the card couldn't hand the frame back".into()));
        }
        #[cfg(target_os = "macos")]
        if let Some(px) = surface {
            self.rig_back(rig);
            return Ok(Drawn::Surface { px, host: std::sync::OnceLock::new() });
        }
        let (w, h) = (rig.canvas.width, rig.canvas.height);
        let mut planes = Vec::with_capacity(2);
        for ((buf, padded), (row, rows)) in rig.read.iter().zip([(w, h), (w, h / 2)]) {
            let data = buf.slice(..).get_mapped_range().map_err(|e| AvError::Readback(e.to_string()))?;
            let mut px = Vec::with_capacity((row * rows) as usize);
            for y in 0..rows as usize {
                let start = y * *padded as usize;
                px.extend_from_slice(&data[start..start + row as usize]);
            }
            drop(data);
            buf.unmap();
            crate::video::note_readback_bytes(px.len() as u64);
            planes.push(px);
        }
        let uv = planes.pop().unwrap_or_default();
        let y = planes.pop().unwrap_or_default();
        self.rig_back(rig);
        Ok(Drawn::Host(Nv12 { width: w, height: h, y, uv }))
    }

    fn rig_back(&self, rig: Rig) {
        let mut rigs = self.rigs.lock().unwrap_or_else(|e| e.into_inner());
        // The oldest goes when full: sizes no longer drawn mustn't keep the one in use out.
        if rigs.len() >= RIGS {
            rigs.remove(0);
        }
        rigs.push(rig);
    }

    /// Draws a scene and starts reading it back as NV12, without waiting for the card.
    pub fn begin_nv12(&self, scene: &Scene) -> Result<PendingNv12, AvError> {
        let (w, h) = (scene.width, scene.height);
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(AvError::BadSize(w, h));
        }
        self.validate(&scene.items)?;
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let rig = self.rig(w, h);
        self.clear(&mut enc, &rig.canvas);
        self.draw_items(&mut enc, &rig.canvas, &scene.items, &Affine::IDENTITY)?;
        let pending = self.nv12_begin(enc, rig);
        self.keep_chains();
        Ok(pending)
    }

    /// A transition's frame, the same way.
    pub fn begin_transition_nv12(&self, tr: &Transition) -> Result<PendingNv12, AvError> {
        let (w, h) = (tr.from.width, tr.from.height);
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(AvError::BadSize(w, h));
        }
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        let rig = self.rig(w, h);
        self.clear(&mut enc, &rig.canvas);
        self.transition_into(&mut enc, &rig.canvas, tr)?;
        let pending = self.nv12_begin(enc, rig);
        self.keep_chains();
        Ok(pending)
    }

    /// A frame already drawn, at another size: the same picture as drawing the scene and scaling
    /// it, without drawing the scene again.
    pub(crate) fn begin_scaled_nv12(
        &self,
        from: &PendingNv12,
        w: u32,
        h: u32,
        filter: Filter,
    ) -> Result<PendingNv12, AvError> {
        check_size(w, h)?;
        if !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(AvError::BadSize(w, h));
        }
        let mut enc = self.device.create_command_encoder(&Default::default());
        let rig = self.rig(w, h);
        self.clear(&mut enc, &rig.canvas);
        self.scale_into(&mut enc, &rig.canvas, &from.rig.canvas, filter);
        Ok(self.nv12_begin(enc, rig))
    }

    /// `from` stretched over `to`, as an item of the scene scaled to it is (`draw_item`).
    fn scale_into(&self, enc: &mut wgpu::CommandEncoder, to: &Target, from: &Target, filter: Filter) {
        let (w, h) = (from.width, from.height);
        let p = crate::Placement {
            bounds: crate::Bounds::Stretch,
            bounds_width: to.width as f32,
            bounds_height: to.height as f32,
            ..Default::default()
        };
        let (sx, sy) = output_scale(&p, w, h);
        self.quad(
            enc,
            to,
            &Quad {
                corners: corners(&draw_transform(&p, w, h), w as f32, h as f32),
                view: &from.linear,
                size: (w, h),
                shader: scale_shader(filter, sx, sy),
                blend: Blend::Normal,
                linear: true,
                straight: false,
                point: filter == Filter::Point,
                opacity: 1.0,
            },
        );
    }

    /// A frame begun with [`Self::begin_nv12`], read back (waiting for the card if it isn't done).
    pub fn finish_nv12(&self, p: PendingNv12) -> Result<Nv12, AvError> {
        self.nv12_finish(p)
    }

    /// Mac: draws frames into pooled surfaces (no copy) or reads them back the copying way. Tests
    /// and A/B runs; FERROCORE_COPY_FRAMES sets the start.
    #[cfg(target_os = "macos")]
    pub fn set_zero_copy(&self, on: bool) {
        self.surfaces_on.store(on, Ordering::Relaxed);
    }

    /// Lets the card's finished work call back (what makes a begun frame [`PendingNv12::ready`]),
    /// without waiting.
    pub fn poll(&self) {
        let _ = self.device.poll(wgpu::PollType::Poll);
    }

    /// The same, without copying a surface-backed frame to host planes: what the engine hands its
    /// encoders.
    pub fn finish_drawn(&self, p: PendingNv12) -> Result<Drawn, AvError> {
        self.nv12_drawn(p)
    }

    /// Sends a picture to its texture through a buffer of ours that stays mapped between frames.
    /// `Queue::write_texture` makes a fresh staging buffer of the picture's size every call: for
    /// a 1080p display that is 8 MB of new memory, page-faulted and copied, 30 times a second a
    /// display, and was the biggest CPU cost of a recording. Here a few buffers per picture go
    /// round: written while mapped, copied to the texture on the card, mapped again once the card
    /// is done (`poll` runs that). False when no buffer is free yet or the rows don't line up:
    /// the caller then uses `write_texture`.
    fn write_staged(
        &self,
        id: u64,
        texture: &wgpu::Texture,
        (width, height): (u32, u32),
        fill: impl FnOnce(&mut wgpu::BufferViewMut) -> bool,
    ) -> bool {
        const BUFFERS: usize = 3;
        let row = width * 4;
        if !row.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) {
            return false;
        }
        let mut all = self.staging.lock().unwrap_or_else(|e| e.into_inner());
        let st = all.entry(id).or_insert_with(|| Staging { width, height, bufs: Vec::new() });
        if (st.width, st.height) != (width, height) {
            *st = Staging { width, height, bufs: Vec::new() };
        }
        let free = st.bufs.iter().position(|(_, ready)| ready.load(Ordering::Acquire));
        let i = match free {
            Some(i) => i,
            None if st.bufs.len() < BUFFERS => {
                let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("upload"),
                    size: u64::from(row) * u64::from(height),
                    usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: true,
                });
                st.bufs.push((buf, Arc::new(AtomicBool::new(true))));
                st.bufs.len() - 1
            }
            None => return false,
        };
        let (buf, ready) = &st.bufs[i];
        let Ok(mut view) = buf.slice(..).get_mapped_range_mut() else {
            // Not in the state the flag said: this buffer is let go and the plain way used.
            st.bufs.remove(i);
            return false;
        };
        if !fill(&mut view) {
            return false;
        }
        drop(view);
        ready.store(false, Ordering::Release);
        buf.unmap();
        let _chains = ChainScope::new();
        let mut enc = self.device.create_command_encoder(&Default::default());
        enc.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(height),
                },
            },
            texture.as_image_copy(),
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        let ready = ready.clone();
        self.submit_with([enc.finish()], || {
            buf.slice(..).map_async(wgpu::MapMode::Write, move |r| {
                if r.is_ok() {
                    ready.store(true, Ordering::Release);
                }
            });
        });
        true
    }

    fn write(&self, texture: &wgpu::Texture, p: &Picture) {
        let size = wgpu::Extent3d { width: p.width, height: p.height, depth_or_array_layers: 1 };
        self.write_texture(
            texture.as_image_copy(),
            &p.rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(p.width * 4), rows_per_image: Some(p.height) },
            size,
        );
    }

    fn new_picture(&self, p: &Picture) -> wgpu::Texture {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("picture"),
            size: wgpu::Extent3d { width: p.width, height: p.height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: GAMMA,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[LINEAR],
        });
        self.write(&texture, p);
        texture
    }

    /// Draws one quad in its own pass (the textures it reads are finished by then).
    fn quad(&self, enc: &mut wgpu::CommandEncoder, target: &Target, q: &Quad<'_>) {
        let (bw, bh) = (q.size.0 as f32, q.size.1 as f32);
        let uniforms = floats(&[
            target.width as f32,
            target.height as f32,
            if q.straight { 1.0 } else { 0.0 },
            q.opacity,
            bw,
            bh,
            1.0 / bw,
            1.0 / bh,
        ]);
        let ubuf = self.buffer(&uniforms, wgpu::BufferUsages::UNIFORM);
        let mut verts = Vec::with_capacity(16);
        for ((x, y), (u, v)) in q.corners.iter().zip([(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]) {
            verts.extend_from_slice(&[*x, *y, u, v]);
        }
        let vbuf = self.buffer(&floats(&verts), wgpu::BufferUsages::VERTEX);
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("item"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(q.view) },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(if q.point { &self.point } else { &self.bilinear }),
                },
            ],
        });
        let pipeline = self.pipeline(q.shader, q.blend, q.linear);
        let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("item"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: if q.linear { &target.linear } else { &target.gamma },
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations { load: wgpu::LoadOp::Load, store: wgpu::StoreOp::Store },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.set_vertex_buffer(0, vbuf.slice(..));
        pass.draw(0..4, 0..1);
    }

    fn buffer(&self, bytes: &[u8], usage: wgpu::BufferUsages) -> wgpu::Buffer {
        let buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes.len() as u64,
            usage: usage | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.write_buffer(&buf, 0, bytes);
        buf
    }

    /// Copies the canvas into memory, row by row.
    pub(crate) fn read_back(
        &self,
        enc: wgpu::CommandEncoder,
        target: &wgpu::Texture,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>, AvError> {
        Ok(self.read_planes(enc, &[(target, w, h, 4, None)])?.pop().unwrap_or_default())
    }

    /// Copies textures (each with its size and bytes per pixel) into memory, rows packed (the
    /// GPU pads them to 256 bytes on the way).
    fn read_planes(
        &self,
        mut enc: wgpu::CommandEncoder,
        planes: &[(&wgpu::Texture, u32, u32, u32, Option<&wgpu::Buffer>)],
    ) -> Result<Vec<Vec<u8>>, AvError> {
        let mut bufs = Vec::new();
        for (target, w, h, bpp, kept) in planes {
            let (w, h) = (*w, *h);
            let row = w * bpp;
            let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            // A buffer kept from the last frame (see `Rig`) or a new one.
            let out = kept.cloned().unwrap_or_else(|| {
                self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("readback"),
                    size: u64::from(padded) * u64::from(h),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                })
            });
            enc.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &out,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: Some(h),
                    },
                },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
            bufs.push((out, row, padded, h));
        }
        let (tx, rx) = mpsc::channel();
        self.submit_with([enc.finish()], || {
            for (out, ..) in &bufs {
                let tx = tx.clone();
                out.slice(..).map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx.send(r);
                });
            }
        });
        drop(tx);
        self.device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| AvError::Readback(e.to_string()))?;
        for r in rx {
            r.map_err(|e| AvError::Readback(e.to_string()))?;
        }
        let mut result = Vec::new();
        for (out, row, padded, h) in bufs {
            let data = out.slice(..).get_mapped_range().map_err(|e| AvError::Readback(e.to_string()))?;
            let mut px = Vec::with_capacity((row * h) as usize);
            for y in 0..h as usize {
                let start = y * padded as usize;
                px.extend_from_slice(&data[start..start + row as usize]);
            }
            drop(data);
            out.unmap();
            result.push(px);
        }
        Ok(result)
    }

    /// Every picture's size and pixel count, and that uploaded ones are there, before anything
    /// goes to the GPU.
    pub(crate) fn validate(&self, items: &[Item]) -> Result<(), AvError> {
        for item in items {
            match &item.content {
                Content::Picture(p) => {
                    check_size(p.width, p.height)?;
                    if p.rgba.len() != p.width as usize * p.height as usize * 4 {
                        return Err(AvError::BadPixels(p.width, p.height));
                    }
                }
                Content::Uploaded { id, width, height, .. } => {
                    let ups = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
                    match ups.get(id) {
                        Some(Upload { width: w, height: h, .. }) if w == width && h == height => {}
                        _ => return Err(AvError::NotUploaded(*id)),
                    }
                }
                Content::Scene(s) => {
                    check_size(s.width, s.height)?;
                    self.validate(&s.items)?;
                }
                Content::Group { width, height, items } => {
                    check_size(*width, *height)?;
                    self.validate(items)?;
                }
            }
        }
        Ok(())
    }
}

/// OBS's filters' contrast setting → its multiplier.
fn obs_contrast(c: f32) -> f32 {
    if c < 0.0 { 1.0 / (-c + 1.0) } else { c + 1.0 }
}

/// OBS's filters' gamma setting → its exponent.
fn obs_gamma(g: f32) -> f32 {
    if g < 0.0 { -g + 1.0 } else { 1.0 / (g + 1.0) }
}

fn srgb_to_linear(u: f32) -> f32 {
    if u <= 0.04045 { u / 12.92 } else { ((u + 0.055) / 1.055).powf(2.4) }
}

/// libobs's 4×4 matrices: four rows (x, y, z, t), points as rows; `mul(a, b)` is a then b.
type M4 = [[f32; 4]; 4];

fn m4_mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0f32; 4]; 4];
    for i in 0..4 {
        for j in 0..4 {
            out[i][j] = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

/// color-correction-filter.c's `final_matrix`: contrast, brightness, saturation, hue and
/// opacity, then the colour wash, as libobs builds it (rows, for the shader's `m * colour`).
fn color_correction_matrix(
    contrast: f32,
    brightness: f32,
    saturation: f32,
    hue: f32,
    opacity: f32,
    multiply: u32,
    add: u32,
) -> [f32; 16] {
    // OBS's v2 Color Correction: `contrast < 0 ? 1 / (1 - contrast) : contrast + 1` and a plain
    // multiply of the colour, no pivot (`con_matrix` in color-correction-filter.c's
    // `color_correction_filter_update_v2`: the diagonal `contrast` and a last row of 0, 0, 0, 1,
    // lines 263-265; its effect file applies it as `mul(color_matrix, currentPixel)`). An imported
    // scene has to look as it does in OBS. v1's round-mid-grey contrast is the same multiply with
    // `(1 - c) / 2` added to the brightness, which the import does.
    let c = obs_contrast(contrast);
    let con: M4 = [[c, 0.0, 0.0, 0.0], [0.0, c, 0.0, 0.0], [0.0, 0.0, c, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let bright: M4 =
        [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [brightness, brightness, brightness, 1.0]];
    let s = saturation + 1.0;
    let (wr, wg, wb) = (0.299f32, 0.587f32, 0.114f32);
    let (omr, omg, omb) = ((1.0 - s) * wr, (1.0 - s) * wg, (1.0 - s) * wb);
    let sat: M4 = [[omr + s, omr, omr, 0.0], [omg, omg + s, omg, 0.0], [omb, omb, omb + s, 0.0], [0.0, 0.0, 0.0, 1.0]];
    let half = 0.5 * (hue / (180.0 / std::f32::consts::PI));
    let rq = 0.57735f32 * half.sin();
    let w = half.cos();
    let cross = rq * rq;
    let square = 2.0 * rq * rq;
    let wimag = rq * w;
    let diag = 0.5 - square;
    let a = cross + wimag;
    let b = cross - wimag;
    let hue_op: M4 = [
        [diag * 2.0, b * 2.0, a * 2.0, 0.0],
        [a * 2.0, diag * 2.0, b * 2.0, 0.0],
        [b * 2.0, a * 2.0, diag * 2.0, 0.0],
        [0.0, 0.0, 0.0, opacity],
    ];
    let lin = |v: u32, shift: u32| srgb_to_linear(((v >> shift) & 0xff) as f32 / 255.0);
    let wash: M4 = [
        [lin(multiply, 0), 0.0, 0.0, 0.0],
        [0.0, lin(multiply, 8), 0.0, 0.0],
        [0.0, 0.0, lin(multiply, 16), 0.0],
        [lin(add, 0), lin(add, 8), lin(add, 16), 1.0],
    ];
    let f = m4_mul(&m4_mul(&m4_mul(&m4_mul(&con, &bright), &sat), &hue_op), &wash);
    let mut out = [0f32; 16];
    for (i, row) in f.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(row);
    }
    out
}

/// BT.709 limited range, RGB → Y, Cb, Cr: each row's weights and offset, as libobs converts.
pub fn bt709_limited() -> [[f32; 4]; 3] {
    let (kr, kb) = (0.2126f32, 0.0722f32);
    let kg = 1.0 - kr - kb;
    let ys = 219.0 / 255.0;
    let cs = 224.0 / 255.0;
    let (cb, cr) = (cs / (2.0 * (1.0 - kb)), cs / (2.0 * (1.0 - kr)));
    [
        [ys * kr, ys * kg, ys * kb, 16.0 / 255.0],
        [-cb * kr, -cb * kg, cb * (1.0 - kb), 128.0 / 255.0],
        [cr * (1.0 - kr), -cr * kg, -cr * kb, 128.0 / 255.0],
    ]
}

pub(crate) fn check_size(w: u32, h: u32) -> Result<(), AvError> {
    if w == 0 || h == 0 || w > MAX || h > MAX { Err(AvError::BadSize(w, h)) } else { Ok(()) }
}

/// A w×h rectangle's corners through `m`: top left, top right, bottom left, bottom right.
fn corners(m: &Affine, w: f32, h: f32) -> [(f32, f32); 4] {
    [m.apply(0.0, 0.0), m.apply(w, 0.0), m.apply(0.0, h), m.apply(w, h)]
}

/// How a filter's second picture or LUT is read: an 8-bit one through its sRGB view when the
/// filter works in linear light (libobs's gs_effect_set_texture_srgb), a float one as it is.
fn lut_view_format(format: wgpu::TextureFormat, linear: bool) -> wgpu::TextureFormat {
    if format == GAMMA && linear { LINEAR } else { format }
}

/// How far Scroll has moved, as a share of the picture each way, `ms` after it was shown:
/// scroll-filter.c adds speed × seconds each frame and takes 1 off past 1 when looping (else stops
/// at 1); this is the same without a frame's rounding.
fn scroll_offset(per_sec_x: f32, per_sec_y: f32, ms: u64, looping: bool) -> (f32, f32) {
    let secs = ms as f64 / 1000.0;
    let one = |v: f32| {
        let o = f64::from(v) * secs;
        if looping {
            // Wrap both directions past ±1 so hours-long negative scroll never loses f32 precision.
            if o.abs() > 1.0 { o.fract() as f32 } else { o as f32 }
        } else {
            o.min(1.0) as f32
        }
    };
    (one(per_sec_x), one(per_sec_y))
}

/// Sanitizes a normalized Auto-frame crop rect `[x, y, w, h]` into `[0.0, 1.0]`.
fn sanitize_auto_frame_rect(rect: [f32; 4]) -> [f32; 4] {
    if rect.iter().any(|v| !v.is_finite()) {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let w = rect[2].clamp(0.0001, 1.0);
    let h = rect[3].clamp(0.0001, 1.0);
    let x = rect[0].clamp(0.0, (1.0 - w).max(0.0));
    let y = rect[1].clamp(0.0, (1.0 - h).max(0.0));
    [x, y, w, h]
}

/// Where Image Mask/Blend reads its picture (mask-filter.c): a multiplier and an offset on the
/// filtered picture's coordinates; kept in shape and centred unless stretched.
fn mask_mapping(source: (u32, u32), mask: (u32, u32), stretch: bool) -> [f32; 4] {
    let (sx, sy) = (source.0 as f32, source.1 as f32);
    let (mx, my) = (mask.0.max(1) as f32, mask.1.max(1) as f32);
    if stretch || sx <= 0.0 || sy <= 0.0 {
        return [1.0, 1.0, 0.0, 0.0];
    }
    let fix = if sx / sy < mx / my { sx / mx } else { sy / my };
    let (mx, my) = (mx * fix, my * fix);
    [sx / mx, sy / my, -(sx / 2.0 - mx / 2.0) / mx, -(sy / 2.0 - my / 2.0) / my]
}

/// Records a GPU error from either `on_uncaptured_error` or a scoped `configure` call into the
/// compositor's counter, power-of-two error log, and fatal `gpu_error` banner.
fn record_gpu_error(error_count: &AtomicU64, gpu_error: &Mutex<Option<String>>, e: &wgpu::Error) {
    // Count per Compositor so a Studio restart logs from error #1 again rather than inheriting an
    // old power-of-two count from before the restart.
    let n = error_count.fetch_add(1, Ordering::Relaxed) + 1;
    let summary = format_wgpu_error(e);
    if n.is_power_of_two() {
        tracing::error!(times = n, "the graphics card refused something: {summary}");
    }
    // Out of memory (or worse) is said where the Studio shows the engine's errors.
    if let wgpu::Error::OutOfMemory { .. } | wgpu::Error::Internal { .. } = e {
        *gpu_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!(
            "The graphics card had a problem ({summary}). Stop and start the Studio; if it keeps happening, use fewer \
             or smaller sources."
        ));
    }
}

/// Collapses a multi-line `wgpu::Error` onto one log line so callers and log greps see the cause,
/// not only `"Validation Error"`.
pub(crate) fn format_wgpu_error(e: &wgpu::Error) -> String {
    collapse_whitespace(&e.to_string())
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn view(texture: &wgpu::Texture, format: wgpu::TextureFormat) -> wgpu::TextureView {
    // A BGRA texture is read through its own pair of views, whichever of ours was asked for.
    let format = match (texture.format(), format) {
        (BGRA, LINEAR) => BGRA_SRGB,
        (BGRA, GAMMA) => BGRA,
        _ => format,
    };
    texture.create_view(&wgpu::TextureViewDescriptor { format: Some(format), ..Default::default() })
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

#[cfg(test)]
mod yuv_tests {
    use super::*;
    use crate::{Placement, Scene};

    fn rgb(bt709: bool, full: bool, y: f32, u: f32, v: f32) -> [f32; 3] {
        let r = yuv_rows(bt709, full);
        let row = |i: usize| r[i] * y + r[i + 1] * u + r[i + 2] * v + r[i + 3];
        [row(0), row(4), row(8)]
    }

    fn close(got: [f32; 3], want: [f32; 3]) {
        assert!(got.iter().zip(want).all(|(g, w)| (g - w).abs() < 0.01), "{got:?} for {want:?}");
    }

    #[test]
    fn the_matrices_give_known_colours() {
        let b = |v: f32| v / 255.0;
        // TV range, BT.709: white, black, and pure red.
        close(rgb(true, false, b(235.0), b(128.0), b(128.0)), [1.0, 1.0, 1.0]);
        close(rgb(true, false, b(16.0), b(128.0), b(128.0)), [0.0, 0.0, 0.0]);
        let (y, u) = (16.0 + 219.0 * 0.2126, 128.0 - 112.0 * 0.2126 / (1.0 - 0.0722));
        close(rgb(true, false, b(y), b(u), b(240.0)), [1.0, 0.0, 0.0]);
        // Full range, BT.601: white and grey.
        close(rgb(false, true, 1.0, b(128.0), b(128.0)), [1.0, 1.0, 1.0]);
        close(rgb(false, true, 0.5, b(128.0), b(128.0)), [0.5, 0.5, 0.5]);
    }

    /// A file's NV12 picture comes out of the card as RGB: red on the left, blue on the right.
    #[test]
    fn a_file_picture_becomes_rgb_on_the_card() {
        let Ok(gpu) = Compositor::new() else { return };
        let (w, h) = (16u32, 8u32);
        // BT.709, TV range: red is Y 63, U 102, V 240; blue is Y 32, U 240, V 118.
        let mut data = vec![0u8; (w * h * 3 / 2) as usize];
        for y in 0..h {
            for x in 0..w {
                data[(y * w + x) as usize] = if x < w / 2 { 63 } else { 32 };
            }
        }
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                let at = (w * h + y * w + x * 2) as usize;
                let (u, v) = if x < w / 4 { (102, 240) } else { (240, 118) };
                data[at] = u;
                data[at + 1] = v;
            }
        }
        let p = crate::ffsrc::Nv12Picture { width: w, height: h, data, bt709: true, full_range: false };
        gpu.upload_nv12(1, &p).unwrap_or_else(|e| panic!("{e}"));
        let item = Item {
            content: Content::Uploaded { id: 1, width: w, height: h, premultiplied: false },
            ..Item::picture(Picture::solid(1, 1, [0, 0, 0, 0]), Placement::default())
        };
        let px = gpu.render(&Scene { width: w, height: h, items: vec![item] }).unwrap_or_else(|e| panic!("{e}"));
        let at = |x: u32, y: u32| px[((y * w + x) * 4) as usize..((y * w + x) * 4 + 3) as usize].to_vec();
        let near = |got: Vec<u8>, want: [u8; 3]| got.iter().zip(want).all(|(g, w)| g.abs_diff(w) <= 4);
        assert!(near(at(2, 4), [255, 0, 0]), "red: {:?}", at(2, 4));
        assert!(near(at(13, 4), [0, 0, 255]), "blue: {:?}", at(13, 4));
        // Uploaded again, the same texture is drawn into (no new one each frame).
        gpu.upload_nv12(1, &p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(gpu.uploads.lock().map(|u| u.len()).unwrap_or(0), 1);
    }
}

#[cfg(test)]
mod mask_tests {
    use super::{mask_mapping, scroll_offset};

    #[test]
    fn scroll_wraps_or_stops() {
        // A quarter of the picture a second, 6 s on: once round and half again.
        let (x, y) = scroll_offset(0.25, 0.0, 6_000, true);
        assert!((x - 0.5).abs() < 1e-6 && y == 0.0, "{x} {y}");
        assert_eq!(scroll_offset(0.25, 0.0, 6_000, false).0, 1.0, "not looping: it's gone");
        assert!((scroll_offset(-0.25, 0.0, 2_000, true).0 + 0.5).abs() < 1e-6, "backwards keeps going");
        let (neg_long, _) = scroll_offset(-0.25, 0.0, 10 * 3_600_000 + 2_000, true);
        assert!(
            neg_long.abs() < 1.0 && (neg_long + 0.5).abs() < 1e-5,
            "long negative scroll wraps cleanly: {neg_long}"
        );
    }

    /// A half see-through picture through each of Ferrocast's own filters, set to change
    /// nothing, comes out as it went in. They multiplied by alpha a second time: anything
    /// see-through came out about 3x darker (a dark ring round rounded corners under a shadow,
    /// black fringes round a keyed person; the peer's probe, 18 Nov).
    #[test]
    fn see_through_pictures_keep_their_colour_through_our_filters() {
        use crate::{Blend, Compositor, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        let pic =
            Picture { width: w, height: h, rgba: [200u8, 100, 50, 128].repeat((w * h) as usize), premultiplied: false };
        for linear in [false, true] {
            let draw = |effects: Vec<Effect>| {
                let item = Item {
                    content: Content::Picture(pic.clone()),
                    effects,
                    placement: Placement::default(),
                    filter: Filter::Disable,
                    blend: Blend::Normal,
                    srgb_off: false,
                    linear,
                    opacity: 1.0,
                };
                let px = c.render(&Scene { width: w, height: h, items: vec![item] }).unwrap_or_else(|e| panic!("{e}"));
                // The middle pixel.
                let at = ((h / 2 * w + w / 2) * 4) as usize;
                [px[at], px[at + 1], px[at + 2], px[at + 3]]
            };
            let plain = draw(Vec::new());
            let none = [0.0f32; 4];
            for (name, e) in [
                ("rounded corners", Effect::RoundedCorners { radius: 0.0 }),
                ("border", Effect::Border { width: 0.0, rgba: [1.0, 1.0, 1.0, 1.0], radius: 0.0 }),
                ("shadow", Effect::Shadow { rgba: none, blur: 0.0, x: 0.0, y: 0.0, outside: false }),
                ("shape", Effect::Shape { shape: 0, feather: 1.0, stretch: true }),
                (
                    "blur area elsewhere",
                    Effect::BlurArea { pixelate: false, strength: 8.0, area: [0.0, 0.0, 10.0, 10.0] },
                ),
                ("blur area here", Effect::BlurArea { pixelate: false, strength: 4.0, area: [0.0, 0.0, 100.0, 100.0] }),
                ("look at 0%", Effect::Look { look: 0, strength: 0.0 }),
                ("auto-frame identity", Effect::AutoFrame { rect: [0.0, 0.0, 1.0, 1.0] }),
            ] {
                let got = draw(vec![e]);
                let close = got.iter().zip(&plain).all(|(a, b)| a.abs_diff(*b) <= 2);
                assert!(close, "{name} (linear {linear}): {got:?}, without it {plain:?}");
            }
            // Two in a row too.
            let two = draw(vec![Effect::RoundedCorners { radius: 0.0 }, Effect::Look { look: 1, strength: 0.0 }]);
            assert!(two.iter().zip(&plain).all(|(a, b)| a.abs_diff(*b) <= 2), "two filters: {two:?}, {plain:?}");
            // Ours and OBS's in either order give the same.
            let a = draw(vec![Effect::RoundedCorners { radius: 0.0 }, Effect::Sharpen { sharpness: 0.0 }]);
            let b = draw(vec![Effect::Sharpen { sharpness: 0.0 }, Effect::RoundedCorners { radius: 0.0 }]);
            if linear {
                assert!(a.iter().zip(&b).all(|(x, y)| x.abs_diff(*y) <= 2), "the order doesn't matter: {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn border_over_transparent_keeps_premultiplied_colour_and_zero_width_leaves_edge_clean() {
        use crate::{Blend, Compositor, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        // Transparent canvas with a 50% white border: old code darkened premultiplied RGB to ~64 instead of ~128.
        let clear = Picture { width: w, height: h, rgba: vec![0u8; (w * h * 4) as usize], premultiplied: true };
        let render = |pic: Picture, effect: Effect| {
            let item = Item {
                content: Content::Picture(pic),
                effects: vec![effect],
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: false,
                opacity: 1.0,
            };
            c.render(&Scene { width: w, height: h, items: vec![item] }).unwrap_or_else(|e| panic!("{e}"))
        };
        let bordered = render(clear, Effect::Border { width: 4.0, rgba: [1.0, 1.0, 1.0, 0.5], radius: 0.0 });
        // Pixel (1, 16) sits squarely inside the 4 px left border band over transparent source.
        // Composited over an opaque black scene target: 50% white over black is ~128 (old double-premul gave ~64).
        let at = ((16 * w + 1) * 4) as usize;
        assert!(
            bordered[at] >= 120 && bordered[at] <= 136,
            "50% white border over transparent must not double-darken: {:?}",
            &bordered[at..at + 4]
        );
        // Zero-width bright red border on an opaque blue picture must not tint the edge pixel.
        let blue =
            Picture { width: w, height: h, rgba: [0u8, 0, 220, 255].repeat((w * h) as usize), premultiplied: true };
        let zero = render(blue, Effect::Border { width: 0.0, rgba: [1.0, 0.0, 0.0, 1.0], radius: 0.0 });
        let edge = ((16 * w) * 4) as usize;
        assert_eq!(zero[edge], 0, "width=0 border must not leak red into the edge pixel: {:?}", &zero[edge..edge + 4]);
    }

    #[test]
    fn a_mask_keeps_its_shape_centred() {
        assert_eq!(mask_mapping((200, 100), (50, 50), true), [1.0, 1.0, 0.0, 0.0]);
        // A square mask on a wide picture: as tall as it, centred across.
        let [mx, my, ax, ay] = mask_mapping((200, 100), (50, 50), false);
        assert_eq!((mx, my, ay), (2.0, 1.0, 0.0));
        assert!((ax + 0.5).abs() < 1e-6, "{ax}");
    }

    #[test]
    fn shader_time_keeps_sub_millisecond_precision_after_hours_and_days() {
        let eight_h = 8 * 3_600_000u64 + 123_456;
        let seven_d = 7 * 24 * 3_600_000u64 + 3_599_000;
        for base in [0u64, eight_h, seven_d] {
            let t0 = super::shader_time_s(base);
            let t1 = super::shader_time_s(base + 16);
            assert!(t0 >= 0.0 && t0 < (super::SHADER_TIME_WRAP_MS as f32 / 1000.0));
            let dt = t1 - t0;
            assert!((dt - 0.016).abs() < 0.0005, "base={base}: t0={t0}, t1={t1}, dt={dt}");
        }
    }

    #[test]
    fn custom_pipeline_cache_evicts_at_cap() {
        let mut cache = super::CustomPipelineCache::default();
        for k in 0..10_000u64 {
            cache.insert(k, None);
            assert!(cache.len() <= super::MAX_CUSTOM_PIPELINES);
        }
        assert_eq!(cache.len(), super::MAX_CUSTOM_PIPELINES);
        // Oldest keys were evicted; newest are retained.
        assert!(cache.get(0).is_none());
        assert!(cache.get(9_999).is_some());
    }
}

/// One drawing shared by canvases, copies, previews and frames.
#[cfg(test)]
mod shared_drawing_tests {
    use super::*;
    use crate::Placement;

    /// A filtered source drawn for two canvases, over and over: its filters run once for each
    /// picture it sends, and a new picture (or another mask) is never drawn with an old result.
    #[test]
    fn filters_run_once_a_picture_however_many_canvases_show_it() {
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (64u32, 32u32);
        let pic =
            |v: u8| Picture { width: w, height: h, rgba: [v, v, v, 255].repeat((w * h) as usize), premultiplied: true };
        let scene = |x: f32| Scene {
            width: w,
            height: h,
            items: vec![Item {
                content: Content::Uploaded { id: 3, width: w, height: h, premultiplied: true },
                effects: vec![
                    Effect::BlurArea { pixelate: false, strength: 4.0, area: [0.0, 0.0, 100.0, 100.0] },
                    Effect::RoundedCorners { radius: 2.0 },
                ],
                placement: Placement { x, ..Default::default() },
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: true,
                opacity: 1.0,
            }],
        };
        // The luma in the middle.
        let draw = |x: f32| {
            let f = c.begin_nv12(&scene(x)).and_then(|p| c.finish_nv12(p)).unwrap_or_else(|e| panic!("{e}"));
            f.y[(h / 2 * w + w / 2) as usize]
        };
        let shared = || c.texture_stats().2;
        c.upload(3, &pic(40)).unwrap_or_else(|e| panic!("{e}"));
        let before = shared();
        let dark = draw(0.0);
        assert_eq!(shared(), before, "the first is made");
        for _ in 0..3 {
            assert_eq!(draw(0.0), dark);
            assert_eq!(draw(1.0), dark, "another canvas");
        }
        assert_eq!(shared(), before + 6, "all the others show it");
        // Its next picture: made anew, once.
        c.upload(3, &pic(200)).unwrap_or_else(|e| panic!("{e}"));
        let bright = draw(0.0);
        assert!(bright > dark + 60, "never the old picture: {dark} then {bright}");
        assert_eq!(shared(), before + 6);
        assert_eq!(draw(1.0), bright);
        assert_eq!(shared(), before + 7);
        // Gone and back under the same number, with the same size.
        c.forget(3);
        c.upload(3, &pic(40)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(draw(0.0), dark);
        assert_eq!(shared(), before + 7);
        // Nothing is kept for a source nobody draws.
        std::thread::sleep(CHAIN_UNUSED + std::time::Duration::from_millis(50));
        c.keep_chains();
        assert!(c.kept.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    /// The same for a video's pictures (and Windows cameras'), which come as NV12.
    #[test]
    fn a_kept_filter_follows_a_video() {
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        let frame = |y: u8| crate::ffsrc::Nv12Picture {
            width: w,
            height: h,
            data: [vec![y; (w * h) as usize], vec![128; (w * h / 2) as usize]].concat(),
            bt709: true,
            full_range: false,
        };
        let scene = Scene {
            width: w,
            height: h,
            items: vec![Item {
                content: Content::Uploaded { id: 1, width: w, height: h, premultiplied: true },
                effects: vec![Effect::RoundedCorners { radius: 2.0 }],
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: true,
                opacity: 1.0,
            }],
        };
        let luma = || {
            let f = c.begin_nv12(&scene).and_then(|p| c.finish_nv12(p)).unwrap_or_else(|e| panic!("{e}"));
            f.y[(h / 2 * w + w / 2) as usize]
        };
        for y in [60u8, 180, 90, 200] {
            c.upload_nv12(1, &frame(y)).unwrap_or_else(|e| panic!("{e}"));
            let got = luma();
            assert!(got.abs_diff(y) <= 4, "sent {y}, shown {got}");
        }
    }

    /// A filter that reads another picture is made again when that picture changes.
    #[test]
    fn a_kept_filter_follows_its_mask() {
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        let pic = |px: [u8; 4]| Picture { width: w, height: h, rgba: px.repeat((w * h) as usize), premultiplied: true };
        let item = Item {
            content: Content::Uploaded { id: 1, width: w, height: h, premultiplied: true },
            effects: vec![Effect::Mask { kind: MaskKind::Alpha, image: 2, rgba: [1.0; 4], stretch: true }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let scene = Scene { width: w, height: h, items: vec![item] };
        let luma = || {
            let f = c.begin_nv12(&scene).and_then(|p| c.finish_nv12(p)).unwrap_or_else(|e| panic!("{e}"));
            f.y[(h / 2 * w + w / 2) as usize]
        };
        c.upload(1, &pic([220, 220, 220, 255])).unwrap_or_else(|e| panic!("{e}"));
        c.upload(2, &pic([255, 255, 255, 255])).unwrap_or_else(|e| panic!("{e}"));
        let seen = luma();
        c.upload(2, &pic([0, 0, 0, 0])).unwrap_or_else(|e| panic!("{e}"));
        let hidden = luma();
        assert!(hidden + 60 < seen, "{seen} then {hidden}");
    }

    /// A moving filter is another result every frame: nothing of it is kept.
    #[test]
    fn moving_filters_are_not_kept() {
        let Ok(c) = Compositor::new() else { return };
        let pic = Picture { width: 32, height: 32, rgba: vec![90; 32 * 32 * 4], premultiplied: true };
        c.upload(1, &pic).unwrap_or_else(|e| panic!("{e}"));
        for t in 0..5u64 {
            let item = Item {
                content: Content::Uploaded { id: 1, width: 32, height: 32, premultiplied: true },
                effects: vec![Effect::Scroll {
                    speed_x: 10.0,
                    speed_y: 0.0,
                    looping: true,
                    elapsed_ms: t * 16,
                    width: None,
                    height: None,
                }],
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: true,
                opacity: 1.0,
            };
            let scene = Scene { width: 32, height: 32, items: vec![item] };
            c.begin_nv12(&scene).and_then(|p| c.finish_nv12(p)).unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(c.kept.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    /// A copy made from the drawn canvas is the picture drawing the scene scaled gives.
    #[test]
    fn a_copy_from_the_canvas_is_the_scene_scaled() {
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (128u32, 64u32);
        let rgba: Vec<u8> =
            (0..w * h).flat_map(|i| [(i % 251) as u8, (i / w * 4) as u8, (i % 7 * 30) as u8, 255]).collect();
        let item = |content: Content, placement: Placement, filter: Filter| Item {
            content,
            effects: Vec::new(),
            placement,
            filter,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let whole = Scene {
            width: w,
            height: h,
            items: vec![item(
                Content::Picture(Picture { width: w, height: h, rgba, premultiplied: true }),
                Placement { x: 5.0, y: 3.0, ..Default::default() },
                Filter::Disable,
            )],
        };
        for (to, filter) in [
            ((96u32, 48u32), Filter::Bicubic),
            ((96, 48), Filter::Lanczos),
            ((96, 48), Filter::Area),
            ((96, 48), Filter::Disable),
            ((32, 16), Filter::Bicubic),
            ((100, 64), Filter::Bicubic),
        ] {
            let stretch = Placement {
                bounds: crate::Bounds::Stretch,
                bounds_width: to.0 as f32,
                bounds_height: to.1 as f32,
                ..Default::default()
            };
            let scaled =
                Scene { width: to.0, height: to.1, items: vec![item(Content::Scene(whole.clone()), stretch, filter)] };
            let want = c.begin_nv12(&scaled).and_then(|p| c.finish_nv12(p)).unwrap_or_else(|e| panic!("{e}"));
            let from = c.begin_nv12(&whole).unwrap_or_else(|e| panic!("{e}"));
            let got = c
                .begin_scaled_nv12(&from, to.0, to.1, filter)
                .and_then(|p| c.finish_nv12(p))
                .unwrap_or_else(|e| panic!("{e}"));
            let _ = c.finish_nv12(from);
            let far = want.y.iter().zip(&got.y).chain(want.uv.iter().zip(&got.uv)).map(|(a, b)| a.abs_diff(*b)).max();
            assert!(far.is_some_and(|d| d <= 1), "{filter:?} {to:?}: off by {far:?}");
        }
    }

    /// A canvas a preview holds is not drawn over by the next frames.
    #[test]
    fn a_canvas_held_by_a_preview_keeps_its_picture() {
        let Ok(c) = Compositor::new() else { return };
        let scene = |v: u8| Scene {
            width: 32,
            height: 32,
            items: vec![Item {
                content: Content::Picture(Picture::solid(32, 32, [v, v, v, 255])),
                effects: Vec::new(),
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: true,
                opacity: 1.0,
            }],
        };
        let first = c.begin_nv12(&scene(200)).unwrap_or_else(|e| panic!("{e}"));
        let held = first.canvas();
        let _ = c.finish_nv12(first);
        for _ in 0..4 {
            let p = c.begin_nv12(&scene(10)).unwrap_or_else(|e| panic!("{e}"));
            assert!(!Arc::ptr_eq(&p.canvas().0, &held.0), "still shown");
            let _ = c.finish_nv12(p);
        }
        let look = crate::preview::PreviewLook::default();
        let px = c.render_preview(32, 32, crate::preview::Shown::Drawn(&held), &look).unwrap_or_else(|e| panic!("{e}"));
        let mid = px[(16 * 32 + 16) * 4];
        assert!(mid.abs_diff(200) <= 2, "{mid}");
        // Let go: used again.
        drop(held);
        let rigs = c.rigs.lock().unwrap_or_else(|e| e.into_inner()).len();
        let p = c.begin_nv12(&scene(10)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(c.rigs.lock().unwrap_or_else(|e| e.into_inner()).len() + 1, rigs);
        let _ = c.finish_nv12(p);
    }

    /// The wide blur is made small: it must look as the whole one did.
    #[test]
    fn a_wide_blur_made_small_looks_the_same() {
        let Ok(c) = Compositor::new() else { return };
        assert_eq!([4.0, 15.9, 16.0, 31.0, 32.0, 48.0].map(blur_halvings), [0, 0, 1, 1, 2, 2]);
        let (w, h) = (320u32, 180u32);
        // Edges and soft colour: a bright box and a ramp.
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let boxed = (80..200).contains(&x) && (40..120).contains(&y);
                if boxed { [250, 240, 60, 255] } else { [(x * 255 / w) as u8, (y * 255 / h) as u8, 90, 255] }
            })
            .collect();
        c.upload(1, &crate::Picture { width: w, height: h, rgba, premultiplied: true })
            .unwrap_or_else(|e| panic!("{e}"));
        for lin in [false, true] {
            for strength in [16.0f32, 32.0, 48.0] {
                let mut enc = c.device.create_command_encoder(&Default::default());
                let src = c.target(w, h, wgpu::TextureUsages::empty());
                c.clear(&mut enc, &src);
                let up = c.uploaded(1).unwrap_or_else(|e| panic!("{e}"));
                c.quad(
                    &mut enc,
                    &src,
                    &Quad {
                        corners: corners(&Affine::IDENTITY, w as f32, h as f32),
                        view: &view(&up, GAMMA),
                        size: (w, h),
                        shader: Shader::Default,
                        blend: Blend::Normal,
                        linear: false,
                        straight: false,
                        point: true,
                        opacity: 1.0,
                    },
                );
                let whole = c.target(w, h, wgpu::TextureUsages::COPY_SRC);
                c.clear(&mut enc, &whole);
                c.plain_effect(&mut enc, "fs_blur_area", lin, &src, &whole, [0.0, strength, 0.0, 0.0, 100.0, 100.0]);
                let small = c.blurred_small(&mut enc, &src, strength, lin);
                let up_again = c.target(w, h, wgpu::TextureUsages::COPY_SRC);
                c.clear(&mut enc, &up_again);
                c.plain_effect(&mut enc, "fs_half", lin, &small, &up_again, [0.0; 6]);
                let a = c.read_back(enc, &whole.texture, w, h).unwrap_or_else(|e| panic!("{e}"));
                let b = c
                    .read_back(c.device.create_command_encoder(&Default::default()), &up_again.texture, w, h)
                    .unwrap_or_else(|e| panic!("{e}"));
                let mean = a.iter().zip(&b).map(|(x, y)| f64::from(x.abs_diff(*y))).sum::<f64>() / a.len() as f64;
                let worst = a.iter().zip(&b).map(|(x, y)| x.abs_diff(*y)).max().unwrap_or(0);
                assert!(mean < 3.0 && worst < 40, "linear {lin}, {strength}: mean {mean:.2}, worst {worst}");
            }
        }
    }

    /// The wide shadow is made small too: through the whole drawing (the grown picture, the
    /// offset, both ways of placing it) it must look as the whole one did.
    #[test]
    fn a_wide_shadow_made_small_looks_the_same_both_outside_and_inside() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        // A box with soft colour and a see-through corner, on a canvas with room round it.
        let (w, h) = (64u32, 48u32);
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                if x < 12 && y < 12 { [0u8, 0, 0, 0] } else { [(x * 4) as u8, (y * 5) as u8, 90, 255] }
            })
            .collect();
        let pic = Picture { width: w, height: h, rgba, premultiplied: false };
        for linear in [false, true] {
            for outside in [false, true] {
                for (blur, x, y) in [(16.0f32, 0.0f32, 0.0f32), (24.0, 6.0, -4.0), (40.0, 10.0, 8.0), (48.0, 0.0, 12.0)]
                {
                    let item = Item {
                        content: Content::Picture(pic.clone()),
                        effects: vec![Effect::Shadow { rgba: [0.1, 0.0, 0.3, 0.8], blur, x, y, outside }],
                        placement: Placement::default(),
                        filter: Filter::Disable,
                        blend: Blend::Normal,
                        srgb_off: false,
                        linear,
                        opacity: 1.0,
                    };
                    let scene = Scene { width: 320, height: 240, items: vec![item] };
                    c.force_full_shadow.store(true, Ordering::Relaxed);
                    let whole = c.render(&scene).unwrap_or_else(|e| panic!("{e}"));
                    let made = c.small_shadows.load(Ordering::Relaxed);
                    c.force_full_shadow.store(false, Ordering::Relaxed);
                    let small = c.render(&scene).unwrap_or_else(|e| panic!("{e}"));
                    assert!(c.small_shadows.load(Ordering::Relaxed) > made, "the small path ran (blur {blur})");
                    let n = whole.len() as f64;
                    let mean = whole.iter().zip(&small).map(|(a, b)| f64::from(a.abs_diff(*b))).sum::<f64>() / n;
                    let worst = whole.iter().zip(&small).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0);
                    assert!(
                        mean < 1.5 && worst < 40,
                        "linear {linear}, outside {outside}, blur {blur} ({x},{y}): mean {mean:.2}, worst {worst}"
                    );
                    // And the shadow is really there: it covers more than the picture does.
                    let covered = |px: &[u8]| px.as_chunks::<4>().0.iter().filter(|p| p[3] > 24).count();
                    assert!(covered(&whole) > (w * h) as usize, "outside {outside}: no shadow drawn");
                    assert!(covered(&small).abs_diff(covered(&whole)) < (covered(&whole) / 20).max(64));
                }
            }
        }
    }

    #[test]
    fn wide_shadow_checks_output_size_before_shadow_passes() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let item = Item {
            content: Content::Picture(Picture::solid(16_384, 16, [0, 0, 0, 255])),
            effects: vec![Effect::Shadow { rgba: [0.0, 0.0, 0.0, 1.0], blur: 40.0, x: 0.0, y: 0.0, outside: false }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let res = c.render(&Scene { width: 32, height: 32, items: vec![item] });
        assert!(matches!(res, Err(AvError::BadSize(16_464, 96))), "expected BadSize, got {res:?}");
        assert_eq!(c.small_shadows.load(Ordering::Relaxed), 0, "shadow passes must not run for an out-of-range size");
    }

    #[test]
    fn pooled_targets_wait_for_chain_scope_drop_before_reentering_pool() {
        let Ok(c) = Compositor::new() else { return };
        let size = (48, 32);
        let free_count = || c.pool.free.lock().unwrap_or_else(|e| e.into_inner()).get(&size).map_or(0, Vec::len);

        // Negative: outside a ChainScope, dropping returns to the pool immediately.
        {
            let _t = c.pooled_target(size.0, size.1);
            assert_eq!(free_count(), 0);
        }
        assert_eq!(free_count(), 1);

        // Positive: inside a ChainScope, dropping holds the target out of shared `TexPool.free`
        // until the scope drops, while still allowing safe intra-scope reuse on the same thread.
        let created_before = c.texture_stats().0;
        {
            let _scope = ChainScope::new();
            let t = c.pooled_target(size.0, size.1);
            assert_eq!(free_count(), 0);
            drop(t);
            assert_eq!(free_count(), 0, "must stay out of TexPool.free until submit/scope exit");
            // Same thread in nested scope reuses the scope-local target without a new GPU allocation.
            {
                let _inner = ChainScope::new();
                let t2 = c.pooled_target(size.0, size.1);
                let t3 = c.pooled_target(size.0, size.1);
                drop(t2);
                drop(t3);
                assert_eq!(free_count(), 0);
            }
            assert_eq!(free_count(), 0, "outer scope still active");
        }
        assert_eq!(c.texture_stats().0, created_before + 1, "only the second simultaneous target needed allocation");
        assert_eq!(free_count(), 2, "both targets return once outermost ChainScope drops");
    }

    #[test]
    fn concurrent_crop_and_rounded_corners_never_corrupt_corners_via_texpool() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        use std::sync::Arc;
        let Ok(c) = Compositor::new() else { return };
        let c = Arc::new(c);
        let (w, h) = (80u32, 60u32);
        // Solid bright red uploaded frame so a square corner is (255, 0, 0, 255) and a rounded corner is (0, 0, 0, 0).
        let pic = Picture::solid(w, h, [255, 0, 0, 255]);
        c.upload(7, &pic).unwrap_or_else(|e| panic!("{e}"));
        let make_scene = move |radius: f32| Scene {
            width: 64,
            height: 48,
            items: vec![Item {
                content: Content::Uploaded { id: 7, width: w, height: h, premultiplied: true },
                effects: vec![
                    Effect::Crop { left: 8, top: 6, right: 8, bottom: 6, size: None },
                    Effect::RoundedCorners { radius },
                ],
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear: true,
                opacity: 1.0,
            }],
        };
        let c1 = Arc::clone(&c);
        let c2 = Arc::clone(&c);
        let t1 = std::thread::spawn(move || {
            let scene = make_scene(20.0);
            for i in 0..40 {
                let px = c1.render(&scene).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(px[3], 0, "thread 1 iter {i}: top-left rounded corner corrupted to alpha {}", px[3]);
            }
        });
        let t2 = std::thread::spawn(move || {
            let scene = make_scene(18.0);
            for i in 0..40 {
                let px = c2.render(&scene).unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(px[3], 0, "thread 2 iter {i}: top-left rounded corner corrupted to alpha {}", px[3]);
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();
    }

    #[test]
    fn linear_filter_chain_blends_without_gamma_halo_over_bright_background() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        let bg = Item {
            content: Content::Picture(Picture::solid(w, h, [255, 255, 255, 255])),
            effects: Vec::new(),
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let fg_pic =
            Picture { width: w, height: h, rgba: [200u8, 80, 40, 128].repeat((w * h) as usize), premultiplied: false };
        let render_with = |linear: bool, effects: Vec<Effect>| {
            let fg = Item {
                content: Content::Picture(fg_pic.clone()),
                effects,
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear,
                opacity: 1.0,
            };
            let px = c.render(&Scene { width: w, height: h, items: vec![bg.clone(), fg] }).unwrap();
            let at = ((h / 2 * w + w / 2) * 4) as usize;
            [px[at], px[at + 1], px[at + 2], px[at + 3]]
        };
        let plain_lin = render_with(true, vec![]);
        let rounded_lin = render_with(true, vec![Effect::RoundedCorners { radius: 0.0 }]);
        let frozen_lin = render_with(
            true,
            vec![Effect::RoundedCorners { radius: 0.0 }, Effect::Freeze, Effect::Delay { ms: 0, audio: false }],
        );
        let broken_custom_lin = render_with(
            true,
            vec![
                Effect::RoundedCorners { radius: 0.0 },
                Effect::Custom { code: "not valid wgsl".into(), params: [0.0; 4], elapsed_ms: 0 },
            ],
        );
        for (label, got) in [
            ("rounded", rounded_lin),
            ("trailing freeze/delay", frozen_lin),
            ("skipped invalid custom", broken_custom_lin),
        ] {
            assert!(
                got.iter().zip(&plain_lin).all(|(a, b)| a.abs_diff(*b) <= 2),
                "{label} diverged over bright background: got {got:?}, expected {plain_lin:?}"
            );
        }
        // Negative: gamma item stays in gamma space and differs from linear blend.
        let plain_gamma = render_with(false, vec![]);
        let rounded_gamma = render_with(false, vec![Effect::RoundedCorners { radius: 0.0 }]);
        assert!(
            rounded_gamma.iter().zip(&plain_gamma).all(|(a, b)| a.abs_diff(*b) <= 2),
            "gamma item must stay in gamma: got {rounded_gamma:?}, expected {plain_gamma:?}"
        );
        assert!(
            plain_lin.iter().zip(&plain_gamma).any(|(a, b)| a.abs_diff(*b) > 8),
            "test fixture must distinguish linear {plain_lin:?} from gamma {plain_gamma:?}"
        );
    }

    #[test]
    fn shader_edge_cases_pixelate_clamp_sharpen_and_1d_lut_premultiply() {
        use crate::lut::{Lut, LutData};
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        use std::sync::Arc;
        let Ok(c) = Compositor::new() else { return };

        // 1. Pixelate on partial right/bottom edge block must not turn transparent black.
        let (w, h) = (10u32, 10u32);
        let item = Item {
            content: Content::Picture(Picture::solid(w, h, [200, 100, 50, 255])),
            effects: vec![Effect::BlurArea { pixelate: true, strength: 6.0, area: [0.0, 0.0, 100.0, 100.0] }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let px = c.render(&Scene { width: w, height: h, items: vec![item] }).unwrap();
        let br = ((h - 1) * w + (w - 1)) as usize * 4;
        assert_eq!(px[br + 3], 255, "bottom-right pixelate edge turned transparent: {:?}", &px[br..br + 4]);
        assert!(px[br] > 180, "bottom-right pixelate edge lost colour: {:?}", &px[br..br + 4]);

        // 2. Sharpen on semi-transparent edge must preserve alpha and premultiplied invariant (rgb <= a).
        let mut rgba = vec![0u8; (16 * 16 * 4) as usize];
        for y in 0..16u32 {
            for x in 0..16u32 {
                let i = ((y * 16 + x) * 4) as usize;
                let bright = (x + y) % 2 == 0;
                // Straight RGBA, alpha = 128 on right half, 0 on left half.
                let a = if x >= 6 { 128 } else { 0 };
                let color = if bright { [240, 220, 200, a] } else { [20, 30, 40, a] };
                rgba[i..i + 4].copy_from_slice(&color);
            }
        }
        let sharpen_item = Item {
            content: Content::Picture(Picture { width: 16, height: 16, rgba, premultiplied: false }),
            effects: vec![Effect::Sharpen { sharpness: 1.0 }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let spx = c.render(&Scene { width: 16, height: 16, items: vec![sharpen_item] }).unwrap();
        for p in spx.as_chunks::<4>().0 {
            assert!(p[3] == 0 || p[3] == 128, "sharpen altered alpha: {p:?}");
            let a = f32::from(p[3]) / 255.0;
            for ch in &p[..3] {
                let lin = srgb_to_linear(f32::from(*ch) / 255.0);
                assert!(
                    lin <= a + 0.01,
                    "sharpen broke linear-premultiplied invariant (ch={} -> lin={lin:.3} > a={a:.3}): {p:?}",
                    ch
                );
            }
        }

        // 3. 1D LUT on semi-transparent pixel must return premultiplied output (rgb <= a).
        let half_data: Vec<u16> = [[0.0f32, 0.0, 0.0, 1.0], [1.0f32, 1.0, 1.0, 1.0]]
            .iter()
            .flat_map(|px| px.iter().map(|&v| f32_to_f16(v)))
            .collect();
        let lut = Arc::new(Lut {
            size: 2,
            one_d: true,
            data: LutData::Half(half_data),
            domain_min: [0.0; 3],
            domain_max: [1.0; 3],
        });
        let lut_item = Item {
            content: Content::Picture(Picture {
                width: 8,
                height: 8,
                rgba: [255, 255, 255, 128].repeat(64),
                premultiplied: false,
            }),
            effects: vec![Effect::Lut { lut, amount: 1.0, passthrough_alpha: false }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let lpx = c.render(&Scene { width: 8, height: 8, items: vec![lut_item] }).unwrap();
        let mid = ((4 * 8 + 4) * 4) as usize;
        let lut_lin = srgb_to_linear(f32::from(lpx[mid]) / 255.0);
        let lut_a = f32::from(lpx[mid + 3]) / 255.0;
        assert!(
            lut_lin <= lut_a + 0.01 && lpx[mid + 3].abs_diff(128) <= 2,
            "1D LUT returned unpremultiplied pixel (lin={lut_lin:.3}, a={lut_a:.3}): {:?}",
            &lpx[mid..mid + 4]
        );

        // Negative: unpin_surface_async is a no-op for unknown or non-pinned uploads.
        assert!(c.unpin_surface_async(999_999).is_none());
        c.upload(77, &Picture::solid(4, 4, [10, 20, 30, 255])).unwrap();
        assert!(c.unpin_surface_async(77).is_none());
    }

    #[test]
    fn auto_frame_crops_and_zooms_and_identity_is_noop() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        // Four coloured quadrants (top-left red, top-right green, bottom-left blue, bottom-right yellow).
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let px = match (x >= w / 2, y >= h / 2) {
                    (false, false) => [220, 30, 30, 255],
                    (true, false) => [30, 220, 30, 255],
                    (false, true) => [30, 30, 220, 255],
                    (true, true) => [220, 220, 30, 255],
                };
                rgba[i..i + 4].copy_from_slice(&px);
            }
        }
        let render = |rect: [f32; 4], linear: bool| {
            let item = Item {
                content: Content::Picture(Picture { width: w, height: h, rgba: rgba.clone(), premultiplied: false }),
                effects: vec![Effect::AutoFrame { rect }],
                placement: Placement::default(),
                filter: Filter::Disable,
                blend: Blend::Normal,
                srgb_off: false,
                linear,
                opacity: 1.0,
            };
            c.render(&Scene { width: w, height: h, items: vec![item] }).unwrap()
        };
        let sample = |px: &[u8], x: u32, y: u32| -> [u8; 4] {
            let at = ((y * w + x) * 4) as usize;
            [px[at], px[at + 1], px[at + 2], px[at + 3]]
        };

        // 1. Identity rect [0, 0, 1, 1] is a no-op across quadrants.
        let id = render([0.0, 0.0, 1.0, 1.0], true);
        assert_eq!(sample(&id, 4, 4), [220, 30, 30, 255]);
        assert_eq!(sample(&id, 28, 4), [30, 220, 30, 255]);
        assert_eq!(sample(&id, 4, 28), [30, 30, 220, 255]);
        assert_eq!(sample(&id, 28, 28), [220, 220, 30, 255]);

        // 2. Zoomed rect inside top-right green quadrant fills the whole output with green.
        let zoomed = render([0.5625, 0.0625, 0.375, 0.375], true);
        for (px_x, px_y) in [(2, 2), (16, 16), (29, 29)] {
            let got = sample(&zoomed, px_x, px_y);
            assert!(got[1] > 200 && got[0] < 40 && got[2] < 40 && got[3] == 255, "({px_x},{px_y}): {got:?}");
        }

        // 3. Negative: NaN / degenerate rects sanitize cleanly to full frame instead of blank/corrupting.
        let nan_rect = render([f32::NAN, -1.0, 0.0, f32::INFINITY], false);
        assert_eq!(sample(&nan_rect, 4, 4), [220, 30, 30, 255]);
        assert_eq!(sample(&nan_rect, 28, 28), [220, 220, 30, 255]);
    }

    #[test]
    fn cutout_bokeh_keeps_flat_midtones_and_softens_highlights_without_person_halo() {
        use crate::{Blend, Content, Effect, Filter, Item, Picture, Placement, Scene};
        let Ok(c) = Compositor::new() else { return };
        let (w, h) = (32u32, 32u32);
        // Flat mid-tone background everywhere: bokeh weighting must leave it unchanged.
        c.upload(501, &Picture::solid(w, h, [110, 120, 130, 255])).unwrap();
        // Mask: left half person (255), right half background (0).
        let mut mask_px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if x < w / 2 { 255 } else { 0 };
                mask_px[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        c.upload(502, &Picture { width: w, height: h, rgba: mask_px.clone(), premultiplied: false }).unwrap();
        let flat_item = Item {
            content: Content::Uploaded { id: 501, width: w, height: h, premultiplied: false },
            effects: vec![Effect::Cutout { mask: 502, blur: true, blur_px: 12.0, soft: 0.1 }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let flat_out = c.render(&Scene { width: w, height: h, items: vec![flat_item] }).unwrap();
        let bg_at = ((16 * w + 26) * 4) as usize;
        for (ch, expected) in flat_out[bg_at..bg_at + 4].iter().zip([110u8, 120, 130, 255]) {
            assert!(ch.abs_diff(expected) <= 2, "flat midtone shifted: {:?}", &flat_out[bg_at..bg_at + 4]);
        }

        // Bright foreground person (white) next to dark background: background near person stays
        // dark (no person bleed/halo), while a bright bokeh dot on the far right spreads softly.
        let mut bg_dot = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let px = if x < w / 2 {
                    [255, 255, 255, 255]
                } else if (28..31).contains(&x) && (14..18).contains(&y) {
                    [255, 240, 200, 255]
                } else {
                    [20, 20, 25, 255]
                };
                bg_dot[i..i + 4].copy_from_slice(&px);
            }
        }
        c.upload(503, &Picture { width: w, height: h, rgba: bg_dot, premultiplied: false }).unwrap();
        let bokeh_item = Item {
            content: Content::Uploaded { id: 503, width: w, height: h, premultiplied: false },
            effects: vec![Effect::Cutout { mask: 502, blur: true, blur_px: 6.0, soft: 0.05 }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let out = c.render(&Scene { width: w, height: h, items: vec![bokeh_item] }).unwrap();
        let near_person = ((16 * w + 18) * 4) as usize;
        assert!(out[near_person] < 40, "person bled into background: {:?}", &out[near_person..near_person + 4]);
        let near_dot = ((16 * w + 26) * 4) as usize;
        assert!(out[near_dot] > 40, "bokeh highlight spread softly: {:?}", &out[near_dot..near_dot + 4]);

        // Wide bokeh radius (36 px -> downsampled prepass) with pure white foreground person next
        // to pure dark background must produce zero white person halo near the silhouette edge.
        let mut pure_split = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let px = if x < w / 2 { [255, 255, 255, 255] } else { [20, 20, 25, 255] };
                pure_split[i..i + 4].copy_from_slice(&px);
            }
        }
        c.upload(504, &Picture { width: w, height: h, rgba: pure_split, premultiplied: false }).unwrap();
        let wide_item = Item {
            content: Content::Uploaded { id: 504, width: w, height: h, premultiplied: false },
            effects: vec![Effect::Cutout { mask: 502, blur: true, blur_px: 36.0, soft: 0.05 }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let wide_out = c.render(&Scene { width: w, height: h, items: vec![wide_item] }).unwrap();
        let px = &wide_out[near_person..near_person + 4];
        assert_eq!(px[3], 255, "wide downsampled bokeh must remain opaque: {px:?}");
        for (ch, expected) in px[..3].iter().zip([20u8, 20, 25]) {
            assert!(ch.abs_diff(expected) <= 4, "wide downsampled bokeh shifted/bled halo: {px:?}");
        }

        // Alternating foreground/background mask columns at radius 36 must preserve valid
        // background pixels across multiple pyramid reductions and stay 100% opaque.
        let mut alt_mask = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let v = if x % 2 == 0 { 255 } else { 0 };
                alt_mask[i..i + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        c.upload(505, &Picture { width: w, height: h, rgba: alt_mask, premultiplied: false }).unwrap();
        let alt_item = Item {
            content: Content::Uploaded { id: 501, width: w, height: h, premultiplied: false },
            effects: vec![Effect::Cutout { mask: 505, blur: true, blur_px: 36.0, soft: 0.05 }],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let alt_out = c.render(&Scene { width: w, height: h, items: vec![alt_item] }).unwrap();
        let alt_bg = ((16 * w + 17) * 4) as usize;
        assert_eq!(
            alt_out[alt_bg + 3],
            255,
            "alternating mask background became transparent: {:?}",
            &alt_out[alt_bg..alt_bg + 4]
        );

        // RoundedCorners above wide Cutout bokeh must preserve transparent corners (alpha == 0)
        // instead of manufacturing opaque black corners in `fs_cutout_half` / `fs_cutout_over`.
        let rounded_bokeh_item = Item {
            content: Content::Uploaded { id: 504, width: w, height: h, premultiplied: false },
            effects: vec![
                Effect::RoundedCorners { radius: 8.0 },
                Effect::Cutout { mask: 502, blur: true, blur_px: 36.0, soft: 0.05 },
            ],
            placement: Placement::default(),
            filter: Filter::Disable,
            blend: Blend::Normal,
            srgb_off: false,
            linear: true,
            opacity: 1.0,
        };
        let rounded_out = c.render(&Scene { width: w, height: h, items: vec![rounded_bokeh_item] }).unwrap();
        let top_right_corner = ((w - 1) * 4) as usize;
        assert_eq!(
            &rounded_out[top_right_corner..top_right_corner + 4],
            &[0, 0, 0, 0],
            "wide bokeh manufactured opaque color in transparent rounded corner: {:?}",
            &rounded_out[top_right_corner..top_right_corner + 4]
        );
    }

    fn f32_to_f16(v: f32) -> u16 {
        if v == 0.0 {
            0x0000
        } else if (v - 1.0).abs() < 1e-6 {
            0x3C00
        } else {
            unreachable!()
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod surface_tests {
    use super::TestHook;
    use super::*;

    /// Other threads submit to the same queue (previews, NDI, uploads): work submitted between a
    /// frame's submit and its completion callback must not make the frame look unfinished when
    /// it is waited for (that failed the readback and tore down every output on the canvas).
    #[test]
    fn a_surface_frame_waited_for_is_whole_whatever_else_submits() {
        let Ok(c) = Compositor::new() else { return };
        c.set_zero_copy(true);
        *c.after_submit.lock().unwrap_or_else(|e| e.into_inner()) = Some(TestHook(Box::new(|c: &Compositor| {
            // Submit directly to `queue` to simulate another GPU producer racing without
            // re-entrantly locking `submitting` inside `submit_with`.
            for _ in 0..4 {
                let e = c.device.create_command_encoder(&Default::default());
                c.queue.submit([e.finish()]);
            }
        })));
        let scene = Scene { width: 640, height: 360, items: vec![] };
        for _ in 0..20 {
            let p = c.begin_nv12(&scene).unwrap_or_else(|e| panic!("{e}"));
            // Waited for at once, as `deliver` does past its in-flight limit or when flushing.
            let d = c.finish_drawn(p).unwrap_or_else(|e| panic!("{e}"));
            assert!(matches!(d, Drawn::Surface { .. }));
        }
    }
}
