// Ferrocast's own picture filters (ferrocast-studio's ffi/shaders.rs, which libobs runs), on
// our engine. Each samples the picture before it (raw values: libobs runs these filters in
// gamma space) and returns a straight colour, multiplied by its alpha on the way out as
// libobs's filter blending (source alpha) does. A filter may be bigger than its picture by
// `pad` on every side (a shadow).

struct F {
    size: vec2<f32>,
    out_size: vec2<f32>,
    pad: f32,
    p0: f32,
    p1: f32,
    p2: f32,
    p3: f32,
    p4: f32,
    p5: f32,
    _pad: f32,
    color: vec4<f32>,
    // OBS's own filters (libobs's obs-filters effects) need more.
    q: vec4<f32>,
    r: vec4<f32>,
    m: mat4x4<f32>,
};

@group(0) @binding(0) var<uniform> f: F;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(2) var pick: sampler;
// A second picture (Image Mask/Blend's).
@group(0) @binding(3) var second: texture_2d<f32>;
// A LUT's cube (Apply LUT's).
@group(0) @binding(4) var cube: texture_3d<f32>;
// Optional third texture (downsampled Portrait Bokeh background over full-res foreground).
@group(0) @binding(5) var third: texture_2d<f32>;

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> Out {
    let uv = vec2<f32>(f32(i & 1u), f32(i >> 1u));
    var o: Out;
    o.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv;
    return o;
}

fn premultiplied(c: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(c.rgb * c.a, c.a);
}

fn src_px(uv: vec2<f32>) -> vec2<f32> {
    return uv * f.out_size - vec2<f32>(f.pad, f.pad);
}

// What the picture has here, premultiplied (as every filter's picture is kept): a filter that
// works on colours takes `unpremultiplied` of it; one that only masks or averages keeps it as
// it is. Multiplying by alpha again darkened anything see-through about 3x (18 Nov).
fn src_at(px: vec2<f32>) -> vec4<f32> {
    let uv = px / f.size;
    let inside = step(0.0, uv.x) * step(0.0, uv.y) * step(uv.x, 1.0) * step(uv.y, 1.0);
    return textureSampleLevel(image, pick, uv, 0.0) * inside;
}

