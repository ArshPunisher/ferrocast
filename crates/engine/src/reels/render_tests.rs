use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ass::{ResolvedFonts, escape_text, group_caption_words, render_ass, sanitize_style_field, split_graphemes};
use super::doc::{
    Align, AudioItem, Back, Cam, Canvas, CaptionMode, Captions, Colour, Ease, FontKind, FontRef, Key, Layout,
    LayoutKind, LineMark, MediaKind, MediaRef, Overlay, Pane, PaneFrom, Place, Plate, Rect, ReelDoc, Segment, Sprite,
    TextAnim, TextItem, TextStyle, Track, Transition, TransitionKind, Word, Zoom,
};
use super::export::{ExportOptions, font_key, render_frame, render_reel};
use super::graph::{
    GraphAssets, GraphOptions, InputFormat, ResolvedFont, ResolvedInputs, ResolvedMedia, VideoEncoder, atempo_chain,
    build_export_args, build_frame_args, build_graph, crop_pixels, output_geometry,
};
use super::lut::{BAKED_SIZE, CubeLut, MAX_CUBE_BYTES, bake_cube, eval_colour, is_identity};
use crate::Engine;
use crate::clips::jobs::{JobKind, JobState, JobView, Made};
use crate::clips::parse_probe;

fn ok<T, E: std::fmt::Debug>(res: Result<T, E>, msg: &str) -> T {
    res.unwrap_or_else(|e| panic!("{msg}: {e:?}"))
}

