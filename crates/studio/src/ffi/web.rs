//! Ferrocast's Web page source (macOS; the Browser source on macOS's own WebKit, LESSONS R-78):
//! a page rendered by a WKWebView in an off-screen window, snapshotted into our engine's fed
//! source, its sound (Web Audio, audio and video elements) into the mixer. Settings use OBS's
//! Browser source keys (url, width, height, css, fps), so a collection moves over.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime};
use std::sync::Weak;

use base64::Engine as _;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{NSBackingStoreType, NSImage, NSScreen, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask};
use objc2_foundation::{NSError, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLRequest};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKInactiveSchedulingPolicy, WKScriptMessage, WKScriptMessageHandler,
    WKSnapshotConfiguration, WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration,
};

/// What every thread may touch.
struct Shared {
    /// The source still exists; the snapshot loop stops when it doesn't.
    alive: AtomicBool,
    /// The snapshot loop is resting: the engine wants no pictures of this page (nothing shows
    /// it), and it waits to be woken (`wake`) instead of looking every few milliseconds.
    parked: AtomicBool,
    /// Which snapshot loop is the live one: a woken loop replaces the resting one (whose slow
    /// look-in timer then finds itself out of date and ends).
    generation: AtomicU64,
    w: AtomicU32,
    h: AtomicU32,
    fps: AtomicU32,
    /// Bumped whenever the feed, size, URL, or reload forces the next snapshot to be pushed
    /// even if its pixels match the previous snapshot.
    dirty: AtomicU64,
    /// Our engine's source the page's picture and sound go to.
    out: Mutex<Option<ferrocore::engine::Feed>>,
    /// The copier thread's inbox: snapshots are turned into pixels there, not on the main
    /// thread (8 MB a 1080p frame: the app's own window stuttered while a page showed). One
    /// waits at most; a newer one while it's busy is let go.
    copier: Mutex<Option<std::sync::mpsc::SyncSender<Snap>>>,
}

/// A snapshot's CGImage, held (+1) until it's copied; immutable, so any thread may read it.
struct Snap(*mut c_void);

// SAFETY: a CGImage is immutable and CoreGraphics allows reading it from any thread; this
// holds its own reference.
unsafe impl Send for Snap {}

impl Drop for Snap {
    fn drop(&mut self) {
        // SAFETY: the reference this holds, released once.
        unsafe { cg::CGImageRelease(self.0) }
    }
}

/// The off-screen window and its web view. Main thread only.
struct Page {
    window: Retained<NSWindow>,
    /// Holds the web view; scaled to fit the screen while the page is being clicked.
    holder: Retained<NSView>,
    view: Retained<WKWebView>,
    css: String,
    url: String,
    reroute_audio: bool,
    size: (u32, u32),
    /// On screen, to click and type in ("Interact"), with this title.
    interact: Option<String>,
    /// Kept alive with the page: WebKit and AppKit hold these weakly or until removed.
    tap: Retained<AudioTap>,
    closer: Option<Retained<WindowCloser>>,
}

/// The name pages post their sound to.
const AUDIO_HANDLER: &str = "ferrocastAudio";

