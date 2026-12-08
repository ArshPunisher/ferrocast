//! Overlay layers (image, text, shape, frame, webcam frame, brand mark, and the 25 Oct motion
//! background, music piece and sound element), the style a
//! widget design gives a live widget, and the small value checks designs share: colours,
//! media references, font names and custom CSS.
//!
//! Every check returns a whole sentence that names the field, because the dashboard shows
//! it as is (API.md §1).

use serde_json::{Map, Value};

/// Longest custom CSS a design or layer may carry.
pub const MAX_CSS: usize = 20_000;
/// Longest text on a text layer.
pub const MAX_LAYER_TEXT: usize = 500;

pub(crate) type Check = Result<(), String>;

/// `#rgb`, `#rrggbb`, `#rrggbbaa` or `transparent`. Nothing that could break out of CSS.
pub fn is_color(s: &str) -> bool {
    if s == "transparent" {
        return true;
    }
    let Some(hex) = s.strip_prefix('#') else { return false };
    matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn color(path: &str, s: &str) -> Check {
    if is_color(s) { Ok(()) } else { Err(format!("{path}: \"{}\" isn't a colour; use #rrggbb.", clip(s))) }
}

/// A media id from the library (letters and digits) or a file bundled with the app
/// (`asset:alerts/coin.png`).
pub fn is_media_ref(s: &str) -> bool {
    if let Some(path) = s.strip_prefix("asset:") {
        return !path.is_empty()
            && path.len() <= 200
            && path.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"/_.-".contains(&b))
            && !path.contains("..")
            && !path.contains("//")
            && !path.starts_with('/');
    }
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(crate) fn media_ref(path: &str, s: &str) -> Check {
    if is_media_ref(s) { Ok(()) } else { Err(format!("{path}: \"{}\" isn't a file from your media library.", clip(s))) }
}

/// A font family name: letters, digits, spaces and hyphens, 1 to 60 characters. Quotes and
/// semicolons can't get into the overlay's CSS this way.
pub fn is_font_family(s: &str) -> bool {
    let n = s.chars().count();
    (1..=60).contains(&n)
        && s.trim() == s
        && s.chars().all(|c| c.is_alphanumeric() || c == ' ' || c == '-')
        && !s.contains("  ")
}

pub(crate) fn font_family(path: &str, s: &str) -> Check {
    if is_font_family(s) {
        Ok(())
    } else {
        Err(format!("{path}: \"{}\" isn't a font name (letters, digits, spaces and hyphens).", clip(s)))
    }
}

/// Custom CSS stays inside the alert or widget it styles (Shadow DOM). It may not load
/// anything from the internet (that would tell a stranger when the stream is on), and old
/// browser hooks that run code are refused.
pub fn check_css(path: &str, css: &str) -> Check {
    if css.chars().count() > MAX_CSS {
        return Err(format!("{path}: custom CSS can be up to {MAX_CSS} characters."));
    }
    // Checked on what the browser will read: comments gone, escapes (`u\72l(`) decoded.
    let lower = normalize_css(css);
    if lower.contains("@import") {
        return Err(format!("{path}: @import isn't allowed; paste the CSS itself."));
    }
    for bad in ["expression(", "javascript:", "-moz-binding", "behavior:", "image-set(", "src("] {
        if lower.contains(bad) {
            return Err(format!("{path}: \"{bad}\" isn't allowed in custom CSS."));
        }
    }
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("url(") {
        let inner = rest[at + 4..].trim_start().trim_start_matches(['"', '\'']);
        if !inner.starts_with("data:image/") {
            return Err(format!(
                "{path}: url() can only use data:image/… pictures; files from the internet aren't allowed."
            ));
        }
        rest = &rest[at + 4..];
    }
    Ok(())
}

/// Lowercase CSS with comments removed and backslash escapes decoded, the way a browser
/// tokenises it, so `u\72l(`, `@\69mport` or `ur\l(` can't sneak past the checks.
pub fn normalize_css(css: &str) -> String {
    // Comments are removed the way a browser reads them: a `/*` inside a quoted string is
    // text, not a comment, so `content:"/*"` can't hide a later `url(...)` from the check.
    let mut no_comments = String::with_capacity(css.len());
    let mut it = css.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = it.next() {
        if let Some(q) = quote {
            no_comments.push(c);
            if c == '\\' {
                no_comments.extend(it.next());
            } else if c == q || c == '\n' {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            no_comments.push(c);
        } else if c == '/' && it.peek() == Some(&'*') {
            it.next();
            let mut prev = '\0';
            for n in it.by_ref() {
                if prev == '*' && n == '/' {
                    break;
                }
                prev = n;
            }
        } else {
            no_comments.push(c);
        }
    }
    let mut out = String::with_capacity(no_comments.len());
    let mut chars = no_comments.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
            hex.extend(chars.next());
        }
        if hex.is_empty() {
            // `\l` is just `l`; a backslash before a newline is a line continuation.
            if let Some(n) = chars.next()
                && n != '\n'
            {
                out.push(n);
            }
            continue;
        }
        if chars.peek().is_some_and(|w| matches!(w, ' ' | '\t' | '\n' | '\r' | '\x0c')) {
            chars.next();
        }
        out.push(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'));
    }
    out.to_lowercase()
}

fn clip(s: &str) -> String {
    s.chars().take(40).collect()
}

/// Reads `obj[key]` with a type check; `None` when missing or null.
fn opt<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    obj.get(key).filter(|v| !v.is_null())
}

