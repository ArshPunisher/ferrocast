//! Overlay layers (image, text, shape, frame, webcam frame, brand mark, and the 25 Oct motion
//! background, music piece and sound element), the style a
//! widget design gives a live widget, and the small value checks designs share: colours,
//! media references, font names and custom CSS.
//!
//! Every check returns a whole sentence that names the field, because the dashboard shows
//! it as is (API.md §1).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::template::{KNOWN_VARS, Vars};

/// Longest custom CSS a design or layer may carry.
pub const MAX_CSS: usize = 20_000;
/// Longest text on a text layer.
pub const MAX_LAYER_TEXT: usize = 500;
/// Maximum characters in custom HTML for one alert variation or widget.
pub const MAX_CUSTOM_HTML: usize = 20_000;
/// Maximum UTF-8 bytes in custom HTML for one alert variation or widget.
pub const MAX_CUSTOM_HTML_BYTES: usize = 80_000;
/// Maximum custom schema fields per alert variation or widget.
pub const MAX_CUSTOM_FIELDS: usize = 32;
/// Longest viewer-supplied or state variable value sent to the custom frame (characters).
pub const MAX_CUSTOM_VAR_CHARS: usize = 2_000;
pub const MAX_FIELD_KEY_LEN: usize = 40;
pub const MAX_FIELD_LABEL_LEN: usize = 80;
pub const MAX_FIELD_TEXT_LEN: usize = 500;
pub const MAX_SELECT_OPTIONS: usize = 20;

/// Explicit static CDN hosts allowed in custom HTML/CSP (images/fonts only; no connect-src).
pub const ALLOWED_ASSET_HOSTS: [&str; 6] = [
    "https://static-cdn.jtvnw.net",
    "https://yt3.ggpht.com",
    "https://files.kick.com",
    "https://cdn.ferrocast.com",
    "https://cdn.discordapp.com",
    "https://fonts.gstatic.com",
];

/// Custom field kind exposed by custom HTML/CSS alerts and widgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomFieldKind {
    Text,
    Number,
    Color,
    Toggle,
    Select,
}

/// One typed custom field in a custom HTML/CSS schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomField {
    pub key: String,
    pub label: String,
    #[serde(rename = "type")]
    pub kind: CustomFieldKind,
    #[serde(default)]
    pub default: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

/// Optional `config.custom` block on a scene/overlay widget.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomCode {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub html: String,
    #[serde(default)]
    pub css: String,
    #[serde(default)]
    pub fields: Vec<CustomField>,
    #[serde(default)]
    pub field_values: BTreeMap<String, Value>,
}

/// Custom HTML/CSS payload rendered strictly inside a sandboxed overlay iframe (R25).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomRender {
    pub html: String,
    pub css: String,
    pub fields: BTreeMap<String, Value>,
    pub vars: Vars,
}

/// Shared custom-code validation failure mapped into `RuleError` (alerts) or config `Check` (widgets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CustomCodeError {
    HtmlTooLong,
    Css(String),
    Schema(String),
    FieldValue(String),
    Html(String),
    UnknownToken(String),
}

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

fn is_css_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || !c.is_ascii()
}

fn starts_valid_css_escape(chars: &[char], i: usize) -> bool {
    chars.get(i) == Some(&'\\') && chars.get(i + 1).is_some_and(|&n| n != '\n')
}

fn read_css_escape(chars: &[char], i: &mut usize, raw_out: &mut String) -> Option<char> {
    if !starts_valid_css_escape(chars, *i) {
        return None;
    }
    raw_out.push('\\');
    *i += 1;
    let mut hex = String::new();
    while hex.len() < 6 && *i < chars.len() && chars[*i].is_ascii_hexdigit() {
        raw_out.push(chars[*i]);
        hex.push(chars[*i]);
        *i += 1;
    }
    if hex.is_empty() {
        let ch = chars[*i];
        raw_out.push(ch);
        *i += 1;
        return Some(ch);
    }
    if *i < chars.len() && matches!(chars[*i], ' ' | '\t' | '\n') {
        raw_out.push(chars[*i]);
        *i += 1;
    }
    let cp = u32::from_str_radix(&hex, 16).ok().filter(|&n| n > 0).and_then(char::from_u32).unwrap_or('\u{fffd}');
    Some(cp)
}

fn consume_css_ident(chars: &[char], i: &mut usize, raw_out: &mut String) -> String {
    let mut decoded = String::new();
    while *i < chars.len() {
        if let Some(ch) = read_css_escape(chars, i, raw_out) {
            decoded.push(ch.to_ascii_lowercase());
        } else if is_css_ident_char(chars[*i]) {
            raw_out.push(chars[*i]);
            decoded.push(chars[*i].to_ascii_lowercase());
            *i += 1;
        } else {
            break;
        }
    }
    decoded
}

fn is_html5_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')
}