/// Runs first in every page and frame: sends what the page plays (Web Audio and audio or
/// video elements) to Ferrocast instead of the speakers, as 16-bit stereo chunks, so it
/// goes into the stream through the mixer like OBS's "Control audio via OBS".
const AUDIO_SCRIPT: &str = r#"(function () {
  if (window.__ferrocastAudio) return
  window.__ferrocastAudio = true
  var h = window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.ferrocastAudio
  var AC = window.AudioContext || window.webkitAudioContext
  if (!h || !AC) return
  var connect = AudioNode.prototype.connect
  var disconnect = AudioNode.prototype.disconnect
  var taps = new WeakMap()
  function send(rate, l, r) {
var n = l.length, out = new Int16Array(n * 2), loud = false
for (var i = 0; i < n; i++) {
  var a = l[i], b = r[i]
  if (a !== 0 || b !== 0) loud = true
  a = a < -1 ? -1 : a > 1 ? 1 : a
  b = b < -1 ? -1 : b > 1 ? 1 : b
  out[2 * i] = a * 32767
  out[2 * i + 1] = b * 32767
}
if (!loud) return
var bytes = new Uint8Array(out.buffer), s = ''
for (var j = 0; j < bytes.length; j += 0x8000)
  s += String.fromCharCode.apply(null, bytes.subarray(j, j + 0x8000))
h.postMessage(rate + ':' + btoa(s))
  }
  function tap(ctx) {
var t = taps.get(ctx)
if (t) return t
t = ctx.createScriptProcessor(512, 2, 2)
var mute = ctx.createGain()
mute.gain.value = 0
connect.call(t, mute)
connect.call(mute, ctx.destination)
t.onaudioprocess = function (e) {
  var b = e.inputBuffer, l = b.getChannelData(0)
  send(ctx.sampleRate, l, b.numberOfChannels > 1 ? b.getChannelData(1) : l)
}
taps.set(ctx, t)
return t
  }
  AudioNode.prototype.connect = function (dest) {
if (dest instanceof AudioDestinationNode) {
  var args = Array.prototype.slice.call(arguments)
  args[0] = tap(this.context)
  connect.apply(this, args)
  return dest
}
return connect.apply(this, arguments)
  }
  AudioNode.prototype.disconnect = function (dest) {
if (dest instanceof AudioDestinationNode) {
  var args = Array.prototype.slice.call(arguments)
  args[0] = tap(this.context)
  return disconnect.apply(this, args)
}
return disconnect.apply(this, arguments)
  }
  var shared = null, mediaNodes = new WeakMap(), connectedNodes = new WeakSet()
  function warmShared() {
try {
  if (!shared) {
    shared = new AC()
    tap(shared)
  }
  if (shared.state === 'suspended') return shared.resume().catch(function () {})
} catch (e) {}
return Promise.resolve()
  }
  warmShared()
  function route(el) {
if (!(el instanceof HTMLMediaElement)) return Promise.resolve()
var ready = warmShared()
try {
  if (!shared) return ready
  var src = mediaNodes.get(el)
  if (!src) {
    src = shared.createMediaElementSource(el)
    mediaNodes.set(el, src)
    var detach = function () {
      if (!connectedNodes.has(el)) return
      connectedNodes.delete(el)
      try { src.disconnect() } catch (e) {}
    }
    el.addEventListener('ended', detach)
    el.addEventListener('error', detach)
  }
  if (!connectedNodes.has(el)) {
    src.connect(shared.destination)
    connectedNodes.add(el)
  }
} catch (e) {}
return ready
  }
  var play = HTMLMediaElement.prototype.play
  var pause = HTMLMediaElement.prototype.pause
  var load = HTMLMediaElement.prototype.load
  var playGen = new WeakMap()
  function bumpPlay(el) {
var g = (playGen.get(el) || 0) + 1
playGen.set(el, g)
return g
  }
  HTMLMediaElement.prototype.pause = function () {
bumpPlay(this)
return pause.apply(this, arguments)
  }
  HTMLMediaElement.prototype.load = function () {
bumpPlay(this)
return load.apply(this, arguments)
  }
  HTMLMediaElement.prototype.play = function () {
var self = this, args = arguments, g = bumpPlay(self)
var ready = route(self)
if (shared && shared.state === 'suspended') {
  return ready.then(function () {
    if (playGen.get(self) !== g) return
    return play.apply(self, args)
  })
}
return play.apply(self, args)
  }
  document.addEventListener('play', function (e) { route(e.target) }, true)
})()"#;

/// Parses one chunk from the page ("48000:<base64 of 16-bit stereo>") into `(rate, stereo_f32)`.
fn parse_audio_chunk(msg: &str) -> Option<(u32, Vec<f32>)> {
    let (rate, b64) = msg.split_once(':')?;
    let rate = rate.parse::<u32>().ok()?;
    if !(8_000..=192_000).contains(&rate) {
        return None;
    }
    let pcm = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if pcm.len() < 4 {
        return None;
    }
    let samples: Vec<f32> =
        pcm.as_chunks::<2>().0.iter().map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0).collect();
    Some((rate, samples))
}