fn full_doc() -> ReelDoc {
    ok(serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")), "parse full.json")
}

fn base_style(font: FontRef) -> TextStyle {
    TextStyle {
        font,
        size: 42.0,
        colour: "#ffffff".into(),
        outline: 3.0,
        outline_colour: "#000000".into(),
        shadow: 0.0,
        shadow_colour: "#000000".into(),
        plate: None,
        spacing: 0.0,
        upper: false,
    }
}

fn minimal_doc() -> ReelDoc {
    let mut media = std::collections::BTreeMap::new();
    media.insert("m".into(), MediaRef { kind: MediaKind::Clip, name: "m.mp4".into() });
    ReelDoc {
        v: 1,
        title: "t".into(),
        hashtags: vec![],
        canvas: Canvas { w: 360, h: 640, fps: 30 },
        style: None,
        media,
        main: vec![Segment {
            id: "s1".into(),
            media: "m".into(),
            cam: None,
            cam_area: None,
            start: 0,
            end: 2000,
            speed: 1.0,
            volume: 100.0,
            detached: false,
            layout: Layout {
                kind: LayoutKind::Full,
                back: Back::Color { color: "#000000".into() },
                panes: vec![Pane {
                    from: PaneFrom::Main,
                    crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                    dst: Rect { x: 0.0, y: 0.0, w: 360.0, h: 640.0 },
                    radius: 0.0,
                }],
            },
            zooms: vec![],
            colour: None,
            transition: None,
        }],
        overlays: vec![],
        texts: vec![],
        captions: None,
        audio: vec![],
        loudness: false,
        tracks: vec![],
        markers: vec![],
    }
}

#[test]
fn ass_escaping_blocks_overrides_and_events_while_preserving_visual_text() {
    assert_eq!(escape_text("{shot}"), r"\{shot\}");
    assert_eq!(escape_text("{\\p1}m 0 0 l 99 99"), "\\{\\\u{2060}p1\\}m 0 0 l 99 99");
    assert_eq!(escape_text(r"\N \n \h \ "), "\\\u{2060}N \\\u{2060}n \\\u{2060}h \\\u{2060} ");
    assert_eq!(escape_text("a\nb\r\nc\rd"), r"a\Nb\Nc\Nd");
    assert_eq!(escape_text("hi, world, 1,2"), "hi, world, 1,2");
    assert_eq!(escape_text("a\tb\u{0007}c"), "a bc");
    assert_eq!(escape_text(r"end\"), "\\\u{2060}".len().checked_sub(0).map(|_| "end\\\u{2060}").unwrap_or(""));

    // Malicious font family cannot inject Style columns, overrides, or new lines.
    assert_eq!(sanitize_style_field("Arial, 99\nDialogue: 0,{evil}\\"), "Arial 99Dialogue: 0evil");
    assert_eq!(sanitize_style_field(",{}\\\n"), "Sans");

    let mut doc = minimal_doc();
    doc.texts.push(TextItem {
        id: "t1".into(),
        lane: 0,
        at: 0,
        dur: 1000,
        text: "bad\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,pwned".into(),
        style: base_style(FontRef { kind: FontKind::Builtin, name: "Arial,evil\nStyle: x".into() }),
        place: Place { x: 180.0, y: 100.0, scale: 1.0, rotation: 0.0 },
        align: Align::Center,
        enter: TextAnim::None,
        enter_dur: 0,
        exit: TextAnim::None,
        exit_dur: 0,
    });
    doc.captions = Some(Captions {
        on: true,
        style: base_style(FontRef { kind: FontKind::Builtin, name: "Mukta".into() }),
        mode: CaptionMode::Colour,
        active: "#ffa424".into(),
        key: "#33d4ff".into(),
        x: 180.0,
        y: 500.0,
        max_words: 4,
        words: vec![
            Word { at: 0, end: 500, text: "{shot}".into(), key: false, line: None },
            Word { at: 500, end: 900, text: "a\\Nb\nc".into(), key: false, line: None },
            Word { at: 900, end: 1200, text: "yes,no".into(), key: false, line: None },
        ],
    });

    let ass = render_ass(&doc, &ResolvedFonts::new());
    let dialogue_lines: Vec<&str> = ass.lines().filter(|l| l.starts_with("Dialogue:")).collect();
    // 1 title event + 3 caption events = 4 exact Dialogue lines (no injected Dialogue line).
    assert_eq!(dialogue_lines.len(), 4, "{ass}");
    assert!(!ass.lines().any(|l| l.starts_with("Style: x")), "{ass}");
    assert!(ass.contains(r"bad\NDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,pwned"), "{ass}");
    assert!(ass.contains(r"\{shot\}"), "{ass}");
    assert!(ass.contains("yes,no"), "{ass}");
    assert!(ass.contains("a\\\u{2060}Nb c"), "{ass}");
}

#[test]
fn marks_of_indian_letters_stay_with_their_letter() {
    assert_eq!(split_graphemes("ਚੰਨ"), ["ਚੰ", "ਨ"]);
    assert_eq!(split_graphemes("ਪੱਕਾ"), ["ਪੱ", "ਕਾ"]);
    assert_eq!(split_graphemes("🏴󠁧󠁢󠁳󠁣󠁴󠁿a"), ["🏴󠁧󠁢󠁳󠁣󠁴󠁿", "a"]);
}

#[test]
fn nothing_is_stretched_over_the_whole_title_by_a_change_at_zero() {
    let mut d = full_doc();
    let t = &mut d.texts[0];
    (t.enter, t.enter_dur, t.exit, t.exit_dur, t.dur) = (TextAnim::None, 0, TextAnim::Wipe, 400, 400);
    assert!(!render_ass(&d, &ResolvedFonts::new()).contains(r"\t(0,0,"));
    let t = &mut d.texts[0];
    (t.enter, t.enter_dur, t.exit, t.exit_dur, t.dur) = (TextAnim::Typewriter, 20, TextAnim::None, 0, 2000);
    t.text = "long ".repeat(12);
    let ass = render_ass(&d, &ResolvedFonts::new());
    assert!(!ass.contains(r"\t(0,0,") && ass.contains(r"{\alpha&H00&}L"), "{ass}");
}

#[test]
fn a_wipe_covers_all_lines_of_a_turned_title() {
    let mut d = full_doc();
    let t = &mut d.texts[0];
    (t.enter, t.enter_dur, t.exit, t.exit_dur) = (TextAnim::Wipe, 200, TextAnim::None, 0);
    t.text = "I\nI\nI\nI\nI".into();
    (t.place.x, t.place.scale, t.place.rotation, t.style.size) = (540.0, 1.0, 90.0, 100.0);
    let ass = render_ass(&d, &ResolvedFonts::new());
    let clip = ass.lines().find_map(|l| l.split(r"\t(0,200,\clip(").nth(1)).expect("a wipe");
    let edges: Vec<f64> = clip.split([',', ')']).take(3).filter_map(|n| n.parse().ok()).collect();
    // Five lines of 100 lie side by side once the title is turned.
    assert!(edges[0] <= 290.0 && edges[2] >= 790.0, "{edges:?}");
}

#[test]
fn a_title_that_wipes_out_is_whole_until_it_leaves() {
    let mut d = full_doc();
    let t = &mut d.texts[0];
    (t.enter, t.enter_dur, t.exit, t.exit_dur, t.dur) = (TextAnim::Fade, 200, TextAnim::Wipe, 200, 2000);
    t.text = "GG".into();
    let ass = render_ass(&d, &ResolvedFonts::new());
    let last = ass.lines().rfind(|l| l.contains(r"\clip(")).expect("a wipe");
    // The width of the letters is only a guess here, so nothing may be cut before the exit begins.
    assert!(last.contains(r"\clip(0,0,1080,1920)\t("), "{last}");
}

#[test]
fn caption_lines_follow_the_marks_made_by_hand() {
    let word = |i: u64, line| Word { at: i * 400, end: i * 400 + 300, text: format!("w{i}"), key: false, line };
    let sizes = |words: &[Word], max| group_caption_words(words, max).iter().map(Vec::len).collect::<Vec<_>>();
    let (new, same) = (Some(LineMark::New), Some(LineMark::Same));

    // A mark starts a line early, and the lines after it count from there.
    let words: Vec<Word> = (0..6).map(|i| word(i, if i == 1 { new } else { None })).collect();
    assert_eq!(sizes(&words, 3), [1, 3, 2]);
    // `same` stays past max_words and past a pause.
    let mut words: Vec<Word> = (0..4).map(|i| word(i, if i > 0 { same } else { None })).collect();
    words[3].at += 5000;
    words[3].end += 5000;
    assert_eq!(sizes(&words, 2), [4]);
    // Eight words is the most one line holds.
    let words: Vec<Word> = (0..10).map(|i| word(i, if i > 0 { same } else { None })).collect();
    assert_eq!(sizes(&words, 3), [8, 2]);
    // A word that is never drawn hands its line start to the next one.
    let mut words: Vec<Word> = (0..4).map(|i| word(i, if i == 1 { new } else { None })).collect();
    words[1].text = " ".into();
    assert_eq!(sizes(&words, 8), [1, 2]);

    let json = serde_json::json!({ "at": 0, "end": 300, "text": "a", "line": "new" });
    let read: Word = serde_json::from_value(json.clone()).expect("a line mark");
    assert_eq!(read.line, new);
    assert_eq!(serde_json::to_value(&read).expect("json"), json);
}

#[test]
fn caption_lines_break_on_prosodic_pauses_and_punctuation_unless_joined() {
    let w = |at, end, text: &str, line| Word { at, end, text: text.into(), key: false, line };
    let words = vec![
        w(0, 200, "Wait!", None),
        w(250, 450, "really?", None),
        w(500, 700, "हाँ।", None),
        w(750, 950, "ठीक॥", None),
        // 180 ms gap stays together, 181 ms gap splits
        w(1130, 1300, "now", None),
        w(1480, 1600, "kept", None),
        w(1781, 1950, "next.", None),
        // LineMark::Same overrides both sentence punctuation and > 180 ms gap
        w(2400, 2600, "together", Some(LineMark::Same)),
    ];
    let grouped: Vec<Vec<&str>> =
        group_caption_words(&words, 5).into_iter().map(|g| g.into_iter().map(|x| x.text.as_str()).collect()).collect();
    assert_eq!(
        grouped,
        vec![vec!["Wait!"], vec!["really?"], vec!["हाँ।"], vec!["ठीक॥"], vec!["now", "kept"], vec!["next.", "together"]]
    );
}

#[test]
fn ass_caption_grouping_modes_and_playres() {
    let words = vec![
        Word { at: 0, end: 300, text: "one".into(), key: false, line: None },
        Word { at: 480, end: 800, text: "two".into(), key: false, line: None },
        // 181 ms pause forces a new line even below max_words
        Word { at: 981, end: 1300, text: "three.".into(), key: false, line: None },
        // Sentence punctuation starts a new line on the next word
        Word { at: 1350, end: 1650, text: "four".into(), key: false, line: None },
        Word { at: 1700, end: 2000, text: "five".into(), key: false, line: None },
        Word { at: 2050, end: 2350, text: "six".into(), key: false, line: None },
        Word { at: 2400, end: 2700, text: "seven".into(), key: false, line: None },
    ];
    let groups = group_caption_words(&words, 3);
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0].iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["one", "two"]);
    assert_eq!(groups[1].iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["three."]);
    assert_eq!(groups[2].iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["four", "five", "six"]);
    assert_eq!(groups[3].iter().map(|w| w.text.as_str()).collect::<Vec<_>>(), ["seven"]);

    let doc_base = full_doc();
    let mut fonts = ResolvedFonts::new();
    fonts.insert(&FontRef { kind: FontKind::Pack, name: "essentials/fonts/Anton-Regular.ttf".into() }, "Anton");

    for mode in [CaptionMode::None, CaptionMode::Colour, CaptionMode::Pop, CaptionMode::Plate, CaptionMode::Build] {
        let mut d = doc_base.clone();
        if let Some(c) = d.captions.as_mut() {
            c.mode = mode;
            c.style.spacing = 4.0;
        }
        let ass = render_ass(&d, &fonts);
        assert!(ass.contains("PlayResX: 1080") && ass.contains("PlayResY: 1920"));
        assert!(ass.contains("Style: T0,Anton,150.00"));
        assert!(ass.contains("Style: Cap,Mukta,130.00"));
        // Joined Devanagari script ("भाई") turns letter spacing off on that caption line.
        assert!(ass.contains(r"\fsp0"), "{ass}");

        let cap_text_events: Vec<&str> = ass.lines().filter(|l| l.starts_with("Dialogue: 101,")).collect();
        let cap_plate_events: Vec<&str> = ass.lines().filter(|l| l.starts_with("Dialogue: 100,")).collect();
        match mode {
            CaptionMode::None => {
                assert_eq!(cap_text_events.len(), 1);
                assert_eq!(cap_plate_events.len(), 0);
            }
            CaptionMode::Plate => {
                assert_eq!(cap_text_events.len(), 4);
                assert_eq!(cap_plate_events.len(), 4);
                assert!(cap_plate_events[0].contains(r"\fscx106\fscy106\t("));
                assert!(cap_plate_events[0].contains(r"\3c&H24A4FF&\3a&H00&"));
                assert!(cap_text_events[0].contains(r"\fscx106\fscy106\t("));
            }
            CaptionMode::Build => {
                assert_eq!(cap_text_events.len(), 4);
                assert!(cap_text_events[0].contains(r"\1a&HFF&\3a&HFF&\4a&HFF&"));
                assert!(!cap_text_events[3].contains(r"\1a&HFF&"));
            }
            CaptionMode::Pop => {
                assert_eq!(cap_text_events.len(), 4);
                assert!(cap_text_events[0].contains(r"\fscx115\fscy115\t("));
            }
            CaptionMode::Colour => {
                assert_eq!(cap_text_events.len(), 4);
                assert!(cap_text_events[0].contains(r"\1c&H24A4FF&"));
            }
        }
        // Every event shows the same whole line ("भाई", "kya", "insane", "\{shot\}").
        for (ev_idx, ev) in cap_text_events.into_iter().enumerate() {
            assert!(
                ev.contains("भाई") && ev.contains("kya") && ev.contains("insane") && ev.contains(r"\{shot\}"),
                "mode={mode:?}: {ev}"
            );
            if mode != CaptionMode::Build || ev_idx >= 2 {
                assert!(ev.contains("&HFFD433&"), "key colour missing: {ev}");
            }
        }
    }
}

#[test]
fn ass_title_animations_and_plates() {
    let mut doc = minimal_doc();
    let mut style = base_style(FontRef { kind: FontKind::Builtin, name: "Anton".into() });
    style.upper = true;
    style.plate = Some(Plate { colour: "#112233".into(), opacity: 50.0, pad: 12.0 });

    doc.texts = vec![
        TextItem {
            id: "t_move".into(),
            lane: 1,
            at: 100,
            dur: 2000,
            text: "Hello".into(),
            style: style.clone(),
            place: Place { x: 180.0, y: 200.0, scale: 1.25, rotation: 15.0 },
            align: Align::Left,
            enter: TextAnim::Rise,
            enter_dur: 300,
            exit: TextAnim::SlideRight,
            exit_dur: 400,
        },
        TextItem {
            id: "t_pop".into(),
            lane: 2,
            at: 500,
            dur: 1000,
            text: "Pop".into(),
            style,
            place: Place { x: 180.0, y: 300.0, scale: 1.0, rotation: 0.0 },
            align: Align::Right,
            enter: TextAnim::Pop,
            enter_dur: 300,
            exit: TextAnim::Fade,
            exit_dur: 200,
        },
    ];
    let ass = render_ass(&doc, &ResolvedFonts::new());
    // Dual move splits t_move into 2 text events + 2 plate events (layers 2 and 3).
    assert_eq!(ass.lines().filter(|l| l.starts_with("Dialogue: 2,")).count(), 2);
    assert_eq!(ass.lines().filter(|l| l.starts_with("Dialogue: 3,")).count(), 2);
    assert!(ass.contains(r"\frz-15.00"));
    assert!(ass.contains(r"\an4"));
    assert!(ass.contains(r"\an6"));
    assert!(ass.contains("HELLO"));
    assert!(ass.contains(r"\move("));
    assert!(ass.contains(r"\fad(300,0)") && ass.contains(r"\fad(0,400)"));
    assert!(ass.contains(r"\t(0,210,\fscx108.00\fscy108.00)"));
    assert!(ass.contains(
        "Style: TP0,Anton,42.00,&HFF000000,&HFF000000,&H80332211,&H80332211,0,0,0,0,100,100,0.00,0,3,12.00,0.00"
    ));
}

#[test]
fn lut_strict_parsing_and_colour_baking() {
    let valid_2 = "TITLE \"t\"\nLUT_3D_SIZE 2\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 1 1 1\n\
                   0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
    let lut = ok(CubeLut::parse(valid_2), "parse valid 2-point");
    assert_eq!(lut.size, 2);
    let mid = lut.sample([0.25, 0.5, 0.75]);
    assert!((mid[0] - 0.25).abs() < 1e-9 && (mid[1] - 0.5).abs() < 1e-9 && (mid[2] - 0.75).abs() < 1e-9);

    for bad in [
        "",
        "LUT_1D_SIZE 2\n0 0 0\n1 1 1\n",
        "LUT_3D_SIZE 1\n0 0 0\n",
        "LUT_3D_SIZE 66\n0 0 0\n",
        "LUT_3D_SIZE 2\n0 0 0\n",
        "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\nNaN 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\ninf 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\nDOMAIN_MIN 1 0 0\nDOMAIN_MAX 0 1 1\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\n0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\n0 0 0\nLUT_3D_SIZE 2\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        "LUT_3D_SIZE 2\nBOGUS_KEY 1\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
    ] {
        assert!(CubeLut::parse(bad).is_err(), "expected error for: {bad}");
    }
    let huge = " ".repeat(MAX_CUBE_BYTES + 1);
    assert!(CubeLut::parse(&huge).is_err());

    let id_col = Colour { look: None, amount: 0.0, brightness: 0.0, contrast: 0.0, saturation: 0.0, warmth: 0.0 };
    assert!(is_identity(&id_col));
    let baked_text = bake_cube(Some(&lut), &id_col);
    let baked = ok(CubeLut::parse(&baked_text), "re-parse baked 33^3 cube");
    assert_eq!(baked.size, BAKED_SIZE);
    assert_eq!(baked.entries.len(), BAKED_SIZE * BAKED_SIZE * BAKED_SIZE);
    assert_eq!(eval_colour([0.5, 0.25, 0.75], Some(&lut), &id_col), [0.5, 0.25, 0.75]);

    // Non-identity adjustments
    let warm_bright = Colour {
        look: Some(MediaRef { kind: MediaKind::Pack, name: "looks/a.cube".into() }),
        amount: 50.0,
        brightness: 20.0,
        contrast: 10.0,
        saturation: -100.0,
        warmth: 50.0,
    };
    assert!(!is_identity(&warm_bright));
    let gray = eval_colour([0.8, 0.2, 0.4], Some(&lut), &warm_bright);
    // saturation = -100 collapses all channels to BT.709 luminance.
    assert!((gray[0] - gray[1]).abs() < 1e-9 && (gray[1] - gray[2]).abs() < 1e-9);
}

#[test]
fn graph_full_fixture_and_durations_and_safety() {
    let doc = full_doc();
    ok(doc.validate(), "full.json valid");
    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "rec".into(),
        ResolvedMedia {
            path: PathBuf::from("/clips/rec.mp4"),
            format: InputFormat::Video,
            duration_ms: 120_000,
            width: 1920,
            height: 1080,
            has_audio: true,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "cam".into(),
        ResolvedMedia {
            path: PathBuf::from("/clips/cam.mp4"),
            format: InputFormat::Video,
            duration_ms: 120_000,
            width: 1920,
            height: 1080,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "fire".into(),
        ResolvedMedia {
            path: PathBuf::from("/packs/fire.png"),
            format: InputFormat::Png,
            duration_ms: 0,
            width: 600,
            height: 400,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "logo".into(),
        ResolvedMedia {
            path: PathBuf::from("/imports/logo.png"),
            format: InputFormat::Png,
            duration_ms: 0,
            width: 320,
            height: 180,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "boom".into(),
        ResolvedMedia {
            path: PathBuf::from("/packs/boom.ogg"),
            format: InputFormat::Ogg,
            duration_ms: 900,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );

    let mut assets =
        GraphAssets { ass_file: Some("subs.ass".into()), fonts_dir: Some("fonts".into()), ..Default::default() };
    assets.segment_luts.insert(0, "lut_0.cube".into());

    let built = ok(
        build_graph(&doc, &inputs, &assets, GraphOptions { height: Some(1280), fps: Some(30), video_only: false }),
        "build full graph",
    );
    assert_eq!((built.out_w, built.out_h, built.out_fps), (720, 1280, 30));
    assert_eq!(built.total_ms, 7600);
    assert_eq!(output_geometry(doc.canvas, Some(1920), Some(60)), (1080, 1920, 60));
    assert_eq!(crop_pixels(Rect { x: 0.247, y: 0.0, w: 0.506, h: 1.0 }, 1920, 1080), (972, 1080, 474, 0));
    assert_eq!(atempo_chain(0.25), ["atempo=0.5", "atempo=0.500000"]);
    assert_eq!(atempo_chain(4.0), ["atempo=2.0", "atempo=2.000000"]);

    let g = &built.filter_complex;
    assert!(g.contains("boxblur=20:2"), "{g}");
    assert!(g.contains("alphamerge=shortest=1"), "{g}");
    assert!(g.contains("lut3d=file=lut_0.cube:interp=trilinear"), "{g}");
    assert!(g.contains("xfade=transition=slideleft:duration=0.400000:offset=5.600000"), "{g}");
    assert!(g.contains("acrossfade=d=0.400000"), "{g}");
    assert!(g.contains("atempo=2.000000"), "{g}");
    assert!(g.contains("ass=filename=subs.ass:fontsdir=fonts"), "{g}");
    assert!(g.contains("loudnorm=I=-14:TP=-1.5:LRA=11"), "{g}");
    assert!(g.contains("adelay=delays=2000:all=1"), "{g}");

    // Every input in export args has -protocol_whitelist file and explicit -f before -i.
    let args = build_export_args(&built, VideoEncoder::Libx264, Path::new("/tmp/out.mp4.part"));
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let i_positions: Vec<usize> = strs.iter().enumerate().filter_map(|(i, s)| (s == "-i").then_some(i)).collect();
    assert_eq!(i_positions.len(), 6);
    let mut from = 0;
    for pos in i_positions {
        let slice = &strs[std::mem::replace(&mut from, pos + 2)..pos];
        assert!(slice.windows(2).any(|w| w == ["-protocol_whitelist", "file"]));
        assert!(slice.iter().any(|w| w == "-f"));
    }
    assert!(strs.windows(2).any(|w| w == ["-ss", "60.000"]));
    assert!(strs.windows(2).any(|w| w == ["-ss", "70.000"]));
    assert!(strs.windows(2).any(|w| w == ["-threads", "2"]));
    assert!(strs.windows(2).any(|w| w == ["-preset", "veryfast"]));
    assert!(strs.windows(2).any(|w| w == ["-crf", "18"]));
    assert!(strs.windows(2).any(|w| w == ["-b:a", "192k"]));
    assert!(strs.windows(2).any(|w| w == ["-movflags", "+faststart"]));

    let vt = build_export_args(&built, VideoEncoder::VideoToolbox, Path::new("/tmp/out.mp4.part"));
    assert!(vt.iter().any(|a| a == "h264_videotoolbox"));

    let frame = build_frame_args(&built, 999_999);
    assert!(frame.windows(2).any(|w| w[0] == "-ss" && w[1] != "999.999"));
}

#[test]
fn graph_mixed_cuts_transitions_ducking_and_silent_pieces() {
    let mut doc = minimal_doc();
    let mut s1 = doc.main[0].clone();
    s1.id = "s2".into();
    s1.transition = Some(Transition { kind: TransitionKind::ZoomIn, dur: 500 });
    let mut s2 = doc.main[0].clone();
    s2.id = "s3".into();
    s2.transition = None;
    doc.main.push(s1);
    doc.main.push(s2);
    doc.loudness = true;
    doc.media.insert("bgm".into(), MediaRef { kind: MediaKind::Pack, name: "essentials/bgm.ogg".into() });
    doc.audio.push(AudioItem {
        id: "a1".into(),
        media: "bgm".into(),
        lane: 0,
        at: 0,
        start: 0,
        dur: 4000,
        volume: 50.0,
        fade_in: 200,
        fade_out: 200,
        repeat: true,
        loop_offset: 0,
        duck: true,
        speed: 1.0,
        voice: false,
        link: None,
    });

    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "m".into(),
        ResolvedMedia {
            path: PathBuf::from("/clips/silent.mp4"),
            format: InputFormat::Video,
            duration_ms: 5000,
            width: 640,
            height: 480,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "bgm".into(),
        ResolvedMedia {
            path: PathBuf::from("/packs/bgm.ogg"),
            format: InputFormat::Ogg,
            duration_ms: 2000,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );

    let built = ok(build_graph(&doc, &inputs, &GraphAssets::default(), GraphOptions::default()), "mixed graph");
    assert_eq!(built.total_ms, 5500);
    assert!(built.filter_complex.contains("anullsrc=r=48000:cl=stereo"));
    assert!(built.filter_complex.contains("xfade=transition=zoomin:duration=0.500000:offset=1.500000"));
    assert!(built.filter_complex.contains("concat=n=2:v=1:a=1"));
    assert!(built.filter_complex.contains("sidechaincompress="));
    assert!(built.filter_complex.contains("loudnorm=I=-14:TP=-1.5:LRA=11"));
}

#[test]
fn graph_uses_cam_area_when_no_separate_cam_file() {
    let mut doc = minimal_doc();
    doc.main[0].cam = None;
    doc.main[0].cam_area = Some(Rect { x: 0.75, y: 0.0, w: 0.25, h: 0.25 });
    doc.main[0].layout.panes.push(Pane {
        from: PaneFrom::Cam,
        crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
        dst: Rect { x: 20.0, y: 20.0, w: 120.0, h: 120.0 },
        radius: 12.0,
    });
    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "m".into(),
        ResolvedMedia {
            path: PathBuf::from("/clips/m.mp4"),
            format: InputFormat::Video,
            duration_ms: 5000,
            width: 1920,
            height: 1080,
            has_audio: true,
            start_s: 0.0,
        },
    );
    let built = ok(build_graph(&doc, &inputs, &GraphAssets::default(), GraphOptions::default()), "cam_area graph");
    assert!(built.filter_complex.contains("split=2[s0_mv0][s0_mv1]"), "{}", built.filter_complex);
    // A wide camera in a square: its middle, never squeezed.
    assert!(built.filter_complex.contains("crop=270:270:1544:0:exact=1"), "{}", built.filter_complex);
}

fn test_ffmpeg() -> Option<PathBuf> {
    let p = std::env::var_os("FERROCAST_TEST_FFMPEG").map(PathBuf::from).filter(|p| p.is_file());
    if p.is_none() {
        eprintln!("SKIPPED: set FERROCAST_TEST_FFMPEG to run real ffmpeg render tests");
    }
    p
}

fn run_ok(ffmpeg: &Path, args: &[&str]) {
    let out = ok(std::process::Command::new(ffmpeg).args(args).output(), "spawn ffmpeg");
    assert!(out.status.success(), "ffmpeg {:?} failed:\n{}", args, String::from_utf8_lossy(&out.stderr));
}

fn decode_rgb_frame_at(ffmpeg: &Path, video: &Path, at_s: &str, w: u32, h: u32) -> Vec<u8> {
    let out = ok(
        std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-ss", at_s, "-i"])
            .arg(video)
            .args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .output(),
        "decode frame",
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout.len(), (w * h * 3) as usize);
    out.stdout
}

fn decode_png_to_rgb(ffmpeg: &Path, png: &[u8], dir: &Path, name: &str, w: u32, h: u32) -> Vec<u8> {
    let p = dir.join(name);
    ok(std::fs::write(&p, png), "write png");
    let out = ok(
        std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(&p)
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .output(),
        "decode png",
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout.len(), (w * h * 3) as usize);
    out.stdout
}

fn pixel_at(rgb: &[u8], w: u32, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * w + x) * 3) as usize;
    [rgb[i], rgb[i + 1], rgb[i + 2]]
}

async fn run_export_job(
    ffmpeg: PathBuf,
    doc: ReelDoc,
    resolved: ResolvedInputs,
    options: ExportOptions,
    out: PathBuf,
) -> JobView {
    let data = ok(tempfile::tempdir(), "temp data dir");
    let engine = ok(Engine::start_with_memory_secrets(data.path()).await, "start engine");
    let part = crate::clips::jobs::part_path(&out);
    let job = engine.start_clip_job(JobKind::Export, "test reel".into(), move |ctx| async move {
        render_reel(&ctx, &ffmpeg, &doc, &resolved, options, &part, &out).await?;
        Ok(Made { output: None })
    });
    for _ in 0..600 {
        let j = ok(engine.clip_job(&job.id), "get job");
        if !matches!(j.state, JobState::Queued | JobState::Running) {
            return j;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("export job timed out");
}

#[tokio::test]
async fn real_render_all_features_reel_and_frame_parity() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();

    // 1. Main source (5s, 320x240, 30fps, red + 440Hz tone, tagged BT.709)
    let main_mp4 = d.join("main.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0xd02020:s=320x240:r=30:d=5,format=rgb24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=5",
            "-vf",
            "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            main_mp4.to_str().unwrap_or(""),
        ],
    );

    // 2. Cam source (2s, 160x120, 30fps, bright green, tagged BT.709)
    let cam_mp4 = d.join("cam.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x10e020:s=160x120:r=30:d=2,format=rgb24",
            "-vf",
            "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:v",
            "libx264",
            cam_mp4.to_str().unwrap_or(""),
        ],
    );

    // 3. Silent blue clip (2s, 320x240, 30fps, NO audio, tagged BT.709)
    let silent_mp4 = d.join("silent.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x2040e0:s=320x240:r=30:d=2,format=rgb24",
            "-vf",
            "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-c:v",
            "libx264",
            silent_mp4.to_str().unwrap_or(""),
        ],
    );

    // 4. Sprite sheet PNG (64x32 = two 32x32 tiles: left yellow, right cyan)
    let sprite_png = d.join("sprite.png");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0xffff00:s=32x32:d=0.1",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x00ffff:s=32x32:d=0.1",
            "-filter_complex",
            "[0:v][1:v]hstack=inputs=2",
            "-frames:v",
            "1",
            sprite_png.to_str().unwrap_or(""),
        ],
    );

    // 5. Music OGG (2s 220Hz) + SFX WAV (0.5s 880Hz)
    let bgm_ogg = d.join("bgm.ogg");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=220:duration=2",
            "-c:a",
            "libvorbis",
            bgm_ogg.to_str().unwrap_or(""),
        ],
    );
    let sfx_wav = d.join("sfx.wav");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=0.5",
            sfx_wav.to_str().unwrap_or(""),
        ],
    );

    // 6. Real 33-point identity-ish LUT file
    let lut_path = d.join("look.cube");
    let id_cube = bake_cube(
        None,
        &Colour { look: None, amount: 0.0, brightness: 0.0, contrast: 0.0, saturation: 0.0, warmth: 0.0 },
    );
    ok(std::fs::write(&lut_path, id_cube), "write cube");

    // 7. Copy a plain TTF font if present on macOS to verify fontsdir staging
    let mut fonts = std::collections::BTreeMap::new();
    let title_font = FontRef { kind: FontKind::Pack, name: "test/Arial.ttf".into() };
    let sys_arial = Path::new("/System/Library/Fonts/Supplemental/Arial.ttf");
    if sys_arial.is_file() {
        let local_font = d.join("Arial.ttf");
        ok(std::fs::copy(sys_arial, &local_font), "copy font");
        fonts.insert(font_key(&title_font), ResolvedFont { family: String::new(), path: Some(local_font) });
    } else {
        fonts.insert(font_key(&title_font), ResolvedFont { family: "Helvetica".into(), path: None });
    }

    let mut media = std::collections::BTreeMap::new();
    media.insert("main".into(), MediaRef { kind: MediaKind::Clip, name: "main.mp4".into() });
    media.insert("cam".into(), MediaRef { kind: MediaKind::Clip, name: "cam.mp4".into() });
    media.insert("silent".into(), MediaRef { kind: MediaKind::Clip, name: "silent.mp4".into() });
    media.insert("sprite".into(), MediaRef { kind: MediaKind::Pack, name: "stickers/sprite.png".into() });
    media.insert("bgm".into(), MediaRef { kind: MediaKind::Pack, name: "essentials/bgm.ogg".into() });
    media.insert("sfx".into(), MediaRef { kind: MediaKind::Import, name: "sfx.wav".into() });

    let doc = ReelDoc {
        v: 1,
        title: "Every feature".into(),
        hashtags: vec![],
        canvas: Canvas { w: 360, h: 640, fps: 30 },
        style: None,
        media,
        main: vec![
            // Segment 0: 1000..3000ms (2000ms), cam delayed by +500ms (missing 0..500ms -> back shows!)
            Segment {
                id: "s0".into(),
                media: "main".into(),
                cam: Some(Cam { media: "cam".into(), offset: 1500 }),
                cam_area: None,
                start: 1000,
                end: 3000,
                speed: 1.0,
                volume: 100.0,
                detached: false,
                layout: Layout {
                    kind: LayoutKind::Split,
                    back: Back::Color { color: "#102030".into() },
                    panes: vec![
                        Pane {
                            from: PaneFrom::Main,
                            crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                            dst: Rect { x: 0.0, y: 240.0, w: 360.0, h: 400.0 },
                            radius: 0.0,
                        },
                        Pane {
                            from: PaneFrom::Cam,
                            crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                            dst: Rect { x: 0.0, y: 0.0, w: 360.0, h: 240.0 },
                            radius: 28.0,
                        },
                    ],
                },
                zooms: vec![Zoom {
                    at: 1200,
                    dur: 600,
                    in_dur: 200,
                    out_dur: 200,
                    scale: 1.4,
                    cx: 0.5,
                    cy: 0.7,
                    ease: Ease::Out,
                }],
                colour: Some(Colour {
                    look: Some(MediaRef { kind: MediaKind::Pack, name: "looks/look.cube".into() }),
                    amount: 50.0,
                    brightness: 0.0,
                    contrast: 5.0,
                    saturation: 0.0,
                    warmth: 0.0,
                }),
                transition: None,
            },
            // Segment 1: silent clip at speed 2.0 (2000ms -> 1000ms), blur back, fade 300ms
            Segment {
                id: "s1".into(),
                media: "silent".into(),
                cam: None,
                cam_area: None,
                start: 0,
                end: 2000,
                speed: 2.0,
                volume: 100.0,
                detached: false,
                layout: Layout {
                    kind: LayoutKind::Full,
                    back: Back::Blur,
                    panes: vec![Pane {
                        from: PaneFrom::Main,
                        crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                        dst: Rect { x: 30.0, y: 120.0, w: 300.0, h: 400.0 },
                        radius: 16.0,
                    }],
                },
                zooms: vec![],
                colour: None,
                transition: Some(Transition { kind: TransitionKind::SlideLeft, dur: 300 }),
            },
            // Segment 2: hard cut, 4x speed (4000ms -> 1000ms) testing chained atempo=2.0,atempo=2.0
            Segment {
                id: "s2".into(),
                media: "main".into(),
                cam: None,
                cam_area: None,
                start: 0,
                end: 4000,
                speed: 4.0,
                volume: 80.0,
                detached: false,
                layout: Layout {
                    kind: LayoutKind::Full,
                    back: Back::Color { color: "#000000".into() },
                    panes: vec![Pane {
                        from: PaneFrom::Main,
                        crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
                        dst: Rect { x: 0.0, y: 0.0, w: 360.0, h: 640.0 },
                        radius: 0.0,
                    }],
                },
                zooms: vec![],
                colour: None,
                transition: None,
            },
        ],
        // Total duration: (2000 + 1000 - 300) + 1000 = 3700ms
        overlays: vec![Overlay {
            id: "o1".into(),
            media: "sprite".into(),
            lane: 0,
            at: 500,
            dur: 1500,
            w: 64.0,
            h: 64.0,
            place: Place { x: 300.0, y: 540.0, scale: 1.0, rotation: 0.0 },
            opacity: 100.0,
            sprite: Some(Sprite { frames: 2, cols: 2, fps: 2.0 }),
            keys: vec![
                Key { at: 0, ease: Ease::Linear, x: 280.0, y: 520.0, scale: 0.8, rotation: -10.0 },
                Key { at: 1000, ease: Ease::Out, x: 300.0, y: 540.0, scale: 1.0, rotation: 10.0 },
            ],
            fade_in: 100,
            fade_out: 100,
        }],
        texts: vec![TextItem {
            id: "t1".into(),
            lane: 1,
            at: 0,
            dur: 2000,
            text: "{shot}".into(),
            style: TextStyle {
                font: title_font,
                size: 40.0,
                colour: "#ffffff".into(),
                outline: 4.0,
                outline_colour: "#000000".into(),
                shadow: 0.0,
                shadow_colour: "#000000".into(),
                plate: None,
                spacing: 0.0,
                upper: false,
            },
            place: Place { x: 180.0, y: 340.0, scale: 1.0, rotation: 0.0 },
            align: Align::Center,
            enter: TextAnim::Pop,
            enter_dur: 200,
            exit: TextAnim::Fade,
            exit_dur: 200,
        }],
        captions: Some(Captions {
            on: true,
            style: base_style(FontRef { kind: FontKind::Builtin, name: "Helvetica".into() }),
            mode: CaptionMode::Plate,
            active: "#ffa424".into(),
            key: "#33d4ff".into(),
            x: 180.0,
            y: 480.0,
            max_words: 3,
            words: vec![
                Word { at: 200, end: 800, text: "insane".into(), key: true, line: None },
                Word { at: 800, end: 1400, text: "{shot}".into(), key: false, line: None },
            ],
        }),
        audio: vec![
            AudioItem {
                id: "a1".into(),
                media: "bgm".into(),
                lane: 0,
                at: 0,
                start: 0,
                dur: 3700,
                volume: 40.0,
                fade_in: 150,
                fade_out: 200,
                repeat: true,
                loop_offset: 0,
                duck: true,
                speed: 1.0,
                voice: false,
                link: None,
            },
            AudioItem {
                id: "a2".into(),
                media: "sfx".into(),
                lane: 1,
                at: 1000,
                start: 0,
                dur: 500,
                volume: 80.0,
                fade_in: 0,
                fade_out: 100,
                repeat: false,
                loop_offset: 0,
                duck: false,
                speed: 1.0,
                voice: false,
                link: None,
            },
        ],
        loudness: true,
        tracks: vec![],
        markers: vec![],
    };

    let mut resolved = ResolvedInputs::default();
    resolved.media.insert(
        "main".into(),
        ResolvedMedia {
            path: main_mp4,
            format: InputFormat::Video,
            duration_ms: 5000,
            width: 320,
            height: 240,
            has_audio: true,
            start_s: 0.0,
        },
    );
    resolved.media.insert(
        "cam".into(),
        ResolvedMedia {
            path: cam_mp4,
            format: InputFormat::Video,
            duration_ms: 2000,
            width: 160,
            height: 120,
            has_audio: false,
            start_s: 0.0,
        },
    );
    resolved.media.insert(
        "silent".into(),
        ResolvedMedia {
            path: silent_mp4,
            format: InputFormat::Video,
            duration_ms: 2000,
            width: 320,
            height: 240,
            has_audio: false,
            start_s: 0.0,
        },
    );
    resolved.media.insert(
        "sprite".into(),
        ResolvedMedia {
            path: sprite_png,
            format: InputFormat::Png,
            duration_ms: 0,
            width: 64,
            height: 32,
            has_audio: false,
            start_s: 0.0,
        },
    );
    resolved.media.insert(
        "bgm".into(),
        ResolvedMedia {
            path: bgm_ogg,
            format: InputFormat::Ogg,
            duration_ms: 2000,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );
    resolved.media.insert(
        "sfx".into(),
        ResolvedMedia {
            path: sfx_wav,
            format: InputFormat::Wav,
            duration_ms: 500,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );
    resolved.luts.insert(ResolvedInputs::lut_key(MediaKind::Pack, "looks/look.cube"), lut_path);
    resolved.fonts = fonts;

    let out_mp4 = d.join("reel.mp4");
    let done =
        run_export_job(ffmpeg.clone(), doc.clone(), resolved.clone(), ExportOptions::default(), out_mp4.clone()).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);
    assert!(out_mp4.is_file());

    // Probe output MP4 with ffmpeg
    let probe_out =
        ok(std::process::Command::new(&ffmpeg).args(["-hide_banner", "-i"]).arg(&out_mp4).output(), "probe mp4");
    let probe = parse_probe(&String::from_utf8_lossy(&probe_out.stderr));
    assert_eq!((probe.width, probe.height), (Some(360), Some(640)));
    assert_eq!(probe.fps.map(|f| f.round() as u32), Some(30));
    assert!(probe.has_video && probe.has_audio);
    let dur = probe.duration_ms.unwrap_or(0);
    // Expected 3700 ms within one 30fps frame (~34 ms) (allow small AAC encoder priming <= 50ms).
    assert!((3650..=3750).contains(&dur), "expected ~3700ms, got {dur}ms");

    // Check pixels at t = 0.2s (before cam starts at 0.5s -> top shows #102030 back)
    let f02 = decode_rgb_frame_at(&ffmpeg, &out_mp4, "0.2", 360, 640);
    let p_top_02 = pixel_at(&f02, 360, 180, 100);
    assert!(p_top_02[2] > p_top_02[0] && p_top_02[1] < 60, "expected #102030 back at 0.2s, got {p_top_02:?}");

    // Check pixels at t = 0.9s (cam active -> green at (180, 100), rounded corner (2, 2) still #102030)
    let f09 = decode_rgb_frame_at(&ffmpeg, &out_mp4, "0.9", 360, 640);
    let p_cam = pixel_at(&f09, 360, 180, 100);
    assert!(p_cam[1] > 170 && p_cam[0] < 60, "expected green cam at 0.9s, got {p_cam:?}");
    let p_corner = pixel_at(&f09, 360, 2, 2);
    assert!(p_corner[1] < 60, "expected rounded corner bg at (2,2), got {p_corner:?}");

    // Check segment 1 blue clip + Back::Blur at t = 2.3s
    let f23 = decode_rgb_frame_at(&ffmpeg, &out_mp4, "2.3", 360, 640);
    let p_blue = pixel_at(&f23, 360, 180, 320);
    assert!(p_blue[2] > 170 && p_blue[0] < 60, "expected blue s1 at 2.3s, got {p_blue:?}");
    let p_blur = pixel_at(&f23, 360, 10, 320);
    assert!(p_blur[2] > 150 && p_blur[0] < 60, "expected blurred blue back at (10,320), got {p_blur:?}");

    // Check sprite tile flip (tile 0 yellow at 0.65s -> tile 1 cyan at 1.15s)
    let f065 = decode_rgb_frame_at(&ffmpeg, &out_mp4, "0.65", 360, 640);
    let f065_ref = &f065;
    let yellow_hits = (260..320)
        .flat_map(|x| (500..560).map(move |y| pixel_at(f065_ref, 360, x, y)))
        .filter(|p| p[0] > 180 && p[1] > 180 && p[2] < 80)
        .count();
    assert!(yellow_hits > 100, "expected sprite yellow tile at 0.65s, hits={yellow_hits}");
    let f115 = decode_rgb_frame_at(&ffmpeg, &out_mp4, "1.15", 360, 640);
    let f115_ref = &f115;
    let cyan_hits = (265..330)
        .flat_map(|x| (505..565).map(move |y| pixel_at(f115_ref, 360, x, y)))
        .filter(|p| p[0] < 80 && p[1] > 180 && p[2] > 180)
        .count();
    assert!(cyan_hits > 100, "expected sprite cyan tile at 1.15s, hits={cyan_hits}");

    // Check CaptionMode::Plate orange plate + white text in f09
    let f09_ref = &f09;
    let orange_plate_hits = (80..280)
        .flat_map(|x| (450..515).map(move |y| pixel_at(f09_ref, 360, x, y)))
        .filter(|p| p[0] > 190 && p[1] > 120 && p[2] < 80)
        .count();
    assert!(orange_plate_hits > 150, "expected caption orange plate at 0.9s, hits={orange_plate_hits}");

    // Check audible mixed + loudnormed audio stream
    let aud = ok(
        std::process::Command::new(&ffmpeg)
            .args(["-hide_banner", "-nostats", "-i"])
            .arg(&out_mp4)
            .args(["-vn", "-af", "volumedetect", "-f", "null", "-"])
            .output(),
        "volumedetect",
    );
    let aud_err = String::from_utf8_lossy(&aud.stderr);
    let mean_db: f32 = aud_err
        .lines()
        .find_map(|l| l.split("mean_volume:").nth(1))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(-99.0);
    assert!(mean_db > -45.0, "expected audible mixed audio, got {mean_db} dB:\n{aud_err}");

    // Render single PNG frame at 900 ms through the same graph and compare pixels to MP4 frame!
    let png = ok(render_frame(&ffmpeg, &doc, &resolved, ExportOptions::default(), 900).await, "render_frame 900ms");
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let png_rgb = decode_png_to_rgb(&ffmpeg, &png, d, "frame900.png", 360, 640);
    let png_cam = pixel_at(&png_rgb, 360, 180, 100);
    let png_corner = pixel_at(&png_rgb, 360, 2, 2);
    for c in 0..3 {
        assert!((i16::from(png_cam[c]) - i16::from(p_cam[c])).abs() <= 8, "cam drift {png_cam:?} vs {p_cam:?}");
        assert!(
            (i16::from(png_corner[c]) - i16::from(p_corner[c])).abs() <= 8,
            "corner drift {png_corner:?} vs {p_corner:?}"
        );
    }

    // Render at scaled height (320h -> 180x320) and 60fps
    let scaled_png = ok(
        render_frame(
            &ffmpeg,
            &doc,
            &resolved,
            ExportOptions { height: Some(320), fps: Some(60), force_software: false },
            900,
        )
        .await,
        "render_frame scaled 320h",
    );
    let scaled_rgb = decode_png_to_rgb(&ffmpeg, &scaled_png, d, "scaled320.png", 180, 320);
    let scaled_cam = pixel_at(&scaled_rgb, 180, 90, 50);
    assert!(scaled_cam[1] > 170 && scaled_cam[0] < 60, "expected green cam in 180x320 frame: {scaled_cam:?}");
}

