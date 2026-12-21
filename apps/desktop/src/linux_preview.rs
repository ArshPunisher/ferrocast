//! The Studio's preview on Linux: a GTK widget laid over the page. Our engine draws the picture
//! and reads it back (`ferrocast_studio::linux_preview`); this puts it on screen.
//!
//! The window's one child (the box holding the webview) is moved once into a `gtk::Overlay`,
//! and the preview is a window-less drawing area on top of it, placed with margins at the box
//! the page asks for. A widget with no window of its own gets no mouse or key events, and the
//! overlay is told to let events through, so the page keeps every click and drag. Where the
//! page's menus lie over the picture, holes are cut out of what the widget draws.
//!
//! Everything here runs on the main thread (GTK's rule).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferrocast_studio::linux_preview::{Frame, FrameSlot, Pace, PreviewSurface, rgba_to_cairo};
use gtk::cairo;
use gtk::glib;
use gtk::prelude::*;

/// The overlay's name, to find it again for the second preview (the vertical picture's).
const OVERLAY_NAME: &str = "ferrocast-preview-overlay";
/// How often the widget looks for a new picture.
const POLL: Duration = Duration::from_millis(16);
/// The most often it redraws.
const REDRAW: Duration = Duration::from_millis(25);

/// A hole: x, y, w, h, corner radius (points from the widget's top left).
type Hole = (f64, f64, f64, f64, f64);

/// What the widget draws.
#[derive(Default)]
struct Drawn {
    /// The newest picture and its scale (device pixels per point).
    picture: Option<(cairo::ImageSurface, f64)>,
    /// The colour shown before there is a picture (r, g, b).
    backdrop: [f64; 3],
    holes: Vec<Hole>,
    /// The box the page asked for (points), and how much of its top left is off the window
    /// (the widget can't have a negative margin).
    full: (i32, i32),
    cut: (i32, i32),
}

/// A preview's widget in the window's overlay.
struct Surface {
    overlay: gtk::Overlay,
    area: gtk::DrawingArea,
    drawn: Rc<RefCell<Drawn>>,
    poll: Cell<Option<glib::SourceId>>,
    closed: Cell<bool>,
}

/// Makes a preview widget in `window`'s overlay (made first if the window has none), its pictures
/// coming from `slot`. Main thread only.
pub fn attach(window: &tauri::WebviewWindow, slot: Arc<FrameSlot>) -> Result<Box<dyn PreviewSurface>, String> {
    if !gtk::is_initialized_main_thread() {
        return Err("the preview can only be made on the main thread".into());
    }
    let overlay = overlay_of(window)?;
    let area = gtk::DrawingArea::new();
    area.set_has_window(false);
    area.set_can_focus(false);
    area.set_halign(gtk::Align::Start);
    area.set_valign(gtk::Align::Start);
    area.set_widget_name("ferrocast-preview");
    let drawn = Rc::new(RefCell::new(Drawn::default()));
    {
        let drawn = drawn.clone();
        area.connect_draw(move |a, cr| {
            paint(a, cr, &drawn.borrow());
            glib::Propagation::Proceed
        });
    }
    overlay.add_overlay(&area);
    overlay.set_overlay_pass_through(&area, true);
    let surface = Surface { overlay, area, drawn, poll: Cell::new(None), closed: Cell::new(false) };
    surface.start_polling(slot);
    Ok(Box::new(surface))
}

/// The window's overlay: the one made before, or a new one holding what the window held.
fn overlay_of(window: &tauri::WebviewWindow) -> Result<gtk::Overlay, String> {
    let win = window.gtk_window().map_err(|e| format!("the window has no GTK window ({e})"))?;
    if let Some(child) = win.child()
        && let Ok(overlay) = child.clone().downcast::<gtk::Overlay>()
        && overlay.widget_name() == OVERLAY_NAME
    {
        return Ok(overlay);
    }
    let held = win.child().ok_or("the window has nothing in it yet")?;
    let overlay = gtk::Overlay::new();
    overlay.set_widget_name(OVERLAY_NAME);
    // Held across the move so it is never without an owner.
    win.remove(&held);
    overlay.add(&held);
    win.add(&overlay);
    overlay.show();
    Ok(overlay)
}