/// One chunk from the page ("48000:<base64 of 16-bit stereo>") into the source's sound.
fn feed(shared: &Shared, msg: &str) {
    let Some((rate, samples)) = parse_audio_chunk(msg) else { return };
    let frames = (samples.len() / 2) as u32;
    if frames == 0 {
        return;
    }
    // Into our engine: as floats, stamped when the chunk began.
    let Some(out) = shared.out.lock().ok().and_then(|o| o.clone()) else { return };
    let span = u64::from(frames) * 1_000_000_000 / u64::from(rate);
    out.sound(samples, rate, ferrocore::engine::now_ns().saturating_sub(span));
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; AudioTap doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerrocastWebAudioTap"]
    #[ivars = Arc<Shared>]
    struct AudioTap;

    unsafe impl NSObjectProtocol for AudioTap {}

    unsafe impl WKScriptMessageHandler for AudioTap {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _ucc: &WKUserContentController, message: &WKScriptMessage) {
            // SAFETY: the message is live for this call; its body is a JS string here.
            let body = unsafe { message.body() };
            if let Ok(s) = body.downcast::<NSString>() {
                feed(self.ivars(), &s.to_string());
            }
        }
    }
);

impl AudioTap {
    fn new(mtm: MainThreadMarker, shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(shared);
        // SAFETY: NSObject's init on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

type PageSlot = Arc<Mutex<Option<OnMain<Page>>>>;

define_class!(
    // SAFETY: NSObject has no subclassing requirements; WindowCloser doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerrocastWebWindowCloser"]
    #[ivars = Weak<Mutex<Option<OnMain<Page>>>>]
    struct WindowCloser;

    unsafe impl NSObjectProtocol for WindowCloser {}

    unsafe impl NSWindowDelegate for WindowCloser {
        /// The close button puts the page back off-screen instead of closing it.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _w: &NSWindow) -> bool {
            if let Some(page) = self.ivars().upgrade() {
                let job = OnMain(page);
                DispatchQueue::main().exec_async(move || {
                    let OnMain(page) = job;
                    if let Ok(mut p) = page.lock()
                        && let Some(OnMain(p)) = p.as_mut()
                    {
                        place(p, None);
                    }
                });
            }
            false
        }
    }
);

impl WindowCloser {
    fn new(mtm: MainThreadMarker, page: &PageSlot) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(Arc::downgrade(page));
        // SAFETY: NSObject's init on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

/// Off-screen at full size, or (with a title) on screen to click, scaled to fit.
fn place(p: &mut Page, interact: Option<String>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let (w, h) = (f64::from(p.size.0), f64::from(p.size.1));
    let full = NSSize::new(w, h);
    p.view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), full));
    match &interact {
        Some(title) => {
            let fit = NSScreen::mainScreen(mtm).map(|s| s.visibleFrame().size).unwrap_or(full);
            let k = (fit.width * 0.9 / w).min(fit.height * 0.85 / h).min(1.0);
            let shown = NSSize::new((w * k).round(), (h * k).round());
            p.window.setStyleMask(
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable,
            );
            p.window.setTitle(&NSString::from_str(title));
            p.window.setContentSize(shown);
            p.holder.setFrameSize(shown);
            p.holder.setBoundsSize(full);
            p.window.center();
            p.window.makeKeyAndOrderFront(None);
        }
        None => {
            p.window.setStyleMask(NSWindowStyleMask::Borderless);
            p.window.setContentSize(full);
            p.holder.setFrameSize(full);
            p.holder.setBoundsSize(full);
            p.window.setFrameOrigin(NSPoint::new(-20_000.0, -20_000.0));
            p.window.orderBack(None);
        }
    }
    p.interact = interact;
}

/// Carries main-thread objects to the main queue; they're only used there.
struct OnMain<T>(T);
// SAFETY: the wrapped value is created on the main thread and only used in closures run on
// the main queue (DispatchQueue::main), never touched elsewhere.
unsafe impl<T> Send for OnMain<T> {}

/// The page's CSS goes in as a style element once the document loads.
fn css_script(css: &str) -> String {
    let quoted = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.getElementById('ferrocast-css')||document.createElement('style');s.id='ferrocast-css';s.textContent={quoted};(document.head||document.documentElement).appendChild(s);}})();"
    )
}

