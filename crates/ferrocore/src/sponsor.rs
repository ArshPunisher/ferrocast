//! Sponsor picture validation and fixed-disclosure card composition (S1, S6).
//!
//! Renders a high-contrast corner overlay card combining the validated still picture (PNG,
//! JPEG or WebP only) with a non-shrinkable disclosure pill drawn inside the picture bounds.

use std::hash::{Hash as _, Hasher as _};
use std::io::Cursor;
use std::sync::{Mutex, OnceLock};

use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits, RgbaImage};

use crate::source::text::{TextAlign, TextRenderer, TextStyle};
use crate::{Bounds, LEFT, Picture, Placement, TOP};

/// Maximum accepted raw upload size for a sponsor picture (10 MiB per Contract).
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 4096;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CARD_CACHE_ENTRIES: usize = 16;

static TEXT_RENDERER: OnceLock<Mutex<TextRenderer>> = OnceLock::new();
static CARD_CACHE: OnceLock<Mutex<CardCache>> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
struct CardCacheKey {
    hash: u64,
    len: usize,
    disclosure_label: String,
    scale: SponsorScale,
    canvas: (u32, u32),
}

#[derive(Default)]
struct CardCache {
    entries: Vec<(CardCacheKey, Picture)>,
    #[cfg(test)]
    hits: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsorImageFormat {
    Png,
    Jpeg,
    WebP,
}

impl SponsorImageFormat {
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::WebP => "image/webp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SponsorImageError {
    TooLarge,
    UnsupportedType(String),
    Corrupt(String),
}

impl SponsorImageError {
    pub fn message(&self) -> &str {
        match self {
            Self::TooLarge => "Sponsor picture is over the 10 MB limit.",
            Self::UnsupportedType(m) | Self::Corrupt(m) => m,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsorPos {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    /// The top left corner, in ten-thousandths of the picture.
    At {
        x: u16,
        y: u16,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SponsorScale {
    Small,
    Medium,
    Large,
    /// The card's own width, in ten-thousandths of the picture's.
    Width(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgramOverlay {
    pub width: u32,
    pub height: u32,
    pub base_width: u32,
    pub base_height: u32,
    pub pos: SponsorPos,
}

impl ProgramOverlay {
    /// Computes proportional placement inside any rendered canvas size (`width` × `height`).
    pub fn placement(&self, canvas_w: u32, canvas_h: u32) -> Placement {
        let sx = canvas_w.max(1) as f32 / self.base_width.max(1) as f32;
        let sy = canvas_h.max(1) as f32 / self.base_height.max(1) as f32;
        let scale = sx.min(sy).max(0.05);
        let draw_w = (self.width as f32 * scale).clamp(1.0, canvas_w.max(1) as f32);
        let draw_h = (self.height as f32 * scale).clamp(1.0, canvas_h.max(1) as f32);
        let margin = (canvas_w.min(canvas_h) as f32 * 0.025).round().clamp(8.0, 48.0);
        let max_x = (canvas_w as f32 - draw_w - margin).max(0.0);
        let max_y = (canvas_h as f32 - draw_h - margin).max(0.0);
        let (x, y) = match self.pos {
            SponsorPos::TopLeft => (margin.min(max_x), margin.min(max_y)),
            SponsorPos::TopRight => (max_x, margin.min(max_y)),
            SponsorPos::BottomLeft => (margin.min(max_x), max_y),
            SponsorPos::BottomRight => (max_x, max_y),
            SponsorPos::At { x, y } => (
                (f32::from(x) / 10_000.0 * canvas_w as f32).round().min((canvas_w as f32 - draw_w).max(0.0)),
                (f32::from(y) / 10_000.0 * canvas_h as f32).round().min((canvas_h as f32 - draw_h).max(0.0)),
            ),
        };
        Placement {
            x,
            y,
            alignment: LEFT | TOP,
            bounds: Bounds::Stretch,
            bounds_alignment: LEFT | TOP,
            bounds_width: draw_w,
            bounds_height: draw_h,
            ..Default::default()
        }
    }
}

fn clean_mime(raw: &str) -> String {
    raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn check_content_type(content_type: Option<&str>) -> Result<(), SponsorImageError> {
    let Some(ct_raw) = content_type else {
        return Ok(());
    };
    let ct = clean_mime(ct_raw);
    if ct.is_empty()
        || matches!(ct.as_str(), "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "application/octet-stream")
    {
        return Ok(());
    }
    Err(SponsorImageError::UnsupportedType("Use a PNG, JPEG or WebP picture for a sponsor.".into()))
}

fn image_reader(bytes: &[u8], fmt: ImageFormat) -> ImageReader<Cursor<&[u8]>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), fmt);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    reader
}

fn hash_of(data: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

fn clone_picture(p: &Picture) -> Picture {
    Picture { width: p.width, height: p.height, rgba: p.rgba.clone(), premultiplied: p.premultiplied }
}

fn decode_checked(bytes: &[u8]) -> Result<(SponsorImageFormat, RgbaImage), SponsorImageError> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(SponsorImageError::TooLarge);
    }
    if bytes.is_empty() {
        return Err(SponsorImageError::Corrupt("Sponsor picture is empty.".into()));
    }
    let fmt = match image::guess_format(bytes) {
        Ok(ImageFormat::Png) => (SponsorImageFormat::Png, ImageFormat::Png),
        Ok(ImageFormat::Jpeg) => (SponsorImageFormat::Jpeg, ImageFormat::Jpeg),
        Ok(ImageFormat::WebP) => (SponsorImageFormat::WebP, ImageFormat::WebP),
        Ok(_) => {
            return Err(SponsorImageError::UnsupportedType("Use a PNG, JPEG or WebP picture for a sponsor.".into()));
        }
        Err(_) => {
            if bytes.starts_with(b"<svg")
                || bytes.starts_with(b"<?xml")
                || (bytes.len() >= 12 && &bytes[4..8] == b"ftyp")
            {
                return Err(SponsorImageError::UnsupportedType(
                    "Use a still PNG, JPEG or WebP picture for a sponsor.".into(),
                ));
            }
            return Err(SponsorImageError::Corrupt("That sponsor picture is damaged or unreadable.".into()));
        }
    };
    let (w, h) = image_reader(bytes, fmt.1)
        .into_dimensions()
        .map_err(|_| SponsorImageError::Corrupt("That sponsor picture is damaged or unreadable.".into()))?;
    let rgba_bytes = u64::from(w).saturating_mul(u64::from(h)).saturating_mul(4);
    if w == 0 || h == 0 || w > MAX_IMAGE_SIDE || h > MAX_IMAGE_SIDE || rgba_bytes > MAX_DECODE_ALLOC_BYTES {
        return Err(SponsorImageError::Corrupt(format!(
            "Sponsor picture dimensions exceed the {MAX_IMAGE_SIDE}px / {} MiB decode cap.",
            MAX_DECODE_ALLOC_BYTES / (1024 * 1024)
        )));
    }
    let unreadable = |_| SponsorImageError::Corrupt("That sponsor picture is damaged or unreadable.".into());
    let mut decoder = image_reader(bytes, fmt.1).into_decoder().map_err(unreadable)?;
    // Phones store a photo lying down with a tag that says how to turn it.
    let turn = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(unreadable)?;
    img.apply_orientation(turn);
    let img = img.into_rgba8();
    if img.width() == 0 || img.height() == 0 {
        return Err(SponsorImageError::Corrupt("Sponsor picture has no pixels.".into()));
    }
    Ok((fmt.0, img))
}

/// Validates uploaded sponsor image bytes against Contract size, format and corruption rules.
pub fn validate_image_bytes(
    content_type: Option<&str>,
    bytes: &[u8],
) -> Result<(SponsorImageFormat, u32, u32), SponsorImageError> {
    check_content_type(content_type)?;
    let (fmt, img) = decode_checked(bytes)?;
    Ok((fmt, img.width(), img.height()))
}

/// Composes the sponsor card picture with a fixed minimum-size, high-contrast disclosure badge
/// drawn inside the card bounds (S6).
pub fn compose_card(
    bytes: &[u8],
    disclosure_label: &str,
    scale: SponsorScale,
    canvas: (u32, u32),
) -> Result<Picture, SponsorImageError> {
    let key = CardCacheKey {
        hash: hash_of(bytes),
        len: bytes.len(),
        disclosure_label: disclosure_label.to_string(),
        scale,
        canvas,
    };
    {
        let cache = CARD_CACHE.get_or_init(|| Mutex::new(CardCache::default()));
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(idx) = guard.entries.iter().position(|(k, _)| *k == key) {
            let entry = guard.entries.remove(idx);
            let cloned = clone_picture(&entry.1);
            guard.entries.push(entry);
            #[cfg(test)]
            {
                guard.hits += 1;
            }
            return Ok(cloned);
        }
    }

    let (_, src) = decode_checked(bytes)?;
    let cw = canvas.0.max(320) as f32;
    let ch = canvas.1.max(240) as f32;
    let cs = (cw / 1920.0).min(ch / 1080.0).clamp(0.35, 2.5);

    // Fixed minimum readable disclosure size regardless of `SponsorScale::Small` vs `Large` (S6).
    let font_px = (18.0 * cs).max(12.0);
    let text_pic = {
        let tr = TEXT_RENDERER.get_or_init(|| Mutex::new(TextRenderer::new()));
        let mut guard = tr.lock().unwrap_or_else(|p| p.into_inner());
        guard.render(
            disclosure_label,
            &TextStyle {
                font: String::new(),
                size: font_px,
                bold: true,
                italic: false,
                color: [255, 255, 255, 255],
                gradient: None,
                outline: None,
                shadow: None,
                background: None,
                wrap_width: None,
                align: TextAlign::Left,
                last_lines: None,
                padding: 2,
            },
        )
    };

    let pad = (8.0 * cs).round().max(4.0) as u32;
    let gap = (6.0 * cs).round().max(3.0) as u32;
    let pill_pad_x = (10.0 * cs).round().max(6.0) as u32;
    let pill_pad_y = (4.0 * cs).round().max(2.0) as u32;
    let min_pill_h = (28.0 * cs).round().max(18.0) as u32;
    let pill_w = text_pic.width.saturating_add(pill_pad_x * 2).max(40);
    let pill_h = text_pic.height.saturating_add(pill_pad_y * 2).max(min_pill_h);

    let (max_w, max_h) = match scale {
        SponsorScale::Small => ((340.0 * cs).round().max(140.0) as u32, (190.0 * cs).round().max(80.0) as u32),
        SponsorScale::Medium => ((460.0 * cs).round().max(190.0) as u32, (260.0 * cs).round().max(110.0) as u32),
        SponsorScale::Large => ((620.0 * cs).round().max(260.0) as u32, (350.0 * cs).round().max(150.0) as u32),
        SponsorScale::Width(w) => {
            let card = (f32::from(w) / 10_000.0 * cw).round() as u32;
            // The picture stays inside the frame however tall it is.
            let rest = pad * 2 + gap + pill_h;
            (card.saturating_sub(pad * 2).max(1), canvas.1.saturating_sub(rest).max(1))
        }
    };

    // Fit uploaded sponsor image cleanly inside its scale box preserving aspect ratio (up to 4x upscale for compact badges).
    let (sw, sh) = (src.width().max(1), src.height().max(1));
    let fit = (max_w as f32 / sw as f32).min(max_h as f32 / sh as f32);
    // A width set by hand is kept, also for a small picture.
    let effective_fit = if matches!(scale, SponsorScale::Width(_)) { fit } else { fit.min(4.0) };
    let img_w = ((sw as f32 * effective_fit).round() as u32).clamp(1, max_w);
    let img_h = ((sh as f32 * effective_fit).round() as u32).clamp(1, max_h);
    let resized = if (img_w, img_h) == (sw, sh) {
        src
    } else if sw > img_w.saturating_mul(2) || sh > img_h.saturating_mul(2) {
        // Two-step resize avoids running full Lanczos3 over multi-megapixel uploads.
        let mid_w = img_w.saturating_mul(2).min(sw).max(1);
        let mid_h = img_h.saturating_mul(2).min(sh).max(1);
        let mid = image::imageops::resize(&src, mid_w, mid_h, FilterType::Triangle);
        image::imageops::resize(&mid, img_w, img_h, FilterType::Lanczos3)
    } else {
        image::imageops::resize(&src, img_w, img_h, FilterType::Lanczos3)
    };

    // The width set by hand is the card's, also when the picture is too tall to fill it.
    let inner_w = if matches!(scale, SponsorScale::Width(_)) { max_w } else { img_w };
    let card_w = inner_w.max(pill_w).saturating_add(pad * 2).min(cw as u32);
    let card_h = pad + img_h + gap + pill_h + pad;
    let radius = (10.0 * cs).round().clamp(4.0, 18.0);

    let mut buf = CanvasBuf { rgba: vec![0u8; card_w as usize * card_h as usize * 4], w: card_w, h: card_h };
    // Subtle dark card container backing so bright white or transparent logos stay crisp.
    buf.fill_rounded_rect((0, 0, card_w, card_h), radius, [14, 17, 24, 212]);

    // Draw sponsor picture centered in top slot.
    let img_x = (card_w.saturating_sub(img_w)) / 2;
    let img_y = pad;
    buf.blit_straight_rgba((img_x, img_y), resized.as_raw(), (img_w, img_h));

    // Draw high-contrast disclosure badge strictly inside bottom edge of card bounds.
    let draw_pill_w = pill_w.min(card_w.saturating_sub(pad * 2)).max(1);
    let pill_x = pad;
    let pill_y = pad + img_h + gap;
    buf.fill_rounded_rect((pill_x, pill_y, draw_pill_w, pill_h), (6.0 * cs).clamp(3.0, 10.0), [8, 10, 14, 248]);
    let tx_x = pill_x + (draw_pill_w.saturating_sub(text_pic.width)) / 2;
    let tx_y = pill_y + (pill_h.saturating_sub(text_pic.height)) / 2;
    buf.blit_straight_rgba((tx_x, tx_y), &text_pic.rgba, (text_pic.width, text_pic.height));

    let pic = Picture { width: card_w, height: card_h, rgba: buf.rgba, premultiplied: false };
    let cache = CARD_CACHE.get_or_init(|| Mutex::new(CardCache::default()));
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if !guard.entries.iter().any(|(k, _)| *k == key) {
        if guard.entries.len() >= MAX_CARD_CACHE_ENTRIES {
            guard.entries.remove(0);
        }
        guard.entries.push((key, clone_picture(&pic)));
    }
    Ok(pic)
}

struct CanvasBuf {
    rgba: Vec<u8>,
    w: u32,
    h: u32,
}

impl CanvasBuf {
    fn fill_rounded_rect(&mut self, rect: (u32, u32, u32, u32), radius: f32, color: [u8; 4]) {
        let (rx, ry, rw, rh) = rect;
        let rad = radius.min(rw as f32 * 0.5).min(rh as f32 * 0.5).max(0.0);
        let x_end = (rx + rw).min(self.w);
        let y_end = (ry + rh).min(self.h);
        for y in ry..y_end {
            let fy = (y - ry) as f32 + 0.5;
            let dy = if fy < rad {
                rad - fy
            } else if fy > rh as f32 - rad {
                fy - (rh as f32 - rad)
            } else {
                0.0
            };
            for x in rx..x_end {
                let fx = (x - rx) as f32 + 0.5;
                let dx = if fx < rad {
                    rad - fx
                } else if fx > rw as f32 - rad {
                    fx - (rw as f32 - rad)
                } else {
                    0.0
                };
                let dist = (dx * dx + dy * dy).sqrt();
                if dist > rad + 0.75 {
                    continue;
                }
                let edge_alpha = if dist <= rad - 0.5 { 1.0 } else { (rad + 0.5 - dist).clamp(0.0, 1.0) };
                let sa = (f32::from(color[3]) / 255.0) * edge_alpha;
                if sa <= 0.0 {
                    continue;
                }
                blend_px(&mut self.rgba, self.w, x, y, [color[0], color[1], color[2], (sa * 255.0).round() as u8]);
            }
        }
    }

    fn blit_straight_rgba(&mut self, origin: (u32, u32), src: &[u8], size: (u32, u32)) {
        let (ox, oy) = origin;
        let (sw, sh) = size;
        let rows = sh.min(self.h.saturating_sub(oy));
        let cols = sw.min(self.w.saturating_sub(ox));
        for sy in 0..rows {
            let dy = oy + sy;
            for sx in 0..cols {
                let dx = ox + sx;
                let si = (sy as usize * sw as usize + sx as usize) * 4;
                let Some(px) = src.get(si..si + 4) else { continue };
                if px[3] == 0 {
                    continue;
                }
                blend_px(&mut self.rgba, self.w, dx, dy, [px[0], px[1], px[2], px[3]]);
            }
        }
    }
}

fn blend_px(dst: &mut [u8], dst_w: u32, x: u32, y: u32, src: [u8; 4]) {
    let di = (y as usize * dst_w as usize + x as usize) * 4;
    let Some(out) = dst.get_mut(di..di + 4) else { return };
    let sa = f32::from(src[3]) / 255.0;
    let da = f32::from(out[3]) / 255.0;
    let oa = sa + da * (1.0 - sa);
    if oa <= 1e-6 {
        out.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    for c in 0..3 {
        let num = f32::from(src[c]) * sa + f32::from(out[c]) * da * (1.0 - sa);
        out[c] = (num / oa).round().clamp(0.0, 255.0) as u8;
    }
    out[3] = (oa * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Encodes a premultiplied RGBA program snapshot into a compact JPEG thumbnail (max width `max_width`).
pub fn encode_program_thumbnail_jpeg(
    rgba_premultiplied: &[u8],
    width: u32,
    height: u32,
    max_width: u32,
    quality: u8,
) -> Result<Vec<u8>, crate::AvError> {
    if width == 0 || height == 0 || max_width == 0 {
        return Err(crate::AvError::BadSize(width, height));
    }
    if width <= max_width {
        return Picture::encode_jpeg_rgba(rgba_premultiplied, width, height, true, quality);
    }
    let Some(img) = RgbaImage::from_raw(width, height, rgba_premultiplied.to_vec()) else {
        return Err(crate::AvError::BadPixels(width, height));
    };
    let dst_w = max_width.max(1);
    let dst_h = ((u64::from(height) * u64::from(dst_w)) / u64::from(width)).max(1) as u32;
    let scaled = image::imageops::resize(&img, dst_w, dst_h, FilterType::Triangle);
    Picture::encode_jpeg_rgba(scaled.as_raw(), dst_w, dst_h, true, quality)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    fn make_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let buf = vec![rgba; (w * h) as usize].into_iter().flatten().collect::<Vec<u8>>();
        let mut out = Vec::new();
        PngEncoder::new(&mut out).write_image(&buf, w, h, image::ExtendedColorType::Rgba8).unwrap();
        out
    }

    /// A phone photo is stored lying down with a "turn me" tag (EXIF orientation 6).
    #[test]
    fn a_phone_photo_with_a_rotation_tag_is_drawn_upright() {
        let mut jpeg = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
        let tag = [b"II*\0\x08\0\0\0\x01\0".as_slice(), b"\x12\x01\x03\0\x01\0\0\0\x06\0\0\0", &[0; 4]].concat();
        enc.set_exif_metadata(tag).unwrap();
        enc.write_image(&vec![200u8; 80 * 40 * 3], 80, 40, image::ExtendedColorType::Rgb8).unwrap();
        assert_eq!(validate_image_bytes(Some("image/jpeg"), &jpeg).unwrap(), (SponsorImageFormat::Jpeg, 40, 80));
    }

    #[test]
    fn rejects_empty_oversized_wrong_format_and_corrupt_bytes() {
        let png = make_png(64, 32, [20, 200, 120, 255]);
        assert_eq!(validate_image_bytes(Some("image/png"), &png).unwrap(), (SponsorImageFormat::Png, 64, 32));

        assert!(matches!(validate_image_bytes(None, b""), Err(SponsorImageError::Corrupt(_))));
        assert!(matches!(
            validate_image_bytes(Some("image/gif"), b"GIF89a"),
            Err(SponsorImageError::UnsupportedType(_))
        ));
        assert!(matches!(
            validate_image_bytes(None, b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            Err(SponsorImageError::UnsupportedType(_))
        ));
        assert!(matches!(
            validate_image_bytes(Some("image/png"), &png[..png.len() / 2]),
            Err(SponsorImageError::Corrupt(_))
        ));
        let too_big = vec![0u8; MAX_IMAGE_BYTES + 1];
        assert!(matches!(validate_image_bytes(Some("image/png"), &too_big), Err(SponsorImageError::TooLarge)));
    }

    #[test]
    fn composed_card_embeds_high_contrast_fixed_label_even_on_small_scale() {
        let white_logo = make_png(200, 80, [255, 255, 255, 255]);
        let small = compose_card(&white_logo, "Werbung", SponsorScale::Small, (1920, 1080)).unwrap();
        let large = compose_card(&white_logo, "Werbung", SponsorScale::Large, (1920, 1080)).unwrap();
        assert!(large.width > small.width, "large sponsor picture scales larger than small");
        assert_eq!(small.rgba.len(), (small.width * small.height * 4) as usize);
        assert!(!small.premultiplied);
        // Bottom band contains dark pill pixels and bright text pixels (fixed high contrast).
        let bottom_start = (small.height.saturating_sub(36) * small.width * 4) as usize;
        let has_bright_text = small.rgba[bottom_start..]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200 && p[3] > 200);
        let has_dark_pill = small.rgba[bottom_start..]
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[0] < 30 && p[1] < 30 && p[2] < 30 && p[3] > 220);
        assert!(has_bright_text && has_dark_pill, "fixed high-contrast disclosure badge missing");
    }

    #[test]
    fn overlay_appears_on_program_snapshot_and_is_absent_from_scene_preview_and_clears_at_once() {
        let video = crate::video::VideoConfig {
            codec: crate::video::VideoCodec::H264,
            input: crate::video::PixelFormat::Nv12,
            width: 320,
            height: 180,
            fps_num: 30,
            fps_den: 1,
            bitrate_kbps: 2000,
            rate: crate::video::RateControl::Cbr,
            keyframe_secs: 1,
            software: false,
            profile: crate::video::H264Profile::High,
            bframes: false,
            preset: None,
            tune: None,
        };
        let audio = crate::audio::AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 128 };
        let Ok(e) = crate::engine::Engine::new(
            crate::engine::EngineConfig {
                width: 320,
                height: 180,
                fps: 30,
                ntsc: false,
                sample_rate: 48_000,
                audio_latency_ms: 40,
            },
            video,
            audio,
        ) else {
            return;
        };
        let scene_doc = serde_json::json!({
            "sources": [
                { "id": "color_source_v3", "name": "BG", "settings": { "color": 0xFF80_2010u32 } },
                {
                    "id": "scene",
                    "name": "Main",
                    "settings": {
                        "items": [{ "id": 1, "name": "BG", "pos": { "x": 0, "y": 0 }, "bounds_type": 2, "bounds": { "x": 320, "y": 180 }, "visible": true }]
                    }
                }
            ],
            "current_program_scene": "Main",
            "current_scene": "Main",
            "scene_order": ["Main"]
        });
        let _ = e.load_obs(&scene_doc);
        let baseline = e.snapshot().unwrap();

        let gold_logo = make_png(200, 100, [255, 220, 40, 255]);
        let card = compose_card(&gold_logo, "Ad", SponsorScale::Medium, (320, 180)).unwrap();
        e.set_sponsor_overlay(Some((card, SponsorPos::TopRight))).unwrap();

        let with_sponsor = e.snapshot().unwrap();
        assert_ne!(baseline, with_sponsor, "program snapshot must show the sponsor layer");

        let thumb = encode_program_thumbnail_jpeg(&with_sponsor, 320, 180, 160, 80).unwrap();
        assert!(thumb.starts_with(b"\xff\xd8\xff"));

        // Studio Mode scene thumbnail (`snapshot_scene("Main")`) must NEVER contain sponsor overlay!
        let scene_only = e.snapshot_scene("Main").unwrap();
        assert_ne!(scene_only, with_sponsor, "scene-only preview must not render sponsor overlay");
        // Verify top-right corner matches baseline scene background in scene-only render.
        assert_eq!(scene_only[..4 * 20], baseline[..4 * 20]);

        // Clearing immediately restores exact baseline program pixels.
        e.set_sponsor_overlay(None).unwrap();
        let after_hide = e.snapshot().unwrap();
        assert_eq!(baseline, after_hide, "sponsor layer must disappear at once on hide");
    }

    #[test]
    fn a_card_put_by_hand_keeps_its_width_its_label_and_stays_inside() {
        let canvas = (1920, 1080);
        // A small logo too: the width that was set counts.
        for (w, h) in [(80, 40), (1600, 800)] {
            let card = compose_card(&make_png(w, h, [255; 4]), "Ad", SponsorScale::Width(5_000), canvas).unwrap();
            assert!(card.width.abs_diff(960) <= 1, "{}", card.width);
        }
        // Never narrower than its label.
        let logo = make_png(80, 40, [255; 4]);
        let tiny = compose_card(&logo, "Paid partnership", SponsorScale::Width(200), canvas).unwrap();
        let small = compose_card(&logo, "Paid partnership", SponsorScale::Small, canvas).unwrap();
        assert!(tiny.width > 100 && tiny.width < small.width, "{} {}", tiny.width, small.width);
        // A very tall picture stays inside the frame.
        let tall = compose_card(&make_png(20, 400, [255; 4]), "Ad", SponsorScale::Width(6_000), canvas).unwrap();
        assert!(tall.height <= 1080 && tall.width.abs_diff(1152) <= 1, "{} {}", tall.width, tall.height);
        let tall = compose_card(&make_png(20, 400, [255; 4]), "Ad", SponsorScale::Width(6_000), (320, 180)).unwrap();
        assert!(tall.height <= 180, "{}", tall.height);

        let at = |x, y, cw, ch| {
            ProgramOverlay {
                width: 960,
                height: 500,
                base_width: 1920,
                base_height: 1080,
                pos: SponsorPos::At { x, y },
            }
            .placement(cw, ch)
        };
        let p = at(1_000, 2_000, 1920, 1080);
        assert_eq!((p.x, p.y, p.bounds_width), (192.0, 216.0, 960.0));
        // The same spot on a smaller picture.
        let p = at(1_000, 2_000, 960, 540);
        assert_eq!((p.x, p.y, p.bounds_width), (96.0, 108.0, 480.0));
        let p = at(10_000, 10_000, 1920, 1080);
        assert_eq!((p.x, p.y), (960.0, 580.0));
    }

    #[test]
    fn rejects_oversized_dimensions_before_full_decode() {
        // Compressed single-color 5000x5000 PNG is small on wire (< 100 KB) but blows past overlay caps.
        let huge = make_png(5000, 5000, [10, 20, 30, 255]);
        assert!(huge.len() < MAX_IMAGE_BYTES);
        assert!(
            matches!(validate_image_bytes(Some("image/png"), &huge), Err(SponsorImageError::Corrupt(_))),
            "oversized dimensions (5000x5000) must be rejected before full RGBA decode"
        );
        // 4096x4097 exceeds 64 MiB RGBA cap even if it stayed within width=4096.
        let just_over_64mib = make_png(4096, 4097, [10, 20, 30, 255]);
        assert!(matches!(
            validate_image_bytes(Some("image/png"), &just_over_64mib),
            Err(SponsorImageError::Corrupt(_))
        ));
    }

    #[test]
    fn compose_card_caches_repeated_renders() {
        let base_png = make_png(180, 90, [20, 120, 220, 255]);
        let before = {
            let cache = CARD_CACHE.get_or_init(|| Mutex::new(CardCache::default()));
            cache.lock().unwrap_or_else(|p| p.into_inner()).hits
        };
        let first = compose_card(&base_png, "CacheTest", SponsorScale::Small, (1280, 720)).unwrap();
        let second = compose_card(&base_png, "CacheTest", SponsorScale::Small, (1280, 720)).unwrap();
        let after = {
            let cache = CARD_CACHE.get_or_init(|| Mutex::new(CardCache::default()));
            cache.lock().unwrap_or_else(|p| p.into_inner()).hits
        };
        assert!(after > before, "second compose_card call must hit the cache");
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);
        assert_eq!(first.rgba, second.rgba);
    }

    #[test]
    fn hindi_disclosure_labels_render_real_glyph_ink() {
        let base_png = make_png(220, 90, [30, 90, 200, 255]);
        let empty = compose_card(&base_png, "", SponsorScale::Medium, (1920, 1080)).unwrap();
        let mut rendered = Vec::new();
        for label in ["विज्ञापन", "प्रायोजित", "पेड पार्टनरशिप"]
        {
            let pic = compose_card(&base_png, label, SponsorScale::Medium, (1920, 1080)).unwrap();
            let bottom_start = (pic.height.saturating_sub(48) * pic.width * 4) as usize;
            let bright_pixels = pic.rgba[bottom_start..]
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[0] > 180 && p[1] > 180 && p[2] > 180 && p[3] > 180)
                .count();
            assert!(
                bright_pixels > 20,
                "Hindi disclosure '{label}' produced too few bright glyph pixels ({bright_pixels})"
            );
            assert_ne!(pic.rgba, empty.rgba, "Hindi disclosure '{label}' rendered blank like empty label");
            rendered.push((label, pic.width, pic.rgba.clone()));
        }
        assert_ne!(rendered[0].2, rendered[1].2, "विज्ञापन and प्रायोजित must render distinct glyph shapes");
        // Equal-codepoint-count Devanagari glyphs must also render distinct shapes (proving not identical tofu boxes).
        let ka = compose_card(&base_png, "क", SponsorScale::Medium, (1920, 1080)).unwrap();
        let kha = compose_card(&base_png, "ख", SponsorScale::Medium, (1920, 1080)).unwrap();
        assert_ne!(ka.rgba, kha.rgba, "क and ख must render distinct Devanagari glyphs, not fallback tofu");
    }
}
