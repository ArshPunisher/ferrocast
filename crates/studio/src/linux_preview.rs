//! The Studio's preview on Linux. Our engine draws the picture at the view's size and reads it
//! back; the app puts it in a widget over the page (a GTK overlay: it can't be a child window
//! of the webview). This file is what both sides share: the surface the app provides, the
//! slot a picture waits in, and the plain maths (where the box goes, the pixel order, the pace).
//! The widget takes no mouse input: the page under it gets every click and drag.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One picture from the engine, `width`×`height` device pixels, ready for cairo's ARGB32: rows
/// of B, G, R, A bytes with the colours multiplied by their alpha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Frame {
    /// From the engine's RGBA rows, converted in place: done on the engine's preview thread, so
    /// the main thread only shows it.
    pub fn from_rgba(width: u32, height: u32, mut px: Vec<u8>) -> Self {
        rgba_to_cairo(&mut px);
        Self { width, height, bgra: px }
    }
}

/// Where the newest picture waits for the app's widget (the engine's thread puts, the main
/// thread takes). An older one that was never taken is replaced.
#[derive(Debug, Default)]
pub struct FrameSlot(Mutex<Option<Frame>>);

impl FrameSlot {
    pub fn put(&self, frame: Frame) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
    }

    /// The newest picture, once.
    pub fn take(&self) -> Option<Frame> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// What the app gives a preview to show it in. All calls come on the main thread, none may
/// block. Positions are logical points from the page's top left.
pub trait PreviewSurface {
    /// Moves and sizes the widget to this box.
    fn place(&self, x: i32, y: i32, w: i32, h: i32);
    /// Device pixels per point now (the window's scale factor).
    fn scale(&self) -> f64;
    /// Shows or hides it (hidden, it draws nothing).
    fn set_visible(&self, visible: bool);
    /// How much of the picture shows, 0 to 1.
    fn set_opacity(&self, opacity: f64);
    /// Leaves these boxes (x, y, w, h, corner radius; points from its top left) clear, so the
    /// page's menus show over the picture.
    fn set_holes(&self, holes: &[(f64, f64, f64, f64, f64)]);
    /// The colour shown where there is no picture yet (0xAABBGGRR).
    fn set_backdrop(&self, abgr: u32);
    /// Takes it away for good.
    fn close(&self);
}

/// A canvas's place in a picture: x, y, w, h in device pixels.
pub type Area = (f32, f32, f32, f32);

/// Where a preview goes and how big its picture is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    /// The widget's box in whole points: x, y, w, h.
    pub place: (i32, i32, i32, i32),
    /// The picture's size in device pixels.
    pub pixels: (u32, u32),
    /// Where the canvas is in the picture (device pixels) and the size the page's box was for.
    pub area: Option<(Area, (u32, u32))>,
    /// How far the page's box starts left of and above the widget's, in points (the widget is
    /// moved out to whole points).
    pub shift: (f64, f64),
}

/// The widget's box for the page's `rect` (points), snapped outward to whole points as GTK
/// wants, with the picture's size at `scale` device pixels per point. With `canvas` (x, y, w, h
/// in points from the box's top left) the canvas's place in the picture is worked out too.
pub fn layout(rect: crate::Rect, canvas: Option<(f64, f64, f64, f64)>, scale: f64) -> Layout {
    let s = crate::sanitize_scale(scale);
    let fin = |v: f64, d: f64| if v.is_finite() { v } else { d };
    let (x, y) = (fin(rect.x, 0.0), fin(rect.y, 0.0));
    let (w, h) = (fin(rect.w, 1.0).clamp(1.0, 16_384.0), fin(rect.h, 1.0).clamp(1.0, 16_384.0));
    let (x0, y0) = (x.floor().clamp(-32_768.0, 32_767.0), y.floor().clamp(-32_768.0, 32_767.0));
    let (x1, y1) = ((x + w).ceil().max(x0 + 1.0), (y + h).ceil().max(y0 + 1.0));
    let (sw, sh) = ((x1 - x0).min(16_384.0), (y1 - y0).min(16_384.0));
    let snapped = crate::Rect { x: x0, y: y0, w: sw, h: sh, vh: rect.vh };
    let shift = (x - x0, y - y0);
    let area = canvas.map(|c| {
        let moved = (fin(c.0, 0.0) + shift.0, fin(c.1, 0.0) + shift.1, c.2, c.3);
        crate::canvas_area_px(snapped, moved, s)
    });
    let d = crate::device_rect(x0, y0, sw, sh, s);
    Layout { place: (x0 as i32, y0 as i32, sw as i32, sh as i32), pixels: (d.w, d.h), area, shift }
}

