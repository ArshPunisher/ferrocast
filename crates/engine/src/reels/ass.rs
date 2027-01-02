//! Pure generator from a [`ReelDoc`] and resolved font family names to an ASS v4+ subtitle script.
//!
//! All user-supplied strings (caption words, titles, resolved font family names) are treated as
//! untrusted and escaped so no override block, ASS newline/space escape, or injected event line can
//! reach libass.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::doc::{
    Align, CaptionMode, Captions, FontKind, FontRef, LineMark, Ms, Plate, ReelDoc, TextAnim, TextItem, TextStyle, Word,
};

/// Maximum prosodic pause (ms) between consecutive words in the same caption line.
const CAPTION_PAUSE_BREAK_MS: Ms = 180;

/// Word joiner (invisible, zero-width under HarfBuzz) inserted after literal backslashes so
/// `\N`, `\n`, `\h`, `\{`, or a trailing `\` before an ASS override tag cannot trigger ASS
/// commands while rendering identically to `\`.
const WORD_JOINER: char = '\u{2060}';

/// Key identifying a [`FontRef`] in [`ResolvedFonts`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct FontKey {
    pub kind: u8,
    pub name: String,
}

impl FontKey {
    pub fn from_ref(r: &FontRef) -> Self {
        let kind = match r.kind {
            FontKind::Builtin => 0,
            FontKind::Import => 1,
            FontKind::Pack => 2,
        };
        Self { kind, name: r.name.clone() }
    }
}

/// Resolved font family names for [`FontRef`] values in a [`ReelDoc`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedFonts {
    map: BTreeMap<FontKey, String>,
}

impl ResolvedFonts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, font: &FontRef, family: impl Into<String>) {
        self.map.insert(FontKey::from_ref(font), family.into());
    }

    /// Returns a sanitized ASS `Fontname` for `font`.
    pub fn family(&self, font: &FontRef) -> String {
        if let Some(name) = self.map.get(&FontKey::from_ref(font)) {
            return sanitize_style_field(name);
        }
        let fallback = match font.kind {
            FontKind::Builtin => font.name.as_str(),
            FontKind::Import | FontKind::Pack => {
                font.name.rsplit('/').next().unwrap_or(font.name.as_str()).split('.').next().unwrap_or("Sans")
            }
        };
        sanitize_style_field(fallback)
    }
}

/// Sanitizes an ASS header/style field (like `Fontname`) so it cannot split comma columns, start
/// an override block, or inject a new line.
pub fn sanitize_style_field(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|&c| !c.is_control() && !matches!(c, ',' | '{' | '}' | '\\')).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() { "Sans".to_string() } else { trimmed.to_string() }
}

/// Escapes untrusted text for an ASS `Dialogue` `Text` field.
///
/// - `{` -> `\{` and `}` -> `\}` (renders literally as `{` and `}`, cannot open/close override blocks).
/// - `\` -> `\` + U+2060 (renders identically to `\`, prevents `\N`, `\n`, `\h`, `\{`, and
///   trailing `\` from affecting a following override block).
/// - `\r\n`, `\r`, `\n` -> `\N` (prevents line/event injection while keeping real line breaks).
/// - `\t` -> space; all other control characters are stripped.
/// - Commas are preserved (the `Text` field is the final column in `Dialogue:`).
pub fn escape_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str(r"\N");
            }
            '\n' => out.push_str(r"\N"),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '\\' => {
                out.push('\\');
                out.push(WORD_JOINER);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Returns `true` when `s` contains characters from joined/complex-shaping scripts (Devanagari,
/// Arabic, other Indic/SEA scripts) where letter spacing must stay `0` (REELS.md D13).
pub fn has_joined_script(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x0600..=0x06FF
                | 0x0700..=0x07BF
                | 0x07C0..=0x07FF
                | 0x08A0..=0x08FF
                | 0x0900..=0x0DFF
                | 0x0E00..=0x0EFF
                | 0x0F00..=0x0FFF
                | 0x1000..=0x109F
                | 0x1780..=0x17FF
                | 0x1800..=0x18AF
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
        )
    })
}

/// Converts `#RRGGBB` to ASS `&HBBGGRR&` for inline tags.
fn hex_to_inline_bgr(hex: &str) -> String {
    let (r, g, b) = parse_rgb_hex(hex);
    format!("&H{b:02X}{g:02X}{r:02X}&")
}

/// Converts `#RRGGBB` and ASS alpha (`0x00` opaque .. `0xFF` transparent) to `&HAABBGGRR`.
fn hex_to_style_colour(hex: &str, alpha: u8) -> String {
    let (r, g, b) = parse_rgb_hex(hex);
    format!("&H{alpha:02X}{b:02X}{g:02X}{r:02X}")
}

fn parse_rgb_hex(hex: &str) -> (u8, u8, u8) {
    let s = hex.strip_prefix('#').unwrap_or(hex);
    if s.len() == 6
        && s.is_ascii()
        && let (Ok(r), Ok(g), Ok(b)) =
            (u8::from_str_radix(&s[0..2], 16), u8::from_str_radix(&s[2..4], 16), u8::from_str_radix(&s[4..6], 16))
    {
        return (r, g, b);
    }
    (255, 255, 255)
}

fn opacity_to_ass_alpha(opacity_pct: f64) -> u8 {
    let alpha = (100.0 - opacity_pct.clamp(0.0, 100.0)) * 255.0 / 100.0;
    alpha.round().clamp(0.0, 255.0) as u8
}