impl Surface {
    fn start_polling(&self, slot: Arc<FrameSlot>) {
        let area = self.area.downgrade();
        let drawn = self.drawn.clone();
        let mut pace = Pace::new(REDRAW);
        let id = glib::timeout_add_local(POLL, move || {
            let Some(area) = area.upgrade() else { return glib::ControlFlow::Break };
            if area.is_visible() && pace.due(Instant::now()) {
                // Only the newest is kept; a picture that arrives while hidden is dropped here.
                if let Some(f) = slot.take()
                    && let Some(s) = to_surface(f, f64::from(area.scale_factor()))
                {
                    drawn.borrow_mut().picture = Some(s);
                    area.queue_draw();
                }
            }
            glib::ControlFlow::Continue
        });
        self.poll.set(Some(id));
    }
}

/// A picture as a cairo surface, whose device scale makes it `width / scale` points wide.
fn to_surface(frame: Frame, scale: f64) -> Option<(cairo::ImageSurface, f64)> {
    let Frame { width, height, mut rgba } = frame;
    let (w, h) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
    let stride = cairo::Format::ARgb32.stride_for_width(width).ok()?;
    if usize::try_from(stride).ok()? != width as usize * 4 || rgba.len() != width as usize * height as usize * 4 {
        return None;
    }
    rgba_to_cairo(&mut rgba);
    let s = cairo::ImageSurface::create_for_data(rgba, cairo::Format::ARgb32, w, h, stride).ok()?;
    // Its pixels are device pixels: at 2x, a 1000-pixel picture is 500 points wide (left at 1x,
    // only its top left quarter was drawn; Codex's review).
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    s.set_device_scale(scale, scale);
    Some((s, scale))
}

/// Draws the picture (or the backdrop) scaled to the widget, with the holes cleared.
fn paint(area: &gtk::DrawingArea, cr: &cairo::Context, d: &Drawn) {
    let alloc = area.allocation();
    draw(cr, (f64::from(alloc.width()), f64::from(alloc.height())), d);
}

/// [`paint`] for a widget `size` points big.
fn draw(cr: &cairo::Context, (w, h): (f64, f64), d: &Drawn) {
    if w < 1.0 || h < 1.0 {
        return;
    }
    let (full_w, full_h) = (f64::from(d.full.0.max(1)), f64::from(d.full.1.max(1)));
    let result = (|| -> Result<(), cairo::Error> {
        let holes = !d.holes.is_empty();
        if holes {
            cr.push_group();
        }
        cr.save()?;
        // The part cut off at the window's top left is not drawn; the rest keeps its place.
        cr.translate(-f64::from(d.cut.0), -f64::from(d.cut.1));
        match &d.picture {
            Some((s, scale)) => {
                let (pw, ph) = (f64::from(s.width()) / scale, f64::from(s.height()) / scale);
                cr.scale(full_w / pw.max(1.0), full_h / ph.max(1.0));
                cr.set_source_surface(s, 0.0, 0.0)?;
                cr.source().set_filter(cairo::Filter::Bilinear);
                cr.paint()?;
            }
            None => {
                cr.set_source_rgb(d.backdrop[0], d.backdrop[1], d.backdrop[2]);
                cr.rectangle(0.0, 0.0, full_w, full_h);
                cr.fill()?;
            }
        }
        cr.restore()?;
        if holes {
            cr.set_operator(cairo::Operator::Clear);
            for &(x, y, hw, hh, r) in &d.holes {
                rounded(cr, x - f64::from(d.cut.0), y - f64::from(d.cut.1), hw, hh, r);
                cr.fill()?;
            }
            cr.set_operator(cairo::Operator::Over);
            cr.pop_group_to_source()?;
            cr.paint()?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        tracing::warn!("the preview couldn't be drawn: {e}");
    }
}

/// A rounded box as the current path.
fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.clamp(0.0, w.min(h) / 2.0);
    let q = std::f64::consts::FRAC_PI_2;
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -q, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, q);
    cr.arc(x + r, y + h - r, r, q, 2.0 * q);
    cr.arc(x + r, y + r, r, 2.0 * q, 3.0 * q);
    cr.close_path();
}