/// Turns RGBA rows into what cairo's ARGB32 wants on a little-endian machine: B, G, R, A bytes,
/// colours multiplied by their alpha. In place.
pub fn rgba_to_cairo(px: &mut [u8]) {
    for p in px.as_chunks_mut::<4>().0 {
        let a = u32::from(p[3]);
        let (r, g, b) = (p[0], p[1], p[2]);
        if a == 255 {
            p[0] = b;
            p[2] = r;
        } else {
            let m = |c: u8| ((u32::from(c) * a + 127) / 255) as u8;
            p[0] = m(b);
            p[1] = m(g);
            p[2] = m(r);
        }
    }
}

/// How often the widget redraws at most.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    every: Duration,
    last: Option<Instant>,
}

impl Pace {
    pub fn new(every: Duration) -> Self {
        Self { every, last: None }
    }

    /// Whether a picture may be drawn at `now` (and counts it as drawn if so).
    pub fn due(&mut self, now: Instant) -> bool {
        if self.last.is_some_and(|l| now.saturating_duration_since(l) < self.every) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> crate::Rect {
        crate::Rect { x, y, w, h, vh: 800.0 }
    }

    #[test]
    fn whole_points_are_kept() {
        let l = layout(rect(100.0, 50.0, 640.0, 360.0), None, 1.0);
        assert_eq!(l.place, (100, 50, 640, 360));
        assert_eq!(l.pixels, (640, 360));
        assert_eq!(l.shift, (0.0, 0.0));
        assert!(l.area.is_none());
    }

    #[test]
    fn fractions_snap_outward_and_scale_gives_pixels() {
        let l = layout(rect(10.4, 20.6, 100.2, 50.5), None, 2.0);
        assert_eq!(l.place, (10, 20, 101, 52));
        assert_eq!(l.pixels, (202, 104));
        assert!((l.shift.0 - 0.4).abs() < 1e-9 && (l.shift.1 - 0.6).abs() < 1e-9);
    }

    #[test]
    fn canvas_moves_with_the_snap() {
        let l = layout(rect(10.5, 20.0, 100.0, 50.0), Some((5.0, 5.0, 90.0, 40.0)), 1.0);
        let (c, outer) = l.area.expect("area");
        assert_eq!(outer, l.pixels);
        assert!((c.0 - 6.0).abs() < 0.01, "5.5 points, to a whole pixel: {c:?}");
        assert!((c.1 - 5.0).abs() < 0.01);
    }

    #[test]
    fn nonsense_never_gives_an_empty_box() {
        let l = layout(rect(f64::NAN, f64::INFINITY, -5.0, f64::NAN), None, f64::NAN);
        assert!(l.place.2 >= 1 && l.place.3 >= 1);
        assert!(l.pixels.0 >= 1 && l.pixels.1 >= 1);
    }

    #[test]
    fn opaque_rgba_becomes_bgra() {
        let mut px = [1, 2, 3, 255, 10, 20, 30, 255];
        rgba_to_cairo(&mut px);
        assert_eq!(px, [3, 2, 1, 255, 30, 20, 10, 255]);
    }

    #[test]
    fn see_through_pixels_are_multiplied() {
        let mut px = [200, 100, 50, 128, 255, 255, 255, 0];
        rgba_to_cairo(&mut px);
        assert_eq!(px, [25, 50, 100, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn a_frame_is_made_cairo_ready() {
        let f = Frame::from_rgba(1, 1, vec![200, 100, 50, 128]);
        assert_eq!(f.bgra, [25, 50, 100, 128]);
    }

    #[test]
    fn slot_keeps_only_the_newest() {
        let slot = FrameSlot::default();
        assert!(slot.take().is_none());
        slot.put(Frame { width: 1, height: 1, bgra: vec![1, 1, 1, 255] });
        slot.put(Frame { width: 2, height: 1, bgra: vec![2; 8] });
        assert_eq!(slot.take().map(|f| f.width), Some(2));
        assert!(slot.take().is_none());
    }

    #[test]
    fn pace_holds_back_early_draws() {
        let mut p = Pace::new(Duration::from_millis(30));
        let t = Instant::now();
        assert!(p.due(t));
        assert!(!p.due(t + Duration::from_millis(10)));
        assert!(p.due(t + Duration::from_millis(31)));
        assert!(!p.due(t + Duration::from_millis(40)));
    }
}
