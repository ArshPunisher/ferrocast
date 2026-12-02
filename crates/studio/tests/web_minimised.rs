//! Does a web overlay (the "In game" page of a stream) go on animating when the app's window is
//! minimised? A page is opened as a source, a window of the app is minimised, and the pictures
//! the page gives keep changing: it is asked of the real WebKit and the real window server, so
//! it needs a Mac with a display, and runs only when asked:
//!
//!   FERROCAST_UI_TESTS=1 cargo test -p ferrocast-studio --test web_minimised
//!
//! (Without that it says it was skipped and passes: CI has no display.) It opens one small
//! window for a moment and a page with a colour that changes every frame; it touches no camera,
//! microphone or screen.
#![allow(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() {
    use std::time::{Duration, Instant};

    use ferrocast_studio::web_probe::WebProbe;
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize};

    if std::env::var("FERROCAST_UI_TESTS").map_or(true, |v| v != "1") {
        println!("web_minimised: skipped (FERROCAST_UI_TESTS=1 runs it, on a Mac with a display)");
        return;
    }
    let mtm = MainThreadMarker::new().unwrap_or_else(|| panic!("the test must run on the main thread"));
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();

    // A window of the app, as the main window is.
    // SAFETY: AppKit window creation on the main thread.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(320.0, 200.0)),
            NSWindowStyleMask::Titled | NSWindowStyleMask::Miniaturizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: a window we own is released by its Retained.
    unsafe { window.setReleasedWhenClosed(false) };
    window.makeKeyAndOrderFront(None);

    // An overlay: a colour that changes on every animation frame.
    let page = "<html><body style=\"margin:0\"><script>var n=0;function f(){document.body.style.background='hsl('+((n++*7)%360)+',80%,50%)';requestAnimationFrame(f)}f()</script></body></html>";
    let url = format!(
        "data:text/html,{}",
        page.bytes()
            .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
            .collect::<String>()
    );
    let probe = WebProbe::open(&url, 320, 180).unwrap_or_else(|| panic!("the page didn't open"));

    // Runs AppKit's event queue on the main thread (the page lives on it) and counts how many
    // different pictures came.
    let look = |secs: f64| -> usize {
        let mut seen = std::collections::HashSet::new();
        let until = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < until {
            let step_until = (Instant::now() + Duration::from_millis(50)).min(until);
            let step = step_until.saturating_duration_since(Instant::now());
            let deadline = NSDate::dateWithTimeIntervalSinceNow(step.as_secs_f64());
            // SAFETY: `NSDefaultRunLoopMode` is an immutable Foundation constant string.
            let mode = unsafe { NSDefaultRunLoopMode };
            while let Some(event) =
                app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&deadline), mode, true)
            {
                app.sendEvent(&event);
                if Instant::now() >= step_until {
                    break;
                }
            }
            if let Some(h) = probe.next_picture_hash() {
                seen.insert(h);
            }
        }
        seen.len()
    };
    let visible = look(3.0);
    window.miniaturize(None);
    // Pump AppKit events until the window finishes going into the Dock.
    let dock_deadline = Instant::now() + Duration::from_secs(3);
    while !window.isMiniaturized() && Instant::now() < dock_deadline {
        let _ = look(0.1);
    }
    assert!(window.isMiniaturized(), "the window didn't minimise");
    let minimised = look(3.0);
    assert!(window.isMiniaturized(), "the window didn't stay minimised");
    println!("web_minimised: {visible} different pictures with the window up, {minimised} minimised");
    assert!(visible >= 10, "the page didn't animate with the window up ({visible} pictures)");
    assert!(minimised >= 10, "the overlay stopped animating while the window was minimised ({minimised} pictures)");
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("web_minimised: skipped (a Mac's WebKit page)");
}