#[tokio::test]
async fn real_render_libx264_and_untrusted_ass_escape() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();

    let src = d.join("src.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x101010:s=360x640:r=30:d=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            src.to_str().unwrap_or(""),
        ],
    );

    let mut doc = minimal_doc();
    doc.main[0].end = 1000;
    doc.texts.push(TextItem {
        id: "t1".into(),
        lane: 0,
        at: 0,
        dur: 1000,
        // If not escaped, {\p1}m 0 0 l 360 0 360 640 0 640 fills the entire frame with white!
        text: "{\\p1}m 0 0 l 360 0 360 640 0 640".into(),
        style: TextStyle {
            font: FontRef { kind: FontKind::Builtin, name: "Helvetica".into() },
            size: 24.0,
            colour: "#ffffff".into(),
            outline: 0.0,
            outline_colour: "#000000".into(),
            shadow: 0.0,
            shadow_colour: "#000000".into(),
            plate: None,
            spacing: 0.0,
            upper: false,
        },
        place: Place { x: 180.0, y: 120.0, scale: 1.0, rotation: 0.0 },
        align: Align::Center,
        enter: TextAnim::None,
        enter_dur: 0,
        exit: TextAnim::None,
        exit_dur: 0,
    });

    let mut resolved = ResolvedInputs::default();
    resolved.media.insert(
        "m".into(),
        ResolvedMedia {
            path: src,
            format: InputFormat::Video,
            duration_ms: 1000,
            width: 360,
            height: 640,
            has_audio: false,
            start_s: 0.0,
        },
    );

    let out_mp4 = d.join("soft.mp4");
    let opts = ExportOptions { height: None, fps: None, force_software: true };
    let done = run_export_job(ffmpeg.clone(), doc.clone(), resolved.clone(), opts, out_mp4.clone()).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);

    let png = ok(render_frame(&ffmpeg, &doc, &resolved, opts, 500).await, "render_frame");
    let rgb = decode_png_to_rgb(&ffmpeg, &png, d, "esc.png", 360, 640);
    // Top-left (10, 10) and bottom (180, 500) must stay dark (not filled by an ASS {\p1} polygon!).
    assert!(pixel_at(&rgb, 360, 10, 10)[0] < 35);
    assert!(pixel_at(&rgb, 360, 180, 500)[0] < 35);
    // Text row around y=120 MUST have bright pixels (literal text rendered!).
    let bright_in_text_band = (0..360)
        .flat_map(|x| (100..140).map(move |y| (x, y)))
        .filter(|&(x, y)| pixel_at(&rgb, 360, x, y)[0] > 150)
        .count();
    assert!(bright_in_text_band > 30, "text did not render visibly: {bright_in_text_band}");
}

