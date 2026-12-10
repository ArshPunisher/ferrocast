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

use crate::html_entities::{decode_html_attr_entities, escape_html_attr};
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

/// The one allowed host that serves fonts, not pictures (see the sandbox `img-src`).
const FONT_ASSET_HOST: &str = "https://fonts.gstatic.com";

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

fn is_css_non_ascii_ident(c: char) -> bool {
    c == '\u{00B7}'
        || ('\u{00C0}'..='\u{00D6}').contains(&c)
        || ('\u{00D8}'..='\u{00F6}').contains(&c)
        || ('\u{00F8}'..='\u{037D}').contains(&c)
        || ('\u{037F}'..='\u{1FFF}').contains(&c)
        || matches!(c, '\u{200C}' | '\u{200D}' | '\u{203F}' | '\u{2040}')
        || ('\u{2070}'..='\u{218F}').contains(&c)
        || ('\u{2C00}'..='\u{2FEF}').contains(&c)
        || ('\u{3001}'..='\u{D7FF}').contains(&c)
        || ('\u{F900}'..='\u{FDCF}').contains(&c)
        || ('\u{FDF0}'..='\u{FFFD}').contains(&c)
        || c >= '\u{10000}'
}

fn is_css_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || is_css_non_ascii_ident(c)
}

fn starts_valid_css_escape(chars: &[char], i: usize) -> bool {
    chars.get(i) == Some(&'\\') && chars.get(i + 1).is_some_and(|&n| n != '\n')
}

fn decode_css_hex(hex: &str) -> char {
    u32::from_str_radix(hex, 16).ok().filter(|&n| n > 0).and_then(char::from_u32).unwrap_or('\u{FFFD}')
}

fn read_css_escape_raw(chars: &[char], i: &mut usize, raw_out: &mut String) -> Option<char> {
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
    Some(decode_css_hex(&hex))
}

fn consume_css_ident(chars: &[char], i: &mut usize, raw_out: &mut String) -> String {
    let mut decoded = String::new();
    while *i < chars.len() {
        if let Some(ch) = read_css_escape_raw(chars, i, raw_out) {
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

/// True when the last characters of `out` end a number (`1`, `1.5`, `-2`), not an identifier
/// that merely ends in a digit (`a1`, `#1`, `a-1`).
fn css_ends_with_number(out: &str) -> bool {
    let mut back = out.chars().rev().peekable();
    let mut digits = 0;
    while let Some(&c) = back.peek() {
        if c.is_ascii_digit() {
            digits += 1;
        } else if c != '.' {
            break;
        }
        back.next();
    }
    if digits == 0 {
        return false;
    }
    match back.next() {
        None => true,
        Some('-') => !back.next().is_some_and(|c| is_css_ident_char(c) || c == '\\'),
        Some(c) => !(is_css_ident_char(c) || matches!(c, '#' | '@' | '\\')),
    }
}

/// Whether removing a comment would glue the text before it to the text after it into different
/// tokens (CSS Syntax 3, "serialization needs a comment"): identifier, number or hash followed by
/// an identifier, number, `-`, `(` or `%`, and the like. Anywhere else the comment just vanishes,
/// so `a/**/:hover` and `div/**/.card` stay the selectors they were.
fn comment_needs_space(out: &str, next: Option<char>) -> bool {
    let (Some(last), Some(next)) = (out.chars().last(), next) else {
        return false;
    };
    let next_ident_start = next.is_ascii_alphabetic() || next == '_' || next == '\\' || is_css_non_ascii_ident(next);
    let ident_like_end = is_css_ident_char(last);
    if ident_like_end && (next_ident_start || next.is_ascii_digit() || next == '-') {
        return true;
    }
    if ident_like_end && next == '(' && !css_ends_with_number(out) {
        return true;
    }
    if css_ends_with_number(out) && matches!(next, '%' | '.') {
        return true;
    }
    if matches!(last, '#' | '@') && (next_ident_start || next.is_ascii_digit() || next == '-') {
        return true;
    }
    if matches!(last, '.' | '+') && next.is_ascii_digit() {
        return true;
    }
    (last == '/' && next == '*')
        || (next == '>' && out.ends_with("--"))
        || (last == '!' && next == '-' && out.ends_with("<!"))
}

fn strip_css_comments(preprocessed: &str, join: bool) -> String {
    let chars: Vec<char> = preprocessed.chars().collect();
    let mut out = String::with_capacity(preprocessed.len());
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            out.push(c);
            i += 1;
            if c == '\\' {
                if i < chars.len() {
                    if chars[i].is_ascii_hexdigit() {
                        let mut hex_len = 0;
                        while hex_len < 6 && i < chars.len() && chars[i].is_ascii_hexdigit() {
                            out.push(chars[i]);
                            i += 1;
                            hex_len += 1;
                        }
                        if i < chars.len() && matches!(chars[i], ' ' | '\t' | '\n') {
                            out.push(chars[i]);
                            i += 1;
                        }
                    } else {
                        out.push(chars[i]);
                        i += 1;
                    }
                }
            } else if c == q || c == '\n' {
                quote = None;
            }
            continue;
        }
        if c == '"' || c == '\'' {
            quote = Some(c);
            out.push(c);
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            let mut j = i + 2;
            let mut closed = false;
            while j + 1 < chars.len() {
                if chars[j] == '*' && chars[j + 1] == '/' {
                    j += 2;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                if !join && comment_needs_space(&out, chars.get(j).copied()) {
                    out.push(' ');
                }
                i = j;
            } else {
                // Keep unclosed `/*` so the canonical output check rejects it.
                out.push('/');
                out.push('*');
                i += 2;
            }
        } else if chars.get(i..i + 4) == Some(&['<', '!', '-', '-']) {
            for &ch in &chars[i..i + 4] {
                out.push(ch);
            }
            i += 4;
        } else if c == '#' || c == '@' || c.is_ascii_digit() {
            if c.is_ascii_digit() {
                while i < chars.len() && chars[i].is_ascii_digit() {
                    out.push(chars[i]);
                    i += 1;
                }
                if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()) {
                    out.push('.');
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        out.push(chars[i]);
                        i += 1;
                    }
                }
            } else {
                out.push(c);
                i += 1;
            }
            consume_css_ident(&chars, &mut i, &mut out);
        } else if is_css_ident_char(c) || starts_valid_css_escape(&chars, i) {
            let ident = consume_css_ident(&chars, &mut i, &mut out);
            if ident == "url" && chars.get(i) == Some(&'(') {
                out.push('(');
                i += 1;
                let mut j = i;
                while j < chars.len() && matches!(chars[j], ' ' | '\t' | '\n') {
                    j += 1;
                }
                if !matches!(chars.get(j), Some(&'"' | &'\'')) {
                    while i < chars.len() {
                        let u = chars[i];
                        out.push(u);
                        i += 1;
                        if u == '\\' {
                            if i < chars.len() && chars[i] != '\n' {
                                out.push(chars[i]);
                                i += 1;
                            }
                        } else if u == ')' {
                            break;
                        }
                    }
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// The hex escape that re-serializes a character that would otherwise break a CSS string token
/// (a raw newline or quote ends or confuses the string; a backslash starts an escape). The
/// trailing space is part of the escape, so any following character is safe.
fn css_string_escape(c: char) -> Option<&'static str> {
    match c {
        '\n' | '\r' | '\x0c' => Some("\\A "),
        '"' => Some("\\22 "),
        '\'' => Some("\\27 "),
        '\\' => Some("\\5C "),
        _ => None,
    }
}

/// Decodes CSS escapes. With `keep_string_escapes`, escapes inside a string token that decode to a
/// newline, quote or backslash are written back as the matching [`css_string_escape`] instead of the
/// raw character, so the canonical text is still one valid string token for a browser.
fn decode_css_escapes(input: &str, keep_string_escapes: bool) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' {
            let c = chars[i];
            match quote {
                Some(q) if c == q || c == '\n' => quote = None,
                None if c == '"' || c == '\'' => quote = Some(c),
                _ => {}
            }
            out.push(c);
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() {
            // Keep trailing lone backslash so step (b) rejects it.
            out.push('\\');
            i += 1;
            continue;
        }
        if chars[i + 1] == '\n' {
            i += 2;
            continue;
        }
        let decoded = if chars[i + 1].is_ascii_hexdigit() {
            i += 1;
            let mut hex = String::new();
            while hex.len() < 6 && i < chars.len() && chars[i].is_ascii_hexdigit() {
                hex.push(chars[i]);
                i += 1;
            }
            if i < chars.len() && matches!(chars[i], ' ' | '\t' | '\n') {
                i += 1;
            }
            decode_css_hex(&hex)
        } else {
            i += 2;
            chars[i - 1]
        };
        match css_string_escape(decoded).filter(|_| keep_string_escapes && quote.is_some()) {
            Some(esc) => out.push_str(esc),
            None => out.push(decoded),
        }
    }
    out
}

/// How [`canonicalize_css_view`] treats comments and string escapes.
#[derive(Clone, Copy)]
struct CssView {
    /// Escapes in strings that decode to a newline, quote or backslash stay escaped (the stored form).
    keep_string_escapes: bool,
    /// A comment becomes nothing (not a space), so `u/**/rl(` reads as `url(` for the blocklist.
    join_comments: bool,
}

/// The stored/rendered form: comments out (a space where two tokens would merge), escapes decoded
/// except the string-safe ones.
const CSS_OUTPUT: CssView = CssView { keep_string_escapes: true, join_comments: false };
/// Fully decoded view the blocklist runs on.
const CSS_DECODED: CssView = CssView { keep_string_escapes: false, join_comments: false };
/// Fully decoded view with comments joined, so a comment can't hide a blocked word.
const CSS_JOINED: CssView = CssView { keep_string_escapes: false, join_comments: true };

/// Canonicalizes untrusted CSS by normalizing line endings/NULs, removing CSS comments, and
/// decoding CSS escapes until stable (up to 3 passes) so browsers render the exact text checked.
/// Escapes inside string tokens that decode to a newline, quote or backslash are written back as
/// `\A `, `\22 `, `\27 ` and `\5C ` (a raw newline or quote would make the string invalid and
/// the browser would drop the rule after it).
pub fn canonicalize_css(css: &str) -> String {
    canonicalize_css_view(css, CSS_OUTPUT)
}

/// Normalizes line endings and NULs the way the CSS preprocessor does.
fn css_preprocess(text: &str) -> String {
    text.replace("\r\n", "\n").replace(['\r', '\x0c'], "\n").replace('\0', "\u{FFFD}")
}

fn css_pass(text: &str, view: CssView) -> String {
    decode_css_escapes(&strip_css_comments(&css_preprocess(text), view.join_comments), view.keep_string_escapes)
}

fn canonicalize_css_view(css: &str, view: CssView) -> String {
    let mut cur = css.to_string();
    for _ in 0..3 {
        let next = css_pass(&cur, view);
        if next == cur {
            return next;
        }
        cur = next;
    }
    // A decoded `\D ` or `\C ` can still be a raw CR/FF here; normalize once more so the result is stable.
    css_preprocess(&cur)
}

/// True when every backslash in canonical CSS is one of the four string escapes from
/// [`css_string_escape`], inside a string token.
fn only_string_escapes_remain(canon: &str) -> bool {
    let chars: Vec<char> = canon.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let rest: String = chars[i + 1..chars.len().min(i + 4)].iter().collect();
            let Some(len) = ["A ", "22 ", "27 ", "5C "].iter().find(|e| rest.starts_with(**e)).map(|e| e.len()) else {
                return false;
            };
            if quote.is_none() {
                return false;
            }
            i += 1 + len;
            continue;
        }
        match quote {
            Some(q) if c == q || c == '\n' => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            _ => {}
        }
        i += 1;
    }
    true
}