fn open(
    mtm: MainThreadMarker,
    slot: &PageSlot,
    shared: &Arc<Shared>,
    url: &str,
    size: (u32, u32),
    css: &str,
    reroute_audio: bool,
) -> Option<Page> {
    let (w, h) = size;
    let rect = NSRect::new(NSPoint::new(-20_000.0, -20_000.0), NSSize::new(f64::from(w), f64::from(h)));
    // SAFETY: AppKit window creation on the main thread (mtm) with valid arguments.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // SAFETY: as above; a window we own is released by its Retained, not on close.
    unsafe { window.setReleasedWhenClosed(false) };
    let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(f64::from(w), f64::from(h)));
    // SAFETY: WebKit objects made and configured on the main thread; each optional call is
    // made only where the object answers to it (respondsToSelector:).
    let view = unsafe {
        let cfg = WKWebViewConfiguration::new(mtm);
        // Sound plays without a click (it goes to the mixer, not the speakers).
        cfg.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None);
        // The page keeps running though its window is off-screen: macOS 14+ says so in
        // public (inactiveSchedulingPolicy = none) …
        let prefs = cfg.preferences();
        let has: bool = msg_send![&*prefs, respondsToSelector: objc2::sel!(setInactiveSchedulingPolicy:)];
        if has {
            prefs.setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
        }
        let view = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &cfg);
        // … and WebKit's own switch covers macOS 13 (animations froze off-screen, 2.1 test).
        let sel = objc2::sel!(_setWindowOcclusionDetectionEnabled:);
        let has: bool = msg_send![&*view, respondsToSelector: sel];
        if has {
            let _: () = msg_send![&*view, _setWindowOcclusionDetectionEnabled: false];
        }
        view
    };
    // A clear page background (WKWebView's private-but-stable key, as OBS-like hosts use).
    // SAFETY: KVC on a live WKWebView on the main thread; "drawsBackground" is a BOOL key.
    unsafe {
        let no: Retained<AnyObject> = msg_send![objc2::class!(NSNumber), numberWithBool: false];
        let key = NSString::from_str("drawsBackground");
        let _: () = msg_send![&*view, setValue: &*no, forKey: &*key];
    }
    let holder = NSView::initWithFrame(NSView::alloc(mtm), frame);
    holder.addSubview(&view);
    window.setContentView(Some(&holder));
    let tap = AudioTap::new(mtm, shared.clone());
    let closer = WindowCloser::new(mtm, slot);
    window.setDelegate(Some(ProtocolObject::from_ref(&*closer)));
    window.orderBack(None);
    let mut page = Page {
        window,
        holder,
        view,
        css: css.to_string(),
        url: String::new(),
        reroute_audio,
        size: (w, h),
        interact: None,
        tap,
        closer: Some(closer),
    };
    // SAFETY: registering a message handler on the live view's controller, main thread.
    unsafe {
        page.view
            .configuration()
            .userContentController()
            .addScriptMessageHandler_name(ProtocolObject::from_ref(&*page.tap), &NSString::from_str(AUDIO_HANDLER));
    }
    load(&mut page, url, css, reroute_audio);
    Some(page)
}

/// The page's CSS (and audio reroute script when `reroute_audio` is on), injected into every
/// document it loads (replaces the last).
fn set_css(view: &WKWebView, css: &str, reroute_audio: bool) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    // SAFETY: WebKit configuration calls on the live view, main thread.
    unsafe {
        let ucc = view.configuration().userContentController();
        ucc.removeAllUserScripts();
        if reroute_audio {
            let audio = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                WKUserScript::alloc(mtm),
                &NSString::from_str(AUDIO_SCRIPT),
                WKUserScriptInjectionTime::AtDocumentStart,
                false,
            );
            ucc.addUserScript(&audio);
        }
        if !css.trim().is_empty() {
            let src = NSString::from_str(&css_script(css));
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                WKUserScript::alloc(mtm),
                &src,
                WKUserScriptInjectionTime::AtDocumentEnd,
                true,
            );
            ucc.addUserScript(&script);
        }
    }
}