/// One red video, `secs` long, and the inputs that name it.
fn red(ffmpeg: &Path, dir: &Path, secs: &str) -> ResolvedInputs {
    let path = dir.join("red.mp4");
    let source = format!("color=red:s=320x240:r=30:d={secs}");
    let args = ["-v", "error", "-y", "-f", "lavfi", "-i", &source, "-f", "lavfi", "-i", "sine=r=48000", "-shortest"];
    let args = [&args[..], &["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", path.to_str().unwrap()]].concat();
    run_ok(ffmpeg, &args);
    let mut inputs = ResolvedInputs::default();
    inputs.media.insert("m".into(), resolved(path, InputFormat::Video, 1_000, 320, 240, true));
    inputs
}

fn resolved(path: PathBuf, format: InputFormat, ms: u64, width: u32, height: u32, has_audio: bool) -> ResolvedMedia {
    ResolvedMedia { path, format, duration_ms: ms, width, height, has_audio, start_s: 0.0 }
}

/// A second of the whole source, full bleed, on black.
fn full_bleed() -> ReelDoc {
    let mut doc = minimal_doc();
    doc.main[0].start = 0;
    doc.main[0].end = 1_000;
    doc.main[0].layout.back = Back::Color { color: "#000000".into() };
    doc.main[0].layout.panes = vec![Pane {
        from: PaneFrom::Main,
        crop: Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 },
        dst: Rect { x: 0.0, y: 0.0, w: 360.0, h: 640.0 },
        radius: 0.0,
    }];
    doc
}