impl PreviewSurface for Surface {
    fn place(&self, x: i32, y: i32, w: i32, h: i32) {
        let (cut_x, cut_y) = ((-x).max(0), (-y).max(0));
        {
            let mut d = self.drawn.borrow_mut();
            d.full = (w, h);
            d.cut = (cut_x, cut_y);
        }
        self.area.set_margin_start(x.max(0));
        self.area.set_margin_top(y.max(0));
        self.area.set_size_request((w - cut_x).max(1), (h - cut_y).max(1));
        self.area.queue_draw();
    }

    fn scale(&self) -> f64 {
        f64::from(self.area.scale_factor().max(1))
    }

    fn set_visible(&self, visible: bool) {
        if visible {
            self.area.show();
        } else {
            self.area.hide();
        }
    }

    fn set_opacity(&self, opacity: f64) {
        if opacity <= 0.001 {
            self.area.hide();
        } else {
            self.area.set_opacity(opacity.min(1.0));
            self.area.show();
        }
    }

    fn set_holes(&self, holes: &[Hole]) {
        self.drawn.borrow_mut().holes = holes.to_vec();
        self.area.queue_draw();
    }

    fn set_backdrop(&self, abgr: u32) {
        let c = |shift: u32| f64::from((abgr >> shift) & 0xff) / 255.0;
        self.drawn.borrow_mut().backdrop = [c(0), c(8), c(16)];
        self.area.queue_draw();
    }

    fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        if let Some(id) = self.poll.take() {
            id.remove();
        }
        self.overlay.remove(&self.area);
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One device pixel of `surface` (BGRA in memory) as (r, g, b).
    fn pixel(surface: &mut cairo::ImageSurface, x: usize, y: usize) -> (u8, u8, u8) {
        surface.flush();
        let stride = usize::try_from(surface.stride()).unwrap_or_default();
        let data = surface.data().unwrap_or_else(|e| panic!("{e}"));
        let p = &data[y * stride + x * 4..][..4];
        (p[2], p[1], p[0])
    }

    #[test]
    fn a_2x_picture_is_drawn_whole() {
        // A 4x2 picture at 2x: red on the left half, blue on the right half.
        let mut rgba = Vec::new();
        for _ in 0..2 {
            for x in 0..4 {
                rgba.extend(if x < 2 { [255, 0, 0, 255] } else { [0, 0, 255, 255] });
            }
        }
        let picture = to_surface(Frame { width: 4, height: 2, rgba }, 2.0).unwrap_or_else(|| panic!("no surface"));
        let d = Drawn { picture: Some(picture), full: (2, 1), ..Drawn::default() };
        // The widget as GTK gives it on a 2x screen: 2x1 points, 4x2 device pixels.
        let mut out = cairo::ImageSurface::create(cairo::Format::ARgb32, 4, 2).unwrap_or_else(|e| panic!("{e}"));
        out.set_device_scale(2.0, 2.0);
        {
            let cr = cairo::Context::new(&out).unwrap_or_else(|e| panic!("{e}"));
            draw(&cr, (2.0, 1.0), &d);
        }
        assert_eq!(pixel(&mut out, 0, 0), (255, 0, 0), "top left");
        assert_eq!(pixel(&mut out, 0, 1), (255, 0, 0), "bottom left");
        assert_eq!(pixel(&mut out, 3, 0), (0, 0, 255), "top right: the right half is there too");
        assert_eq!(pixel(&mut out, 3, 1), (0, 0, 255), "bottom right");
    }
}