fn load(page: &mut Page, url: &str, css: &str, reroute_audio: bool) {
    if page.css != css || page.reroute_audio != reroute_audio || page.url.is_empty() {
        set_css(&page.view, css, reroute_audio);
    }
    page.css = css.to_string();
    page.url = url.to_string();
    page.reroute_audio = reroute_audio;
    let url = if url.trim().is_empty() { "about:blank" } else { url.trim() };
    let Some(u) = NSURL::URLWithString(&NSString::from_str(url)) else {
        tracing::warn!(url = %url, "browser source skipped an invalid URL");
        return;
    };
    let req = NSURLRequest::requestWithURL(&u);
    // SAFETY: a valid request on the live web view, main thread.
    unsafe {
        let _ = page.view.loadRequest(&req);
    }
}

fn resize(page: &mut Page, w: u32, h: u32) {
    if page.size == (w, h) {
        return;
    }
    page.size = (w, h);
    let at = page.interact.clone();
    place(page, at);
}

/// Something to do with a page: put it on screen to click (with the window's title), take
/// it back, or load it again.
pub(crate) enum Do {
    Interact(String),
    Stop,
    Reload,
}

/// Hands a snapshot to the copier (main thread: only the CGImage is taken here).
fn copy(img: &NSImage, shared: &Shared) {
    // SAFETY: the NSImage is live for this call; the CGImage it gives is retained (+1) before
    // it leaves, so it outlives the NSImage.
    let cg_image = unsafe {
        let cg: *mut c_void = msg_send![img, CGImageForProposedRect: std::ptr::null_mut::<NSRect>(), context: std::ptr::null_mut::<AnyObject>(), hints: std::ptr::null_mut::<AnyObject>()];
        if cg.is_null() {
            return;
        }
        Snap(cg::CGImageRetain(cg))
    };
    if let Some(tx) = shared.copier.lock().ok().and_then(|c| c.clone()) {
        // Busy with the last one: this one is let go (the next snapshot is newer anyway).
        let _ = tx.try_send(cg_image);
    }
}

/// The copier: each snapshot drawn into an RGBA buffer of the source's size (CoreGraphics
/// writes our engine's order itself: no pass swapping every pixel), premultiplied as WebKit
/// gives it, and handed to the feed. Ends when the page goes.
fn copier(rx: std::sync::mpsc::Receiver<Snap>, shared: std::sync::Weak<Shared>) {
    let mut said = false;
    let mut buf: Vec<u8> = Vec::new();
    let mut prev: Vec<u8> = Vec::new();
    let mut prev_dims: (u32, u32) = (0, 0);
    let mut prev_dirty: u64 = 0;
    while let Ok(snap) = rx.recv() {
        let Some(shared) = shared.upgrade() else { break };
        let copying = std::time::Instant::now();
        if !shared.alive.load(Ordering::Acquire) {
            break;
        }
        let (w, h) = (shared.w.load(Ordering::Relaxed), shared.h.load(Ordering::Relaxed));
        let len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        buf.resize(len, 0);
        buf.fill(0);
        // SAFETY: CoreGraphics C calls with a buffer of exactly w*h*4 bytes and stride w*4;
        // the CGImage is held by `snap` for the whole call.
        unsafe {
            let cs = cg::CGColorSpaceCreateDeviceRGB();
            let ctx = cg::CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w as usize,
                h as usize,
                8,
                (w as usize) * 4,
                cs,
                cg::PREMULTIPLIED_LAST | cg::BYTE_ORDER_32_BIG,
            );
            if !ctx.is_null() {
                let r = cg::CGRect { x: 0.0, y: 0.0, w: f64::from(w), h: f64::from(h) };
                cg::CGContextDrawImage(ctx, r, snap.0);
                cg::CGContextRelease(ctx);
            }
            cg::CGColorSpaceRelease(cs);
        }
        if !said {
            said = true;
            // SAFETY: the CGImage is held by `snap`.
            let (iw, ih) = unsafe { (cg::CGImageGetWidth(snap.0), cg::CGImageGetHeight(snap.0)) };
            tracing::info!(page_w = w, page_h = h, snapshot_w = iw, snapshot_h = ih, "a web page's snapshot size");
        }
        drop(snap);
        if let Some(out) = shared.out.lock().ok().and_then(|o| o.clone()) {
            let dirty = shared.dirty.load(Ordering::Acquire);
            if out.owes_picture() || prev_dims != (w, h) || prev_dirty != dirty || prev != buf {
                prev_dims = (w, h);
                prev_dirty = dirty;
                prev.clone_from(&buf);
                out.picture(ferrocore::Picture { width: w, height: h, rgba: buf.clone(), premultiplied: true });
            }
        }
        ferrocore::frame_stages::sample(ferrocore::frame_stages::Stage::WebCopy, copying.elapsed());
    }
}