async fn frame(ffmpeg: &Path, dir: &Path, doc: &ReelDoc, inputs: &ResolvedInputs, at: u64) -> Vec<u8> {
    let png = ok(render_frame(ffmpeg, doc, inputs, ExportOptions::default(), at).await, "frame");
    decode_png_to_rgb(ffmpeg, &png, dir, "f", 360, 640)
}

fn graph_of(doc: &ReelDoc, inputs: &ResolvedInputs) -> Result<String, String> {
    build_graph(doc, inputs, &GraphAssets::default(), GraphOptions::default()).map(|g| g.filter_complex).map_err(|e| {
        match e {
            crate::EngineError::Refused { code, .. } => code.to_string(),
            other => other.to_string(),
        }
    })
}

fn plain_inputs() -> ResolvedInputs {
    let mut inputs = ResolvedInputs::default();
    inputs.media.insert("m".into(), resolved("/c/m.mp4".into(), InputFormat::Video, 60_000, 320, 240, true));
    inputs.media.insert("s".into(), resolved("/c/s.png".into(), InputFormat::Png, 0, 64, 64, false));
    inputs.media.insert("a".into(), resolved("/c/a.wav".into(), InputFormat::Wav, 2_000, 0, 0, true));
    inputs
}

fn sticker() -> Overlay {
    Overlay {
        id: "o".into(),
        media: "s".into(),
        lane: 0,
        at: 0,
        dur: 1_000,
        w: 100.0,
        h: 100.0,
        place: Place { x: 180.0, y: 320.0, scale: 1.0, rotation: 0.0 },
        opacity: 100.0,
        sprite: None,
        keys: vec![],
        fade_in: 0,
        fade_out: 0,
    }
}

fn with_media(mut doc: ReelDoc) -> ReelDoc {
    doc.media.insert("s".into(), MediaRef { kind: MediaKind::Import, name: "s.png".into() });
    doc.media.insert("a".into(), MediaRef { kind: MediaKind::Import, name: "a.wav".into() });
    doc
}

#[test]
fn graph_refuses_what_cannot_be_drawn() {
    let base = with_media(full_bleed());
    let inputs = plain_inputs();
    let mut doc = base.clone();
    doc.main[0].media = "s".into();
    assert_eq!(graph_of(&doc, &inputs), Err("bad_media_kind".into()), "a picture on the main line");

    let mut doc = base.clone();
    (doc.main[0].start, doc.main[0].end) = (60_000, 61_000);
    assert_eq!(graph_of(&doc, &inputs), Err("past_the_end".into()));

    let mut doc = base.clone();
    doc.audio.push(AudioItem {
        id: "au".into(),
        media: "a".into(),
        lane: 0,
        at: 0,
        start: 2_000,
        dur: 500,
        volume: 100.0,
        fade_in: 0,
        fade_out: 0,
        repeat: true,
        loop_offset: 0,
        duck: false,
        speed: 1.0,
        voice: false,
        link: None,
    });
    assert_eq!(graph_of(&doc, &inputs), Err("past_the_end".into()));

    let mut doc = base.clone();
    let mut o = sticker();
    (o.w, o.h, o.place.scale) = (8_000.0, 8_000.0, 20.0);
    doc.overlays.push(o);
    assert_eq!(graph_of(&doc, &inputs), Err("too_big_to_draw".into()));

    let mut doc = base.clone();
    let mut o = sticker();
    o.sprite = Some(Sprite { frames: 100, cols: 100, fps: 10.0 });
    doc.overlays.push(o);
    assert_eq!(graph_of(&doc, &inputs), Err("bad_sticker".into()));

    // A full picture zoomed four times still fits.
    let mut doc = base;
    let mut o = sticker();
    (o.w, o.h, o.place.scale) = (1_080.0, 1_920.0, 4.0);
    doc.overlays.push(o);
    assert!(graph_of(&doc, &inputs).is_ok());
}

#[test]
fn graph_times_and_sound_follow_the_document() {
    let mut doc = with_media(full_bleed());
    let mut o = sticker();
    // The reel ends at 1 s, half way through an item whose fade out begins at 1.5 s.
    (o.at, o.dur, o.fade_out) = (0, 2_000, 500);
    doc.overlays.push(o);
    doc.loudness = true;
    let g = ok(graph_of(&doc, &plain_inputs()), "graph");
    assert!(!g.contains("fade=t=out"), "{g}");
    assert!(g.contains("settb=1/90000,setpts=N/30/TB"), "{g}");
    assert!(g.contains("LRA=11,aresample=48000[a_out]"), "{g}");

    assert_eq!(atempo_chain(0.499_999_4), ["atempo=0.5", "atempo=0.999999"]);
    let wide = Canvas { w: 1920, h: 480, fps: 30 };
    assert_eq!(output_geometry(wide, Some(1280), None), (3840, 960, 30));
}

#[tokio::test]
async fn real_render_rounded_corners_leave_the_edges_solid() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let inputs = red(&ffmpeg, tmp.path(), "1");
    let mut doc = full_bleed();
    doc.main[0].layout.panes[0].radius = 40.0;
    let rgb = frame(&ffmpeg, tmp.path(), &doc, &inputs, 500).await;
    assert!(pixel_at(&rgb, 360, 180, 0)[0] > 200, "{:?}", pixel_at(&rgb, 360, 180, 0));
    assert!(pixel_at(&rgb, 360, 0, 320)[0] > 200);
    assert!(pixel_at(&rgb, 360, 1, 1)[0] < 60, "the corner is cut");
}

#[tokio::test]
async fn real_render_a_part_past_its_files_end_holds_the_last_picture() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let inputs = red(&ffmpeg, tmp.path(), "1");
    let mut doc = full_bleed();
    doc.main[0].end = 2_000;
    doc.main[0].layout.back = Back::Blur;
    let rgb = frame(&ffmpeg, tmp.path(), &doc, &inputs, 1_700).await;
    assert!(pixel_at(&rgb, 360, 180, 320)[0] > 200, "{:?}", pixel_at(&rgb, 360, 180, 320));
}

/// Keys that change size, alone or while turning: drawn as big as they say, by the item's own
/// clock and not the reel's.
#[tokio::test]
async fn real_render_an_overlay_that_grows_while_it_turns() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let mut inputs = red(&ffmpeg, tmp.path(), "1");
    let square = tmp.path().join("s.png");
    let out = square.to_str().unwrap();
    run_ok(&ffmpeg, &["-v", "error", "-f", "lavfi", "-i", "color=0x00ff00:s=100x100", "-frames:v", "1", out]);
    inputs.media.insert("s".into(), resolved(square, InputFormat::Png, 0, 100, 100, false));
    let mut doc = full_bleed();
    doc.main[0].end = 2_000;
    doc.media.insert("s".into(), MediaRef { kind: MediaKind::Import, name: "s.png".into() });
    let key = |at, scale, rotation| Key { at, ease: Ease::Linear, x: 180.0, y: 320.0, scale, rotation };
    let mut o = sticker();
    o.at = 1_000;
    o.keys = vec![key(0, 1.0, 0.0), key(1_000, 2.0, 90.0)];
    doc.overlays.push(o);
    // Half way: 150 px across, turned 45 degrees: a diamond reaching 106 px from its middle.
    let rgb = frame(&ffmpeg, tmp.path(), &doc, &inputs, 1_500).await;
    let green = |x: u32, y: u32| {
        let p = pixel_at(&rgb, 360, x, y);
        p[1] > 180 && p[0] < 90
    };
    for (x, y) in [(180, 320), (180 + 95, 320), (180 - 95, 320), (180, 320 + 95), (180, 320 - 95)] {
        assert!(green(x, y), "({x}, {y}) should be the square");
    }
    for (x, y) in [(180 + 70, 320 + 70), (180 - 70, 320 - 70), (180 + 120, 320), (180, 320 - 120)] {
        assert!(!green(x, y), "({x}, {y}) should be the back");
    }
    // Not turning: a square reaching 75 px each way.
    doc.overlays[0].keys = vec![key(0, 1.0, 0.0), key(1_000, 2.0, 0.0)];
    let rgb = frame(&ffmpeg, tmp.path(), &doc, &inputs, 1_500).await;
    for (x, y, inside) in [(180 + 68, 320 + 68, true), (180 - 68, 320 - 68, true), (180 + 82, 320, false)] {
        assert_eq!(pixel_at(&rgb, 360, x, y)[1] > 180 && pixel_at(&rgb, 360, x, y)[0] < 90, inside, "({x}, {y})");
    }
}

/// A graph too long for a command line goes in a file, and still draws.
#[tokio::test]
async fn real_render_a_very_large_document() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let mut inputs = red(&ffmpeg, tmp.path(), "1");
    let square = tmp.path().join("s.png");
    let out = square.to_str().unwrap();
    run_ok(&ffmpeg, &["-v", "error", "-f", "lavfi", "-i", "color=0x00ff00:s=8x8", "-frames:v", "1", out]);
    inputs.media.insert("s".into(), resolved(square, InputFormat::Png, 0, 8, 8, false));
    let mut doc = full_bleed();
    doc.media.insert("s".into(), MediaRef { kind: MediaKind::Import, name: "s.png".into() });
    let keys = (0..100)
        .map(|i| Key { at: i * 10, ease: Ease::InOut, x: 180.0, y: 320.0 + i as f64, scale: 1.0, rotation: 0.0 })
        .collect::<Vec<_>>();
    for i in 0..3 {
        doc.overlays.push(Overlay { id: format!("o{i}"), w: 40.0, h: 40.0, keys: keys.clone(), ..sticker() });
    }
    let built = ok(build_graph(&doc, &inputs, &GraphAssets::default(), GraphOptions::default()), "graph");
    assert!(built.filter_complex.len() > 40_000, "{}", built.filter_complex.len());
    let rgb = frame(&ffmpeg, tmp.path(), &doc, &inputs, 0).await;
    assert!(pixel_at(&rgb, 360, 180, 320)[1] > 180);
}