/// Lowercase CSS with comments removed and backslash escapes decoded, the way a browser
/// tokenises it, so `u\72l(`, `@\69mport` or `ur\l(` can't sneak past the checks.
pub fn normalize_css(css: &str) -> String {
    // CSS Syntax 3 §3.3: normalize CRLF, CR, and FF to LF before comment stripping and escapes.
    let preprocessed = css.replace("\r\n", "\n").replace(['\r', '\x0c'], "\n");
    // Comments are removed the way a browser reads them: `/*` inside a quoted string, an
    // unquoted `url(...)` (literal or escaped), or after an escaped slash `\/` is not a comment.
    let chars: Vec<char> = preprocessed.chars().collect();
    let mut no_comments = String::with_capacity(preprocessed.len());
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            no_comments.push(c);
            i += 1;
            if c == '\\' {
                if i < chars.len() {
                    no_comments.push(chars[i]);
                    i += 1;
                }
            } else if c == q || c == '\n' {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            no_comments.push(c);
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() {
                if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        } else if c == '#' || c == '@' || c.is_ascii_digit() {
            // Hash (`#url(`), at-keyword (`@url(`), or number/dimension (`10url(` / `10.5url(`)
            // cannot initiate a standalone unquoted `<url-token>`.
            if c.is_ascii_digit() {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    no_comments.push(chars[i]);
                    i += 1;
                }
                if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()) {
                    no_comments.push('.');
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        no_comments.push(chars[i]);
                        i += 1;
                    }
                }
            } else {
                no_comments.push(c);
                i += 1;
            }
            consume_css_ident(&chars, &mut i, &mut no_comments);
        } else if is_css_ident_char(c) || starts_valid_css_escape(&chars, i) {
            let ident = consume_css_ident(&chars, &mut i, &mut no_comments);
            if ident == "url" && chars.get(i) == Some(&'(') {
                no_comments.push('(');
                i += 1;
                let mut j = i;
                while j < chars.len() && matches!(chars[j], ' ' | '\t' | '\n') {
                    j += 1;
                }
                if !matches!(chars.get(j), Some(&'"' | &'\'')) {
                    while i < chars.len() {
                        let u = chars[i];
                        no_comments.push(u);
                        i += 1;
                        if u == '\\' {
                            if i < chars.len() && chars[i] != '\n' {
                                no_comments.push(chars[i]);
                                i += 1;
                            }
                        } else if u == ')' {
                            break;
                        }
                    }
                }
            }
        } else {
            no_comments.push(c);
            i += 1;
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
    if let Some(custom) = opt(obj, "custom") {
        if kind == "brand" {
            return Err("config.custom: the Ferrocast mark layer doesn't take custom code.".into());
        }
        validate_widget_custom(custom, crate::overlay::widget_builtin_vars(crate::overlay::WidgetKind::Layer))?;
    }
    Ok(())
}

/// Tags custom HTML may not use: anything that runs code, navigates, loads a page or a
/// sound, or whose text the browser parses differently (raw text).
const BANNED_TAGS: [&str; 33] = [
    "script",
    "meta",
    "base",
    "form",
    "iframe",
    "frame",
    "frameset",
    "object",
    "embed",
    "link",
    "applet",
    "noscript",
    "noembed",
    "noframes",
    "xmp",
    "plaintext",
    "textarea",
    "title",
    "template",
    "math",
    "foreignobject",
    "use",
    "animate",
    "set",
    "animatemotion",
    "animatetransform",
    "input",
    "button",
    "select",
    "audio",
    "video",
    "source",
    "track",
];

/// Attributes that take a URL: only `#anchors`, small `data:image/` pictures and the
/// allowed picture hosts are fine in them (`srcset` is banned separately).
const URL_ATTRS: [&str; 10] =
    ["href", "src", "xlink:href", "poster", "data", "background", "cite", "longdesc", "manifest", "icon"];

/// Attributes a viewer's words or widget state may be written into (never a URL, style or handler).
fn token_attr_ok(name: &str) -> bool {
    matches!(name, "alt" | "title" | "aria-label" | "aria-description" | "aria-valuetext") || name.starts_with("data-")
}

/// Validates a custom field schema key against identifier rules and built-in alert variables.
pub fn is_valid_field_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_FIELD_KEY_LEN {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if !bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_') {
        return false;
    }
    !matches!(key, "__proto__" | "constructor" | "prototype") && !KNOWN_VARS.contains(&key)
}

fn validate_field_value(f: &CustomField, val: &Value) -> Result<(), CustomCodeError> {
    let key = &f.key;
    match f.kind {
        CustomFieldKind::Text => {
            let s = val.as_str().ok_or_else(|| CustomCodeError::Schema(format!("field '{key}': expected text")))?;
            if s.chars().count() > MAX_FIELD_TEXT_LEN {
                return Err(CustomCodeError::Schema(format!(
                    "field '{key}': text can be up to {MAX_FIELD_TEXT_LEN} characters"
                )));
            }
        }
        CustomFieldKind::Number => {
            let n = val
                .as_f64()
                .filter(|x| x.is_finite())
                .ok_or_else(|| CustomCodeError::Schema(format!("field '{key}': expected a finite number")))?;
            if let Some(min) = f.min
                && n < min
            {
                return Err(CustomCodeError::Schema(format!("field '{key}': value must be at least {min}")));
            }
            if let Some(max) = f.max
                && n > max
            {
                return Err(CustomCodeError::Schema(format!("field '{key}': value must be at most {max}")));
            }
        }
        CustomFieldKind::Color => {
            let s = val
                .as_str()
                .ok_or_else(|| CustomCodeError::Schema(format!("field '{key}': expected a colour string")))?;
            if !is_color(s) {
                return Err(CustomCodeError::Schema(format!("field '{key}': use #rrggbb or transparent")));
            }
        }
        CustomFieldKind::Toggle => {
            if !val.is_boolean() {
                return Err(CustomCodeError::Schema(format!("field '{key}': expected true or false")));
            }
        }
        CustomFieldKind::Select => {
            let s = val
                .as_str()
                .ok_or_else(|| CustomCodeError::Schema(format!("field '{key}': expected one of the select options")))?;
            if !f.options.iter().any(|opt| opt == s) {
                return Err(CustomCodeError::Schema(format!("field '{key}': '{s}' isn't one of its options")));
            }
        }
    }
    Ok(())
}