/// The canonical text with its four string escapes turned back into the characters they stand for.
/// Everything outside strings is already literal, so this is what a browser reads, one level deep.
fn undo_string_escapes(canon: &str) -> String {
    let mut out = String::with_capacity(canon.len());
    let mut rest = canon;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        match [("A ", '\n'), ("22 ", '"'), ("27 ", '\''), ("5C ", '\\')].iter().find(|(e, _)| tail.starts_with(e)) {
            Some((e, ch)) => {
                out.push(*ch);
                rest = &tail[e.len()..];
            }
            None => {
                out.push('\\');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_css_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

/// Checks every `url(` in the stored CSS the way a browser tokenizes it. A quoted `url("…")` must
/// hold a string that starts with `data:image/`. An unquoted one ends at `)` and must start with
/// `data:image/` too, and may not hold a quote, `(`, a backslash, a control character or inner
/// whitespace (the browser calls that a bad url). `url(` inside a string is plain text.
fn stored_urls_ok(canon: &str) -> bool {
    let chars: Vec<char> = canon.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != c && chars[j] != '\n' {
                j += if chars[j] == '\\' { 2 } else { 1 };
            }
            i = if chars.get(j) == Some(&c) { j + 1 } else { j };
        } else if chars[i..].len() >= 4 && chars[i..i + 4].iter().map(char::to_ascii_lowercase).eq(['u', 'r', 'l', '('])
        {
            i += 4;
            while chars.get(i).copied().is_some_and(is_css_space) {
                i += 1;
            }
            let mut value = String::new();
            if let Some(&q) = chars.get(i).filter(|c| matches!(c, '"' | '\'')) {
                i += 1;
                while i < chars.len() && chars[i] != q && chars[i] != '\n' {
                    value.push(chars[i]);
                    i += 1;
                }
                if chars.get(i) != Some(&q) {
                    return false;
                }
                value = undo_string_escapes(&value);
                i += 1;
                while chars.get(i).copied().is_some_and(is_css_space) {
                    i += 1;
                }
                if chars.get(i) != Some(&')') {
                    return false;
                }
            } else {
                loop {
                    match chars.get(i) {
                        None => return false,
                        Some(&')') => break,
                        Some(&ch) if is_css_space(ch) => {
                            while chars.get(i).copied().is_some_and(is_css_space) {
                                i += 1;
                            }
                            if chars.get(i) != Some(&')') {
                                return false;
                            }
                            break;
                        }
                        Some(&ch) if matches!(ch, '"' | '\'' | '(' | '\\') || ch.is_control() => return false,
                        Some(&ch) => {
                            value.push(ch);
                            i += 1;
                        }
                    }
                }
            }
            if !value.to_ascii_lowercase().starts_with("data:image/") {
                return false;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    true
}

/// Rejects the blocklisted words in a fully decoded view of the CSS.
fn check_css_blocklist(path: &str, decoded: &str) -> Result<(), String> {
    let lower = decoded.to_ascii_lowercase();
    if lower.contains("@import") {
        return Err(format!("{path}: @import isn't allowed; paste the CSS itself."));
    }
    for bad in BLOCKED_CSS_WORDS {
        if lower.contains(bad) {
            return Err(format!("{path}: \"{bad}\" isn't allowed in custom CSS."));
        }
    }
    if !only_data_image_urls(&lower) {
        return Err(format!(
            "{path}: url() can only use data:image/… pictures; files from the internet aren't allowed."
        ));
    }
    Ok(())
}

/// Words that can load or run something. `image(` is the CSS Images 4 image function.
const BLOCKED_CSS_WORDS: [&str; 7] =
    ["expression(", "javascript:", "-moz-binding", "behavior:", "image-set(", "src(", "image("];

/// True when every `url(` in the (lower-cased) CSS opens a `data:image/` picture. At most one
/// opening quote is skipped, so `url('"data:image/x')` (a value that starts with a quote) is refused.
fn only_data_image_urls(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(at) = rest.find("url(") {
        let after = &rest[at + 4..];
        let inner = after.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
        let inner = inner.strip_prefix(['"', '\'']).unwrap_or(inner);
        if !inner.starts_with("data:image/") {
            return false;
        }
        rest = after;
    }
    true
}

/// Canonicalizes custom CSS and rejects any unsafe construct or residual comment/escape marker,
/// returning the exact canonical CSS to store and render. The blocklist runs on the fully decoded
/// views (and one with comments joined), not on the string-safe canonical form.
pub fn check_css_canonical(path: &str, css: &str) -> Result<String, String> {
    if css.chars().count() > MAX_CSS {
        return Err(format!("{path}: custom CSS can be up to {MAX_CSS} characters."));
    }
    let no_markers =
        || format!("{path}: Custom CSS can't contain comments (/* */) or backslashes. Remove them and try again.");
    let canon = canonicalize_css_view(css, CSS_OUTPUT);
    if canon.contains("/*") || !only_string_escapes_remain(&canon) {
        return Err(no_markers());
    }
    // Escaping a quote can make the canonical text longer than the input.
    if canon.chars().count() > MAX_CSS {
        return Err(format!("{path}: custom CSS can be up to {MAX_CSS} characters."));
    }
    // The stored form must be a fixed point, or saving and rendering it again would change it.
    if css_pass(&canon, CSS_OUTPUT) != canon {
        return Err(format!("{path}: Custom CSS has escapes nested too deeply. Remove them and try again."));
    }
    let decoded = canonicalize_css_view(css, CSS_DECODED);
    if decoded.contains("/*") || decoded.contains('\\') {
        return Err(no_markers());
    }
    // The stored text itself is checked too: the over-decoded view can read an escaped quote as
    // closing a string and then see a comment where the browser sees live CSS.
    check_css_blocklist(path, &undo_string_escapes(&canon))?;
    check_css_blocklist(path, &decoded)?;
    check_css_blocklist(path, &canonicalize_css_view(css, CSS_JOINED))?;
    // Last, because the checks above give the more specific message for `@import` and the like.
    if !stored_urls_ok(&canon) {
        return Err(format!(
            "{path}: url() can only use data:image/… pictures; files from the internet aren't allowed."
        ));
    }
    Ok(canon)
}

/// Custom CSS stays inside the alert or widget it styles (Shadow DOM). It may not load
/// anything from the internet (that would tell a stranger when the stream is on), and old
/// browser hooks that run code are refused. CSS is canonicalized first and verified to leave no
/// `/*` or `\` markers before the blocklist runs.
pub fn check_css(path: &str, css: &str) -> Check {
    check_css_canonical(path, css).map(|_| ())
}

/// Canonicalizes custom CSS at render time and drops any block that fails [`check_css_canonical`].
pub fn render_safe_css(css: &str) -> String {
    check_css_canonical("css", css).unwrap_or_default()
}

fn is_html5_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')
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

/// Validates and canonicalizes a `layer` widget's `config.css` and `config.custom` in place.
pub fn canonicalize_layer_config(config: &mut Value) -> Check {
    validate(config)?;
    let Some(obj) = config.as_object_mut() else {
        return Ok(());
    };
    if let Some(Value::String(css)) = obj.get_mut("css") {
        *css = check_css_canonical("config.css", css)?;
    }
    if let Some(custom) = obj.get_mut("custom").filter(|v| !v.is_null()) {
        canonicalize_widget_custom(custom, crate::overlay::widget_builtin_vars(crate::overlay::WidgetKind::Layer))?;
    }
    Ok(())
}

/// Re-canonicalizes a `layer` widget's `config.css` and `config.custom` at render time,
/// dropping disallowed CSS/HTML fragments so previously saved layers stay safe.
pub fn safe_render_layer_config(config: &mut Value) {
    let Some(obj) = config.as_object_mut() else {
        return;
    };
    if let Some(Value::String(css)) = obj.get_mut("css") {
        *css = render_safe_css(css);
    }
    if let Some(custom) = obj.get_mut("custom").filter(|v| !v.is_null()) {
        safe_render_widget_custom(custom);
    }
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
        // Picture hosts only: the font host is allowed for fonts in `<style>`, not for images.
        return ALLOWED_ASSET_HOSTS
            .iter()
            .filter(|h| **h != FONT_ASSET_HOST)
            .any(|h| h.strip_prefix("https://") == Some(host));
    }
    false
}

/// Checks whether a `{token}` is allowed by built-in event vars, widget-specific vars, or custom fields.
pub fn is_allowed_custom_token(token: &str, custom_keys: &HashSet<String>, extra_builtin_vars: &[&str]) -> bool {
    KNOWN_VARS.contains(&token) || extra_builtin_vars.contains(&token) || custom_keys.contains(token)
}

/// Attributes that map directly to CSS values in SVG/HTML presentation parsing.
const CSS_PRESENTATION_ATTRS: [&str; 17] = [
    "mask",
    "mask-image",
    "filter",
    "clip-path",
    "fill",
    "stroke",
    "marker",
    "marker-start",
    "marker-mid",
    "marker-end",
    "cursor",
    "shape-outside",
    "offset-path",
    "color",
    "stop-color",
    "flood-color",
    "lighting-color",
];

/// Void HTML elements that never have children or closing tags in HTML5.
const VOID_HTML_TAGS: [&str; 17] = [
    "area", "base", "br", "col", "command", "embed", "hr", "img", "input", "keygen", "link", "menuitem", "meta",
    "param", "source", "track", "wbr",
];

fn closes_open_p(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "dialog"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

/// Exact local SVG fragment reference `url(#id)` (optionally quoted), the same rule as the web
/// check and the sandbox bootstrap.
fn is_fragment_url_only(value: &str) -> bool {
    let trimmed = value.trim_matches(is_html5_whitespace);
    if !trimmed.get(..4).is_some_and(|h| h.eq_ignore_ascii_case("url(")) || !trimmed.ends_with(')') {
        return false;
    }
    let mut inner = trimmed[4..trimmed.len() - 1].trim_matches(is_html5_whitespace);
    if let Some(q) = inner.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let Some(unquoted) = inner[1..].strip_suffix(q) else {
            return false;
        };
        inner = unquoted;
    }
    let Some(id) = inner.strip_prefix('#') else {
        return false;
    };
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
}

fn check_presentation_attr_css(aname: &str, decoded: &str) -> Result<String, CustomCodeError> {
    let canon = canonicalize_css_view(decoded, CSS_DECODED);
    if canon.contains("/*") || canon.contains('\\') {
        return Err(CustomCodeError::Html(format!("\"{aname}\" can't contain comments or backslashes")));
    }
    let joined = canonicalize_css_view(decoded, CSS_JOINED);
    for view in [&canon, &joined] {
        let lower = view.to_ascii_lowercase();
        for bad in
            ["@import", "expression(", "javascript:", "-moz-binding", "behavior:", "image-set(", "src(", "image("]
        {
            if lower.contains(bad) {
                return Err(CustomCodeError::Html(format!("\"{bad}\" isn't allowed in \"{aname}\"")));
            }
        }
    }
    // A plain `url(#id)` is accepted by the caller before this runs; anything else with `url(`,
    // however it is spelled (escapes, comments), is refused.
    if canon.to_ascii_lowercase().contains("url(")
        || joined.to_ascii_lowercase().contains("url(")
        || decoded.to_ascii_lowercase().contains("url(")
    {
        return Err(CustomCodeError::Html(format!("\"{aname}\" can only use url(#id) references")));
    }
    Ok(canon)
}

fn find_style_close(chars: &[char], lower: &[char], from: usize) -> Option<usize> {
    (from..chars.len()).find(|&j| {
        lower[j..].starts_with(&['<', '/', 's', 't', 'y', 'l', 'e'])
            && chars.get(j + 7).is_none_or(|&c| is_html5_whitespace(c) || matches!(c, '/' | '>'))
    })
}

fn skip_tag_end(chars: &[char], from: usize) -> usize {
    let mut j = from;
    while j < chars.len() {
        if chars[j] == '>' {
            return j + 1;
        }
        j += 1;
    }
    chars.len()
}

struct ParsedAttr {
    ws_before: String,
    raw_slice: String,
    aname: String,
    value: String,
    had_equals: bool,
    raw_quote: Option<char>,
}

fn escape_dangling_lt(text: &mut String, out: &mut String) {
    if text.ends_with('<') {
        text.pop();
        text.push_str("&lt;");
    } else if text.is_empty() && out.ends_with('<') {
        out.pop();
        out.push_str("&lt;");
    }
}

fn process_custom_html(
    html: &str,
    custom_keys: &HashSet<String>,
    extra_builtin_vars: &[&str],
    css_prefix: &str,
    subject: &str,
    strict: bool,
) -> Result<String, CustomCodeError> {
    if strict && html.contains("<!--") {
        return Err(CustomCodeError::Html("can't use HTML comments (<!--)".into()));
    }
    let chars: Vec<char> = html.chars().collect();
    let lower: Vec<char> = html.to_ascii_lowercase().chars().collect();
    let mut i = 0;
    let mut text = String::new();
    let mut out = String::with_capacity(html.len());
    let mut open_stack: Vec<String> = Vec::new();
    let flush_text = |text: &mut String, out: &mut String| -> Result<(), CustomCodeError> {
        if strict {
            if has_encoded_brace(text) {
                return Err(CustomCodeError::Html("can't use HTML character references for '{' or '}'".into()));
            }
            for tok in tokens_in(text) {
                if !is_allowed_custom_token(&tok, custom_keys, extra_builtin_vars) {
                    return Err(CustomCodeError::UnknownToken(tok));
                }
            }
        }
        out.push_str(text);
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
            if strict {
                return Err(CustomCodeError::Html("can't use HTML comments (<!--)".into()));
            }
            escape_dangling_lt(&mut text, &mut out);
            if chars.get(i + 4) == Some(&'>') {
                i += 5;
                continue;
            }
            if chars.get(i + 4) == Some(&'-') && chars.get(i + 5) == Some(&'>') {
                i += 6;
                continue;
            }
            let mut j = i + 4;
            while j < chars.len() {
                if j + 3 <= chars.len() && chars[j..j + 3] == ['-', '-', '>'] {
                    j += 3;
                    break;
                }
                if j + 4 <= chars.len() && chars[j..j + 4] == ['-', '-', '!', '>'] {
                    j += 4;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            if strict {
                return Err(CustomCodeError::Html("can't use <! or <? markup in custom HTML".into()));
            }
            escape_dangling_lt(&mut text, &mut out);
            let Some(end) = (i..chars.len()).find(|&j| chars[j] == '>') else {
                break;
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
        flush_text(&mut text, &mut out)?;
        let tag_open_idx = i;
        let closing = next == '/';
        i += if closing { 2 } else { 1 };
        let start = i;
        while i < chars.len() && !(is_html5_whitespace(chars[i]) || chars[i] == '/' || chars[i] == '>') {
            i += 1;
        }
        let tag: String = lower[start..i].iter().collect();
        let attrs_start = i;
        if strict {
            if tag.contains('{') {
                return Err(CustomCodeError::Html("can't put a {token} in a tag name".into()));
            }
            if BANNED_TAGS.contains(&tag.as_str()) {
                return Err(CustomCodeError::Html(format!(
                    "can't use <{tag}>: custom {subject} are HTML and CSS only"
                )));
            }
        }
        // Attributes.
        let mut attrs: Vec<ParsedAttr> = Vec::new();
        let tail_ws: String;
        loop {
            let ws_start = i;
            while i < chars.len() && (is_html5_whitespace(chars[i]) || chars[i] == '/') {
                i += 1;
            }
            if i >= chars.len() {
                if strict {
                    return Err(CustomCodeError::Html("has a tag that never closes".into()));
                }
                tail_ws = chars[ws_start..i].iter().collect();
                break;
            }
            if chars[i] == '>' {
                tail_ws = chars[ws_start..i].iter().collect();
                i += 1;
                break;
            }
            let ws_before: String = chars[ws_start..i].iter().collect();
            let astart = i;
            while i < chars.len() && !(is_html5_whitespace(chars[i]) || matches!(chars[i], '=' | '>' | '/')) {
                i += 1;
            }
            let aname: String = lower[astart..i].iter().collect();
            if strict && (aname.contains('{') || aname.is_empty()) {
                return Err(CustomCodeError::Html("can't put a {token} where an attribute name goes".into()));
            }
            while i < chars.len() && is_html5_whitespace(chars[i]) {
                i += 1;
            }
            let mut value = String::new();
            let mut had_equals = false;
            let mut raw_quote = None;
            if chars.get(i) == Some(&'=') {
                had_equals = true;
                i += 1;
                while i < chars.len() && is_html5_whitespace(chars[i]) {
                    i += 1;
                }
                match chars.get(i) {
                    Some(&q) if q == '"' || q == '\'' => {
                        raw_quote = Some(q);
                        i += 1;
                        let vstart = i;
                        while i < chars.len() && chars[i] != q {
                            i += 1;
                        }
                        if i >= chars.len() {
                            if strict {
                                return Err(CustomCodeError::Html("has an attribute that never closes".into()));
                            }
                            value = chars[vstart..i].iter().collect();
                        } else {
                            value = chars[vstart..i].iter().collect();
                            i += 1;
                        }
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
            let raw_slice: String = chars[astart..i].iter().collect();
            attrs.push(ParsedAttr { ws_before, raw_slice, aname, value, had_equals, raw_quote });
        }

        if closing {
            if let Some(pos) = open_stack.iter().rposition(|t| t == &tag) {
                open_stack.truncate(pos);
            }
            if strict || (!tag.contains('{') && !BANNED_TAGS.contains(&tag.as_str())) {
                for &ch in &chars[tag_open_idx..i] {
                    out.push(ch);
                }
            } else {
                escape_dangling_lt(&mut text, &mut out);
            }
            continue;
        }

        if !strict && (tag.contains('{') || BANNED_TAGS.contains(&tag.as_str())) {
            escape_dangling_lt(&mut text, &mut out);
            // Render-time fallback: drop banned tags (and rawtext bodies if any).
            if matches!(
                tag.as_str(),
                "script" | "xmp" | "plaintext" | "textarea" | "title" | "noscript" | "noembed" | "noframes"
            ) {
                let needle: Vec<char> = format!("</{tag}").chars().collect();
                if let Some(rel) = (i..chars.len()).find(|&j| {
                    lower[j..].starts_with(&needle)
                        && chars.get(j + needle.len()).is_none_or(|&c| is_html5_whitespace(c) || matches!(c, '/' | '>'))
                }) {
                    i = skip_tag_end(&chars, rel + needle.len());
                } else {
                    i = chars.len();
                }
            }
            continue;
        }

        let in_svg = open_stack.iter().any(|t| t == "svg");
        let self_closing = tail_ws.ends_with('/');

        if tag == "style" {
            let root_level = open_stack.is_empty();
            if !root_level {
                if strict {
                    return Err(CustomCodeError::Html(
                        "can't put <style> inside another element; keep <style> at the top level".into(),
                    ));
                }
                escape_dangling_lt(&mut text, &mut out);
                let close = find_style_close(&chars, &lower, i);
                let search_end = close.unwrap_or(chars.len());
                if in_svg
                    && let Some(svg_close) =
                        (i..search_end).find(|&j| lower[j..].starts_with(&['<', '/', 's', 'v', 'g']))
                {
                    i = svg_close;
                    continue;
                }
                i = close.map_or(chars.len(), |c| skip_tag_end(&chars, c + 7));
                continue;
            }
        }

        let mut rendered_tag = String::new();
        for &ch in &chars[tag_open_idx..attrs_start] {
            rendered_tag.push(ch);
        }
        for attr in &attrs {
            let aname = &attr.aname;
            let value = &attr.value;
            let mut drop_attr = false;
            let mut rewritten: Option<String> = None;
            if aname.is_empty()
                || aname.contains('{')
                || aname.starts_with("on")
                || matches!(aname.as_str(), "srcdoc" | "formaction" | "action" | "http-equiv" | "ping" | "srcset")
            {
                if strict {
                    return Err(CustomCodeError::Html(format!("can't use the \"{aname}\" attribute")));
                }
                drop_attr = true;
            } else if URL_ATTRS.contains(&aname.as_str()) {
                let decoded = decode_html_attr_entities(value);
                if !tokens_in(value).is_empty() || !tokens_in(&decoded).is_empty() || has_encoded_brace(value) {
                    if strict {
                        return Err(CustomCodeError::Html(format!("can't put a {{token}} in \"{aname}\"")));
                    }
                    drop_attr = true;
                } else if !url_attr_ok(value)
                    || !url_attr_ok(&decoded)
                    || (decoded.to_ascii_lowercase().contains("url(") && !is_fragment_url_only(&decoded))
                {
                    if strict {
                        return Err(CustomCodeError::Html(format!(
                            "\"{aname}\" can only be a #anchor, a data:image/ picture or an allowed picture host"
                        )));
                    }
                    drop_attr = true;
                }
            } else if aname == "style" {
                let decoded = decode_html_attr_entities(value);
                if has_encoded_brace(value) || !tokens_in(value).is_empty() || !tokens_in(&decoded).is_empty() {
                    if strict {
                        return Err(CustomCodeError::Html("can't put a {token} in a style attribute".into()));
                    }
                    drop_attr = true;
                } else {
                    match check_css_canonical(&format!("{css_prefix} style attribute"), &decoded) {
                        Ok(canon) => {
                            if attr.had_equals && (canon != *value || attr.raw_quote.is_none() || value.contains('&')) {
                                rewritten = Some(canon);
                            }
                        }
                        Err(e) => {
                            if strict {
                                return Err(CustomCodeError::Css(e));
                            }
                            drop_attr = true;
                        }
                    }
                }
            } else if CSS_PRESENTATION_ATTRS.contains(&aname.as_str()) {
                let decoded = decode_html_attr_entities(value);
                if has_encoded_brace(value) || !tokens_in(value).is_empty() || !tokens_in(&decoded).is_empty() {
                    if strict {
                        return Err(CustomCodeError::Html(format!(
                            "can only put a {{token}} in text or in alt, title, aria-label and data-* (not \"{aname}\")"
                        )));
                    }
                    drop_attr = true;
                } else if is_fragment_url_only(&decoded) {
                    // `url(#id)` stays exactly as written.
                } else {
                    match check_presentation_attr_css(aname, &decoded) {
                        Ok(canon) => {
                            if attr.had_equals && (canon != *value || attr.raw_quote.is_none() || value.contains('&')) {
                                rewritten = Some(canon);
                            }
                        }
                        Err(e) => {
                            if strict {
                                return Err(e);
                            }
                            drop_attr = true;
                        }
                    }
                }
            } else {
                let decoded = decode_html_attr_entities(value);
                if decoded.to_ascii_lowercase().contains("url(") && !is_fragment_url_only(&decoded) {
                    if strict {
                        return Err(CustomCodeError::Html(format!("\"{aname}\" can only use url(#id) references")));
                    }
                    drop_attr = true;
                } else if has_encoded_brace(value) {
                    if strict {
                        return Err(CustomCodeError::Html("can't use HTML character references for '{' or '}'".into()));
                    }
                    drop_attr = true;
                } else {
                    for tok in tokens_in(value).into_iter().chain(tokens_in(&decoded)) {
                        if !token_attr_ok(aname) {
                            if strict {
                                return Err(CustomCodeError::Html(format!(
                                    "can only put a {{token}} in text or in alt, title, aria-label and data-* (not \"{aname}\")"
                                )));
                            }
                            drop_attr = true;
                            break;
                        }
                        if strict && !is_allowed_custom_token(&tok, custom_keys, extra_builtin_vars) {
                            return Err(CustomCodeError::UnknownToken(tok));
                        }
                    }
                }
            }
            if !drop_attr {
                rendered_tag.push_str(&attr.ws_before);
                if let Some(val) = rewritten {
                    rendered_tag.push_str(aname);
                    rendered_tag.push_str("=\"");
                    rendered_tag.push_str(&escape_html_attr(&val));
                    rendered_tag.push('"');
                } else {
                    rendered_tag.push_str(&attr.raw_slice);
                }
            }
        }
        rendered_tag.push_str(&tail_ws);
        if i <= chars.len() && chars.get(i.saturating_sub(1)) == Some(&'>') {
            rendered_tag.push('>');
        }

        if tag == "style" {
            let close = find_style_close(&chars, &lower, i);
            let end = close.unwrap_or(chars.len());
            let css: String = chars[i..end].iter().collect();
            let invalid = if css.contains('<') {
                Some(CustomCodeError::Html("can't put a < inside <style>".into()))
            } else if contains_html_char_ref(&css) {
                Some(CustomCodeError::Html("can't use HTML character references inside <style>".into()))
            } else {
                match check_css_canonical(&format!("{css_prefix} <style>"), &css) {
                    Ok(canon) if canon.contains('<') => {
                        Some(CustomCodeError::Html("can't put a < inside <style>".into()))
                    }
                    Ok(canon) => {
                        out.push_str(&rendered_tag);
                        out.push_str(&canon);
                        i = end;
                        continue;
                    }
                    Err(e) => Some(CustomCodeError::Css(e)),
                }
            };
            if let Some(err) = invalid {
                if strict {
                    return Err(err);
                }
                escape_dangling_lt(&mut text, &mut out);
                i = match close {
                    Some(c) => skip_tag_end(&chars, c + 7),
                    None => chars.len(),
                };
                continue;
            }
        }

        out.push_str(&rendered_tag);
        if !VOID_HTML_TAGS.contains(&tag.as_str()) && !(self_closing && (tag == "svg" || in_svg)) {
            if (open_stack.last().is_some_and(|top| top == "p") && closes_open_p(&tag))
                || (open_stack.last().is_some_and(|top| top == &tag) && matches!(tag.as_str(), "li" | "dt" | "dd"))
            {
                open_stack.pop();
            }
            open_stack.push(tag);
        }
    }
    flush_text(&mut text, &mut out)?;
    Ok(out)
}

/// Checks custom HTML and returns the canonicalized HTML (with `<style>`, `style=""`, and
/// SVG presentation attributes canonicalized to match what the sandbox browser renders).
pub fn canonicalize_custom_html(
    html: &str,
    custom_keys: &HashSet<String>,
    extra_builtin_vars: &[&str],
    css_prefix: &str,
    subject: &str,
) -> Result<String, CustomCodeError> {
    let out = process_custom_html(html, custom_keys, extra_builtin_vars, css_prefix, subject, true)?;
    check_custom_html_size(&out)?;
    Ok(out)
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
    canonicalize_custom_html(html, custom_keys, extra_builtin_vars, css_prefix, subject).map(|_| ())
}

/// Re-canonicalizes custom HTML at render time and drops disallowed comments, nested `<style>`
/// tags, and unsafe `style=""` or URL attributes so old saved code renders safely.
pub fn render_safe_custom_html(html: &str) -> String {
    process_custom_html(html, &HashSet::new(), &[], "css", "custom code", false).unwrap_or_default()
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

    /// Validates and canonicalizes `css` and `html` in place so stored code matches rendered CSS.
    pub fn canonicalize(
        &mut self,
        extra_builtin_vars: &[&str],
        css_path: &str,
        html_css_prefix: &str,
        subject: &str,
    ) -> Result<HashSet<String>, CustomCodeError> {
        check_custom_html_size(&self.html)?;
        let canon_css = check_css_canonical(css_path, &self.css).map_err(CustomCodeError::Css)?;
        let custom_keys = validate_custom_fields(&self.fields, &self.field_values, extra_builtin_vars)?;
        let canon_html =
            canonicalize_custom_html(&self.html, &custom_keys, extra_builtin_vars, html_css_prefix, subject)?;
        self.css = canon_css;
        self.html = canon_html;
        Ok(custom_keys)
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
            html: render_safe_custom_html(&self.html),
            css: render_safe_css(&self.css),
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

/// Validates and canonicalizes a widget's `config.custom` JSON object in place.
pub fn canonicalize_widget_custom(custom: &mut Value, extra_builtin_vars: &[&str]) -> Check {
    let mut parsed = CustomCode::from_value(custom)?;
    parsed
        .canonicalize(extra_builtin_vars, "config.custom.css", "config.custom.html", "widgets")
        .map_err(format_widget_custom_error)?;
    if let Some(obj) = custom.as_object_mut() {
        if obj.contains_key("css") || !parsed.css.is_empty() {
            obj.insert("css".into(), Value::String(parsed.css));
        }
        if obj.contains_key("html") || !parsed.html.is_empty() {
            obj.insert("html".into(), Value::String(parsed.html));
        }
    }
    Ok(())
}

/// Re-canonicalizes `config.custom.css` and `config.custom.html` at render time, dropping any
/// unsafe blocks so previously saved widgets render safely.
pub fn safe_render_widget_custom(custom: &mut Value) {
    let Some(obj) = custom.as_object_mut() else {
        return;
    };
    if let Some(Value::String(css)) = obj.get_mut("css") {
        *css = render_safe_css(css);
    }
    if let Some(Value::String(html)) = obj.get_mut("html") {
        *html = render_safe_custom_html(html);
    }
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
    fn canonicalization_normalizes_comments_escapes_and_rejects_bad_urls() {
        // Safe comments and escapes canonicalize cleanly and pass.
        assert_eq!(check_css_canonical("css", "a{/* hi */color:red}").unwrap(), "a{color:red}");
        assert_eq!(check_css_canonical("css", ".x{content:\"\\2022\"}").unwrap(), ".x{content:\"•\"}");
        assert_eq!(check_css_canonical("css", ".x{content:\"•\"}").unwrap(), ".x{content:\"•\"}");
        assert_eq!(
            check_css_canonical("css", "div{background:url(\"data:image/png;base64,AAA\")}").unwrap(),
            "div{background:url(\"data:image/png;base64,AAA\")}"
        );
        assert_eq!(
            check_css_canonical("css", "div{background:URL(\n  'data:image/png;base64,AAA')}").unwrap(),
            "div{background:URL(\n  'data:image/png;base64,AAA')}"
        );
        assert_eq!(
            check_css_canonical("css", "a{background:url(\"data:image/png;base64,AAA\" /* comment */)}").unwrap(),
            "a{background:url(\"data:image/png;base64,AAA\" )}"
        );
        assert_eq!(
            check_css_canonical("css", "a{background:u\\72l(\"data:image/png;base64,AAA\")}").unwrap(),
            "a{background:url(\"data:image/png;base64,AAA\")}"
        );
        // 4.1 shipped alert designs canonicalize cleanly and render without dropping CSS.
        let rewind = ".fa-text::before{content:\"PLAY \\25B6\\00a0\\00a0SP 00:00:12\"}";
        assert_eq!(
            check_css_canonical("css", rewind).unwrap(),
            ".fa-text::before{content:\"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"}"
        );
        assert_eq!(render_safe_css(rewind), ".fa-text::before{content:\"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"}");
        let kanban = ".fa-text::before{content:\"L\\A I\\A V\\A E\"}";
        assert_eq!(check_css_canonical("css", kanban).unwrap(), ".fa-text::before{content:\"L\\A I\\A V\\A E\"}");
        assert_eq!(render_safe_css(kanban), ".fa-text::before{content:\"L\\A I\\A V\\A E\"}");

        // Escape-assembled or comment-smuggled dangerous patterns are rejected.
        for bad in [
            "a{background:u\\72l(https://x)}",
            "url(data:image/png;/*);background:url(https://x);b:url(*/)",
            ".x{content:\"/*\"} .y{background:url(https://tracker.test/p.gif)} /* */",
            ".x{content:'/*'} .y{background:url(//t.test/p.gif)}",
            "a{x:\\",
            "a{x:\\\\\\\\\\\\\\\\",
            "/* unclosed",
        ] {
            assert!(check_css("css", bad).is_err(), "expected rejection for {bad}");
        }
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
            "html": "<style>.card{color:#fff}</style><div class=\"card\" data-who=\"{name}\" title=\"{badge_label}\"><span>{title}</span><b>{amount|default:\"0\"}</b><img src=\"https://cdn.discordapp.com/a/b.png?ex=1&hm=2\" alt=\"{name}\"><img src=\"data:image/png;base64,AAAA\" alt=\"\">{{literal}}</div>",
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
    fn regression_html_comments_are_rejected_everywhere() {
        for bad in [
            "<!--><script>alert(1)</script><!-- -->",
            "<!---><script>alert(1)</script><!-- -->",
            "<!-- ok --!><script>alert(1)</script><!-- -->",
            "<!-->",
            "<!--->",
            "<!-- note --!>",
            "<!----><div>{name}</div>",
            "<!-- ---><div>{name}</div>",
            "<!-- a note --><p>{name}</p>",
        ] {
            let err = validate_widget_custom(&json!({ "enabled": true, "html": bad }), &[]).unwrap_err();
            assert!(err.starts_with("config.custom.html:"), "{bad} -> {err}");
            let rendered = render_safe_custom_html(bad);
            assert!(
                !rendered.contains("<!--") && !rendered.contains("-->") && !rendered.contains("<script"),
                "render_safe_custom_html must strip comments and banned tags: {bad} -> {rendered}"
            );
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
        // Round-1 CSS comment/escape payloads: external/unquoted `url(/*` cases remain rejected;
        // escaped slashes before `/*` or comments inside quoted `url("data:image/...")` canonicalize
        // cleanly without retaining any `url(https://...)` or backslash.
        for bad_css in [
            "a{background:url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png)*/}",
            "a{background:url(data:image/png;base64,AAA /* ) ; background: url(https://evil.test/ping.png) */)}",
            "a{background:u\\72l(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);/* */}",
            "a{background:\\75rl(data:image/png;base64,AA/*);background:url(https://evil.test/ping.png)/* */}",
            "a{background:u\\72 l(data:image/png;base64,AA/*);background:url(https://evil.test/ping.png)/* */}",
            "a{x:#url(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
            "a{x:@url(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
            "a{x:#\\75rl(data:image/png;base64,AAA\")/*\");background:url(https://evil.test/ping.png);y:/**/}",
        ] {
            assert!(check_css("css", bad_css).is_err(), "expected rejection for {bad_css}");
        }
        assert_eq!(
            check_css_canonical("css", "a{background:url(\"data:image/png;base64,AAA\" /* comment */)}").unwrap(),
            "a{background:url(\"data:image/png;base64,AAA\" )}"
        );
        assert_eq!(
            check_css_canonical("css", "a{background:u\\72l(\"data:image/png;base64,AAA\" /* comment */)}").unwrap(),
            "a{background:url(\"data:image/png;base64,AAA\" )}"
        );
        for stripped in [
            "a{x:\\/*;background:url(https://evil.test/ping.png);y:*/}",
            "a{x:\\\\/*;background:url(https://evil.test/ping.png);y:*/}",
        ] {
            let out = check_css_canonical("css", stripped).unwrap();
            assert!(!out.contains("evil.test") && !out.contains("url("), "{stripped} -> {out}");
        }
        let out10 = check_css_canonical("css", "a{x:10\\/*;background:url(https://evil.test/ping.png);y:*/}").unwrap();
        assert_eq!(out10, "a{x:10}");
    }

    #[test]
    fn regression_round2_cdo_non_ascii_and_hex_escape_newline_payloads() {
        // Round-2 Payload 1a: CSS <CDO-token> (`<!--`) before `url(`
        assert!(
            check_css(
                "css",
                "body{x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}"
            )
            .is_err()
        );
        // Round-2 Payload 1b: `<CDO-token>` inside inline `<div style="...">`
        assert!(
            check_custom_html(
                "<div style=\"x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)\"></div>",
                &HashSet::new(),
                &[],
                "custom",
                "alerts",
            )
            .is_err()
        );
        // Round-2 Payload 1c: top-level `<CDO-token>` before `url(`
        assert!(
            check_css(
                "css",
                "<!--url(data:image/png;base64,AAA/*){}body{background:url(https://evil.test/ping.png)}a{x:*/}"
            )
            .is_err()
        );
        // Round-2 Payload 1d: non-ASCII non-ident code points before `url(`
        for non_ident in [
            "body{x:\u{00a0}url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
            "body{x:\u{00a9}url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
        ] {
            assert!(check_css("css", non_ident).is_err(), "expected rejection for {non_ident:?}");
        }
        // Round-2 Payload 2: hex escape + trailing newline inside CSS quoted strings (and in `<style>`)
        for hex_nl in [
            "body{content:\"\\61\n/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
            "body{content:\"\\61\r/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
            "body{content:\"\\61\r\n/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
            "body{content:\"\\61\x0c/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
        ] {
            assert!(check_css("css", hex_nl).is_err(), "expected rejection for {hex_nl:?}");
            let html = format!("<style>{hex_nl}</style>");
            assert!(
                check_custom_html(&html, &HashSet::new(), &[], "custom", "alerts").is_err(),
                "expected HTML <style> rejection for {hex_nl:?}"
            );
            let attr_html = format!("<div style='{hex_nl}'></div>");
            assert!(
                check_custom_html(&attr_html, &HashSet::new(), &[], "custom", "alerts").is_err(),
                "expected HTML style attribute rejection for {hex_nl:?}"
            );
        }
        // `\a\n/*...*/`: the `/*` stays inside the string (as a browser reads it), so it is refused
        // (and the live `url(https://evil...)` after it never reaches the output).
        assert!(
            check_css_canonical(
                "css",
                "body{content:\"\\a\n/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
            )
            .is_err()
        );
        assert!(check_css("css", "body{content:\"\\a\n\";background:url(https://evil.test/ping.png)}").is_err());
        // Raw case-insensitive blocklist catches all unsafe tokens.
        for raw_bad in [
            "@IMPORT 'x.css';",
            "div{background:URL(https://evil.test/p.png)}",
            "div{background:ImAgE-sEt('https://evil.test/a.png' 1x)}",
            "div{src:SrC('https://evil.test/a.woff2')}",
            "div{width:ExPrEsSiOn(alert(1))}",
            "div{background:url(JaVaScRiPt:alert(1))}",
            "div{-MoZ-bInDiNg:url(data:image/png;base64,AAA)}",
            "div{BeHaViOr:url(data:image/png;base64,AAA)}",
            "div{background:url(\u{00a0}\"data:image/png;base64,AAA\")}",
        ] {
            assert!(check_css("css", raw_bad).is_err(), "expected blocklist rejection for {raw_bad}");
        }
        // Render-time fallback canonicalizes safe comments/escapes while dropping disallowed CSS.
        let mut custom = CustomCode {
            enabled: true,
            html: "<p>{name}</p>".into(),
            css: "/* saved */ .card { color: #fff; }".into(),
            fields: vec![],
            field_values: BTreeMap::new(),
        };
        assert_eq!(custom.render_payload(Vars::new()).css, " .card { color: #fff; }");
        custom.css = ".card { background: u\\72l(https://evil.test/x.png); }".into();
        assert_eq!(custom.render_payload(Vars::new()).css, "");
        custom.css = ".card { color: #fff; content: '•'; }".into();
        assert_eq!(custom.render_payload(Vars::new()).css, ".card { color: #fff; content: '•'; }");
    }

    #[test]
    fn regression_security_review_and_canonical_html_rules() {
        let keys = HashSet::new();
        // Finding 1: <svg><style> TOCTOU, <style> not direct child of root, {tokens} inside <style>, \3c inside <style>.
        for bad in [
            "<!--><svg><style>@font-face{font-family:a;src:ur<use>x</use>l(https://fonts.gstatic.com/s/roboto/v30/KFOmCnqEu92Fr1Mu4mxK.woff2)}body{font-family:a;background:ur<use>x</use>l(https://example.com/x.png)}</style></svg><!-- -->",
            "<!--><svg><style><g>body{background:{a|default:ur}{b|default:l(https://example.com/x.png)}}</g></style></svg><!-- -->",
            "<svg><style>@font-face{font-family:a;src:ur<use>x</use>l(https://fonts.gstatic.com/s/roboto/v30/KFOmCnqEu92Fr1Mu4mxK.woff2)}body{font-family:a;background:ur<use>x</use>l(https://example.com/x.png)}</style></svg>",
            "<svg><style><g>body{background:{a|default:ur}{b|default:l(https://example.com/x.png)}}</g></style></svg>",
            "<div><style>.a{color:red}</style></div>",
            "<style>.a{content:\"\\3c/style><script>alert(1)</script>\"}</style>",
        ] {
            assert!(check_custom_html(bad, &keys, &[], "custom", "alerts").is_err(), "expected rejection: {bad}");
            let sanitized = render_safe_custom_html(bad);
            assert!(
                !sanitized.contains("<style") && !sanitized.contains("example.com"),
                "render_safe_custom_html must strip unsafe style: {bad} -> {sanitized}"
            );
        }
        // Top-level `<style>` ignores `{tokens}` (runtime substitute never expands inside `<style>`), and void tags do not nest `<style>`.
        assert!(
            canonicalize_custom_html("<style>.a{content:'{bogus}'}</style>", &keys, &[], "custom", "alerts").is_ok()
        );
        assert!(
            canonicalize_custom_html(
                "<img src=\"data:image/png;base64,AA\" alt=\"\"><style>.a{color:red}</style>",
                &keys,
                &[],
                "custom",
                "alerts"
            )
            .is_ok()
        );

        // Finding 2: SVG presentation & url(#id) attributes.
        for bad_svg in [
            "<svg width=\"100\" height=\"100\"><rect width=\"100\" height=\"100\" mask=\"url(https://example.com/x.png)\" filter=\"url(https://example.com/x.svg#f)\" cursor=\"url(https://example.com/c.png), auto\"/></svg>",
            "<svg><rect mask=\"image-set('https://example.com/x.png' 1x)\"/></svg>",
            "<svg><rect fill=\"u\\72l(https://example.com/x.png)\"/></svg>",
            "<svg><rect clip-path=\"&#117;rl(https://example.com/x.png)\"/></svg>",
            "<div data-x=\"url(https://example.com/x.png)\"></div>",
            "<svg><rect mask=\"{name}\"/></svg>",
        ] {
            assert!(
                check_custom_html(bad_svg, &keys, &[], "custom", "alerts").is_err(),
                "expected SVG rejection: {bad_svg}"
            );
            let sanitized = render_safe_custom_html(bad_svg);
            assert!(
                !sanitized.contains("example.com")
                    && !sanitized.contains("url(")
                    && !sanitized.contains("image-set(")
                    && !sanitized.contains("{name}"),
                "render sanitize must strip unsafe SVG/HTML attrs: {bad_svg} -> {sanitized}"
            );
        }
        // Valid local SVG fragment url(#id) works on SVG elements.
        let ok_svg =
            "<svg width=\"10\" height=\"10\"><defs><clipPath id=\"c1\"/></defs><rect clip-path=\"url(#c1)\"/></svg>";
        assert!(canonicalize_custom_html(ok_svg, &keys, &[], "custom", "alerts").is_ok());
        assert_eq!(render_safe_custom_html(ok_svg), ok_svg);

        // Finding 3 + (4): Entity-decoded style="" rejects dangerous URLs and rewrites canonical output.
        for bad_style in [
            "<div style=\"background:&#117;rl(https://example.com/x.png)\"></div>",
            "<div style=\"background:&#117rl(https://example.com/x.png)\"></div>",
        ] {
            assert!(
                check_custom_html(bad_style, &keys, &[], "custom", "alerts").is_err(),
                "expected style entity rejection: {bad_style}"
            );
            let sanitized = render_safe_custom_html(bad_style);
            assert!(!sanitized.contains("style="), "{bad_style} -> {sanitized}");
        }
        let rewritten = canonicalize_custom_html(
            "<style>.a{/* c */content:\"PLAY \\25B6\"}</style><div style=\"/* x */content:&quot;L\\A I\\A V\\A E&quot;;color:red\">hi</div>",
            &keys,
            &[],
            "custom",
            "alerts",
        )
        .unwrap();
        assert_eq!(
            rewritten,
            "<style>.a{content:\"PLAY ▶\"}</style><div style=\"content:&quot;L\\A I\\A V\\A E&quot;;color:red\">hi</div>"
        );
        assert_eq!(render_safe_custom_html(&rewritten), rewritten);

        // CodeRabbit fixes: CSS comment token boundaries & removed markup never splicing `<` into a new tag.
        assert_eq!(
            check_css_canonical("css", ".card{font-family:Open/**/Sans}").unwrap(),
            ".card{font-family:Open Sans}"
        );
        assert_eq!(check_css_canonical("css", "a{margin:1px/**/2px}").unwrap(), "a{margin:1px 2px}");
        for splice in ["<<!x>img src=\"https://example.com/p.png\">", "<<!x>script>alert(1)</script>", "<?x><b>hi</b>"]
        {
            assert!(
                check_custom_html(splice, &keys, &[], "custom", "alerts").is_err(),
                "strict must reject <! / <?: {splice}"
            );
        }
        for splice_render in [
            "<<!x>img src=\"https://example.com/p.png\">",
            "<<!--x-->img src=\"https://example.com/p.png\">",
            "<<script>x</script>img src=\"https://example.com/p.png\">",
            "<</script>img src=\"https://example.com/p.png\">",
        ] {
            let safe = render_safe_custom_html(splice_render);
            assert!(safe.starts_with("&lt;img "), "{splice_render} -> {safe}");
        }
        assert_eq!(canonicalize_custom_html("a < b", &keys, &[], "custom", "alerts").unwrap(), "a < b");
        assert_eq!(render_safe_custom_html("a < b"), "a < b");
    }
    // --- CSS string tokens, url() quotes and engine/web parity ----------------------------------

    #[test]
    fn css_strings_keep_newlines_quotes_and_backslashes_as_hex_escapes() {
        // A raw newline in a string is a CSS "bad string": a browser drops the declaration and the
        // rule after it. So these characters stay escaped in the canonical output.
        for (css, canon) in [
            (r#".fa-text::before{content:"L\A I\A V\A E"}"#, r#".fa-text::before{content:"L\A I\A V\A E"}"#),
            (r#"a{content:"\""}"#, r#"a{content:"\22 "}"#),
            (r#"a{content:"\\"}"#, r#"a{content:"\5C "}"#),
            (r#"a{content:'\''}"#, r#"a{content:'\27 '}"#),
            (r#"a{content:"x\A"}"#, r#"a{content:"x\A "}"#),
            (r#"a{content:"\5c 2022"}"#, r#"a{content:"\5C 2022"}"#),
        ] {
            assert_eq!(check_css_canonical("css", css).unwrap(), canon, "{css}");
            assert_eq!(render_safe_css(css), canon, "{css}");
            // Canonical CSS is stable: saving and rendering it again changes nothing.
            assert_eq!(check_css_canonical("css", canon).unwrap(), canon, "{canon}");
        }
        // The play glyph stays decoded; only the four string-breaking characters are escaped.
        assert_eq!(
            check_css_canonical("css", r#".fa-text::before{content:"PLAY \25B6\00a0\00a0SP 00:00:12"}"#).unwrap(),
            ".fa-text::before{content:\"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"}"
        );
        // Outside a string, escapes are decoded fully as before.
        assert_eq!(check_css_canonical("css", r"a\2d b{c\6flor:red}").unwrap(), "a-b{color:red}");
        // Escaping makes the canonical text longer than the input: the stored form is capped too, so
        // it can always be saved and checked again.
        let long = format!("a{{content:\"{}\"}}", "\\\"".repeat(MAX_CSS / 2 - 10));
        assert!(long.chars().count() <= MAX_CSS);
        assert!(check_css("css", &long).is_err());
        // Escapes that close a string early and hide a comment can't smuggle a live url( through.
        assert!(check_css("css", r#"a{x:"\22 \5C 2f\5C 2a ";background:url(https://evil.test/p);y:"*/"}"#).is_err());
        // `url(` text inside a string is judged like any other text: a data:image/ one is fine.
        assert!(check_css("css", r#"b{color:red} a::before{content:"url(\"data:image/png;base64,AA\")"}"#).is_ok());
        // Hiding a blocked word behind an escaped backslash is still refused.
        assert!(check_css("css", r#"a{content:"\5C 75 rl(https://x)"}"#).is_err());
        assert!(check_css("css", r#"a{content:"\75 rl(https://x)"}"#).is_err());
    }

    #[test]
    fn data_image_url_check_strips_at_most_one_quote() {
        for bad in [
            "a{background:url('\"data:image/x')}",
            "a{background:url(\"'data:image/../../api/v1/x\")}",
            "a{background:url(\"\"data:image/x\")}",
        ] {
            assert!(check_css("css", bad).is_err(), "{bad}");
        }
        for ok in [
            "a{background:url(\"data:image/png;base64,AA\")}",
            "a{background:url('data:image/png;base64,AA')}",
            "a{background:url( data:image/png;base64,AA )}",
        ] {
            assert!(check_css("css", ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn comments_become_a_space_only_between_tokens_and_cannot_hide_blocked_words() {
        assert_eq!(check_css_canonical("css", "a/**/b{x:y}").unwrap(), "a b{x:y}");
        assert_eq!(check_css_canonical("css", "a/**/:hover{x:y}").unwrap(), "a:hover{x:y}");
        for bad in [
            "a{background:u/**/rl(https://x.test/a.png)}",
            "a{background:image/**/-set(x 1x)}",
            "a{width:expr/**/ession(1)}",
            "a{background:image(\"x.png\")}",
            "a{background:IMAGE(\"x.png\")}",
        ] {
            assert!(check_css("css", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn presentation_attributes_match_the_web_list_and_block_image_function() {
        assert_eq!(CSS_PRESENTATION_ATTRS.len(), 17);
        for attr in ["color", "stop-color", "flood-color", "lighting-color"] {
            assert!(CSS_PRESENTATION_ATTRS.contains(&attr), "{attr}");
            let html = format!("<svg><stop {attr}=\"url(https://evil.test/x.png)\"></stop></svg>");
            assert!(check_custom_html(&html, &HashSet::new(), &[], "custom", "alerts").is_err(), "{attr}");
            let ok = format!("<svg><stop {attr}=\"#ff0000\"></stop></svg>");
            assert!(check_custom_html(&ok, &HashSet::new(), &[], "custom", "alerts").is_ok(), "{attr}");
        }
        for bad in ["image(\"x.png\")", "u/**/rl(#a)x", "image-set(x 1x)"] {
            let html = format!("<svg><rect fill=\"{bad}\"></rect></svg>");
            assert!(check_custom_html(&html, &HashSet::new(), &[], "custom", "alerts").is_err(), "{bad}");
        }
    }

    #[test]
    fn fragment_urls_are_judged_the_same_before_and_after_canonicalization() {
        for ok in ["url(#g1)", "url('#g1')", "url(\"#g1\")", " URL( #g:1 ) "] {
            assert!(is_fragment_url_only(ok), "{ok}");
            let html = format!("<svg><rect fill=\"{}\"></rect></svg>", ok.replace('"', "&quot;"));
            assert!(check_custom_html(&html, &HashSet::new(), &[], "custom", "alerts").is_ok(), "{ok}");
        }
        for bad in [
            "url/**/(#g1)",
            "\\75 rl(#g1)",
            "url(#g1) url(#g2)",
            "url('#g1\")",
            "url(# g1)",
            "url(https://x.test/a.svg#g)",
        ] {
            assert!(!is_fragment_url_only(bad), "{bad}");
            let html = format!("<svg><rect fill=\"{}\"></rect></svg>", bad.replace('"', "&quot;"));
            assert!(check_custom_html(&html, &HashSet::new(), &[], "custom", "alerts").is_err(), "{bad}");
        }
    }

    #[test]
    fn unquoted_urls_end_at_the_bracket_and_never_open_a_string() {
        // The quote inside `url(data:image/")` is a bad url to a browser, so the `\22 ` after it
        // is not inside a string and becomes a quote, and the next url is a relative fetch.
        for bad in [
            r#"a{x:url(data:image/");background:url(\22 data:image/../../api/v1/x)}"#,
            r#"a{x:url(data:image/');background:url(\27 data:image/../../api/v1/x)}"#,
        ] {
            assert!(check_css("css", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn nested_escapes_reach_a_fixed_point() {
        let once = canonicalize_css(r"a{x:\5c 5c d }");
        assert_eq!(canonicalize_css(&once), once);
        assert!(!once.contains('\r'));
    }

    #[test]
    fn picture_attributes_allow_only_picture_hosts_not_the_font_host() {
        for ok in ["https://cdn.discordapp.com/a.png", "https://static-cdn.jtvnw.net/a.png", "data:image/png;base64,AA"]
        {
            assert!(url_attr_ok(ok), "{ok}");
        }
        assert!(!url_attr_ok("https://fonts.gstatic.com/s/a.png"));
        let html = "<img src=\"https://fonts.gstatic.com/s/a.png\">";
        assert!(check_custom_html(html, &HashSet::new(), &[], "custom", "alerts").is_err());
    }

    /// The same cases run against `packages/api` (checkAndCanonicalizeCss) and the sandbox
    /// bootstrap in the web repo (`css-canon-parity.json`, kept byte-identical in both).
    #[test]
    fn css_canonicalization_matches_the_shared_parity_corpus() {
        let corpus: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/css-canon-parity.json")).unwrap();
        assert!(corpus.len() > 50);
        for case in corpus {
            let name = case["name"].as_str().unwrap();
            let css = case["css"].as_str().unwrap();
            match case["canon"].as_str() {
                Some(canon) => {
                    assert_eq!(check_css_canonical("css", css).as_deref(), Ok(canon), "{name}");
                    assert_eq!(render_safe_css(css), canon, "{name}");
                    assert_eq!(check_css_canonical("css", canon).as_deref(), Ok(canon), "{name} (second pass)");
                    assert_eq!(canonicalize_css(canon), canon, "{name} (idempotent)");
                }
                None => {
                    assert!(check_css_canonical("css", css).is_err(), "{name}");
                    assert_eq!(render_safe_css(css), "", "{name}");
                }
            }
        }
    }
}