#[test]
fn captions_keep_their_times_and_the_space_stays_plain() {
    let mut doc = minimal_doc();
    let word = |at, end, text: &str| Word { at, end, text: text.into(), key: false, line: None };
    doc.captions = Some(Captions {
        on: true,
        style: base_style(FontRef { kind: FontKind::Builtin, name: "Mukta".into() }),
        mode: CaptionMode::Pop,
        active: "#ffa424".into(),
        key: "#33d4ff".into(),
        x: 180.0,
        y: 500.0,
        max_words: 2,
        words: vec![
            word(1_000, 1_004, "a"),
            word(1_004, 3_000, "b"),
            // Begins while "b" is still said.
            word(1_500, 1_800, "c"),
        ],
    });
    doc.captions.as_mut().unwrap().style.plate = Some(Plate { colour: "#112233".into(), opacity: 100.0, pad: 8.0 });
    let ass = render_ass(&doc, &ResolvedFonts::new());
    let times: Vec<String> = ass
        .lines()
        .filter(|l| l.starts_with("Dialogue: 101,"))
        .map(|l| l.split(',').skip(1).take(2).collect::<Vec<_>>().join(" "))
        .collect();
    // "a" is too short for the file's clock, and the first line makes way for the second.
    assert_eq!(times, ["0:00:01.00 0:00:01.50", "0:00:01.50 0:00:01.80"], "{ass}");
    assert!(ass.contains(r"{\fscx100\fscy100} "), "{ass}");
    let lit_plate = ass.lines().find(|l| l.starts_with("Dialogue: 100,")).unwrap();
    assert!(lit_plate.contains(r"\fscx115\fscy115\t("), "{lit_plate}");
    assert!(lit_plate.contains(r"{\fscx100\fscy100\3c"), "the space wears the word's plate: {lit_plate}");
}

#[test]
fn build_mode_with_plate_hides_future_spaces_and_trailing_quotes_break_lines() {
    let mut doc = minimal_doc();
    let word = |at, end, text: &str| Word { at, end, text: text.into(), key: false, line: None };
    let mut style = base_style(FontRef { kind: FontKind::Builtin, name: "Mukta".into() });
    style.plate = Some(Plate { colour: "#112233".into(), opacity: 100.0, pad: 8.0 });
    doc.captions = Some(Captions {
        on: true,
        style,
        mode: CaptionMode::Build,
        active: "#ffa424".into(),
        key: "#33d4ff".into(),
        x: 180.0,
        y: 500.0,
        max_words: 5,
        words: vec![
            word(0, 200, "\"Clutch!\""),
            word(250, 450, "(really?)"),
            word(500, 700, "“नमस्ते।”\u{FEFF}"),
            word(750, 950, "alpha"),
            word(1000, 1200, "beta"),
            word(1250, 1450, "gamma"),
        ],
    });
    assert!(doc.validate().is_ok());

    let groups = group_caption_words(&doc.captions.as_ref().unwrap().words, 5);
    let grouped: Vec<Vec<&str>> = groups.iter().map(|g| g.iter().map(|w| w.text.as_str()).collect()).collect();
    assert_eq!(
        grouped,
        vec![vec!["\"Clutch!\""], vec!["(really?)"], vec!["“नमस्ते।”\u{FEFF}"], vec!["alpha", "beta", "gamma"]]
    );

    let ass = render_ass(&doc, &ResolvedFonts::new());
    let plates: Vec<&str> = ass.lines().filter(|l| l.starts_with("Dialogue: 100,")).collect();
    // On the 3-word line at step 0 ("alpha" active, "beta" and "gamma" hidden), spaces before hidden
    // words must carry \3a&HFF& so no detached mid-air plate box is drawn!
    let step0 = plates.iter().find(|l| l.contains("alpha") && l.contains("beta")).expect("3-word plate event");
    assert!(step0.contains(r"{\fscx100\fscy100\3a&HFF&} {\3a&HFF&}beta"), "{step0}");
    assert!(!step0.contains(r"\3c&H332211&\3a&H00&} {\3a&HFF&}beta"), "{step0}");

    // U+FEFF-only caption word fails validation consistently with JS validate.ts.
    let mut bad = doc.clone();
    bad.captions.as_mut().unwrap().words = vec![word(0, 200, "\u{FEFF}")];
    assert!(bad.validate().is_err());
}

/// Loudness is measured at 192 kHz; the file still comes out at 48.
#[tokio::test]
async fn real_render_a_loudness_fixed_export_is_48_khz() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let inputs = red(&ffmpeg, tmp.path(), "1");
    let mut doc = full_bleed();
    doc.loudness = true;
    let out = tmp.path().join("loud.mp4");
    let options = ExportOptions { force_software: true, ..ExportOptions::default() };
    let done = run_export_job(ffmpeg.clone(), doc, inputs, options, out.clone()).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);
    let said = ok(std::process::Command::new(&ffmpeg).args(["-hide_banner", "-i"]).arg(&out).output(), "probe");
    let said = String::from_utf8_lossy(&said.stderr);
    assert!(said.contains("48000 Hz"), "{said}");
}

fn read_pcm_f32(p: &Path) -> Vec<f32> {
    let bytes = ok(std::fs::read(p), "read pcm");
    bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

fn pcm_correlation(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..n {
        let (x, y) = (a[i] as f64, b[i] as f64);
        ab += x * y;
        aa += x * x;
        bb += y * y;
    }
    (ab / (aa * bb).sqrt().max(1e-12)) as f32
}

#[tokio::test]
async fn real_render_looped_audio_continues_from_source_start() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();

    // Silent 2s video so exported audio comes purely from our looped track.
    let main_mp4 = d.join("main.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x101010:s=160x160:r=30:d=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            main_mp4.to_str().unwrap(),
        ],
    );

    // Non-periodic 1s chirp WAV so every timestamp has a distinct instantaneous frequency/phase.
    let bgm_wav = d.join("bgm.wav");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.5*sin(2*PI*(200+800*t)*t):s=48000:c=stereo:d=1",
            bgm_wav.to_str().unwrap(),
        ],
    );

    // Reference unlooped pass of [250ms..1000ms] (750ms) to compare against loop #2.
    let ref_pcm = d.join("ref.f32");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-ss",
            "0.25",
            "-i",
            bgm_wav.to_str().unwrap(),
            "-t",
            "0.75",
            "-f",
            "f32le",
            "-ac",
            "1",
            "-ar",
            "48000",
            ref_pcm.to_str().unwrap(),
        ],
    );

    let mut doc = full_bleed();
    doc.loudness = false;
    doc.main[0].start = 0;
    doc.main[0].end = 1500;
    doc.media.insert("bgm".into(), MediaRef { kind: MediaKind::Import, name: "bgm.wav".into() });
    doc.audio.push(AudioItem {
        id: "a1".into(),
        media: "bgm".into(),
        lane: 0,
        at: 0,
        start: 250,
        dur: 1500,
        volume: 100.0,
        fade_in: 0,
        fade_out: 0,
        repeat: true,
        loop_offset: 0,
        duck: false,
        speed: 1.0,
        voice: false,
        link: None,
    });

    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "m".into(),
        ResolvedMedia {
            path: main_mp4.clone(),
            format: InputFormat::Video,
            duration_ms: 2000,
            width: 160,
            height: 160,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "bgm".into(),
        ResolvedMedia {
            path: bgm_wav.clone(),
            format: InputFormat::Wav,
            duration_ms: 1000,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );

    let out_mp4 = d.join("looped.mp4");
    let options = ExportOptions { force_software: true, ..ExportOptions::default() };
    let done = run_export_job(ffmpeg.clone(), doc, inputs, options, out_mp4.clone()).await;
    assert_eq!(done.state, JobState::Done, "{:?}", done.error);

    let exported_pcm = d.join("exported.f32");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-i",
            out_mp4.to_str().unwrap(),
            "-f",
            "f32le",
            "-ac",
            "1",
            "-ar",
            "48000",
            exported_pcm.to_str().unwrap(),
        ],
    );

    let r = read_pcm_f32(&ref_pcm);
    let e = read_pcm_f32(&exported_pcm);
    // Loop 1 is [0..750ms] (36000 samples); Loop 2 is [750ms..1500ms] (36000..72000).
    // Both loops must match `[250ms..1000ms]`, not rewind to `0ms` on loop 2.
    let loop1 = pcm_correlation(&e[2000..34000], &r[2000..34000]);
    let loop2 = pcm_correlation(&e[38000..70000], &r[2000..34000]);
    assert!(loop1 > 0.98, "loop 1 correlation too low: {loop1}");
    assert!(loop2 > 0.98, "loop 2 rewound to 0 instead of start=250ms: corr={loop2}");
}

/// Exported audio of a split (and 2nd-split + trimmed) looped sound must match the unsplit render.
#[tokio::test]
async fn real_render_split_looped_audio_matches_unsplit() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();

    let main_mp4 = d.join("main.mp4");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x101010:s=160x160:r=30:d=3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            main_mp4.to_str().unwrap(),
        ],
    );

    // 1000ms non-periodic chirp WAV; start=250 -> loop region is [250..1000] (750ms span).
    let bgm_wav = d.join("bgm.wav");
    run_ok(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=0.5*sin(2*PI*(200+800*t)*t):s=48000:c=stereo:d=1",
            bgm_wav.to_str().unwrap(),
        ],
    );

    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "m".into(),
        ResolvedMedia {
            path: main_mp4,
            format: InputFormat::Video,
            duration_ms: 3000,
            width: 160,
            height: 160,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "bgm".into(),
        ResolvedMedia {
            path: bgm_wav,
            format: InputFormat::Wav,
            duration_ms: 1000,
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );

    let mut unsplit = full_bleed();
    unsplit.loudness = false;
    unsplit.main[0].start = 0;
    unsplit.main[0].end = 2400;
    unsplit.media.insert("bgm".into(), MediaRef { kind: MediaKind::Import, name: "bgm.wav".into() });
    unsplit.audio.push(AudioItem {
        id: "a1".into(),
        media: "bgm".into(),
        lane: 0,
        at: 0,
        start: 250,
        dur: 2400,
        volume: 100.0,
        fade_in: 0,
        fade_out: 0,
        repeat: true,
        loop_offset: 0,
        duck: false,
        speed: 1.0,
        voice: false,
        link: None,
    });

    // Split at 500ms, split again at 1200ms (wraps 750ms boundary cleanly), start-trim 3rd piece by +200ms (1400..2400).
    let mut split_doc = unsplit.clone();
    split_doc.audio = vec![
        AudioItem { dur: 500, ..unsplit.audio[0].clone() },
        AudioItem { id: "a2".into(), at: 500, dur: 700, loop_offset: 500, ..unsplit.audio[0].clone() },
        // 1400 ms into a 750 ms loop is 100 ms before it.
        AudioItem { id: "a3".into(), at: 1400, dur: 1000, loop_offset: -100, ..unsplit.audio[0].clone() },
    ];
    ok(split_doc.validate(), "a start pulled earlier");

    let options = ExportOptions { force_software: true, ..ExportOptions::default() };
    let unsplit_mp4 = d.join("unsplit.mp4");
    let split_mp4 = d.join("split.mp4");
    let j1 = run_export_job(ffmpeg.clone(), unsplit, inputs.clone(), options, unsplit_mp4.clone()).await;
    assert_eq!(j1.state, JobState::Done, "{:?}", j1.error);
    let j2 = run_export_job(ffmpeg.clone(), split_doc, inputs, options, split_mp4.clone()).await;
    assert_eq!(j2.state, JobState::Done, "{:?}", j2.error);

    let decode = |mp4: &Path, name: &str| -> Vec<f32> {
        let p = d.join(name);
        run_ok(
            &ffmpeg,
            &[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                mp4.to_str().unwrap(),
                "-f",
                "f32le",
                "-ac",
                "1",
                "-ar",
                "48000",
                p.to_str().unwrap(),
            ],
        );
        read_pcm_f32(&p)
    };
    let u = decode(&unsplit_mp4, "u.f32");
    let s = decode(&split_mp4, "s.f32");
    // Compare [500..1200ms] (2nd piece) and [1400..2400ms] (start-trimmed 3rd piece across 2nd loop wrap).
    let seg2 = pcm_correlation(&u[25_000..56_000], &s[25_000..56_000]);
    let seg3 = pcm_correlation(&u[69_000..113_000], &s[69_000..113_000]);
    assert!(seg2 > 0.98, "split 2nd half restarted instead of continuing: corr={seg2}");
    assert!(seg3 > 0.98, "2nd split + trimmed 3rd part did not stay aligned: corr={seg3}");
}

