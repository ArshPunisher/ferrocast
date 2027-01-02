//! Opening an OBS scene collection in our engine (ENGINE.md E7): the JSON OBS (and Ferrocast's
//! Studio) saves becomes the engine's sources and scenes. Every source kind, filter and setting
//! the engine has is carried over; anything else is listed by name in `skipped`, so the app can
//! say what still needs OBS's engine.

use serde_json::Value;

use crate::afx::AudioEffect;
use crate::engine::{SceneItem, SourceKind};
use crate::mix::{Monitoring, SourceSettings};
use crate::source::text::{TextAlign, TextStyle};
use crate::{Blend, Bounds, Effect, Filter, MaskKind, Placement};

/// A source as the engine takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedSource {
    pub id: u64,
    pub name: String,
    pub kind: SourceKind,
    /// Its sound settings, for kinds with sound.
    pub sound: Option<SourceSettings>,
    pub sound_effects: Vec<AudioEffect>,
    /// Heard whatever is on air in the main picture: OBS's Desktop Audio and Mic/Aux channels.
    pub global: bool,
    /// The same for the vertical picture's mix: a channel is Everywhere on each picture
    /// ([`everywhere_of`]) on its own.
    pub global_vertical: bool,
}

/// Where OBS keeps its global sound sources in a collection.
const CHANNELS: [&str; 6] = [
    "DesktopAudioDevice1",
    "DesktopAudioDevice2",
    "AuxAudioDevice1",
    "AuxAudioDevice2",
    "AuxAudioDevice3",
    "AuxAudioDevice4",
];

/// A collection as the engine takes it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Imported {
    pub sources: Vec<ImportedSource>,
    /// Scenes in OBS's order, each with its items bottom first.
    pub scenes: Vec<(String, Vec<SceneItem>)>,
    pub current: Option<String>,
    /// Which of `scenes` are groups (kept with the scenes so items can show them; not listed
    /// as scenes in the app).
    pub groups: Vec<String>,
    /// What couldn't come over yet ("Browser: OBS's Browser source"), for the app to say.
    pub skipped: Vec<String>,
    /// The scene shown over whatever is on air (`ferrocast_top_layer`: Exeldro's Downstream
    /// Keyer, built in), when it names one of `scenes`.
    pub top_layer: Option<String>,
    /// Ducking derived from OBS sidechained compressors (retained for explicit ducking configs;
    /// OBS `compressor_filter` with `sidechain_source` now maps directly to per-source
    /// `AudioEffect::Compressor { sidechain: Some(id) }`).
    pub ducking: Option<crate::level::Ducking>,
    /// Sidechain compressor cycles broken during import: `(source_name, key_source_name)` where
    /// `source_name`'s compressor receives silence to break a loop.
    pub sidechain_cycles: Vec<(String, String)>,
}

/// A source's own fader (a linear multiplier, as OBS's `volume`) and mute on the vertical
/// canvas's mix. Ferrocast's keys: missing means the main `volume` and `muted` apply.
pub const VERTICAL_VOLUME_KEY: &str = "ferrocast_vertical_volume";
pub const VERTICAL_MUTED_KEY: &str = "ferrocast_vertical_muted";

/// Where a global channel (Desktop Audio, Mic/Aux) plays "Everywhere": `{ "main": bool,
/// "vertical": bool }`, one switch per picture. Ferrocast's key: a channel without it (every
/// 3.8.2 and OBS collection) plays on both pictures, as it always did.
pub const EVERYWHERE_KEY: &str = "ferrocast_everywhere";

/// A channel's Everywhere switches, `(main, vertical)`; a missing or unreadable one is on.
pub fn everywhere_of(src: &Value) -> (bool, bool) {
    let on = |k: &str| src.get(EVERYWHERE_KEY).and_then(|e| e.get(k)).and_then(Value::as_bool).unwrap_or(true);
    (on("main"), on("vertical"))
}

fn f(v: &Value, k: &str, d: f64) -> f32 {
    let x = v.get(k).and_then(Value::as_f64).unwrap_or(d) as f32;
    if x.is_finite() { x } else { d as f32 }
}

fn color(v: u64) -> [u8; 4] {
    let v = v as u32;
    [(v & 0xff) as u8, ((v >> 8) & 0xff) as u8, ((v >> 16) & 0xff) as u8, ((v >> 24) & 0xff) as u8]
}

/// OBS's v1 Color Correction (`color_correction_filter_update_v1`) multiplies the colour by
/// `setting + 1` round mid-grey: `c·x + (1 - c)/2`. Ours is v2's plain `1/(1 - s)` below 0, `s + 1`
/// above, times the colour, with the brightness added after. So a v1 setting becomes the v2
/// setting with the same multiplier, and `(1 - c)/2` goes into the brightness (the contrast and
/// brightness matrices multiply as a scale and a shift, so the sum is exact). At or below -1
/// (OBS's multiplier of 0 or less: a flat grey, or the picture inverted) the multiplier is the
/// smallest we make, 0.01, never inverted. → `(contrast, brightness added)`.
fn color_filter_v1_contrast(setting: f32) -> (f32, f32) {
    let setting = if setting.is_finite() { setting } else { 0.0 };
    let multiplier = (setting + 1.0).max(0.01);
    let ours = if multiplier >= 1.0 { multiplier - 1.0 } else { 1.0 - 1.0 / multiplier };
    (ours, (1.0 - multiplier) / 2.0)
}

/// A source's picture filter, from OBS's id and settings; None for one the engine lacks.
pub fn effect_from(kind: &str, s: &Value) -> Option<Effect> {
    let n = |k: &str, d: f64| f(s, k, d);
    let key_of = |types: &[(&str, u32)], d: u32| -> [u8; 3] {
        let t = s.get("key_color_type").and_then(Value::as_str).unwrap_or("green");
        let k = types.iter().find(|(name, _)| *name == t).map(|(_, c)| *c).unwrap_or_else(|| {
            if t == "custom" { s.get("key_color").and_then(Value::as_u64).unwrap_or(u64::from(d)) as u32 } else { d }
        });
        [(k & 0xff) as u8, ((k >> 8) & 0xff) as u8, ((k >> 16) & 0xff) as u8]
    };
    Some(match kind {
        "ferrocast_rounded_corners" => Effect::RoundedCorners { radius: n("radius", 40.0) },
        "ferrocast_border" => Effect::Border {
            width: n("width", 8.0),
            rgba: Effect::rgba(s.get("color").and_then(Value::as_u64).unwrap_or(0xFFFF_FFFF) as u32),
            radius: n("radius", 0.0),
        },
        "ferrocast_shadow" => Effect::Shadow {
            rgba: Effect::rgba(s.get("color").and_then(Value::as_u64).unwrap_or(0xB300_0000) as u32),
            blur: n("blur", 24.0),
            x: n("x", 0.0),
            y: n("y", 12.0),
            outside: s.get("outside").and_then(Value::as_bool).unwrap_or(false),
        },
        "ferrocast_shape" => Effect::Shape {
            shape: n("shape", 0.0) as u32,
            feather: n("feather", 0.0),
            stretch: s.get("stretch").and_then(Value::as_bool).unwrap_or(false),
        },
        "ferrocast_blur_area" => Effect::BlurArea {
            pixelate: n("mode", 0.0) > 0.5,
            strength: n("strength", 24.0),
            area: [n("area_x", 25.0), n("area_y", 25.0), n("area_w", 50.0), n("area_h", 50.0)],
        },
        "ferrocast_look" => Effect::Look { look: n("look", 0.0) as u32, strength: n("strength", 100.0) },
        "ferrocast_auto_frame" => {
            let zoom = n("zoom", 1.35);
            let zoom = if zoom.is_finite() { zoom.clamp(1.0, 2.0) } else { 1.35 };
            let span = 1.0 / zoom;
            let off = (1.0 - span) * 0.5;
            Effect::AutoFrame { rect: [off, off, span, span] }
        }
        "ferrocast_adjust" => Effect::Adjust {
            exposure: n("exposure", 0.0),
            contrast: n("contrast", 0.0),
            highlights: n("highlights", 0.0),
            shadows: n("shadows", 0.0),
            saturation: n("saturation", 0.0),
            vibrance: n("vibrance", 0.0),
            temperature: n("temperature", 0.0),
            tint: n("tint", 0.0),
        },
        "chroma_key_filter" | "chroma_key_filter_v2" => {
            let v2 = kind == "chroma_key_filter_v2";
            Effect::ChromaKey {
                key: key_of(&[("green", 0x00FF00), ("blue", 0xFF9900), ("magenta", 0xFF00FF)], 0x00FF00),
                similarity: n("similarity", 400.0).clamp(1.0, 1000.0),
                smoothness: n("smoothness", 80.0).clamp(1.0, 1000.0),
                spill: n("spill", 100.0).clamp(1.0, 1000.0),
                opacity: if v2 { n("opacity", 1.0) } else { n("opacity", 100.0) / 100.0 }.clamp(0.0, 1.0),
                contrast: n("contrast", 0.0),
                brightness: if v2 { n("brightness", 0.0) } else { n("brightness", 0.0) * 0.5 },
                gamma: n("gamma", 0.0),
            }
        }
        "color_key_filter" | "color_key_filter_v2" => {
            let v2 = kind == "color_key_filter_v2";
            Effect::ColorKey {
                key: key_of(
                    &[("green", 0x00FF00), ("blue", 0xFF0000), ("red", 0x0000FF), ("magenta", 0xFF00FF)],
                    0x00FF00,
                ),
                similarity: n("similarity", 80.0).clamp(1.0, 1000.0),
                smoothness: n("smoothness", 50.0).clamp(1.0, 1000.0),
                opacity: if v2 { n("opacity", 1.0) } else { n("opacity", 100.0) / 100.0 }.clamp(0.0, 1.0),
                contrast: n("contrast", 0.0),
                brightness: if v2 { n("brightness", 0.0) } else { n("brightness", 0.0) * 0.5 },
                gamma: n("gamma", 0.0),
            }
        }
        "color_filter" | "color_filter_v2" => {
            let v2 = kind == "color_filter_v2";
            let v1_contrast = color_filter_v1_contrast(n("contrast", 0.0));
            let (multiply, add) = if !v2 && s.get("color_multiply").is_none() && s.get("color_add").is_none() {
                // OBS v1 `color_correction_filter_update_v1`: single ABGR `color` where RGB
                // multiplies and `RGB * A` adds.
                let c = s.get("color").and_then(Value::as_u64).unwrap_or(0x00FF_FFFF) as u32;
                let a = ((c >> 24) & 0xff) as f32 / 255.0;
                let r = (((c & 0xff) as f32) * a).round().clamp(0.0, 255.0) as u32;
                let g = ((((c >> 8) & 0xff) as f32) * a).round().clamp(0.0, 255.0) as u32;
                let b = ((((c >> 16) & 0xff) as f32) * a).round().clamp(0.0, 255.0) as u32;
                (c & 0x00FF_FFFF, r | (g << 8) | (b << 16))
            } else {
                (
                    s.get("color_multiply").and_then(Value::as_u64).unwrap_or(0x00FF_FFFF) as u32,
                    s.get("color_add").and_then(Value::as_u64).unwrap_or(0) as u32,
                )
            };
            Effect::ColorCorrection {
                gamma: n("gamma", 0.0),
                contrast: if v2 { n("contrast", 0.0) } else { v1_contrast.0 },
                brightness: n("brightness", 0.0) + if v2 { 0.0 } else { v1_contrast.1 },
                saturation: n("saturation", 0.0),
                hue_shift: n("hue_shift", 0.0),
                opacity: if v2 { n("opacity", 1.0) } else { n("opacity", 100.0) / 100.0 }.clamp(0.0, 1.0),
                multiply,
                add,
            }
        }
        "luma_key_filter" | "luma_key_filter_v2" => Effect::LumaKey {
            max: n("luma_max", 1.0),
            min: n("luma_min", 0.0),
            max_smooth: n("luma_max_smooth", 0.0),
            min_smooth: n("luma_min_smooth", 0.0),
        },
        "sharpness_filter" | "sharpness_filter_v2" => {
            Effect::Sharpen { sharpness: n("sharpness", 0.08).clamp(0.0, 1.0) }
        }
        "ferrocast_freeze" | "freeze_filter" => Effect::Freeze,
        // OBS's Render Delay holds pictures only; its Video Delay (Async) holds the sound too.
        "ferrocast_video_delay" => Effect::Delay {
            ms: (n("delay_ms", 0.0).clamp(0.0, 20_000.0)) as u32,
            audio: s.get("audio").and_then(Value::as_bool).unwrap_or(false),
        },
        "gpu_delay" => Effect::Delay { ms: (n("delay_ms", 0.0).clamp(0.0, 500.0)) as u32, audio: false },
        "async_delay_filter" => Effect::Delay { ms: (n("delay_ms", 0.0).clamp(0.0, 20_000.0)) as u32, audio: true },
        "scroll_filter" => {
            let size = |on: &str, k: &str| {
                s.get(on)
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    .then(|| s.get(k).and_then(Value::as_u64).unwrap_or(100) as u32)
            };
            Effect::Scroll {
                speed_x: n("speed_x", 0.0),
                speed_y: n("speed_y", 0.0),
                width: size("limit_cx", "cx"),
                height: size("limit_cy", "cy"),
                looping: s.get("loop").and_then(Value::as_bool).unwrap_or(true),
                elapsed_ms: 0,
            }
        }
        // Its table is read here; one that won't read leaves the filter out (listed as skipped).
        "clut_filter" => Effect::Lut {
            lut: std::sync::Arc::new(
                crate::lut::Lut::open(std::path::Path::new(s.get("image_path").and_then(Value::as_str)?)).ok()?,
            ),
            amount: n("clut_amount", 1.0).clamp(0.0, 1.0),
            passthrough_alpha: s.get("passthrough_alpha").and_then(Value::as_bool).unwrap_or(false),
        },
        "crop_filter" => {
            let i = |k: &str| s.get(k).and_then(Value::as_i64).unwrap_or(0).clamp(-16_384, 16_384) as i32;
            let relative = s.get("relative").and_then(Value::as_bool).unwrap_or(true);
            Effect::Crop {
                left: i("left"),
                top: i("top"),
                right: i("right"),
                bottom: i("bottom"),
                size: (!relative).then(|| (i("cx").max(0) as u32, i("cy").max(0) as u32)),
            }
        }
        _ => return None,
    })
}