/// Formats milliseconds as `H:MM:SS.cc` rounded to centiseconds.
pub fn format_time(ms: Ms) -> String {
    let cs = ms.saturating_add(5) / 10;
    let h = cs / 360_000;
    let m = (cs / 6_000) % 60;
    let s = (cs / 100) % 60;
    let c = cs % 100;
    format!("{h}:{m:02}:{s:02}.{c:02}")
}

/// The most words one caption line holds, whatever its words ask for.
const MAX_LINE_WORDS: usize = 8;

fn ends_sentence_punct(text: &str) -> bool {
    let trimmed = text.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '\u{FEFF}' | '"' | '\'' | '”' | '’' | ')' | ']' | '}' | '»')
    });
    matches!(trimmed.chars().last(), Some('.' | '!' | '?' | '।' | '॥'))
}

/// Groups caption words into display lines by `max_words`, pauses strictly over 180 ms, trailing
/// sentence punctuation (`.`, `!`, `?`, `।`, `॥`), and each word's own line mark. The editor
/// groups the same way (`groupCaptionLines` in `core/time.ts`).
pub fn group_caption_words(words: &[Word], max_words: u8) -> Vec<Vec<&Word>> {
    let cap = usize::from(max_words.clamp(1, 8));
    let mut lines: Vec<Vec<&Word>> = Vec::new();
    let mut cur: Vec<&Word> = Vec::new();
    let mut starts_line = false;

    for w in words {
        starts_line |= w.line == Some(LineMark::New);
        let empty_word = w.text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}').is_empty();
        if empty_word || w.end <= w.at {
            continue;
        }
        let prev = cur.last().copied();
        let pause_break = prev.is_some_and(|p| w.at.saturating_sub(p.end) > CAPTION_PAUSE_BREAK_MS);
        let punct_break = prev.is_some_and(|p| ends_sentence_punct(&p.text));
        let breaks =
            starts_line || (w.line != Some(LineMark::Same) && (cur.len() >= cap || pause_break || punct_break));
        if !cur.is_empty() && (breaks || cur.len() >= MAX_LINE_WORDS) {
            lines.push(std::mem::take(&mut cur));
        }
        starts_line = false;
        cur.push(w);
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn align_num(align: Align) -> u8 {
    match align {
        Align::Left => 4,
        Align::Center => 5,
        Align::Right => 6,
    }
}

fn write_style_line(
    out: &mut String,
    name: &str,
    fontname: &str,
    style: &TextStyle,
    align: u8,
    spacing: f64,
    plate: Option<(&Plate, f64)>,
) {
    let (primary, outline_col, back_col, border_style, outline, shadow) = match plate {
        Some((p, pad)) => {
            let alpha = opacity_to_ass_alpha(p.opacity);
            let box_col = hex_to_style_colour(&p.colour, alpha);
            ("&HFF000000".to_string(), box_col.clone(), box_col, 3, pad, 0.0)
        }
        None => (
            hex_to_style_colour(&style.colour, 0),
            hex_to_style_colour(&style.outline_colour, 0),
            hex_to_style_colour(&style.shadow_colour, 0),
            1,
            style.outline,
            style.shadow,
        ),
    };
    let _ = writeln!(
        out,
        "Style: {name},{fontname},{:.2},{primary},{primary},{outline_col},{back_col},0,0,0,0,100,100,{spacing:.2},0,{border_style},{outline:.2},{shadow:.2},{align},0,0,0,1",
        style.size
    );
}

fn write_dialogue(out: &mut String, layer: u32, start_ms: Ms, end_ms: Ms, style: &str, text: &str) {
    // Shorter than the file's clock can say: left out, not stretched over what comes next.
    if format_time(end_ms) == format_time(start_ms) {
        return;
    }
    let _ =
        writeln!(out, "Dialogue: {layer},{},{},{style},,0,0,0,,{text}", format_time(start_ms), format_time(end_ms),);
}

/// Renders `doc` titles and captions into a complete ASS v4+ script.
pub fn render_ass(doc: &ReelDoc, fonts: &ResolvedFonts) -> String {
    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "[Script Info]");
    let _ = writeln!(out, "ScriptType: v4.00+");
    let _ = writeln!(out, "PlayResX: {}", doc.canvas.w);
    let _ = writeln!(out, "PlayResY: {}", doc.canvas.h);
    let _ = writeln!(out, "WrapStyle: 2");
    let _ = writeln!(out, "ScaledBorderAndShadow: yes");
    let _ = writeln!(out);
    let _ = writeln!(out, "[V4+ Styles]");
    let _ = writeln!(
        out,
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, \
         Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, \
         Alignment, MarginL, MarginR, MarginV, Encoding"
    );

    for (idx, item) in doc.texts.iter().enumerate() {
        let font = fonts.family(&item.style.font);
        let align = align_num(item.align);
        let spacing = if has_joined_script(&item.text) { 0.0 } else { item.style.spacing };
        if let Some(p) = &item.style.plate {
            write_style_line(&mut out, &format!("TP{idx}"), &font, &item.style, align, spacing, Some((p, p.pad)));
        }
        write_style_line(&mut out, &format!("T{idx}"), &font, &item.style, align, spacing, None);
    }

    let active_captions = doc.captions.as_ref().filter(|c| c.on && !c.words.is_empty());
    if let Some(cap) = active_captions {
        let font = fonts.family(&cap.style.font);
        let spacing = cap.style.spacing;
        if cap.mode == CaptionMode::Plate || cap.style.plate.is_some() {
            let (plate_cfg, pad) = match &cap.style.plate {
                Some(p) => (p.clone(), p.pad),
                None => (
                    Plate {
                        colour: cap.active.clone(),
                        opacity: 100.0,
                        pad: (cap.style.size * 0.14).round().clamp(4.0, 40.0),
                    },
                    (cap.style.size * 0.14).round().clamp(4.0, 40.0),
                ),
            };
            write_style_line(&mut out, "CapPlate", &font, &cap.style, 5, spacing, Some((&plate_cfg, pad)));
        }
        write_style_line(&mut out, "Cap", &font, &cap.style, 5, spacing, None);
    }

    let _ = writeln!(out);
    let _ = writeln!(out, "[Events]");
    let _ = writeln!(out, "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text");

    for (idx, item) in doc.texts.iter().enumerate() {
        emit_title_events(&mut out, idx, item, doc.canvas.w, doc.canvas.h);
    }
    if let Some(cap) = active_captions {
        emit_caption_events(&mut out, cap);
    }

    out
}