/// Validates custom field definitions and override values, returning the declared field keys.
pub fn validate_custom_fields(
    fields: &[CustomField],
    values: &BTreeMap<String, Value>,
    extra_builtin_vars: &[&str],
) -> Result<HashSet<String>, CustomCodeError> {
    if fields.len() > MAX_CUSTOM_FIELDS {
        return Err(CustomCodeError::Schema(format!("can have at most {MAX_CUSTOM_FIELDS} custom fields")));
    }
    let mut keys = HashSet::with_capacity(fields.len());
    let mut by_key = HashMap::with_capacity(fields.len());
    for f in fields {
        if !is_valid_field_key(&f.key) || extra_builtin_vars.contains(&f.key.as_str()) {
            return Err(CustomCodeError::Schema(format!(
                "field key '{}' must start with a lowercase letter, use a-z/0-9/_ (up to {MAX_FIELD_KEY_LEN} chars), and not collide with built-in tokens",
                f.key
            )));
        }
        if !keys.insert(f.key.clone()) {
            return Err(CustomCodeError::Schema(format!("duplicate custom field key '{}'", f.key)));
        }
        let label_len = f.label.trim().chars().count();
        if label_len == 0 || label_len > MAX_FIELD_LABEL_LEN {
            return Err(CustomCodeError::Schema(format!(
                "field '{}': label must be 1 to {MAX_FIELD_LABEL_LEN} characters",
                f.key
            )));
        }
        if f.kind == CustomFieldKind::Number {
            if f.min.is_some_and(|x| !x.is_finite()) || f.max.is_some_and(|x| !x.is_finite()) {
                return Err(CustomCodeError::Schema(format!("field '{}': min and max must be finite numbers", f.key)));
            }
            if let (Some(min), Some(max)) = (f.min, f.max)
                && min > max
            {
                return Err(CustomCodeError::Schema(format!("field '{}': min cannot exceed max", f.key)));
            }
        }
        if f.kind == CustomFieldKind::Select {
            if f.options.is_empty() || f.options.len() > MAX_SELECT_OPTIONS {
                return Err(CustomCodeError::Schema(format!(
                    "field '{}': select fields need 1 to {MAX_SELECT_OPTIONS} options",
                    f.key
                )));
            }
            let mut opt_seen = HashSet::with_capacity(f.options.len());
            for opt in &f.options {
                let n = opt.trim().chars().count();
                if n == 0 || n > MAX_FIELD_LABEL_LEN || !opt_seen.insert(opt.as_str()) {
                    return Err(CustomCodeError::Schema(format!(
                        "field '{}': select options must be unique and 1 to {MAX_FIELD_LABEL_LEN} chars",
                        f.key
                    )));
                }
            }
        }
        validate_field_value(f, &f.default)?;
        by_key.insert(f.key.as_str(), f);
    }
    for (k, val) in values {
        let Some(field) = by_key.get(k.as_str()) else {
            return Err(CustomCodeError::FieldValue(format!("unknown custom field value '{k}'")));
        };
        validate_field_value(field, val).map_err(|e| match e {
            CustomCodeError::Schema(reason) => CustomCodeError::FieldValue(reason),
            other => other,
        })?;
    }
    Ok(keys)
}

/// Checks custom HTML length against the shared character and UTF-8 byte caps.
pub fn check_custom_html_size(html: &str) -> Result<(), CustomCodeError> {
    if html.len() > MAX_CUSTOM_HTML_BYTES || html.chars().count() > MAX_CUSTOM_HTML {
        Err(CustomCodeError::HtmlTooLong)
    } else {
        Ok(())
    }
}