/// OBS's Image Mask/Blend with its picture under `image`, and the picture's file; None without
/// one. v2 (OBS 27 on) takes its tint as sRGB and its opacity from 0 to 1; v1 neither.
fn mask_from(kind: &str, s: &Value, image: u64) -> Option<(Effect, std::path::PathBuf)> {
    let path = s.get("image_path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let v2 = kind == "mask_filter_v2";
    let mask = match s.get("type").and_then(Value::as_str).unwrap_or("mask_color_filter.effect") {
        "mask_alpha_filter.effect" => MaskKind::Alpha,
        "blend_mul_filter.effect" => MaskKind::Multiply,
        "blend_add_filter.effect" => MaskKind::Add,
        "blend_sub_filter.effect" => MaskKind::Subtract,
        _ => MaskKind::Color,
    };
    let c = Effect::rgba(s.get("color").and_then(Value::as_u64).unwrap_or(0x00FF_FFFF) as u32);
    let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    let opacity = if v2 { f(s, "opacity", 1.0) } else { f(s, "opacity", 100.0) / 100.0 };
    let rgba = if v2 { [lin(c[0]), lin(c[1]), lin(c[2]), opacity] } else { [c[0], c[1], c[2], opacity] };
    let stretch = s.get("stretch").and_then(Value::as_bool).unwrap_or(false);
    Some((Effect::Mask { kind: mask, image, rgba, stretch }, path.into()))
}

/// A source's sound filter, from OBS's id and settings.
/// A shader effect of one's own from its filter's settings: the WGSL in `shader_file` (a file)
/// or else `shader_text`, and four sliders `param1`…`param4` (0 to 1). Err says why it can't run.
pub fn shader_from(s: &Value) -> Result<Effect, String> {
    let file = s.get("shader_file").and_then(Value::as_str).unwrap_or_default().trim();
    // A ready-made effect from the gallery, or one's own (what a filter saved before the
    // gallery is).
    let preset = s.get("preset").and_then(Value::as_str).unwrap_or("custom");
    let code = if let Some(id) = preset.strip_prefix("plugin:") {
        crate::shaderfx::effect_code(preset)
            .ok_or_else(|| format!("the plugin {id} isn't installed, or is switched off"))?
            .to_string()
    } else if preset != "custom" {
        crate::shaderfx::preset(preset)
            .ok_or_else(|| format!("there's no ready-made effect called {preset}"))?
            .to_string()
    } else if file.is_empty() {
        s.get("shader_text").and_then(Value::as_str).unwrap_or_default().to_string()
    } else {
        let bytes = crate::read_file(std::path::Path::new(file), crate::shaderfx::MAX_LEN as u64).map_err(|e| {
            if e.to_string().contains("bigger") {
                format!("{file} is longer than {} KB", crate::shaderfx::MAX_LEN / 1024)
            } else {
                format!("{file} can't be read ({e})")
            }
        })?;
        String::from_utf8(bytes).map_err(|_| format!("{file} isn't text"))?
    };
    crate::shaderfx::check(&code)?;
    let n = |k: &str| f(s, k, 0.5).clamp(-1000.0, 1000.0);
    Ok(Effect::Custom {
        code: code.into(),
        params: [n("param1"), n("param2"), n("param3"), n("param4")],
        elapsed_ms: 0,
    })
}

/// A VST plugin filter (`ferrocast_vst`: `path`, `cid`, `state` in base64) on source `source`,
/// its slot taken (the same slot as before for the same one); None when none is picked.
pub fn vst_effect(source: &str, filter: &str, s: &Value) -> Option<AudioEffect> {
    use base64::Engine as _;
    let text = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (path, cid) = (text("path"), text("cid"));
    if path.is_empty() || cid.is_empty() {
        return None;
    }
    let state = base64::engine::general_purpose::STANDARD.decode(text("state")).unwrap_or_default();
    let spec = crate::afx::PluginSpec { source: source.into(), filter: filter.into(), path, cid, state };
    Some(AudioEffect::Plugin { slot: crate::afx::plugin_slot(spec) })
}

/// OBS's `sidechain_source` on a compressor filter: non-empty and not `"none"` means the
/// compressor is keyed by another source (ducking), not by itself (`compressor-filter.c:201`).
fn sidechain_source(s: &Value) -> Option<&str> {
    let name = s.get("sidechain_source").and_then(Value::as_str)?.trim();
    (!name.is_empty() && !name.eq_ignore_ascii_case("none")).then_some(name)
}

fn compressor_from(s: &Value, sidechain: Option<u64>) -> AudioEffect {
    let n = |k: &str, d: f64| f(s, k, d);
    let ratio = n("ratio", 10.0).clamp(1.0, 32.0);
    let threshold_db = n("threshold", -18.0).clamp(-60.0, 0.0);
    let attack_ms = n("attack_time", 6.0).clamp(0.0, 500.0);
    let release_ms = n("release_time", 60.0).clamp(0.0, 1_000.0);
    let output_db = n("output_gain", 0.0).clamp(-32.0, 32.0);
    if sidechain.is_some() && s.get("voice_only").and_then(Value::as_bool).unwrap_or(false) {
        AudioEffect::SmartDuck {
            ratio,
            threshold_db,
            attack_ms,
            release_ms,
            output_db,
            sidechain,
            vad_threshold: crate::afx::DEFAULT_VAD_THRESHOLD,
        }
    } else {
        AudioEffect::Compressor { ratio, threshold_db, attack_ms, release_ms, output_db, sidechain }
    }
}

pub fn audio_effect_from(kind: &str, s: &Value) -> Option<AudioEffect> {
    let n = |k: &str, d: f64| f(s, k, d);
    Some(match kind {
        "gain_filter" => AudioEffect::Gain { db: n("db", 0.0).clamp(-30.0, 30.0) },
        "invert_polarity_filter" => AudioEffect::InvertPolarity,
        "noise_gate_filter" => {
            let open_db = n("open_threshold", -26.0).clamp(-96.0, 0.0);
            let close_db = n("close_threshold", -32.0).clamp(-96.0, 0.0);
            let attack_ms = n("attack_time", 25.0).clamp(0.0, 10_000.0);
            let hold_ms = n("hold_time", 200.0).clamp(0.0, 10_000.0);
            let release_ms = n("release_time", 150.0).clamp(0.0, 10_000.0);
            if s.get("voice_only").and_then(Value::as_bool).unwrap_or(false) {
                AudioEffect::VoiceGate {
                    open_db,
                    close_db,
                    attack_ms,
                    hold_ms,
                    release_ms,
                    vad_threshold: crate::afx::DEFAULT_VAD_THRESHOLD,
                }
            } else {
                AudioEffect::NoiseGate { open_db, close_db, attack_ms, hold_ms, release_ms }
            }
        }
        "compressor_filter" => {
            // A sidechained compressor ducks under another source; never turn it into a
            // self-compressor (`import_with` resolves `sidechain_source` to a source ID).
            if sidechain_source(s).is_some() {
                return None;
            }
            compressor_from(s, None)
        }
        "limiter_filter" => AudioEffect::Limiter {
            threshold_db: n("threshold", -6.0).clamp(-60.0, 0.0),
            release_ms: n("release_time", 60.0).clamp(0.0, 1_000.0),
        },
        "expander_filter" => {
            let gate = s.get("presets").and_then(Value::as_str) == Some("gate");
            let peak = s.get("detector").and_then(Value::as_str).is_some_and(|d| d.eq_ignore_ascii_case("peak"));
            AudioEffect::Expander {
                ratio: n("ratio", if gate { 10.0 } else { 2.0 }).clamp(1.0, 20.0),
                threshold_db: n("threshold", -40.0).clamp(-60.0, 0.0),
                attack_ms: n("attack_time", 10.0).clamp(0.0, 100.0),
                release_ms: n("release_time", if gate { 125.0 } else { 50.0 }).clamp(0.0, 1_000.0),
                output_db: n("output_gain", 0.0).clamp(-32.0, 32.0),
                rms: !peak,
            }
        }
        "upward_compressor_filter" => AudioEffect::UpwardCompressor {
            // OBS takes 0 to 1 here; more boosts quiet sound past clipping.
            ratio: n("ratio", 0.5).clamp(0.0, 1.0),
            threshold_db: n("threshold", -20.0).clamp(-60.0, 0.0),
            attack_ms: n("attack_time", 10.0).clamp(0.0, 100.0),
            release_ms: n("release_time", 50.0).clamp(0.0, 1_000.0),
            output_db: n("output_gain", 0.0).clamp(-32.0, 32.0),
            knee_db: n("knee_width", 10.0).clamp(0.0, 20.0),
        },
        "basic_eq_filter" => AudioEffect::Eq3 {
            low_db: n("low", 0.0).clamp(-20.0, 20.0),
            mid_db: n("mid", 0.0).clamp(-20.0, 20.0),
            high_db: n("high", 0.0).clamp(-20.0, 20.0),
        },
        // Strong noise removal where the app has it; the light one elsewhere.
        // Default 40 (24 dB attenuation limit, matching RNNoise) keeps voice natural instead of
        // muffling speech; 0 turns the filter off (no delay, no CPU).
        "ferrocast_deepfilter" => {
            let raw = s.get("strength").and_then(Value::as_u64).unwrap_or(u64::from(DEFAULT_DENOISE_STRENGTH));
            if raw == 0 {
                return None;
            }
            AudioEffect::Denoise { strength: raw.clamp(1, 100) as u32 }
        }
        // OBS's Noise Suppression (RNNoise, Speex, or NVAFX) becomes our denoiser too.
        // DeepFilterNet maps strength 1..=50 at 0.6 dB/step (up to 30 dB) and 50..=100 at
        // 0.1 dB/step (up to 35 dB cap). 0 dB turns it off completely:
        // - RNNoise (v2 default): capped at strength 40 (24 dB, matching RNNoise);
        //   when OBS omitted `suppress_level` (OBS hides it for RNNoise), uses strength 40 (24 dB).
        // - Speex (v1 default): full 1..=100 range at 0.6 dB/step.
        // - NVAFX: intensity 0..1 mapped to 1..=40 (0 turns it off).
        "noise_suppress_filter" | "noise_suppress_filter_v2" => {
            let method = match s.get("method").and_then(Value::as_str) {
                Some(m) => m,
                None if kind == "noise_suppress_filter_v2" => "rnnoise",
                None => "speex",
            };
            if method == "nvafx" {
                let intensity = s.get("intensity").and_then(Value::as_f64).unwrap_or(1.0);
                if !intensity.is_finite() || intensity <= 0.0 {
                    return None;
                }
                let strength = (intensity.clamp(0.0, 1.0) * f64::from(RNNOISE_MAX_STRENGTH)).round().clamp(1.0, 100.0);
                return Some(AudioEffect::Denoise { strength: strength as u32 });
            }
            let rnnoise = method == "rnnoise";
            // RNNoise has its own inline engine (OBS ignores the level for it too); 0 dB is off.
            if rnnoise {
                return match s.get("suppress_level").and_then(Value::as_f64) {
                    Some(v) if !v.is_finite() || v >= 0.0 => None,
                    _ => Some(AudioEffect::Rnnoise { amount: 100 }),
                };
            }
            let level = match s.get("suppress_level").and_then(Value::as_f64) {
                Some(v) if !v.is_finite() => return None,
                Some(v) if v >= 0.0 => return None,
                Some(v) => (-v).clamp(0.0, 60.0),
                None if rnnoise => return Some(AudioEffect::Denoise { strength: DEFAULT_DENOISE_STRENGTH }),
                None => 30.0,
            };
            // 0.6 dB a step, as it always was: OBS's -30 dB is strength 50 (30 dB), what a saved
            // scene meant. RNNoise ignores the level in OBS: it is held to what RNNoise takes off.
            let level = if rnnoise { level.min(24.0) } else { level };
            AudioEffect::Denoise { strength: (level / 0.6).round().clamp(1.0, 100.0) as u32 }
        }
        _ => return None,
    })
}

/// A source's push-to-talk or push-to-mute (OBS saves `<key>` on or off and `<key>-delay` in ms): its
/// release delay when it is on (at most 5 s), else None.
fn push_gate(s: &Value, key: &str) -> Option<u32> {
    s.get(key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
        .then(|| s.get(format!("{key}-delay")).and_then(Value::as_u64).unwrap_or(0).min(5_000) as u32)
}

/// Default denoiser strength: 40, 24 dB (what RNNoise takes off), gentle on the voice. (A strength
/// means the same dB as it always did: 0.6 a step up to 50, then 0.1.)
const DEFAULT_DENOISE_STRENGTH: u32 = 40;
/// What an OBS RNNoise or NVIDIA setting at its fullest takes off here: 40, 24 dB.
const RNNOISE_MAX_STRENGTH: u32 = 40;

/// A source kind the engine plays, from OBS's id and settings; Err with what it is otherwise.
/// macOS's notification banners (and Notification Center, and the desktop's widgets), by bundle id.
pub const NOTIFICATIONS: &str = "com.apple.notificationcenterui";

/// An app's name without the invisible marks some apps put in it (WhatsApp's is U+200E then
/// "WhatsApp"), trimmed: what names are shown and matched by, so "WhatsApp" finds it.
pub fn app_name(name: &str) -> String {
    name.chars()
        .filter(
            |c| !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'),
        )
        .collect::<String>()
        .trim()
        .to_string()
}

/// What a display capture leaves out, from the document's `ferrocast.privacy`: notifications
/// (unless `hide_notifications` is false) and the apps in `hide_apps`.
pub fn privacy_hide(doc: &Value) -> Vec<String> {
    let p = &doc["ferrocast"]["privacy"];
    let mut hide: Vec<String> = Vec::new();
    if p["hide_notifications"].as_bool() != Some(false) {
        hide.push(NOTIFICATIONS.into());
    }
    hide.extend(
        p["hide_apps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|a| !a.is_empty())
            .map(String::from),
    );
    hide
}

/// What a display capture leaves out: everything Privacy hides, and the apps this capture
/// leaves out itself (`exclude_apps`, bundle ids).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn with_own_hide(hide: &[String], s: &Value) -> Vec<String> {
    let mut out = hide.to_vec();
    for a in s.get("exclude_apps").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !a.is_empty() && !out.iter().any(|h| h == a) {
            out.push(a.to_string());
        }
    }
    out
}

/// The files in an OBS file list (`[{ value, hidden }]`), a folder's files with one of `exts`
/// in its place (sorted by name), hidden ones left out.
fn files_of(list: Option<&Value>, exts: &[&str]) -> Vec<std::path::PathBuf> {
    let has_ext = |p: &std::path::Path| {
        p.extension().and_then(|e| e.to_str()).is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
    };
    let mut out = Vec::new();
    for e in list.and_then(Value::as_array).into_iter().flatten() {
        if e.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(v) = e.get("value").and_then(Value::as_str).filter(|v| !v.is_empty()) else { continue };
        let p = std::path::PathBuf::from(v);
        if p.is_dir() {
            let mut inside: Vec<_> = std::fs::read_dir(&p)
                .into_iter()
                .flatten()
                .flatten()
                .map(|f| f.path())
                .filter(|f| f.is_file() && has_ext(f))
                .collect();
            inside.sort();
            out.extend(inside);
        } else {
            out.push(p);
        }
    }
    out
}

const PICTURES: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];
const MEDIA: &[&str] =
    &["mp4", "m4v", "mov", "mkv", "webm", "flv", "ts", "avi", "mp3", "m4a", "aac", "wav", "ogg", "opus", "flac"];

/// A capture's mouse-pointer switch (`key` differs by kind), on when it isn't set, as in OBS.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn cursor_on(s: &Value, key: &str) -> bool {
    s.get(key).and_then(Value::as_bool).unwrap_or(true)
}

/// A camera's device (under `key`, which differs by kind), with the size ("1920x1080") and
/// frame rate asked of it when picked; "" and 0 leave the camera's own.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
fn camera_spec(s: &Value, key: &str) -> crate::engine::CameraSpec {
    let size = s.get("resolution").and_then(Value::as_str).and_then(|r| {
        let (w, h) = r.split_once('x')?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    });
    let fps = s.get("fps").and_then(Value::as_u64).filter(|f| (1..=240).contains(f)).map(|f| f as u32);
    crate::engine::CameraSpec {
        id: s.get(key).and_then(Value::as_str).unwrap_or_default().to_string(),
        size: size.filter(|&(w, h): &(u32, u32)| w > 0 && h > 0),
        fps,
    }
}

/// A Mac Display or Application Capture's display: the number picked and the display's UUID
/// ("display_uuid", as OBS keeps it; OBS 30 may keep only that), found when it opens: by
/// UUID when the number changed, and a display that isn't connected fails to open there and
/// is tried again, so a screen plugged back in comes back by itself. Neither kept: the first.
#[cfg(target_os = "macos")]
fn display_of(s: &Value) -> (u32, Option<String>) {
    let uuid = s.get("display_uuid").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string);
    match s.get("display").and_then(Value::as_u64).map(|v| v as u32) {
        Some(n) => (n, uuid),
        // Only its UUID: a number none has, so it's found by the UUID alone.
        None if uuid.is_some() => (0, uuid),
        None => (crate::screen::shareable().ok().and_then(|(d, _)| d.first().map(|d| d.id)).unwrap_or(0), None),
    }
}

fn kind_from(id: &str, s: &Value, canvas: (u32, u32), hide: &[String]) -> Result<(SourceKind, bool), String> {
    let text_of = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    Ok(match id {
        "color_source" | "color_source_v2" | "color_source_v3" => (
            SourceKind::Color {
                // 0 (or none) is the canvas's size, as OBS's defaults have it.
                width: s.get("width").and_then(Value::as_u64).filter(|v| *v > 0).map_or(canvas.0, |v| v as u32),
                height: s.get("height").and_then(Value::as_u64).filter(|v| *v > 0).map_or(canvas.1, |v| v as u32),
                // OBS's default: light grey for the v3 source, white for the older two.
                rgba: color(s.get("color").and_then(Value::as_u64).unwrap_or(if id == "color_source_v3" {
                    0xFFD1_D1D1
                } else {
                    0xFFFF_FFFF
                })),
            },
            false,
        ),
        "image_source" => (SourceKind::Image(text_of("file").into()), false),
        // OBS's Image Slide Show: its files (a folder's pictures), slide time and fade.
        "slideshow" | "slideshow_v2" | "image_slide_show" => {
            let files = files_of(s.get("files"), PICTURES);
            if files.is_empty() {
                return Err("a slideshow with no pictures".into());
            }
            let n = |k: &str, d: u64| s.get(k).and_then(Value::as_u64).unwrap_or(d);
            let cut = s.get("transition").and_then(Value::as_str) == Some("cut");
            let slides = crate::source::series::Slides {
                files,
                every_ms: n("slide_time", 8000).clamp(50, 3_600_000),
                fade_ms: if cut { 0 } else { n("transition_speed", 700).min(10_000) },
                looping: s.get("loop").and_then(Value::as_bool).unwrap_or(true),
                random: s.get("randomize").and_then(Value::as_bool).unwrap_or(false),
            };
            (SourceKind::Slides(slides), false)
        }
        // OBS's VLC Video Source: its playlist, one file after another.
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        "vlc_source" => {
            let files = files_of(s.get("playlist"), MEDIA);
            if files.is_empty() {
                return Err("a playlist with no files".into());
            }
            let p = crate::source::series::Playlist {
                files,
                looping: s.get("loop").and_then(Value::as_bool).unwrap_or(true),
                random: s.get("shuffle").and_then(Value::as_bool).unwrap_or(false),
            };
            (SourceKind::Playlist(p), true)
        }
        "text_ft2_source" | "text_ft2_source_v2" | "text_gdiplus" | "text_gdiplus_v2" | "text_gdiplus_v3" => {
            let style = text_style_of(id, s);
            (SourceKind::Text { text: text_of("text"), style }, false)
        }
        "ferrocast_visualizer" => {
            let n = |k: &str, d: u64| s.get(k).and_then(Value::as_u64).unwrap_or(d);
            let of = text_of("source");
            let spec = crate::source::visualizer::VisualizerSpec {
                of: (!of.trim().is_empty()).then_some(of),
                bars: n("bars", 32).clamp(8, 64) as u32,
                width: n("width", 800).clamp(16, 3840) as u32,
                height: n("height", 200).clamp(8, 2160) as u32,
                rgba: color(s.get("color").and_then(Value::as_u64).unwrap_or(0xFFFF_FFFF)),
                mirror: s.get("mirror").and_then(Value::as_bool).unwrap_or(false),
            };
            (SourceKind::Visualizer(spec), false)
        }
        "ferrocast_inputs" => {
            use crate::source::inputs::{InputSpec, LAYOUTS, layout};
            let pick = text_of("layout");
            let text = match LAYOUTS.iter().find(|(id, ..)| *id == pick) {
                Some((.., l)) => (*l).to_string(),
                None if pick == "custom" => text_of("keys"),
                None => LAYOUTS[0].2.to_string(),
            };
            let c = |k: &str, d: u64| color(s.get(k).and_then(Value::as_u64).unwrap_or(d));
            let spec = InputSpec {
                rows: layout(&text)?,
                cap: s.get("size").and_then(Value::as_u64).unwrap_or(64).clamp(16, 256) as u32,
                rest: c("color_rest", 0xCC28_2828),
                held: c("color_held", 0xFF1F_5AFF),
                text: c("color_text", 0xFFFF_FFFF),
            };
            (SourceKind::Inputs(spec), false)
        }
        "ferrocast_web_text" => {
            let url = text_of("url");
            let u = url.trim().to_ascii_lowercase();
            if !(u.starts_with("https://") || u.starts_with("http://")) {
                return Err("a web text source needs an http or https address".into());
            }
            let w = crate::source::webtext::WebText {
                url: url.trim().to_string(),
                path: text_of("path").trim().to_string(),
                words: s.get("words").and_then(Value::as_str).unwrap_or("{}").to_string(),
                every_s: s.get("every").and_then(Value::as_u64).unwrap_or(30).clamp(5, 3600),
                style: text_style_of(id, s),
            };
            (SourceKind::WebText(w), false)
        }
        "ferrocast_countdown" => {
            use crate::source::countdown::{CountTo, Countdown};
            let to = if s.get("mode").and_then(Value::as_str) == Some("until") {
                CountTo::Until(next_time_of_day(&text_of("until"))?)
            } else {
                let n = |k: &str, hi: u64| s.get(k).and_then(Value::as_u64).unwrap_or(0).min(hi);
                CountTo::For(std::time::Duration::from_secs(n("minutes", 1440) * 60 + n("seconds", 59)))
            };
            let c = Countdown { to, before: text_of("before"), end: text_of("end"), style: text_style_of(id, s) };
            (SourceKind::Countdown(c), false)
        }
        // Instant replay (OBS's Replay Source, built in): the last replay saved, played once
        // from the start each time a new one comes (the app sets its file). Clear until then.
        "ferrocast_replay" => {
            let path = text_of("local_file");
            if path.is_empty() {
                // Canvas-sized, so fitting it before the first replay fits the replay too.
                (SourceKind::Color { width: canvas.0.max(1), height: canvas.1.max(1), rgba: [0, 0, 0, 0] }, false)
            } else {
                (SourceKind::Media { path: path.into(), options: crate::ffsrc::MediaOptions::default() }, true)
            }
        }
        "ffmpeg_source" => {
            // A network address (a guest's camera, an RTMP or HLS stream): the app reads it
            // with FFmpeg and hands its pictures in, fitted into 1280x720.
            if s.get("is_local_file").and_then(Value::as_bool) == Some(false) {
                return Ok((SourceKind::Fed { width: 1280, height: 720 }, true));
            }
            (
                SourceKind::Media {
                    path: text_of("local_file").into(),
                    options: crate::ffsrc::MediaOptions {
                        looping: s.get("looping").and_then(Value::as_bool).unwrap_or(false),
                        restart_on_activate: s.get("restart_on_activate").and_then(Value::as_bool).unwrap_or(true),
                        close_when_inactive: s.get("close_when_inactive").and_then(Value::as_bool).unwrap_or(false),
                        clear_on_media_end: s.get("clear_on_media_end").and_then(Value::as_bool).unwrap_or(true),
                        speed_percent: s
                            .get("speed_percent")
                            .and_then(Value::as_u64)
                            .map_or(100, |v| v.clamp(1, 200) as u32),
                        hw_decode: s.get("hw_decode").and_then(Value::as_bool).unwrap_or(true),
                    },
                },
                true,
            )
        }
        #[cfg(target_os = "macos")]
        "screen_capture" | "display_capture" => {
            let n = |k: &str| s.get(k).and_then(Value::as_u64).map(|v| v as u32);
            let cursor = cursor_on(s, "show_cursor");
            match (s.get("type").and_then(Value::as_u64).unwrap_or(0), n("window")) {
                // Window Capture, by its window number (as OBS keeps it), with its app's sound
                // (a browser's video heard as it's shown; muted or turned down in the mixer).
                // Its app and title (saved when it was picked) find it again after its app
                // opened again with a new window number.
                (1, Some(w)) => (
                    SourceKind::Window { id: w, cursor, app: text_of("owner_name"), title: text_of("window_name") },
                    true,
                ),
                (1, None) => return Err("a window capture with no window picked".into()),
                (0, _) => {
                    // The display picked (found again by its UUID when its number changed), else
                    // the first.
                    let (display, uuid) = display_of(s);
                    // With what the Mac plays (Ferrocast's own sound left out), as OBS's Display
                    // Capture: switched from Window to Screen it went silent (owner, 12 Nov).
                    (SourceKind::Screen { display, uuid, sound: true, hide: with_own_hide(hide, s), cursor }, true)
                }
                // Application Capture: one app's windows (its bundle id) on a display.
                (2, _) => {
                    let (display, uuid) = display_of(s);
                    let app = text_of("application");
                    if app.is_empty() {
                        return Err("an Application Capture with no app picked".into());
                    }
                    // With the app's sound, as OBS's Application Capture.
                    (SourceKind::App { display, uuid, app, sound: true, cursor }, true)
                }
                _ => return Err("an unknown screen capture method".into()),
            }
        }
        #[cfg(target_os = "macos")]
        "av_capture_input" | "av_capture_input_v2" | "macos-avcapture" | "macos-avcapture-fast" => {
            (SourceKind::Camera(camera_spec(s, "device")), false)
        }
        // What the Mac plays: all of it (an app's own sound isn't separated yet).
        #[cfg(target_os = "macos")]
        "sck_audio_capture" | "coreaudio_output_capture" => {
            match s.get("type").and_then(Value::as_i64).unwrap_or(0) {
                0 => (SourceKind::DesktopSound, true),
                // Application Audio Capture: one app's sound (its bundle id).
                1 => {
                    let app = text_of("application");
                    if app.is_empty() {
                        return Err("an Application Audio Capture with no app picked".into());
                    }
                    (SourceKind::AppSound(app), true)
                }
                _ => return Err("an unknown audio capture method".into()),
            }
        }
        #[cfg(target_os = "macos")]
        "coreaudio_input_capture" => {
            // "default" stays "default": it follows the system's microphone, as in OBS (it was
            // fixed to the first one listed, never the one picked in System Settings).
            let dev = text_of("device_id");
            let dev = if dev.is_empty() { "default".to_string() } else { dev };
            (SourceKind::Microphone(dev), true)
        }
        // Windows: OBS's own source kinds.
        #[cfg(target_os = "windows")]
        "monitor_capture" => {
            let (display, uuid) = crate::win_logic::parse_obs_monitor(s);
            let cursor = cursor_on(s, "capture_cursor");
            (SourceKind::Screen { display, uuid, sound: false, hide: hide.to_vec(), cursor }, false)
        }
        #[cfg(target_os = "windows")]
        "window_capture" | "game_capture" => {
            // Game Capture of one window is a window here; "any full-screen game" isn't yet.
            if id == "game_capture"
                && s.get("capture_mode").and_then(Value::as_str).unwrap_or("any_fullscreen") != "window"
            {
                return Err("Game Capture of any full-screen game (use Display Capture)".into());
            }
            let w = match s.get("window") {
                Some(Value::Number(n)) => n.as_u64().map(|v| v as u32),
                // OBS's "title:class:exe" (its colons written #3A): the open window of that title.
                Some(Value::String(t)) => {
                    let title = t.split(':').next().unwrap_or("").replace("#3A", ":");
                    crate::screen::shareable()
                        .ok()
                        .and_then(|(_, ws)| ws.into_iter().find(|w| w.title == title).map(|w| w.id))
                }
                _ => None,
            };
            match w {
                // With its app's sound, as on a Mac (muted or turned down in the mixer).
                // Window Capture's switch is "cursor", Game Capture's "capture_cursor".
                Some(w) => {
                    let cursor = cursor_on(s, if id == "game_capture" { "capture_cursor" } else { "cursor" });
                    // OBS's "title:class:exe" names its window too; ours keeps app and title.
                    let (app, title) = match s.get("window") {
                        Some(Value::String(t)) => {
                            let mut parts = t.split(':').map(|p| p.replace("#3A", ":"));
                            let title = parts.next().unwrap_or_default();
                            let exe = parts.nth(1).unwrap_or_default();
                            (crate::win_logic::strip_exe_suffix(&exe).to_string(), title)
                        }
                        _ => (text_of("owner_name"), text_of("window_name")),
                    };
                    (SourceKind::Window { id: w, cursor, app, title }, true)
                }
                None => return Err("a window capture whose window isn't open".into()),
            }
        }
        #[cfg(target_os = "windows")]
        "dshow_input" => (SourceKind::Camera(camera_spec(s, "video_device_id")), false),
        #[cfg(target_os = "windows")]
        "wasapi_output_capture" | "wasapi_process_output_capture" => {
            if id == "wasapi_process_output_capture" {
                // OBS keeps the window as "title:class:program.exe" (colons written #3A): the
                // program is what's heard (its first open window's process).
                let w = text_of("window");
                let app = w.rsplit(':').next().unwrap_or("").replace("#3A", ":");
                let app = crate::win_logic::strip_exe_suffix(&app).to_string();
                if app.is_empty() {
                    return Err("an Application Audio Capture with no app picked".into());
                }
                return Ok((SourceKind::AppSound(app), true));
            }
            (SourceKind::DesktopSound, true)
        }
        #[cfg(target_os = "windows")]
        "wasapi_input_capture" => {
            // OBS keeps Windows' endpoint id ("{0.0.1…}"): the system's microphone stands in.
            let dev = text_of("device_id");
            let dev = if dev.is_empty() || dev.starts_with('{') { "default".to_string() } else { dev };
            (SourceKind::Microphone(dev), true)
        }
        // Linux: OBS's own source kinds (X11 screen, Video4Linux, PulseAudio).
        #[cfg(target_os = "linux")]
        "xshm_input" | "xshm_input_v2" => {
            let display = s.get("screen").and_then(Value::as_u64).unwrap_or(0) as u32;
            let cursor = cursor_on(s, "show_cursor");
            (SourceKind::Screen { display, uuid: None, sound: false, hide: hide.to_vec(), cursor }, false)
        }
        // Wayland's Window Capture: the desktop's picker offers windows (a screen source with
        // a number of its own); X11 lists none yet.
        #[cfg(target_os = "linux")]
        "window_capture" if crate::linux::portal::is_wayland() => {
            let cursor = cursor_on(s, "cursor");
            let display = crate::linux::screen::WAYLAND_WINDOW;
            (SourceKind::Screen { display, uuid: None, sound: false, hide: hide.to_vec(), cursor }, false)
        }
        #[cfg(target_os = "linux")]
        "v4l2_input" => (SourceKind::Camera(camera_spec(s, "device_id")), false),
        #[cfg(target_os = "linux")]
        "pulse_output_capture" => (SourceKind::DesktopSound, true),
        #[cfg(target_os = "linux")]
        "pulse_input_capture" => {
            let dev = text_of("device_id");
            (SourceKind::Microphone(if dev.is_empty() { "default".into() } else { dev }), true)
        }
        // An NDI source (DistroAV's kind): the app reads it from the network and hands it in.
        "ndi_source" => (SourceKind::Fed { width: 1920, height: 1080 }, true),
        // A web page (OBS's Browser source, or Ferrocast's own): the app renders it and hands
        // its pictures in. OBS's own size keys; 800x600 when it says none.
        "browser_source" | "ferrocast_web" => {
            let n = |k: &str, d: u32| s.get(k).and_then(Value::as_u64).filter(|v| *v > 0).map_or(d, |v| v as u32);
            // OBS: a page's sound is in the mixer only with "Control audio via OBS" ticked
            // (`reroute_audio`). A page without it is a picture: no mixer row, no silent meter.
            let sound = s.get("reroute_audio").and_then(Value::as_bool) == Some(true);
            (SourceKind::Fed { width: n("width", 800), height: n("height", 600) }, sound)
        }
        other => return Err(other.to_string()),
    })
}