fn is_move_anim(anim: TextAnim) -> bool {
    matches!(anim, TextAnim::Rise | TextAnim::Drop | TextAnim::SlideLeft | TextAnim::SlideRight)
}

fn anim_offset(anim: TextAnim, cw: u32, ch: u32, is_enter: bool) -> (f64, f64) {
    let dy = (f64::from(ch) * 0.04).clamp(24.0, 96.0);
    let dx = (f64::from(cw) * 0.10).clamp(40.0, 160.0);
    match (anim, is_enter) {
        (TextAnim::Rise, true) => (0.0, dy),
        (TextAnim::Rise, false) => (0.0, -dy),
        (TextAnim::Drop, true) => (0.0, -dy),
        (TextAnim::Drop, false) => (0.0, dy),
        (TextAnim::SlideLeft, true) => (dx, 0.0),
        (TextAnim::SlideLeft, false) => (-dx, 0.0),
        (TextAnim::SlideRight, true) => (-dx, 0.0),
        (TextAnim::SlideRight, false) => (dx, 0.0),
        _ => (0.0, 0.0),
    }
}

const SPIN_DEG: f64 = 180.0;
const FLIP_DEG: f64 = 90.0;

fn blur_radius_px(item: &TextItem) -> f64 {
    (item.style.size * item.place.scale * 0.16).clamp(4.0, 24.0)
}

fn anim_fade_in_ms(anim: TextAnim, enter_dur: Ms) -> Ms {
    match anim {
        TextAnim::None | TextAnim::Typewriter | TextAnim::Wipe => 0,
        TextAnim::Pop | TextAnim::Zoom | TextAnim::Bounce | TextAnim::Spin | TextAnim::Flip => (enter_dur / 3).min(80),
        TextAnim::Fade
        | TextAnim::Rise
        | TextAnim::Drop
        | TextAnim::SlideLeft
        | TextAnim::SlideRight
        | TextAnim::Blur => enter_dur,
    }
}

fn anim_fade_out_ms(anim: TextAnim, exit_dur: Ms) -> Ms {
    match anim {
        TextAnim::None | TextAnim::Typewriter | TextAnim::Wipe => 0,
        TextAnim::Pop | TextAnim::Zoom | TextAnim::Bounce | TextAnim::Spin | TextAnim::Flip => (exit_dur / 2).min(100),
        TextAnim::Fade
        | TextAnim::Rise
        | TextAnim::Drop
        | TextAnim::SlideLeft
        | TextAnim::SlideRight
        | TextAnim::Blur => exit_dur,
    }
}

fn is_indic_virama(c: char) -> bool {
    matches!(c as u32, 0x094D | 0x09CD | 0x0A4D | 0x0ACD | 0x0B4D | 0x0BCD | 0x0C4D | 0x0CCD | 0x0D4D)
}

fn is_indic_consonant(c: char) -> bool {
    matches!(
        c as u32,
        0x0915..=0x0939
            | 0x0958..=0x095F
            | 0x0978..=0x097F
            | 0x0995..=0x09B9
            | 0x09DC..=0x09DF
            | 0x0A15..=0x0A39
            | 0x0A59..=0x0A5E
            | 0x0A95..=0x0AB9
            | 0x0B15..=0x0B39
            | 0x0B95..=0x0BB9
            | 0x0C15..=0x0C39
            | 0x0C95..=0x0CB9
            | 0x0D15..=0x0D39
    )
}