fn rbox(px: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let q = abs(px - half_size) - (half_size - vec2<f32>(r, r));
    return length(max(q, vec2<f32>(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// Rounded corners: p0 radius.
@fragment
fn fs_rounded(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let h = f.size * 0.5;
    let d = rbox(p, h, min(f.p0, min(h.x, h.y)));
    return c * saturate(0.5 - d);
}

// Border: p0 width, color, p1 radius.
@fragment
fn fs_border(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let src = src_at(p);
    let h = f.size * 0.5;
    let d = rbox(p, h, min(f.p1, min(h.x, h.y)));
    let shape = saturate(0.5 - d);
    let ba = select(0.0, saturate(d + f.p0 + 0.5) * f.color.a, f.p0 > 0.0);
    let out = vec4<f32>(f.color.rgb * ba + src.rgb * (1.0 - ba), ba + src.a * (1.0 - ba));
    return out * shape;
}

// Shadow and glow: color, p0 blur, p1 x, p2 y.
@fragment
fn fs_shadow(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let q = p - vec2<f32>(f.p1, f.p2);
    var acc = 0.0;
    var total = 0.0;
    for (var n = 0; n < 48; n++) {
        let t = (f32(n) + 0.5) / 48.0;
        let ang = f32(n) * 2.39996323;
        let o = vec2<f32>(cos(ang), sin(ang)) * (sqrt(t) * f.p0);
        let w = 1.0 - t * 0.5;
        acc += src_at(q + o).a * w;
        total += w;
    }
    let sa = acc / total * f.color.a;
    // The picture over its shadow, premultiplied.
    let behind = sa * (1.0 - c.a);
    return vec4<f32>(c.rgb + f.color.rgb * behind, c.a + behind);
}

// A wide shadow is made at a smaller size, as a wide blur is (`fs_blur_area`). Its three steps:
//
// 1. `fs_shadow_half`: the picture's see-through-ness, grown by `pad` on every side and made half
//    its size, each pixel the even mean of the four it covers. p0, p1: the grown picture's size;
//    p2: `pad`. (The target is half of p0, p1; its uv covers all of it.)
// 2. `fs_shadow_blur`: that blurred, as `fs_shadow` does it (48 samples, nearer ones weighed
//    more), p0 the radius in its own pixels. Its picture is the one before (`size` = `out_size`).
// 3. `fs_shadow_over`: the crisp picture over its shadow, as `fs_shadow` ends: color, p1 x, p2 y
//    (the shadow is the blurred one moved by them, in full-size pixels); `second` is step 2's.
@fragment
fn fs_shadow_half(i: Out) -> @location(0) vec4<f32> {
    let p = i.uv * vec2<f32>(f.p0, f.p1) - vec2<f32>(f.p2, f.p2);
    var a = 0.0;
    a += src_at(p + vec2<f32>(-0.5, -0.5)).a;
    a += src_at(p + vec2<f32>(0.5, -0.5)).a;
    a += src_at(p + vec2<f32>(-0.5, 0.5)).a;
    a += src_at(p + vec2<f32>(0.5, 0.5)).a;
    return vec4<f32>(0.0, 0.0, 0.0, a * 0.25);
}

@fragment
fn fs_shadow_blur(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    var acc = 0.0;
    var total = 0.0;
    for (var n = 0; n < 48; n++) {
        let t = (f32(n) + 0.5) / 48.0;
        let ang = f32(n) * 2.39996323;
        let o = vec2<f32>(cos(ang), sin(ang)) * (sqrt(t) * f.p0);
        let w = 1.0 - t * 0.5;
        acc += src_at(p + o).a * w;
        total += w;
    }
    return vec4<f32>(0.0, 0.0, 0.0, acc / total);
}

@fragment
fn fs_shadow_over(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    // Where the shadow's own picture is, in the grown picture's uv.
    let uv = (i.uv * f.out_size - vec2<f32>(f.p1, f.p2)) / f.out_size;
    let inside = step(0.0, uv.x) * step(0.0, uv.y) * step(uv.x, 1.0) * step(uv.y, 1.0);
    let sa = textureSampleLevel(second, pick, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).a * inside * f.color.a;
    let behind = sa * (1.0 - c.a);
    return vec4<f32>(c.rgb + f.color.rgb * behind, c.a + behind);
}

fn sd_hexagon(p_in: vec2<f32>) -> f32 {
    var p = abs(p_in);
    let k = vec2<f32>(-0.866025404, 0.5);
    p -= 2.0 * min(dot(k, p), 0.0) * k;
    p -= vec2<f32>(clamp(p.x, -0.577350269, 0.577350269), 1.0);
    return length(p) * sign(p.y);
}

fn sd_star(p_in: vec2<f32>) -> f32 {
    let k1 = vec2<f32>(0.809016994375, -0.587785252292);
    let k2 = vec2<f32>(-k1.x, k1.y);
    var p = p_in;
    p.x = abs(p.x);
    p -= 2.0 * max(dot(k1, p), 0.0) * k1;
    p -= 2.0 * max(dot(k2, p), 0.0) * k2;
    p.x = abs(p.x);
    p.y -= 1.0;
    let ba = 0.45 * vec2<f32>(-k1.y, k1.x) - vec2<f32>(0.0, 1.0);
    let h = clamp(dot(p, ba) / dot(ba, ba), 0.0, 1.0);
    return length(p - ba * h) * sign(p.y * ba.x - p.x * ba.y);
}

fn sd_heart(p_in: vec2<f32>) -> f32 {
    var p = p_in;
    p.x = abs(p.x);
    if p.y + p.x > 1.0 {
        let a = p - vec2<f32>(0.25, 0.75);
        return sqrt(dot(a, a)) - 0.353553391;
    }
    let b = p - vec2<f32>(0.0, 1.0);
    let m = p - 0.5 * max(p.x + p.y, 0.0);
    return sqrt(min(dot(b, b), dot(m, m))) * sign(p.x - p.y);
}

// Shape: p0 shape, p1 feather, p2 stretch.
@fragment
fn fs_shape(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let h = f.size * 0.5;
    var r = vec2<f32>(min(h.x, h.y), min(h.x, h.y));
    if f.p2 > 0.5 {
        r = h;
    }
    let n = (p - h) / r;
    let s = min(r.x, r.y);
    var d: f32;
    if f.p0 < 0.5 {
        d = length(n) - 1.0;
    } else if f.p0 < 1.5 {
        d = sd_hexagon(n * 1.1547) / 1.1547;
    } else if f.p0 < 2.5 {
        d = (abs(n.x) + abs(n.y) - 1.0) * 0.707106781;
    } else if f.p0 < 3.5 {
        d = sd_star(vec2<f32>(n.x, -n.y) * 1.1);
    } else {
        d = sd_heart(vec2<f32>(n.x * 0.6, (1.0 - n.y) * 0.55)) / 0.58;
    }
    let edge = max(f.p1, 1.0);
    return c * saturate(0.5 - d * s / edge);
}

// Blur or pixelate an area: p0 mode, p1 strength, p2..p5 area x, y, w, h (percent).
@fragment
fn fs_blur_area(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let lo = vec2<f32>(f.p2, f.p3) * 0.01 * f.size;
    let hi = lo + vec2<f32>(f.p4, f.p5) * 0.01 * f.size;
    let inside = step(lo.x, p.x) * step(lo.y, p.y) * step(p.x, hi.x) * step(p.y, hi.y);
    if inside < 0.5 {
        return c;
    }
    if f.p0 > 0.5 {
        let block = max(f.p1, 1.0);
        let max_p = max(f.size - 1.0, vec2<f32>(0.0, 0.0));
        return src_at(clamp((floor(p / block) + 0.5) * block, vec2<f32>(0.0, 0.0), max_p));
    }
    var acc = vec4<f32>(0.0);
    for (var n = 0; n < 64; n++) {
        let t = (f32(n) + 0.5) / 64.0;
        let ang = f32(n) * 2.39996323;
        acc += src_at(clamp(p + vec2<f32>(cos(ang), sin(ang)) * (sqrt(t) * f.p1), vec2<f32>(0.0, 0.0), f.size - 1.0));
    }
    // Averaged premultiplied: see-through edges blur without dark fringes.
    return acc / 64.0;
}

// A picture at half its size: each pixel the even mean of the four it covers.
@fragment
fn fs_half(i: Out) -> @location(0) vec4<f32> {
    return textureSampleLevel(image, pick, clamp(i.uv, 0.5 / f.size, 1.0 - 0.5 / f.size), 0.0);
}

// The area blurred at a smaller size (`second`), over the picture: p2..p5 as fs_blur_area.
@fragment
fn fs_blur_over(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let lo = vec2<f32>(f.p2, f.p3) * 0.01 * f.size;
    let hi = lo + vec2<f32>(f.p4, f.p5) * 0.01 * f.size;
    let inside = step(lo.x, p.x) * step(lo.y, p.y) * step(p.x, hi.x) * step(p.y, hi.y);
    if inside < 0.5 {
        return c;
    }
    let px = 0.5 / vec2<f32>(textureDimensions(second));
    return textureSampleLevel(second, pick, clamp(p / f.size, px, 1.0 - px), 0.0);
}

// Colour look: p0 look, p1 strength (percent).
@fragment
fn fs_look(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = unpremultiplied(src_at(p));
    // The looks are made for sRGB values: in linear light (p2), worked on as sRGB and back.
    var x = c.rgb;
    if f.p2 > 0.5 {
        x = srgb_nonlinear3(saturate(x));
    }
    let l = dot(x, vec3<f32>(0.2126, 0.7152, 0.0722));
    let ll = vec3<f32>(l, l, l);
    var g = x;
    if f.p0 < 0.5 {
        g = x * vec3<f32>(1.08, 1.0, 0.86);
    } else if f.p0 < 1.5 {
        g = x * vec3<f32>(0.88, 1.0, 1.1);
    } else if f.p0 < 2.5 {
        g = mix(ll, x, 1.15) + (l - 0.5) * vec3<f32>(0.16, 0.02, -0.16);
    } else if f.p0 < 3.5 {
        g = ll;
    } else if f.p0 < 4.5 {
        g = vec3<f32>(dot(x, vec3<f32>(0.393, 0.769, 0.189)), dot(x, vec3<f32>(0.349, 0.686, 0.168)), dot(x, vec3<f32>(0.272, 0.534, 0.131)));
        g = g * 0.82 + 0.08;
    } else if f.p0 < 5.5 {
        g = (x - 0.5) * 1.2 + 0.5;
        g = mix(ll, g, 1.3);
    } else {
        g = mix(ll, x, 0.8) * 0.85 + 0.1;
    }
    var out = mix(x, saturate(g), f.p1 * 0.01);
    if f.p2 > 0.5 {
        out = srgb_linear3(out);
    }
    return premultiplied(vec4<f32>(out, c.a));
}

// ---- OBS's own filters (plugins/obs-filters/data), run in linear light like their v2 kinds ----

fn nonlinear(u: f32) -> f32 {
    if u <= 0.0031308 {
        return 12.92 * u;
    }
    return 1.055 * pow(u, 1.0 / 2.4) - 0.055;
}

fn nonlinear3(c: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(nonlinear(c.r), nonlinear(c.g), nonlinear(c.b));
}

const CB: vec4<f32> = vec4<f32>(-0.100644, -0.338572, 0.439216, 0.501961);
const CR: vec4<f32> = vec4<f32>(0.439216, -0.398942, -0.040274, 0.501961);

fn chroma_dist(rgb: vec3<f32>) -> f32 {
    let cb = dot(rgb, CB.xyz) + CB.w;
    let cr = dot(rgb, CR.xyz) + CR.w;
    return distance(f.q.xy, vec2<f32>(cb, cr));
}

fn sample_nl(uv: vec2<f32>) -> vec3<f32> {
    return nonlinear3(unpremultiplied(textureSampleLevel(image, pick, uv, 0.0)).rgb);
}

// chroma_key_filter_v2.effect: q.xy key (Cb, Cr), q.zw pixel size; r similarity, smoothness,
// spill, opacity; p0 contrast, p1 brightness, p2 gamma.
@fragment
fn fs_chroma_key(i: Out) -> @location(0) vec4<f32> {
    var rgba = textureSampleLevel(image, pick, i.uv, 0.0);
    if rgba.a > 0.0 {
        rgba = vec4<f32>(rgba.rgb / rgba.a, rgba.a);
    } else {
        rgba = vec4<f32>(0.0, 0.0, 0.0, rgba.a);
    }
    let ps = f.q.zw;
    let hps = ps / 2.0;
    let p0 = vec2<f32>(ps.x, hps.y);
    let p1 = vec2<f32>(hps.x, -ps.y);
    var d = chroma_dist(sample_nl(i.uv - p0));
    d += chroma_dist(sample_nl(i.uv + p0));
    d += chroma_dist(sample_nl(i.uv - p1));
    d += chroma_dist(sample_nl(i.uv + p1));
    d *= 2.0;
    d += chroma_dist(nonlinear3(rgba.rgb));
    d /= 9.0;
    let base = d - f.r.x;
    let full = pow(saturate(base / max(f.r.y, 0.0001)), 1.5);
    let spill = pow(saturate(base / max(f.r.z, 0.0001)), 1.5);
    rgba.a *= f.r.w;
    rgba.a *= full;
    let desat = dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgba = vec4<f32>(mix(vec3<f32>(desat), rgba.rgb, spill), rgba.a);
    rgba = vec4<f32>(pow(max(rgba.rgb, vec3<f32>(0.0)), vec3<f32>(f.p2)) * f.p0 + f.p1, rgba.a);
    return vec4<f32>(rgba.rgb * rgba.a, rgba.a);
}

// color_correction_filter.effect: p0 gamma, m the final colour matrix (libobs's rows).
@fragment
fn fs_color_correction(i: Out) -> @location(0) vec4<f32> {
    var c = textureSampleLevel(image, pick, i.uv, 0.0);
    if c.a > 0.0 {
        c = vec4<f32>(c.rgb / c.a, c.a);
    } else {
        c = vec4<f32>(0.0, 0.0, 0.0, c.a);
    }
    c = vec4<f32>(pow(max(c.rgb, vec3<f32>(0.0)), vec3<f32>(f.p0)), c.a);
    c = f.m * c;
    return vec4<f32>(c.rgb * c.a, c.a);
}

fn unpremultiplied(c: vec4<f32>) -> vec4<f32> {
    if c.a > 0.0 {
        return vec4<f32>(c.rgb / c.a, c.a);
    }
    return vec4<f32>(0.0, 0.0, 0.0, c.a);
}

// color_key_filter_v2.effect: q.rgb the key (as stored, non-linear); r similarity, smoothness,
// opacity; p0 contrast, p1 brightness, p2 gamma.
@fragment
fn fs_color_key(i: Out) -> @location(0) vec4<f32> {
    var rgba = unpremultiplied(textureSampleLevel(image, pick, i.uv, 0.0));
    rgba.a *= f.r.z;
    let dist = distance(f.q.rgb, nonlinear3(rgba.rgb));
    rgba.a *= saturate(max(dist - f.r.x, 0.0) / max(f.r.y, 0.0001));
    rgba = vec4<f32>(pow(max(rgba.rgb, vec3<f32>(0.0)), vec3<f32>(f.p2)) * f.p0 + f.p1, rgba.a);
    return vec4<f32>(rgba.rgb * rgba.a, rgba.a);
}

// luma_key_filter_v2.effect: r max, min, max smoothness, min smoothness.
@fragment
fn fs_luma_key(i: Out) -> @location(0) vec4<f32> {
    var rgba = unpremultiplied(textureSampleLevel(image, pick, i.uv, 0.0));
    let l = dot(rgba.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    // A softness of 0 is a hard edge (smoothstep with equal edges is undefined: on Metal it
    // keyed out pure black at OBS's defaults).
    var lo = step(f.r.y, l);
    if f.r.w > 0.0 {
        lo = smoothstep(f.r.y, f.r.y + f.r.w, l);
    }
    var hi = step(l, f.r.x);
    if f.r.z > 0.0 {
        hi = 1.0 - smoothstep(f.r.x - f.r.z, f.r.x, l);
    }
    rgba.a *= lo * hi;
    return vec4<f32>(rgba.rgb * rgba.a, rgba.a);
}

// sharpness.effect: p0 sharpness; the picture's own pixel size.
@fragment
fn fs_sharpen(i: Out) -> @location(0) vec4<f32> {
    let d = 1.0 / f.size;
    let at = i.uv;
    let e_raw = textureSampleLevel(image, pick, at, 0.0);
    if e_raw.a <= 0.0 {
        return e_raw;
    }
    let a = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(-d.x, -d.y), 0.0)).rgb;
    let b = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(0.0, -d.y), 0.0)).rgb;
    let c = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(d.x, -d.y), 0.0)).rgb;
    let dd = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(-d.x, 0.0), 0.0)).rgb;
    let e = e_raw.rgb / e_raw.a;
    let ff = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(d.x, 0.0), 0.0)).rgb;
    let g = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(-d.x, d.y), 0.0)).rgb;
    let h = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(0.0, d.y), 0.0)).rgb;
    let ii = unpremultiplied(textureSampleLevel(image, pick, at + vec2<f32>(d.x, d.y), 0.0)).rgb;
    let color = 8.0 * e - a - b - c - dd - ff - g - h - ii;
    let edge = (distance(e, ff) != 0.0 && distance(e, dd) != 0.0) || (distance(e, b) != 0.0 && distance(e, h) != 0.0);
    if edge {
        let out_rgb = saturate(e + color * f.p0);
        return vec4<f32>(out_rgb * e_raw.a, e_raw.a);
    }
    return e_raw;
}