/// How long a page nothing shows waits before it looks again whether it's wanted. The engine
/// wakes it the moment it is (`wake`): this is only the safety net behind a missed wake.
const IDLE_LOOK_MS: u64 = 1000;

/// Whether the engine wants a picture of the page now (something draws it, or a thumbnail asked).
fn wanted(shared: &Shared) -> bool {
    shared.out.lock().ok().and_then(|o| o.as_ref().map(ferrocore::engine::Feed::wanted)).unwrap_or(true)
}

/// Runs `shoot` for loop `generation` after `ms`. Main queue.
fn later(page: Arc<Mutex<Option<OnMain<Page>>>>, shared: Arc<Shared>, ms: u64, generation: u64) {
    let when = DispatchTime::try_from(Duration::from_millis(ms)).unwrap_or(DispatchTime::NOW);
    let job = OnMain((page, shared));
    let _ = DispatchQueue::main().after(when, move || {
        let OnMain((page, shared)) = job;
        shoot(page, shared, generation);
    });
}

/// The engine wants pictures of this page again: starts the resting snapshot loop at once (any
/// thread). Does nothing when the loop isn't resting.
fn wake(page: Arc<Mutex<Option<OnMain<Page>>>>, shared: Arc<Shared>) {
    if !shared.parked.swap(false, Ordering::SeqCst) {
        return;
    }
    let generation = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
    let job = OnMain((page, shared));
    DispatchQueue::main().exec_async(move || {
        let OnMain((page, shared)) = job;
        shoot(page, shared, generation);
    });
}

/// Has the engine call `wake` when it wants this page's pictures after not wanting them.
fn wake_on_wanted(feed: &ferrocore::engine::Feed, page: &PageSlot, shared: &Arc<Shared>) {
    let (page, shared) = (Arc::downgrade(page), Arc::downgrade(shared));
    feed.on_wanted(move || {
        if let (Some(page), Some(shared)) = (page.upgrade(), shared.upgrade()) {
            wake(page, shared);
        }
    });
}

/// Takes a snapshot when something shows the page, then again after one frame's time; a page
/// nothing shows is left running but not photographed (each snapshot costs the web engine's
/// graphics process a frame of the page's size, `fps` times a second, for every page in the
/// collection) until the engine wakes it. Stops when the source goes. Main thread.
fn shoot(page: Arc<Mutex<Option<OnMain<Page>>>>, shared: Arc<Shared>, generation: u64) {
    if !shared.alive.load(Ordering::Acquire) || shared.generation.load(Ordering::SeqCst) != generation {
        return;
    }
    let fps = shared.fps.load(Ordering::Relaxed).max(1);
    if !wanted(&shared) {
        // Rest. Said before looking once more, so a wake in between isn't lost: either this sees
        // the page wanted (and takes the flag back) or the wake finds it set and starts a loop.
        shared.parked.store(true, Ordering::SeqCst);
        if !wanted(&shared) {
            return later(page, shared, IDLE_LOOK_MS, generation);
        }
        if !shared.parked.swap(false, Ordering::SeqCst) {
            // The wake took it back and started a new loop: this one is over.
            return;
        }
    }
    let view = match page.lock().ok().and_then(|p| p.as_ref().map(|p| p.0.view.clone())) {
        Some(v) => v,
        None => return later(page, shared, 250, generation),
    };
    let started = std::time::Instant::now();
    let (p2, s2) = (page.clone(), shared.clone());
    let done = RcBlock::new(move |img: *mut NSImage, _err: *mut NSError| {
        if !img.is_null() {
            // SAFETY: WebKit hands a live NSImage for the length of this callback.
            copy(unsafe { &*img }, &s2);
        }
        ferrocore::frame_stages::sample(ferrocore::frame_stages::Stage::WebSnapshot, started.elapsed());
        let spent = started.elapsed().as_millis() as u64;
        let frame = 1000 / u64::from(fps);
        later(p2.clone(), s2.clone(), frame.saturating_sub(spent).max(1), generation);
    });
    let mtm = MainThreadMarker::new();
    let Some(mtm) = mtm else { return };
    // SAFETY: snapshot of the live view on the main thread; the block outlives the call
    // (WebKit copies it).
    unsafe {
        let cfg = WKSnapshotConfiguration::new(mtm);
        cfg.setAfterScreenUpdates(false);
        view.takeSnapshotWithConfiguration_completionHandler(Some(&cfg), &done);
    }
}

