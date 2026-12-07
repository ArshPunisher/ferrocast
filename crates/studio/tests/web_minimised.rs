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

const TEST_NAME: &str = "web_minimised";
const NO_ARG_FLAGS: &[&str] = &[
    "--include-ignored",
    "--nocapture",
    "--show-output",
    "--ensure-time",
    "--force-run-in-process",
    "--exclude-should-panic",
    "--quiet",
    "-q",
    "--shuffle",
    "--report-time",
];
const VALUE_FLAGS: &[&str] = &["--format", "--color", "--test-threads", "--logfile", "--shuffle-seed", "-Z"];

#[derive(Debug, Default)]
struct Options {
    list: bool,
    ignored: bool,
    exact: bool,
    help: bool,
    test: bool,
    bench: bool,
    filters: Vec<String>,
    skips: Vec<String>,
}

fn is_ignored_value_flag_eq(arg: &str) -> bool {
    arg.starts_with("-Z")
        || arg.starts_with("--report-time=")
        || VALUE_FLAGS.iter().any(|flag| arg.strip_prefix(flag).is_some_and(|rest| rest.starts_with('=')))
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut opts = Options::default();
    let mut after_double_dash = false;
    while let Some(arg) = args.next() {
        if after_double_dash || arg == "-" || !arg.starts_with('-') {
            opts.filters.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => after_double_dash = true,
            "-h" | "--help" => opts.help = true,
            "--list" => opts.list = true,
            "--ignored" => opts.ignored = true,
            "--exact" => opts.exact = true,
            "--test" => opts.test = true,
            "--bench" => opts.bench = true,
            "--skip" => {
                let val = args.next().ok_or_else(|| "argument to option 'skip' missing".to_owned())?;
                opts.skips.push(val);
            }
            s if NO_ARG_FLAGS.contains(&s) => {}
            s if VALUE_FLAGS.contains(&s) => {
                let name = s.trim_start_matches('-');
                if args.next().is_none() {
                    return Err(format!("argument to option '{name}' missing"));
                }
            }
            s => {
                if let Some(val) = s.strip_prefix("--skip=") {
                    opts.skips.push(val.to_owned());
                } else if !is_ignored_value_flag_eq(s) {
                    return Err(format!("unrecognized option: '{s}'"));
                }
            }
        }
    }
    Ok(opts)
}

fn matches_filter(filter: &str, exact: bool) -> bool {
    if exact { TEST_NAME == filter } else { TEST_NAME.contains(filter) }
}

fn should_run(opts: &Options) -> bool {
    let run_tests = opts.test || !opts.bench;
    if !run_tests || opts.ignored {
        return false;
    }
    let matches = opts.filters.is_empty() || opts.filters.iter().any(|f| matches_filter(f, opts.exact));
    let skipped = opts.skips.iter().any(|s| matches_filter(s, opts.exact));
    matches && !skipped
}

fn main() -> std::process::ExitCode {
    let opts = match parse_args(std::env::args().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("error: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    if opts.help {
        println!("Usage: {TEST_NAME} [OPTIONS] [FILTERS...]");
        return std::process::ExitCode::SUCCESS;
    }
    if should_run(&opts) {
        if opts.list {
            println!("{TEST_NAME}: test");
        } else {
            run_test();
        }
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(target_os = "macos")]
fn run_test() {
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
fn run_test() {
    println!("web_minimised: skipped (a Mac's WebKit page)");
}
