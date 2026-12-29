//! A found moment as a ready vertical reel: the layout, where the webcam is, and the document the
//! editor opens. The layouts are the editor's own presets (`components/reels/core/ops.ts`): the
//! same numbers on both sides.

use std::collections::BTreeMap;

use super::doc::{
    Back, Canvas, CaptionMode, Captions, FontKind, FontRef, Layout, LayoutKind, MediaKind, MediaRef, Pane, PaneFrom,
    Rect, ReelDoc, Segment, TextStyle,
};
use super::find::Moment;
use super::store::{NewReel, Source, Why};

const CANVAS: Canvas = Canvas { w: 1080, h: 1920, fps: 30 };
const WHOLE: Rect = Rect { x: 0.0, y: 0.0, w: 1.0, h: 1.0 };
/// A face wider than this fills the picture: the whole of it is the camera.
const BIG_FACE: f64 = 0.2;

/// The part of `area` (0 to 1 of a `src` picture) that fills a `w`×`h` pane without stretching.
fn cover(src: (u32, u32), area: Rect, w: f64, h: f64) -> Rect {
    let have = f64::from(src.0) * area.w / (f64::from(src.1) * area.h);
    let want = w / h;
    let (cw, ch) = if have > want { (area.w * want / have, area.h) } else { (area.w, area.h * have / want) };
    let r = |v: f64| (v * 100_000.0).round() / 100_000.0;
    let (cw, ch) = (r(cw).clamp(0.02, 1.0), r(ch).clamp(0.02, 1.0));
    let x = r(area.x + (area.w - cw) / 2.0).clamp(0.0, 1.0 - cw);
    let y = r(area.y + (area.h - ch) / 2.0).clamp(0.0, 1.0 - ch);
    Rect { x, y, w: cw, h: ch }
}

/// A preset for a recording of `src` pixels. `area`: where the webcam is in it.
pub fn layout(kind: LayoutKind, src: (u32, u32), area: Option<Rect>) -> Layout {
    let (cw, ch) = (f64::from(CANVAS.w), f64::from(CANVAS.h));
    let cam = area.unwrap_or(WHOLE);
    let dark = Back::Color { color: "#0a0b0d".into() };
    let pane =
        |a: Rect, dst: Rect, radius: f64| Pane { from: PaneFrom::Main, crop: cover(src, a, dst.w, dst.h), dst, radius };
    let all = Rect { x: 0.0, y: 0.0, w: cw, h: ch };
    match kind {
        LayoutKind::Split => {
            let top = (ch * 0.375).round();
            let game = Rect { x: 0.0, y: top, w: cw, h: ch - top };
            let face = Rect { x: 0.0, y: 0.0, w: cw, h: top };
            Layout { kind, back: dark, panes: vec![pane(WHOLE, game, 0.0), pane(cam, face, 0.0)] }
        }
        LayoutKind::Face => Layout { kind, back: dark, panes: vec![pane(cam, all, 0.0)] },
        LayoutKind::Pip => {
            let w = (cw * 0.34).round();
            let (h, margin) = ((w * 1.15).round(), (cw * 0.04).round());
            let dst = Rect { x: cw - w - margin, y: margin, w, h };
            Layout { kind, back: dark, panes: vec![pane(WHOLE, all, 0.0), pane(cam, dst, (cw * 0.025).round())] }
        }
        LayoutKind::Full | LayoutKind::Custom => {
            let scale = (cw / f64::from(src.0)).min(ch / f64::from(src.1));
            let (w, h) = ((f64::from(src.0) * scale).round().max(2.0), (f64::from(src.1) * scale).round().max(2.0));
            let dst = Rect { x: ((cw - w) / 2.0).round(), y: ((ch - h) / 2.0).round(), w, h };
            let radius = if (w, h) == (cw, ch) { 0.0 } else { (cw * 0.022).round() };
            let panes = vec![Pane { from: PaneFrom::Main, crop: WHOLE, dst, radius }];
            Layout { kind: LayoutKind::Full, back: Back::Blur, panes }
        }
    }
}