fn opt_str<'a>(obj: &'a Map<String, Value>, path: &str, key: &str) -> Result<Option<&'a str>, String> {
    match opt(obj, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("{path}.{key}: must be text.")),
    }
}

fn num_in(obj: &Map<String, Value>, path: &str, key: &str, lo: f64, hi: f64) -> Check {
    match opt(obj, key) {
        None => Ok(()),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() && (lo..=hi).contains(&n) => Ok(()),
            _ => Err(format!("{path}.{key}: must be a number from {lo} to {hi}.")),
        },
    }
}

fn one_of(obj: &Map<String, Value>, path: &str, key: &str, allowed: &[&str]) -> Check {
    match opt_str(obj, path, key)? {
        None => Ok(()),
        Some(s) if allowed.contains(&s) => Ok(()),
        Some(s) => Err(format!("{path}.{key}: \"{}\" isn't one of {}.", clip(s), allowed.join(", "))),
    }
}

fn opt_font(obj: &Map<String, Value>, path: &str, key: &str) -> Check {
    match opt_str(obj, path, key)? {
        None => Ok(()),
        Some(s) => font_family(&format!("{path}.{key}"), s),
    }
}

fn opt_color(obj: &Map<String, Value>, path: &str, key: &str) -> Check {
    match opt_str(obj, path, key)? {
        None => Ok(()),
        Some(s) => color(&format!("{path}.{key}"), s),
    }
}

fn opt_bool(obj: &Map<String, Value>, path: &str, key: &str) -> Check {
    match opt(obj, key) {
        None | Some(Value::Bool(_)) => Ok(()),
        Some(_) => Err(format!("{path}.{key}: must be true or false.")),
    }
}

fn text_len(obj: &Map<String, Value>, path: &str, key: &str, max: usize) -> Check {
    match opt_str(obj, path, key)? {
        Some(s) if s.chars().count() > max => Err(format!("{path}.{key}: can be up to {max} characters.")),
        _ => Ok(()),
    }
}

pub const LAYER_TYPES: [&str; 10] =
    ["image", "video", "text", "shape", "frame", "webcam", "brand", "fx", "music", "sound"];
/// Motion backgrounds an `fx` layer draws (the overlay page has each one).
pub const FX_PRESETS: [&str; 15] = [
    "hex",
    "nightdrive",
    "wasteland",
    "circuit",
    "tunnel",
    "dunes",
    "forge",
    "arena",
    "coderain",
    "orbit",
    "sonar",
    "confetti",
    "embers",
    "snow",
    "sparkles",
];
/// Short sounds a `sound` layer plays once (made by the overlay page, no files).
pub const STINGERS: [&str; 6] = ["whoosh", "riser", "impact", "tick", "chime", "glitch"];
/// Sounds a `sound` layer loops behind the screen.
pub const SOUND_LOOPS: [&str; 4] = ["rain", "wind", "pad", "hum"];
/// How a text layer's countdown looks.
pub const COUNTDOWN_LOOKS: [&str; 7] = ["digital", "thin", "ring", "bar", "flip", "roll", "words"];
pub const SHADOWS: [&str; 4] = ["none", "soft", "hard", "glow"];
/// Drop-shadow presets a widget style (`config.style.shadow`) accepts.
pub const WIDGET_SHADOWS: [&str; 3] = ["none", "soft", "strong"];
/// Entrance and exit presets a widget style (`config.style.enter` / `exit`) accepts.
pub const WIDGET_ANIMS: [&str; 8] =
    ["none", "fade", "slide_up", "slide_down", "slide_left", "slide_right", "pop", "zoom"];
