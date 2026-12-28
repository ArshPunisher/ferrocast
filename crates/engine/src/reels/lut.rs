//! 3D `.cube` LUT parsing and baking for Reels colour grading (REELS.md D5).
//!
//! Every segment colour grade (an optional `.cube` look scaled by `amount` plus `brightness`,
//! `contrast`, `saturation`, and `warmth`) is baked into one 33×33×33 `.cube` table for FFmpeg's
//! `lut3d=interp=trilinear`.
//!
//! # Exact Colour Formulas (copy for browser WebGL2 preview)
//!
//! All operations run on display-referred sRGB-normalized components `(r, g, b)` in `[0.0, 1.0]` in
//! the following exact order:
//!
//! 1. **Look × amount** (`look: Option<CubeLut>`, `amount` in `0.0..=100.0`):
//!    - Let `t = clamp(amount / 100.0, 0.0, 1.0)`.
//!    - If `look` is present and `t > 0.0`:
//!      - Map each channel `c_i` into `look` index coordinates:
//!        `u_i = clamp((c_i - domain_min[i]) / (domain_max[i] - domain_min[i]), 0.0, 1.0) * (N - 1)`.
//!      - Sample `look` by trilinear interpolation over the 8 surrounding lattice entries
//!        (stored in `.cube` order `index = (b * N + g) * N + r`, R fastest, B slowest) -> `l`.
//!      - Blend: `c_i = c_i * (1.0 - t) + l_i * t`.
//! 2. **Brightness** (`brightness` in `-100.0..=100.0`):
//!    - `b_off = (brightness / 100.0) * 0.25`
//!    - `c_i = c_i + b_off`
//! 3. **Contrast** (`contrast` in `-100.0..=100.0`):
//!    - `k = 1.0 + contrast / 100.0` (`0.0` at `-100`, `1.0` at `0`, `2.0` at `+100`)
//!    - `c_i = (c_i - 0.5) * k + 0.5`
//! 4. **Warmth** (`warmth` in `-100.0..=100.0`):
//!    - `w = warmth / 100.0`
//!    - `r = r * (1.0 + 0.20 * w)`
//!    - `g = g * (1.0 + 0.02 * w)`
//!    - `b = b * (1.0 - 0.20 * w)`
//! 5. **Saturation** (`saturation` in `-100.0..=100.0`):
//!    - `s = 1.0 + saturation / 100.0` (`0.0` at `-100`, `1.0` at `0`, `2.0` at `+100`)
//!    - `luma = 0.2126 * r + 0.7152 * g + 0.0722 * b` (BT.709 luminance)
//!    - `c_i = luma + (c_i - luma) * s`
//! 6. **Clamp**:
//!    - `c_i = clamp(c_i, 0.0, 1.0)`

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use super::doc::Colour;
use crate::EngineError;

/// Output cube side length (33³ = 35,937 entries).
pub const BAKED_SIZE: usize = 33;
/// Minimum accepted `.cube` side length.
pub const MIN_CUBE_SIZE: usize = 2;
/// Maximum accepted `.cube` side length (covers 17³, 32³, 33³, 64³, 65³ without OOM).
pub const MAX_CUBE_SIZE: usize = 65;
/// Maximum `.cube` file byte length (4 MiB).
pub const MAX_CUBE_BYTES: usize = 4 * 1024 * 1024;

/// A validated 3D colour lookup table in Adobe `.cube` R-fastest order.
#[derive(Debug, Clone, PartialEq)]
pub struct CubeLut {
    pub size: usize,
    pub domain_min: [f64; 3],
    pub domain_max: [f64; 3],
    /// `size³` RGB entries, indexed `(b * size + g) * size + r`.
    pub entries: Vec<[f64; 3]>,
}

fn bad_cube(msg: impl Into<String>) -> EngineError {
    EngineError::Refused {
        status: 422,
        code: "bad_lut",
        message: msg.into(),
        hint: "Use a valid 3D .cube look file up to 4 MB.".to_string(),
        retry_after: None,
    }
}

fn parse_three_finite(rest: &str) -> Option<[f64; 3]> {
    let mut parts = rest.split_whitespace();
    let a = parts.next()?.parse::<f64>().ok()?;
    let b = parts.next()?.parse::<f64>().ok()?;
    let c = parts.next()?.parse::<f64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if !(a.is_finite() && b.is_finite() && c.is_finite()) {
        return None;
    }
    Some([a, b, c])
}