// crop_filter.effect: the output's pixels from the picture's, moved by the left and top crop
// (p0, p1); outside the picture is transparent (its sampler's border).
@fragment
fn fs_crop(i: Out) -> @location(0) vec4<f32> {
    return src_at(i.uv * f.out_size + vec2<f32>(f.p0, f.p1));
}

// mask_*_filter.effect and blend_*_filter.effect (mask-filter.c): p0 which (0 alpha mask,
// 1 colour mask, 2 multiply, 3 add, 4 subtract); color the tint; q the picture's mapping
// (multiplier, offset).
@fragment
fn fs_mask(i: Out) -> @location(0) vec4<f32> {
    var rgba = unpremultiplied(textureSampleLevel(image, pick, i.uv, 0.0)) * f.color;
    let t = textureSampleLevel(second, pick, i.uv * f.q.xy + f.q.zw, 0.0);
    let k = u32(f.p0 + 0.5);
    if k == 0u {
        rgba.a *= t.a;
    } else if k == 1u {
        rgba.a *= (t.r + t.g + t.b) / 3.0;
    } else if k == 2u {
        rgba = vec4<f32>(saturate(rgba.rgb * t.rgb), rgba.a);
    } else if k == 3u {
        rgba = vec4<f32>(saturate(rgba.rgb + t.rgb), rgba.a);
    } else {
        rgba = vec4<f32>(saturate(rgba.rgb - t.rgb), rgba.a);
    }
    return vec4<f32>(rgba.rgb * rgba.a, rgba.a);
}