pub fn placement_of(it: &Value) -> Placement {
    let xy = |k: &str, d: f32| {
        let v = it.get(k);
        (v.map_or(d, |v| f(v, "x", f64::from(d))), v.map_or(d, |v| f(v, "y", f64::from(d))))
    };
    let (x, y) = xy("pos", 0.0);
    let (scale_x, scale_y) = xy("scale", 1.0);
    let (bw, bh) = xy("bounds", 0.0);
    let crop = |k: &str| it.get(k).and_then(Value::as_i64).unwrap_or(0).max(0) as u32;
    Placement {
        x,
        y,
        rotation: f(it, "rot", 0.0),
        scale_x,
        scale_y,
        alignment: it.get("align").and_then(Value::as_u64).unwrap_or(5) as u32,
        bounds: match it.get("bounds_type").and_then(Value::as_u64).unwrap_or(0) {
            1 => Bounds::Stretch,
            2 => Bounds::Fit,
            3 => Bounds::Fill,
            4 => Bounds::Width,
            5 => Bounds::Height,
            6 => Bounds::Max,
            _ => Bounds::None,
        },
        bounds_alignment: it.get("bounds_align").and_then(Value::as_u64).unwrap_or(0) as u32,
        bounds_width: bw,
        bounds_height: bh,
        crop: [crop("crop_left"), crop("crop_top"), crop("crop_right"), crop("crop_bottom")],
    }
}

/// A Text source's look from its settings (FreeType's keys, or GDI+'s for `text_gdiplus*`).
fn text_style_of(id: &str, s: &Value) -> TextStyle {
    let font = s.get("font").cloned().unwrap_or(Value::Null);
    let flags = font.get("flags").and_then(Value::as_u64).unwrap_or(0);
    let gdi = id.starts_with("text_gdiplus");
    let c1 = color(s.get(if gdi { "color" } else { "color1" }).and_then(Value::as_u64).unwrap_or(0xFFFF_FFFF));
    let c2 = (!gdi).then(|| color(s.get("color2").and_then(Value::as_u64).unwrap_or(0xFFFF_FFFF)));
    TextStyle {
        font: font.get("face").and_then(Value::as_str).unwrap_or_default().to_string(),
        size: font.get("size").and_then(Value::as_f64).unwrap_or(48.0) as f32,
        bold: flags & 1 != 0,
        italic: flags & 2 != 0,
        color: c1,
        gradient: c2.filter(|c| *c != c1),
        outline: s.get("outline").and_then(Value::as_bool).unwrap_or(false).then_some((2.0, [0, 0, 0, 255])),
        shadow: s.get("drop_shadow").and_then(Value::as_bool).unwrap_or(false).then_some(((4, 4), [0, 0, 0, 255])),
        wrap_width: s
            .get("word_wrap")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            .then(|| s.get("custom_width").and_then(Value::as_u64).unwrap_or(0) as u32)
            .filter(|w| *w > 0),
        align: match s.get("align").and_then(Value::as_str) {
            Some("center") => TextAlign::Center,
            Some("right") => TextAlign::Right,
            _ => TextAlign::Left,
        },
        background: background_of(s),
        padding: if background_of(s).is_some() { 12 } else { 0 },
        ..TextStyle::default()
    }
}

/// A box behind the text (OBS's Text GDI+ keys): its colour, seen through as much as
/// `bk_opacity` (0 to 100) leaves; none at 0.
fn background_of(s: &Value) -> Option<[u8; 4]> {
    let opacity = s.get("bk_opacity").and_then(Value::as_u64).unwrap_or(0).min(100);
    if opacity == 0 {
        return None;
    }
    let mut c = color(s.get("bk_color").and_then(Value::as_u64).unwrap_or(0xFF00_0000));
    c[3] = ((opacity * 255 + 50) / 100) as u8;
    Some(c)
}

/// The next time the local clock reads `hm` ("21:30"), as milliseconds since 1970 (UTC):
/// today if it's still ahead, else tomorrow.
fn next_time_of_day(hm: &str) -> Result<u64, String> {
    use chrono::{Duration as Days, Local, NaiveTime, TimeZone};
    let bad = || format!("a countdown time is written like 21:30, not \"{hm}\"");
    let t = NaiveTime::parse_from_str(hm.trim(), "%H:%M").map_err(|_| bad())?;
    let now = Local::now();
    let today = now.date_naive().and_time(t);
    let at = if today > now.naive_local() { today } else { today + Days::days(1) };
    let local = Local.from_local_datetime(&at).earliest().ok_or_else(bad)?;
    u64::try_from(local.timestamp_millis()).map_err(|_| bad())
}

/// What a Source Clone shows.
#[derive(Debug, PartialEq)]
enum CloneOf {
    /// A source's picture (its id), with these filters.
    Source(u64, Vec<crate::Effect>),
    /// A scene, with these filters.
    Scene(String, Vec<crate::Effect>),
}

/// How deep a clone of a clone of… may go.
const CLONE_DEPTH: usize = 8;

/// Follows `target` (through other clones) to the source or scene it shows: its filters first
/// when `with_filters`, then each clone's own on the way, then `own`.
fn clone_of(
    name: &str,
    target: &str,
    with_filters: bool,
    own: &[crate::Effect],
    clones: &[(String, String, bool, Vec<crate::Effect>)],
    ids: &[(String, u64, Vec<crate::Effect>, bool)],
    scene_names: &[String],
) -> Result<CloneOf, String> {
    let mut at = target.to_string();
    let mut on_the_way: Vec<crate::Effect> = Vec::new();
    let mut with = with_filters;
    for _ in 0..CLONE_DEPTH {
        if at.is_empty() {
            return Err("Source Clone has no source picked".into());
        }
        if at == name {
            return Err("Source Clone can't show itself".into());
        }
        if let Some((_, id, effects, _)) = ids.iter().find(|(n, ..)| *n == at) {
            let mut all = if with { effects.clone() } else { Vec::new() };
            all.extend(on_the_way);
            all.extend(own.iter().cloned());
            return Ok(CloneOf::Source(*id, all));
        }
        if scene_names.contains(&at) {
            on_the_way.extend(own.iter().cloned());
            return Ok(CloneOf::Scene(at, on_the_way));
        }
        let Some((_, next, next_with, next_own)) = clones.iter().find(|(n, ..)| *n == at) else {
            return Err(format!("Source Clone shows \"{at}\", which isn't there"));
        };
        // A clone of a clone: that one's own filters come after its source's.
        let mut front = next_own.clone();
        front.extend(on_the_way);
        on_the_way = front;
        with = with && *next_with;
        at = next.clone();
    }
    Err("Source Clone goes round in a circle".into())
}

/// Reads a collection. `canvas` sizes colour sources that don't say.
pub fn import(doc: &Value, canvas: (u32, u32)) -> Imported {
    import_with(doc, canvas, &|_| None)
}

/// A capture switched to a method still waiting for its pick (Window or App with nothing
/// chosen yet): the engine keeps what it showed until something is picked, instead of a black
/// hole while the list is open (owner's recording, 10 Nov).
fn waiting_for_pick(what: &str) -> bool {
    what.ends_with("no window picked") || what.ends_with("no app picked")
}

/// Whether a source of `kind` brings sound into the mix (as `kind_from` says for it).
fn heard(kind: &SourceKind) -> bool {
    match kind {
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        SourceKind::Window { .. } | SourceKind::DesktopSound => true,
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        SourceKind::AppSound(_) => true,
        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        SourceKind::Screen { sound, .. } => *sound,
        #[cfg(target_os = "macos")]
        SourceKind::App { sound, .. } => *sound,
        _ => false,
    }
}

/// The device a camera or capture card source opens (kind and settings as OBS saves them), as
/// compared: Windows' DirectShow ids are "Name:path" and OBS writes a colon in the name as
/// "#3A", so they're matched on the path, any case. None for any other kind, or none picked.
pub fn camera_device(kind: &str, settings: &Value) -> Option<String> {
    let key = match kind {
        "av_capture_input" | "av_capture_input_v2" | "macos-avcapture" | "macos-avcapture-fast" => "device",
        "dshow_input" => "video_device_id",
        "v4l2_input" => "device_id",
        _ => return None,
    };
    let id = settings.get(key).and_then(Value::as_str).filter(|d| !d.is_empty())?.replace("#3A", ":");
    Some(match id.rsplit_once(':') {
        Some((_, path)) if path.contains('\\') || path.contains('?') => path.to_lowercase(),
        _ => id,
    })
}

/// Native OBS camera source `id` and device-setting key accepted by [`import`] on this OS.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
#[must_use]
pub fn native_camera_kind_and_key() -> (&'static str, &'static str) {
    #[cfg(target_os = "macos")]
    {
        ("av_capture_input_v2", "device")
    }
    #[cfg(target_os = "windows")]
    {
        ("dshow_input", "video_device_id")
    }
    #[cfg(target_os = "linux")]
    {
        ("v4l2_input", "device_id")
    }
}

/// Whether `kind` is an OBS/Ferrocast audio filter id (lives on the source, never overridden
/// per scene item).
#[must_use]
pub fn is_audio_filter_kind(kind: &str) -> bool {
    matches!(
        kind,
        "gain_filter"
            | "invert_polarity_filter"
            | "noise_gate_filter"
            | "compressor_filter"
            | "limiter_filter"
            | "expander_filter"
            | "upward_compressor_filter"
            | "basic_eq_filter"
            | "ferrocast_deepfilter"
            | "noise_suppress_filter"
            | "noise_suppress_filter_v2"
            | "ferrocast_vst"
    )
}

fn push_video_filter(
    flt: &Value,
    owner: &str,
    next_id: &mut u64,
    effects: &mut Vec<crate::Effect>,
    out: &mut Imported,
) -> bool {
    if flt.get("enabled").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    let kind = flt.get("versioned_id").or_else(|| flt.get("id")).and_then(Value::as_str).unwrap_or_default();
    let fs = flt.get("settings").cloned().unwrap_or(Value::Null);
    if kind == "mask_filter" || kind == "mask_filter_v2" {
        // Its picture becomes a source of its own, shown in no scene.
        match mask_from(kind, &fs, *next_id) {
            Some((e, path)) => {
                let fname = flt.get("name").and_then(Value::as_str).unwrap_or(kind);
                out.sources.push(ImportedSource {
                    id: *next_id,
                    name: format!("{owner}: {fname}"),
                    kind: SourceKind::Image(path),
                    sound: None,
                    sound_effects: Vec::new(),
                    global: false,
                    global_vertical: false,
                });
                *next_id += 1;
                effects.push(e);
            }
            None => out.skipped.push(format!("{owner}: the filter {kind} (no picture chosen)")),
        }
        return true;
    }
    if kind == "ferrocast_remove_background" && !cfg!(any(target_os = "macos", target_os = "windows")) {
        out.skipped.push(format!("{owner}: the filter {kind} (on a Mac and Windows only so far)"));
        return true;
    }
    if kind == "ferrocast_remove_background" {
        let fname = flt.get("name").and_then(Value::as_str).unwrap_or(kind);
        out.sources.push(ImportedSource {
            id: *next_id,
            name: format!("{owner}: {fname}"),
            kind: SourceKind::Fed { width: 320, height: 180 },
            sound: None,
            sound_effects: Vec::new(),
            global: false,
            global_vertical: false,
        });
        let int = |k: &str, d: i64, lo: i64, hi: i64| fs.get(k).and_then(Value::as_i64).unwrap_or(d).clamp(lo, hi);
        effects.push(Effect::Cutout {
            mask: *next_id,
            blur: int("mode", 0, 0, 1) == 1,
            blur_px: int("blur", 24, 2, 100) as f32,
            soft: int("soft", 10, 0, 40) as f32 / 100.0,
        });
        *next_id += 1;
        return true;
    }
    if kind == "ferrocast_shader" {
        let fname = flt.get("name").and_then(Value::as_str).unwrap_or(kind);
        match shader_from(&fs) {
            Ok(e) => effects.push(e),
            Err(why) => out.skipped.push(format!("{owner}: the shader effect \"{fname}\" ({why})")),
        }
        return true;
    }
    if let Some(e) = effect_from(kind, &fs) {
        effects.push(e);
        return true;
    }
    false
}

fn parse_video_effects(
    filters: &[Value],
    owner: &str,
    next_id: &mut u64,
    effects: &mut Vec<crate::Effect>,
    out: &mut Imported,
) {
    for flt in filters {
        if push_video_filter(flt, owner, next_id, effects, out) {
            continue;
        }
        let kind = flt.get("versioned_id").or_else(|| flt.get("id")).and_then(Value::as_str).unwrap_or_default();
        if !is_audio_filter_kind(kind) {
            out.skipped.push(format!("{owner}: the filter {kind}"));
        }
    }
}