fn is_grapheme_extend(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06ED
            | 0x0900..=0x0903
            | 0x093A..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0981..=0x0983
            | 0x09BC
            | 0x09BE..=0x09CD
            | 0x09D7
            | 0x09E2..=0x09E3
            | 0x09FE
            | 0x0A01..=0x0A03
            | 0x0A3C
            | 0x0A3E..=0x0A4D
            | 0x0A51
            | 0x0A70..=0x0A71
            | 0x0A75
            | 0x0A81..=0x0A83
            | 0x0ABC
            | 0x0ABE..=0x0ACD
            | 0x0AE2..=0x0AE3
            | 0x0AFA..=0x0AFF
            | 0x0B01..=0x0B03
            | 0x0B3C
            | 0x0B3E..=0x0B57
            | 0x0B62..=0x0B63
            | 0x0B82..=0x0B83
            | 0x0BBE..=0x0BCD
            | 0x0BD7
            | 0x0C00..=0x0C04
            | 0x0C3C
            | 0x0C3E..=0x0C56
            | 0x0C62..=0x0C63
            | 0x0C81..=0x0C83
            | 0x0CBC
            | 0x0CBE..=0x0CD6
            | 0x0CE2..=0x0CE3
            | 0x0D00..=0x0D03
            | 0x0D3B..=0x0D3C
            | 0x0D3E..=0x0D4D
            | 0x0D57
            | 0x0D62..=0x0D63
            | 0x0D81..=0x0D83
            | 0x0DCA..=0x0DDF
            | 0x0DF2..=0x0DF3
            | 0x0E31
            | 0x0E33..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB3..=0x0EBC
            | 0x0EC8..=0x0ECE
            | 0x1160..=0x11FF
            | 0x17B6..=0x17D3
            | 0x200C..=0x200D
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1F3FB..=0x1F3FF
            | 0xE0020..=0xE007F
            | 0xE0100..=0xE01EF
    )
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

/// Splits `s` into extended grapheme clusters (including Indic virama conjuncts and ZWJ/combining marks).
pub fn split_graphemes(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut prev: Option<char> = None;
    let mut ri_run = 0usize;

    for (idx, ch) in s.char_indices() {
        let Some(p) = prev else {
            prev = Some(ch);
            ri_run = usize::from(is_regional_indicator(ch));
            continue;
        };
        let join = (p == '\r' && ch == '\n')
            || (p == '\u{200D}' && !ch.is_control())
            || is_grapheme_extend(ch)
            || (is_indic_virama(p) && is_indic_consonant(ch))
            || (is_regional_indicator(ch) && ri_run % 2 == 1);
        if !join {
            out.push(&s[start..idx]);
            start = idx;
        }
        if is_regional_indicator(ch) {
            ri_run += 1;
        } else {
            ri_run = 0;
        }
        prev = Some(ch);
    }
    if !s.is_empty() {
        out.push(&s[start..]);
    }
    out
}

fn split_lines_norm(raw: &str) -> Vec<String> {
    raw.replace("\r\n", "\n").replace('\r', "\n").split('\n').map(str::to_owned).collect()
}

/// The left and right edge a wipe runs between: what the turned text can cover at most.
fn wipe_x_bounds(item: &TextItem, lines: &[String], cw: u32) -> (i32, i32) {
    let (style, place) = (&item.style, &item.place);
    let max_chars = lines.iter().map(|l| split_graphemes(l).len()).max().unwrap_or(1).max(1) as f64;
    let size = style.size * place.scale;
    let pad = style.plate.as_ref().map_or(0.0, |p| p.pad);
    let margin = style.outline * 2.0 + style.shadow + pad * 2.0 + size * 0.4 + 12.0;
    let width = max_chars * (size * 0.82 + style.spacing.max(0.0) * place.scale) + margin;
    let height = lines.len().max(1) as f64 * size + margin;
    let (left, right) = match item.align {
        Align::Left => (-margin * 0.5, width - margin * 0.5),
        Align::Right => (margin * 0.5 - width, margin * 0.5),
        Align::Center => (-width * 0.5, width * 0.5),
    };
    let (sin, cos) = place.rotation.to_radians().sin_cos();
    let (a, b, up) = (left * cos, right * cos, (height * 0.5 * sin).abs());
    let x0 = (place.x + a.min(b) - up).clamp(0.0, f64::from(cw));
    let x1 = (place.x + a.max(b) + up).clamp(x0, f64::from(cw));
    (x0.round() as i32, x1.round() as i32)
}

fn append_scale_tags(
    out: &mut String,
    base_scale: f64,
    enter: Option<(TextAnim, Ms)>,
    exit: Option<(TextAnim, Ms, Ms)>,
) {
    let init = match enter {
        Some((TextAnim::Pop, _)) => base_scale * 0.60,
        Some((TextAnim::Zoom, _)) => base_scale * 0.20,
        Some((TextAnim::Bounce, _)) => base_scale * 0.35,
        _ => base_scale,
    };
    let _ = write!(out, r"\fscx{init:.2}\fscy{init:.2}");
    if let Some((anim, dur)) = enter
        && dur > 0
    {
        match anim {
            TextAnim::Pop => {
                let peak = base_scale * 1.08;
                let t_peak = (dur * 7 / 10).max(1);
                let _ = write!(
                    out,
                    r"\t(0,{t_peak},\fscx{peak:.2}\fscy{peak:.2})\t({t_peak},{dur},\fscx{base_scale:.2}\fscy{base_scale:.2})"
                );
            }
            TextAnim::Bounce => {
                let peak = base_scale * 1.22;
                let t_peak = (dur * 13 / 20).max(1);
                let _ = write!(
                    out,
                    r"\t(0,{t_peak},\fscx{peak:.2}\fscy{peak:.2})\t({t_peak},{dur},\fscx{base_scale:.2}\fscy{base_scale:.2})"
                );
            }
            TextAnim::Zoom => {
                let _ = write!(out, r"\t(0,{dur},\fscx{base_scale:.2}\fscy{base_scale:.2})");
            }
            _ => {}
        }
    }
    if let Some((anim, t0, dur)) = exit
        && dur > t0
    {
        match anim {
            TextAnim::Pop => {
                let s_end = base_scale * 0.60;
                let _ = write!(out, r"\t({t0},{dur},\fscx{s_end:.2}\fscy{s_end:.2})");
            }
            TextAnim::Zoom => {
                let s_end = base_scale * 0.20;
                let _ = write!(out, r"\t({t0},{dur},\fscx{s_end:.2}\fscy{s_end:.2})");
            }
            TextAnim::Bounce => {
                let out_dur = dur - t0;
                let t_peak = t0 + (out_dur * 3 / 10).max(1);
                let peak = base_scale * 1.14;
                let s_end = base_scale * 0.35;
                let _ = write!(
                    out,
                    r"\t({t0},{t_peak},\fscx{peak:.2}\fscy{peak:.2})\t({t_peak},{dur},\fscx{s_end:.2}\fscy{s_end:.2})"
                );
            }
            _ => {}
        }
    }
}