const LOOPS: [&str; 5] = ["none", "float", "pulse", "shimmer", "drift"];

/// Checks a `layer` widget's config.
pub fn validate(config: &Value) -> Check {
    let path = "config";
    let Some(obj) = config.as_object() else { return Err("config: must be an object.".into()) };
    let kind = opt_str(obj, path, "type")?.ok_or("config.type: say which kind of layer this is.")?;
    if !LAYER_TYPES.contains(&kind) {
        return Err(format!("config.type: \"{}\" isn't one of {}.", clip(kind), LAYER_TYPES.join(", ")));
    }
    match kind {
        "image" => {
            let m = opt_str(obj, path, "media")?.ok_or("config.media: pick a picture for this layer.")?;
            media_ref("config.media", m)?;
            one_of(obj, path, "fit", &["cover", "contain", "fill"])?;
            num_in(obj, path, "radius", 0.0, 2000.0)?;
        }
        "video" => {
            let m = opt_str(obj, path, "media")?.ok_or("config.media: pick a video for this layer.")?;
            media_ref("config.media", m)?;
            for k in ["alt_media", "poster"] {
                if let Some(r) = opt_str(obj, path, k)? {
                    media_ref(&format!("{path}.{k}"), r)?;
                }
            }
            one_of(obj, path, "fit", &["contain", "cover", "fill"])?;
            num_in(obj, path, "radius", 0.0, 400.0)?;
            opt_bool(obj, path, "loop")?;
            opt_bool(obj, path, "muted")?;
            num_in(obj, path, "volume", 0.0, 1.0)?;
            num_in(obj, path, "playback_rate", 0.25, 4.0)?;
            num_in(obj, path, "hue", -180.0, 180.0)?;
        }
        "text" => {
            text_len(obj, path, "text", MAX_LAYER_TEXT)?;
            if let Some(f) = opt_str(obj, path, "font")? {
                font_family("config.font", f)?;
            }
            num_in(obj, path, "size", 6.0, 400.0)?;
            num_in(obj, path, "weight", 100.0, 900.0)?;
            opt_color(obj, path, "color")?;
            one_of(obj, path, "align", &["left", "center", "right"])?;
            opt_bool(obj, path, "uppercase")?;
            opt_bool(obj, path, "italic")?;
            num_in(obj, path, "letter_spacing", -0.2, 1.0)?;
            one_of(obj, path, "shadow", &SHADOWS)?;
            num_in(obj, path, "outline", 0.0, 20.0)?;
            opt_color(obj, path, "outline_color")?;
            one_of(obj, path, "text_anim", &crate::design::TEXT_ANIM_NAMES)?;
            one_of(obj, path, "text_loop", &crate::design::TEXT_LOOP_NAMES)?;
            num_in(obj, path, "countdown", 1.0, 86_400.0)?;
            one_of(obj, path, "countdown_look", &COUNTDOWN_LOOKS)?;
            for b in ["countdown_restart", "countdown_show", "countdown_up"] {
                opt_bool(obj, path, b)?;
            }
        }
        "fx" => {
            let p = opt_str(obj, path, "preset")?.ok_or("config.preset: pick a motion background.")?;
            if !FX_PRESETS.contains(&p) {
                return Err(format!("config.preset: \"{}\" isn't one of {}.", clip(p), FX_PRESETS.join(", ")));
            }
            for c in ["color", "color2", "background"] {
                opt_color(obj, path, c)?;
            }
            num_in(obj, path, "speed", 0.25, 3.0)?;
            num_in(obj, path, "density", 0.5, 2.0)?;
            opt_bool(obj, path, "reactive")?;
        }
        "music" => {
            one_of(obj, path, "look", &["wave", "pulse"])?;
            for c in ["color", "color2", "text_color", "background"] {
                opt_color(obj, path, c)?;
            }
            if let Some(f) = opt_str(obj, path, "font")? {
                font_family("config.font", f)?;
            }
            num_in(obj, path, "title_size", 8.0, 160.0)?;
            opt_bool(obj, path, "show_title")?;
            opt_bool(obj, path, "only_playing")?;
        }
        "sound" => {
            for k in ["on_show", "at_zero"] {
                if let Some(v) = opt_str(obj, path, k)?
                    && !STINGERS.contains(&v)
                {
                    return Err(format!("config.{k}: \"{}\" isn't one of {}.", clip(v), STINGERS.join(", ")));
                }
            }
            one_of(obj, path, "loop", &SOUND_LOOPS)?;
            for k in ["on_show_media", "loop_media"] {
                if let Some(m) = opt_str(obj, path, k)? {
                    media_ref(&format!("config.{k}"), m)?;
                }
            }
            opt_bool(obj, path, "last_ticks")?;
            opt_bool(obj, path, "duck")?;
            num_in(obj, path, "volume", 0.0, 1.0)?;
        }
        "shape" => {
            one_of(obj, path, "shape", &["rect", "ellipse", "line", "slant", "triangle"])?;
            opt_color(obj, path, "fill")?;
            opt_color(obj, path, "fill2")?;
            num_in(obj, path, "angle", 0.0, 360.0)?;
            opt_color(obj, path, "stroke")?;
            num_in(obj, path, "stroke_width", 0.0, 50.0)?;
            num_in(obj, path, "radius", 0.0, 2000.0)?;
        }
        "frame" | "webcam" => {
            one_of(obj, path, "style", &["line", "double", "corners", "notch", "glow"])?;
            opt_color(obj, path, "color")?;
            opt_color(obj, path, "accent")?;
            num_in(obj, path, "thickness", 1.0, 40.0)?;
            num_in(obj, path, "radius", 0.0, 400.0)?;
            text_len(obj, path, "label", 40)?;
        }
        _ => {
            one_of(obj, path, "variant", &["mark", "badge", "watermark"])?;
            opt_color(obj, path, "color")?;
        }
    }
    if let Some(anim) = opt(obj, "anim") {
        let a = anim.as_object().ok_or("config.anim: must be an object.")?;
        one_of(a, "config.anim", "in", &crate::design::ANIM_IN_NAMES)?;
        num_in(a, "config.anim", "delay_ms", 0.0, 10_000.0)?;
        one_of(a, "config.anim", "loop", &LOOPS)?;
    }
    if let Some(css) = opt_str(obj, path, "css")? {
        check_css("config.css", css)?;
    }
    Ok(())
}

