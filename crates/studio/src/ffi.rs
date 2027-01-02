//! The windows and system pieces the Studio draws and listens through (our engine does the
//! picture and sound): the preview's view and projector windows, web pages, live captions,
//! faces, and the person mask. Native calls (AppKit, WebKit, Speech, Vision, Win32): every
//! unsafe block says why it is sound.
#![allow(unsafe_code)]

/// The colours of sources' outlines, picked by item id (`id % 8`); the page's list shows the
/// same: orange, sky, lime, pink, amber, violet, teal, blue.
#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub const FRAME_COLORS: [(f32, f32, f32); 8] = [
    (1.0, 0.353, 0.122),
    (0.2, 0.831, 1.0),
    (0.639, 0.902, 0.208),
    (0.957, 0.447, 0.714),
    (0.98, 0.8, 0.082),
    (0.655, 0.545, 0.98),
    (0.176, 0.831, 0.749),
    (0.376, 0.647, 0.98),
];

/// Live captions with Apple's Speech recognizer (plan item 7).
#[cfg(target_os = "macos")]
pub(crate) mod speech;

/// NDI in and out, through NDI's own library when it's installed.
pub(crate) mod ndi;

/// A sound's audio for any listener (Whisper captions).
pub(crate) mod tap;

/// Faces in a picture with Apple's Vision (plan item 8, smart vertical).
#[cfg(target_os = "macos")]
pub(crate) mod vision;

/// Auto-frame ("Center Stage") background face-tracking worker.
pub(crate) mod auto_frame;

/// Robust Video Matting through tract: the person mask where Vision isn't (Remove background on
/// Windows).
#[cfg(any(windows, feature = "onnx-matte"))]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod matte;

/// The Studio's picture in the app's window on Windows (the macOS one is `mac::ChildView`).
#[cfg(windows)]
pub(crate) mod win;
#[cfg(windows)]
pub(crate) use win::projector as projector_window;

/// Web pages as sources (macOS, WebKit).
#[cfg(target_os = "macos")]
pub(crate) mod web;

/// Web pages as sources where WebKit isn't (Windows): a hidden Edge or Chrome.
#[cfg(any(windows, test))]
pub(crate) mod headless;
#[cfg(windows)]
pub(crate) use headless as web;

#[cfg(target_os = "macos")]
pub(crate) mod mac {
    use std::ffi::c_void;
    use std::rc::Rc;