/// Where the webcam is, from the faces seen in several pictures of the recording (each 0 to 1 of
/// the picture, biggest first). A webcam's face stays put; a face in the game doesn't. None: no
/// camera, or it isn't clear enough to guess.
pub fn cam_area(looks: &[Vec<Rect>], src: (u32, u32)) -> Option<Rect> {
    let near = |a: &Rect, b: &Rect| {
        let off = |p: f64, q: f64| (p - q).abs() < 0.06;
        off(a.x + a.w / 2.0, b.x + b.w / 2.0)
            && off(a.y + a.h / 2.0, b.y + b.h / 2.0)
            && a.w < b.w * 2.0
            && b.w < a.w * 2.0
    };
    let seen = |f: &Rect| looks.iter().filter(|l| l.iter().any(|g| near(f, g))).count();
    let best = looks.iter().flatten().filter(|f| f.w > 0.01 && f.h > 0.01).max_by_key(|f| seen(f))?;
    if looks.len() < 3 || seen(best) * 5 < looks.len() * 3 {
        return None;
    }
    let same: Vec<&Rect> = looks.iter().flatten().filter(|g| near(best, g)).collect();
    let mid = |f: fn(&Rect) -> f64| same.iter().map(|r| f(r)).sum::<f64>() / same.len() as f64;
    let (fw, fx, fy) = (mid(|r| r.w), mid(|r| r.x + r.w / 2.0), mid(|r| r.y + r.h / 2.0));
    if fw >= BIG_FACE {
        return Some(WHOLE);
    }
    // A webcam box is about three and a half faces wide and 16:9, the face a little above its middle.
    // 0.02 is the smallest crop a document takes.
    let w = (fw * 3.4).clamp(0.02, 1.0);
    let h = (w * f64::from(src.0) / f64::from(src.1) * 9.0 / 16.0).clamp(0.02, 1.0);
    let mut x = (fx - w / 2.0).clamp(0.0, 1.0 - w);
    let mut y = (fy - h * 0.45).clamp(0.0, 1.0 - h);
    // Webcams sit against an edge: the last sliver between is theirs too.
    if x < 0.04 {
        x = 0.0;
    } else if x + w > 0.96 {
        x = 1.0 - w;
    }
    if y < 0.04 {
        y = 0.0;
    } else if y + h > 0.96 {
        y = 1.0 - h;
    }
    Some(Rect { x, y, w, h })
}

/// The captions of a new reel, under the picture when it ends near them.
fn captions(layout: &Layout) -> Captions {
    let bottom = layout.panes.iter().map(|p| p.dst.y + p.dst.h).fold(0.0, f64::max);
    let y = if (1200.0..=1400.0).contains(&bottom) { bottom + 106.0 } else { 1300.0 };

    Captions {
        on: true,
        style: TextStyle {
            // The one built-in font with both Latin and Hindi letters.
            font: FontRef { kind: FontKind::Builtin, name: "Mukta".into() },
            size: 130.0,
            colour: "#ffffff".into(),
            outline: 8.0,
            outline_colour: "#0a0b0d".into(),
            shadow: 0.0,
            shadow_colour: "#000000".into(),
            plate: None,
            spacing: 0.0,
            upper: false,
        },
        mode: CaptionMode::Colour,
        active: "#ffa424".into(),
        key: "#33d4ff".into(),
        x: 540.0,
        y,
        max_words: 3,
        words: Vec::new(),
    }
}