/// [`import`], with `before` giving what each source (by name) was running as: a capture
/// waiting for its pick keeps that.
pub fn import_with(doc: &Value, canvas: (u32, u32), before: &dyn Fn(&str) -> Option<SourceKind>) -> Imported {
    let mut out = Imported {
        current: doc.get("current_program_scene").and_then(Value::as_str).map(String::from),
        ..Default::default()
    };
    let sources = doc.get("sources").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut ids: Vec<(String, u64, Vec<crate::Effect>, bool)> = Vec::new();
    let mut next_id = 1u64;
    let is_scene = |s: &Value| matches!(s.get("id").and_then(Value::as_str), Some("scene" | "group"));
    let scene_names: Vec<String> = sources
        .iter()
        .filter(|s| is_scene(s))
        .filter_map(|s| s.get("name").and_then(Value::as_str).map(String::from))
        .collect();
    // Groups and their boxes.
    let groups: Vec<(String, (u32, u32))> = sources
        .iter()
        .filter(|s| s.get("id").and_then(Value::as_str) == Some("group"))
        .filter_map(|s| {
            let set = s.get("settings")?;
            let size = |k: &str| set.get(k).and_then(Value::as_u64).unwrap_or(0) as u32;
            Some((s.get("name")?.as_str()?.to_string(), (size("cx"), size("cy"))))
        })
        .collect();
    let channels: Vec<Value> = CHANNELS.iter().filter_map(|k| doc.get(*k).cloned()).collect();
    let hide = privacy_hide(doc);
    // Source Clone (Exeldro's plugin, built in): its name, the source or scene it shows,
    // whether that one's filters come along, and its own filters.
    let mut clones: Vec<(String, String, bool, Vec<crate::Effect>)> = Vec::new();
    // Each camera or capture card opened, by device, and the source that opens it.
    let mut devices: Vec<(String, String)> = Vec::new();
    // OBS source UUIDs (for resolving `sidechain_source` when saved as a UUID instead of a name).
    let mut source_uuids: Vec<(u64, String)> = Vec::new();
    // Placeholder tokens (`u64::MAX - idx`) placed in `sound_effects` for sidechained compressors
    // so filter-chain order is preserved and targets are resolved once every source and global
    // channel has its ID (`AuxAudioDevice1` often sits after scene sources).
    let mut pending_sidechains: Vec<(u64, String)> = Vec::new();
    for (s, global) in sources.iter().map(|s| (s, false)).chain(channels.iter().map(|s| (s, true))) {
        let id = s.get("versioned_id").or_else(|| s.get("id")).and_then(Value::as_str).unwrap_or_default();
        let name = s.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        if id == "scene" || id == "group" {
            continue;
        }
        let settings = s.get("settings").cloned().unwrap_or(Value::Null);
        let (mut effects, mut sound_effects) = (Vec::new(), Vec::new());
        for flt in s.get("filters").and_then(Value::as_array).into_iter().flatten() {
            if push_video_filter(flt, &name, &mut next_id, &mut effects, &mut out) {
                continue;
            }
            let kind = flt.get("versioned_id").or_else(|| flt.get("id")).and_then(Value::as_str).unwrap_or_default();
            let fs = flt.get("settings").cloned().unwrap_or(Value::Null);
            if kind == "ferrocast_vst" {
                let fname = flt.get("name").and_then(Value::as_str).unwrap_or(kind);
                if crate::afx::plugins_disabled() {
                    out.skipped.push(format!("{name}: the VST plugin \"{fname}\" (disabled in Safe Mode)"));
                } else {
                    match vst_effect(&name, fname, &fs) {
                        Some(e) => sound_effects.push(e),
                        None => out.skipped.push(format!("{name}: the VST plugin \"{fname}\" (none picked)")),
                    }
                }
            } else if kind == "compressor_filter"
                && let Some(sc) = sidechain_source(&fs)
            {
                let tok = u64::MAX - pending_sidechains.len() as u64;
                pending_sidechains.push((tok, sc.to_string()));
                sound_effects.push(compressor_from(&fs, Some(tok)));
            } else if let Some(e) = audio_effect_from(kind, &fs) {
                sound_effects.push(e);
            } else if matches!(kind, "noise_suppress_filter" | "noise_suppress_filter_v2" | "ferrocast_deepfilter") {
                // 0 dB / 0 strength means intentionally off (bypassed), not an unsupported filter.
            } else {
                out.skipped.push(format!("{name}: the filter {kind}"));
            }
        }
        // Noise removal twice (OBS's Noise Suppression, which runs the strong one here, and
        // Strong noise removal on the same mic): run once, at the stronger setting. Two in a
        // row cleaned no more and held the voice back twice as long, and the whole mix waited
        // for it (165 ms, 18 Nov).
        if sound_effects.iter().any(|e| matches!(e, AudioEffect::Denoise { .. })) {
            // Strong removal on the same mic already cleans: RNNoise would be a second pass.
            sound_effects.retain(|e| !matches!(e, AudioEffect::Rnnoise { .. }));
        } else {
            let mut seen = false;
            sound_effects.retain(|e| !matches!(e, AudioEffect::Rnnoise { .. }) || !std::mem::replace(&mut seen, true));
        }
        let strongest = sound_effects
            .iter()
            .filter_map(|e| if let AudioEffect::Denoise { strength } = e { Some(*strength) } else { None })
            .max();
        if let Some(most) = strongest {
            let mut kept = false;
            sound_effects.retain_mut(|e| match e {
                AudioEffect::Denoise { strength } if !kept => {
                    kept = true;
                    *strength = most;
                    true
                }
                AudioEffect::Denoise { .. } => false,
                _ => true,
            });
        }
        // A device another source already opens is shown as a copy of that one (its picture,
        // this one's own filters): opened twice, a capture card stopped for both and wouldn't
        // open again (17 Nov). Same webcam twice in an OBS collection, or brought back by undo.
        let device = camera_device(id, &settings);
        if let Some(dev) = &device
            && let Some((_, first)) = devices.iter().find(|(d, _)| d == dev)
        {
            clones.push((name, first.clone(), false, effects));
            continue;
        }
        if id == "ferrocast_clone" || id == "source-clone" {
            let target = settings.get("clone").and_then(Value::as_str).unwrap_or_default().to_string();
            let with_filters = settings.get("filters").and_then(Value::as_bool).unwrap_or(true);
            clones.push((name, target, with_filters, effects));
            continue;
        }
        let kind = kind_from(id, &settings, canvas, &hide).or_else(|what| {
            match before(&name).filter(|_| waiting_for_pick(&what)) {
                Some(kind) => {
                    let sound = heard(&kind);
                    Ok((kind, sound))
                }
                None => Err(what),
            }
        });
        // Linux: each screen source is its own share (on Wayland the person picks the screen or
        // window for it), known by the source's own uuid; the share it was given is kept for it.
        #[cfg(target_os = "linux")]
        let kind = kind.map(|(mut k, sound)| {
            if let SourceKind::Screen { uuid: own @ None, .. } = &mut k {
                // A source saved without a uuid (an older one) goes by its name.
                let u = match s.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty()) {
                    Some(u) => u.to_string(),
                    None => format!("name:{name}"),
                };
                // "Pick again" sets a new `ferrocast_share`: a new key, so no saved share and the
                // picker opens (the changed kind reopens the source).
                *own = Some(match s["settings"].get("ferrocast_share").and_then(Value::as_u64).unwrap_or(0) {
                    0 => u,
                    n => format!("{u}#{n}"),
                });
            }
            (k, sound)
        });
        match kind {
            Ok((kind, has_sound)) => {
                // Opened: a later source on this device shows this one (one that couldn't be
                // made leaves the device to the next).
                if let Some(dev) = device {
                    devices.push((dev, name.clone()));
                }
                let flags = s.get("flags").and_then(Value::as_u64).unwrap_or(0);
                let sound = has_sound.then(|| SourceSettings {
                    volume: f(s, "volume", 1.0),
                    muted: s.get("muted").and_then(Value::as_bool).unwrap_or(false),
                    balance: f(s, "balance", 0.5),
                    mono: flags & 2 != 0,
                    sync_offset_ns: s.get("sync").and_then(Value::as_i64).unwrap_or(0),
                    tracks: s.get("mixers").and_then(Value::as_u64).map_or(1, |m| m as u8),
                    monitoring: match s.get("monitoring_type").and_then(Value::as_u64) {
                        Some(1) => Monitoring::Only,
                        Some(2) => Monitoring::AndOutput,
                        _ => Monitoring::Off,
                    },
                    // OBS's per-source push-to-talk / push-to-mute, with their release delays (ms).
                    push_to_talk: push_gate(s, "push-to-talk"),
                    push_to_mute: push_gate(s, "push-to-mute"),
                    vertical_volume: s
                        .get(VERTICAL_VOLUME_KEY)
                        .and_then(Value::as_f64)
                        .filter(|v| v.is_finite())
                        .map(|v| v as f32),
                    vertical_muted: s.get(VERTICAL_MUTED_KEY).and_then(Value::as_bool),
                });
                if sound.is_some()
                    && let Some(u) = s.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty())
                {
                    source_uuids.push((next_id, u.to_string()));
                }
                out.sources.push(ImportedSource {
                    id: next_id,
                    name: name.clone(),
                    kind,
                    sound,
                    sound_effects,
                    global: global && everywhere_of(s).0,
                    global_vertical: global && everywhere_of(s).1,
                });
                ids.push((name, next_id, effects, true));
                next_id += 1;
            }
            Err(what) => out.skipped.push(format!("{name}: {what}")),
        }
    }
    // Resolve OBS sidechained compressors (`sidechain_source` by name or UUID) directly onto each
    // source's `AudioEffect::Compressor { sidechain: Some(target_id) }` once every source and
    // global channel has its ID. Missing targets and self-loops are dropped (never self-compressed);
    // multi-source cycles are detected with the same deterministic breaker `Mixer` uses.
    if !pending_sidechains.is_empty() {
        let audio_index: Vec<(u64, String)> =
            out.sources.iter().filter(|s| s.sound.is_some()).map(|s| (s.id, s.name.clone())).collect();
        let resolve_target = |sc_ref: &str| -> Option<u64> {
            audio_index
                .iter()
                .find(|(_, n)| n == sc_ref)
                .map(|(id, _)| *id)
                .or_else(|| source_uuids.iter().find(|(_, u)| u.eq_ignore_ascii_case(sc_ref)).map(|(id, _)| *id))
        };
        let mut deps: Vec<(u64, u64)> = Vec::new();
        for src in &mut out.sources {
            let src_id = src.id;
            let src_name = src.name.clone();
            let has_sound = src.sound.is_some();
            src.sound_effects.retain_mut(|eff| {
                let sc = match eff {
                    AudioEffect::Compressor { sidechain: Some(sc), .. }
                    | AudioEffect::SmartDuck { sidechain: Some(sc), .. } => sc,
                    _ => return true,
                };
                let Some((_, sc_ref)) = pending_sidechains.iter().find(|(tok, _)| tok == sc) else {
                    return true;
                };
                if !has_sound {
                    return false;
                }
                let Some(target_id) = resolve_target(sc_ref) else {
                    out.skipped.push(format!("{src_name}: sidechain source \"{sc_ref}\" not found"));
                    return false;
                };
                if target_id == src_id {
                    out.skipped.push(format!("{src_name}: sidechain compressor can't duck itself"));
                    if !out.sidechain_cycles.iter().any(|(a, b)| a == &src_name && b == &src_name) {
                        out.sidechain_cycles.push((src_name.clone(), src_name.clone()));
                    }
                    return false;
                }
                *sc = target_id;
                deps.push((src_id, target_id));
                true
            });
        }
        if !deps.is_empty() {
            let mut nodes: Vec<u64> = audio_index.iter().map(|(id, _)| *id).collect();
            nodes.sort_unstable();
            let mut order = Vec::new();
            let mut broken = Vec::new();
            let mut scratch = crate::mix::TopoScratch::default();
            crate::mix::resolve_sidechain_order(&nodes, &deps, &mut order, &mut broken, &mut scratch);
            for &(src_id, key_id) in &broken {
                let src_name = audio_index.iter().find(|(id, _)| *id == src_id).map(|(_, n)| n.clone());
                let key_name = audio_index.iter().find(|(id, _)| *id == key_id).map(|(_, n)| n.clone());
                if let (Some(src_name), Some(key_name)) = (src_name, key_name) {
                    out.skipped.push(format!("{src_name}: sidechain loop with \"{key_name}\" was broken"));
                    if !out.sidechain_cycles.iter().any(|(a, b)| a == &src_name && b == &key_name) {
                        out.sidechain_cycles.push((src_name, key_name));
                    }
                }
                // Silence the exact edge reported in `sidechain_cycles` (ID 0 is never a valid
                // source ID, so `Mixer` routes `KeyRoute::Silence` regardless of live ID order).
                if let Some(src) = out.sources.iter_mut().find(|s| s.id == src_id) {
                    for eff in &mut src.sound_effects {
                        match eff {
                            AudioEffect::Compressor { sidechain: Some(sc), .. }
                            | AudioEffect::SmartDuck { sidechain: Some(sc), .. }
                                if *sc == key_id =>
                            {
                                *sc = 0;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    // Clones show their source's picture (no second copy of it, no second sound) with their own
    // filters after; a clone of a scene shows that scene.
    let mut clone_scenes: Vec<(String, String, Vec<crate::Effect>)> = Vec::new();
    for (name, target, with_filters, own) in &clones {
        match clone_of(name, target, *with_filters, own, &clones, &ids, &scene_names) {
            Ok(CloneOf::Source(id, effects)) => ids.push((name.clone(), id, effects, false)),
            Ok(CloneOf::Scene(scene, effects)) => clone_scenes.push((name.clone(), scene, effects)),
            Err(why) => out.skipped.push(format!("{name}: {why}")),
        }
    }
    // Scenes and groups: their items, bottom first, with each source's filters; nested scenes
    // and groups by name.
    for s in sources.iter().filter(|s| is_scene(s)) {
        let name = s.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        let mut items = Vec::new();
        for it in s.get("settings").and_then(|v| v.get("items")).and_then(Value::as_array).into_iter().flatten() {
            // Copies of a group's items OBS keeps in the scene for versions before groups.
            if it.get("group_item_backup").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let src = it.get("name").and_then(Value::as_str).unwrap_or_default();
            let mut si = if let Some((_, id, effects, _)) = ids.iter().find(|(n, ..)| n == src) {
                let mut si = SceneItem::new(*id, placement_of(it));
                si.effects = effects.clone();
                si
            } else if let Some((_, scene, effects)) = clone_scenes.iter().find(|(n, ..)| n == src) {
                let mut si = SceneItem::new(0, placement_of(it));
                si.scene = Some(scene.clone());
                si.effects = effects.clone();
                si
            } else if scene_names.iter().any(|n| n == src) {
                let mut si = SceneItem::new(0, placement_of(it));
                si.scene = Some(src.to_string());
                si.group = groups.iter().find(|(g, _)| g == src).map(|(_, size)| *size);
                si
            } else {
                continue;
            };
            si.visible = it.get("visible").and_then(Value::as_bool).unwrap_or(true);
            si.item_id = it.get("id").and_then(Value::as_i64).unwrap_or(0);
            // Where it is shown: the stream, the recording or both (the default, and any collection
            // from before it existed).
            si.show = crate::engine::Show::from_name(it.get("ferrocast_show").and_then(Value::as_str).unwrap_or(""));
            if let Some(override_filters) = it.get("ferrocast_filters").and_then(Value::as_array) {
                let mut override_effects = Vec::new();
                parse_video_effects(
                    override_filters,
                    &format!("{name}#{}", si.item_id),
                    &mut next_id,
                    &mut override_effects,
                    &mut out,
                );
                si.effects = override_effects;
                si.own_effects = true;
            }
            si.filter = Filter::from_name(it.get("scale_filter").and_then(Value::as_str).unwrap_or("disable"));
            si.blend = Blend::from_name(it.get("blend_type").and_then(Value::as_str).unwrap_or("normal"));
            items.push(si);
        }
        if groups.iter().any(|(g, _)| *g == name) {
            out.groups.push(name.clone());
        }
        out.scenes.push((name, items));
    }
    // The top layer, when it names a scene that came over (not a group).
    out.top_layer = doc
        .get("ferrocast_top_layer")
        .and_then(Value::as_str)
        .filter(|t| out.scenes.iter().any(|(n, _)| n == t) && !out.groups.iter().any(|g| g == t))
        .map(String::from);
    // OBS's scene list order where it's saved.
    if let Some(order) = doc.get("scene_order").and_then(Value::as_array) {
        let names: Vec<&str> = order.iter().filter_map(|o| o.get("name").and_then(Value::as_str)).collect();
        out.scenes.sort_by_key(|(n, _)| names.iter().position(|o| o == n).unwrap_or(usize::MAX));
    }
    out
}

/// Whether this OBS source (as the collection document has it) makes sound the mixer hears: what
/// the import decides per kind and platform (a Windows display capture or a camera has none, a
/// Mac display capture plays what the Mac plays). A source the import can't build yet (no file or
/// app picked) counts as having sound, so it can still be picked.
#[must_use]
pub fn source_has_sound(source: &Value, canvas: (u32, u32)) -> bool {
    let id = source.get("versioned_id").or_else(|| source.get("id")).and_then(Value::as_str).unwrap_or_default();
    let settings = source.get("settings").cloned().unwrap_or(Value::Null);
    kind_from(id, &settings, canvas, &[]).map_or(true, |(_, sound)| sound)
}

/// Detects sidechain compressor cycles directly from an OBS scene collection document, using the
/// same deterministic cycle-breaking order as [`crate::mix::Mixer`]. Returns `(source, key)` pairs
/// whose sidechain edge is severed to silence.
pub fn sidechain_cycles(doc: &Value) -> Vec<(String, String)> {
    // Borrowed, not cloned: the Studio asks on every stats poll (about once a second).
    let sources: &[Value] = doc.get("sources").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let channels = CHANNELS.iter().filter_map(|k| doc.get(*k));
    let mut entries: Vec<(u64, String, Option<String>, Vec<String>)> = Vec::new();
    let mut next_id = 1u64;
    for s in sources.iter().chain(channels) {
        let id = s.get("versioned_id").or_else(|| s.get("id")).and_then(Value::as_str).unwrap_or_default();
        if id == "scene" || id == "group" {
            continue;
        }
        let name = s.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
        if name.is_empty() {
            continue;
        }
        let uuid = s.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_string);
        let mut keys = Vec::new();
        for flt in s.get("filters").and_then(Value::as_array).into_iter().flatten() {
            if flt.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let kind = flt.get("versioned_id").or_else(|| flt.get("id")).and_then(Value::as_str).unwrap_or_default();
            if kind == "compressor_filter"
                && let Some(fs) = flt.get("settings")
                && let Some(sc) = sidechain_source(fs)
            {
                keys.push(sc.to_string());
            }
        }
        entries.push((next_id, name, uuid, keys));
        next_id += 1;
    }
    let mut deps: Vec<(u64, u64)> = Vec::new();
    for (src_id, _, _, keys) in &entries {
        for sc_ref in keys {
            let target = entries.iter().find(|(_, n, _, _)| n == sc_ref).map(|(id, ..)| *id).or_else(|| {
                entries
                    .iter()
                    .find(|(_, _, u, _)| u.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(sc_ref)))
                    .map(|(id, ..)| *id)
            });
            if let Some(tid) = target {
                deps.push((*src_id, tid));
            }
        }
    }
    if deps.is_empty() {
        return Vec::new();
    }
    let nodes: Vec<u64> = entries.iter().map(|(id, ..)| *id).collect();
    let mut order = Vec::new();
    let mut broken = Vec::new();
    let mut scratch = crate::mix::TopoScratch::default();
    crate::mix::resolve_sidechain_order(&nodes, &deps, &mut order, &mut broken, &mut scratch);
    broken
        .into_iter()
        .filter_map(|(u, v)| {
            let sn = entries.iter().find(|(id, ..)| *id == u).map(|(_, n, ..)| n.clone())?;
            let kn = entries.iter().find(|(id, ..)| *id == v).map(|(_, n, ..)| n.clone())?;
            Some((sn, kn))
        })
        .collect()
}

#[cfg(test)]
mod tests {

    /// OBS's RNNoise stays gentle (held to 24 dB, strength 40: it ignores the level in OBS, and 48
    /// dB of it made a voice muffled, 19 Nov); Speex keeps its level at 0.6 dB a step, as every
    /// saved scene has always meant (-30 dB is strength 50, 30 dB); 0 dB turns it off completely
    /// (zero delay, not reported as skipped). Nothing a saved scene says changes meaning.
    #[test]
    fn obs_rnnoise_stays_gentle_and_speex_keeps_its_level() {
        use super::{AudioEffect, audio_effect_from};
        let at = |m: &str, db: i64| match audio_effect_from(
            "noise_suppress_filter_v2",
            &serde_json::json!({ "method": m, "suppress_level": db }),
        ) {
            Some(AudioEffect::Denoise { strength }) => strength,
            other => panic!("{other:?}"),
        };
        let rn = |db: i64| {
            audio_effect_from(
                "noise_suppress_filter_v2",
                &serde_json::json!({ "method": "rnnoise", "suppress_level": db }),
            )
        };
        assert_eq!(rn(-48), Some(AudioEffect::Rnnoise { amount: 100 }), "RNNoise has its own engine");
        assert_eq!(rn(-12), Some(AudioEffect::Rnnoise { amount: 100 }), "OBS ignores the level for it");
        assert_eq!(at("speex", -48), 80);
        assert_eq!(at("speex", -30), 50, "30 dB, as saved");
        assert_eq!(at("speex", -12), 20);
        assert_eq!(at("speex", -60), 100);
        // Omitted suppress_level on RNNoise (OBS hides it): the default, 24 dB.
        assert_eq!(
            audio_effect_from("noise_suppress_filter_v2", &serde_json::json!({ "method": "rnnoise" })),
            Some(AudioEffect::Rnnoise { amount: 100 })
        );
        // 0 dB turns noise suppression off completely (no filter, no 82.7 ms delay).
        assert_eq!(
            audio_effect_from(
                "noise_suppress_filter_v2",
                &serde_json::json!({ "method": "rnnoise", "suppress_level": 0 })
            ),
            None
        );
        assert_eq!(audio_effect_from("ferrocast_deepfilter", &serde_json::json!({ "strength": 0 })), None);
        // A saved strength is taken as it is; a missing one is the default.
        assert_eq!(
            audio_effect_from("ferrocast_deepfilter", &serde_json::json!({ "strength": 50 })),
            Some(AudioEffect::Denoise { strength: 50 })
        );
        assert_eq!(
            audio_effect_from("ferrocast_deepfilter", &serde_json::json!({})),
            Some(AudioEffect::Denoise { strength: 40 })
        );
        // Speex: every integer step from -1 to -60 dB maps strictly monotonically (no dead zone).
        let mut prev = 0u32;
        for db in 1..=60 {
            let s = at("speex", -db);
            assert!(s > prev, "speex: -{db} dB mapped to {s}, same as previous {prev}");
            prev = s;
        }
        // No method saved: the older filter is Speex (its level kept), v2 RNNoise (CodeRabbit).
        let none = |kind: &str| match audio_effect_from(kind, &serde_json::json!({ "suppress_level": -48 })) {
            Some(AudioEffect::Denoise { strength }) => strength,
            other => panic!("{other:?}"),
        };
        assert_eq!(none("noise_suppress_filter"), 80);
        assert_eq!(
            audio_effect_from("noise_suppress_filter_v2", &serde_json::json!({ "suppress_level": -48 })),
            Some(AudioEffect::Rnnoise { amount: 100 })
        );
        // Bypassed 0 dB filter is not reported in `skipped`.
        let doc = serde_json::json!({ "sources": [
            { "id": "color_source", "name": "S", "settings": {},
              "filters": [{ "id": "noise_suppress_filter_v2", "name": "Off", "settings": { "method": "rnnoise", "suppress_level": 0 } }] }
        ] });
        let got = super::import(&doc, (64, 64));
        assert!(got.skipped.is_empty(), "0 dB filter must not appear in skipped: {:?}", got.skipped);
    }

    /// Each Linux screen source is known by its own uuid, so on Wayland each keeps the share
    /// picked for it (two screen sources never take each other's screen).
    #[cfg(target_os = "linux")]
    #[test]
    fn each_linux_screen_source_is_its_own_share() {
        use crate::engine::SourceKind;
        let doc = serde_json::json!({ "sources": [
            { "id": "xshm_input", "name": "Screen", "uuid": "u-1", "settings": { "screen": 0 } },
            { "id": "xshm_input", "name": "Window", "uuid": "u-2", "settings": { "screen": 0 } },
            { "id": "xshm_input", "name": "Old", "settings": { "screen": 0 } },
            { "id": "xshm_input", "name": "Again", "uuid": "u-3", "settings": { "screen": 0, "ferrocast_share": 2 } }
        ] });
        let got = super::import(&doc, (64, 64));
        let uuid = |name: &str| match got.sources.iter().find(|s| s.name == name).map(|s| &s.kind) {
            Some(SourceKind::Screen { uuid, .. }) => uuid.clone(),
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(uuid("Screen").as_deref(), Some("u-1"));
        assert_eq!(uuid("Window").as_deref(), Some("u-2"));
        assert_eq!(uuid("Old").as_deref(), Some("name:Old"), "a source saved without one goes by its name");
        assert_eq!(uuid("Again").as_deref(), Some("u-3#2"), "picked again: a share of its own");
    }

    /// A screen capture switched to Window or App with nothing picked yet keeps what it ran
    /// as before; with nothing before, it's left out and says why.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_capture_waiting_for_its_pick_keeps_what_it_showed() {
        use crate::engine::SourceKind;
        let doc = serde_json::json!({
            "current_program_scene": "Main",
            "sources": [
                { "id": "screen_capture", "name": "Desk", "settings": { "type": 1 } },
                { "id": "scene", "name": "Main", "settings": { "items": [ { "name": "Desk" } ] } }
            ]
        });
        let was = SourceKind::Screen { display: 3, uuid: None, sound: false, hide: Vec::new(), cursor: true };
        let got = super::import_with(&doc, (640, 360), &|n| (n == "Desk").then(|| was.clone()));
        assert!(got.skipped.is_empty(), "{:?}", got.skipped);
        assert_eq!(got.sources.len(), 1);
        assert_eq!(got.sources[0].kind, was);
        assert_eq!(got.scenes[0].1.len(), 1, "still in its scene");
        let fresh = super::import(&doc, (640, 360));
        assert!(fresh.sources.is_empty());
        assert!(fresh.skipped[0].ends_with("no window picked"), "{:?}", fresh.skipped);
    }

    /// A screen capture leaves out what Privacy hides and its own apps, each once.
    #[test]
    fn a_screen_capture_leaves_out_its_own_apps_too() {
        let hide = vec![super::NOTIFICATIONS.to_string(), "com.1password.1password".to_string()];
        let s = serde_json::json!({ "exclude_apps": ["com.tinyspeck.slackmacgap", "com.1password.1password", ""] });
        assert_eq!(
            super::with_own_hide(&hide, &s),
            [super::NOTIFICATIONS, "com.1password.1password", "com.tinyspeck.slackmacgap"].map(String::from)
        );
        assert_eq!(super::with_own_hide(&hide, &serde_json::json!({})), hide);
    }

    /// A text's box behind it: its colour at the opacity asked; none at 0.
    #[test]
    fn a_text_background_is_its_colour_at_its_opacity() {
        let on = super::text_style_of(
            "text_ft2_source_v2",
            &serde_json::json!({ "bk_color": 0xFF33_2211u32, "bk_opacity": 60 }),
        );
        assert_eq!(on.background, Some([0x11, 0x22, 0x33, 153]));
        assert!(on.padding > 0, "room round the words");
        let off = super::text_style_of(
            "text_ft2_source_v2",
            &serde_json::json!({ "bk_color": 0xFF33_2211u32, "bk_opacity": 0 }),
        );
        assert_eq!((off.background, off.padding), (None, 0));
        let centred = super::text_style_of(
            "text_ft2_source_v2",
            &serde_json::json!({ "align": "center", "font": { "flags": 3 } }),
        );
        assert_eq!(centred.align, super::TextAlign::Center);
        assert!(centred.bold && centred.italic);
    }

    /// A camera's size and frame rate come from its settings; "" and 0 keep its own.
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn a_camera_asks_for_the_size_and_rate_picked() {
        let s = serde_json::json!({ "device": "cam1", "resolution": "1920x1080", "fps": 60 });
        let c = super::camera_spec(&s, "device");
        assert_eq!((c.id.as_str(), c.size, c.fps), ("cam1", Some((1920, 1080)), Some(60)));
        let own = super::camera_spec(&serde_json::json!({ "device": "cam1", "resolution": "", "fps": 0 }), "device");
        assert_eq!((own.size, own.fps), (None, None));
        assert_eq!(crate::engine::camera_args(&c), ["-video_size", "1920x1080", "-framerate", "60"].map(String::from));
        assert!(crate::engine::camera_args(&own).is_empty());
    }

    use super::*;

    /// A filter set to a plugin's effect runs it while the plugin is installed and on, and is
    /// left out with why once it isn't.
    #[test]
    fn a_plugin_effect_runs_only_while_installed() {
        use crate::shaderfx::{PluginEffect, set_plugins};
        let code = "fn effect(uv: vec2<f32>) -> vec4<f32> { let c = pic(uv); return vec4<f32>(1.0 - c.rgb, c.a); }";
        set_plugins(vec![PluginEffect { id: "com.ana.invert".into(), name: "Invert".into(), code: code.into() }]);
        let got = shader_from(&json!({ "preset": "plugin:com.ana.invert", "param1": 0.3 }));
        assert!(matches!(got, Ok(Effect::Custom { ref code, .. }) if code.contains("1.0 - c.rgb")), "{got:?}");
        set_plugins(Vec::new());
        let e = shader_from(&json!({ "preset": "plugin:com.ana.invert" })).unwrap_err();
        assert!(e.contains("com.ana.invert isn't installed, or is switched off"), "{e}");
    }

    #[test]
    fn sound_bars_read_their_settings() {
        let kind = |set: Value| kind_from("ferrocast_visualizer", &set, (1920, 1080), &[]).map(|k| k.0);
        let Ok(SourceKind::Visualizer(v)) =
            kind(json!({ "source": "Mic", "bars": 24, "width": 600, "height": 120, "mirror": true }))
        else {
            panic!("sound bars")
        };
        assert_eq!((v.of.as_deref(), v.bars, v.width, v.height, v.mirror), (Some("Mic"), 24, 600, 120, true));
        // The sound on air, and sizes held to what can be drawn.
        let Ok(SourceKind::Visualizer(v)) = kind(json!({ "source": " ", "bars": 500, "width": 0 })) else { panic!() };
        assert_eq!((v.of, v.bars, v.width), (None, 64, 16));
    }

    /// An input overlay's keys come from a ready layout or one's own; unknown keys are refused.
    #[test]
    fn an_input_overlay_shows_its_layouts_keys() {
        use crate::source::inputs::{Cap, Key};
        let kind = |set: Value| kind_from("ferrocast_inputs", &set, (1920, 1080), &[]).map(|k| k.0);
        match kind(json!({ "layout": "arrows", "size": 9999 })) {
            Ok(SourceKind::Inputs(s)) => {
                assert_eq!(s.rows[1], vec![Cap::Key(Key::Left), Cap::Key(Key::Down), Cap::Key(Key::Right)]);
                assert_eq!(s.cap, 256, "held to a sane size");
            }
            other => panic!("an input overlay: {other:?}"),
        }
        assert!(
            matches!(kind(json!({ "layout": "custom", "keys": "Q E" })), Ok(SourceKind::Inputs(s)) if s.rows[0].len() == 2)
        );
        assert!(matches!(kind(json!({})), Ok(SourceKind::Inputs(s)) if s.rows.len() == 3), "WASD by default");
        assert!(kind(json!({ "layout": "custom", "keys": "Q ?" })).is_err());
        assert!(kind(json!({ "layout": "custom", "keys": "" })).is_err());
    }

    /// A web text source takes only web addresses, and reads at most every 5 seconds.
    #[test]
    fn a_web_text_reads_a_web_address() {
        let kind = |set: Value| kind_from("ferrocast_web_text", &set, (1920, 1080), &[]).map(|k| k.0);
        for bad in ["", "file:///etc/passwd", "ftp://x.test/", "javascript:alert(1)", "localhost:8080"] {
            assert!(kind(json!({ "url": bad })).is_err(), "{bad:?} isn't a web address");
        }
        match kind(json!({ "url": " https://api.test/stats ", "path": "data.n", "words": "Viewers: {}", "every": 1 })) {
            Ok(SourceKind::WebText(w)) => {
                assert_eq!(
                    (w.url.as_str(), w.path.as_str(), w.words.as_str()),
                    ("https://api.test/stats", "data.n", "Viewers: {}")
                );
                assert_eq!(w.every_s, 5, "not more often than every 5 seconds");
            }
            other => panic!("a web text: {other:?}"),
        }
        assert!(
            matches!(kind(json!({ "url": "HTTP://x.test/" })), Ok(SourceKind::WebText(w)) if w.every_s == 30 && w.words == "{}")
        );
    }

    /// An instant replay is clear until the app hands it a replay, then plays it once.
    #[test]
    fn an_instant_replay_plays_the_file_its_given() {
        let kind = |set: Value| kind_from("ferrocast_replay", &set, (1920, 1080), &[]).map(|k| k.0);
        assert!(
            matches!(kind(json!({})), Ok(SourceKind::Color { width: 1920, height: 1080, rgba: [0, 0, 0, 0] })),
            "clear and canvas-sized, so fitting it fits the replay"
        );
        assert!(matches!(kind(json!({ "local_file": "" })), Ok(SourceKind::Color { .. })));
        match kind(json!({ "local_file": "/rec/Replay.mp4", "looping": true })) {
            Ok(SourceKind::Media { path, options }) => {
                assert_eq!(path, std::path::PathBuf::from("/rec/Replay.mp4"));
                assert!(!options.looping, "a replay plays once");
            }
            other => panic!("a media file: {other:?}"),
        }
    }

    #[test]
    fn ffmpeg_source_reads_all_five_media_options() {
        let kind = |set: Value| kind_from("ffmpeg_source", &set, (1920, 1080), &[]).map(|k| k.0);
        // OBS defaults when omitted.
        match kind(json!({ "local_file": "/a.mp4" })) {
            Ok(SourceKind::Media { options, .. }) => {
                assert!(!options.looping);
                assert!(options.restart_on_activate);
                assert!(!options.close_when_inactive);
                assert!(options.clear_on_media_end);
                assert_eq!(options.speed_percent, 100);
                assert!(options.hw_decode);
            }
            other => panic!("expected Media: {other:?}"),
        }
        // Explicit overrides and speed clamping.
        match kind(json!({
            "local_file": "/b.mkv",
            "looping": true,
            "restart_on_activate": false,
            "close_when_inactive": true,
            "clear_on_media_end": false,
            "speed_percent": 350,
            "hw_decode": false,
        })) {
            Ok(SourceKind::Media { options, .. }) => {
                assert!(options.looping);
                assert!(!options.restart_on_activate);
                assert!(options.close_when_inactive);
                assert!(!options.clear_on_media_end);
                assert_eq!(options.speed_percent, 200);
                assert!(!options.hw_decode);
            }
            other => panic!("expected Media: {other:?}"),
        }
    }

    #[test]
    fn a_countdown_reads_its_settings() {
        use crate::source::countdown::CountTo;
        let kind = |set: Value| kind_from("ferrocast_countdown", &set, (1920, 1080), &[]).map(|k| k.0);
        let Ok(SourceKind::Countdown(c)) =
            kind(json!({ "minutes": 5, "seconds": 30, "before": "Starting in ", "end": "Live!" }))
        else {
            panic!("a countdown")
        };
        assert_eq!(c.to, CountTo::For(std::time::Duration::from_secs(330)));
        assert_eq!((c.before.as_str(), c.end.as_str()), ("Starting in ", "Live!"));
        // Too much is held to a day and a minute.
        let Ok(SourceKind::Countdown(c)) = kind(json!({ "minutes": 99_999, "seconds": 999 })) else { panic!() };
        assert_eq!(c.to, CountTo::For(std::time::Duration::from_secs(1440 * 60 + 59)));
        // A time of day: the next one, within a day.
        let Ok(SourceKind::Countdown(c)) = kind(json!({ "mode": "until", "until": "21:30" })) else { panic!() };
        let CountTo::Until(at) = c.to else { panic!("until a moment") };
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        assert!(at > now && at <= now + 24 * 3600 * 1000, "within the next day");
        for bad in ["9pm", "25:00", "", "21:30:00x"] {
            let e = kind(json!({ "mode": "until", "until": bad })).unwrap_err();
            assert!(e.contains("written like 21:30"), "{bad}: {e}");
        }
        // Text keeps reading as it did (the style moved into text_style_of).
        let Ok(SourceKind::Text { style, .. }) = kind_from(
            "text_ft2_source_v2",
            &json!({ "text": "hi", "font": { "face": "Helvetica", "size": 72, "flags": 1 }, "outline": true }),
            (1920, 1080),
            &[],
        )
        .map(|k| k.0) else {
            panic!("text")
        };
        assert_eq!((style.size, style.bold, style.outline.is_some()), (72.0, true, true));
    }

    /// A collection: a red colour source with a rounded-corners filter, a scene "Inner", the
    /// clones given, and a scene "Main" showing `shown`.
    fn with_clones(clones: Value, shown: &[&str]) -> Imported {
        let mut sources = vec![
            json!({ "id": "color_source", "versioned_id": "color_source_v3", "name": "Red",
                    "settings": { "width": 64, "height": 36, "color": 4278190335u32 },
                    "filters": [{ "id": "ferrocast_rounded_corners", "name": "Round", "settings": { "radius": 9 } }] }),
            json!({ "id": "scene", "name": "Inner", "settings": { "items": [{ "name": "Red", "id": 1 }] } }),
        ];
        sources.extend(clones.as_array().cloned().unwrap_or_default());
        let items: Vec<Value> = shown.iter().enumerate().map(|(i, n)| json!({ "name": n, "id": i + 1 })).collect();
        sources.push(json!({ "id": "scene", "name": "Main", "settings": { "items": items } }));
        import(&json!({ "current_program_scene": "Main", "sources": sources }), (1920, 1080))
    }

    fn clone(name: &str, of: &str, filters: Option<bool>, own: Value) -> Value {
        let mut settings = json!({ "clone": of });
        if let Some(f) = filters {
            settings["filters"] = json!(f);
        }
        json!({ "id": "ferrocast_clone", "name": name, "settings": settings, "filters": own })
    }

    fn main_items(im: &Imported) -> Vec<SceneItem> {
        im.scenes.iter().find(|(n, _)| n == "Main").map(|(_, i)| i.clone()).unwrap_or_default()
    }

    /// Where an item is shown (`ferrocast_show`) comes over with it; an item without it, a
    /// collection from before, is shown everywhere as it was.
    #[test]
    fn an_item_keeps_where_it_is_shown() {
        let sources = vec![
            json!({ "id": "color_source_v3", "name": "Red", "settings": { "width": 64, "height": 36, "color": 4278190335u32 } }),
            json!({ "id": "scene", "name": "Main", "settings": { "items": [
                { "name": "Red", "id": 1 },
                { "name": "Red", "id": 2, "ferrocast_show": "stream" },
                { "name": "Red", "id": 3, "ferrocast_show": "recording" },
                { "name": "Red", "id": 4, "ferrocast_show": "both" },
                { "name": "Red", "id": 5, "ferrocast_show": "everywhere" },
                { "name": "Red", "id": 6, "ferrocast_show": 7 },
            ] } }),
        ];
        let im = import(&json!({ "current_program_scene": "Main", "sources": sources }), (1920, 1080));
        let shown: Vec<crate::engine::Show> = main_items(&im).iter().map(|i| i.show).collect();
        use crate::engine::Show::{Both, Recording, Stream};
        assert_eq!(shown, [Both, Stream, Recording, Both, Both, Both]);
    }

    #[test]
    fn a_clone_shows_its_source_with_its_own_filters_after() {
        let shadow = json!([{ "id": "ferrocast_border", "name": "Edge", "settings": { "width": 4 } }]);
        let im = with_clones(json!([clone("Copy", "Red", None, shadow.clone())]), &["Red", "Copy"]);
        assert!(im.skipped.is_empty(), "{:?}", im.skipped);
        let items = main_items(&im);
        assert_eq!(items[0].source, items[1].source, "the same picture, not a second source");
        assert_eq!(im.sources.iter().filter(|s| s.name == "Copy").count(), 0, "no source of its own");
        assert!(matches!(items[1].effects[0], crate::Effect::RoundedCorners { .. }), "its source's filters first");
        assert!(matches!(items[1].effects[1], crate::Effect::Border { .. }), "then its own");
        // Without its source's filters.
        let im = with_clones(json!([clone("Copy", "Red", Some(false), shadow)]), &["Copy"]);
        let items = main_items(&im);
        assert_eq!(items[0].effects.len(), 1);
        assert!(matches!(items[0].effects[0], crate::Effect::Border { .. }));
    }

    /// The same webcam or capture card twice (an OBS collection, or a source undo brought back):
    /// opened once, the second shows the first's picture with its own filters (17 Nov: opened
    /// twice, a capture card stopped for both).
    #[test]
    #[cfg(target_os = "macos")]
    fn one_device_in_two_sources_opens_once() {
        let edge = json!([{ "id": "ferrocast_border", "name": "Edge", "settings": { "width": 4 } }]);
        let cams = json!([
            { "id": "av_capture_input_v2", "name": "Card", "settings": { "device": "card-1" } },
            { "id": "macos-avcapture", "name": "Card again", "settings": { "device": "card-1" }, "filters": edge },
            { "id": "av_capture_input_v2", "name": "Phone", "settings": { "device": "phone" } }
        ]);
        let im = with_clones(cams, &["Card", "Card again", "Phone"]);
        let opened = im.sources.iter().filter(|s| matches!(s.kind, SourceKind::Camera(_))).count();
        assert_eq!(opened, 2, "card once, phone once");
        assert!(!im.sources.iter().any(|s| s.name == "Card again"), "no source of its own");
        let items = main_items(&im);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].source, items[1].source, "the first one's picture");
        assert_ne!(items[0].source, items[2].source);
        assert!(matches!(items[1].effects.as_slice(), [crate::Effect::Border { .. }]), "its own filters only");
    }

    #[test]
    fn windows_device_ids_match_as_obs_writes_them() {
        let id = |v: &str| camera_device("dshow_input", &json!({ "video_device_id": v }));
        let a = id("USB2 Video:\\\\?\\usb#vid_534d&pid_2109&mi_00#7&1b2c#{65e8773d}\\global");
        let b = id("USB2 Video#3A HD:\\\\?\\USB#VID_534D&PID_2109&MI_00#7&1B2C#{65E8773D}\\GLOBAL");
        assert!(a.is_some());
        assert_eq!(a, b);
        let mac = camera_device("av_capture_input_v2", &json!({ "device": "0x3120000345f2131" }));
        assert_eq!(mac.as_deref(), Some("0x3120000345f2131"));
        assert_eq!(camera_device("image_source", &json!({ "device": "x" })), None);
        assert_eq!(camera_device("av_capture_input_v2", &json!({ "device": "" })), None);
    }

    #[test]
    fn a_clone_of_a_scene_or_of_a_clone() {
        let none = json!([]);
        let im = with_clones(json!([clone("Whole", "Inner", None, none.clone())]), &["Whole"]);
        assert_eq!(main_items(&im)[0].scene.as_deref(), Some("Inner"));
        // Exeldro's id and a chain: Copy2 shows Copy, which shows Red.
        let mut c2 = clone("Copy2", "Copy", None, none.clone());
        c2["id"] = json!("source-clone");
        let im = with_clones(json!([clone("Copy", "Red", None, none), c2]), &["Copy2"]);
        assert!(im.skipped.is_empty(), "{:?}", im.skipped);
        let red = im.sources.iter().find(|s| s.name == "Red").map(|s| s.id);
        assert_eq!(Some(main_items(&im)[0].source), red);
    }

    #[test]
    fn a_clone_that_cant_show_anything_says_why() {
        let none = json!([]);
        let cases = [
            (json!([clone("Empty", "", None, none.clone())]), "Empty", "no source picked"),
            (json!([clone("Gone", "Nope", None, none.clone())]), "Gone", "isn't there"),
            (json!([clone("Me", "Me", None, none.clone())]), "Me", "can't show itself"),
            (
                json!([clone("A", "B", None, none.clone()), clone("B", "A", None, none.clone())]),
                "A",
                "can't show itself",
            ),
        ];
        for (clones, name, why) in cases {
            let im = with_clones(clones, &[name]);
            assert!(
                im.skipped.iter().any(|s| s.starts_with(&format!("{name}:")) && s.contains(why)),
                "{name}: {:?}",
                im.skipped
            );
            assert!(main_items(&im).is_empty(), "{name} isn't drawn");
        }
        // A ring of three ends too.
        let ring = json!([
            clone("A", "B", None, none.clone()),
            clone("B", "C", None, none.clone()),
            clone("C", "B", None, none)
        ]);
        let im = with_clones(ring, &["A"]);
        assert!(im.skipped.iter().any(|s| s.starts_with("A:")), "{:?}", im.skipped);
    }

    /// Show Cursor off leaves the pointer out of the picture (it was always drawn, 9 Nov).
    #[cfg(target_os = "macos")]
    #[test]
    fn show_cursor_reaches_the_capture() {
        let kind = |set: Value| kind_from("screen_capture", &set, (1920, 1080), &[]).map(|k| k.0);
        assert_eq!(
            kind(json!({ "type": 1, "window": 7 })),
            Ok(SourceKind::Window { id: 7, cursor: true, app: String::new(), title: String::new() })
        );
        assert_eq!(
            kind(json!({ "type": 1, "window": 7, "show_cursor": false })),
            Ok(SourceKind::Window { id: 7, cursor: false, app: String::new(), title: String::new() })
        );
        // A display connected here (numbers differ from Mac to Mac); none on a Mac with no screen.
        let Some(&d) = crate::screen::active_displays().first() else { return };
        assert_eq!(
            kind(json!({ "type": 2, "display": d, "application": "com.google.Chrome", "show_cursor": false })),
            Ok(SourceKind::App { display: d, uuid: None, app: "com.google.Chrome".into(), sound: true, cursor: false })
        );
    }

    /// A Display Capture keeps its display's UUID, found when it opens (owner's Mac, 19 Nov:
    /// saved as display 1, the screens now 3 and 2); OBS 30 may keep only the UUID; one whose
    /// screen isn't connected stays in the scene (tried again), never dropped at import.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_display_capture_keeps_its_screens_uuid() {
        let kind = |set: Value| kind_from("screen_capture", &set, (1920, 1080), &[]).map(|k| k.0);
        let uuid = |k: Result<SourceKind, String>| match k {
            Ok(SourceKind::Screen { display, uuid, .. }) => (display, uuid),
            other => panic!("{other:?}"),
        };
        assert_eq!(uuid(kind(json!({ "type": 0, "display": 9, "display_uuid": "AAA" }))), (9, Some("AAA".into())));
        assert_eq!(uuid(kind(json!({ "type": 0, "display_uuid": "AAA" }))), (0, Some("AAA".into())));
        assert_eq!(uuid(kind(json!({ "type": 0, "display": 9 }))), (9, None));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_windows_monitor_capture_keeps_its_monitor_id() {
        let kind = |set: Value| kind_from("monitor_capture", &set, (1920, 1080), &[]).map(|k| k.0);
        let got = |k: Result<SourceKind, String>| match k {
            Ok(SourceKind::Screen { display, uuid, .. }) => (display, uuid),
            other => panic!("{other:?}"),
        };
        let id = r"\\?\DISPLAY#DELA0D4#5&1234&0&UID4353#{e6f07b5f}";
        assert_eq!(got(kind(json!({ "monitor": 1, "monitor_id": id }))), (1, Some(id.into())));
        assert_eq!(got(kind(json!({ "monitor_id": id }))), (u32::MAX, Some(id.into())));
        assert_eq!(got(kind(json!({ "monitor": 0, "monitor_id": "DUMMY" }))), (0, None));
    }

    /// Every method of a Mac screen capture brings its sound, as OBS's: a window its app's,
    /// an app its own, a screen what the Mac plays (owner, 12 Nov: switched from Window to
    /// Screen, the source went silent).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_screen_capture_is_heard_whatever_it_shows() {
        let heard = |set: Value| kind_from("screen_capture", &set, (1920, 1080), &[]).map(|k| k.1);
        assert_eq!(heard(json!({ "type": 1, "window": 7 })), Ok(true));
        let Some(&d) = crate::screen::active_displays().first() else { return };
        assert_eq!(heard(json!({ "type": 0, "display": d })), Ok(true));
        assert_eq!(heard(json!({ "type": 2, "display": d, "application": "com.google.Chrome" })), Ok(true));
        let screen = kind_from("screen_capture", &json!({ "type": 0, "display": d }), (1920, 1080), &[]).map(|k| k.0);
        assert!(matches!(screen, Ok(SourceKind::Screen { sound: true, .. })), "{screen:?}");
    }

    #[test]
    fn a_shader_file_is_read_safely() {
        let fx = |set: Value| shader_from(&set);
        // A device (Mac and Linux have /dev/zero) is never read.
        #[cfg(unix)]
        assert!(
            fx(json!({ "shader_file": "/dev/zero" })).unwrap_err().contains("isn't a file"),
            "a device is never read"
        );
        assert!(fx(json!({ "shader_file": "/nowhere.wgsl" })).unwrap_err().contains("can't be read"));
        let big = std::env::temp_dir().join(format!("ferrocore-big-{}.wgsl", std::process::id()));
        let _ = std::fs::write(&big, "x".repeat(crate::shaderfx::MAX_LEN + 10));
        let e = fx(json!({ "shader_file": big })).unwrap_err();
        let _ = std::fs::remove_file(&big);
        assert!(e.contains("longer"), "{e}");
        let ok =
            fx(json!({ "shader_text": "fn effect(uv: vec2<f32>) -> vec4<f32> { return pic(uv); }", "param2": 0.25 }));
        assert!(matches!(ok, Ok(Effect::Custom { params: [0.5, 0.25, 0.5, 0.5], .. })), "{ok:?}");
    }

    #[test]
    fn a_slideshow_reads_obs_settings() {
        let dir = std::env::temp_dir().join(format!("ferrocore-obs-slides-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        for f in ["b.png", "a.jpg", "notes.txt"] {
            let _ = std::fs::write(dir.join(f), b"x");
        }
        let set = json!({
            "files": [
                { "value": dir.join("..").join("one.png"), "hidden": false },
                { "value": dir, "hidden": false },
                { "value": "/gone.png", "hidden": true },
            ],
            "slide_time": 3000, "transition": "cut", "randomize": true,
        });
        let got = kind_from("slideshow_v2", &set, (1920, 1080), &[]);
        let _ = std::fs::remove_dir_all(&dir);
        let Ok((SourceKind::Slides(s), false)) = got else { panic!("{got:?}") };
        let names: Vec<String> = s
            .files
            .iter()
            .map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
            .collect();
        assert_eq!(names, ["one.png", "a.jpg", "b.png"], "a folder's pictures by name, hidden ones out");
        assert_eq!((s.every_ms, s.fade_ms, s.looping, s.random), (3000, 0, true, true));
        assert!(kind_from("slideshow", &json!({ "files": [] }), (1920, 1080), &[]).is_err(), "no pictures");
    }
    use serde_json::json;

    #[test]
    fn a_collection_comes_over() {
        let doc = json!({
            "current_program_scene": "Two",
            "scene_order": [{ "name": "One" }, { "name": "Two" }],
            "sources": [
                { "id": "color_source", "versioned_id": "color_source_v3", "name": "Back",
                  "settings": { "color": 0xFF00_80FFu32 },
                  "filters": [{ "id": "sharpness_filter", "versioned_id": "sharpness_filter_v2", "settings": {} },
                              { "id": "gain_filter", "settings": { "db": 3.0 } },
                              { "id": "gpu_delay", "settings": { "delay_ms": 100 } }] },
                { "id": "browser_source", "name": "Web", "settings": {} },
                { "id": "scene", "name": "Two", "settings": { "items": [
                    { "name": "One", "pos": { "x": 10.0, "y": 20.0 }, "scale": { "x": 0.5, "y": 0.5 }, "visible": true } ] } },
                { "id": "scene", "name": "One", "settings": { "items": [
                    { "name": "Back", "rot": 30.0, "bounds_type": 2, "bounds": { "x": 100.0, "y": 50.0 },
                      "crop_left": 4, "blend_type": "screen", "scale_filter": "lanczos", "visible": false },
                    { "name": "Web" } ] } }
            ]
        });
        let got = import(&doc, (640, 360));
        assert_eq!(got.current.as_deref(), Some("Two"));
        assert_eq!(got.sources.len(), 2, "the web page comes over, for the app to render");
        assert_eq!(got.sources[0].kind, SourceKind::Color { width: 640, height: 360, rgba: [0xFF, 0x80, 0, 0xFF] });
        assert_eq!(got.sources[1].kind, SourceKind::Fed { width: 800, height: 600 });
        assert!(!got.skipped.iter().any(|s| s.contains("gpu_delay")), "Render Delay comes over now");
        let names: Vec<&str> = got.scenes.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["One", "Two"]);
        let back = &got.scenes[0].1[0];
        assert!(!back.visible);
        assert_eq!(back.blend, Blend::Screen);
        assert_eq!(back.filter, Filter::Lanczos);
        assert_eq!(back.effects.len(), 2, "sharpen, and the render delay");
        assert_eq!((back.placement.rotation, back.placement.bounds, back.placement.crop[0]), (30.0, Bounds::Fit, 4));
        assert_eq!(got.scenes[0].1.len(), 2, "the web page's item stays (its pictures come from the app)");
        let nested = &got.scenes[1].1[0];
        assert_eq!(nested.scene.as_deref(), Some("One"));
        assert_eq!((nested.placement.x, nested.placement.scale_x), (10.0, 0.5));
        assert_eq!(nested.group, None);
    }

    #[test]
    fn the_delay_filters_come_over_with_their_times() {
        let doc = json!({ "sources": [
            { "id": "color_source", "name": "Cam", "settings": {},
              "filters": [{ "id": "gpu_delay", "settings": { "delay_ms": 200 } },
                          { "id": "async_delay_filter", "settings": { "delay_ms": 1500 } },
                          { "id": "gpu_delay", "settings": { "delay_ms": 9999 } }] },
            { "id": "scene", "name": "S", "settings": { "items": [{ "name": "Cam" }] } }] });
        let got = import(&doc, (64, 64));
        assert!(got.skipped.is_empty(), "nothing left out: {:?}", got.skipped);
        let e = &got.scenes[0].1[0].effects;
        assert_eq!(
            e[..],
            [
                Effect::Delay { ms: 200, audio: false },
                Effect::Delay { ms: 1500, audio: true },
                Effect::Delay { ms: 500, audio: false },
            ],
            "Render Delay holds pictures only and stops at 500 ms; the async one takes the sound too"
        );
        assert_eq!(
            effect_from("ferrocast_video_delay", &json!({ "delay_ms": 30000, "audio": true })),
            Some(Effect::Delay { ms: 20_000, audio: true })
        );
    }

    #[test]
    fn a_mask_brings_its_picture() {
        let doc = json!({ "sources": [{ "id": "color_source", "name": "Card", "settings": {},
            "filters": [{ "id": "mask_filter", "versioned_id": "mask_filter_v2", "name": "Round",
                "settings": { "type": "blend_mul_filter.effect", "image_path": "/m.png", "color": 0x00FF_FFFFu32, "opacity": 0.5 } },
                { "id": "mask_filter", "versioned_id": "mask_filter_v2", "name": "Empty", "settings": {} }] }] });
        let got = import(&doc, (64, 64));
        assert_eq!(got.sources.len(), 2, "the card and its mask's picture");
        let pic = got.sources.iter().find(|s| s.name == "Card: Round").map(|s| (s.id, s.kind.clone()));
        let Some((id, SourceKind::Image(path))) = pic else { panic!("no picture: {:?}", got.sources) };
        assert_eq!(path, std::path::PathBuf::from("/m.png"));
        assert!(got.skipped.iter().any(|s| s.contains("no picture")));
        let card = got.sources.iter().find(|s| s.name == "Card").map(|s| s.id);
        assert_ne!(card, Some(id));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn global_sound_comes_over() {
        let doc = json!({
            "DesktopAudioDevice1": { "id": "sck_audio_capture", "name": "Desktop Audio", "settings": { "type": 0 },
                "volume": 0.5, "monitoring_type": 0 },
            "AuxAudioDevice1": { "id": "coreaudio_input_capture", "name": "Mic/Aux", "settings": { "device_id": "x" } },
            "DesktopAudioDevice2": { "id": "sck_audio_capture", "name": "One app", "settings": { "type": 1 } },
            "sources": []
        });
        let got = import(&doc, (64, 64));
        let desk = got.sources.iter().find(|s| s.name == "Desktop Audio");
        assert!(desk.is_some_and(|d| d.global && d.kind == SourceKind::DesktopSound), "{:?}", got.sources);
        assert_eq!(desk.and_then(|d| d.sound.as_ref()).map(|s| s.volume), Some(0.5));
        assert!(got.sources.iter().any(|s| s.name == "Mic/Aux" && s.global));
        assert!(got.skipped.iter().any(|s| s.starts_with("One app")));
    }

    /// A channel plays Everywhere on each picture on its own (3.8.3): its switches are in the
    /// saved channel, and a channel without them (every OBS and 3.8.2 collection) plays on both.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_global_channel_is_everywhere_on_each_picture_on_its_own() {
        let ch = |name: &str, everywhere: Value| {
            let mut c = json!({ "id": "coreaudio_input_capture", "name": name, "settings": { "device_id": "x" } });
            if !everywhere.is_null() {
                c[EVERYWHERE_KEY] = everywhere;
            }
            c
        };
        let doc = json!({
            "AuxAudioDevice1": ch("Old", Value::Null),
            "AuxAudioDevice2": ch("Main only", json!({ "main": true, "vertical": false })),
            "AuxAudioDevice3": ch("Tall only", json!({ "main": false, "vertical": true })),
            "AuxAudioDevice4": ch("Garbled", json!({ "main": "no", "vertical": 0 })),
            "sources": []
        });
        let got = import(&doc, (64, 64));
        let flags = |n: &str| got.sources.iter().find(|s| s.name == n).map(|s| (s.global, s.global_vertical));
        assert_eq!(flags("Old"), Some((true, true)), "no switches: both pictures, as before");
        assert_eq!(flags("Main only"), Some((true, false)));
        assert_eq!(flags("Tall only"), Some((false, true)));
        assert_eq!(flags("Garbled"), Some((true, true)), "an unreadable switch is on");
    }

    /// A web page's sound is in the mixer only with "Control audio" on (`reroute_audio`), as in
    /// OBS: without it the page is a picture.
    #[test]
    fn a_web_page_has_sound_only_with_its_audio_controlled() {
        let page = |settings: Value| json!({ "id": "browser_source", "settings": settings });
        assert!(!source_has_sound(&page(json!({ "url": "http://x" })), (1920, 1080)));
        assert!(!source_has_sound(&page(json!({ "reroute_audio": false })), (1920, 1080)));
        assert!(source_has_sound(&page(json!({ "reroute_audio": true })), (1920, 1080)));
    }

    /// A source's own fader and mute on the vertical canvas's mix come over from Ferrocast's keys;
    /// without them it follows the main ones.
    #[test]
    fn the_vertical_fader_and_mute_come_over_or_follow_the_main_ones() {
        let clip = |name: &str, extra: Value| {
            let mut s = json!({ "id": "ffmpeg_source", "name": name, "volume": 0.5, "muted": true,
                "settings": { "local_file": "/no/such.mp4" } });
            for (k, v) in extra.as_object().cloned().unwrap_or_default() {
                s[k] = v;
            }
            s
        };
        let doc = json!({ "sources": [
            clip("Own", json!({ VERTICAL_VOLUME_KEY: 0.25, VERTICAL_MUTED_KEY: false })),
            clip("Follows", json!({})),
            clip("Bad", json!({ VERTICAL_VOLUME_KEY: "loud", VERTICAL_MUTED_KEY: 1 })),
        ] });
        let got = import(&doc, (64, 64));
        let sound = |n: &str| got.sources.iter().find(|s| s.name == n).and_then(|s| s.sound);
        let own = sound("Own").unwrap_or_else(|| panic!("{:?}", got.sources));
        assert_eq!((own.vertical_volume, own.vertical_muted), (Some(0.25), Some(false)));
        assert_eq!(own.vertical(), (0.25, false), "its own, though main is 0.5 and muted");
        let follows = sound("Follows").unwrap_or_else(|| panic!("no sound"));
        assert_eq!((follows.vertical_volume, follows.vertical_muted), (None, None));
        assert_eq!(follows.vertical(), (0.5, true), "the main fader and mute");
        let bad = sound("Bad").unwrap_or_else(|| panic!("no sound"));
        assert_eq!(bad.vertical(), (0.5, true), "a value that isn't one is not taken");
    }

    /// OBS's per-source push-to-talk and push-to-mute, with their release delays, come over: on
    /// only when its switch is on, the delay in ms (at most 5 s), none when it is off or absent.
    #[test]
    fn push_to_talk_and_push_to_mute_come_over_with_their_delays() {
        use super::push_gate;
        let s = json!({ "push-to-talk": true, "push-to-talk-delay": 250, "push-to-mute": false,
            "push-to-mute-delay": 400 });
        assert_eq!(push_gate(&s, "push-to-talk"), Some(250));
        assert_eq!(push_gate(&s, "push-to-mute"), None, "its switch is off: the delay alone means nothing");
        assert_eq!(push_gate(&json!({}), "push-to-talk"), None);
        assert_eq!(push_gate(&json!({ "push-to-mute": true }), "push-to-mute"), Some(0), "no delay saved");
        assert_eq!(
            push_gate(&json!({ "push-to-mute": true, "push-to-mute-delay": 999_999 }), "push-to-mute"),
            Some(5000)
        );
    }

    #[test]
    fn groups_come_over_once() {
        let doc = json!({ "sources": [
            { "id": "color_source", "name": "Dot", "settings": { "width": 8, "height": 8 } },
            { "id": "group", "name": "Pair", "settings": { "cx": 120, "cy": 80, "items": [{ "name": "Dot" }] } },
            { "id": "scene", "name": "Main", "settings": { "items": [
                { "name": "Pair", "rot": 350.0 },
                { "name": "Dot", "group_item_backup": true } ] } }
        ]});
        let got = import(&doc, (640, 360));
        assert_eq!(got.groups, ["Pair"]);
        let main = &got.scenes.iter().find(|(n, _)| n == "Main").map(|(_, i)| i.clone()).unwrap_or_default();
        assert_eq!(main.len(), 1, "the backup copy is left out");
        assert_eq!((main[0].scene.as_deref(), main[0].group), (Some("Pair"), Some((120, 80))));
    }

    /// OBS's RNNoise next to Strong noise removal on one mic: only the strong one stays.
    #[test]
    fn rnnoise_next_to_strong_removal_runs_once() {
        let doc = serde_json::json!({ "sources": [
            { "id": "coreaudio_input_capture", "name": "Mic", "settings": { "device_id": "default" },
              "filters": [
                { "id": "noise_suppress_filter_v2", "name": "A", "settings": { "method": "rnnoise" } },
                { "id": "ferrocast_deepfilter", "name": "B", "settings": { "strength": 40 } } ] },
            { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Mic" }] } } ] });
        let got = import(&doc, (1920, 1080));
        // The fixture is a Mac microphone; elsewhere it isn't imported (as the test above).
        let Some(mic) = got.sources.iter().find(|s| s.name == "Mic") else { return };
        assert_eq!(mic.sound_effects, vec![AudioEffect::Denoise { strength: 40 }]);
    }

    /// Noise removal twice on one mic runs once, at the stronger setting.
    #[test]
    fn noise_removal_twice_runs_once() {
        let doc = serde_json::json!({ "sources": [
            { "id": "coreaudio_input_capture", "name": "Mic", "settings": { "device_id": "default" },
              "filters": [
                { "id": "noise_suppress_filter_v2", "name": "A", "settings": { "method": "denoiser" } },
                { "id": "gain_filter", "name": "G", "settings": { "db": 3.0 } },
                { "id": "ferrocast_deepfilter", "name": "B", "settings": { "strength": 40 } } ] },
            { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Mic" }] } } ] });
        let got = import(&doc, (1920, 1080));
        let Some(mic) = got.sources.iter().find(|s| s.name == "Mic") else { return };
        let denoise: Vec<_> = mic.sound_effects.iter().filter(|e| matches!(e, AudioEffect::Denoise { .. })).collect();
        assert_eq!(denoise.len(), 1, "{:?}", mic.sound_effects);
        assert_eq!(mic.sound_effects.len(), 2, "the gain stays");
    }

    /// An OBS compressor with `sidechain_source` imports as a sidechained `AudioEffect::Compressor`
    /// keyed by the target source ID (by name or UUID, even when the mic sits later in
    /// `AuxAudioDevice1`) instead of the global `level::Ducker`, while `"none"` / `""` stay a
    /// self-compressor, missing targets and self-loops are skipped (never self-compressing), and
    /// A↔B cycles are detected and broken deterministically.
    #[test]
    fn source_has_sound_follows_the_import() {
        let has = |v: serde_json::Value| source_has_sound(&v, (1920, 1080));
        assert!(has(json!({ "id": "ffmpeg_source", "settings": { "local_file": "/a.mp4" } })));
        // A source the import can't build yet can still be picked.
        assert!(has(json!({ "id": "ffmpeg_source", "settings": {} })));
        #[cfg(target_os = "macos")]
        {
            assert!(
                !has(json!({ "id": "av_capture_input", "settings": { "device": "cam" } })),
                "a camera has no sound"
            );
            assert!(has(json!({ "id": "screen_capture", "settings": { "type": 0 } })), "a Mac display plays sound");
        }
    }

    #[test]
    fn sidechain_compressor_imports_as_sidechain_effect_not_global_ducker() {
        // Direct unit check on audio_effect_from.
        assert_eq!(
            audio_effect_from(
                "compressor_filter",
                &json!({ "ratio": 20.0, "threshold": -32.0, "sidechain_source": "Mic/Aux" }),
            ),
            None,
            "sidechained compressor must never become a self-compressor"
        );
        for no_sc in [
            json!({ "ratio": 4.0 }),
            json!({ "ratio": 4.0, "sidechain_source": "" }),
            json!({ "ratio": 4.0, "sidechain_source": "none" }),
        ] {
            assert!(
                matches!(
                    audio_effect_from("compressor_filter", &no_sc),
                    Some(AudioEffect::Compressor { sidechain: None, .. })
                ),
                "normal compressor stays: {no_sc}"
            );
        }

        // Full OBS collection import (works on every OS via `ffmpeg_source` media audio).
        let mic_uuid = "11111111-2222-3333-4444-555555555555";
        let doc = json!({
            "sources": [
                {
                    "id": "ffmpeg_source",
                    "name": "Game Audio",
                    "settings": { "local_file": "/game.mp4" },
                    "filters": [
                        { "id": "gain_filter", "name": "Pre", "settings": { "db": 0.0 } },
                        {
                            "id": "compressor_filter",
                            "name": "Lower when I talk",
                            "settings": {
                                "ratio": 20.0,
                                "threshold": -32.0,
                                "attack_time": 10,
                                "release_time": 600,
                                "output_gain": 0.0,
                                "sidechain_source": "Mic/Aux"
                            }
                        },
                        { "id": "limiter_filter", "name": "Post", "settings": { "threshold": -1.0 } }
                    ]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Music By UUID",
                    "settings": { "local_file": "/uuid-music.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Duck by UUID",
                        "settings": {
                            "ratio": 10.0,
                            "threshold": -24.0,
                            "attack_time": 6,
                            "release_time": 200,
                            "sidechain_source": "11111111-2222-3333-4444-555555555555"
                        }
                    }]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Music Missing SC",
                    "settings": { "local_file": "/music.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Broken Duck",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "sidechain_source": "DeletedMic" }
                    }]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Self Duck",
                    "settings": { "local_file": "/self.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Loop",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "sidechain_source": "Self Duck" }
                    }]
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [
                            { "name": "Game Audio" },
                            { "name": "Music By UUID" },
                            { "name": "Music Missing SC" },
                            { "name": "Self Duck" }
                        ]
                    }
                }
            ],
            "AuxAudioDevice1": {
                "id": "ffmpeg_source",
                "name": "Mic/Aux",
                "uuid": mic_uuid,
                "settings": { "local_file": "/mic.mp4" }
            }
        });
        let got = import(&doc, (1920, 1080));
        let game = got.sources.iter().find(|s| s.name == "Game Audio").expect("game missing");
        let uuid_music = got.sources.iter().find(|s| s.name == "Music By UUID").expect("uuid music missing");
        let mic = got.sources.iter().find(|s| s.name == "Mic/Aux").expect("mic missing");
        let broken = got.sources.iter().find(|s| s.name == "Music Missing SC").expect("broken missing");
        let self_duck = got.sources.iter().find(|s| s.name == "Self Duck").expect("self duck missing");

        assert!(got.ducking.is_none(), "OBS sidechain must NOT go to global Ducker: {:?}", got.ducking);
        assert_eq!(
            game.sound_effects,
            vec![
                AudioEffect::Gain { db: 0.0 },
                AudioEffect::Compressor {
                    ratio: 20.0,
                    threshold_db: -32.0,
                    attack_ms: 10.0,
                    release_ms: 600.0,
                    output_db: 0.0,
                    sidechain: Some(mic.id),
                },
                AudioEffect::Limiter { threshold_db: -1.0, release_ms: 60.0 },
            ],
            "sidechained compressor keeps exact OBS parameters and filter chain position"
        );
        assert_eq!(
            uuid_music.sound_effects,
            vec![AudioEffect::Compressor {
                ratio: 10.0,
                threshold_db: -24.0,
                attack_ms: 6.0,
                release_ms: 200.0,
                output_db: 0.0,
                sidechain: Some(mic.id),
            }],
            "sidechain_source resolves source UUIDs too"
        );
        assert!(
            broken.sound_effects.is_empty(),
            "missing sidechain must NOT self-compress: {:?}",
            broken.sound_effects
        );
        assert!(
            self_duck.sound_effects.is_empty(),
            "self-sidechain must NOT self-compress: {:?}",
            self_duck.sound_effects
        );
        assert!(
            got.skipped.iter().any(|s| s.contains("DeletedMic")),
            "missing sidechain reported in skipped: {:?}",
            got.skipped
        );
        assert!(
            got.sidechain_cycles.contains(&("Self Duck".into(), "Self Duck".into())),
            "self-loop reported in sidechain_cycles: {:?}",
            got.sidechain_cycles
        );

        // Behavioral check through Mixer: loud Game Audio with silent Mic is NOT self-compressed,
        // and ducks cleanly via OBS sidechain compression once Mic speaks (without global Ducker).
        let rate = 48_000u32;
        let mut m = crate::mix::Mixer::new(rate, 0);
        m.set(game.id, SourceSettings { tracks: 0b01, ..Default::default() });
        m.set(mic.id, SourceSettings { tracks: 0b10, ..Default::default() });
        m.set_effects(game.id, &game.sound_effects);
        let t0 = 1_000_000_000u64;
        m.mix_until(t0);
        let secs = 2 * rate as usize;
        // Loud game audio (0.5 amplitude = -6 dBFS, way over -32 dB threshold).
        m.push(game.id, &vec![0.5f32; secs * 2], 2, rate, t0);
        // Mic silent for first 1 s, then talks at 0.3 amplitude for second 1 s.
        let mut mic_pcm = vec![0.0f32; secs * 2];
        for i in (rate as usize)..secs {
            let v = (i as f32 * 300.0 * std::f32::consts::TAU / rate as f32).sin() * 0.3;
            mic_pcm[i * 2] = v;
            mic_pcm[i * 2 + 1] = v;
        }
        m.push(mic.id, &mic_pcm, 2, rate, t0);
        let blocks = m.mix_until(t0 + secs as u64 * 1_000_000_000 / u64::from(rate));
        let quiet_mic_block = &blocks[blocks.len() / 4];
        let talking_mic_block = &blocks[blocks.len() * 3 / 4];
        assert!(
            (quiet_mic_block.tracks[0][0] - 0.5).abs() < 1e-4,
            "game audio untouched when mic silent (not self-compressed): {}",
            quiet_mic_block.tracks[0][0]
        );
        assert!(
            talking_mic_block.tracks[0][0] < 0.1,
            "game audio ducked when mic speaks: {}",
            talking_mic_block.tracks[0][0]
        );

        // Mutual A <-> B cycle is detected and broken deterministically in both import() and sidechain_cycles().
        let cycle_doc = json!({
            "sources": [
                {
                    "id": "ffmpeg_source",
                    "name": "Music",
                    "settings": { "local_file": "/a.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "DuckA",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "sidechain_source": "Voice" }
                    }]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Voice",
                    "settings": { "local_file": "/b.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "DuckB",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "sidechain_source": "Music" }
                    }]
                },
                { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Music" }, { "name": "Voice" }] } }
            ]
        });
        let cyc = import(&cycle_doc, (1920, 1080));
        assert_eq!(cyc.sidechain_cycles, vec![("Voice".into(), "Music".into())]);
        assert!(cyc.skipped.iter().any(|s| s.contains("Voice") && s.contains("Music")), "{:?}", cyc.skipped);
        assert_eq!(sidechain_cycles(&cycle_doc), vec![("Voice".into(), "Music".into())]);
    }

    /// Every OBS audio filter JSON imports into the exact `AudioEffect` parameters in OBS units
    /// (ms, dB, ratio), with OBS defaults when omitted and OBS range clamping on extreme values.
    #[test]
    fn obs_audio_filters_import_exact_units_defaults_and_ranges() {
        let empty = json!({});

        // Defaults (omitted settings match OBS C defaults verbatim).
        assert_eq!(audio_effect_from("gain_filter", &empty), Some(AudioEffect::Gain { db: 0.0 }));
        assert_eq!(audio_effect_from("invert_polarity_filter", &empty), Some(AudioEffect::InvertPolarity));
        assert_eq!(
            audio_effect_from("noise_gate_filter", &empty),
            Some(AudioEffect::NoiseGate {
                open_db: -26.0,
                close_db: -32.0,
                attack_ms: 25.0,
                hold_ms: 200.0,
                release_ms: 150.0,
            })
        );
        assert_eq!(
            audio_effect_from("compressor_filter", &empty),
            Some(AudioEffect::Compressor {
                ratio: 10.0,
                threshold_db: -18.0,
                attack_ms: 6.0,
                release_ms: 60.0,
                output_db: 0.0,
                sidechain: None,
            })
        );
        assert_eq!(
            audio_effect_from("limiter_filter", &empty),
            Some(AudioEffect::Limiter { threshold_db: -6.0, release_ms: 60.0 })
        );
        assert_eq!(
            audio_effect_from("expander_filter", &empty),
            Some(AudioEffect::Expander {
                ratio: 2.0,
                threshold_db: -40.0,
                attack_ms: 10.0,
                release_ms: 50.0,
                output_db: 0.0,
                rms: true,
            })
        );
        assert_eq!(
            audio_effect_from("expander_filter", &json!({ "presets": "gate" })),
            Some(AudioEffect::Expander {
                ratio: 10.0,
                threshold_db: -40.0,
                attack_ms: 10.0,
                release_ms: 125.0,
                output_db: 0.0,
                rms: true,
            })
        );
        assert_eq!(
            audio_effect_from("upward_compressor_filter", &empty),
            Some(AudioEffect::UpwardCompressor {
                ratio: 0.5,
                threshold_db: -20.0,
                attack_ms: 10.0,
                release_ms: 50.0,
                output_db: 0.0,
                knee_db: 10.0,
            })
        );
        assert_eq!(
            audio_effect_from("basic_eq_filter", &empty),
            Some(AudioEffect::Eq3 { low_db: 0.0, mid_db: 0.0, high_db: 0.0 })
        );

        // Explicit OBS settings preserve units cleanly (dB, ms, ratio, peak detector).
        assert_eq!(audio_effect_from("gain_filter", &json!({ "db": 6.5 })), Some(AudioEffect::Gain { db: 6.5 }));
        assert_eq!(
            audio_effect_from(
                "noise_gate_filter",
                &json!({ "open_threshold": -24.5, "close_threshold": -28.0, "attack_time": 12, "hold_time": 180, "release_time": 90 })
            ),
            Some(AudioEffect::NoiseGate {
                open_db: -24.5,
                close_db: -28.0,
                attack_ms: 12.0,
                hold_ms: 180.0,
                release_ms: 90.0,
            })
        );
        assert_eq!(
            audio_effect_from(
                "compressor_filter",
                &json!({ "ratio": 4.5, "threshold": -22.0, "attack_time": 15, "release_time": 120, "output_gain": 3.5 })
            ),
            Some(AudioEffect::Compressor {
                ratio: 4.5,
                threshold_db: -22.0,
                attack_ms: 15.0,
                release_ms: 120.0,
                output_db: 3.5,
                sidechain: None,
            })
        );
        assert_eq!(
            audio_effect_from("limiter_filter", &json!({ "threshold": -1.0, "release_time": 80 })),
            Some(AudioEffect::Limiter { threshold_db: -1.0, release_ms: 80.0 })
        );
        assert_eq!(
            audio_effect_from(
                "expander_filter",
                &json!({ "presets": "expander", "ratio": 3.5, "threshold": -35.0, "attack_time": 8, "release_time": 90, "output_gain": 1.5, "detector": "Peak" })
            ),
            Some(AudioEffect::Expander {
                ratio: 3.5,
                threshold_db: -35.0,
                attack_ms: 8.0,
                release_ms: 90.0,
                output_db: 1.5,
                rms: false,
            })
        );
        assert_eq!(
            audio_effect_from(
                "upward_compressor_filter",
                &json!({ "ratio": 0.35, "threshold": -25.0, "attack_time": 15, "release_time": 75, "output_gain": -2.0, "knee_width": 6.0 })
            ),
            Some(AudioEffect::UpwardCompressor {
                ratio: 0.35,
                threshold_db: -25.0,
                attack_ms: 15.0,
                release_ms: 75.0,
                output_db: -2.0,
                knee_db: 6.0,
            })
        );
        assert_eq!(
            audio_effect_from("basic_eq_filter", &json!({ "low": 4.0, "mid": -2.5, "high": 3.0 })),
            Some(AudioEffect::Eq3 { low_db: 4.0, mid_db: -2.5, high_db: 3.0 })
        );

        // Out-of-range hand-edited values clamp to OBS bounds.
        assert_eq!(audio_effect_from("gain_filter", &json!({ "db": 99.0 })), Some(AudioEffect::Gain { db: 30.0 }));
        assert_eq!(audio_effect_from("gain_filter", &json!({ "db": -99.0 })), Some(AudioEffect::Gain { db: -30.0 }));
        assert_eq!(
            audio_effect_from("basic_eq_filter", &json!({ "low": -50.0, "mid": 0.0, "high": 50.0 })),
            Some(AudioEffect::Eq3 { low_db: -20.0, mid_db: 0.0, high_db: 20.0 })
        );
        assert_eq!(
            audio_effect_from(
                "compressor_filter",
                &json!({ "ratio": 100.0, "threshold": 12.0, "attack_time": 9000, "release_time": 9000, "output_gain": 60.0 })
            ),
            Some(AudioEffect::Compressor {
                ratio: 32.0,
                threshold_db: 0.0,
                attack_ms: 500.0,
                release_ms: 1000.0,
                output_db: 32.0,
                sidechain: None,
            })
        );
        assert_eq!(
            audio_effect_from(
                "expander_filter",
                &json!({ "ratio": 50.0, "threshold": -99.0, "attack_time": 500, "release_time": 5000, "output_gain": -50.0 })
            ),
            Some(AudioEffect::Expander {
                ratio: 20.0,
                threshold_db: -60.0,
                attack_ms: 100.0,
                release_ms: 1000.0,
                output_db: -32.0,
                rms: true,
            })
        );
        assert_eq!(
            audio_effect_from("upward_compressor_filter", &json!({ "ratio": 2.0, "knee_width": 99.0 })),
            Some(AudioEffect::UpwardCompressor {
                ratio: 1.0,
                threshold_db: -20.0,
                attack_ms: 10.0,
                release_ms: 50.0,
                output_db: 0.0,
                knee_db: 20.0,
            })
        );
    }

    /// Importing an OBS scene collection with a full voice chain (gain +6, gate -32/-26,
    /// compressor 10:1 @ -18, limiter -1) yields identical filter order, parameters, and audio output.
    #[test]
    fn obs_voice_chain_json_import_produces_same_sound_as_obs() {
        let doc = json!({
            "sources": [
                {
                    "id": "ffmpeg_source",
                    "name": "Mic",
                    "settings": { "local_file": "/mic.wav" },
                    "filters": [
                        { "id": "gain_filter", "name": "Gain", "enabled": true, "settings": { "db": 6.0 } },
                        {
                            "id": "noise_gate_filter",
                            "name": "Gate",
                            "enabled": true,
                            "settings": {
                                "open_threshold": -26.0,
                                "close_threshold": -32.0,
                                "attack_time": 25,
                                "hold_time": 200,
                                "release_time": 150
                            }
                        },
                        { "id": "invert_polarity_filter", "name": "Bypassed", "enabled": false, "settings": {} },
                        {
                            "id": "compressor_filter",
                            "name": "Comp",
                            "enabled": true,
                            "settings": {
                                "ratio": 10.0,
                                "threshold": -18.0,
                                "attack_time": 6,
                                "release_time": 60,
                                "output_gain": 0.0
                            }
                        },
                        { "id": "limiter_filter", "name": "Lim", "enabled": true, "settings": { "threshold": -1.0, "release_time": 60 } }
                    ]
                },
                { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Mic" }] } }
            ]
        });
        let got = import(&doc, (1920, 1080));
        let mic = got.sources.iter().find(|s| s.name == "Mic").expect("Mic imported");
        let expected = [
            AudioEffect::Gain { db: 6.0 },
            AudioEffect::NoiseGate {
                open_db: -26.0,
                close_db: -32.0,
                attack_ms: 25.0,
                hold_ms: 200.0,
                release_ms: 150.0,
            },
            AudioEffect::Compressor {
                ratio: 10.0,
                threshold_db: -18.0,
                attack_ms: 6.0,
                release_ms: 60.0,
                output_db: 0.0,
                sidechain: None,
            },
            AudioEffect::Limiter { threshold_db: -1.0, release_ms: 60.0 },
        ];
        assert_eq!(mic.sound_effects, expected, "imported chain must match OBS order and skip disabled filters");

        // Run a dynamic signal through imported chain vs direct chain and confirm bit-identical audio.
        let mut sig = vec![0.0f32; 48_000];
        for (i, v) in sig.iter_mut().enumerate().take(24_000) {
            *v = 0.4 * (std::f32::consts::TAU * 300.0 * i as f32 / 48_000.0).sin();
        }
        let run_chain = |effects: &[AudioEffect]| {
            let mut fs: Vec<_> = effects.iter().map(|&e| crate::afx::AudioFilter::new(e, 48_000)).collect();
            let (mut l, mut r) = (sig.clone(), sig.clone());
            for (a, b) in l.chunks_mut(480).zip(r.chunks_mut(480)) {
                for f in &mut fs {
                    f.process([a, b]);
                }
            }
            l
        };
        let a = run_chain(&mic.sound_effects);
        let b = run_chain(&expected);
        assert_eq!(a, b);
    }

    /// OBS v1 video filter IDs (`chroma_key_filter`, `color_key_filter`, `color_filter`,
    /// `luma_key_filter`, `sharpness_filter`) import with exact OBS v1 opacity/brightness/color
    /// conversions, and v2 keyer smoothness/spill clamp >= 1.0 to avoid shader 0/0 NaNs.
    #[test]
    fn color_correction_contrast_gives_each_obs_versions_picture() {
        // The picture our filter makes: the colour times the v2 multiplier, then the brightness
        // (`color_matrix` applied as a scale and a shift).
        let ours = |c: f32, brightness: f32, p: f32| {
            let m = if c < 0.0 { 1.0 / (1.0 - c) } else { c + 1.0 };
            m * p + brightness
        };
        let imported = |kind: &str, c: f64, b: f64| match effect_from(kind, &json!({ "contrast": c, "brightness": b }))
        {
            Some(Effect::ColorCorrection { contrast, brightness, .. }) => (contrast, brightness),
            other => panic!("{other:?}"),
        };
        for c in [-0.9_f64, -0.5, -0.25, 0.0, 0.5, 2.0] {
            for p in [0.2_f32, 0.5, 0.8] {
                // OBS v1 (color_correction_filter_update_v1): (p - 0.5)(c + 1) + 0.5, plus brightness.
                let (k, b) = imported("color_filter", c, 0.1);
                let v1 = ours(k, b, p);
                let want = (p - 0.5) * (c as f32 + 1.0) + 0.5 + 0.1;
                assert!((v1 - want).abs() < 1e-5, "v1 contrast {c}, pixel {p}: {v1} not {want}");
                // OBS v2 (…_update_v2): the colour times 1/(1-c) below 0, c+1 above, no pivot.
                let (k, b) = imported("color_filter_v2", c, 0.1);
                assert_eq!((k, b), (c as f32, 0.1), "v2 settings are ours as they are");
                let m = if c < 0.0 { 1.0 / (1.0 - c as f32) } else { c as f32 + 1.0 };
                assert!((ours(k, b, p) - (p * m + 0.1)).abs() < 1e-5);
            }
        }
        // The documented example: v2 contrast -0.5 turns a 0.8 pixel into 0.533 and 0.2 into 0.133.
        let (k, b) = imported("color_filter_v2", -0.5, 0.0);
        assert!((ours(k, b, 0.8) - 0.5333).abs() < 1e-3 && (ours(k, b, 0.2) - 0.1333).abs() < 1e-3);
        // v1 at or below -1 (multiplier 0 or less in OBS) is the flattest, never inverted.
        for c in [-1.0_f64, -1.5, -2.0] {
            let (k, b) = imported("color_filter", c, 0.0);
            let (lo, hi) = (ours(k, b, 0.2), ours(k, b, 0.8));
            assert!(hi >= lo && hi - lo < 0.02, "v1 {c}: {lo} {hi}");
        }
    }

    #[test]
    fn obs_v1_and_v2_video_filters_import_with_correct_scaling() {
        // v1 Chroma Key: opacity 0..100 -> 0..1, brightness * 0.5, zero smoothness clamped to 1.0.
        assert_eq!(
            effect_from("chroma_key_filter", &json!({ "opacity": 50, "brightness": 0.4, "smoothness": 0, "spill": 0 })),
            Some(Effect::ChromaKey {
                key: [0, 255, 0],
                similarity: 400.0,
                smoothness: 1.0,
                spill: 1.0,
                opacity: 0.5,
                contrast: 0.0,
                brightness: 0.2,
                gamma: 0.0,
            })
        );
        // v1 Color Key.
        assert_eq!(
            effect_from("color_key_filter", &json!({ "opacity": 80, "brightness": -0.6 })),
            Some(Effect::ColorKey {
                key: [0, 255, 0],
                similarity: 80.0,
                smoothness: 50.0,
                opacity: 0.8,
                contrast: 0.0,
                brightness: -0.3,
                gamma: 0.0,
            })
        );
        // v1 Color Correction: opacity 0..100 -> 0..1, single ABGR `color` splits into multiply + premul add.
        assert_eq!(
            effect_from("color_filter", &json!({ "opacity": 75, "color": 0x8000_64C8u64 })),
            Some(Effect::ColorCorrection {
                gamma: 0.0,
                contrast: 0.0,
                brightness: 0.0,
                saturation: 0.0,
                hue_shift: 0.0,
                opacity: 0.75,
                multiply: 0x0000_64C8,
                add: 0x0000_3264,
            })
        );
        // v1 Luma Key & Sharpen.
        assert_eq!(
            effect_from("luma_key_filter", &json!({ "luma_min": 0.2, "luma_max": 0.9 })),
            Some(Effect::LumaKey { max: 0.9, min: 0.2, max_smooth: 0.0, min_smooth: 0.0 })
        );
        assert_eq!(
            effect_from("sharpness_filter", &json!({ "sharpness": 0.25 })),
            Some(Effect::Sharpen { sharpness: 0.25 })
        );
        assert!(!is_audio_filter_kind("ferrocast_auto_frame"));
        assert_eq!(
            effect_from("ferrocast_auto_frame", &json!({})),
            Some(Effect::AutoFrame {
                rect: [(1.0 - 1.0 / 1.35) * 0.5, (1.0 - 1.0 / 1.35) * 0.5, 1.0 / 1.35, 1.0 / 1.35]
            })
        );
        assert_eq!(
            effect_from("ferrocast_auto_frame", &json!({ "zoom": 2.0 })),
            Some(Effect::AutoFrame { rect: [0.25, 0.25, 0.5, 0.5] })
        );
        assert_eq!(
            effect_from("ferrocast_auto_frame", &json!({ "zoom": 99.0 })),
            Some(Effect::AutoFrame { rect: [0.25, 0.25, 0.5, 0.5] })
        );
        assert_eq!(
            effect_from("ferrocast_auto_frame", &json!({ "zoom": 0.2 })),
            Some(Effect::AutoFrame { rect: [0.0, 0.0, 1.0, 1.0] })
        );
    }

    // The fixture is a Mac microphone with a camera; the override logic isn't per OS.
    #[cfg(target_os = "macos")]
    #[test]
    fn item_video_filter_override_replaces_source_filters_while_audio_stays_shared() {
        assert!(is_audio_filter_kind("gain_filter"));
        assert!(is_audio_filter_kind("ferrocast_deepfilter"));
        assert!(is_audio_filter_kind("ferrocast_vst"));
        assert!(!is_audio_filter_kind("ferrocast_rounded_corners"));
        assert!(!is_audio_filter_kind("ferrocast_remove_background"));

        let edge = json!([{ "id": "ferrocast_border", "name": "Edge", "settings": { "width": 6 } }]);
        let doc = json!({
            "current_program_scene": "Main",
            "sources": [
                {
                    "id": "coreaudio_input_capture",
                    "name": "MicAndCam",
                    "settings": {},
                    "mixers": 1,
                    "filters": [
                        { "id": "gain_filter", "name": "Boost", "settings": { "db": 3.0 } },
                        { "id": "ferrocast_rounded_corners", "name": "Round", "settings": { "radius": 10 } }
                    ]
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": { "items": [{ "id": 1, "name": "MicAndCam" }] }
                },
                {
                    "id": "scene",
                    "name": "Vertical",
                    "settings": { "items": [{ "id": 2, "name": "MicAndCam", "ferrocast_filters": edge }] }
                },
                {
                    "id": "scene",
                    "name": "Clean",
                    "settings": { "items": [{ "id": 3, "name": "MicAndCam", "ferrocast_filters": [] }] }
                }
            ]
        });
        let im = import(&doc, (1920, 1080));
        assert!(im.skipped.is_empty(), "{:?}", im.skipped);
        let src = im.sources.iter().find(|s| s.name == "MicAndCam").unwrap();
        assert!(matches!(src.sound_effects.as_slice(), [AudioEffect::Gain { db }] if (*db - 3.0).abs() < 0.01));
        let main = im.scenes.iter().find(|(n, _)| n == "Main").unwrap().1.clone();
        let vert = im.scenes.iter().find(|(n, _)| n == "Vertical").unwrap().1.clone();
        let clean = im.scenes.iter().find(|(n, _)| n == "Clean").unwrap().1.clone();
        assert!(
            matches!(main[0].effects.as_slice(), [Effect::RoundedCorners { radius }] if (*radius - 10.0).abs() < 0.01)
        );
        assert!(matches!(vert[0].effects.as_slice(), [Effect::Border { width, .. }] if (*width - 6.0).abs() < 0.01));
        assert!(clean[0].effects.is_empty(), "empty item override must clear source video filters for that item only");
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn item_override_cutout_creates_distinct_mask_sources_per_item() {
        let doc = json!({
            "current_program_scene": "Main",
            "sources": [
                {
                    "id": "color_source_v3",
                    "name": "Cam",
                    "settings": { "width": 320, "height": 180 },
                    "filters": []
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [{
                            "id": 1,
                            "name": "Cam",
                            "ferrocast_filters": [{ "id": "ferrocast_remove_background", "name": "Cut", "settings": { "soft": 10 } }]
                        }]
                    }
                },
                {
                    "id": "scene",
                    "name": "Vertical",
                    "settings": {
                        "items": [{
                            "id": 2,
                            "name": "Cam",
                            "ferrocast_filters": [{ "id": "ferrocast_remove_background", "name": "Cut", "settings": { "soft": 20 } }]
                        }]
                    }
                }
            ]
        });
        let im = import(&doc, (1920, 1080));
        let main = im.scenes.iter().find(|(n, _)| n == "Main").unwrap().1.clone();
        let vert = im.scenes.iter().find(|(n, _)| n == "Vertical").unwrap().1.clone();
        let m1 = match main[0].effects.as_slice() {
            [Effect::Cutout { mask, .. }] => *mask,
            other => panic!("expected main cutout, got {other:?}"),
        };
        let m2 = match vert[0].effects.as_slice() {
            [Effect::Cutout { mask, .. }] => *mask,
            other => panic!("expected vertical cutout, got {other:?}"),
        };
        assert_ne!(m1, m2);
        let n1 = im.sources.iter().find(|s| s.id == m1).map(|s| s.name.as_str());
        let n2 = im.sources.iter().find(|s| s.id == m2).map(|s| s.name.as_str());
        assert_eq!(n1, Some("Main#1: Cut"));
        assert_eq!(n2, Some("Vertical#2: Cut"));
    }

    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    #[test]
    fn native_camera_kind_and_key_imports_on_host_and_rejects_foreign_kinds() {
        let (kind, key) = native_camera_kind_and_key();
        let make_doc = |k: &str, setting_key: &str| {
            serde_json::json!({
                "sources": [{
                    "id": k,
                    "name": "Cam",
                    "settings": { setting_key: "/no/such/cam" }
                }]
            })
        };
        let native = import(&make_doc(kind, key), (1920, 1080));
        assert!(native.skipped.is_empty(), "native camera kind {kind}/{key} skipped: {:?}", native.skipped);
        assert!(
            native
                .sources
                .iter()
                .any(|s| s.name == "Cam" && matches!(&s.kind, SourceKind::Camera(spec) if spec.id == "/no/such/cam")),
            "native camera kind {kind}/{key} did not preserve device id"
        );
        for (other_kind, other_key) in
            [("av_capture_input_v2", "device"), ("dshow_input", "video_device_id"), ("v4l2_input", "device_id")]
        {
            if other_kind != kind {
                let foreign = import(&make_doc(other_kind, other_key), (1920, 1080));
                assert!(
                    foreign.sources.is_empty(),
                    "foreign camera kind {other_kind} unexpectedly imported on host OS"
                );
            }
        }
    }

    #[test]
    fn voice_only_flag_maps_gate_and_compressor_to_neural_vad_variants() {
        let plain_gate = audio_effect_from("noise_gate_filter", &serde_json::json!({ "open_threshold": -30.0 }));
        assert!(matches!(plain_gate, Some(AudioEffect::NoiseGate { .. })), "plain gate: {plain_gate:?}");

        let vad_gate =
            audio_effect_from("noise_gate_filter", &serde_json::json!({ "open_threshold": -30.0, "voice_only": true }));
        assert!(matches!(vad_gate, Some(AudioEffect::VoiceGate { .. })), "voice gate: {vad_gate:?}");

        let plain_comp = compressor_from(&serde_json::json!({ "ratio": 8.0 }), Some(42));
        assert!(matches!(plain_comp, AudioEffect::Compressor { sidechain: Some(42), .. }));

        let smart_duck = compressor_from(&serde_json::json!({ "ratio": 8.0, "voice_only": true }), Some(42));
        assert!(matches!(smart_duck, AudioEffect::SmartDuck { sidechain: Some(42), .. }));

        // Self-compressor (`sidechain: None`) must NEVER become SmartDuck even if stale settings
        // carry `voice_only: true`, otherwise loud desk slams/coughs bypass compression.
        let self_comp_with_flag = compressor_from(&serde_json::json!({ "ratio": 8.0, "voice_only": true }), None);
        assert!(matches!(self_comp_with_flag, AudioEffect::Compressor { sidechain: None, .. }));
    }

    #[test]
    fn smart_duck_resolves_name_uuid_and_breaks_cycles() {
        let mic_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let doc = json!({
            "sources": [
                {
                    "id": "ffmpeg_source",
                    "name": "Mic/Aux",
                    "uuid": mic_uuid,
                    "settings": { "local_file": "/mic.mp4" }
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Music By Name",
                    "settings": { "local_file": "/name.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Smart Duck Name",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "voice_only": true, "sidechain_source": "Mic/Aux" }
                    }]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Music By UUID",
                    "settings": { "local_file": "/uuid.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Smart Duck UUID",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "voice_only": true, "sidechain_source": mic_uuid }
                    }]
                },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [
                            { "name": "Mic/Aux" },
                            { "name": "Music By Name" },
                            { "name": "Music By UUID" }
                        ]
                    }
                }
            ]
        });
        let got = import(&doc, (1920, 1080));
        let mic = got.sources.iter().find(|s| s.name == "Mic/Aux").unwrap();
        let by_name = got.sources.iter().find(|s| s.name == "Music By Name").unwrap();
        let by_uuid = got.sources.iter().find(|s| s.name == "Music By UUID").unwrap();
        assert!(
            matches!(by_name.sound_effects.as_slice(), [AudioEffect::SmartDuck { sidechain: Some(id), .. }] if *id == mic.id),
            "name sidechain must resolve SmartDuck token: {:?}",
            by_name.sound_effects
        );
        assert!(
            matches!(by_uuid.sound_effects.as_slice(), [AudioEffect::SmartDuck { sidechain: Some(id), .. }] if *id == mic.id),
            "UUID sidechain must resolve SmartDuck token: {:?}",
            by_uuid.sound_effects
        );

        let cycle_doc = json!({
            "sources": [
                {
                    "id": "ffmpeg_source",
                    "name": "Music",
                    "settings": { "local_file": "/m.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Duck A",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "voice_only": true, "sidechain_source": "Voice" }
                    }]
                },
                {
                    "id": "ffmpeg_source",
                    "name": "Voice",
                    "settings": { "local_file": "/v.mp4" },
                    "filters": [{
                        "id": "compressor_filter",
                        "name": "Duck B",
                        "settings": { "ratio": 10.0, "threshold": -24.0, "voice_only": true, "sidechain_source": "Music" }
                    }]
                },
                { "id": "scene", "name": "Main", "settings": { "items": [{ "name": "Music" }, { "name": "Voice" }] } }
            ]
        });
        let cyc = import(&cycle_doc, (1920, 1080));
        assert_eq!(cyc.sidechain_cycles, vec![("Voice".into(), "Music".into())]);
        let voice = cyc.sources.iter().find(|s| s.name == "Voice").unwrap();
        assert!(
            matches!(voice.sound_effects.as_slice(), [AudioEffect::SmartDuck { sidechain: Some(0), .. }]),
            "broken SmartDuck cycle edge must be silenced to ID 0: {:?}",
            voice.sound_effects
        );
    }
}