    use objc2::encode::{Encoding, RefEncode};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSAutoresizingMaskOptions, NSResponder, NSView, NSWindow, NSWindowDidChangeBackingPropertiesNotification,
        NSWindowDidChangeOcclusionStateNotification, NSWindowDidDeminiaturizeNotification,
        NSWindowDidEndLiveResizeNotification, NSWindowDidEnterFullScreenNotification,
        NSWindowDidExitFullScreenNotification, NSWindowDidMiniaturizeNotification, NSWindowOcclusionState,
        NSWindowWillCloseNotification, NSWindowWillEnterFullScreenNotification, NSWindowWillExitFullScreenNotification,
        NSWindowWillMiniaturizeNotification, NSWindowWillStartLiveResizeNotification,
    };
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSObject, NSPoint, NSRect, NSSize};

    /// CoreGraphics' path (`CGPathRef`), only passed along.
    #[repr(C)]
    struct CGPath {
        _opaque: [u8; 0],
    }

    // SAFETY: CGPathRef is `struct CGPath *`, which the Objective-C runtime encodes as below.
    unsafe impl RefEncode for CGPath {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGPath", &[]));
    }

    /// CoreGraphics' colour (`CGColorRef`), only passed along.
    #[repr(C)]
    struct CGColor {
        _opaque: [u8; 0],
    }

    // SAFETY: CGColorRef is `struct CGColor *`, encoded by the runtime as below.
    unsafe impl RefEncode for CGColor {
        const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGColor", &[]));
    }

    // Linked for CALayer (the mask layer is made by name).
    #[link(name = "QuartzCore", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPathCreateWithRoundedRect(rect: NSRect, rx: f64, ry: f64, m: *const c_void) -> *mut CGPath;
        fn CGPathRelease(path: *mut CGPath);
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            info: u32,
        ) -> *mut c_void;
        fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *mut c_void;
        fn CGContextRelease(ctx: *mut c_void);
        fn CGContextSetRGBFillColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
        fn CGContextFillRect(ctx: *mut c_void, rect: NSRect);
        fn CGContextSetBlendMode(ctx: *mut c_void, mode: i32);
        fn CGContextAddPath(ctx: *mut c_void, path: *const CGPath);
        fn CGContextFillPath(ctx: *mut c_void);
        fn CGImageRelease(image: *mut c_void);
        fn CGColorCreateSRGB(r: f64, g: f64, b: f64, a: f64) -> *mut CGColor;
        fn CGColorRelease(color: *mut CGColor);
    }

    /// What a view tells of its new size (device pixels).
    pub type Resized = Box<dyn Fn(u32, u32)>;

    /// The view's own state (the picture itself is drawn by our engine's preview thread).
    #[derive(Default)]
    pub struct PassIvars {
        /// Told the view's new size in device pixels whenever it changes (the engine draws at it).
        resized: std::cell::RefCell<Option<Resized>>,
        /// The page's cursor over the picture (an `NSCursor`), kept as this view's cursor area
        /// so AppKit shows it again whenever it redoes the window's cursor areas.
        cursor: std::cell::RefCell<Option<Retained<AnyObject>>>,
        /// The box the page asked for, in the parent's coordinates: the view is that box
        /// rounded out to whole device pixels, and the page's holes are measured from the box.
        wanted: std::cell::Cell<Option<NSRect>>,
        /// How far the view reaches past `wanted` on each side, from when it was placed: the
        /// rounding only, never the distance the view has moved since.
        overhang: std::cell::Cell<crate::Overhang>,
        /// Cached 1x hole mask key (`None` = uninitialized, `Some(None)` = nil mask, `Some(Some(k))` = built).
        mask_key: std::cell::RefCell<Option<Option<crate::HoleMaskKey>>>,
    }

    impl std::fmt::Debug for PassIvars {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PassIvars").finish_non_exhaustive()
        }
    }

    define_class!(
        // SAFETY: NSView allows subclassing; PassView's ivars are plain Cells (no Drop needed).
        #[unsafe(super(NSView, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FerrocastPreviewView"]
        #[ivars = PassIvars]
        struct PassView;

        impl PassView {
            /// A new size from anywhere (AppKit or the page): the engine queues it lock-free.
            #[unsafe(method(setFrameSize:))]
            fn set_frame_size(&self, size: NSSize) {
                // SAFETY: NSView's own setFrameSize: on this view, with the size given.
                let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
                let px = self.convertSizeToBacking(size);
                if let Some(f) = self.ivars().resized.borrow().as_ref() {
                    f(px.width.round().max(1.0) as u32, px.height.round().max(1.0) as u32);
                }
            }

            /// Re-queues backing pixel dimensions when the view moves between 1x/2x monitors.
            #[unsafe(method(viewDidChangeBackingProperties))]
            fn view_did_change_backing_properties(&self) {
                // SAFETY: NSView's own viewDidChangeBackingProperties on the main thread.
                let _: () = unsafe { msg_send![super(self), viewDidChangeBackingProperties] };
                let px = self.convertSizeToBacking(self.bounds().size);
                if let Some(f) = self.ivars().resized.borrow().as_ref() {
                    f(px.width.round().max(1.0) as u32, px.height.round().max(1.0) as u32);
                }
            }

            /// Clicks go through to the page under it, which handles picking, moving and
            /// resizing sources (the picture is drawn here, the page only listens).
            #[unsafe(method(hitTest:))]
            fn hit_test(&self, _point: NSPoint) -> *mut NSView {
                std::ptr::null_mut()
            }

            /// The page's cursor over the whole view. Clicks go through it, but the cursor
            /// doesn't: AppKit redoes the window's cursor areas whenever a view in it changes
            /// (this one resized, a menu's hole cut), and with none here it put the arrow back,
            /// which WebKit doesn't undo until the page's cursor changes (owner, 12 Nov: a
            /// resize cursor on a handle stayed an arrow).
            #[unsafe(method(resetCursorRects))]
            fn reset_cursor_rects(&self) {
                if let Some(c) = self.ivars().cursor.borrow().as_ref() {
                    let b = self.bounds();
                    // SAFETY: NSView's addCursorRect:cursor: on this view, from inside its own
                    // resetCursorRects (where AppKit wants it), with an NSCursor we hold.
                    let _: () = unsafe { msg_send![self, addCursorRect: b, cursor: &**c] };
                }
            }
        }
    );

    /// A child view of the window's content, in top-left coordinates like the web page.
    pub struct ChildView {
        view: Retained<NSView>,
        pass: Retained<PassView>,
    }

    impl std::fmt::Debug for ChildView {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ChildView").field("view", &self.view).finish_non_exhaustive()
        }
    }

    /// Where the web page sits inside `parent`: the largest view in it (the webview; a preview
    /// is always smaller). The page can start below the window's title bar, so its box, not
    /// the parent's, is what page coordinates count from (2.1: the preview sat a title bar
    /// too high and covered the buttons above it).
    fn page(parent: &NSView, except: Option<&NSView>) -> NSRect {
        let mut best = parent.bounds();
        let mut area = 0.0;
        for v in parent.subviews().iter() {
            if except.is_some_and(|e| std::ptr::eq(e, &*v)) {
                continue;
            }
            let f = v.frame();
            let a = f.size.width * f.size.height;
            if a > area {
                area = a;
                best = f;
            }
        }
        best
    }

    /// The box the page asked for, in `parent`'s coordinates.
    fn wanted(parent: &NSView, except: Option<&NSView>, x: f64, y: f64, w: f64, h: f64, vh: f64) -> NSRect {
        let p = page(parent, except);
        // The page's visible top: `vh` up from the webview's bottom (it can be lower than the
        // webview's top when the page draws under the title bar).
        let vh = if vh > 0.0 && vh <= p.size.height { vh } else { p.size.height };
        let hh = h.max(1.0);
        // AppKit counts from the bottom unless the view is flipped; the page counts from the top.
        let top = if parent.isFlipped() { p.origin.y + (p.size.height - vh) + y } else { p.origin.y + vh - y - hh };
        NSRect::new(NSPoint::new(p.origin.x + x, top), NSSize::new(w.max(1.0), hh))
    }

    /// `r` on whole device pixels, covering it: a frame on a half pixel (the page's boxes
    /// often are) left a row of the GL surface undrawn, a black line along the stage.
    fn snapped(parent: &NSView, r: NSRect) -> NSRect {
        let s = parent.window().map(|w| w.backingScaleFactor()).filter(|s| *s > 0.0).unwrap_or(1.0);
        let (x, y, w, h) = crate::snap_out((r.origin.x, r.origin.y, r.size.width, r.size.height), s);
        NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
    }

    /// How far `view` reaches past the box `want` asked for, as placed (see `crate::overhang_of`).
    fn overhang(parent: &NSView, want: NSRect, view: NSRect) -> crate::Overhang {
        let t = |r: NSRect| (r.origin.x, r.origin.y, r.size.width, r.size.height);
        crate::overhang_of(t(want), t(view), parent.isFlipped())
    }

    /// Runs `f` inside a `CATransaction` with implicit CoreAnimation actions disabled so
    /// preview, program, and vertical updates commit atomically in one compositor frame.
    pub fn batch_update<T>(f: impl FnOnce() -> T) -> T {
        if MainThreadMarker::new().is_none() {
            return f();
        }
        struct TxGuard(Option<&'static AnyClass>);
        impl Drop for TxGuard {
            fn drop(&mut self) {
                if let Some(cls) = self.0 {
                    // SAFETY: balances `[CATransaction begin]` on the main thread.
                    let _: () = unsafe { msg_send![cls, commit] };
                }
            }
        }
        let cls = AnyClass::get(c"CATransaction");
        if let Some(c) = cls {
            // SAFETY: CoreAnimation transaction calls on the main thread, paired by `TxGuard`.
            unsafe {
                let _: () = msg_send![c, begin];
                let _: () = msg_send![c, setDisableActions: Bool::YES];
            }
        }
        let _guard = TxGuard(cls);
        f()
    }

    define_class!(
        // SAFETY: NSObject has no subclassing constraints; WindowObserver is main-thread-only.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FerrocastWindowObserver"]
        #[ivars = Rc<crate::WindowWatchHooks>]
        struct WindowObserver;

        impl WindowObserver {
            #[unsafe(method(willStartLiveResize:))]
            fn will_start_live_resize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_live_resize)(true);
            }

            #[unsafe(method(didEndLiveResize:))]
            fn did_end_live_resize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_live_resize)(false);
            }

            #[unsafe(method(willEnterFullScreen:))]
            fn will_enter_full_screen(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_fullscreen)(true);
            }

            #[unsafe(method(didEnterFullScreen:))]
            fn did_enter_full_screen(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_fullscreen)(false);
            }

            #[unsafe(method(willExitFullScreen:))]
            fn will_exit_full_screen(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_fullscreen)(true);
            }

            #[unsafe(method(didExitFullScreen:))]
            fn did_exit_full_screen(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_fullscreen)(false);
            }

            #[unsafe(method(willClose:))]
            fn will_close(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_window_reset)();
            }

            #[unsafe(method(willMiniaturize:))]
            fn will_miniaturize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_window_reset)();
            }

            #[unsafe(method(didDeminiaturize:))]
            fn did_deminiaturize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.on_window_reset)();
            }

            /// The window was minimised or brought back, or something covered it or uncovered it,
            /// or it moved to another desktop: say whether anything of it can be seen.
            #[unsafe(method(visibilityChanged:))]
            fn visibility_changed(&self, note: &NSNotification) {
                if let Some(obj) = note.object() {
                    // SAFETY: `object` is the NSWindow registered with `addObserver_selector_name_object`.
                    let window: &NSWindow = unsafe { &*(Retained::as_ptr(&obj) as *const NSWindow) };
                    let visible = !window.isMiniaturized()
                        && window.occlusionState().contains(NSWindowOcclusionState::Visible);
                    let hooks = Rc::clone(self.ivars());
                    (hooks.on_visible)(visible);
                }
            }

            #[unsafe(method(didChangeBackingProperties:))]
            fn did_change_backing_properties(&self, note: &NSNotification) {
                if let Some(obj) = note.object() {
                    // SAFETY: `object` is the NSWindow registered with `addObserver_selector_name_object`.
                    let scale: f64 = unsafe { msg_send![&*obj, backingScaleFactor] };
                    if scale.is_finite() && scale > 0.0 {
                        let hooks = Rc::clone(self.ivars());
                        (hooks.on_scale_changed)(scale);
                    }
                }
            }
        }
    );

    pub struct WindowWatch {
        observer: Retained<WindowObserver>,
    }

    impl std::fmt::Debug for WindowWatch {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("WindowWatch").finish_non_exhaustive()
        }
    }

    impl Drop for WindowWatch {
        fn drop(&mut self) {
            // SAFETY: unregisters our live observer before `WindowObserver` deallocates.
            unsafe {
                NSNotificationCenter::defaultCenter().removeObserver(&self.observer);
            }
        }
    }

    /// Returns whether the AppKit window owning `ns_view` is actively in a live resize drag.
    pub fn window_in_live_resize(ns_view: *mut c_void) -> bool {
        if MainThreadMarker::new().is_none() || ns_view.is_null() {
            return false;
        }
        // SAFETY: `ns_view` is a live NSView handed out by Tao/Tauri on the main thread.
        let view: &NSView = unsafe { &*(ns_view as *const NSView) };
        view.window().is_some_and(|w| w.inLiveResize())
    }

    /// Observes live-resize, fullscreen, close/minimize, and backing-scale notifications for the window owning `ns_view`.
    pub fn watch_window(ns_view: *mut c_void, hooks: crate::WindowWatchHooks) -> Option<WindowWatch> {
        let mtm = MainThreadMarker::new()?;
        if ns_view.is_null() {
            return None;
        }
        // SAFETY: `ns_view` is a live NSView handed out by Tao/Tauri on the main thread.
        let view: &NSView = unsafe { &*(ns_view as *const NSView) };
        let window = view.window()?;
        let alloc = WindowObserver::alloc(mtm).set_ivars(Rc::new(hooks));
        // SAFETY: NSObject's designated initializer on a freshly allocated WindowObserver.
        let observer: Retained<WindowObserver> = unsafe { msg_send![super(alloc), init] };
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: `observer` stays alive in `WindowWatch` until `Drop` removes it from `center`.
        unsafe {
            for (name, selector) in [
                (NSWindowWillStartLiveResizeNotification, sel!(willStartLiveResize:)),
                (NSWindowDidEndLiveResizeNotification, sel!(didEndLiveResize:)),
                (NSWindowWillEnterFullScreenNotification, sel!(willEnterFullScreen:)),
                (NSWindowDidEnterFullScreenNotification, sel!(didEnterFullScreen:)),
                (NSWindowWillExitFullScreenNotification, sel!(willExitFullScreen:)),
                (NSWindowDidExitFullScreenNotification, sel!(didExitFullScreen:)),
                (NSWindowWillCloseNotification, sel!(willClose:)),
                (NSWindowWillMiniaturizeNotification, sel!(willMiniaturize:)),
                (NSWindowDidDeminiaturizeNotification, sel!(didDeminiaturize:)),
                (NSWindowDidChangeBackingPropertiesNotification, sel!(didChangeBackingProperties:)),
                (NSWindowDidChangeOcclusionStateNotification, sel!(visibilityChanged:)),
                (NSWindowDidMiniaturizeNotification, sel!(visibilityChanged:)),
                (NSWindowDidDeminiaturizeNotification, sel!(visibilityChanged:)),
            ] {
                center.addObserver_selector_name_object(&observer, selector, Some(name), Some(&window));
            }
        }
        Some(WindowWatch { observer })
    }

    /// The Mac cursor for a CSS one, from AppKit's public cursors: macOS 15's frame-resize
    /// arrows (what the system shows on window edges) for the resize ones, the older
    /// left-right and up-down ones before that; `move` the open hand, as OBS shows on a Mac
    /// (AppKit has no public move cursor and its private one throws now). None for "default"
    /// and the rest: the arrow AppKit shows anyway, or whatever the page shows.
    fn ns_cursor(css: &str) -> Option<Retained<AnyObject>> {
        // NSCursorFrameResizePosition: top 1, top left 3, right 8, top right 9; directions:
        // both ways (NSCursorFrameResizeDirectionsAll) 3.
        let (position, older): (usize, Option<&std::ffi::CStr>) = match css {
            "pointer" => return class_cursor(c"pointingHandCursor"),
            "move" | "all-scroll" => return class_cursor(c"openHandCursor"),
            "crosshair" => return class_cursor(c"crosshairCursor"),
            "ew-resize" | "col-resize" => (8, Some(c"resizeLeftRightCursor")),
            "ns-resize" | "row-resize" => (1, Some(c"resizeUpDownCursor")),
            "nwse-resize" => (3, None),
            "nesw-resize" => (9, None),
            _ => return None,
        };
        let class = AnyClass::get(c"NSCursor")?;
        let sel = objc2::sel!(frameResizeCursorFromPosition:inDirections:);
        // SAFETY: NSObject's +respondsToSelector: on the NSCursor class.
        let has: bool = unsafe { msg_send![class, respondsToSelector: sel] };
        if has {
            // SAFETY: macOS 15's +[NSCursor frameResizeCursorFromPosition:inDirections:]
            // (checked above) with its two NSUInteger enums; it returns an NSCursor.
            let c: Option<Retained<AnyObject>> =
                unsafe { msg_send![class, frameResizeCursorFromPosition: position, inDirections: 3usize] };
            if c.is_some() {
                return c;
            }
        }
        older.and_then(class_cursor)
    }

    /// One of NSCursor's public class cursors by its method's name, if this macOS has it.
    fn class_cursor(name: &std::ffi::CStr) -> Option<Retained<AnyObject>> {
        let class = AnyClass::get(c"NSCursor")?;
        let sel = objc2::runtime::Sel::register(name);
        // SAFETY: NSObject's +respondsToSelector: on the NSCursor class.
        let has: bool = unsafe { msg_send![class, respondsToSelector: sel] };
        if !has {
            return None;
        }
        // SAFETY: a public NSCursor class method taking nothing and returning an NSCursor.
        unsafe { msg_send![class, performSelector: sel] }
    }

    #[cfg(test)]
    mod cursor_tests {
        #[test]
        fn the_page_cursors_have_mac_ones() {
            // AppKit's cursors want the main thread, which tests aren't on: only what needs no
            // cursor is checked here (the cursors themselves were checked on a main thread).
            assert!(super::ns_cursor("default").is_none());
            assert!(super::ns_cursor("").is_none());
        }
    }

    /// Adds a view over `parent` (an `NSView *` the window toolkit handed out) at the rectangle.
    /// None off the main thread (AppKit allows views only there).
    pub fn child_view(parent: *mut c_void, x: f64, y: f64, w: f64, h: f64, vh: f64) -> Option<ChildView> {
        let mtm = MainThreadMarker::new()?;
        if parent.is_null() {
            return None;
        }
        // SAFETY: `parent` is the live NSView from the window toolkit's raw handle (Tauri/tao),
        // used on the main thread while that window exists.
        let parent: &NSView = unsafe { &*(parent as *const NSView) };
        let pass = PassView::alloc(mtm).set_ivars(PassIvars::default());
        let box_asked = wanted(parent, None, x, y, w, h, vh);
        let frame = snapped(parent, box_asked);
        // SAFETY: NSView's designated initialiser on a freshly allocated PassView.
        let pass: Retained<PassView> = unsafe { msg_send![super(pass), initWithFrame: frame] };
        pass.ivars().wanted.set(Some(box_asked));
        pass.ivars().overhang.set(overhang(parent, box_asked, frame));
        let view: Retained<NSView> = Retained::into_super(pass.clone());
        view.setWantsLayer(true);
        // Kept the same distance from the top when the window's height changes: unflipped,
        // AppKit would keep it from the bottom and slide it over the page above (2.1 test).
        if !parent.isFlipped() {
            view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        }
        parent.addSubview(&view);
        Some(ChildView { view, pass })
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    /// macOS lets this app record the screen (as it was when the app started: macOS applies a
    /// change only after a restart).
    pub fn screen_access() -> bool {
        // SAFETY: a plain CoreGraphics query with no arguments, callable from any thread.
        unsafe { CGPreflightScreenCaptureAccess() }
    }

    /// Asks for screen recording: macOS shows its prompt (once) and lists the app in System
    /// Settings. True if it's already allowed.
    pub fn request_screen_access() -> bool {
        // SAFETY: as above; it only shows the system's prompt.
        unsafe { CGRequestScreenCaptureAccess() }
    }

    impl ChildView {
        pub fn ptr(&self) -> *mut c_void {
            Retained::as_ptr(&self.view) as *mut c_void
        }

        /// Its size in device pixels (what libobs draws into). None off the main thread.
        pub fn pixels(&self) -> Option<(u32, u32)> {
            MainThreadMarker::new()?;
            let f = self.view.frame();
            let s = self.view.window().map(|w| w.backingScaleFactor()).unwrap_or(1.0);
            let px = |v: f64| (v * s).round().clamp(1.0, 16_384.0) as u32;
            Some((px(f.size.width), px(f.size.height)))
        }

        /// `f` is told the view's size in device pixels each time it changes. Main thread only.
        pub fn on_resize(&self, f: Box<dyn Fn(u32, u32)>) {
            if MainThreadMarker::new().is_some() {
                *self.pass.ivars().resized.borrow_mut() = Some(f);
            }
        }

        /// The window is being resized by hand now (its live resize).
        pub fn window_resizing(&self) -> bool {
            MainThreadMarker::new().is_some() && self.view.window().is_some_and(|w| w.inLiveResize())
        }

        /// The window's backing scale (1.0 until it has a window): the same one the view is
        /// snapped to whole device pixels at.
        fn scale(&self) -> f64 {
            self.view.window().map(|w| w.backingScaleFactor()).filter(|s| *s > 0.0).unwrap_or(1.0)
        }

        /// Moves and resizes it (the page's box moved). Main thread only; ignored elsewhere.
        pub fn set_frame(&self, x: f64, y: f64, w: f64, h: f64, vh: f64) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            let prev = self.view.bounds().size;
            // SAFETY: on the main thread (checked above); `superview` only reads the view tree.
            if let Some(parent) = unsafe { self.view.superview() } {
                let box_asked = wanted(&parent, Some(&self.view), x, y, w, h, vh);
                let frame = snapped(&parent, box_asked);
                self.pass.ivars().wanted.set(Some(box_asked));
                self.pass.ivars().overhang.set(overhang(&parent, box_asked, frame));
                self.view.setFrame(frame);
            }
            let next = self.view.bounds().size;
            if (prev.width - next.width).abs() > 1e-3 || (prev.height - next.height).abs() > 1e-3 {
                *self.pass.ivars().mask_key.borrow_mut() = None;
            }
        }

        pub fn remove(&self) {
            if MainThreadMarker::new().is_some() {
                self.view.removeFromSuperview();
            }
        }

        /// The cursor over it, by its CSS name (what the page shows there); "default" leaves
        /// it to the page. Main thread only; ignored elsewhere.
        pub fn set_cursor(&self, css: &str) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            let cursor = ns_cursor(css);
            let had = self.pass.ivars().cursor.replace(cursor.clone()).is_some();
            let Some(window) = self.view.window() else { return };
            window.invalidateCursorRectsForView(&self.view);
            // Shown now too, when the mouse is over it (the areas are redone a beat later):
            // ours, or the arrow back in place of the one we showed.
            let now = cursor.or_else(|| if had { class_cursor(c"arrowCursor") } else { None });
            if let Some(c) = now {
                let at = self.view.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None);
                let b = self.view.bounds();
                let inside = at.x >= b.origin.x
                    && at.y >= b.origin.y
                    && at.x < b.origin.x + b.size.width
                    && at.y < b.origin.y + b.size.height;
                if inside {
                    // SAFETY: NSCursor's set on a cursor we hold, on the main thread.
                    let _: () = unsafe { msg_send![&*c, set] };
                }
            }
        }

        /// The view's own colour under the picture (0xAABBGGRR, as libobs takes it), shown
        /// where the picture isn't drawn yet. Main thread only; ignored elsewhere.
        pub fn set_backdrop(&self, abgr: u32) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            // SAFETY: `layer` on a layer-backed NSView (wantsLayer is set when it's made).
            let layer: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.view, layer] };
            let Some(layer) = layer else { return };
            let c = |shift: u32| f64::from((abgr >> shift) & 0xff) / 255.0;
            // SAFETY: a new colour handed to the layer (which keeps its own reference), then
            // released here.
            unsafe {
                let color = CGColorCreateSRGB(c(0), c(8), c(16), 1.0);
                if color.is_null() {
                    return;
                }
                let _: () = msg_send![&*layer, setBackgroundColor: color];
                CGColorRelease(color);
            }
        }

        /// How much of the view shows, 0 to 1. Main thread only; ignored elsewhere.
        pub fn set_opacity(&self, opacity: f64) {
            if MainThreadMarker::new().is_some() {
                self.view.setAlphaValue(opacity.clamp(0.0, 1.0));
            }
        }

        /// Leaves the picture out of `holes` (x, y, w, h and corner radius in points from the
        /// view's top left) so the page's menus and panels there show through it; none: all
        /// of it shows. Main thread only; ignored elsewhere.
        ///
        /// The mask is drawn as a picture rather than an even-odd path: holes that overlap (a
        /// sub-menu over its menu, a list over a dialog) stay holes, and rounded corners show
        /// the page's rounded panel, not a square cut of what's under it.
        pub fn set_holes(&self, holes: &[(f64, f64, f64, f64, f64)]) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            if self.window_resizing() {
                *self.pass.ivars().mask_key.borrow_mut() = None;
                return;
            }
            // SAFETY: `layer` on a layer-backed NSView (wantsLayer is set when it's made).
            let layer: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.view, layer] };
            let Some(layer) = layer else { return };
            let b = self.view.bounds();
            // The page measures holes from its box; the view is that box rounded out to whole
            // device pixels (see `crate::fit_holes`). The overhang is the rounding measured when
            // the view was placed, so a later move of the view (the window's own autoresizing)
            // is never read as rounding.
            let fitted = match self.pass.ivars().wanted.get() {
                Some(want) => {
                    crate::fit_holes(holes, self.pass.ivars().overhang.get(), want.size.width, want.size.height)
                }
                None => holes.to_vec(),
            };
            let scale = self.scale();
            // The mask is made from this key alone (the fitted holes on whole device pixels, the
            // view's size and the scale), so a cached mask is reused only when it would come out
            // the same: a change of holes, overhang (it moves the fitted holes), size or scale
            // makes a new key and a new mask.
            let next_key = crate::hole_mask_key(b.size.width, b.size.height, scale, &fitted);
            if self.pass.ivars().mask_key.borrow().as_ref() == Some(&next_key) {
                return;
            }
            let none: Option<&AnyObject> = None;
            let Some(key) = next_key else {
                // SAFETY: CALayer's `mask` property takes nil.
                let _: () = unsafe { msg_send![&*layer, setMask: none] };
                *self.pass.ivars().mask_key.borrow_mut() = Some(None);
                return;
            };
            // The bitmap is the view on whole device pixels (one mask pixel is one screen pixel),
            // so a hole that reaches the view's edge fills its last pixel and a gap of one device
            // pixel stays one; the key's own size is that of the view, rounded, never a pixel
            // more from float noise (which stretched it).
            let (pw, ph) = (key.width as usize, key.height as usize);
            let Some(class) = AnyClass::get(c"CALayer") else { return };
            // SAFETY: `+[CALayer layer]` makes a new layer (QuartzCore is linked above).
            let mask: Option<Retained<AnyObject>> = unsafe { msg_send![class, layer] };
            let Some(mask) = mask else { return };
            let flipped = self.view.isFlipped();
            // SAFETY: a fresh RGBA bitmap context of the view's size in device pixels, filled
            // opaque, then each hole cleared; its image is handed to the layer (which keeps its
            // own reference) and everything made here is released here.
            unsafe {
                let space = CGColorSpaceCreateDeviceRGB();
                // kCGImageAlphaPremultipliedLast
                let ctx = CGBitmapContextCreate(std::ptr::null_mut(), pw, ph, 8, 0, space, 1);
                CGColorSpaceRelease(space);
                if ctx.is_null() {
                    return;
                }
                CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
                CGContextFillRect(ctx, NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(pw as f64, ph as f64)));
                // kCGBlendModeClear: what's drawn now becomes see-through.
                CGContextSetBlendMode(ctx, 16);
                for &(x, y, w, h, rad) in &key.holes {
                    // The whole box, drawn past the view's edge where it reaches over it: only
                    // its own corners are round (rounding the part inside cut round notches
                    // where a dialog crosses the stage's edge). The layer counts up from the
                    // bottom like its view (not flipped).
                    let y0 = if flipped { y } else { ph as i32 - y - h };
                    let r =
                        NSRect::new(NSPoint::new(f64::from(x), f64::from(y0)), NSSize::new(f64::from(w), f64::from(h)));
                    let path = CGPathCreateWithRoundedRect(r, f64::from(rad), f64::from(rad), std::ptr::null());
                    if path.is_null() {
                        continue;
                    }
                    CGContextAddPath(ctx, path);
                    CGContextFillPath(ctx);
                    CGPathRelease(path);
                }
                let image = CGBitmapContextCreateImage(ctx);
                CGContextRelease(ctx);
                if image.is_null() {
                    return;
                }
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), b.size);
                let _: () = msg_send![&*mask, setFrame: frame];
                let _: () = msg_send![&*mask, setContentsScale: f64::from(key.scale_q) / 1000.0];
                let _: () = msg_send![&*mask, setContents: image as *mut AnyObject];
                let _: () = msg_send![&*layer, setMask: &*mask];
                CGImageRelease(image);
            }
            *self.pass.ivars().mask_key.borrow_mut() = Some(Some(key));
        }
    }
}