/// The reel of one moment of the recording `clip` (`src` pixels, `fps`).
pub fn reel(clip: &str, m: &Moment, src: (u32, u32), fps: f64, area: Option<Rect>) -> NewReel {
    let why: Vec<Why> = m.why.iter().map(|k| Why::from(*k)).collect();
    let kind = match area {
        Some(a) if a == WHOLE => LayoutKind::Face,
        Some(_) => LayoutKind::Split,
        None => LayoutKind::Full,
    };
    let layout = layout(kind, src, area);
    let captions = captions(&layout);
    let part = Segment {
        id: "part_1".into(),
        media: "rec".into(),
        cam: None,
        cam_area: area,
        start: m.start,
        end: m.end,
        speed: 1.0,
        volume: 100.0,
        detached: false,
        layout,
        zooms: Vec::new(),
        colour: None,
        transition: None,
    };
    let doc = ReelDoc {
        v: 1,
        title: why.first().map_or_else(|| "New reel".to_string(), |w| w.label.clone()),
        hashtags: Vec::new(),
        canvas: Canvas { fps: if fps > 45.0 { 60 } else { 30 }, ..CANVAS },
        style: None,
        media: BTreeMap::from([("rec".to_string(), MediaRef { kind: MediaKind::Clip, name: clip.into() })]),
        main: vec![part],
        overlays: Vec::new(),
        texts: Vec::new(),
        captions: Some(captions),
        audio: Vec::new(),
        loudness: true,
        tracks: vec![],
        markers: vec![],
    };
    NewReel { doc, why, score: m.score, source: Some(Source { clip: clip.into(), at: m.start }) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reels::find::WhyKind;

    const HD: (u32, u32) = (1920, 1080);

    fn face(x: f64, y: f64, w: f64) -> Rect {
        Rect { x, y, w, h: w * 16.0 / 9.0 }
    }

    /// A pane must show its part of the picture unstretched.
    fn stretch(p: &Pane, src: (u32, u32)) -> f64 {
        (p.crop.w * f64::from(src.0) / p.dst.w) / (p.crop.h * f64::from(src.1) / p.dst.h)
    }

    #[test]
    fn captions_start_clear_of_the_picture() {
        let full = layout(LayoutKind::Full, HD, None);
        let p = &full.panes[0].dst;
        let c = captions(&full);
        assert!(c.y - c.style.size / 2.0 - c.style.outline > p.y + p.h, "{} on {p:?}", c.y);
        assert_eq!(captions(&layout(LayoutKind::Full, (1080, 1920), None)).y, 1300.0);
        assert_eq!(captions(&layout(LayoutKind::Face, HD, Some(WHOLE))).y, 1300.0);
    }

    #[test]
    fn every_layout_of_every_shape_is_valid_and_unstretched() {
        let corner = Rect { x: 0.75, y: 0.72, w: 0.25, h: 0.28 };
        for src in [HD, (2560, 1440), (1280, 960), (1080, 1920), (3440, 1440), (640, 360)] {
            for area in [None, Some(corner), Some(WHOLE)] {
                for kind in [LayoutKind::Split, LayoutKind::Face, LayoutKind::Pip, LayoutKind::Full] {
                    let m = Moment { start: 5_000, end: 25_000, score: 80, why: vec![WhyKind::Loud] };
                    let mut r = reel("Stream.mkv", &m, src, 60.0, area);
                    r.doc.main[0].layout = layout(kind, src, area);
                    r.doc.validate().unwrap();
                    for p in &r.doc.main[0].layout.panes {
                        assert!((stretch(p, src) - 1.0).abs() < 0.01, "{kind:?} {src:?} {area:?} {p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_split_layout_is_the_one_in_the_shared_fixture() {
        let l = layout(LayoutKind::Split, HD, None);
        assert_eq!(l.panes[0].dst, Rect { x: 0.0, y: 720.0, w: 1080.0, h: 1200.0 });
        assert!((l.panes[0].crop.w - 0.506).abs() < 0.001 && (l.panes[0].crop.x - 0.247).abs() < 0.001);
    }

    #[test]
    fn a_webcam_in_the_corner_fills_its_pane_and_nothing_else_does() {
        let looks: Vec<Vec<Rect>> = (0..8).map(|i| vec![face(0.86 + f64::from(i % 3) * 0.005, 0.8, 0.06)]).collect();
        let a = cam_area(&looks, HD).unwrap();
        assert!((a.x + a.w - 1.0).abs() < 1e-9 && (a.y + a.h - 1.0).abs() < 1e-9 && a.w < 0.3, "{a:?}");
        let r = reel("s.mkv", &Moment { start: 0, end: 20_000, score: 1, why: vec![] }, HD, 30.0, Some(a));
        let cam = &r.doc.main[0].layout.panes[1].crop;
        assert!(cam.x >= a.x - 1e-4 && cam.y >= a.y - 1e-4 && cam.x + cam.w <= 1.0001, "{cam:?} in {a:?}");
        assert_eq!((r.doc.title.as_str(), r.doc.canvas.fps), ("New reel", 30));
    }

    #[test]
    fn faces_that_come_and_go_are_the_game() {
        let moving: Vec<Vec<Rect>> = (0..8).map(|i| vec![face(0.1 * f64::from(i), 0.3, 0.07)]).collect();
        assert_eq!(cam_area(&moving, HD), None);
        assert_eq!(cam_area(&[], HD), None);
        assert_eq!(cam_area(&vec![vec![]; 8], HD), None);
        // The still one is found beside a bigger one that moves.
        let both: Vec<Vec<Rect>> =
            (0..8).map(|i| vec![face(0.05 + 0.09 * f64::from(i), 0.3, 0.15), face(0.02, 0.04, 0.06)]).collect();
        let a = cam_area(&both, HD).unwrap();
        assert!(a.x == 0.0 && a.y == 0.0 && a.w < 0.3, "{a:?}");
        // A camera that fills the picture.
        assert_eq!(cam_area(&vec![vec![face(0.35, 0.2, 0.3)]; 5], HD), Some(WHOLE));
    }

    #[test]
    fn a_very_small_face_still_makes_a_reel_that_can_be() {
        let face = |x: f64, w: f64| vec![Rect { x, y: 0.4, w, h: 0.02 }];
        let looks: Vec<Vec<Rect>> =
            std::iter::once(face(0.4, 0.0101)).chain((0..9).map(|_| face(0.4024, 0.0052))).collect();
        let a = cam_area(&looks, HD);
        let r = reel("s.mkv", &Moment { start: 0, end: 20_000, score: 1, why: vec![] }, HD, 30.0, a);
        r.doc.validate().unwrap();
    }

    #[test]
    fn the_layouts_are_the_editors() {
        #[derive(serde::Deserialize)]
        struct Src {
            w: u32,
            h: u32,
        }
        #[derive(serde::Deserialize)]
        struct Case {
            preset: LayoutKind,
            src: Src,
            area: Option<Rect>,
            layout: Layout,
        }
        // Written by `core/layouts.test.ts` in the dashboard, which checks it too.
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/layouts.json")).unwrap();
        assert_eq!(cases.len(), 48);
        for c in cases {
            let made = layout(c.preset, (c.src.w, c.src.h), c.area);
            assert_eq!(made.back, c.layout.back);
            assert_eq!(made.panes.len(), c.layout.panes.len());
            for (a, b) in made.panes.iter().zip(&c.layout.panes) {
                assert_eq!((a.dst, a.radius), (b.dst, b.radius), "{:?}", c.preset);
                for (x, y) in [(a.crop.x, b.crop.x), (a.crop.y, b.crop.y), (a.crop.w, b.crop.w), (a.crop.h, b.crop.h)] {
                    assert!((x - y).abs() < 2e-5, "{:?} {:?} {:?}", c.preset, a.crop, b.crop);
                }
            }
        }
    }
}