// Remove background (ffi/cutout.rs's shader): `second` is the person mask (red), stretched over
// the picture; p0 mode (0 remove, 1 blur + composite, 2 blur background only), p1 soft edge
// (0 to 0.4), p2 blur radius (pixels).
@fragment
fn fs_cutout(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let m = textureSampleLevel(second, pick, p / f.size, 0.0).r;
    let e = max(f.p1, 0.01);
    let k = smoothstep(0.5 - e, 0.5 + e, m);
    if f.p0 < 0.5 {
        return c * k;
    }
    // Blur behind the person: the background's own pixels only, softly with optical bokeh
    // weighting (smooth aperture disc roll-off + gentle bright-highlight boost for speculars).
    var acc = vec4<f32>(0.0);
    var weight = 0.0;
    for (var n = 0; n < 48; n++) {
        let t = (f32(n) + 0.5) / 48.0;
        let ang = f32(n) * 2.39996323;
        let q = clamp(p + vec2<f32>(cos(ang), sin(ang)) * (sqrt(t) * f.p2), vec2<f32>(0.0, 0.0), f.size - 1.0);
        let m_q = textureSampleLevel(second, pick, q / f.size, 0.0).r;
        let bg_w = select(1.0 - smoothstep(0.15, 0.5 + e, m_q), step(0.01, src_at(q).a), f.p0 > 1.5);
        let s = src_at(q);
        let disc_w = mix(1.0, 0.35, smoothstep(0.65, 1.0, t));
        let luma = dot(s.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        let hl = smoothstep(0.55, 0.95, luma);
        let bokeh_w = 1.0 + 1.8 * hl * hl;
        let w = bg_w * disc_w * bokeh_w;
        acc += s * w;
        weight += w;
    }
    var back = c;
    if weight > 0.001 {
        back = acc / weight;
    }
    if f.p0 > 1.5 {
        return back;
    }
    return mix(back, c, k);
}

// Background-masked 2x2 downsample for wide Portrait Bokeh:
// - p0 < 0.5 (first reduction): weights each texel by full-res mask `second` so bright foreground
//   silhouettes never bleed into coarse mips, outputting alpha=1 on valid background and 0 on pure foreground.
// - p0 >= 0.5 (later reductions): averages only valid background texels (`s.a > 0.01`), preserving
//   background coverage even across narrow alternating foreground/background regions.
@fragment
fn fs_cutout_half(i: Out) -> @location(0) vec4<f32> {
    let e = max(f.p1, 0.01);
    let d = vec2<f32>(0.5, 0.5) / f.size;
    let offsets = array<vec2<f32>, 4>(
        vec2<f32>(-d.x, -d.y),
        vec2<f32>(d.x, -d.y),
        vec2<f32>(-d.x, d.y),
        vec2<f32>(d.x, d.y),
    );
    var acc = vec4<f32>(0.0);
    for (var n = 0; n < 4; n++) {
        let uv = clamp(i.uv + offsets[n], vec2<f32>(0.0), vec2<f32>(1.0));
        let s = textureSampleLevel(image, pick, uv, 0.0);
        var bg_w: f32;
        if f.p0 < 0.5 {
            let m = textureSampleLevel(second, pick, uv, 0.0).r;
            bg_w = 1.0 - smoothstep(0.15, 0.5 + e, m);
        } else {
            bg_w = step(0.01, s.a);
        }
        acc += s * bg_w;
    }
    // `s` is premultiplied `(rgb * a, a)` on pass 0 and `(rgb, 1.0)` on later passes, so
    // `acc.a` equals the alpha-weighted background sum: transparent shape/rounded-corner
    // pixels (`s.a == 0`) never manufacture opaque black or darken the blurred edge.
    if acc.a > 0.001 {
        return vec4<f32>(acc.rgb / acc.a, 1.0);
    }
    return vec4<f32>(0.0);
}

// Conservative max-pooled 2x2 mask downsample kept registered for pipeline table stability.
@fragment
fn fs_mask_half(i: Out) -> @location(0) vec4<f32> {
    let d = vec2<f32>(0.5, 0.5) / f.size;
    let m0 = textureSampleLevel(image, pick, clamp(i.uv + vec2<f32>(-d.x, -d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).r;
    let m1 = textureSampleLevel(image, pick, clamp(i.uv + vec2<f32>(d.x, -d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).r;
    let m2 = textureSampleLevel(image, pick, clamp(i.uv + vec2<f32>(-d.x, d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).r;
    let m3 = textureSampleLevel(image, pick, clamp(i.uv + vec2<f32>(d.x, d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0).r;
    let m = max(max(m0, m1), max(m2, m3));
    return vec4<f32>(m, m, m, 1.0);
}

// Full-res composite of crisp foreground `image` over reduced-res bokeh background `third`
// guided by full-res person mask `second`. Any foreground-occluded alpha gap in `third` falls
// back to `c` so interior mask confidence dips stay 100% opaque with zero dark holes.
@fragment
fn fs_cutout_over(i: Out) -> @location(0) vec4<f32> {
    let p = src_px(i.uv);
    let c = src_at(p);
    let uv = p / f.size;
    let m = textureSampleLevel(second, pick, uv, 0.0).r;
    let e = max(f.p1, 0.01);
    let k = smoothstep(0.5 - e, 0.5 + e, m);
    let raw_back = textureSampleLevel(third, pick, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
    let back = raw_back * c.a + c * saturate(1.0 - raw_back.a);
    return mix(back, c, k);
}

// Auto-frame ("Center Stage"): crops and zooms bilinearly into normalized `q = [x, y, w, h]`
// (top-left origin, clamped in [0, 1]), preserving premultiplied alpha.
@fragment
fn fs_auto_frame(i: Out) -> @location(0) vec4<f32> {
    let rect_pos = clamp(f.q.xy, vec2<f32>(0.0), vec2<f32>(1.0));
    let rect_size = clamp(f.q.zw, vec2<f32>(0.0001), vec2<f32>(1.0) - rect_pos);
    let uv = rect_pos + i.uv * rect_size;
    return src_at(uv * f.size);
}

fn srgb_nonlinear(u: f32) -> f32 {
    if u <= 0.0031308 {
        return 12.92 * u;
    }
    return 1.055 * pow(u, 1.0 / 2.4) - 0.055;
}

fn srgb_linear(u: f32) -> f32 {
    if u <= 0.04045 {
        return u / 12.92;
    }
    return pow((u + 0.055) / 1.055, 2.4);
}

fn srgb_linear3(v: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(srgb_linear(v.r), srgb_linear(v.g), srgb_linear(v.b));
}

fn srgb_nonlinear3(v: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(srgb_nonlinear(v.r), srgb_nonlinear(v.g), srgb_nonlinear(v.b));
}

// color_grade_filter.effect: p0 which technique (0 Draw1D, 1 Draw3D, 2 DrawAlpha3D,
// 3 DrawAmount3D, 4 DrawDomain3D), p1 the amount; q the scale, r the offset; m's first two
// columns the domain's min and max. Each returns what OBS's does (Draw1D doesn't multiply the
// alpha back in, and neither does Draw3D, which never took it out).
@fragment
fn fs_lut(i: Out) -> @location(0) vec4<f32> {
    var c = textureSampleLevel(image, pick, i.uv, 0.0);
    let k = u32(f.p0 + 0.5);
    let amount = f.p1;
    let lo = f.m[0].xyz;
    let hi = f.m[1].xyz;
    if k == 1u {
        let at = srgb_nonlinear3(c.rgb) * f.q.xyz + f.r.xyz;
        return vec4<f32>(textureSampleLevel(cube, pick, at, 0.0).rgb, c.a);
    }
    c = unpremultiplied(c);
    let nl = srgb_nonlinear3(c.rgb);
    if k == 0u {
        for (var ch = 0u; ch < 3u; ch++) {
            if nl[ch] >= lo[ch] && nl[ch] <= hi[ch] {
                let u = nl[ch] * f.q[ch] + f.r[ch];
                let v = textureSampleLevel(second, pick, vec2<f32>(u, 0.5), 0.0)[ch];
                c[ch] = mix(c[ch], v, amount);
            }
        }
        return vec4<f32>(c.rgb * c.a, c.a);
    }
    let looked = textureSampleLevel(cube, pick, nl * f.q.xyz + f.r.xyz, 0.0).rgb;
    if k == 2u {
        c = vec4<f32>(looked, c.a);
    } else if k == 3u {
        c = vec4<f32>(mix(c.rgb, looked, amount), c.a);
    } else if all(nl >= lo) && all(nl <= hi) {
        c = vec4<f32>(mix(c.rgb, looked, amount), c.a);
    }
    return vec4<f32>(c.rgb * c.a, c.a);
}

// One texel of the picture: wrapped round, or transparent past its edges.
fn texel(p: vec2<i32>, size: vec2<i32>, wrap: bool) -> vec4<f32> {
    if wrap {
        return textureLoad(image, ((p % size) + size) % size, 0);
    }
    if any(p < vec2<i32>(0)) || any(p >= size) {
        return vec4<f32>(0.0);
    }
    return textureLoad(image, p, 0);
}

// scroll-filter.c through crop_filter.effect: the picture at uv × mul + offset (q), filtered
// linearly with a wrapping sampler when looping (p0 1), a transparent border otherwise. Done by
// hand: our sampler clamps.
@fragment
fn fs_scroll(i: Out) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(image));
    let at = (i.uv * f.q.xy + f.q.zw) * vec2<f32>(size) - 0.5;
    let base = floor(at);
    let t = at - base;
    let p = vec2<i32>(base);
    let wrap = f.p0 > 0.5;
    let top = mix(texel(p, size, wrap), texel(p + vec2<i32>(1, 0), size, wrap), t.x);
    let bottom = mix(texel(p + vec2<i32>(0, 1), size, wrap), texel(p + vec2<i32>(1, 1), size, wrap), t.x);
    return mix(top, bottom, t.y);
}

// Ferrocast's Adjust (lib.rs `Effect::Adjust`), on linear light: p0 exposure in stops; p1
// contrast, p2 highlights, p3 shadows, p4 saturation, p5 vibrance, q.x temperature, q.y tint,
// each -1 to 1 with 0 leaving the picture alone.
fn luma709(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}

@fragment
fn fs_adjust(i: Out) -> @location(0) vec4<f32> {
    let px = textureSampleLevel(image, pick, i.uv, 0.0);
    if px.a <= 0.0 {
        return vec4<f32>(0.0);
    }
    var rgb = max(px.rgb / px.a, vec3<f32>(0.0));
    // White balance as gains on linear light, brightness kept: warmer is more red and less
    // blue, a positive tint is magenta (less green).
    let gains = vec3<f32>(1.0 + 0.3 * f.q.x, 1.0 - 0.25 * f.q.y, 1.0 - 0.3 * f.q.x);
    rgb = rgb * gains / max(luma709(gains), 0.001);
    // Exposure: stops, as a camera's.
    rgb = rgb * exp2(f.p0);
    // The rest on a perceptual scale (about what the eye sees as even steps).
    var v = pow(rgb, vec3<f32>(1.0 / 2.2));
    let l0 = luma709(v);
    var l = clamp(l0, 0.0, 1.0);
    // Shadows and highlights: each moves only its own end, smoothly (a positive shadow lifts the
    // dark parts, a negative highlight brings the bright parts back).
    let dark = 1.0 - smoothstep(0.0, 0.6, l);
    let bright = smoothstep(0.4, 1.0, l);
    l = l + f.p3 * 0.35 * dark * (1.0 - l) + f.p2 * 0.35 * bright * select(l, 1.0 - l, f.p2 > 0.0);
    // Contrast: an S-curve round mid-grey (more) or a flatter line (less); never clips.
    let s_curve = l * l * (3.0 - 2.0 * l);
    l = select(mix(0.5, l, 1.0 + 0.75 * f.p1), mix(l, s_curve, f.p1), f.p1 > 0.0);
    l = clamp(l, 0.0, 1.0);
    // The new brightness on the old colour, hue kept; on near-black (camera noise) the ratio is
    // capped and the rest added as grey, so lifting the shadows can't blow noise up into colour.
    let ratio = min(l / max(l0, 0.0001), min(1.0 + 10.0 * l0, 4.0));
    v = v * ratio + vec3<f32>(max(l - l0 * ratio, 0.0));
    // Saturation round each pixel's own grey; vibrance more on dull colours than vivid ones.
    let grey = luma709(v);
    let vivid = clamp(max(v.r, max(v.g, v.b)) - min(v.r, min(v.g, v.b)), 0.0, 1.0);
    let amount = 1.0 + f.p4 + f.p5 * (1.0 - vivid);
    v = mix(vec3<f32>(grey), v, max(amount, 0.0));
    rgb = pow(clamp(v, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(2.2));
    return vec4<f32>(rgb * px.a, px.a);
}