/// Projector windows (macOS): titled and resizable, or borderless over a whole display.
#[cfg(target_os = "macos")]
pub(crate) mod projector_window {
    use std::rc::Rc;

    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSBackingStoreType, NSEvent, NSResponder, NSScreen, NSView, NSWindow, NSWindowCollectionBehavior,
        NSWindowDelegate, NSWindowStyleMask,
    };
    use objc2_foundation::{NSNotification, NSPoint, NSRect, NSSize, NSString};

    /// What a projector window tells its owner.
    pub struct Hooks {
        /// A click at (x, y) in a view `w`×`h` points big, from its top left.
        pub click: Box<dyn Fn(f64, f64, f64, f64)>,
        /// Closed (its close button, or Esc full screen): the owner drops it.
        pub close: Box<dyn Fn()>,
        /// The view's new size in pixels.
        pub resize: Box<dyn Fn(u32, u32)>,
        /// True while the user is interactively dragging a window border/corner.
        pub live_resize: Box<dyn Fn(bool)>,
        /// The pointer is hidden over the window (a blank cursor over the whole view).
        pub hide_cursor: std::cell::Cell<bool>,
    }

    thread_local! {
        /// The blank cursor (an NSCursor with a clear 1×1 picture), made once, on the main thread.
        static BLANK: std::cell::RefCell<Option<Retained<AnyObject>>> = const { std::cell::RefCell::new(None) };
    }

    /// An NSCursor that draws nothing.
    fn blank_cursor() -> Option<Retained<AnyObject>> {
        BLANK.with(|b| {
            if b.borrow().is_none() {
                let image_class = AnyClass::get(c"NSImage")?;
                let cursor_class = AnyClass::get(c"NSCursor")?;
                // SAFETY: NSImage's alloc/initWithSize: with a valid size, on the main thread.
                let image: Option<Retained<AnyObject>> = unsafe {
                    let a: *mut AnyObject = msg_send![image_class, alloc];
                    Retained::from_raw(msg_send![a, initWithSize: NSSize::new(1.0, 1.0)])
                };
                let image = image?;
                // SAFETY: NSCursor's alloc/initWithImage:hotSpot: with that image.
                let cursor: Option<Retained<AnyObject>> = unsafe {
                    let a: *mut AnyObject = msg_send![cursor_class, alloc];
                    Retained::from_raw(msg_send![a, initWithImage: &*image, hotSpot: NSPoint::new(0.0, 0.0)])
                };
                *b.borrow_mut() = cursor;
            }
            b.borrow().clone()
        })
    }

    /// Carries main-thread values to the main queue, where alone they're used.
    struct OnMain<T>(T);
    // SAFETY: made on the main thread and only used in closures the main queue runs.
    unsafe impl<T> Send for OnMain<T> {}

    /// Runs `f` on the main queue after the current event (never inside AppKit's callback, so
    /// the window can go away safely).
    fn later(hooks: &Rc<Hooks>, f: fn(&Hooks)) {
        let job = OnMain(hooks.clone());
        DispatchQueue::main().exec_async(move || {
            // The whole wrapper moves in (a closure would otherwise take just its field).
            let job = job;
            f(&job.0);
        });
    }

    define_class!(
        // SAFETY: NSView allows subclassing; ProjectorView doesn't implement Drop.
        #[unsafe(super(NSView, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FerrocastProjectorView"]
        #[ivars = Rc<Hooks>]
        struct ProjectorView;

        impl ProjectorView {
            #[unsafe(method(acceptsFirstResponder))]
            fn accepts_first_responder(&self) -> bool {
                true
            }

            #[unsafe(method(acceptsFirstMouse:))]
            fn accepts_first_mouse(&self, _e: Option<&NSEvent>) -> bool {
                true
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, e: &NSEvent) {
                let p = self.convertPoint_fromView(e.locationInWindow(), None);
                let b = self.bounds();
                // Unflipped: AppKit counts up from the bottom.
                (self.ivars().click)(p.x, b.size.height - p.y, b.size.width, b.size.height);
            }

            #[unsafe(method(keyDown:))]
            fn key_down(&self, e: &NSEvent) {
                // Esc leaves a full-screen projector (OBS's key for it).
                if e.keyCode() == 53 {
                    later(self.ivars(), |h| (h.close)());
                }
            }

            /// Over the window the pointer is blank when asked: a cursor area on the whole view,
            /// so it comes back by itself the moment the pointer leaves.
            #[unsafe(method(resetCursorRects))]
            fn reset_cursor_rects(&self) {
                if self.ivars().hide_cursor.get()
                    && let Some(c) = blank_cursor()
                {
                    let b = self.bounds();
                    // SAFETY: NSView's addCursorRect:cursor: from inside its own resetCursorRects,
                    // with an NSCursor we hold.
                    let _: () = unsafe { msg_send![self, addCursorRect: b, cursor: &*c] };
                }
            }

            #[unsafe(method(setFrameSize:))]
            fn set_frame_size(&self, size: NSSize) {
                // SAFETY: NSView's own setFrameSize: on this view, with the size AppKit gave.
                let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
                let px = self.convertSizeToBacking(size);
                (self.ivars().resize)(px.width.round().max(1.0) as u32, px.height.round().max(1.0) as u32);
            }

            #[unsafe(method(viewDidChangeBackingProperties))]
            fn view_did_change_backing_properties(&self) {
                // SAFETY: NSView's own viewDidChangeBackingProperties on the main thread.
                let _: () = unsafe { msg_send![super(self), viewDidChangeBackingProperties] };
                let px = self.convertSizeToBacking(self.bounds().size);
                (self.ivars().resize)(px.width.round().max(1.0) as u32, px.height.round().max(1.0) as u32);
            }
        }
    );

    define_class!(
        // SAFETY: NSWindow allows subclassing; ProjectorWin adds no ivars, no Drop.
        #[unsafe(super(NSWindow, NSResponder, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FerrocastProjectorWindow"]
        struct ProjectorWin;

        impl ProjectorWin {
            /// A borderless window takes keys too (Esc), like OBS's full-screen projector.
            #[unsafe(method(canBecomeKeyWindow))]
            fn can_become_key(&self) -> bool {
                true
            }
        }
    );

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; Closer doesn't implement Drop.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "FerrocastProjectorCloser"]
        #[ivars = Rc<Hooks>]
        struct Closer;

        unsafe impl NSObjectProtocol for Closer {}

        unsafe impl NSWindowDelegate for Closer {
            /// The close button asks the owner to drop the projector (which closes it).
            #[unsafe(method(windowShouldClose:))]
            fn window_should_close(&self, _w: &NSWindow) -> bool {
                later(self.ivars(), |h| (h.close)());
                false
            }

            #[unsafe(method(windowWillStartLiveResize:))]
            fn window_will_start_live_resize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.live_resize)(true);
            }

            #[unsafe(method(windowDidEndLiveResize:))]
            fn window_did_end_live_resize(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.live_resize)(false);
            }

            #[unsafe(method(windowWillClose:))]
            fn window_will_close(&self, _note: &NSNotification) {
                let hooks = Rc::clone(self.ivars());
                (hooks.live_resize)(false);
            }
        }
    );

    thread_local! {
        /// Where the next projector window's top left goes (main thread).
        static CASCADE: std::cell::Cell<Option<NSPoint>> = const { std::cell::Cell::new(None) };
    }

    /// An open projector window.
    pub struct Win {
        window: Retained<ProjectorWin>,
        view: Retained<ProjectorView>,
        _closer: Retained<Closer>,
    }

    /// Each display's name as macOS shows it ("VG271U M3"), by its display id. Empty off the
    /// main thread (AppKit's screens are read there only).
    pub fn screen_names() -> std::collections::HashMap<u32, String> {
        use objc2_foundation::{NSNumber, NSString};
        let Some(mtm) = MainThreadMarker::new() else { return Default::default() };
        let key = NSString::from_str("NSScreenNumber");
        NSScreen::screens(mtm)
            .iter()
            .filter_map(|s| {
                let id = s.deviceDescription().objectForKey(&key)?.downcast::<NSNumber>().ok()?.unsignedIntValue();
                Some((id, s.localizedName().to_string()))
            })
            .collect()
    }

    /// The displays, the main one first as macOS lists them: (name, width, height in points).
    pub fn screens() -> Vec<(String, f64, f64)> {
        let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
        NSScreen::screens(mtm)
            .iter()
            .map(|s| {
                let f = s.frame();
                (s.localizedName().to_string(), f.size.width, f.size.height)
            })
            .collect()
    }

    /// Opens one: full screen on display `screen` (borderless, over the menu bar), or a window
    /// the shape `aspect` (width / height). None off the main thread or for no such display.
    pub fn open(title: &str, aspect: f64, screen: Option<usize>, hooks: Hooks) -> Option<Win> {
        let mtm = MainThreadMarker::new()?;
        let hooks = Rc::new(hooks);
        let full = match screen {
            Some(i) => {
                let all = NSScreen::screens(mtm);
                if i >= all.count() {
                    return None;
                }
                Some(all.objectAtIndex(i).frame())
            }
            None => None,
        };
        let (rect, style) = match full {
            Some(f) => (f, NSWindowStyleMask::Borderless),
            None => {
                let w = 960.0;
                let h = (w / if aspect > 0.0 { aspect } else { 16.0 / 9.0 }).round();
                (
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(w, h)),
                    NSWindowStyleMask::Titled
                        | NSWindowStyleMask::Closable
                        | NSWindowStyleMask::Miniaturizable
                        | NSWindowStyleMask::Resizable,
                )
            }
        };
        let alloc = ProjectorWin::alloc(mtm).set_ivars(());
        // SAFETY: NSWindow's designated initialiser on a freshly allocated ProjectorWin, on the
        // main thread, with valid arguments.
        let window: Retained<ProjectorWin> = unsafe {
            msg_send![super(alloc), initWithContentRect: rect, styleMask: style, backing: NSBackingStoreType::Buffered, defer: false]
        };
        // SAFETY: the window is ours (its Retained releases it), not released on close.
        unsafe { window.setReleasedWhenClosed(false) };
        let content = NSRect::new(NSPoint::new(0.0, 0.0), rect.size);
        let alloc = ProjectorView::alloc(mtm).set_ivars(hooks.clone());
        // SAFETY: NSView's designated initialiser on a freshly allocated ProjectorView.
        let view: Retained<ProjectorView> = unsafe { msg_send![super(alloc), initWithFrame: content] };
        view.setWantsLayer(true);
        window.setContentView(Some(&view));
        let closer: Retained<Closer> = {
            let alloc = Closer::alloc(mtm).set_ivars(hooks);
            // SAFETY: NSObject's init on a freshly allocated object.
            unsafe { msg_send![super(alloc), init] }
        };
        window.setDelegate(Some(ProtocolObject::from_ref(&*closer)));
        window.setTitle(&NSString::from_str(title));
        if full.is_some() {
            // Over the menu bar and the Dock, on every Space, as OBS's full-screen projector.
            window.setLevel(25);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary,
            );
            window.setFrame_display(rect, true);
        } else {
            window.setContentAspectRatio(NSSize::new(aspect.max(0.1), 1.0));
            // Each new window steps down and right from the last, as macOS cascades them.
            CASCADE.with(|at| match at.get() {
                Some(p) => at.set(Some(window.cascadeTopLeftFromPoint(p))),
                None => {
                    window.center();
                    let f = window.frame();
                    at.set(Some(window.cascadeTopLeftFromPoint(NSPoint::new(f.origin.x, f.origin.y + f.size.height))));
                }
            });
        }
        window.makeKeyAndOrderFront(None);
        window.makeFirstResponder(Some(&view));
        Some(Win { window, view, _closer: closer })
    }

    impl std::fmt::Debug for Win {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Win").finish_non_exhaustive()
        }
    }

    impl Win {
        pub fn view_ptr(&self) -> *mut std::ffi::c_void {
            Retained::as_ptr(&self.view) as *mut std::ffi::c_void
        }

        pub fn number(&self) -> isize {
            self.window.windowNumber()
        }

        /// The view's size in pixels now.
        pub fn pixels(&self) -> (u32, u32) {
            let px = self.view.convertSizeToBacking(self.view.bounds().size);
            (px.width.round().max(1.0) as u32, px.height.round().max(1.0) as u32)
        }

        /// Keeps a windowed projector above other apps' windows (OBS's "Always on top"); a
        /// full-screen one stays above everything anyway.
        pub fn set_on_top(&self, on: bool) {
            if MainThreadMarker::new().is_some() && self.window.level() != 25 {
                // NSFloatingWindowLevel is 3; NSNormalWindowLevel 0.
                self.window.setLevel(if on { 3 } else { 0 });
            }
        }

        /// Hides the pointer over the window, or shows it again.
        pub fn set_hide_cursor(&self, on: bool) {
            if MainThreadMarker::new().is_some() {
                self.view.ivars().hide_cursor.set(on);
                // SAFETY: NSWindow's own invalidateCursorRectsForView: with our live view.
                let _: () = unsafe { msg_send![&*self.window, invalidateCursorRectsForView: &*self.view] };
            }
        }

        pub fn close(&self) {
            if MainThreadMarker::new().is_some() {
                self.window.setDelegate(None);
                self.window.orderOut(None);
                self.window.close();
            }
        }
    }
}
