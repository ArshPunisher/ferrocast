//! Pure generator from a [`ReelDoc`] and resolved font family names to an ASS v4+ subtitle script.
//!
//! All user-supplied strings (caption words, titles, resolved font family names) are treated as
//! untrusted and escaped so no override block, ASS newline/space escape, or injected event line can
//! reach libass.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::doc::{
    Align, CaptionMode, Captions, FontKind, FontRef, Ms, Plate, ReelDoc, TextAnim, TextItem, TextStyle, Word,
};

/// Maximum pause (ms) between consecutive words in the same caption line.
const CAPTION_PAUSE_BREAK_MS: Ms = 700;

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

/// Groups caption words into display lines by `max_words` and pauses strictly over 700 ms.
pub fn group_caption_words(words: &[Word], max_words: u8) -> Vec<Vec<&Word>> {
    let cap = usize::from(max_words.clamp(1, 8));
    let mut lines: Vec<Vec<&Word>> = Vec::new();
    let mut cur: Vec<&Word> = Vec::new();
    let mut prev_end: Option<Ms> = None;

    for w in words {
        if w.text.trim().is_empty() || w.end <= w.at {
            continue;
        }
        let pause_break = prev_end.is_some_and(|pe| w.at.saturating_sub(pe) > CAPTION_PAUSE_BREAK_MS);
        if !cur.is_empty() && (cur.len() >= cap || pause_break) {
            lines.push(std::mem::take(&mut cur));
        }
        cur.push(w);
        prev_end = Some(w.end);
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

fn emit_title_events(out: &mut String, idx: usize, item: &TextItem, cw: u32, ch: u32) {
    if item.dur == 0 {
        return;
    }
    let raw = if item.style.upper { item.text.to_uppercase() } else { item.text.clone() };
    let escaped = escape_text(&raw);
    let start = item.at;
    let end = item.at.saturating_add(item.dur);
    let dur = item.dur;
    let enter_dur = if item.enter == TextAnim::None { 0 } else { item.enter_dur.min(dur) };
    let exit_dur = if item.exit == TextAnim::None { 0 } else { item.exit_dur.min(dur.saturating_sub(enter_dur)) };

    let base_scale = item.place.scale * 100.0;
    // ASS `\frz` is counter-clockwise; negate so positive rotation turns clockwise like CSS/Canvas.
    let rot = -item.place.rotation;
    let rot_tag = if rot.abs() > 1e-4 { format!(r"\frz{rot:.2}") } else { String::new() };
    let an_tag = format!(r"\an{}\q2", align_num(item.align));

    let enter_moves = enter_dur > 0 && is_move_anim(item.enter);
    let exit_moves = exit_dur > 0 && is_move_anim(item.exit);

    let layer_text = u32::from(item.lane) * 2 + 1;
    let layer_plate = u32::from(item.lane) * 2;

    if enter_moves && exit_moves {
        // ASS allows only one `\move` per event; split cleanly at the resting midpoint.
        let rest = dur.saturating_sub(enter_dur).saturating_sub(exit_dur);
        let split = enter_dur + rest / 2;
        let mid = start.saturating_add(split);

        let (ex, ey) = anim_offset(item.enter, cw, ch, true);
        let pos_in = format!(
            r"\move({:.1},{:.1},{:.1},{:.1},0,{enter_dur})",
            item.place.x + ex,
            item.place.y + ey,
            item.place.x,
            item.place.y
        );
        let fade_in = format!(r"\fad({enter_dur},0)");
        let scale_in = format!(r"\fscx{base_scale:.2}\fscy{base_scale:.2}");
        emit_title_pair(
            out,
            idx,
            item.style.plate.is_some(),
            layer_plate,
            layer_text,
            start,
            mid,
            &format!("{{{an_tag}{pos_in}{scale_in}{rot_tag}{fade_in}}}"),
            &escaped,
        );

        let (ox, oy) = anim_offset(item.exit, cw, ch, false);
        let part2_dur = end.saturating_sub(mid);
        let move_t1 = part2_dur.saturating_sub(exit_dur);
        let pos_out = format!(
            r"\move({:.1},{:.1},{:.1},{:.1},{move_t1},{part2_dur})",
            item.place.x,
            item.place.y,
            item.place.x + ox,
            item.place.y + oy
        );
        let fade_out = format!(r"\fad(0,{exit_dur})");
        emit_title_pair(
            out,
            idx,
            item.style.plate.is_some(),
            layer_plate,
            layer_text,
            mid,
            end,
            &format!("{{{an_tag}{pos_out}{scale_in}{rot_tag}{fade_out}}}"),
            &escaped,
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

    let mut scale_tag = if item.enter == TextAnim::Pop && enter_dur > 0 {
        let s0 = base_scale * 0.60;
        let peak = base_scale * 1.08;
        let t_peak = (enter_dur * 7 / 10).max(1);
        format!(
            r"\fscx{s0:.2}\fscy{s0:.2}\t(0,{t_peak},\fscx{peak:.2}\fscy{peak:.2})\t({t_peak},{enter_dur},\fscx{base_scale:.2}\fscy{base_scale:.2})"
        )
    } else {
        format!(r"\fscx{base_scale:.2}\fscy{base_scale:.2}")
    };

    if item.exit == TextAnim::Pop && exit_dur > 0 {
        let t0 = dur.saturating_sub(exit_dur);
        let s_end = base_scale * 0.60;
        let _ = write!(scale_tag, r"\t({t0},{dur},\fscx{s_end:.2}\fscy{s_end:.2})");
    }

    let fad_in = match item.enter {
        TextAnim::None => 0,
        TextAnim::Pop => (enter_dur / 3).min(80),
        _ => enter_dur,
    };
    let fad_out = match item.exit {
        TextAnim::None => 0,
        TextAnim::Pop => (exit_dur / 2).min(100),
        _ => exit_dur,
    };
    let fad_tag = if fad_in > 0 || fad_out > 0 { format!(r"\fad({fad_in},{fad_out})") } else { String::new() };

    emit_title_pair(
        out,
        idx,
        item.style.plate.is_some(),
        layer_plate,
        layer_text,
        start,
        end,
        &format!("{{{an_tag}{pos_tag}{scale_tag}{rot_tag}{fad_tag}}}"),
        &escaped,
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
    escaped_text: &str,
) {
    if has_plate {
        let inner = tags.trim_start_matches('{').trim_end_matches('}');
        let plate_line = format!(r"{{\1a&HFF&{inner}}}{escaped_text}");
        write_dialogue(out, layer_plate, start, end, &format!("TP{idx}"), &plate_line);
    }
    write_dialogue(out, layer_text, start, end, &format!("T{idx}"), &format!("{tags}{escaped_text}"));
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
                if i > 0 {
                    // The space takes nothing from the lit word before it: not its size or its box.
                    text_line.push_str(r"{\fscx100\fscy100} ");
                    let _ = write!(plate_line, r"{{\fscx100\fscy100\3c{line_plate_bgr}\3a&H{line_plate_alpha:02X}&}} ");
                }
                let is_active = i == active_idx;
                let hidden_future = cap.mode == CaptionMode::Build && i > active_idx;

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

                if cap.mode == CaptionMode::Pop && is_active {
                    let _ = write!(
                        text_line,
                        r"{{\1a&H00&\3a&H00&\4a&H00&\1c{text_col}\fscx115\fscy115\t(0,{settle},\fscx100\fscy100)}}{}",
                        prepared[i]
                    );
                } else {
                    let _ =
                        write!(text_line, r"{{\1a&H00&\3a&H00&\4a&H00&\1c{text_col}\fscx100\fscy100}}{}", prepared[i]);
                }

                if has_plate_layer {
                    // The box grows with the popped word, or the two drift apart.
                    if cap.mode == CaptionMode::Pop && is_active {
                        let _ = write!(plate_line, r"{{\fscx115\fscy115\t(0,{settle},\fscx100\fscy100)}}");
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