fn append_rot_flip_blur_tags(
    out: &mut String,
    base_rot: f64,
    blur_px: f64,
    enter: Option<(TextAnim, Ms)>,
    exit: Option<(TextAnim, Ms, Ms)>,
) {
    let enter_spin = matches!(enter, Some((TextAnim::Spin, d)) if d > 0);
    let exit_spin = matches!(exit, Some((TextAnim::Spin, t0, d)) if d > t0);
    if enter_spin || exit_spin || base_rot.abs() > 1e-4 {
        let spin_in = SPIN_DEG.clamp(0.0, 360.0);
        let init_rot = if enter_spin { base_rot + spin_in } else { base_rot };
        let _ = write!(out, r"\frz{init_rot:.2}");
        if let Some((TextAnim::Spin, d)) = enter
            && d > 0
        {
            let _ = write!(out, r"\t(0,{d},\frz{base_rot:.2})");
        }
        if let Some((TextAnim::Spin, t0, d)) = exit
            && d > t0
        {
            let end_rot = base_rot - spin_in;
            let _ = write!(out, r"\t({t0},{d},\frz{end_rot:.2})");
        }
    }

    let flip_deg = FLIP_DEG.clamp(0.0, 90.0);
    if let Some((TextAnim::Flip, d)) = enter
        && d > 0
    {
        let _ = write!(out, r"\fry{flip_deg:.2}\t(0,{d},\fry0.00)");
    }
    if let Some((TextAnim::Flip, t0, d)) = exit
        && d > t0
    {
        let end_fry = -flip_deg;
        let _ = write!(out, r"\t({t0},{d},\fry{end_fry:.2})");
    }

    if let Some((TextAnim::Blur, d)) = enter
        && d > 0
    {
        let _ = write!(out, r"\blur{blur_px:.2}\t(0,{d},\blur0.00)");
    }
    if let Some((TextAnim::Blur, t0, d)) = exit
        && d > t0
    {
        let _ = write!(out, r"\t({t0},{d},\blur{blur_px:.2})");
    }
}

fn build_typewriter_body(
    lines: &[String],
    enter_tw: Option<Ms>,
    exit_tw: Option<(Ms, Ms)>,
    plate_alpha: Option<u8>,
) -> String {
    let split_lines: Vec<Vec<&str>> = lines.iter().map(|l| split_graphemes(l)).collect();
    let total_n: usize = split_lines.iter().map(Vec::len).sum();
    if total_n == 0 || (enter_tw.is_none() && exit_tw.is_none()) {
        return lines.iter().map(|l| escape_text(l)).collect::<Vec<_>>().join(r"\N");
    }

    let mut out = String::new();
    let mut g_idx = 0usize;
    for (li, grs) in split_lines.iter().enumerate() {
        if li > 0 {
            out.push_str(r"\N");
        }
        for &g in grs {
            let rev = enter_tw.map(|in_dur| ((g_idx + 1) as u64 * in_dur / (total_n + 1) as u64) as Ms);
            let hide = exit_tw.map(|(t0, exit_dur)| {
                let rev_idx = total_n - g_idx;
                t0 + (rev_idx as u64 * exit_dur / (total_n + 1) as u64) as Ms
            });
            let mut tags = String::new();
            let (off, on) = match plate_alpha {
                Some(pa) => (r"\3a&HFF&\4a&HFF&".to_owned(), format!(r"\3a&H{pa:02X}&\4a&H{pa:02X}&")),
                None => (r"\alpha&HFF&".to_owned(), r"\alpha&H00&".to_owned()),
            };
            // `\t(0,0,…)` would mean the whole event to libass, so what happens at once is set at once.
            match rev {
                Some(0) => tags.push_str(&on),
                Some(rev) => {
                    let _ = write!(tags, r"{off}\t({rev},{rev},{on})");
                }
                None => {}
            }
            match hide {
                Some(0) => tags.push_str(&off),
                Some(hide) => {
                    let _ = write!(tags, r"\t({hide},{hide},{off})");
                }
                None => {}
            }
            let _ = write!(out, "{{{tags}}}{}", escape_text(g));
            g_idx += 1;
        }
    }
    out
}