#[test]
fn graph_looped_audio_uses_source_start_and_loop_offset() {
    let mut doc = full_bleed();
    doc.main[0].start = 0;
    doc.main[0].end = 4000;
    doc.media.insert("short".into(), MediaRef { kind: MediaKind::Pack, name: "s.wav".into() });
    doc.media.insert("long".into(), MediaRef { kind: MediaKind::Import, name: "l.wav".into() });
    doc.audio = vec![
        AudioItem {
            id: "a1".into(),
            media: "short".into(),
            lane: 0,
            at: 1000,
            start: 500,
            dur: 3000,
            volume: 100.0,
            fade_in: 0,
            fade_out: 0,
            repeat: true,
            loop_offset: 1200,
            duck: false,
            speed: 1.0,
            voice: false,
            link: None,
        },
        AudioItem {
            id: "a2".into(),
            media: "long".into(),
            lane: 1,
            at: 0,
            start: 1000,
            dur: 2000,
            volume: 100.0,
            fade_in: 0,
            fade_out: 0,
            repeat: true,
            loop_offset: 249_000, // 1000ms before end of 251_000ms file (span 250_000ms) -> wraps 1000ms + 1000ms
            duck: false,
            speed: 1.0,
            voice: false,
            link: None,
        },
    ];

    let mut inputs = ResolvedInputs::default();
    inputs.media.insert(
        "m".into(),
        ResolvedMedia {
            path: PathBuf::from("/clips/m.mp4"),
            format: InputFormat::Video,
            duration_ms: 5000,
            width: 360,
            height: 640,
            has_audio: false,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "short".into(),
        ResolvedMedia {
            path: PathBuf::from("/packs/s.wav"),
            format: InputFormat::Wav,
            duration_ms: 2000, // span = 1500ms; phase = 1200ms; end = 4200ms -> wraps via aloop
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );
    inputs.media.insert(
        "long".into(),
        ResolvedMedia {
            path: PathBuf::from("/imports/l.wav"),
            format: InputFormat::Wav,
            duration_ms: 251_000, // span = 250_000ms > MAX_REEL -> wraps once via concat
            width: 0,
            height: 0,
            has_audio: true,
            start_s: 0.0,
        },
    );

    let built = ok(build_graph(&doc, &inputs, &GraphAssets::default(), GraphOptions::default()), "loop graph");
    // A start pulled 300 ms earlier is the same place in a 1500 ms loop as 1200 ms into it.
    let mut earlier = doc.clone();
    earlier.audio[0].loop_offset = -300;
    let same = ok(build_graph(&earlier, &inputs, &GraphAssets::default(), GraphOptions::default()), "loop graph");
    assert_eq!(same.filter_complex, built.filter_complex);
    assert!(
        built.filter_complex.contains("aloop=loop=-1:size=120000,atrim=1.200000:4.200000"),
        "{}",
        built.filter_complex
    );
    assert!(
        built.filter_complex.contains("adelay=delays=1000:all=1,aresample=48000:first_pts=0"),
        "{}",
        built.filter_complex
    );
    assert!(built.filter_complex.contains("[au1_h0][au1_h1]concat=n=2:v=0:a=1"), "{}", built.filter_complex);
    assert!(!built.filter_complex.contains("2147483647"), "{}", built.filter_complex);
    // Short item seeks to its loop anchor `start=500ms` (0.500), long item seeks tail (250.000) and head (1.000).
    let flat: Vec<String> = built.input_groups.iter().flatten().map(|s| s.to_string_lossy().into_owned()).collect();
    assert!(flat.windows(2).any(|w| w == ["-ss", "0.500"]), "{flat:?}");
    assert!(flat.windows(2).any(|w| w == ["-ss", "250.000"]), "{flat:?}");
    assert!(flat.windows(2).any(|w| w == ["-ss", "1.000"]), "{flat:?}");
}

fn voice(at: u64, start: u64, dur: u64, speed: f64) -> AudioItem {
    AudioItem {
        id: "v".into(),
        media: "m".into(),
        lane: 0,
        at,
        start,
        dur,
        volume: 100.0,
        fade_in: 0,
        fade_out: 0,
        repeat: false,
        loop_offset: 0,
        duck: false,
        speed,
        voice: true,
        link: Some("s1".into()),
    }
}

fn track(id: &str) -> Track {
    Track { id: id.into(), name: None, mute: false, hidden: false, locked: false, volume: None }
}

#[test]
fn graph_a_voice_is_speech_and_a_muted_one_is_not() {
    let mut doc = with_media(full_bleed());
    doc.main[0].detached = true;
    doc.audio = vec![
        voice(0, 0, 1_000, 1.0),
        AudioItem { id: "au".into(), media: "a".into(), lane: 2, duck: true, voice: false, ..voice(0, 0, 1_000, 1.0) },
    ];
    let g = ok(graph_of(&doc, &plain_inputs()), "graph");
    assert!(g.contains("[main_a]") || g.contains("[sa0][au0]amix=inputs=2"), "{g}");
    assert!(g.contains("[a_speech]asplit=2[a_sp_mix][a_sp_sc]"), "music goes quiet under the voice: {g}");

    // Muted: neither heard nor a reason for the music to go quiet.
    doc.tracks = vec![Track { mute: true, ..track("sound") }];
    let g = ok(graph_of(&doc, &plain_inputs()), "graph");
    assert!(!g.contains("[a_speech]") && !g.contains("[au0]"), "{g}");
    assert!(g.contains("[sa0]asplit=2[a_sp_mix][a_sp_sc]"), "{g}");

    // The track's volume comes on top of the item's own.
    doc.tracks = vec![Track { volume: Some(50.0), ..track("audio:2") }];
    doc.audio[1].volume = 50.0;
    assert!(ok(graph_of(&doc, &plain_inputs()), "graph").contains("volume=0.2500"));
}

/// How loud a stretch is, and how many times a second it swings (the pitch of a plain tone).
fn tone(pcm: &[f32], from_s: f64, to_s: f64) -> (f64, f64) {
    let part = &pcm[(from_s * 48_000.0) as usize..((to_s * 48_000.0) as usize).min(pcm.len())];
    let rms = (part.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / part.len() as f64).sqrt();
    let ups = part.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
    (rms, ups as f64 / (to_s - from_s))
}

#[tokio::test]
async fn real_render_a_voice_plays_at_its_own_time_and_speed() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();
    // Two seconds of red with a 440 Hz tone.
    let mut inputs = red(&ffmpeg, d, "2");
    inputs.media.get_mut("m").unwrap().duration_ms = 2_000;
    let mut doc = full_bleed();
    doc.main[0].end = 2_000;
    doc.main[0].detached = true;
    // Half a second in, 1.2 s of the sound in 0.6 s.
    doc.audio = vec![voice(500, 200, 600, 2.0)];
    let options = ExportOptions { force_software: true, ..ExportOptions::default() };

    let mut heard = Vec::new();
    for (name, tracks) in [
        ("on", vec![]),
        ("half", vec![Track { volume: Some(50.0), ..track("sound") }]),
        ("off", vec![Track { mute: true, ..track("sound") }]),
    ] {
        let doc = ReelDoc { tracks, ..doc.clone() };
        let out = d.join(format!("{name}.mp4"));
        let done = run_export_job(ffmpeg.clone(), doc, inputs.clone(), options, out.clone()).await;
        assert_eq!(done.state, JobState::Done, "{:?}", done.error);
        let pcm = d.join(format!("{name}.f32"));
        let args = ["-v", "error", "-y", "-i", out.to_str().unwrap(), "-f", "f32le", "-ac", "1", "-ar", "48000"];
        run_ok(&ffmpeg, &[&args[..], &[pcm.to_str().unwrap()]].concat());
        heard.push(read_pcm_f32(&pcm));
    }
    let on = &heard[0];
    assert!((on.len() as f64 / 48_000.0 - 2.0).abs() < 0.1, "as long as the picture: {}", on.len());
    assert!(tone(on, 0.0, 0.45).0 < 0.002, "silent before it: {:?}", tone(on, 0.0, 0.45));
    assert!(tone(on, 1.2, 1.9).0 < 0.002, "silent after it: {:?}", tone(on, 1.2, 1.9));
    let (loud, pitch) = tone(on, 0.6, 1.0);
    assert!(loud > 0.02, "heard: {loud}");
    assert!((pitch - 440.0).abs() < 15.0, "the same pitch at twice the speed: {pitch}");
    let half = tone(&heard[1], 0.6, 1.0).0 / loud;
    assert!((half - 0.5).abs() < 0.05, "half as loud: {half}");
    assert!(tone(&heard[2], 0.6, 1.0).0 < 0.002, "muted");
}

#[tokio::test]
async fn real_render_hidden_tracks_are_not_drawn() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();
    let mut inputs = red(&ffmpeg, d, "1");
    let png = d.join("s.png");
    run_ok(
        &ffmpeg,
        &["-v", "error", "-y", "-f", "lavfi", "-i", "color=lime:s=64x64", "-frames:v", "1", png.to_str().unwrap()],
    );
    inputs.media.insert("s".into(), resolved(png, InputFormat::Png, 0, 64, 64, false));
    let mut doc = with_media(full_bleed());
    doc.overlays.push(sticker());

    doc.tracks = vec![Track { hidden: true, ..track("video") }];
    let f = frame(&ffmpeg, d, &doc, &inputs, 300).await;
    let ([r, g, b], [_, green, _]) = (pixel_at(&f, 360, 20, 20), pixel_at(&f, 360, 180, 320));
    assert!(r < 12 && g < 12 && b < 12, "black where the video was: {r} {g} {b}");
    assert!(green > 180, "the sticker still shows: {green}");

    doc.tracks = vec![Track { hidden: true, ..track("overlay:0") }];
    let f = frame(&ffmpeg, d, &doc.shown(), &inputs, 300).await;
    let [r, g, _] = pixel_at(&f, 360, 180, 320);
    assert!(r > 180 && g < 60, "the video shows where the sticker was: {r} {g}");
}

#[test]
fn d34_transitions_map_to_expected_xfade_names() {
    let cases = [
        ("dissolve", TransitionKind::Dissolve, "dissolve"),
        ("pixelize", TransitionKind::Pixelize, "pixelize"),
        ("radial", TransitionKind::Radial, "radial"),
        ("circle_crop", TransitionKind::CircleCrop, "circlecrop"),
        ("rect_crop", TransitionKind::RectCrop, "rectcrop"),
        ("smooth_left", TransitionKind::SmoothLeft, "smoothleft"),
        ("smooth_right", TransitionKind::SmoothRight, "smoothright"),
        ("smooth_up", TransitionKind::SmoothUp, "smoothup"),
        ("smooth_down", TransitionKind::SmoothDown, "smoothdown"),
        ("vert_open", TransitionKind::VertOpen, "vertopen"),
        ("vert_close", TransitionKind::VertClose, "vertclose"),
        ("horz_open", TransitionKind::HorzOpen, "horzopen"),
        ("horz_close", TransitionKind::HorzClose, "horzclose"),
        ("diag_tl", TransitionKind::DiagTl, "diagtl"),
        ("diag_tr", TransitionKind::DiagTr, "diagtr"),
        ("diag_bl", TransitionKind::DiagBl, "diagbl"),
        ("diag_br", TransitionKind::DiagBr, "diagbr"),
        ("slice_left", TransitionKind::SliceLeft, "hlslice"),
        ("slice_right", TransitionKind::SliceRight, "hrslice"),
        ("slice_up", TransitionKind::SliceUp, "vuslice"),
        ("slice_down", TransitionKind::SliceDown, "vdslice"),
        ("fade_grays", TransitionKind::FadeGrays, "fadegrays"),
        ("wipe_tl", TransitionKind::WipeTl, "wipetl"),
        ("wipe_tr", TransitionKind::WipeTr, "wipetr"),
        ("wipe_bl", TransitionKind::WipeBl, "wipebl"),
        ("wipe_br", TransitionKind::WipeBr, "wipebr"),
        ("squeeze_h", TransitionKind::SqueezeH, "squeezeh"),
        ("squeeze_v", TransitionKind::SqueezeV, "squeezev"),
        ("fade_fast", TransitionKind::FadeFast, "fadefast"),
        ("fade_slow", TransitionKind::FadeSlow, "fadeslow"),
    ];
    for (json_name, kind, ff_name) in cases {
        let parsed: TransitionKind = serde_json::from_str(&format!("\"{json_name}\"")).unwrap();
        assert_eq!(parsed, kind);
        let mut d = minimal_doc();
        let mut s2 = d.main[0].clone();
        s2.id = "s2".into();
        s2.transition = Some(Transition { kind, dur: 400 });
        d.main.push(s2);
        let g = ok(graph_of(&d, &plain_inputs()), json_name);
        assert!(g.contains(&format!("xfade=transition={ff_name}:")), "{json_name}: {g}");
    }
}