impl CubeLut {
    /// Parses a `.cube` 3D LUT strictly, enforcing the 4 MB byte limit, cube dimension limits
    /// (`2..=65`), finite numbers, strict domain ordering, and exact `size³` entry count.
    pub fn parse(text: &str) -> Result<Self, EngineError> {
        if text.len() > MAX_CUBE_BYTES {
            return Err(bad_cube("That .cube file is larger than 4 MB."));
        }
        let mut size: Option<usize> = None;
        let mut domain_min: Option<[f64; 3]> = None;
        let mut domain_max: Option<[f64; 3]> = None;
        let mut entries: Vec<[f64; 3]> = Vec::new();
        let mut in_data = false;

        for (line_no, raw_line) in text.lines().enumerate() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("TITLE") {
                if in_data {
                    return Err(bad_cube(format!("Header line after LUT data at line {}.", line_no + 1)));
                }
                let _ = rest;
                continue;
            }
            if line.starts_with("LUT_1D_SIZE") {
                return Err(bad_cube("Only 3D .cube LUTs are supported (found LUT_1D_SIZE)."));
            }
            if let Some(rest) = line.strip_prefix("LUT_3D_SIZE") {
                if in_data {
                    return Err(bad_cube("LUT_3D_SIZE appeared after LUT entries."));
                }
                if size.is_some() {
                    return Err(bad_cube("Duplicate LUT_3D_SIZE in .cube file."));
                }
                let n: usize = rest.trim().parse().map_err(|_| bad_cube("Invalid LUT_3D_SIZE in .cube file."))?;
                if !(MIN_CUBE_SIZE..=MAX_CUBE_SIZE).contains(&n) {
                    return Err(bad_cube(format!(
                        "LUT_3D_SIZE must be between {MIN_CUBE_SIZE} and {MAX_CUBE_SIZE} (got {n})."
                    )));
                }
                size = Some(n);
                entries.reserve(n * n * n);
                continue;
            }
            if let Some(rest) = line.strip_prefix("DOMAIN_MIN") {
                if in_data {
                    return Err(bad_cube("DOMAIN_MIN appeared after LUT entries."));
                }
                if domain_min.is_some() {
                    return Err(bad_cube("Duplicate DOMAIN_MIN in .cube file."));
                }
                let v = parse_three_finite(rest).ok_or_else(|| bad_cube("Invalid DOMAIN_MIN in .cube file."))?;
                domain_min = Some(v);
                continue;
            }
            if let Some(rest) = line.strip_prefix("DOMAIN_MAX") {
                if in_data {
                    return Err(bad_cube("DOMAIN_MAX appeared after LUT entries."));
                }
                if domain_max.is_some() {
                    return Err(bad_cube("Duplicate DOMAIN_MAX in .cube file."));
                }
                let v = parse_three_finite(rest).ok_or_else(|| bad_cube("Invalid DOMAIN_MAX in .cube file."))?;
                domain_max = Some(v);
                continue;
            }
            if let Some(rgb) = parse_three_finite(line) {
                let Some(n) = size else {
                    return Err(bad_cube("LUT data appeared before LUT_3D_SIZE."));
                };
                in_data = true;
                if entries.len() >= n * n * n {
                    return Err(bad_cube("The .cube file has too many entries."));
                }
                if rgb.iter().any(|&v| v.abs() > 100.0) {
                    return Err(bad_cube("A .cube entry is out of range."));
                }
                entries.push(rgb);
            } else {
                return Err(bad_cube(format!("Unrecognized or malformed .cube line {}.", line_no + 1)));
            }
        }

        let size = size.ok_or_else(|| bad_cube("Missing LUT_3D_SIZE in .cube file."))?;
        let domain_min = domain_min.unwrap_or([0.0, 0.0, 0.0]);
        let domain_max = domain_max.unwrap_or([1.0, 1.0, 1.0]);
        for i in 0..3 {
            if domain_min[i] >= domain_max[i] {
                return Err(bad_cube("Invalid .cube domain: DOMAIN_MIN must be less than DOMAIN_MAX."));
            }
        }
        let expected = size * size * size;
        if entries.len() != expected {
            return Err(bad_cube(format!(
                "Expected {expected} entries for LUT_3D_SIZE {size}, got {}.",
                entries.len()
            )));
        }
        Ok(Self { size, domain_min, domain_max, entries })
    }

    /// Reads and parses a `.cube` file strictly from `path` (plain regular file only, <= 4 MB).
    pub fn read_file(path: &Path) -> Result<Self, EngineError> {
        let file = crate::clips::open_plain(path).map_err(|_| bad_cube("That LUT file couldn't be opened safely."))?;
        let len = file.metadata().map_err(|_| bad_cube("That LUT file couldn't be inspected."))?.len();
        if len > MAX_CUBE_BYTES as u64 {
            return Err(bad_cube("That .cube file is larger than 4 MB."));
        }
        let mut bytes = Vec::with_capacity((len as usize).min(MAX_CUBE_BYTES));
        file.take(MAX_CUBE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| bad_cube("Couldn't read that .cube file."))?;
        if bytes.len() > MAX_CUBE_BYTES {
            return Err(bad_cube("That .cube file is larger than 4 MB."));
        }
        let text = String::from_utf8(bytes).map_err(|_| bad_cube("That .cube file is not valid UTF-8 text."))?;
        Self::parse(&text)
    }

    /// Evaluates the 3D LUT at `[r, g, b]` using trilinear interpolation.
    pub fn sample(&self, rgb: [f64; 3]) -> [f64; 3] {
        let n = self.size;
        let max_idx = (n - 1) as f64;
        let mut lo = [0usize; 3];
        let mut hi = [0usize; 3];
        let mut f = [0.0f64; 3];
        for i in 0..3 {
            let span = self.domain_max[i] - self.domain_min[i];
            let norm = ((rgb[i] - self.domain_min[i]) / span).clamp(0.0, 1.0);
            let pos = norm * max_idx;
            let idx0 = (pos.floor() as usize).min(n - 2);
            lo[i] = idx0;
            hi[i] = idx0 + 1;
            f[i] = (pos - idx0 as f64).clamp(0.0, 1.0);
        }
        let at = |r: usize, g: usize, b: usize| self.entries[(b * n + g) * n + r];
        let lerp3 = |a: [f64; 3], b: [f64; 3], t: f64| -> [f64; 3] {
            [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
        };

        let c00 = lerp3(at(lo[0], lo[1], lo[2]), at(hi[0], lo[1], lo[2]), f[0]);
        let c10 = lerp3(at(lo[0], hi[1], lo[2]), at(hi[0], hi[1], lo[2]), f[0]);
        let c01 = lerp3(at(lo[0], lo[1], hi[2]), at(hi[0], lo[1], hi[2]), f[0]);
        let c11 = lerp3(at(lo[0], hi[1], hi[2]), at(hi[0], hi[1], hi[2]), f[0]);

        let c0 = lerp3(c00, c10, f[1]);
        let c1 = lerp3(c01, c11, f[1]);
        lerp3(c0, c1, f[2])
    }
}