fn emit_title_events(out: &mut String, idx: usize, item: &TextItem, cw: u32, ch: u32) {
    if item.dur == 0 {
        return;
    }
    let raw = if item.style.upper { item.text.to_uppercase() } else { item.text.clone() };
    let lines = split_lines_norm(&raw);
    let escaped = escape_text(&raw);
    let start = item.at;
    let end = item.at.saturating_add(item.dur);
    let dur = item.dur;
    let enter_dur = if item.enter == TextAnim::None { 0 } else { item.enter_dur.min(dur) };
    let exit_dur = if item.exit == TextAnim::None { 0 } else { item.exit_dur.min(dur.saturating_sub(enter_dur)) };

    let base_scale = item.place.scale * 100.0;
    // ASS `\frz` is counter-clockwise; negate so positive rotation turns clockwise like CSS/Canvas.
    let base_rot = -item.place.rotation;
    let blur_px = blur_radius_px(item);
    let an_tag = format!(r"\an{}\q2", align_num(item.align));

    let enter_moves = enter_dur > 0 && is_move_anim(item.enter);
    let exit_moves = exit_dur > 0 && is_move_anim(item.exit);
    let enter_wipe = enter_dur > 0 && item.enter == TextAnim::Wipe;
    let exit_wipe = exit_dur > 0 && item.exit == TextAnim::Wipe;

    let layer_text = u32::from(item.lane) * 2 + 1;
    let layer_plate = u32::from(item.lane) * 2;
    let plate_alpha = item.style.plate.as_ref().map(|p| opacity_to_ass_alpha(p.opacity));
    let has_plate = plate_alpha.is_some();

    // Split into enter-half and exit-half events whenever two `\move` tags or an exit `\clip` wipe
    // would otherwise fight a single-event tag timeline.
    if (enter_moves && exit_moves) || exit_wipe {
        let rest = dur.saturating_sub(enter_dur).saturating_sub(exit_dur);
        let split = enter_dur + rest / 2;
        let mid = start.saturating_add(split);
        let (wx0, wx1) = wipe_x_bounds(item, &lines, cw);

        let pos_in = if enter_moves {
            let (ex, ey) = anim_offset(item.enter, cw, ch, true);
            format!(
                r"\move({:.1},{:.1},{:.1},{:.1},0,{enter_dur})",
                item.place.x + ex,
                item.place.y + ey,
                item.place.x,
                item.place.y
            )
        } else {
            format!(r"\pos({:.1},{:.1})", item.place.x, item.place.y)
        };
        let mut tags_in = format!("{an_tag}{pos_in}");
        append_scale_tags(&mut tags_in, base_scale, (enter_dur > 0).then_some((item.enter, enter_dur)), None);
        append_rot_flip_blur_tags(
            &mut tags_in,
            base_rot,
            blur_px,
            (enter_dur > 0).then_some((item.enter, enter_dur)),
            None,
        );
        if enter_wipe {
            let _ = write!(tags_in, r"\clip({wx0},0,{wx0},{ch})\t(0,{enter_dur},\clip({wx0},0,{wx1},{ch}))");
            if enter_dur < split {
                let _ = write!(tags_in, r"\t({enter_dur},{enter_dur},\clip(0,0,{cw},{ch}))");
            }
        }
        let fad_in = if enter_dur > 0 { anim_fade_in_ms(item.enter, enter_dur) } else { 0 };
        if fad_in > 0 {
            let _ = write!(tags_in, r"\fad({fad_in},0)");
        }
        let enter_tw = (enter_dur > 0 && item.enter == TextAnim::Typewriter).then_some(enter_dur);
        let text_in =
            if enter_tw.is_some() { build_typewriter_body(&lines, enter_tw, None, None) } else { escaped.clone() };
        let plate_in = if enter_tw.is_some() {
            plate_alpha.map(|pa| build_typewriter_body(&lines, enter_tw, None, Some(pa)))
        } else {
            None
        };
        emit_title_pair(
            out,
            idx,
            has_plate,
            layer_plate,
            layer_text,
            start,
            mid,
            &format!("{{{tags_in}}}"),
            &text_in,
            plate_in.as_deref(),
        );

        let part2_dur = end.saturating_sub(mid);
        let exit_t0 = part2_dur.saturating_sub(exit_dur);
        let pos_out = if exit_moves {
            let (ox, oy) = anim_offset(item.exit, cw, ch, false);
            format!(
                r"\move({:.1},{:.1},{:.1},{:.1},{exit_t0},{part2_dur})",
                item.place.x,
                item.place.y,
                item.place.x + ox,
                item.place.y + oy
            )
        } else {
            format!(r"\pos({:.1},{:.1})", item.place.x, item.place.y)
        };
        let mut tags_out = format!("{an_tag}{pos_out}");
        append_scale_tags(&mut tags_out, base_scale, None, (exit_dur > 0).then_some((item.exit, exit_t0, part2_dur)));
        append_rot_flip_blur_tags(
            &mut tags_out,
            base_rot,
            blur_px,
            None,
            (exit_dur > 0).then_some((item.exit, exit_t0, part2_dur)),
        );
        if exit_wipe {
            // `wx0..wx1` is a guess at the letters' width, so it may only cut once the exit begins.
            // `\t(0,0,…)` would mean the whole event to libass, not its first moment.
            if exit_t0 == 0 {
                let _ = write!(tags_out, r"\clip({wx0},0,{wx1},{ch})");
            } else {
                let _ = write!(tags_out, r"\clip(0,0,{cw},{ch})\t({exit_t0},{exit_t0},\clip({wx0},0,{wx1},{ch}))");
            }
            let _ = write!(tags_out, r"\t({exit_t0},{part2_dur},\clip({wx1},0,{wx1},{ch}))");
        }
        let fad_out = if exit_dur > 0 { anim_fade_out_ms(item.exit, exit_dur) } else { 0 };
        if fad_out > 0 {
            let _ = write!(tags_out, r"\fad(0,{fad_out})");
        }
        let exit_tw = (exit_dur > 0 && item.exit == TextAnim::Typewriter).then_some((exit_t0, exit_dur));
        let text_out = if exit_tw.is_some() { build_typewriter_body(&lines, None, exit_tw, None) } else { escaped };
        let plate_out = if exit_tw.is_some() {
            plate_alpha.map(|pa| build_typewriter_body(&lines, None, exit_tw, Some(pa)))
        } else {
            None
        };
        emit_title_pair(
            out,
            idx,
            has_plate,
            layer_plate,
            layer_text,
            mid,
            end,
            &format!("{{{tags_out}}}"),
            &text_out,
            plate_out.as_deref(),
        );
        return;
    }

    let pos_tag = if enter_moves {
        let (dx, dy) = anim_offset(item.enter, cw, ch, true);
        format!(
            r"\move({:.1},{:.1},{:.1},{:.1},0,{enter_dur})",
            item.place.x + dx,
            item.place.y + dy,
            item.place.x,
            item.place.y
        )
    } else if exit_moves {
        let (dx, dy) = anim_offset(item.exit, cw, ch, false);
        format!(
            r"\move({:.1},{:.1},{:.1},{:.1},{},{dur})",
            item.place.x,
            item.place.y,
            item.place.x + dx,
            item.place.y + dy,
            dur.saturating_sub(exit_dur)
        )
    } else {
        format!(r"\pos({:.1},{:.1})", item.place.x, item.place.y)
    };

    let exit_t0 = dur.saturating_sub(exit_dur);
    let mut tags = format!("{an_tag}{pos_tag}");
    append_scale_tags(
        &mut tags,
        base_scale,
        (enter_dur > 0).then_some((item.enter, enter_dur)),
        (exit_dur > 0).then_some((item.exit, exit_t0, dur)),
    );
    append_rot_flip_blur_tags(
        &mut tags,
        base_rot,
        blur_px,
        (enter_dur > 0).then_some((item.enter, enter_dur)),
        (exit_dur > 0).then_some((item.exit, exit_t0, dur)),
    );
    if enter_wipe {
        let (wx0, wx1) = wipe_x_bounds(item, &lines, cw);
        let _ = write!(tags, r"\clip({wx0},0,{wx0},{ch})\t(0,{enter_dur},\clip({wx0},0,{wx1},{ch}))");
        if enter_dur < dur {
            let _ = write!(tags, r"\t({enter_dur},{enter_dur},\clip(0,0,{cw},{ch}))");
        }
    }

    let fad_in = if enter_dur > 0 { anim_fade_in_ms(item.enter, enter_dur) } else { 0 };
    let fad_out = if exit_dur > 0 { anim_fade_out_ms(item.exit, exit_dur) } else { 0 };
    if fad_in > 0 || fad_out > 0 {
        let _ = write!(tags, r"\fad({fad_in},{fad_out})");
    }

    let enter_tw = (enter_dur > 0 && item.enter == TextAnim::Typewriter).then_some(enter_dur);
    let exit_tw = (exit_dur > 0 && item.exit == TextAnim::Typewriter).then_some((exit_t0, exit_dur));
    let (body, plate_body) = if enter_tw.is_some() || exit_tw.is_some() {
        (
            build_typewriter_body(&lines, enter_tw, exit_tw, None),
            plate_alpha.map(|pa| build_typewriter_body(&lines, enter_tw, exit_tw, Some(pa))),
        )
    } else {
        (escaped, None)
    };

    emit_title_pair(
        out,
        idx,
        has_plate,
        layer_plate,
        layer_text,
        start,
        end,
        &format!("{{{tags}}}"),
        &body,
        plate_body.as_deref(),
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_title_pair(
    out: &mut String,
    idx: usize,
    has_plate: bool,
    layer_plate: u32,
    layer_text: u32,
    start: Ms,
    end: Ms,
    tags: &str,
    text_body: &str,
    plate_body: Option<&str>,
) {
    if has_plate {
        let inner = tags.trim_start_matches('{').trim_end_matches('}');
        let body = plate_body.unwrap_or(text_body);
        let plate_line = format!(r"{{\1a&HFF&{inner}}}{body}");
        write_dialogue(out, layer_plate, start, end, &format!("TP{idx}"), &plate_line);
    }
    write_dialogue(out, layer_text, start, end, &format!("T{idx}"), &format!("{tags}{text_body}"));
}

fn prepare_caption_word(w: &Word, upper: bool) -> String {
    let flat = w.text.replace(['\r', '\n'], " ");
    let cased = if upper { flat.to_uppercase() } else { flat };
    escape_text(&cased)
}

fn emit_caption_events(out: &mut String, cap: &Captions) {
    let groups = group_caption_words(&cap.words, cap.max_words);
    if groups.is_empty() {
        return;
    }
    let base_bgr = hex_to_inline_bgr(&cap.style.colour);
    let active_bgr = hex_to_inline_bgr(&cap.active);
    let key_bgr = hex_to_inline_bgr(&cap.key);
    let has_line_plate = cap.style.plate.is_some();
    let has_plate_layer = cap.mode == CaptionMode::Plate || has_line_plate;
    let line_plate_alpha = cap.style.plate.as_ref().map_or(0xFF, |p| opacity_to_ass_alpha(p.opacity));
    let line_plate_bgr = cap.style.plate.as_ref().map_or_else(|| active_bgr.clone(), |p| hex_to_inline_bgr(&p.colour));

    let base_pos_tag = format!(r"\an5\q2\pos({:.1},{:.1})", cap.x, cap.y);

    for (g, group) in groups.iter().enumerate() {
        // A line stays while any of its words does, and makes way for the next one (the player's).
        let last_end = group.iter().map(|w| w.end).max().unwrap_or(0);
        let until = groups.get(g + 1).and_then(|n| n.first()).map_or(last_end, |n| last_end.min(n.at));
        let pos_tag = if group.iter().any(|w| has_joined_script(&w.text)) {
            format!(r"\an5\q2\fsp0\pos({:.1},{:.1})", cap.x, cap.y)
        } else {
            base_pos_tag.clone()
        };
        let prepared: Vec<String> = group.iter().map(|w| prepare_caption_word(w, cap.style.upper)).collect();

        if cap.mode == CaptionMode::None {
            let start = group[0].at;
            let end = until;
            let mut text_line = pos_tag.clone();
            let mut plate_line = format!(r"{pos_tag}\1a&HFF&\3a&H{line_plate_alpha:02X}&");
            text_line.insert(0, '{');
            text_line.push('}');
            plate_line.insert(0, '{');
            plate_line.push('}');

            for (i, w) in group.iter().enumerate() {
                if i > 0 {
                    text_line.push(' ');
                    plate_line.push(' ');
                }
                let col = if w.key { &key_bgr } else { &base_bgr };
                let _ = write!(text_line, r"{{\1c{col}}}{}", prepared[i]);
                plate_line.push_str(&prepared[i]);
            }
            if has_plate_layer {
                write_dialogue(out, 100, start, end, "CapPlate", &plate_line);
            }
            write_dialogue(out, 101, start, end, "Cap", &text_line);
            continue;
        }

        for (active_idx, w_active) in group.iter().enumerate() {
            let start = w_active.at;
            let end = if active_idx + 1 < group.len() {
                let next_at = group[active_idx + 1].at;
                next_at.min(until)
            } else {
                until
            };
            if end <= start {
                continue;
            }
            let word_dur = end.saturating_sub(start);
            let settle = (word_dur / 2).clamp(60, 140);

            let mut text_line = format!("{{{pos_tag}}}");
            let mut plate_line = format!("{{{pos_tag}\\1a&HFF&}}");

            for (i, w) in group.iter().enumerate() {
                let is_active = i == active_idx;
                let hidden_future = cap.mode == CaptionMode::Build && i > active_idx;
                if i > 0 {
                    // The space takes nothing from the lit word before it: not its size or its box.
                    text_line.push_str(r"{\fscx100\fscy100} ");
                    if hidden_future {
                        plate_line.push_str(r"{\fscx100\fscy100\3a&HFF&} ");
                    } else {
                        let _ =
                            write!(plate_line, r"{{\fscx100\fscy100\3c{line_plate_bgr}\3a&H{line_plate_alpha:02X}&}} ");
                    }
                }

                if hidden_future {
                    let _ = write!(text_line, r"{{\1a&HFF&\3a&HFF&\4a&HFF&}}{}", prepared[i]);
                    let _ = write!(plate_line, r"{{\3a&HFF&}}{}", prepared[i]);
                    continue;
                }

                let text_col = match cap.mode {
                    // In Plate mode, keep active non-key word in base colour for contrast against the active plate.
                    CaptionMode::Plate => {
                        if w.key {
                            &key_bgr
                        } else {
                            &base_bgr
                        }
                    }
                    _ => {
                        if w.key {
                            &key_bgr
                        } else if is_active {
                            &active_bgr
                        } else {
                            &base_bgr
                        }
                    }
                };

                let active_pop_pct: Option<u32> = if is_active {
                    match cap.mode {
                        CaptionMode::Pop => Some(115),
                        CaptionMode::Plate => Some(106),
                        _ => None,
                    }
                } else {
                    None
                };

                if let Some(pop_pct) = active_pop_pct {
                    let _ = write!(
                        text_line,
                        r"{{\1a&H00&\3a&H00&\4a&H00&\1c{text_col}\fscx{pop_pct}\fscy{pop_pct}\t(0,{settle},\fscx100\fscy100)}}{}",
                        prepared[i]
                    );
                } else {
                    let _ =
                        write!(text_line, r"{{\1a&H00&\3a&H00&\4a&H00&\1c{text_col}\fscx100\fscy100}}{}", prepared[i]);
                }

                if has_plate_layer {
                    // The box grows with the popped word, or the two drift apart.
                    if let Some(pop_pct) = active_pop_pct {
                        let _ = write!(plate_line, r"{{\fscx{pop_pct}\fscy{pop_pct}\t(0,{settle},\fscx100\fscy100)}}");
                    }
                    if cap.mode == CaptionMode::Plate && is_active {
                        let _ = write!(plate_line, r"{{\3c{active_bgr}\3a&H00&}}{}", prepared[i]);
                    } else if has_line_plate {
                        let _ =
                            write!(plate_line, r"{{\3c{line_plate_bgr}\3a&H{line_plate_alpha:02X}&}}{}", prepared[i]);
                    } else {
                        let _ = write!(plate_line, r"{{\3a&HFF&}}{}", prepared[i]);
                    }
                }
            }

            if has_plate_layer {
                write_dialogue(out, 100, start, end, "CapPlate", &plate_line);
            }
            write_dialogue(out, 101, start, end, "Cap", &text_line);
        }
    }
}