#[test]
fn d35_split_graphemes_handles_hindi_short_and_emoji() {
    use super::ass::split_graphemes;
    assert_eq!(split_graphemes(""), Vec::<&str>::new());
    assert_eq!(split_graphemes("!"), vec!["!"]);
    assert_eq!(split_graphemes("HELLO"), vec!["H", "E", "L", "L", "O"]);
    assert_eq!(split_graphemes("नमस्ते"), vec!["न", "म", "स्ते"]);
    assert_eq!(split_graphemes("प्रणाम"), vec!["प्र", "णा", "म"]);
    assert_eq!(split_graphemes("बिल्कुल"), vec!["बि", "ल्कु", "ल"]);
    assert_eq!(split_graphemes("कैसे हो?"), vec!["कै", "से", " ", "हो", "?"]);
    assert_eq!(split_graphemes("क्षेत्र"), vec!["क्षे", "त्र"]);
    assert_eq!(split_graphemes("क"), vec!["क"]);
}

#[test]
fn d35_ass_override_tags_for_all_new_text_anims() {
    let mut d = minimal_doc();
    let style_anton = base_style(FontRef { kind: FontKind::Builtin, name: "Anton".into() });
    let mut tiny_style = style_anton.clone();
    tiny_style.size = 10.0;
    let mut huge_style = style_anton.clone();
    huge_style.size = 400.0;
    huge_style.plate = Some(Plate { colour: "#000000".into(), opacity: 80.0, pad: 10.0 });

    let mk = |id: &str, text: &str, enter: TextAnim, exit: TextAnim, st: TextStyle, rot: f64| TextItem {
        id: id.into(),
        lane: 0,
        at: 0,
        dur: 2000,
        text: text.into(),
        style: st,
        place: Place { x: 180.0, y: 320.0, scale: 1.0, rotation: rot },
        align: Align::Center,
        enter,
        enter_dur: 400,
        exit,
        exit_dur: 400,
    };

    d.texts = vec![
        mk("z", "ZOOM", TextAnim::Zoom, TextAnim::Zoom, style_anton.clone(), 0.0),
        mk("b", "BOUNCE", TextAnim::Bounce, TextAnim::Bounce, style_anton.clone(), 0.0),
        mk("bl_min", "MIN", TextAnim::Blur, TextAnim::Blur, tiny_style, 0.0),
        mk("bl_max", "MAX", TextAnim::Blur, TextAnim::Blur, huge_style.clone(), 0.0),
        mk("tw_hi", "नमस्ते", TextAnim::Typewriter, TextAnim::Typewriter, style_anton.clone(), 0.0),
        mk("tw_short", "A", TextAnim::Typewriter, TextAnim::Typewriter, huge_style.clone(), 0.0),
        mk("sp", "SPIN", TextAnim::Spin, TextAnim::Spin, style_anton.clone(), 10.0),
        mk("fl", "FLIP", TextAnim::Flip, TextAnim::Flip, style_anton.clone(), 0.0),
        mk("wp", "WIPE", TextAnim::Wipe, TextAnim::Wipe, style_anton, 0.0),
    ];

    let ass = render_ass(&d, &ResolvedFonts::new());
    // Zoom: 20% -> 100% -> 20%
    assert!(ass.contains(r"\fscx20.00\fscy20.00\t(0,400,\fscx100.00\fscy100.00)"), "{ass}");
    assert!(ass.contains(r"\t(1600,2000,\fscx20.00\fscy20.00)"), "{ass}");
    // Bounce: 35% -> 122% overshoot -> 100%, exit 114% -> 35%
    assert!(
        ass.contains(r"\fscx35.00\fscy35.00\t(0,260,\fscx122.00\fscy122.00)\t(260,400,\fscx100.00\fscy100.00)"),
        "{ass}"
    );
    assert!(ass.contains(r"\t(1600,1720,\fscx114.00\fscy114.00)\t(1720,2000,\fscx35.00\fscy35.00)"), "{ass}");
    // Blur clamped cleanly in [4.0, 24.0]
    assert!(ass.contains(r"\blur4.00\t(0,400,\blur0.00)\t(1600,2000,\blur4.00)"), "{ass}");
    assert!(ass.contains(r"\blur24.00\t(0,400,\blur0.00)\t(1600,2000,\blur24.00)"), "{ass}");
    // Hindi typewriter preserves 3 whole grapheme clusters (न, म, स्ते) and single char never breaks
    assert!(ass.contains(r"{\alpha&HFF&\t(100,100,\alpha&H00&)\t(1900,1900,\alpha&HFF&)}न"), "{ass}");
    assert!(ass.contains(r"{\alpha&HFF&\t(300,300,\alpha&H00&)\t(1700,1700,\alpha&HFF&)}स्ते"), "{ass}");
    assert!(ass.contains(r"{\3a&HFF&\4a&HFF&\t(200,200,\3a&H33&\4a&H33&)\t(1800,1800,\3a&HFF&\4a&HFF&)}A"), "{ass}");
    // Spin uses negated CSS clockwise convention: base -10, enter starts +170, exit ends -190
    assert!(ass.contains(r"\frz170.00\t(0,400,\frz-10.00)\t(1600,2000,\frz-190.00)"), "{ass}");
    // Flip uses \fry90 -> 0 -> -90
    assert!(ass.contains(r"\fry90.00\t(0,400,\fry0.00)\t(1600,2000,\fry-90.00)"), "{ass}");
    // Dual wipe splits cleanly into enter clip and exit clip
    assert!(
        ass.contains(r"\clip(") && ass.contains(r"\t(0,400,\clip(") && ass.contains(r"\t(600,1000,\clip("),
        "{ass}"
    );
}

#[tokio::test]
async fn real_render_d35_text_animations_render_frames_as_expected() {
    let Some(ffmpeg) = test_ffmpeg() else { return };
    let tmp = ok(tempfile::tempdir(), "tempdir");
    let d = tmp.path();
    let mut inputs = red(&ffmpeg, d, "2");
    inputs.media.get_mut("m").unwrap().duration_ms = 2_000;

    let fonts_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/reels");
    let anton = FontRef { kind: FontKind::Builtin, name: "Anton".into() };
    let mukta = FontRef { kind: FontKind::Builtin, name: "Mukta".into() };
    inputs.fonts.insert(
        font_key(&anton),
        ResolvedFont { family: "Anton Regular".into(), path: Some(fonts_root.join("Anton.ttf")) },
    );
    inputs.fonts.insert(
        font_key(&mukta),
        ResolvedFont { family: "Mukta ExtraBold".into(), path: Some(fonts_root.join("Mukta.ttf")) },
    );

    let scan_band = |rgb: &[u8], y0: u32, y1: u32, thresh: u8| -> (u32, u32, usize, u8) {
        let (mut min_x, mut max_x, mut cnt, mut peak) = (360u32, 0u32, 0usize, 0u8);
        for y in y0..y1 {
            for x in 0..360u32 {
                let p = pixel_at(rgb, 360, x, y);
                let lum = p[0].min(p[1]).min(p[2]);
                peak = peak.max(lum);
                if lum > thresh {
                    cnt += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        (min_x, max_x, cnt, peak)
    };
    let count_bright = |rgb: &[u8], y0: u32, y1: u32| -> (u32, u32, usize) {
        let (min_x, max_x, cnt, _) = scan_band(rgb, y0, y1, 180);
        (min_x, max_x, cnt)
    };

    // 1. Typewriter on Hindi "प्रणाम" (3 graphemes: प्र, णा, म): grows horizontally across steps without shifting start x.
    let mut base = full_bleed();
    base.main[0].end = 2_000;
    base.main[0].layout.back = Back::Color { color: "#000000".into() };
    base.tracks = vec![Track { hidden: true, ..track("video") }];
    let blk_inputs = inputs;

    let mut tw_doc = base.clone();
    tw_doc.texts.push(TextItem {
        id: "tw".into(),
        lane: 0,
        at: 0,
        dur: 2_000,
        text: "प्रणाम".into(),
        style: TextStyle {
            font: mukta,
            size: 64.0,
            colour: "#ffffff".into(),
            outline: 0.0,
            outline_colour: "#000000".into(),
            shadow: 0.0,
            shadow_colour: "#000000".into(),
            plate: None,
            spacing: 0.0,
            upper: false,
        },
        place: Place { x: 180.0, y: 320.0, scale: 1.0, rotation: 0.0 },
        align: Align::Center,
        enter: TextAnim::Typewriter,
        enter_dur: 800,
        exit: TextAnim::Typewriter,
        exit_dur: 800,
    });
    let f0 = frame(&ffmpeg, d, &tw_doc, &blk_inputs, 50).await;
    let f1 = frame(&ffmpeg, d, &tw_doc, &blk_inputs, 250).await;
    let f_rest = frame(&ffmpeg, d, &tw_doc, &blk_inputs, 900).await;
    let f_out = frame(&ffmpeg, d, &tw_doc, &blk_inputs, 1900).await;
    let (l0, _, c0) = count_bright(&f0, 240, 400);
    let (l1, r1, c1) = count_bright(&f1, 240, 400);
    let (lr, rr, cr) = count_bright(&f_rest, 240, 400);
    let (_, _, cout) = count_bright(&f_out, 240, 400);
    assert_eq!(c0, 0, "before first Hindi grapheme reveals: l0={l0}");
    assert!(c1 > 50 && cr > c1 && rr > r1, "typewriter grew: c1={c1} r1={r1}, cr={cr} rr={rr}");
    assert!((l1 as i32 - lr as i32).abs() <= 2, "left edge stays fixed while typing: l1={l1} lr={lr}");
    assert_eq!(cout, 0, "after last Hindi grapheme erases");

    // 2. Bounce vs Blur vs Flip vs Spin vs Wipe vs Zoom smoke render at 250ms & 1000ms on black background.
    let mut anim_doc = base;
    for (idx, anim) in
        [TextAnim::Zoom, TextAnim::Bounce, TextAnim::Blur, TextAnim::Spin, TextAnim::Flip, TextAnim::Wipe]
            .into_iter()
            .enumerate()
    {
        anim_doc.texts.push(TextItem {
            id: format!("a{idx}"),
            lane: idx as u8,
            at: 0,
            dur: 2_000,
            text: "WIN".into(),
            style: TextStyle {
                font: anton.clone(),
                size: 56.0,
                colour: "#ffffff".into(),
                outline: 0.0,
                outline_colour: "#000000".into(),
                shadow: 0.0,
                shadow_colour: "#000000".into(),
                plate: None,
                spacing: 0.0,
                upper: false,
            },
            place: Place { x: 180.0, y: 80.0 + (idx as f64) * 90.0, scale: 1.0, rotation: 0.0 },
            align: Align::Center,
            enter: anim,
            enter_dur: 600,
            exit: anim,
            exit_dur: 600,
        });
    }
    let f_mid_in = frame(&ffmpeg, d, &anim_doc, &blk_inputs, 390).await;
    let f_mid_rest = frame(&ffmpeg, d, &anim_doc, &blk_inputs, 1_000).await;
    let f_end = frame(&ffmpeg, d, &anim_doc, &blk_inputs, 1_960).await;
    for idx in 0..6u32 {
        let y0 = 35 + idx * 90;
        let y1 = y0 + 90;
        let (_, _, c_in, peak_in) = scan_band(&f_mid_in, y0, y1, if idx == 2 { 40 } else { 180 });
        let (_, _, c_rest, peak_rest) = scan_band(&f_mid_rest, y0, y1, 180);
        let (_, _, c_end, _) = scan_band(&f_end, y0, y1, 180);
        assert!(c_in > 30, "anim #{idx} visible mid-enter: c_in={c_in}");
        assert!(c_rest > 100, "anim #{idx} visible at rest: c_rest={c_rest}");
        // Bounce (#1) overshoots larger than rest at 390ms (13/20 * 600ms = 390ms peak).
        if idx == 1 {
            assert!(c_in > c_rest, "bounce overshoots larger at peak: {c_in} > {c_rest}");
        }
        // Blur (#2) combines blur + fade at 390ms so its peak luminance is softer than at rest.
        if idx == 2 {
            assert!(peak_in < peak_rest, "blur softer mid-enter than at rest: {peak_in} < {peak_rest}");
        }
        assert!(c_end < c_rest / 2, "anim #{idx} faded/shrunk near exit: {c_end} vs {c_rest}");
    }
}