/// A web page drawn for Ferrocast's own engine (no libobs source): its snapshots and sound
/// go to `feed`. The page closes when this is dropped. Main thread.
pub(crate) struct FedPage {
    shared: Arc<Shared>,
    page: PageSlot,
}

impl std::fmt::Debug for FedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FedPage").finish_non_exhaustive()
    }
}

impl FedPage {
    /// The Mac's page is drawn by the system's own web view: it has no stall of this kind.
    pub(crate) fn stalled(&self) -> bool {
        false
    }

    /// Opens `url` at `w`×`h` with `css`, snapshotted `fps` times a second into `feed`.
    pub(crate) fn open(
        url: &str,
        w: u32,
        h: u32,
        css: &str,
        fps: u32,
        reroute_audio: bool,
        feed: ferrocore::engine::Feed,
    ) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            parked: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            w: AtomicU32::new(w.max(1)),
            h: AtomicU32::new(h.max(1)),
            fps: AtomicU32::new(fps.clamp(1, 60)),
            dirty: AtomicU64::new(1),
            out: Mutex::new(Some(feed)),
            copier: Mutex::new(None),
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let weak = Arc::downgrade(&shared);
        std::thread::Builder::new().name("ferrocast-web-copy".into()).spawn(move || copier(rx, weak)).ok()?;
        if let Ok(mut c) = shared.copier.lock() {
            *c = Some(tx);
        }
        let page: PageSlot = Arc::new(Mutex::new(None));
        let p = open(mtm, &page, &shared, url, (w.max(1), h.max(1)), css, reroute_audio)?;
        if let Ok(mut slot) = page.lock() {
            *slot = Some(OnMain(p));
        }
        if let Ok(o) = shared.out.lock()
            && let Some(feed) = o.as_ref()
        {
            wake_on_wanted(feed, &page, &shared);
        }
        shoot(page.clone(), shared.clone(), 0);
        Some(Self { shared, page })
    }

    /// Our engine's source changed (the collection was opened again): its new feed.
    pub(crate) fn set_feed(&self, feed: ferrocore::engine::Feed) {
        let same = self.shared.out.lock().ok().and_then(|o| o.as_ref().map(|f| f.is_same(&feed))).unwrap_or(false);
        if same {
            return;
        }
        wake_on_wanted(&feed, &self.page, &self.shared);
        if let Ok(mut o) = self.shared.out.lock() {
            *o = Some(feed);
        }
        self.shared.dirty.fetch_add(1, Ordering::Release);
        // A resting loop looks at the new feed now.
        wake(self.page.clone(), self.shared.clone());
    }

    /// A new address, size, CSS, or audio routing (the source's settings changed).
    pub(crate) fn update(&self, url: &str, w: u32, h: u32, css: &str, fps: u32, reroute_audio: bool) {
        self.shared.w.store(w.max(1), Ordering::Relaxed);
        self.shared.h.store(h.max(1), Ordering::Relaxed);
        self.shared.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
        self.shared.dirty.fetch_add(1, Ordering::Release);
        if let Ok(mut p) = self.page.lock()
            && let Some(OnMain(p)) = p.as_mut()
        {
            if p.size != (w, h) {
                resize(p, w.max(1), h.max(1));
            }
            if p.url != url || p.css != css || p.reroute_audio != reroute_audio {
                load(p, url, css, reroute_audio);
            }
        }
        // A page nothing shows keeps a picture of its old size: one new picture, for the size
        // and the look it has now.
        if let Some(feed) = self.shared.out.lock().ok().and_then(|o| o.clone()) {
            let _ = feed.owe_picture();
        }
    }

    /// Clicks, stops clicking or reloads the page.
    pub(crate) fn act(&self, what: Do) {
        let Ok(mut p) = self.page.lock() else { return };
        let Some(OnMain(p)) = p.as_mut() else { return };
        match what {
            Do::Interact(title) => place(p, Some(title)),
            Do::Stop => place(p, None),
            Do::Reload => {
                self.shared.dirty.fetch_add(1, Ordering::Release);
                // SAFETY: reload of the live view on the main thread.
                unsafe {
                    let _ = p.view.reload();
                }
                if let Some(feed) = self.shared.out.lock().ok().and_then(|o| o.clone()) {
                    let _ = feed.owe_picture();
                }
            }
        }
    }
}