/// Checks the `style` a widget design gives a live widget (goal bar, label, event list…).
pub fn validate_widget_style(style: &Value) -> Check {
    let path = "config.style";
    let Some(obj) = style.as_object() else { return Err("config.style: must be an object.".into()) };
    if let Some(v) = opt_str(obj, path, "variant")?
        && (v.is_empty() || v.len() > 24 || !v.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
    {
        return Err("config.style.variant: use a short name in lowercase letters.".into());
    }
    for f in ["font", "title_font", "value_font"] {
        opt_font(obj, path, f)?;
    }
    for c in [
        "text",
        "accent",
        "background",
        "track",
        "muted",
        "border",
        "shadow_color",
        "outline",
        "title_color",
        "value_color",
    ] {
        opt_color(obj, path, c)?;
    }
    for (k, lo, hi) in [
        ("radius", 0.0, 64.0),
        ("font_size", 8.0, 120.0),
        ("bar_height", 2.0, 40.0),
        ("border_width", 0.0, 8.0),
        ("outline_width", 0.0, 4.0),
        ("title_size", 8.0, 120.0),
        ("value_size", 8.0, 120.0),
        ("anim_ms", 100.0, 2000.0),
    ] {
        num_in(obj, path, k, lo, hi)?;
    }
    opt_bool(obj, path, "uppercase")?;
    for (k, allowed) in [
        ("brand", crate::design::BRAND_SPOT_NAMES.as_slice()),
        ("shadow", WIDGET_SHADOWS.as_slice()),
        ("enter", WIDGET_ANIMS.as_slice()),
        ("exit", WIDGET_ANIMS.as_slice()),
    ] {
        one_of(obj, path, k, allowed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn colours_media_and_fonts_refuse_css_breakouts() {
        for ok in ["#fff", "#ffa424", "#ffa42480", "transparent", "#ABCD"] {
            assert!(is_color(ok), "{ok}");
        }
        for bad in ["", "red", "#ff", "#ggg", "#fff;}body{", "rgb(0,0,0)", "#ffa424 !important"] {
            assert!(!is_color(bad), "{bad}");
        }
        for ok in ["01hx2k3m4n5p6q7r8s9t0vwxyz", "asset:alerts/coin.png", "asset:themes/forge-1.webp"] {
            assert!(is_media_ref(ok), "{ok}");
        }
        for bad in [
            "",
            "../etc/passwd",
            "asset:../x",
            "asset:/abs",
            "asset:a//b",
            "asset:UP.png",
            "a b",
            "x".repeat(65).as_str(),
        ] {
            assert!(!is_media_ref(bad), "{bad}");
        }
        for ok in ["Bricolage Grotesque", "Press Start 2P", "Noto Sans Devanagari", "JetBrains-Mono"] {
            assert!(is_font_family(ok), "{ok}");
        }
        for bad in ["", " Lead", "A;B", "x'y", "a\"b", "Comic}body{color:red", "two  spaces", &"F".repeat(61)] {
            assert!(!is_font_family(bad), "{bad}");
        }
    }

    #[test]
    fn css_can_style_but_never_fetch() {
        assert!(check_css("css", ".al-title { color: red }").is_ok());
        assert!(check_css("css", "div { background: url(\"data:image/png;base64,AAAA\") }").is_ok());
        for bad in [
            "@import url(https://x.test/a.css);",
            "div{background:url(https://tracker.test/p.gif)}",
            "div{background:URL( //tracker.test/p.gif)}",
            "div{background:url('javascript:alert(1)')}",
            "div{width:expression(alert(1))}",
            "div{-moz-binding:url(x)}",
            "div{background:u\\72l(https://t.test/p.gif)}",
            "div{background:\\75 rl(//t.test/p.gif)}",
            "@\\69mport 'x.css';",
            "div{background:ur\\l(https://t.test)}",
            "div{background:image-set('https://t.test/a.png' 1x)}",
            "div{background:/* hi */url(https://t.test)}",
        ] {
            let e = check_css("look.css", bad).unwrap_err();
            assert!(e.starts_with("look.css:"), "{e}");
        }
        assert!(check_css("css", &"a".repeat(MAX_CSS + 1)).is_err());
    }

    #[test]
    fn a_comment_opener_inside_a_string_cannot_hide_a_fetch() {
        let sneaky = ".x{content:\"/*\"} .y{background:url(https://tracker.test/p.gif)} /* */";
        assert!(check_css("css", sneaky).is_err(), "the url() after the string is still seen");
        let single = ".x{content:'/*'} .y{background:url(//t.test/p.gif)}";
        assert!(check_css("css", single).is_err());
        // a real comment is still removed, and strings survive whole
        assert_eq!(normalize_css("a{/* hi */color:red}"), "a{color:red}");
        assert_eq!(normalize_css(".x{content:\"/* not a comment */\"}"), ".x{content:\"/* not a comment */\"}");
        assert_eq!(normalize_css(".x{content:\"a\\\"/*\"}"), ".x{content:\"a\"/*\"}");
    }

    #[test]
    fn every_layer_kind_checks_its_own_fields() {
        let mut ok = vec![
            json!({ "type": "image", "media": "asset:themes/forge.webp", "fit": "cover", "radius": 12 }),
            json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz" }),
            json!({
                "type": "video",
                "media": "01hx2k3m4n5p6q7r8s9t0vwxyz",
                "alt_media": "01hx2k3m4n5p6q7r8s9t0vwxy0",
                "poster": "01hx2k3m4n5p6q7r8s9t0vwxy1",
                "fit": "contain",
                "radius": 24,
                "loop": false,
                "muted": false,
                "volume": 0.5,
                "playback_rate": 1.5,
                "hue": -90
            }),
            json!({ "type": "video", "media": "asset:themes/bg.webm", "radius": 400, "volume": 0, "playback_rate": 4, "hue": 180 }),
            json!({ "type": "text", "text": "Starting soon", "font": "Bricolage Grotesque", "size": 96, "weight": 800,
                    "color": "#eef0f4", "align": "center", "shadow": "soft", "text_anim": "decode",
                    "anim": { "in": "rise", "delay_ms": 300, "loop": "none" } }),
            json!({ "type": "shape", "shape": "slant", "fill": "#d9142f", "fill2": "#7a0a1a", "angle": 90, "stroke": null }),
            json!({ "type": "frame", "style": "notch", "color": "#ffa424", "thickness": 4, "radius": 16, "label": "LIVE" }),
            json!({ "type": "webcam", "style": "corners", "color": "#33d4ff" }),
            json!({ "type": "brand", "variant": "badge" }),
            json!({ "type": "text", "text": "{time}", "countdown": 300, "countdown_look": "ring", "countdown_up": true }),
            json!({ "type": "fx", "preset": "nightdrive", "color": "#ff3df0", "color2": "#33d4ff",
                    "background": "#07040f", "speed": 1.5, "density": 1, "reactive": true }),
            json!({ "type": "music", "look": "pulse", "color": "#ffa424", "font": "Space Grotesk", "show_title": true,
                    "only_playing": true, "title_size": 28 }),
            json!({ "type": "sound", "on_show": "whoosh", "loop": "rain", "last_ticks": true, "at_zero": "impact",
                    "volume": 0.6, "duck": true, "on_show_media": "01hx2k3m4n5p6q7r8s9t0vwxyz" }),
            json!({ "type": "sound" }),
        ];
        for anim in crate::design::TEXT_ANIM_NAMES {
            ok.push(json!({ "type": "text", "text": "Hi", "text_anim": anim }));
        }
        for l in crate::design::TEXT_LOOP_NAMES {
            ok.push(json!({ "type": "text", "text": "Hi", "text_loop": l }));
        }
        // 4.0 motion: the angled slice reveal, rolling digits and the slow camera drift.
        for anim in ["slice", "flow", "liquid"] {
            ok.push(json!({ "type": "text", "text": "Hi", "text_anim": anim, "split": "letters" }));
        }
        ok.push(json!({ "type": "text", "text": "{time}", "countdown": 60, "countdown_look": "roll" }));
        ok.push(json!({ "type": "image", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "anim": { "in": "none", "delay_ms": 0, "loop": "drift" } }));
        for preset in ["confetti", "embers", "snow", "sparkles"] {
            ok.push(json!({ "type": "fx", "preset": preset }));
        }
        for c in ok {
            validate(&c).unwrap_or_else(|e| panic!("{c}: {e}"));
        }
        let bad = [
            (json!({}), "config.type"),
            (json!({ "type": "iframe" }), "config.type"),
            (json!({ "type": "image" }), "config.media"),
            (json!({ "type": "image", "media": "https://x.test/a.png" }), "config.media"),
            (json!({ "type": "video" }), "config.media"),
            (json!({ "type": "video", "media": "" }), "config.media"),
            (json!({ "type": "video", "media": "https://x.test/a.webm" }), "config.media"),
            (
                json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "alt_media": "../bad" }),
                "config.alt_media",
            ),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "poster": 42 }), "config.poster"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "fit": "stretch" }), "config.fit"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "radius": -1 }), "config.radius"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "radius": 401 }), "config.radius"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "loop": "yes" }), "config.loop"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "muted": "no" }), "config.muted"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "volume": -0.1 }), "config.volume"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "volume": 1.1 }), "config.volume"),
            (
                json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "playback_rate": 0.2 }),
                "config.playback_rate",
            ),
            (
                json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "playback_rate": 4.1 }),
                "config.playback_rate",
            ),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "hue": -181 }), "config.hue"),
            (json!({ "type": "video", "media": "01hx2k3m4n5p6q7r8s9t0vwxyz", "hue": 181 }), "config.hue"),
            (json!({ "type": "text", "text": "x".repeat(501) }), "config.text"),
            (json!({ "type": "text", "color": "red;}" }), "config.color"),
            (json!({ "type": "text", "font": "a'b" }), "config.font"),
            (json!({ "type": "text", "size": 9999 }), "config.size"),
            (json!({ "type": "text", "size": "big" }), "config.size"),
            (json!({ "type": "text", "text_anim": "explode" }), "config.text_anim"),
            (json!({ "type": "text", "text_anim": 123 }), "config.text_anim"),
            (json!({ "type": "text", "text_loop": "explode" }), "config.text_loop"),
            (json!({ "type": "text", "text_loop": 7 }), "config.text_loop"),
            (json!({ "type": "text", "text_loop": "Jello" }), "config.text_loop"),
            (json!({ "type": "shape", "shape": "star" }), "config.shape"),
            (json!({ "type": "frame", "label": "x".repeat(41) }), "config.label"),
            (json!({ "type": "brand", "variant": "huge" }), "config.variant"),
            (json!({ "type": "text", "anim": { "in": "explode" } }), "config.anim.in"),
            (json!({ "type": "text", "anim": "rise" }), "config.anim"),
            (json!({ "type": "text", "css": "@import url(x)" }), "config.css"),
            (json!({ "type": "text", "uppercase": "yes" }), "config.uppercase"),
            (json!({ "type": "text", "countdown_look": "sundial" }), "config.countdown_look"),
            (json!({ "type": "text", "countdown_look": "Roll" }), "config.countdown_look"),
            (json!({ "type": "text", "anim": { "in": "none", "loop": "sway" } }), "config.anim.loop"),
            (json!({ "type": "text", "text_anim": "Slice" }), "config.text_anim"),
            (json!({ "type": "text", "countdown": 0 }), "config.countdown"),
            (json!({ "type": "fx" }), "config.preset"),
            (json!({ "type": "fx", "preset": "lava" }), "config.preset"),
            (json!({ "type": "fx", "preset": "hex", "speed": 9 }), "config.speed"),
            (json!({ "type": "fx", "preset": "hex", "color": "url(x)" }), "config.color"),
            (json!({ "type": "music", "look": "ring" }), "config.look"),
            (json!({ "type": "music", "background": "url(x)" }), "config.background"),
            (json!({ "type": "music", "font": "a;b" }), "config.font"),
            (json!({ "type": "sound", "on_show": "airhorn" }), "config.on_show"),
            (json!({ "type": "sound", "loop": "whoosh" }), "config.loop"),
            (json!({ "type": "sound", "volume": 2 }), "config.volume"),
            (json!({ "type": "sound", "loop_media": "https://x.test/a.mp3" }), "config.loop_media"),
        ];
        for (c, field) in bad {
            let e = validate(&c).unwrap_err();
            assert!(e.starts_with(field), "{c} -> {e}");
            assert!(e.ends_with('.'), "whole sentence: {e}");
        }
    }

    #[test]
    fn widget_styles_are_checked() {
        validate_widget_style(&json!({ "variant": "segments", "font": "Hanken Grotesk", "text": "#fff",
            "accent": "#ffa424", "track": "#16191e", "radius": 12, "font_size": 22, "brand": "corner" }))
        .unwrap();
        validate_widget_style(&json!({})).unwrap();
        validate_widget_style(&json!({ "future_style_key": "future_value", "bar_height": 16 })).unwrap();
        assert!(
            validate_widget_style(&json!({ "variant": "Big Bar" })).unwrap_err().starts_with("config.style.variant")
        );
        assert!(validate_widget_style(&json!({ "accent": "url(x)" })).is_err());
        assert!(validate_widget_style(&json!({ "brand": "everywhere" })).is_err());
        assert!(validate_widget_style(&json!("bar")).is_err());
    }

    #[test]
    fn widget_style_accepts_extended_fields_at_bounds_and_rejects_bad_values() {
        let mut all_valid = serde_json::Map::new();
        all_valid.insert("bar_height".into(), json!(12));
        all_valid.insert("border_width".into(), json!(2.5));
        all_valid.insert("border".into(), json!("#ffa42480"));
        all_valid.insert("shadow".into(), json!("soft"));
        all_valid.insert("shadow_color".into(), json!("#00000080"));
        all_valid.insert("outline_width".into(), json!(1.5));
        all_valid.insert("outline".into(), json!("#112233"));
        all_valid.insert("title_font".into(), json!("Bricolage Grotesque"));
        all_valid.insert("title_color".into(), json!("#eef0f4"));
        all_valid.insert("title_size".into(), json!(28));
        all_valid.insert("value_font".into(), json!("JetBrains-Mono"));
        all_valid.insert("value_color".into(), json!("transparent"));
        all_valid.insert("value_size".into(), json!(42));
        all_valid.insert("enter".into(), json!("slide_up"));
        all_valid.insert("exit".into(), json!("fade"));
        all_valid.insert("anim_ms".into(), json!(450));
        validate_widget_style(&Value::Object(all_valid)).unwrap();

        let assert_ok = |key: &str, val: Value| {
            let mut m = serde_json::Map::new();
            m.insert(key.into(), val.clone());
            validate_widget_style(&Value::Object(m)).unwrap_or_else(|e| panic!("{key}={val}: {e}"));
        };
        let assert_err = |key: &str, val: Value| {
            let mut m = serde_json::Map::new();
            m.insert(key.into(), val.clone());
            let err = match validate_widget_style(&Value::Object(m)) {
                Ok(()) => panic!("expected {key}={val} to fail"),
                Err(e) => e,
            };
            assert!(err.starts_with(&format!("config.style.{key}:")), "{key}={val} -> {err}");
            assert!(err.ends_with('.'), "{key}={val} -> {err}");
        };

        // Bounded numbers: accept min, decimal, max; allow null; reject out-of-bounds and wrong types.
        for (key, lo, mid, hi, below, above) in [
            ("bar_height", 2.0, 14.5, 40.0, 1.99, 40.01),
            ("border_width", 0.0, 3.5, 8.0, -0.01, 8.01),
            ("outline_width", 0.0, 1.5, 4.0, -0.01, 4.01),
            ("title_size", 8.0, 24.5, 120.0, 7.99, 120.01),
            ("value_size", 8.0, 36.5, 120.0, 7.99, 120.01),
            ("anim_ms", 100.0, 350.0, 2000.0, 99.9, 2000.1),
        ] {
            assert_ok(key, Value::Null);
            assert_ok(key, json!(lo));
            assert_ok(key, json!(mid));
            assert_ok(key, json!(hi));
            assert_err(key, json!(below));
            assert_err(key, json!(above));
            assert_err(key, json!("10"));
            assert_err(key, json!(true));
        }

        // Enums: shadow, enter, exit.
        assert_ok("shadow", Value::Null);
        for s in WIDGET_SHADOWS {
            assert_ok("shadow", json!(s));
        }
        for bad in ["hard", "glow", "Soft", "big", ""] {
            assert_err("shadow", json!(bad));
        }
        assert_err("shadow", json!(123));

        for key in ["enter", "exit"] {
            assert_ok(key, Value::Null);
            for anim in WIDGET_ANIMS {
                assert_ok(key, json!(anim));
            }
            for bad in ["rise", "drop", "bounce", "sink", "Fade", "explode", ""] {
                assert_err(key, json!(bad));
            }
            assert_err(key, json!(false));
        }

        // Colours (including CSS breakout strings).
        for key in ["border", "shadow_color", "outline", "title_color", "value_color"] {
            assert_ok(key, Value::Null);
            for ok in ["#fff", "#1234", "#ffa424", "#ffa42480", "transparent"] {
                assert_ok(key, json!(ok));
            }
            for bad in [
                "",
                "red",
                "#ff",
                "#ggg",
                "rgb(0,0,0)",
                "url(x)",
                "#fff;}body{background:url(https://evil.test)",
                "#ffa424 !important",
                "#fff;color:red",
                "javascript:alert(1)",
            ] {
                assert_err(key, json!(bad));
            }
            assert_err(key, json!(42));
        }

        // Fonts (including CSS breakout strings).
        for key in ["font", "title_font", "value_font"] {
            assert_ok(key, Value::Null);
            for ok in ["Bricolage Grotesque", "Press Start 2P", "Noto Sans Devanagari", "JetBrains-Mono"] {
                assert_ok(key, json!(ok));
            }
            for bad in [
                "",
                " Lead",
                "Trail ",
                "two  spaces",
                "A;B",
                "x'y",
                "a\"b",
                "Comic}body{color:red",
                "Inter;background:url(https://evil.test)",
                "Inter</style><script>alert(1)</script>",
                "Inter\n}",
            ] {
                assert_err(key, json!(bad));
            }
            assert_err(key, json!("F".repeat(61)));
            assert_err(key, json!(99));
        }
    }
}