/// Returns `true` when `colour` leaves every pixel unchanged (no active look and zero adjustments).
pub fn is_identity(colour: &Colour) -> bool {
    let no_look = colour.look.is_none() || colour.amount.abs() < 1e-6;
    no_look
        && colour.brightness.abs() < 1e-6
        && colour.contrast.abs() < 1e-6
        && colour.saturation.abs() < 1e-6
        && colour.warmth.abs() < 1e-6
}

/// Evaluates `colour` (optional `look` blended by `amount`, followed by brightness, contrast,
/// warmth, saturation, clamped to `[0, 1]`) at one RGB sample.
pub fn eval_colour(rgb: [f64; 3], look: Option<&CubeLut>, colour: &Colour) -> [f64; 3] {
    let [mut r, mut g, mut b] = rgb;

    // 1. Look x amount
    let t = (colour.amount / 100.0).clamp(0.0, 1.0);
    if let Some(lut) = look
        && t > 0.0
    {
        let looked = lut.sample([r, g, b]);
        r = r * (1.0 - t) + looked[0] * t;
        g = g * (1.0 - t) + looked[1] * t;
        b = b * (1.0 - t) + looked[2] * t;
    }

    // 2. Brightness
    let b_off = (colour.brightness / 100.0) * 0.25;
    r += b_off;
    g += b_off;
    b += b_off;

    // 3. Contrast
    let k = 1.0 + (colour.contrast / 100.0);
    r = (r - 0.5) * k + 0.5;
    g = (g - 0.5) * k + 0.5;
    b = (b - 0.5) * k + 0.5;

    // 4. Warmth
    let w = colour.warmth / 100.0;
    r *= 1.0 + 0.20 * w;
    g *= 1.0 + 0.02 * w;
    b *= 1.0 - 0.20 * w;

    // 5. Saturation (BT.709 luminance)
    let s = 1.0 + (colour.saturation / 100.0);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    r = luma + (r - luma) * s;
    g = luma + (g - luma) * s;
    b = luma + (b - luma) * s;

    // 6. Clamp
    [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
}

/// Bakes `look` (optional) and `colour` adjustments into a 33×33×33 `.cube` text.
pub fn bake_cube(look: Option<&CubeLut>, colour: &Colour) -> String {
    let n = BAKED_SIZE;
    let denom = (n - 1) as f64;
    let mut out = String::with_capacity(n * n * n * 28 + 128);
    let _ = writeln!(out, "TITLE \"Ferrocast\"");
    let _ = writeln!(out, "LUT_3D_SIZE {n}");
    let _ = writeln!(out, "DOMAIN_MIN 0.0 0.0 0.0");
    let _ = writeln!(out, "DOMAIN_MAX 1.0 1.0 1.0");

    for b_idx in 0..n {
        let fb = b_idx as f64 / denom;
        for g_idx in 0..n {
            let fg = g_idx as f64 / denom;
            for r_idx in 0..n {
                let fr = r_idx as f64 / denom;
                let [rr, gg, bb] = eval_colour([fr, fg, fb], look, colour);
                let _ = writeln!(out, "{rr:.6} {gg:.6} {bb:.6}");
            }
        }
    }
    out
}