impl Drop for FedPage {
    fn drop(&mut self) {
        self.shared.alive.store(false, Ordering::Release);
        if let Ok(mut o) = self.shared.out.lock() {
            *o = None;
        }
        // The copier ends once its inbox closes.
        if let Ok(mut c) = self.shared.copier.lock() {
            *c = None;
        }
        if let Ok(mut p) = self.page.lock()
            && let Some(OnMain(mut p)) = p.take()
        {
            // SAFETY: undoing what `open` registered, on the live objects, main thread.
            unsafe {
                p.view
                    .configuration()
                    .userContentController()
                    .removeScriptMessageHandlerForName(&NSString::from_str(AUDIO_HANDLER));
            }
            p.window.setDelegate(None);
            p.closer = None;
            p.window.close();
        }
    }
}

/// The few CoreGraphics calls the snapshot copy needs.
mod cg {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct CGRect {
        pub x: f64,
        pub y: f64,
        pub w: f64,
        pub h: f64,
    }
    /// kCGImageAlphaPremultipliedLast and kCGBitmapByteOrder32Big: RGBA in memory.
    pub const PREMULTIPLIED_LAST: u32 = 1;
    pub const BYTE_ORDER_32_BIG: u32 = 4 << 12;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        pub fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        pub fn CGColorSpaceRelease(cs: *mut c_void);
        pub fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        pub fn CGContextDrawImage(c: *mut c_void, rect: CGRect, image: *mut c_void);
        pub fn CGContextRelease(c: *mut c_void);
        pub fn CGImageRetain(image: *mut c_void) -> *mut c_void;
        pub fn CGImageGetWidth(image: *mut c_void) -> usize;
        pub fn CGImageGetHeight(image: *mut c_void) -> usize;
        pub fn CGImageRelease(image: *mut c_void);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_script_uses_low_latency_buffer_eager_warm_and_clean_detach() {
        assert!(AUDIO_SCRIPT.contains("createScriptProcessor(512, 2, 2)"));
        assert!(AUDIO_SCRIPT.contains("warmShared()"));
        assert!(AUDIO_SCRIPT.contains("if (playGen.get(self) !== g) return"));
        assert!(AUDIO_SCRIPT.contains("el.addEventListener('ended', detach)"));
        assert!(AUDIO_SCRIPT.contains("el.addEventListener('error', detach)"));
    }

    #[test]
    fn parse_audio_chunk_validates_pcm_and_rejects_malformed_or_out_of_range_rates() {
        // Negative: malformed frames, invalid base64, too-short payload (< 1 stereo frame), out-of-range sample rate.
        for bad in ["", "48000", "abc:AAAA", "4000:AAAA", "384000:AAAA", "48000:!!!", "48000:", "48000:AA=="] {
            assert!(parse_audio_chunk(bad).is_none(), "expected None for invalid chunk {bad:?}");
        }

        // Positive: 2 stereo frames (8 bytes) at 48 kHz.
        let mut raw = Vec::new();
        for s in [16384i16, -16384i16, 0i16, 32767i16] {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let msg = format!("48000:{}", base64::engine::general_purpose::STANDARD.encode(&raw));
        let (rate, samples) = parse_audio_chunk(&msg).expect("valid chunk must parse");
        assert_eq!(rate, 48_000);
        assert_eq!(samples.len(), 4);
        assert!((samples[0] - 0.5).abs() < 1e-3);
        assert!((samples[1] + 0.5).abs() < 1e-3);
        assert_eq!(samples[2], 0.0);
        assert!((samples[3] - 1.0).abs() < 1e-3);
    }
}