/// `{token}` names in `text` (a `{{` is a literal brace).
fn tokens_in(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '{' {
            i += 1;
            continue;
        }
        if chars.get(i + 1) == Some(&'{') {
            i += 2;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_' || chars[j] == ':') {
            j += 1;
        }
        if j > i + 1 {
            match chars.get(j) {
                Some(&'}') => {
                    out.push(chars[i + 1..j].iter().collect());
                    i = j + 1;
                    continue;
                }
                Some(&'|') => {
                    // No closing brace after `|` means no later `{token}` in `text` can close either.
                    let Some(rel_end) = chars[j + 1..].iter().position(|&c| c == '}') else { break };
                    out.push(chars[i + 1..j].iter().collect());
                    i = j + 1 + rel_end + 1;
                    continue;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out
}

fn contains_html_char_ref(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(2).any(|w| w[0] == b'&' && (w[1] == b'#' || w[1].is_ascii_alphabetic()))
}

fn contains_url_char_ref(s: &str) -> bool {
    // Before `?` (or outside an https URL) and in `#fragment`, any `&` followed by `#` or a
    // letter is refused. Inside `?query` of an https URL, signed links (`?ex=65&is=64&hm=abc`)
    // carry `&key=` parameters, which are not HTML5 attribute character references (HTML5
    // §13.2.5.73: without `;`, `&name=` is never decoded), whereas `&#...` and `&name;` / `&name`
    // without `=` are character references and refused.
    let b = s.as_bytes();
    let mut in_query = false;
    let mut in_frag = false;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            in_frag = true;
            in_query = false;
            i += 1;
            continue;
        }
        if b[i] == b'?' && !in_frag {
            in_query = true;
            i += 1;
            continue;
        }
        if b[i] == b'&' {
            if !in_query {
                if b.get(i + 1).is_some_and(|&c| c == b'#' || c.is_ascii_alphabetic()) {
                    return true;
                }
            } else {
                match b.get(i + 1) {
                    Some(&b'#') => return true,
                    Some(c) if c.is_ascii_alphabetic() => {
                        let mut j = i + 2;
                        while j < b.len() && b[j].is_ascii_alphanumeric() {
                            j += 1;
                        }
                        if b.get(j) != Some(&b'=') {
                            return true;
                        }
                        i = j;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    false
}

fn has_encoded_brace(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'&' {
            i += 1;
            continue;
        }
        if b.get(i + 1) == Some(&b'#') {
            let (radix, mut j) = match b.get(i + 2) {
                Some(b'x' | b'X') => (16u32, i + 3),
                _ => (10u32, i + 2),
            };
            let start = j;
            let mut val: u32 = 0;
            while j < b.len() {
                let d = match radix {
                    16 => (b[j] as char).to_digit(16),
                    _ => (b[j] as char).to_digit(10),
                };
                let Some(d) = d else { break };
                val = val.saturating_mul(radix).saturating_add(d);
                j += 1;
            }
            if j > start && matches!(val, 123 | 125) {
                return true;
            }
            i += 1;
            continue;
        }
        let rest = &b[i + 1..];
        if ["lbrace;", "rbrace;", "lcub;", "rcub;"]
            .iter()
            .any(|name| rest.get(..name.len()).is_some_and(|head| head.eq_ignore_ascii_case(name.as_bytes())))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn url_attr_ok(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase();
    if v.chars().any(|c| c.is_control() || c.is_whitespace()) || v.contains('\\') {
        return false;
    }
    if contains_url_char_ref(&v) {
        return false;
    }
    if v.starts_with('#') {
        return true;
    }
    // Entities (`&#106;avascript:`) only matter where a scheme could hide; a picture host's
    // signed links (`?ex=…&hm=…`) legitimately carry `&`.
    if v.contains('&') && !v.starts_with("https://") {
        return false;
    }
    if let Some(rest) = v.strip_prefix("data:image/") {
        return ["png", "jpeg", "gif", "webp", "avif"].iter().any(|t| rest.starts_with(&format!("{t};")));
    }
    if let Some(rest) = v.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        return ALLOWED_ASSET_HOSTS.iter().any(|h| h.strip_prefix("https://") == Some(host));
    }
    false
}

/// Checks whether a `{token}` is allowed by built-in event vars, widget-specific vars, or custom fields.
pub fn is_allowed_custom_token(token: &str, custom_keys: &HashSet<String>, extra_builtin_vars: &[&str]) -> bool {
    KNOWN_VARS.contains(&token) || extra_builtin_vars.contains(&token) || custom_keys.contains(token)
}

/// Reads custom HTML the way a browser splits it into tags, text and `<style>` blocks, and
/// refuses what could run code, navigate, fetch or break out of a token's context. The
/// overlay's sandbox page enforces the same rules on the parsed document; this is the
/// early, explained refusal at save time.
pub fn check_custom_html(
    html: &str,
    custom_keys: &HashSet<String>,
    extra_builtin_vars: &[&str],
    css_prefix: &str,
    subject: &str,
) -> Result<(), CustomCodeError> {
    let chars: Vec<char> = html.chars().collect();
    let lower: Vec<char> = html.to_ascii_lowercase().chars().collect();
    let mut i = 0;
    let mut text = String::new();
    let flush_text = |text: &mut String| -> Result<(), CustomCodeError> {
        if has_encoded_brace(text) {
            return Err(CustomCodeError::Html("can't use HTML character references for '{' or '}'".into()));
        }
        for tok in tokens_in(text) {
            if !is_allowed_custom_token(&tok, custom_keys, extra_builtin_vars) {
                return Err(CustomCodeError::UnknownToken(tok));
            }
        }
        text.clear();
        Ok(())
    };
    while i < chars.len() {
        if chars[i] != '<' {
            text.push(chars[i]);
            i += 1;
            continue;
        }
        let rest: String = lower[i..chars.len().min(i + 9)].iter().collect();
        if rest.starts_with("<!--") {
            // HTML5 abruptly closes `<!-->` and `<!--->` and accepts `--!>` as a comment end.
            // Refuse all three so comment boundaries cannot desync from the browser parser.
            if chars.get(i + 4) == Some(&'>') || (chars.get(i + 4) == Some(&'-') && chars.get(i + 5) == Some(&'>')) {
                return Err(CustomCodeError::Html("can't use '<!-->' or '<!--->' comments".into()));
            }
            let mut j = i + 4;
            let end = loop {
                if j + 3 <= chars.len() && chars[j..j + 3] == ['-', '-', '>'] {
                    break j + 3;
                }
                if j + 4 <= chars.len() && chars[j..j + 4] == ['-', '-', '!', '>'] {
                    return Err(CustomCodeError::Html("can't use '--!>' to close a comment".into()));
                }
                if j >= chars.len() {
                    return Err(CustomCodeError::Html("has a comment that never closes".into()));
                }
                j += 1;
            };
            i = end;
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            let Some(end) = (i..chars.len()).find(|&j| chars[j] == '>') else {
                return Err(CustomCodeError::Html("has markup that never closes".into()));
            };
            i = end + 1;
            continue;
        }
        let next = chars.get(i + 1).copied().unwrap_or(' ');
        if !(next.is_ascii_alphabetic() || (next == '/' && chars.get(i + 2).is_some_and(char::is_ascii_alphabetic))) {
            text.push('<');
            i += 1;
            continue;
        }
        flush_text(&mut text)?;
        let closing = next == '/';
        i += if closing { 2 } else { 1 };
        let start = i;
        while i < chars.len() && !(is_html5_whitespace(chars[i]) || chars[i] == '/' || chars[i] == '>') {
            i += 1;
        }
        let tag: String = lower[start..i].iter().collect();
        if tag.contains('{') {
            return Err(CustomCodeError::Html("can't put a {token} in a tag name".into()));
        }
        if BANNED_TAGS.contains(&tag.as_str()) {
            return Err(CustomCodeError::Html(format!("can't use <{tag}>: custom {subject} are HTML and CSS only")));
        }
        // Attributes.
        let mut attrs: Vec<(String, String)> = Vec::new();
        loop {
            while i < chars.len() && (is_html5_whitespace(chars[i]) || chars[i] == '/') {
                i += 1;
            }
            if i >= chars.len() {
                return Err(CustomCodeError::Html("has a tag that never closes".into()));
            }
            if chars[i] == '>' {
                i += 1;
                break;
            }
            let astart = i;
            while i < chars.len() && !(is_html5_whitespace(chars[i]) || matches!(chars[i], '=' | '>' | '/')) {
                i += 1;
            }
            let aname: String = lower[astart..i].iter().collect();
            if aname.contains('{') || aname.is_empty() {
                return Err(CustomCodeError::Html("can't put a {token} where an attribute name goes".into()));
            }
            while i < chars.len() && is_html5_whitespace(chars[i]) {
                i += 1;
            }
            let mut value = String::new();
            if chars.get(i) == Some(&'=') {
                i += 1;
                while i < chars.len() && is_html5_whitespace(chars[i]) {
                    i += 1;
                }
                match chars.get(i) {
                    Some(&q) if q == '"' || q == '\'' => {
                        i += 1;
                        let vstart = i;
                        while i < chars.len() && chars[i] != q {
                            i += 1;
                        }
                        if i >= chars.len() {
                            return Err(CustomCodeError::Html("has an attribute that never closes".into()));
                        }
                        value = chars[vstart..i].iter().collect();
                        i += 1;
                    }
                    _ => {
                        let vstart = i;
                        while i < chars.len() && !is_html5_whitespace(chars[i]) && chars[i] != '>' {
                            i += 1;
                        }
                        value = chars[vstart..i].iter().collect();
                    }
                }
            }
            attrs.push((aname, value));
        }
        if closing {
            continue;
        }
        for (aname, value) in &attrs {
            if aname.starts_with("on")
                || matches!(aname.as_str(), "srcdoc" | "formaction" | "action" | "http-equiv" | "ping" | "srcset")
            {
                return Err(CustomCodeError::Html(format!("can't use the \"{aname}\" attribute")));
            }
            if URL_ATTRS.contains(&aname.as_str()) {
                if !tokens_in(value).is_empty() {
                    return Err(CustomCodeError::Html(format!("can't put a {{token}} in \"{aname}\"")));
                }
                if !url_attr_ok(value) {
                    return Err(CustomCodeError::Html(format!(
                        "\"{aname}\" can only be a #anchor, a data:image/ picture or an allowed picture host"
                    )));
                }
                continue;
            }
            if aname == "style" {
                if contains_html_char_ref(value) {
                    return Err(CustomCodeError::Html(
                        "can't use HTML character references in a style attribute".into(),
                    ));
                }
                if !tokens_in(value).is_empty() {
                    return Err(CustomCodeError::Html("can't put a {token} in a style attribute".into()));
                }
                check_css(&format!("{css_prefix} style attribute"), &format!("x{{{value}}}"))
                    .map_err(CustomCodeError::Css)?;
                continue;
            }
            if has_encoded_brace(value) {
                return Err(CustomCodeError::Html("can't use HTML character references for '{' or '}'".into()));
            }
            for tok in tokens_in(value) {
                if !token_attr_ok(aname) {
                    return Err(CustomCodeError::Html(format!(
                        "can only put a {{token}} in text or in alt, title, aria-label and data-* (not \"{aname}\")"
                    )));
                }
                if !is_allowed_custom_token(&tok, custom_keys, extra_builtin_vars) {
                    return Err(CustomCodeError::UnknownToken(tok));
                }
            }
        }
        if tag == "style" {
            let close = (i..chars.len()).find(|&j| {
                lower[j..].starts_with(&['<', '/', 's', 't', 'y', 'l', 'e'])
                    && chars.get(j + 7).is_none_or(|&c| is_html5_whitespace(c) || matches!(c, '/' | '>'))
            });
            let end = close.unwrap_or(chars.len());
            let css: String = chars[i..end].iter().collect();
            // A `<` in a style's text: inside <svg> the browser reads it as a tag (a picture or a
            // frame), which this checker took for CSS text. CSS needs none.
            if css.contains('<') {
                return Err(CustomCodeError::Html("can't put a < inside <style>".into()));
            }
            if contains_html_char_ref(&css) {
                return Err(CustomCodeError::Html("can't use HTML character references inside <style>".into()));
            }
            check_css(&format!("{css_prefix} <style>"), &css).map_err(CustomCodeError::Css)?;
            i = end;
        }
    }
    flush_text(&mut text)
}

/// Resolves custom field overrides on top of field defaults.
pub fn resolve_custom_fields(
    fields: &[CustomField],
    field_values: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for f in fields {
        let val = field_values.get(&f.key).unwrap_or(&f.default).clone();
        out.insert(f.key.clone(), val);
    }
    out
}

/// Caps custom variable values passed to the sandbox frame at [`MAX_CUSTOM_VAR_CHARS`].
pub fn cap_custom_vars(vars: Vars) -> Vars {
    vars.into_iter().map(|(k, v)| (k, v.chars().take(MAX_CUSTOM_VAR_CHARS).collect::<String>())).collect()
}

impl CustomCode {
    /// Parses a widget `config.custom` JSON value with whole-sentence field errors.
    pub fn from_value(custom: &Value) -> Result<Self, String> {
        let Some(obj) = custom.as_object() else {
            return Err("config.custom: must be an object.".into());
        };
        let enabled = match obj.get("enabled") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("config.custom.enabled: must be true or false.".into()),
        };
        let html = match obj.get("html") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err("config.custom.html: must be text.".into()),
        };
        let css = match obj.get("css") {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err("config.custom.css: must be text.".into()),
        };
        let fields = match obj.get("fields") {
            None => Vec::new(),
            Some(Value::Array(arr)) => {
                if arr.len() > MAX_CUSTOM_FIELDS {
                    return Err(format!("config.custom.fields: can have at most {MAX_CUSTOM_FIELDS} custom fields."));
                }
                let mut out = Vec::with_capacity(arr.len());
                for (i, item) in arr.iter().enumerate() {
                    let f = serde_json::from_value::<CustomField>(item.clone())
                        .map_err(|e| format!("config.custom.fields[{i}]: invalid field definition ({e})."))?;
                    out.push(f);
                }
                out
            }
            Some(_) => return Err("config.custom.fields: must be a list of custom fields.".into()),
        };
        let field_values = match obj.get("field_values") {
            None => BTreeMap::new(),
            Some(Value::Object(map)) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            Some(_) => return Err("config.custom.field_values: must be an object.".into()),
        };
        Ok(CustomCode { enabled, html, css, fields, field_values })
    }

    /// Validates HTML/CSS limits, field schema, field overrides, and safe HTML/CSS rules.
    pub fn validate(
        &self,
        extra_builtin_vars: &[&str],
        css_path: &str,
        html_css_prefix: &str,
        subject: &str,
    ) -> Result<HashSet<String>, CustomCodeError> {
        check_custom_html_size(&self.html)?;
        check_css(css_path, &self.css).map_err(CustomCodeError::Css)?;
        let custom_keys = validate_custom_fields(&self.fields, &self.field_values, extra_builtin_vars)?;
        check_custom_html(&self.html, &custom_keys, extra_builtin_vars, html_css_prefix, subject)?;
        Ok(custom_keys)
    }

    /// Builds a sandbox render payload with resolved field values and capped vars.
    pub fn render_payload(&self, vars: Vars) -> CustomRender {
        CustomRender {
            html: self.html.clone(),
            css: self.css.clone(),
            fields: resolve_custom_fields(&self.fields, &self.field_values),
            vars: cap_custom_vars(vars),
        }
    }
}

fn format_widget_custom_error(e: CustomCodeError) -> String {
    match e {
        CustomCodeError::HtmlTooLong => {
            format!("config.custom.html: custom HTML can be up to {MAX_CUSTOM_HTML} characters.")
        }
        CustomCodeError::Css(msg) => {
            if msg.ends_with('.') {
                msg
            } else {
                format!("{msg}.")
            }
        }
        CustomCodeError::Schema(reason) => format!("config.custom.fields: {reason}."),
        CustomCodeError::FieldValue(reason) => format!("config.custom.field_values: {reason}."),
        CustomCodeError::Html(reason) => format!("config.custom.html: {reason}."),
        CustomCodeError::UnknownToken(tok) => format!("config.custom.html: unknown token '{{{tok}}}'."),
    }
}

/// Validates a widget's `config.custom` object using the alert custom-code rules.
pub fn validate_widget_custom(custom: &Value, extra_builtin_vars: &[&str]) -> Check {
    let parsed = CustomCode::from_value(custom)?;
    parsed
        .validate(extra_builtin_vars, "config.custom.css", "config.custom.html", "widgets")
        .map(|_| ())
        .map_err(format_widget_custom_error)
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

    #[test]
    fn widget_custom_code_accepts_safe_markup_fields_and_render_payload() {
        let valid = json!({
            "enabled": true,
            "html": "<!-- note --><div class=\"card\" data-who=\"{name}\" title=\"{badge_label}\"><span>{title}</span><b>{amount|default:\"0\"}</b><img src=\"https://cdn.discordapp.com/a/b.png?ex=1&hm=2\" alt=\"{name}\"><img src=\"data:image/png;base64,AAAA\" alt=\"\"><style>.card{color:#fff}</style>{{literal}}</div>",
            "css": ".card { border: 2px solid var(--field-badge_color); background: url(\"data:image/png;base64,AAAA\"); }",
            "fields": [
                { "key": "badge_label", "label": "Badge label", "type": "text", "default": "VIP" },
                { "key": "badge_color", "label": "Badge colour", "type": "color", "default": "#33d4ff" },
                { "key": "glow_px", "label": "Glow", "type": "number", "default": 12, "min": 0, "max": 40 },
                { "key": "show_icon", "label": "Show icon", "type": "toggle", "default": true },
                { "key": "align_mode", "label": "Align", "type": "select", "default": "left", "options": ["left", "center"] }
            ],
            "field_values": {
                "badge_label": "Founder",
                "glow_px": 24,
                "align_mode": "center"
            }
        });
        validate_widget_custom(&valid, &["title"]).unwrap();
        validate_widget_custom(&json!({}), &[]).unwrap();
        validate_widget_custom(&json!({ "enabled": false, "html": "<p>{name}</p>" }), &[]).unwrap();

        let parsed = CustomCode::from_value(&valid).unwrap();
        let mut vars = Vars::new();
        vars.insert("name".into(), "w".repeat(MAX_CUSTOM_VAR_CHARS + 500));
        let payload = parsed.render_payload(vars);
        assert_eq!(payload.fields.get("badge_label"), Some(&json!("Founder")));
        assert_eq!(payload.fields.get("badge_color"), Some(&json!("#33d4ff")));
        assert_eq!(payload.fields.get("glow_px"), Some(&json!(24)));
        assert_eq!(payload.fields.get("show_icon"), Some(&json!(true)));
        assert_eq!(payload.fields.get("align_mode"), Some(&json!("center")));
        assert_eq!(payload.vars["name"].chars().count(), MAX_CUSTOM_VAR_CHARS);
    }

    #[test]
    fn widget_custom_code_rejects_scripts_handlers_fetches_oversize_and_bad_fields() {
        let assert_err_prefix = |custom: Value, prefix: &str| {
            let err = validate_widget_custom(&custom, &[]).unwrap_err();
            assert!(err.starts_with(prefix), "expected {prefix}..., got: {err}");
            assert!(err.ends_with('.'), "expected whole sentence ending in period: {err}");
        };

        // Shape / type checks.
        assert_err_prefix(json!("bad"), "config.custom:");
        assert_err_prefix(json!([]), "config.custom:");
        assert_err_prefix(json!({ "enabled": "yes" }), "config.custom.enabled:");
        assert_err_prefix(json!({ "html": 123 }), "config.custom.html:");
        assert_err_prefix(json!({ "html": null }), "config.custom.html:");
        assert_err_prefix(json!({ "css": 123 }), "config.custom.css:");
        assert_err_prefix(json!({ "css": null }), "config.custom.css:");
        assert_err_prefix(json!({ "fields": {} }), "config.custom.fields:");
        assert_err_prefix(
            json!({ "fields": [{ "key": "x", "label": "X", "type": "bogus" }] }),
            "config.custom.fields[0]:",
        );
        assert_err_prefix(json!({ "field_values": [] }), "config.custom.field_values:");

        // Unsafe HTML even when disabled.
        for bad_html in [
            "<script>alert(1)</script>",
            "<svg><script>fetch('https://evil.example')</script></svg>",
            "<div onclick=\"x()\">hi</div>",
            "<DIV ONMOUSEOVER=x>hi</DIV>",
            "<img src=\"data:,\" onerror=\"location.replace('https://evil.example/')\">",
            "<iframe src=\"https://evil.example\"></iframe>",
            "<object data=\"x\"></object>",
            "<form action=\"https://evil.example\"><button>go</button></form>",
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<base href=\"https://evil.example/\">",
            "<a href=\"javascript:alert(1)\">x</a>",
            "<a href=\"&#106;avascript:alert(1)\">x</a>",
            "<img src=\"https://evil.example/p.gif\">",
            "<img src=\"data:image/svg+xml,<svg onload=alert(1)>\">",
            "<audio src=\"data:audio/wav;base64,AAAA\"></audio>",
            "<svg><animate attributeName=\"href\" values=\"javascript:1\"/></svg>",
            "<div style=\"background:url(https://evil.example/a.png)\">x</div>",
            "<style>@import url(https://evil.example/a.css);</style>",
            "<style>.a{background:u\\72l(https://evil.example/a.png)}</style>",
            "<svg><style><img src=\"https://cdn.discordapp.com/x.png\"></style></svg>",
            "<div class=\"{name}\">x</div>",
            "<img src=\"{message}\">",
            "<div style=\"color:{message}\">x</div>",
            "<div {name}>x</div>",
            "<div>{bogus}</div>",
        ] {
            let err = validate_widget_custom(&json!({ "enabled": false, "html": bad_html }), &[]).unwrap_err();
            assert!(err.starts_with("config.custom.html"), "{bad_html} -> {err}");
            assert!(err.ends_with('.'), "{bad_html} -> {err}");
        }

        // CSS url() fetches and @import / expression.
        for bad_css in [
            "@import url(https://evil.example/a.css);",
            "div{background:url(https://tracker.test/p.gif)}",
            "div{background:u\\72l(https://t.test/p.gif)}",
            ".x{content:\"/*\"} .y{background:url(https://tracker.test/p.gif)} /* */",
            "div{width:expression(alert(1))}",
        ] {
            assert_err_prefix(json!({ "enabled": true, "css": bad_css }), "config.custom.css:");
        }

        // Size caps: html > 20,000 chars, html > 80,000 bytes, css > 20,000 chars.
        assert_err_prefix(json!({ "enabled": true, "html": "x".repeat(MAX_CUSTOM_HTML + 1) }), "config.custom.html:");
        assert_err_prefix(
            json!({ "enabled": true, "html": "😀".repeat((MAX_CUSTOM_HTML_BYTES / 4) + 1) }),
            "config.custom.html:",
        );
        assert_err_prefix(json!({ "enabled": true, "css": "a".repeat(MAX_CSS + 1) }), "config.custom.css:");

        // Field schema and undeclared / mismatched field_values.
        assert_err_prefix(
            json!({ "fields": [{ "key": "name", "label": "Name", "type": "text", "default": "hi" }] }),
            "config.custom.fields:",
        );
        assert_err_prefix(
            json!({ "fields": [{ "key": "badge_color", "label": "Colour", "type": "color", "default": "red" }] }),
            "config.custom.fields:",
        );
        assert_err_prefix(
            json!({
                "fields": [{ "key": "badge_label", "label": "Label", "type": "text", "default": "VIP" }],
                "field_values": { "undeclared": "oops" }
            }),
            "config.custom.field_values:",
        );
        assert_err_prefix(
            json!({
                "fields": [{ "key": "glow_px", "label": "Glow", "type": "number", "default": 10, "min": 0, "max": 20 }],
                "field_values": { "glow_px": 25 }
            }),
            "config.custom.field_values:",
        );
    }

    #[test]
    fn layer_config_validates_optional_custom_object() {
        validate(&json!({
            "type": "text",
            "text": "Starting soon",
            "custom": {
                "enabled": true,
                "html": "<div class=\"t\">{text} <span>{time}</span></div>",
                "css": ".t { color: #eef0f4; }",
                "fields": [],
                "field_values": {}
            }
        }))
        .unwrap();
        validate(&json!({ "type": "text", "text": "Hi", "custom": null })).unwrap();
        assert!(
            validate(&json!({
                "type": "text",
                "text": "Hi",
                "custom": { "enabled": true, "html": "<script>alert(1)</script>" }
            }))
            .unwrap_err()
            .starts_with("config.custom.html")
        );
    }

    #[test]
    fn regression_css_newline_preprocessing_and_desync() {
        for sneaky in [
            "div{background:u\\72\r\nl(https://t.test/p.gif)}",
            "div{background:u\\72\rl(https://t.test/p.gif)}",
            "div{background:u\\72\x0cl(https://t.test/p.gif)}",
            ".x{content:\"a\\\r\n/*\"} .y{background:url(https://t.test/p.gif)} /* */",
            ".x{content:\"a\r\"/*\"} .y{background:url(https://t.test/p.gif)} /* */",
            ".x{content:\"a\x0c\"/*\"} .y{background:url(https://t.test/p.gif)} /* */",
        ] {
            assert!(check_css("css", sneaky).is_err(), "expected css rejection for {sneaky:?}");
        }
    }

    #[test]
    fn regression_html_comments_reject_abrupt_and_bang_closers() {
        for bad in [
            "<!--><script>alert(1)</script><!-- -->",
            "<!---><script>alert(1)</script><!-- -->",
            "<!-- ok --!><script>alert(1)</script><!-- -->",
            "<!-->",
            "<!--->",
            "<!-- note --!>",
        ] {
            let err = validate_widget_custom(&json!({ "enabled": true, "html": bad }), &[]).unwrap_err();
            assert!(err.starts_with("config.custom.html:"), "{bad} -> {err}");
        }
        for ok in ["<!----><div>{name}</div>", "<!-- ---><div>{name}</div>"] {
            validate_widget_custom(&json!({ "enabled": true, "html": ok }), &[])
                .unwrap_or_else(|e| panic!("expected ok for {ok:?}: {e}"));
        }
    }

    #[test]
    fn regression_style_close_requires_html5_boundary_char() {
        for bad in [
            "<style></stylex>.a{background:url(https://evil.example/a.png)}</style>",
            "<style>/*</stylefoo*/</style><script>alert(1)</script>",
            "<style>.a{color:#fff}</style",
        ] {
            let err = validate_widget_custom(&json!({ "enabled": true, "html": bad }), &[]).unwrap_err();
            assert!(err.starts_with("config.custom."), "{bad} -> {err}");
        }
        for ok in [
            "<style>.a{color:#fff}</style >",
            "<style>.a{color:#fff}</style\n>",
            "<style>.a{color:#fff}</style\t>",
            "<style>.a{color:#fff}</style\x0c>",
            "<style>.a{color:#fff}</style\r>",
            "<style>.a{color:#fff}</style/>",
        ] {
            validate_widget_custom(&json!({ "enabled": true, "html": ok }), &[])
                .unwrap_or_else(|e| panic!("expected ok for {ok:?}: {e}"));
        }
    }

    #[test]
    fn regression_char_refs_srcset_and_encoded_braces() {
        for bad in [
            "<div style=\"background:&#x75;rl(https://evil.example/a.png)\">x</div>",
            "<div style=\"background:&NewLine;url(https://evil.example/a.png)\">x</div>",
            "<style>.a{background:&#x75;rl(https://evil.example/a.png)}</style>",
            "<svg><style>.a{background:&#x75;rl(https://evil.example/a.png)}</style></svg>",
            "<svg><style>.a{background:&NewLine;url(https://evil.example/a.png)}</style></svg>",
            "<a href=\"#&#10;\">x</a>",
            "<a href=\"#&colon;\">x</a>",
            "<img src=\"https://cdn.discordapp.com/a&#10;b.png\">",
            "<img src=\"https://cdn.discordapp.com/a&NewLine;b.png\">",
            "<img src=\"https://cdn.discordapp.com/a.png?ex=1&#10;hm=2\">",
            "<img src=\"https://cdn.discordapp.com/a.png?ex=1&NewLine;hm=2\">",
            "<img srcset=\"https://cdn.discordapp.com/a.png\">",
            "<img srcset=\"https://cdn.discordapp.com/a.png,https://evil.example/b.png\">",
            "<p>&#123;bogus&#125;</p>",
            "<p>&#0123;bogus&#0125;</p>",
            "<p>&#x7b;bogus&#x7d;</p>",
            "<p>&lbrace;bogus&rbrace;</p>",
            "<p>&lcub;bogus&rcub;</p>",
            "<div title=\"&#123;bogus&#125;\">x</div>",
            "<div class=\"&#123;name&#125;\">x</div>",
            "<div data-x=\"&lbrace;bogus&rbrace;\">x</div>",
        ] {
            let err = validate_widget_custom(&json!({ "enabled": true, "html": bad }), &[]).unwrap_err();
            assert!(err.starts_with("config.custom."), "{bad} -> {err}");
        }
    }

    #[test]
    fn regression_tokens_in_does_not_skip_and_is_linear() {
        let err = validate_widget_custom(&json!({ "enabled": true, "html": "<p>{ {bogus}</p>" }), &[]).unwrap_err();
        assert_eq!(err, "config.custom.html: unknown token '{bogus}'.");
        for bad in [
            "<p>{foo {bogus}</p>",
            "<p>{ {name} {bogus}</p>",
            "<div title=\"{ {bogus}\">x</div>",
            "<div class=\"{ {name}\">x</div>",
        ] {
            assert!(
                validate_widget_custom(&json!({ "enabled": true, "html": bad }), &[]).is_err(),
                "expected rejection for {bad}"
            );
        }
        let t = std::time::Instant::now();
        let _ = validate_widget_custom(&json!({ "enabled": true, "html": "{a|".repeat(6_000) }), &[]);
        let _ = validate_widget_custom(&json!({ "enabled": true, "html": "{a ".repeat(6_000) }), &[]);
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
    }

    #[test]
    fn regression_custom_fields_reject_widget_live_token_collisions() {
        let err = validate_widget_custom(
            &json!({
                "fields": [{ "key": "title", "label": "Title", "type": "text", "default": "hi" }]
            }),
            &["title", "current"],
        )
        .unwrap_err();
        assert!(err.starts_with("config.custom.fields:"), "{err}");
    }

    #[test]
    fn regression_brand_layer_rejects_custom_code() {
        let brand_err = validate(&json!({
            "type": "brand",
            "variant": "mark",
            "custom": { "enabled": true, "html": "<p>{name}</p>" }
        }))
        .unwrap_err();
        assert_eq!(brand_err, "config.custom: the Ferrocast mark layer doesn't take custom code.");

        let brand_disabled_err = validate(&json!({
            "type": "brand",
            "custom": {}
        }))
        .unwrap_err();
        assert_eq!(brand_disabled_err, "config.custom: the Ferrocast mark layer doesn't take custom code.");

        validate(&json!({ "type": "brand", "variant": "mark", "custom": null })).unwrap();
    }

    #[test]
    fn regression_html5_whitespace_and_url_css_comments() {
        let custom_keys = HashSet::new();
        for bad in [
            "<div title=\u{00a0}\"><style>body{content:'/*';background:url('https://evil.test/ping.png');content:'*/'}</style><script>alert(1)</script><span a=\">",
            "<div title=\u{000b}\"><script>alert(1)</script><span a=\">",
            "<div title=\u{2003}'><script>alert(1)</script><span a='>",
            "<div title=\u{00a0}x onclick=alert(1)></div>",
            "<div\u{00a0}onclick=alert(1)></div>",
            "<script\u{000c}>alert(1)</script>",
        ] {
            // Note: `<div\u{00a0}onclick=alert(1)>` parses in HTML5 as tag `<div\u{00a0}onclick=alert(1)>` with no attrs;
            // the `title=\u{00a0}"` / `title=\u{000b}"` / `title=\u{2003}'` / `title=\u{00a0}x onclick=` / `<script\x0c>` cases must all fail!
            if bad.starts_with("<div\u{00a0}") {
                // Tag name contains NBSP: harmless unknown tag in HTML5, no `onclick` attribute parsed.
                assert!(check_custom_html(bad, &custom_keys, &[], "custom", "alerts").is_ok());
            } else {
                assert!(
                    check_custom_html(bad, &custom_keys, &[], "custom", "alerts").is_err(),
                    "expected rejection for {bad:?}"
                );
            }
        }
        // Unquoted url(...) cannot swallow a trailing fetch inside a fake `/* ... */` comment,
        // including escaped `url(` names, escaped slashes (`\/*`), or hash/at-keyword lookalikes.
        for bad_css in [
            "a{background:url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png)*/}",
            "a{background:url(data:image/png;base64,AAA /* ) ; background: url(https://evil.test/ping.png) */)}",
            "a{background:u\\72l(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);/* */}",
            "a{background:\\75rl(data:image/png;base64,AA/*);background:url(https://evil.test/ping.png)/* */}",
            "a{background:u\\72 l(data:image/png;base64,AA/*);background:url(https://evil.test/ping.png)/* */}",
            "a{x:\\/*;background:url(https://evil.test/ping.png);y:*/}",
            "a{x:10\\/*;background:url(https://evil.test/ping.png);y:*/}",
            "a{x:#url(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
            "a{x:@url(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
            "a{x:#\\75rl(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
        ] {
            assert!(check_css("css", bad_css).is_err(), "expected rejection for {bad_css}");
        }
        // Quoted data:image URLs, escaped-backslash real comments, and escaped quoted url() stay valid.
        check_css("css", "a{background:url(\"data:image/png;base64,AAA\" /* comment */)}").unwrap();
        check_css("css", "a{background:u\\72l(\"data:image/png;base64,AAA\" /* comment */)}").unwrap();
        check_css("css", "a{x:\\\\/*;background:url(https://evil.test/ping.png);y:*/}").unwrap();
    }
}
