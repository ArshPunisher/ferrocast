//! Cameras and microphones with AVFoundation: a device's frames (BGRA, the newest kept) or its
//! sound (stereo float at 48 kHz, every piece kept in order with its time). Times are the Mac's
//! host clock in nanoseconds, the same as screen capture's, so everything lines up.

use std::collections::{HashSet, VecDeque};
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, ClassType, DefinedClass, define_class, msg_send, sel};
use objc2_av_foundation::{
    AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate, AVCaptureConnection, AVCaptureDevice,
    AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput, AVCaptureDevicePosition, AVCaptureDeviceType,
    AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeDeskViewCamera,
    AVCaptureDeviceWasConnectedNotification, AVCaptureDeviceWasDisconnectedNotification, AVCaptureOutput,
    AVCaptureSession, AVCaptureSessionDidStopRunningNotification, AVCaptureSessionErrorKey,
    AVCaptureSessionInterruptionEndedNotification, AVCaptureSessionPresetInputPriority,
    AVCaptureSessionRuntimeErrorNotification, AVCaptureSessionWasInterruptedNotification, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeAudio, AVMediaTypeMuxed, AVMediaTypeVideo,
};
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions, kCMFormatDescriptionExtension_YCbCrMatrix,
    kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_video::{
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32ARGB, kCVPixelFormatType_32BGRA, kCVPixelFormatType_32RGBA,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarFullRange, kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
    kCVPixelFormatType_422YpCbCr8, kCVPixelFormatType_422YpCbCr8_yuvs, kCVPixelFormatType_422YpCbCr8FullRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNotification, NSNotificationCenter, NSNumber, NSString};

use crate::engine::{CameraSpec, now_ns};
use crate::{AvError, Picture};

/// A camera or microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Stable between runs (what a scene saves).
    pub id: String,
    pub name: String,
}

/// Sound kept before it's taken (a stalled reader can't grow memory): about 5 s.
const MAX_SOUND_PIECES: usize = 500;

/// Looks up an AVFoundation string constant (e.g. macOS 14+ Continuity Camera / External device
/// types) at runtime so macOS 13 deployment targets keep launching cleanly.
fn dynamic_device_type(symbol: &CStr) -> Option<&'static AVCaptureDeviceType> {
    // SAFETY: `dlsym` resolves an exported C symbol `const AVCaptureDeviceType *`; we verify both
    // the symbol pointer and its pointed Objective-C NSString constant pointer are non-null.
    unsafe {
        let ptr = libc::dlsym(libc::RTLD_DEFAULT, symbol.as_ptr()) as *const *const AVCaptureDeviceType;
        if ptr.is_null() {
            return None;
        }
        let val = *ptr;
        (!val.is_null()).then(|| &*val)
    }
}

fn camera_device_types() -> Vec<&'static AVCaptureDeviceType> {
    // SAFETY: static AVFoundation constants + optional runtime Continuity/External device types.
    unsafe {
        let mut device_types: Vec<&AVCaptureDeviceType> =
            vec![AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeDeskViewCamera];
        for sym in [
            c"AVCaptureDeviceTypeExternalUnknown",
            c"AVCaptureDeviceTypeExternal",
            c"AVCaptureDeviceTypeContinuityCamera",
        ] {
            if let Some(dt) = dynamic_device_type(sym) {
                device_types.push(dt);
            }
        }
        device_types
    }
}

fn camera_discovery_sessions() -> Vec<Retained<AVCaptureDeviceDiscoverySession>> {
    // SAFETY: querying AVFoundation discovery sessions with valid constant device types.
    unsafe {
        let types = NSArray::from_slice(&camera_device_types());
        [AVMediaTypeVideo, AVMediaTypeMuxed]
            .into_iter()
            .flatten()
            .map(|kind| {
                AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                    &types,
                    Some(kind),
                    AVCaptureDevicePosition::Unspecified,
                )
            })
            .collect()
    }
}

fn discover_cameras() -> Vec<Device> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    // SAFETY: reading `.devices()` and device metadata from live discovery sessions.
    unsafe {
        for session in camera_discovery_sessions() {
            for d in session.devices().iter() {
                let id = d.uniqueID().to_string();
                if seen.insert(id.clone()) {
                    out.push(Device { id, name: d.localizedName().to_string() });
                }
            }
        }
    }
    out
}

fn list(video: bool) -> Vec<Device> {
    if video {
        return discover_cameras();
    }
    // SAFETY: AVFoundation's constant media types; listing audio devices has no other requirement.
    unsafe {
        let Some(kind) = AVMediaTypeAudio else { return Vec::new() };
        #[allow(deprecated)]
        AVCaptureDevice::devicesWithMediaType(kind)
            .iter()
            .map(|d| Device { id: d.uniqueID().to_string(), name: d.localizedName().to_string() })
            .collect()
    }
}

/// The system's microphone now (System Settings → Sound → Input), by its unique id.
pub fn default_microphone() -> Option<String> {
    // SAFETY: AVFoundation's constant media type; asking for the default device.
    unsafe {
        let kind = AVMediaTypeAudio?;
        AVCaptureDevice::defaultDeviceWithMediaType(kind).map(|d| d.uniqueID().to_string())
    }
}

/// Whether a microphone id means "the system's" (OBS's "default"), which follows it.
fn is_default(id: &str) -> bool {
    id.is_empty() || id == "default"
}

/// Cameras connected now.
pub fn cameras() -> Vec<Device> {
    ensure_hotplug_listener();
    list(true)
}

/// Returns `true` when the camera with unique id `id` is currently connected in AVFoundation.
pub fn is_connected(id: &str) -> bool {
    ensure_hotplug_listener();
    // SAFETY: looking up an AVCaptureDevice by uniqueID and querying its connection state.
    unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)).is_some_and(|d| d.isConnected()) }
}

/// Microphones and other sound inputs connected now.
pub fn microphones() -> Vec<Device> {
    ensure_hotplug_listener();
    list(false)
}

/// Monotonic counter bumped whenever any camera or microphone connects, disconnects, or changes
/// in Continuity Camera discovery so device option caches refresh immediately.
pub fn hotplug_epoch() -> u64 {
    ensure_hotplug_listener();
    HOTPLUG_EPOCH.load(Ordering::Acquire)
}

/// What a capture's delegate keeps.
#[derive(Default)]
struct Shared {
    device_id: String,
    label: &'static str,
    /// The "staying off the Bluetooth microphone" line has been logged.
    bluetooth_noted: AtomicBool,
    /// Set by `AVCaptureSessionWasInterruptedNotification` and cleared on `InterruptionEnded`.
    interrupted: AtomicBool,
    /// Suppresses stop notifications triggered intentionally during `Capture::drop`.
    dropping: AtomicBool,
    /// Something to say on the dashboard about how this capture opened (taken once).
    pending_notice: Mutex<Option<crate::notices::Notice>>,
    frame: Mutex<Option<(Picture, u64)>>,
    /// The newest frame as the camera holds it (no copy), when the card can read it directly.
    surface: Mutex<Option<(super::screen::Surface, u64)>>,
    sound: Mutex<VecDeque<(Vec<f32>, u64)>>,
    count: AtomicU64,
    /// Video frames AVFoundation dropped before they reached the delegate (the output discards a
    /// frame when the delegate is still busy or its buffers are all held; reported by
    /// `captureOutput:didDropSampleBuffer:`).
    dropped: AtomicU64,
    /// Presentation times (host clock, ns) of the first and the newest video frame: the camera's
    /// own spacing, to tell a device that sends fewer frames from frames lost on the way.
    first_pts: AtomicU64,
    last_pts: AtomicU64,
    /// The size of the newest picture the camera delivered (width << 32 | height; 0: none yet)
    /// and its pixel format (a FourCC), as the camera holds it.
    delivered: AtomicU64,
    delivered_format: std::sync::atomic::AtomicU32,
    /// Why AVFoundation reported this capture ended (device disconnected, stopped running, or error).
    stopped: Mutex<Option<String>>,
    /// Serializes session configuration (`beginConfiguration`..`commitConfiguration`) with
    /// `Capture::drop` (`stopRunning` + teardown) so stop never runs inside an open transaction.
    config_lock: Mutex<()>,
}

/// Process-wide hotplug sequence + recently connected unique device ids for `engine::watchdog`.
static HOTPLUG_SEQ: AtomicU64 = AtomicU64::new(0);
static HOTPLUG_EPOCH: AtomicU64 = AtomicU64::new(1);
static HOTPLUG_RECENT: Mutex<VecDeque<(u64, String)>> = Mutex::new(VecDeque::new());
const MAX_HOTPLUG_RECENT: usize = 64;

fn bump_hotplug_epoch() {
    HOTPLUG_EPOCH.fetch_add(1, Ordering::AcqRel);
}

fn record_hotplug_connected(id: String) {
    let seq = HOTPLUG_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
    crate::engine::wake_watchdog();
    bump_hotplug_epoch();
    if let Ok(mut q) = HOTPLUG_RECENT.lock() {
        q.push_back((seq, id));
        while q.len() > MAX_HOTPLUG_RECENT {
            q.pop_front();
        }
    }
}

fn record_hotplug_disconnected(id: &str) {
    clear_own(id);
    bump_hotplug_epoch();
}

fn diff_device_sets(prev: &HashSet<String>, next: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let mut added: Vec<String> = next.iter().filter(|id| !prev.contains(*id)).cloned().collect();
    let mut removed: Vec<String> = prev.iter().filter(|id| !next.contains(*id)).cloned().collect();
    added.sort();
    removed.sort();
    (added, removed)
}

fn clear_own(id: &str) {
    if let Ok(mut all) = OWN.lock()
        && let Some(map) = all.as_mut()
    {
        map.remove(id);
    }
}

fn handle_disconnect(shared: &Shared, id: &str) {
    clear_own(id);
    if id != shared.device_id {
        return;
    }
    record_stopped(shared, format!("the {} was disconnected", shared.label));
}

fn record_stopped(shared: &Shared, reason: String) {
    if let Ok(mut stopped) = shared.stopped.lock()
        && stopped.is_none()
    {
        *stopped = Some(reason);
        // The watchdog looks now, not at its next second: a stopped microphone is back within a
        // few tenths of a second when its device is still there.
        crate::engine::wake_watchdog();
    }
}

fn runtime_error_detail(note: &NSNotification) -> String {
    // SAFETY: `AVCaptureSessionErrorKey` is a static immutable Foundation NSString constant.
    let key: &AnyObject = unsafe { AVCaptureSessionErrorKey }.as_ref();
    note.userInfo()
        .and_then(|u| u.objectForKey(key))
        .and_then(|v| v.downcast::<NSError>().ok())
        .map(|e| e.localizedDescription().to_string())
        .unwrap_or_else(|| "capture session error".into())
}

/// True when the sample's colorimetry is BT.709 (or falls back to BT.709 for HD >= 720p).
fn is_bt709(sample: &CMSampleBuffer, image: &objc2_core_video::CVImageBuffer) -> bool {
    // SAFETY: reading live CMSampleBuffer format description extension; falls back to resolution check.
    unsafe {
        if let Some(desc) = sample.format_description()
            && let Some(ext) = desc.extension(kCMFormatDescriptionExtension_YCbCrMatrix)
        {
            let ext_obj: &AnyObject = &*(CFRetained::as_ptr(&ext).as_ptr().cast());
            let bt709_obj: &AnyObject = &*(std::ptr::from_ref(kCMFormatDescriptionYCbCrMatrix_ITU_R_709_2).cast());
            return msg_send![ext_obj, isEqual: bt709_obj];
        }
    }
    CVPixelBufferGetWidth(image) >= 1280 || CVPixelBufferGetHeight(image) >= 720
}

/// A sample buffer's presentation time on the host clock, nanoseconds.
fn time_ns(sample: &CMSampleBuffer) -> u64 {
    // SAFETY: reading a live sample buffer's time.
    let t = unsafe { sample.presentation_time_stamp() };
    if t.timescale <= 0 || t.value < 0 {
        return 0;
    }
    (i128::from(t.value) * 1_000_000_000 / i128::from(t.timescale)) as u64
}

define_class!(
    // SAFETY: NSObject may be subclassed; the ivars are an Arc (dropped with the object).
    #[unsafe(super(NSObject))]
    #[name = "FerrocastCaptureOutput"]
    #[ivars = Arc<Shared>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Output {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, output: &AVCaptureOutput, sample: &CMSampleBuffer, _conn: &AVCaptureConnection) {
            let ts = time_ns(sample);
            // Video frames carry an image; sound pieces don't.
            // SAFETY: the sample buffer is live for this call.
            if let Some(image) = unsafe { sample.image_buffer() } {
                if ts != 0 {
                    let _ = self.ivars().first_pts.compare_exchange(0, ts, Ordering::Relaxed, Ordering::Relaxed);
                    self.ivars().last_pts.store(ts, Ordering::Relaxed);
                }
                self.ivars().delivered.store(
                    ((CVPixelBufferGetWidth(&image) as u64) << 32) | CVPixelBufferGetHeight(&image) as u64,
                    Ordering::Release,
                );
                self.ivars().delivered_format.store(CVPixelBufferGetPixelFormatType(&image), Ordering::Relaxed);
                // Kept as the camera holds it and handed to the card with no copy (as a screen's
                // frames are); non-BGRA or non-zerocopy frames convert safely via copy_video_frame.
                if super::zerocopy::enabled()
                    && let Some(s) = super::screen::Surface::of(image.clone())
                {
                    if let Ok(mut f) = self.ivars().surface.lock() {
                        *f = Some((s, ts));
                    }
                    self.ivars().count.fetch_add(1, Ordering::Release);
                    return;
                }
                let bt709 = is_bt709(sample, &image);
                if let Some(p) = super::screen::copy_video_frame(&image, bt709) {
                    if let Ok(mut f) = self.ivars().frame.lock() {
                        *f = Some((p, ts));
                    }
                    self.ivars().count.fetch_add(1, Ordering::Release);
                }
                return;
            }
            let _ = output;
            // SAFETY: the sample buffer is live; its data is interleaved 32-bit float (the
            // audio settings asked for that).
            let Some(block) = (unsafe { sample.data_buffer() }) else { return };
            // SAFETY: the block buffer is live; copying its bytes out.
            let len = unsafe { block.data_length() };
            let mut bytes = vec![0u8; len];
            // SAFETY: `bytes` is `len` long.
            if unsafe { block.copy_data_bytes(0, len, std::ptr::NonNull::new(bytes.as_mut_ptr().cast()).unwrap_or(std::ptr::NonNull::dangling())) } != 0 {
                return;
            }
            let pcm: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_ne_bytes(*b)).collect();
            if let Ok(mut s) = self.ivars().sound.lock() {
                s.push_back((pcm, ts));
                while s.len() > MAX_SOUND_PIECES {
                    s.pop_front();
                }
            }
            self.ivars().count.fetch_add(1, Ordering::Relaxed);
        }

        /// A frame AVFoundation threw away (it was late, or no buffer was free): only counted,
        /// this runs on the capture queue.
        #[unsafe(method(captureOutput:didDropSampleBuffer:fromConnection:))]
        fn did_drop(&self, _output: &AVCaptureOutput, _sample: &CMSampleBuffer, _conn: &AVCaptureConnection) {
            self.ivars().dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for Output {}
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this: Allocated<Self> = Self::alloc();
        let this = this.set_ivars(shared);
        // SAFETY: NSObject's init on a freshly allocated object with its ivars set.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSObject may be subclassed; the ivars are an Arc dropped with the observer.
    #[unsafe(super(NSObject))]
    #[name = "FerrocastCaptureObserver"]
    #[ivars = Arc<Shared>]
    struct Observer;

    unsafe impl NSObjectProtocol for Observer {}

    impl Observer {
        #[unsafe(method(deviceDisconnected:))]
        fn device_disconnected(&self, note: &NSNotification) {
            if let Some(obj) = note.object()
                && let Some(dev) = as_av_capture_device(&obj)
            {
                // SAFETY: reading uniqueID from a live AVCaptureDevice in notification.
                let id = unsafe { dev.uniqueID() }.to_string();
                handle_disconnect(self.ivars(), &id);
            }
        }

        #[unsafe(method(runtimeError:))]
        fn runtime_error(&self, note: &NSNotification) {
            let detail = runtime_error_detail(note);
            record_stopped(self.ivars(), format!("the {} stopped ({detail})", self.ivars().label));
        }

        #[unsafe(method(sessionInterrupted:))]
        fn session_interrupted(&self, _note: &NSNotification) {
            if !self.ivars().dropping.load(Ordering::Acquire) {
                self.ivars().interrupted.store(true, Ordering::Release);
            }
        }

        #[unsafe(method(interruptionEnded:))]
        fn interruption_ended(&self, _note: &NSNotification) {
            self.ivars().interrupted.store(false, Ordering::Release);
            if !self.ivars().dropping.load(Ordering::Acquire) {
                record_hotplug_connected(self.ivars().device_id.clone());
            }
        }

        #[unsafe(method(didStopRunning:))]
        fn did_stop_running(&self, _note: &NSNotification) {
            if !self.ivars().dropping.load(Ordering::Acquire) {
                record_stopped(self.ivars(), format!("the {} stopped running", self.ivars().label));
            }
        }
    }
);

impl Observer {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this: Allocated<Self> = Self::alloc();
        let this = this.set_ivars(shared);
        // SAFETY: NSObject's init on a freshly allocated object with its ivars set.
        unsafe { msg_send![super(this), init] }
    }
}

struct NotificationGuard(Retained<Observer>);

// SAFETY: `Observer`'s ivars are `Arc<Shared>` (atomics + mutexes), and removing from
// `NSNotificationCenter::defaultCenter` on Drop is thread-safe.
unsafe impl Send for NotificationGuard {}

impl NotificationGuard {
    fn attach(shared: Arc<Shared>, session: &AVCaptureSession) -> Self {
        let obs = Observer::new(shared);
        // SAFETY: `obs` stays alive inside `NotificationGuard` until `Drop`, which removes it
        // from `NSNotificationCenter::defaultCenter()` before deallocation.
        unsafe {
            let center = NSNotificationCenter::defaultCenter();
            center.addObserver_selector_name_object(
                &obs,
                sel!(deviceDisconnected:),
                Some(AVCaptureDeviceWasDisconnectedNotification),
                None,
            );
            center.addObserver_selector_name_object(
                &obs,
                sel!(runtimeError:),
                Some(AVCaptureSessionRuntimeErrorNotification),
                Some(session),
            );
            center.addObserver_selector_name_object(
                &obs,
                sel!(sessionInterrupted:),
                Some(AVCaptureSessionWasInterruptedNotification),
                Some(session),
            );
            center.addObserver_selector_name_object(
                &obs,
                sel!(interruptionEnded:),
                Some(AVCaptureSessionInterruptionEndedNotification),
                Some(session),
            );
            center.addObserver_selector_name_object(
                &obs,
                sel!(didStopRunning:),
                Some(AVCaptureSessionDidStopRunningNotification),
                Some(session),
            );
        }
        Self(obs)
    }
}

impl Drop for NotificationGuard {
    fn drop(&mut self) {
        // SAFETY: unregistering our live observer from `NSNotificationCenter::defaultCenter`.
        unsafe {
            NSNotificationCenter::defaultCenter().removeObserver(&self.0);
        }
    }
}

/// Checks `AVCaptureDevice` inheritance via Objective-C class pointers rather than
/// `isKindOfClass:`, because `AVCaptureHALDevice` exposes a malformed `"b@:#"` encoding on
/// `isKindOfClass:` that triggers `objc2`'s debug signature check panic.
fn as_av_capture_device(obj: &AnyObject) -> Option<&AVCaptureDevice> {
    let target = AVCaptureDevice::class();
    let mut cur = Some(obj.class());
    while let Some(cls) = cur {
        if std::ptr::eq(cls, target) {
            // SAFETY: runtime class hierarchy confirms `obj` is an `AVCaptureDevice` subclass.
            return Some(unsafe { &*(std::ptr::from_ref(obj).cast::<AVCaptureDevice>()) });
        }
        cur = cls.superclass();
    }
    None
}

fn is_video_or_muxed(dev: &AVCaptureDevice) -> bool {
    // SAFETY: checking static AVFoundation media-type constants on a live AVCaptureDevice.
    unsafe {
        AVMediaTypeVideo.is_some_and(|t| dev.hasMediaType(t)) || AVMediaTypeMuxed.is_some_and(|t| dev.hasMediaType(t))
    }
}

fn is_audio_device(dev: &AVCaptureDevice) -> bool {
    // SAFETY: checking static AVFoundation media-type constant on a live AVCaptureDevice.
    unsafe { AVMediaTypeAudio.is_some_and(|t| dev.hasMediaType(t)) }
}

fn is_devices_key_path(key_path: Option<&NSString>) -> bool {
    key_path.is_some_and(|kp| kp.to_string() == "devices")
}

fn discovery_device_ids(sessions: &[Retained<AVCaptureDeviceDiscoverySession>]) -> HashSet<String> {
    let mut ids = HashSet::new();
    // SAFETY: reading `.devices()` from live retained discovery sessions owned by the caller.
    unsafe {
        for s in sessions {
            for d in s.devices().iter() {
                ids.insert(d.uniqueID().to_string());
            }
        }
    }
    ids
}

struct HotplugIvars {
    /// Video/muxed device IDs last observed across the retained discovery sessions.
    known: Mutex<HashSet<String>>,
    /// Retained discovery sessions observed via KVO (`AVMediaTypeVideo` and `AVMediaTypeMuxed`).
    sessions: Vec<Retained<AVCaptureDeviceDiscoverySession>>,
}

define_class!(
    // SAFETY: NSObject may be subclassed; ivars are a Mutex + Retained ObjC discovery sessions.
    #[unsafe(super(NSObject))]
    #[name = "FerrocastHotplugObserver"]
    #[ivars = HotplugIvars]
    struct HotplugObserver;

    unsafe impl NSObjectProtocol for HotplugObserver {}

    impl HotplugObserver {
        #[unsafe(method(hotplugConnected:))]
        fn hotplug_connected(&self, note: &NSNotification) {
            if let Some(obj) = note.object()
                && let Some(dev) = as_av_capture_device(&obj)
                && (is_video_or_muxed(dev) || is_audio_device(dev))
            {
                // SAFETY: reading uniqueID from a live AVCaptureDevice in notification.
                let id = unsafe { dev.uniqueID() }.to_string();
                record_hotplug_connected(id);
            }
        }

        #[unsafe(method(hotplugDisconnected:))]
        fn hotplug_disconnected(&self, note: &NSNotification) {
            if let Some(obj) = note.object()
                && let Some(dev) = as_av_capture_device(&obj)
                && (is_video_or_muxed(dev) || is_audio_device(dev))
            {
                // SAFETY: reading uniqueID from a live AVCaptureDevice in notification.
                let id = unsafe { dev.uniqueID() }.to_string();
                record_hotplug_disconnected(&id);
            }
        }

        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value(
            &self,
            key_path: Option<&NSString>,
            object: Option<&AnyObject>,
            _change: Option<&AnyObject>,
            _context: *mut c_void,
        ) {
            if !is_devices_key_path(key_path) {
                return;
            }
            let sessions = &self.ivars().sessions;
            let Some(obj) = object else { return };
            if !sessions.iter().any(|s| std::ptr::eq(Retained::as_ptr(s).cast::<AnyObject>(), obj)) {
                return;
            }
            let next = discovery_device_ids(sessions);
            let (added, removed) = {
                let Ok(mut known) = self.ivars().known.lock() else { return };
                let diff = diff_device_sets(&known, &next);
                *known = next;
                diff
            };
            for id in added {
                record_hotplug_connected(id);
            }
            for id in removed {
                record_hotplug_disconnected(&id);
            }
        }
    }
);

impl HotplugObserver {
    fn new(sessions: Vec<Retained<AVCaptureDeviceDiscoverySession>>, initial: HashSet<String>) -> Retained<Self> {
        let this: Allocated<Self> = Self::alloc();
        let this = this.set_ivars(HotplugIvars { known: Mutex::new(initial), sessions });
        // SAFETY: NSObject init on freshly allocated HotplugObserver with initialized ivars.
        unsafe { msg_send![super(this), init] }
    }
}

struct HotplugGuard {
    _observer: Retained<HotplugObserver>,
}

// SAFETY: `HotplugGuard` lives forever in a `OnceLock` and only touches atomics/mutexes/retained sessions.
unsafe impl Send for HotplugGuard {}
// SAFETY: `HotplugGuard` is immutable after initialization in `OnceLock`.
unsafe impl Sync for HotplugGuard {}

fn ensure_hotplug_listener() {
    static ONCE: OnceLock<HotplugGuard> = OnceLock::new();
    ONCE.get_or_init(|| {
        let discovery = camera_discovery_sessions();
        let initial = discovery_device_ids(&discovery);
        let obs = HotplugObserver::new(discovery, initial);
        let key_path = NSString::from_str("devices");
        let null_ctx: *mut c_void = std::ptr::null_mut();
        // SAFETY: observer and retained discovery sessions both stay alive for the process lifetime
        // via `OnceLock`, so notifications and KVO registrations never outlive either object.
        unsafe {
            let center = NSNotificationCenter::defaultCenter();
            center.addObserver_selector_name_object(
                &obs,
                sel!(hotplugConnected:),
                Some(AVCaptureDeviceWasConnectedNotification),
                None,
            );
            center.addObserver_selector_name_object(
                &obs,
                sel!(hotplugDisconnected:),
                Some(AVCaptureDeviceWasDisconnectedNotification),
                None,
            );
            for s in &obs.ivars().sessions {
                let _: () =
                    msg_send![&**s, addObserver: &*obs, forKeyPath: &*key_path, options: 0usize, context: null_ctx];
            }
        }
        HotplugGuard { _observer: obs }
    });
}

/// Returns newly connected device IDs if AVFoundation fired `WasConnected` since `since_seq`.
pub(crate) fn take_hotplug_connected(since_seq: &mut u64) -> Option<Vec<String>> {
    ensure_hotplug_listener();
    let cur = HOTPLUG_SEQ.load(Ordering::Acquire);
    if cur == *since_seq {
        return None;
    }
    let prev = *since_seq;
    *since_seq = cur;
    let ids = HOTPLUG_RECENT
        .lock()
        .map(|q| q.iter().filter(|(s, _)| *s > prev).map(|(_, id)| id.clone()).collect())
        .unwrap_or_default();
    Some(ids)
}

/// Why a microphone couldn't be opened through CoreAudio.
enum AuOpenFailed {
    /// Not there, or not allowed: what AVFoundation would say too.
    Final(AvError),
    /// CoreAudio couldn't (a device it has no input for): AVFoundation may.
    Other(String),
}

/// A running camera or microphone; dropping it stops.
pub struct Capture {
    /// The AVFoundation session of a camera, or of a microphone opened the old way.
    av: Option<AvParts>,
    /// A microphone opened through CoreAudio (see [`MicBackend`]).
    au: Option<AuMic>,
    /// How a camera was asked to open, and what to do when what it delivers falls short of it.
    mode: Option<Arc<CameraMode>>,
    shared: Arc<Shared>,
    /// The device opened for "the system's microphone": when the system's changes, this one
    /// has ended and the watchdog opens the new one (OBS's input follows the default too).
    follows: Option<String>,
}

/// A camera's asked mode and the watch over what it delivers (see [`ModeWatch`]).
struct CameraMode {
    spec: CameraSpec,
    /// Original active or picked size from open, used on re-ask when `OWN` has no saved entry.
    preferred_size: Option<(u32, u32)>,
    watch: Mutex<ModeWatch>,
    /// Last logged delivery time and frame count, and when the next log is due.
    log: Mutex<DeliveryLog>,
    /// The frame rate the camera is set to now (0: its own): `spec.fps`, or lower after a card
    /// that did not send its listed rate was stepped down (see [`RateWatch`]).
    fps: AtomicU32,
    /// The rate the device is configured to send (0: not watched): what [`RateWatch`] judges the
    /// camera by. It differs from `fps` when the format can't reach the rate asked (the device
    /// is then set to the most it has and that is not a shortfall).
    set_fps: AtomicU32,
    rate: Mutex<RateWatch>,
}

impl CameraMode {
    /// Reads the rate the device is set to now, for a rate that was asked for (see `set_fps`).
    fn sync_set_fps(&self, device: &AVCaptureDevice) {
        let asked = self.fps.load(Ordering::Relaxed);
        if asked != 0 {
            // SAFETY: reading the active frame duration of a live device.
            let set = configured_fps(fps_of(unsafe { device.activeVideoMinFrameDuration() }), asked);
            self.set_fps.store(set, Ordering::Relaxed);
        }
    }

    /// The spec a re-request asks for: the one opened with, at the rate it is set to now.
    fn asked_spec(&self) -> CameraSpec {
        let mut spec = self.spec.clone();
        match self.fps.load(Ordering::Relaxed) {
            0 => {}
            fps => spec.fps = Some(fps),
        }
        spec
    }
}

/// Tracks actual elapsed time between delivery rate logs so sleep/watchdog stalls or a 0-frame
/// first look never skew the reported FPS.
#[derive(Debug)]
struct DeliveryLog {
    last_at: u64,
    next_at: u64,
    frames: u64,
    /// Frames dropped as of the last line.
    dropped: u64,
    /// The newest frame time and frame count as of the last line (0: none yet).
    pts_at: u64,
    pts_frames: u64,
}

impl DeliveryLog {
    fn new(opened_at: u64) -> Self {
        Self {
            last_at: opened_at,
            next_at: opened_at.saturating_add(FIRST_LOG_NS),
            frames: 0,
            dropped: 0,
            pts_at: 0,
            pts_frames: 0,
        }
    }

    /// How many frames were dropped since the last time this was asked, given the running total.
    fn dropped_since_last(&mut self, total: u64) -> u64 {
        let new = total.saturating_sub(self.dropped);
        self.dropped = total;
        new
    }

    /// The frame rate the camera's own frame times say since the last line (the first line: since
    /// its first frame): frames over the span of their times. A device that sends 25 a second says
    /// 25 here with no drops; frames lost on the way say the device's rate here and less above.
    fn rate_by_frame_times(&mut self, frames: u64, first_pts: u64, newest_pts: u64) -> Option<f64> {
        if self.pts_at == 0 {
            self.pts_at = first_pts;
            self.pts_frames = u64::from(first_pts != 0);
        }
        let (span, count) = (newest_pts.saturating_sub(self.pts_at), frames.saturating_sub(self.pts_frames));
        if self.pts_at == 0 || span == 0 || count == 0 {
            return None;
        }
        self.pts_at = newest_pts;
        self.pts_frames = frames;
        Some(count as f64 * 1e9 / span as f64)
    }

    fn step(&mut self, now: u64, frames: u64) -> Option<f64> {
        if now < self.next_at {
            return None;
        }
        let elapsed = now.saturating_sub(self.last_at).max(1);
        let fps = frames.saturating_sub(self.frames) as f64 * 1e9 / elapsed as f64;
        self.last_at = now;
        self.next_at = now.saturating_add(LOG_EVERY_NS);
        self.frames = frames;
        Some(fps)
    }
}

/// How long what a camera delivers must be smaller than the mode picked before it is asked again.
const BELOW_FOR_NS: u64 = 2_000_000_000;
/// The least time between two such requests (a card that really sends less isn't asked in a loop).
const REASK_COOLDOWN_NS: u64 = 30_000_000_000;

/// Asking a camera for its best mode again, off the watchdog's thread (see `Capture::watch_mode`).
struct ReaskJob {
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    mode: Arc<CameraMode>,
    shared: Arc<Shared>,
    delivered: (u32, u32),
}

// SAFETY: as `Capture`: an AVCaptureSession and its device may be configured from any thread
// (Apple asks for it to be off the main one); the rest is behind mutexes and atomics.
unsafe impl Send for ReaskJob {}

/// Asking a card that does not send the rate it lists for the next lower one it lists.
struct RateJob {
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    mode: Arc<CameraMode>,
    shared: Arc<Shared>,
}

// SAFETY: as `ReaskJob`.
unsafe impl Send for RateJob {}

/// What the rate job did inside the configuration transaction.
enum RateWrite {
    /// The lower rate's duration was written.
    Wrote,
    /// The active format lists no lower fixed rate.
    NothingLower,
    /// Nothing was written (another app has the camera).
    Skipped,
}

impl RateJob {
    fn run(self) {
        // What was published inside the transaction, to put back if it does not commit.
        let published: std::cell::Cell<Option<(u32, u32)>> = std::cell::Cell::new(None);
        let done = in_config_transaction(
            &self.shared,
            || DeviceLock::acquire(&self.device),
            // SAFETY: the session is live (`self` retains it); paired with `commitConfiguration`.
            || unsafe { self.session.beginConfiguration() },
            || {
                // The rate and the active format are read here, under the configuration lock: a
                // size re-request may have changed both since the watch looked.
                let set = self.mode.set_fps.load(Ordering::Relaxed);
                // SAFETY: live device, locked for configuration by `DeviceLock`.
                unsafe {
                    if self.device.isInUseByAnotherApplication() {
                        tracing::warn!("another app has the camera open: its rate is left as it is for now");
                        return RateWrite::Skipped;
                    }
                    let ranges = rate_ranges(&self.device.activeFormat());
                    let pairs: Vec<(f64, f64)> = ranges.iter().map(|r| (r.min, r.max)).collect();
                    let Some(to) = next_rate_down(&pairs, f64::from(set)) else { return RateWrite::NothingLower };
                    let Some(t) = frame_duration_for(&ranges, to) else { return RateWrite::NothingLower };
                    self.device.setActiveVideoMinFrameDuration(t);
                    self.device.setActiveVideoMaxFrameDuration(t);
                    // Published while the configuration is still serialized, so a size re-request
                    // waiting for it asks for the rate the device has.
                    published.set(Some((self.mode.fps.load(Ordering::Relaxed), set)));
                    self.mode.fps.store(to, Ordering::Relaxed);
                    self.mode.set_fps.store(to, Ordering::Relaxed);
                    tracing::warn!(
                        from = set,
                        to,
                        "the camera does not send the frame rate it lists: asked for the next lower one"
                    );
                    RateWrite::Wrote
                }
            },
            // SAFETY: paired 1-to-1 with `beginConfiguration` after it succeeded.
            || unsafe { self.session.commitConfiguration() },
        );
        let outcome = match done {
            Some((RateWrite::Wrote, true)) => RateOutcome::Applied,
            Some((RateWrite::NothingLower, _)) => RateOutcome::NothingLower,
            _ => {
                if let Some((fps, set_fps)) = published.get() {
                    self.mode.fps.store(fps, Ordering::Relaxed);
                    self.mode.set_fps.store(set_fps, Ordering::Relaxed);
                }
                RateOutcome::Failed
            }
        };
        if let Ok(mut w) = self.mode.rate.lock() {
            w.finish(now_ns(), outcome);
        }
    }
}

fn try_objc<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    match objc2::exception::catch(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("{what}: {}", e.map(|e| e.to_string()).unwrap_or_default());
            None
        }
    }
}

struct CommitGuard<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> CommitGuard<F> {
    fn commit(mut self) -> bool {
        match self.0.take() {
            Some(commit) => try_objc("the camera wouldn't commit configuration", commit).is_some(),
            None => true,
        }
    }
}

impl<F: FnOnce()> Drop for CommitGuard<F> {
    fn drop(&mut self) {
        if let Some(commit) = self.0.take() {
            try_objc("the camera wouldn't commit configuration", commit);
        }
    }
}

struct ReaskInFlightGuard<'a>(&'a CameraMode, bool);

impl<'a> ReaskInFlightGuard<'a> {
    fn new(mode: &'a CameraMode) -> Self {
        Self(mode, true)
    }

    fn finish(mut self, size: (u32, u32), count_after: u64) {
        self.1 = false;
        if let Ok(mut w) = self.0.watch.lock() {
            w.finish_reask(Some(size), count_after);
        }
    }
}

impl Drop for ReaskInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.1
            && let Ok(mut w) = self.0.watch.lock()
        {
            w.finish_reask(None, 0);
        }
    }
}

/// Runs `apply` inside the camera's configuration transaction: not once the capture is being
/// torn down, with the device locked and the session's configuration serialized with teardown.
/// Gives what `apply` made and whether the configuration committed; None when it could not run.
fn in_config_transaction<L, R>(
    shared: &Shared,
    acquire_lock: impl FnOnce() -> Option<L>,
    begin_config: impl FnOnce(),
    apply: impl FnOnce() -> R,
    commit_config: impl FnOnce(),
) -> Option<(R, bool)> {
    if shared.dropping.load(Ordering::Acquire) {
        return None;
    }
    let lock = acquire_lock()?;
    let cfg_guard = shared.config_lock.lock().ok()?;
    if shared.dropping.load(Ordering::Acquire) {
        return None;
    }
    try_objc("the camera wouldn't begin configuration", begin_config)?;
    let commit = CommitGuard(Some(commit_config));
    if shared.dropping.load(Ordering::Acquire) {
        return None;
    }
    let applied = try_objc("the camera wouldn't take its mode again", apply);
    let committed = commit.commit();
    drop(cfg_guard);
    drop(lock);
    applied.map(|r| (r, committed))
}

fn run_reask<L>(
    shared: &Shared,
    mode: &CameraMode,
    delivered: (u32, u32),
    acquire_lock: impl FnOnce() -> Option<L>,
    begin_config: impl FnOnce(),
    apply: impl FnOnce() -> (Option<crate::notices::Notice>, Option<(u32, u32)>),
    commit_config: impl FnOnce(),
) {
    let guard = ReaskInFlightGuard::new(mode);
    let Some(((notice, Some(size)), true)) =
        in_config_transaction(shared, acquire_lock, begin_config, apply, commit_config)
    else {
        return;
    };
    let count_after = shared.count.load(Ordering::Acquire);
    tracing::warn!(
        delivered = ?delivered,
        picked = ?size,
        "the camera sends less than it was set to: asking for its best mode again"
    );
    guard.finish(size, count_after);
    if let Some(n) = notice
        && let Ok(mut slot) = shared.pending_notice.lock()
    {
        *slot = Some(n);
    }
}

impl ReaskJob {
    fn run(self) {
        run_reask(
            &self.shared,
            &self.mode,
            self.delivered,
            || DeviceLock::acquire(&self.device),
            // SAFETY: the session is live (`self` retains it); paired with `commitConfiguration`.
            || unsafe { self.session.beginConfiguration() },
            || {
                // SAFETY: live session and device; `beginConfiguration` succeeded above and `DeviceLock` is held.
                unsafe {
                    if self.session.canSetSessionPreset(AVCaptureSessionPresetInputPriority) {
                        self.session.setSessionPreset(AVCaptureSessionPresetInputPriority);
                    }
                }
                let applied = apply_format_with_own(&self.device, &self.mode.asked_spec(), self.mode.preferred_size);
                if applied.1.is_some() {
                    // A new format: the rate it is set to, and what a rate watch settled on, are new too.
                    self.mode.sync_set_fps(&self.device);
                    if let Ok(mut w) = self.mode.rate.lock() {
                        w.reset(now_ns());
                    }
                }
                applied
            },
            // SAFETY: paired 1-to-1 with `beginConfiguration` after it succeeded.
            || unsafe { self.session.commitConfiguration() },
        );
    }
}

/// How long after a camera opens its delivered rate and format are first logged, and how often after.
const FIRST_LOG_NS: u64 = 10_000_000_000;
const LOG_EVERY_NS: u64 = 60_000_000_000;

/// The one line for a source that really sends less than the canvas wants (and could not be
/// asked into more), or None when it is big enough.
fn below_canvas_notice(name: &str, got: (u32, u32), floor: u64) -> Option<crate::notices::Notice> {
    (u64::from(got.0) * u64::from(got.1) < floor).then(|| crate::notices::Notice {
        key: "camera-below-canvas",
        line: format!("{name} is sending {}×{}: smaller than the canvas.", got.0, got.1),
        detail: "The device sends fewer pixels than the canvas has, so the picture may look soft. \
                 If it is a console or camera on an HDMI capture card, set its output to 1080p."
            .into(),
    })
}

/// What one look at a camera's delivered size says.
#[derive(Debug, PartialEq, Eq)]
enum ModeStep {
    Fine,
    /// It has sent less than the mode picked for a while: ask for the best mode again.
    Rerequest,
    /// Asked again and it still sends this size: the source really is that, said once.
    Below((u32, u32)),
}

/// Whether a camera still delivers the size it was set to. A capture card that renegotiates
/// (a console switching modes, a replug) can come back at 640×480 inside a session that was set
/// to 1080p; the mode is asked for again, after a cooldown, and a source that really is smaller is
/// accepted after one try, not asked for over and over.
#[derive(Debug, Default)]
struct ModeWatch {
    picked: Option<(u32, u32)>,
    below_since: Option<u64>,
    last_ask: u64,
    /// The smaller size a re-request was dispatched for (`None` once the worker finishes).
    in_flight: Option<(u32, u32)>,
    /// The smaller size after a successful re-request and the frame count at apply time, so
    /// stale pre-apply deliveries never confirm the smaller mode.
    asked_at: Option<((u32, u32), u64)>,
    accepted: Option<(u32, u32)>,
}

impl ModeWatch {
    fn step(&mut self, now: u64, delivered: (u32, u32), count: u64) -> ModeStep {
        let area = |d: (u32, u32)| u64::from(d.0) * u64::from(d.1);
        let Some(picked) = self.picked else { return ModeStep::Fine };
        // Within a tenth of the area is the size it was set to (a crop, an odd line).
        if area(delivered) * 10 >= area(picked) * 9 {
            self.below_since = None;
            self.asked_at = None;
            self.accepted = None;
            return ModeStep::Fine;
        }
        if self.in_flight.is_some() {
            return ModeStep::Fine;
        }
        if let Some((_, applied_count)) = self.asked_at
            && count <= applied_count
        {
            return ModeStep::Fine;
        }
        if self.accepted == Some(delivered) {
            return ModeStep::Fine;
        }
        let since = *self.below_since.get_or_insert(now);
        if now.saturating_sub(since) < BELOW_FOR_NS {
            return ModeStep::Fine;
        }
        if let Some((asked, _)) = self.asked_at
            && asked == delivered
        {
            self.accepted = Some(delivered);
            self.asked_at = None;
            return ModeStep::Below(delivered);
        }
        if self.last_ask != 0 && now.saturating_sub(self.last_ask) < REASK_COOLDOWN_NS {
            return ModeStep::Fine;
        }
        self.last_ask = now;
        self.in_flight = Some(delivered);
        self.below_since = None;
        ModeStep::Rerequest
    }

    fn finish_reask(&mut self, applied: Option<(u32, u32)>, count: u64) {
        let asked = self.in_flight.take();
        self.below_since = None;
        if let Some(size) = applied {
            self.picked = Some(size);
            self.asked_at = asked.map(|s| (s, count));
        } else {
            self.asked_at = None;
        }
    }
}

/// One frame-rate range of a format as the device reports it (rates and the matching durations).
#[derive(Clone, Copy)]
struct RateRange {
    min: f64,
    max: f64,
    min_dur: CMTime,
    max_dur: CMTime,
}

/// The frame duration to set on a format for `want_fps`, from its ranges: a fixed rate (a range
/// of one rate, as capture cards list them) takes its own duration; a continuous range is clamped;
/// a rate no range holds takes the nearest range's end.
fn frame_duration_for(ranges: &[RateRange], want_fps: u32) -> Option<CMTime> {
    let want = f64::from(want_fps);
    // The nearest range that holds the rate (30 and 29.97 may both be listed).
    let off = |r: &RateRange| if want < r.min { r.min - want } else { (want - r.max).max(0.0) };
    let holds = |r: &&RateRange| r.min - 0.5 <= want && want <= r.max + 0.5;
    match ranges.iter().filter(holds).min_by(|a, b| off(a).total_cmp(&off(b))) {
        Some(r) if (r.max - r.min).abs() < 0.01 => Some(r.min_dur),
        Some(r) => Some(clamp_frame_duration(want_fps, r.min_dur, r.max_dur)),
        None => {
            let gap = |r: &RateRange| if want > r.max { want - r.max } else { r.min - want };
            ranges
                .iter()
                .min_by(|a, b| gap(a).total_cmp(&gap(b)))
                .map(|r| if want > r.max { r.min_dur } else { r.max_dur })
        }
    }
}

/// The frame rates (min, max) of a format's ranges.
fn rate_ranges(format: &objc2_av_foundation::AVCaptureDeviceFormat) -> Vec<RateRange> {
    // SAFETY: reading the frame rate ranges of a live device format.
    unsafe {
        format
            .videoSupportedFrameRateRanges()
            .iter()
            .map(|r| RateRange {
                min: r.minFrameRate(),
                max: r.maxFrameRate(),
                min_dur: r.minFrameDuration(),
                max_dur: r.maxFrameDuration(),
            })
            .collect()
    }
}

/// The lowest rate a card is stepped down to (never to a slideshow).
const MIN_STEP_FPS: f64 = 15.0;

/// The next fixed rate below `asked` (highest first) a format lists: the one to try when the
/// device does not really send the rate it advertises. None when there is no such rate.
fn next_rate_down(ranges: &[(f64, f64)], asked: f64) -> Option<u32> {
    ranges
        .iter()
        .filter(|(lo, hi)| (hi - lo).abs() < 0.01)
        .map(|&(_, hi)| hi)
        .filter(|&r| r + 0.5 < asked && r >= MIN_STEP_FPS)
        .max_by(f64::total_cmp)
        .map(|r| r.round() as u32)
}

/// Rates this far up and over are fixed-rate cards listing more than USB 2.0 carries; a webcam's
/// 30 that halves in a dim room is not stepped down (it would stay slow after the light came back).
const RATE_WATCH_MIN_FPS: u32 = 48;
/// What the camera sends, as a share of what it was set to, below which it "does not send it".
const RATE_LOW_SHARE: f64 = 0.75;
/// Below this share it is a stall (the watchdog's), not a slow device.
const RATE_STALL_SHARE: f64 = 0.2;
/// After a camera opens, or is set to a rate again, before its rate is judged.
const RATE_WARMUP_NS: u64 = 5_000_000_000;
/// How long it must send less, look after look, before it is asked for a lower rate.
const RATE_BELOW_FOR_NS: u64 = 6_000_000_000;
/// The least time one rate look covers.
const RATE_WINDOW_NS: u64 = 1_000_000_000;

/// Whether a camera set to a fixed rate really sends it (see `Capture::watch_mode`). A card can
/// list 1080p50 and send 25; when it does, for long and with no frames dropped on our side, the
/// next listed rate is asked for instead of leaving it paced at a rate it can't keep.
#[derive(Debug, Default)]
struct RateWatch {
    warm_until: u64,
    /// The start of the look in progress: (time, frame count, frames dropped).
    window: Option<(u64, u64, u64)>,
    below_since: Option<u64>,
    in_flight: bool,
    settled: bool,
}

impl RateWatch {
    fn new(opened_at: u64) -> Self {
        Self { warm_until: opened_at.saturating_add(RATE_WARMUP_NS), ..Self::default() }
    }

    /// True when the rate asked should be stepped down now (the caller then runs the job and ends
    /// it with [`RateWatch::finish`]). `count` and `dropped` are running totals.
    fn step(&mut self, now: u64, count: u64, dropped: u64, asked: f64) -> bool {
        if self.in_flight || self.settled || asked < f64::from(RATE_WATCH_MIN_FPS) {
            return false;
        }
        if now < self.warm_until {
            self.window = None;
            self.below_since = None;
            return false;
        }
        let Some((at, frames, drops)) = self.window else {
            self.window = Some((now, count, dropped));
            return false;
        };
        let elapsed = now.saturating_sub(at);
        if elapsed < RATE_WINDOW_NS {
            return false;
        }
        self.window = Some((now, count, dropped));
        let seconds = elapsed as f64 / 1e9;
        let fps = count.saturating_sub(frames) as f64 / seconds;
        let dropped_fps = dropped.saturating_sub(drops) as f64 / seconds;
        // Frames lost on our side (late or no buffer) explain a low count: that is not the card.
        let ours = dropped_fps >= asked * 0.05;
        if fps >= asked * RATE_LOW_SHARE || fps < asked * RATE_STALL_SHARE || ours {
            self.below_since = None;
            return false;
        }
        let since = *self.below_since.get_or_insert(now);
        if now.saturating_sub(since) < RATE_BELOW_FOR_NS {
            return false;
        }
        self.below_since = None;
        self.in_flight = true;
        true
    }

    /// The camera was set to another format: what was learnt about the last one is dropped.
    fn reset(&mut self, now: u64) {
        self.window = None;
        self.below_since = None;
        self.settled = false;
        self.warm_until = now.saturating_add(RATE_WARMUP_NS);
    }

    /// The step-down job is over.
    fn finish(&mut self, now: u64, outcome: RateOutcome) {
        self.in_flight = false;
        self.window = None;
        self.below_since = None;
        match outcome {
            RateOutcome::NothingLower => self.settled = true,
            RateOutcome::Applied | RateOutcome::Failed => self.warm_until = now.saturating_add(RATE_WARMUP_NS),
        }
    }
}

/// How a step-down ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateOutcome {
    /// A lower rate was set: judge the camera again once it has warmed up.
    Applied,
    /// The format lists no lower fixed rate: leave it as it is.
    NothingLower,
    /// The device could not be configured now (busy, or used by another app): try again later.
    Failed,
}

fn fourcc_text(f: u32) -> String {
    let b = f.to_be_bytes();
    if b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
        String::from_utf8_lossy(&b).into_owned()
    } else {
        format!("{f:#x}")
    }
}

struct AvParts {
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    _observer: NotificationGuard,
    _output: Retained<Output>,
    _queue: dispatch2::DispatchRetained<DispatchQueue>,
}

// SAFETY: `AvParts` is exclusively owned by `Capture` until moved once into teardown; its
// AVFoundation handles may be stopped and released off the creating thread, and its other
// fields hold thread-safe shared state.
unsafe impl Send for AvParts {}

/// A microphone that runs on its own CoreAudio unit (AUHAL, through cpal) per device.
struct AuMic {
    sound: crate::sound_in::SoundIn,
    watch: Arc<super::mic_watch::Open>,
}

/// What a microphone is opened with. CoreAudio gives each device its own unit, so one device's
/// trouble (or an AVFoundation session beside it being interrupted) does not stop another;
/// AVFoundation shares its audio routing between the sessions of an app. The old way stays as
/// the one switch to go back to: `FERROCAST_MIC_BACKEND=avfoundation`, and it is used by itself
/// when a device can't be opened through CoreAudio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicBackend {
    CoreAudio,
    AvFoundation,
}

pub(crate) fn mic_backend() -> MicBackend {
    mic_backend_from(std::env::var("FERROCAST_MIC_BACKEND").ok().as_deref())
}

fn mic_backend_from(setting: Option<&str>) -> MicBackend {
    match setting.map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("avfoundation") || s.eq_ignore_ascii_case("avf") => MicBackend::AvFoundation,
        _ => MicBackend::CoreAudio,
    }
}

/// Reports a device that appeared on CoreAudio's list, as AVFoundation's own hotplug does.
pub(super) fn record_connected(uid: &str) {
    record_hotplug_connected(uid.to_string());
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").field("received", &self.received()).finish()
    }
}

// SAFETY: AVCaptureSession may be started and stopped from any thread; the shared state is
// behind mutexes and atomics.
unsafe impl Send for Capture {}

fn open(id: &str, video: bool) -> Result<Retained<AVCaptureDeviceInput>, AvError> {
    // SAFETY: looking a device up by id and opening it; both return owned objects or errors.
    unsafe {
        let device = AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)).ok_or_else(|| {
            AvError::Source(format!("the {} isn't connected", if video { "camera" } else { "microphone" }))
        })?;
        AVCaptureDeviceInput::deviceInputWithDevice_error(&device).map_err(|e| {
            AvError::Source(format!(
                "the {} couldn't open ({}); allow it for Ferrocast in System Settings → Privacy & Security, or close the app using it",
                if video { "camera" } else { "microphone" },
                e.localizedDescription()
            ))
        })
    }
}

/// The sizes and top frame rates a camera (by its unique id) has: what its Size and Frame rate
/// lists offer, so a capture card isn't offered a 4K it can't send. Empty when it isn't
/// connected.
pub fn modes(id: &str) -> Vec<(u32, u32, f64)> {
    // SAFETY: looking a device up by id and reading its formats; nothing is set.
    unsafe {
        let Some(device) = AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)) else { return Vec::new() };
        device
            .formats()
            .iter()
            .map(|f| {
                let d = CMVideoFormatDescriptionGetDimensions(&f.formatDescription());
                let top = f.videoSupportedFrameRateRanges().iter().map(|r| r.maxFrameRate()).fold(0.0, f64::max);
                (u32::try_from(d.width).unwrap_or(0), u32::try_from(d.height).unwrap_or(0), top)
            })
            .filter(|m| m.0 > 0 && m.1 > 0)
            .collect()
    }
}

/// Each camera's own size (its format before Ferrocast first changed it), by unique id: what
/// "Its own" means for the rest of the run (AVFoundation keeps the last format set).
/// Each camera's own size, by unique id.
type OwnModes = std::collections::HashMap<String, (u32, u32)>;
static OWN: std::sync::Mutex<Option<OwnModes>> = std::sync::Mutex::new(None);

/// Active dimensions of `device`'s current format.
fn active_dims(device: &AVCaptureDevice) -> Option<(u32, u32)> {
    // SAFETY: reading active format dimensions of live device.
    let d = unsafe { CMVideoFormatDescriptionGetDimensions(&device.activeFormat().formatDescription()) };
    let dims = (u32::try_from(d.width).ok()?, u32::try_from(d.height).ok()?);
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

/// Returns the device's pre-configuration size (if remembered) or its active format size,
/// without latching an arbitrary third-party format before Ferrocast configures the device.
fn own_of(device: &AVCaptureDevice) -> Option<(u32, u32)> {
    // SAFETY: reading uniqueID of live device.
    let id = unsafe { device.uniqueID() }.to_string();
    if let Ok(all) = OWN.lock()
        && let Some(cached) = all.as_ref().and_then(|m| m.get(&id).copied())
    {
        return Some(cached);
    }
    active_dims(device)
}

/// Remembers `device`'s initial format dims right before Ferrocast changes its `activeFormat`.
fn remember_own(device: &AVCaptureDevice) {
    let Some(dims) = active_dims(device) else { return };
    // SAFETY: reading uniqueID of live device.
    let id = unsafe { device.uniqueID() }.to_string();
    let mut all = OWN.lock().unwrap_or_else(|e| e.into_inner());
    all.get_or_insert_with(Default::default).entry(id).or_insert(dims);
}

/// A camera's own size (by unique id), as [`own_of`]; None when it isn't connected.
pub fn own_size(id: &str) -> Option<(u32, u32)> {
    // SAFETY: looking a device up by id.
    let device = unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)) }?;
    own_of(&device)
}

const FOURCC_MJPEG_DMB1: u32 = u32::from_be_bytes(*b"dmb1");
const FOURCC_JPEG: u32 = u32::from_be_bytes(*b"jpeg");
const USB_TRANSPORT: i32 = i32::from_be_bytes(*b"usb ");
/// Bluetooth inputs (AirPods, headsets): macOS drops them to a 16 kHz call profile when used.
const BLUETOOTH_TRANSPORT: i32 = i32::from_be_bytes(*b"blue");
const BLUETOOTH_LE_TRANSPORT: i32 = i32::from_be_bytes(*b"blea");

/// A camera format entry with its FourCC subtype.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Format {
    pub width: u32,
    pub height: u32,
    pub max_fps: f64,
    pub fourcc: u32,
}

fn fourcc_rank(f: &Format, usb: bool) -> u8 {
    let raw_bps = f64::from(f.width) * f64::from(f.height) * f.max_fps * 12.0;
    let prefer_mjpeg = usb && raw_bps > 300_000_000.0;
    if f.fourcc == FOURCC_MJPEG_DMB1 || f.fourcc == FOURCC_JPEG {
        return if prefer_mjpeg { 6 } else { 5 };
    }
    if f.fourcc == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        || f.fourcc == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
    {
        return if prefer_mjpeg { 5 } else { 6 };
    }
    if f.fourcc == kCVPixelFormatType_422YpCbCr8_yuvs
        || f.fourcc == kCVPixelFormatType_422YpCbCr8
        || f.fourcc == kCVPixelFormatType_422YpCbCr8FullRange
    {
        return 4;
    }
    if f.fourcc == kCVPixelFormatType_32BGRA
        || f.fourcc == kCVPixelFormatType_32ARGB
        || f.fourcc == kCVPixelFormatType_32RGBA
    {
        return 3;
    }
    if f.fourcc == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        || f.fourcc == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
    {
        return 1;
    }
    2
}

/// Picks the highest-ranked mode among candidates whose rate is within 0.1 fps of the fastest
/// candidate in the group (e.g. 59.94 vs 60.0), so USB2 MJPEG beats uncompressed YUY2/422 and
/// selection never depends on format list order.
fn best_rate_and_fourcc(candidates: &[(usize, &Format)], usb: bool) -> Option<usize> {
    let top_fps = candidates.iter().map(|(_, f)| f.max_fps).max_by(f64::total_cmp)?;
    candidates
        .iter()
        .copied()
        .filter(|(_, f)| !top_fps.is_finite() || f.max_fps + 0.1 >= top_fps)
        .max_by(|(_, a), (_, b)| {
            fourcc_rank(a, usb).cmp(&fourcc_rank(b, usb)).then_with(|| a.max_fps.total_cmp(&b.max_fps))
        })
        .map(|(i, _)| i)
}

/// Below this area (1280×720) a device's own mode is taken for a fallback, not a choice.
const MIN_OWN_AREA: u64 = 1280 * 720;

/// The area a picture should have at least (the owner's rule, 1 Dec): 1080p, or the canvas when
/// that is smaller (never under 720p). A mode this big beats a faster one that is smaller when a
/// device can't do both; a size picked by hand always wins over this.
const FULL_HD_AREA: u64 = 1920 * 1080;
static CANVAS_AREA: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tells the cameras the canvas they feed (so "big enough" means the canvas, up to 1080p).
pub fn set_canvas(width: u32, height: u32) {
    CANVAS_AREA.store(u64::from(width) * u64::from(height), Ordering::Relaxed);
}

fn preferred_floor() -> u64 {
    floor_for_canvas(CANVAS_AREA.load(Ordering::Relaxed))
}

fn floor_for_canvas(canvas_area: u64) -> u64 {
    if canvas_area == 0 { FULL_HD_AREA } else { canvas_area.clamp(MIN_OWN_AREA, FULL_HD_AREA) }
}

/// Slowest rate a mode may have and still be preferred for its size (a "1080p5" is not).
const FLOOR_MIN_FPS: f64 = 23.5;

fn big_enough(f: &Format, floor: u64) -> bool {
    u64::from(f.width) * u64::from(f.height) >= floor && f.max_fps >= FLOOR_MIN_FPS
}

/// What a capture card on a small mode, when it can do better, says on the dashboard (only when
/// no size was picked by hand).
fn low_mode_notice(
    name: &str,
    asked_size: Option<(u32, u32)>,
    picked: &Format,
    list: &[Format],
    floor: u64,
) -> Option<crate::notices::Notice> {
    if asked_size.is_some() {
        return None;
    }
    let area = |f: &Format| u64::from(f.width) * u64::from(f.height);
    let better = list.iter().any(|f| big_enough(f, floor));
    (area(picked) < floor && better).then(|| crate::notices::Notice {
        key: "camera-low-mode",
        line: format!("{name} is sending {}×{}: it may look soft.", picked.width, picked.height),
        detail: format!(
            "The device is on a small picture mode ({}×{}) though it can send more. \
             Pick a size in its settings, or unplug it and plug it in again.",
            picked.width, picked.height
        ),
    })
}

/// Format selector that also breaks ties by compressed vs raw FourCC on USB2 capture cards.
pub(crate) fn pick_format_for(
    formats: &[Format],
    size: Option<(u32, u32)>,
    fps: Option<u32>,
    own: Option<(u32, u32)>,
    usb: bool,
    floor: u64,
) -> Option<usize> {
    if size.is_none() && fps.is_none() {
        return None;
    }
    let area_of = |f: &Format| u64::from(f.width) * u64::from(f.height);
    let any_big = formats.iter().any(|f| big_enough(f, floor));
    // If no mode meets the canvas floor, fall back to 720p (`MIN_OWN_AREA`) when any mode meets
    // that so a larger canvas never downgrades a 720p-max camera to 480p60.
    let eff_floor =
        if any_big || !formats.iter().any(|f| big_enough(f, MIN_OWN_AREA)) { floor } else { floor.min(MIN_OWN_AREA) };
    // Only a rate asked: its own size when that reaches it ("Its own" with 30 kept a card's
    // 1080p, not 1440p it only upscales to; review, 18 Nov). Not when "its own" is a small
    // fallback: a capture card plugged in again comes up at 640×480 whatever it did before, and
    // keeping that left the game soft for the rest of the stream (29 Nov).
    // The size comes before the rate (1 Dec): a card that can't give a full-size picture at the
    // rate asked gives the full size at the rate it has, not a smaller picture at the rate. Only
    // when no mode is big enough does the rate come first, as before.
    if size.is_none()
        && let Some((w, h)) = own
        && (u64::from(w) * u64::from(h) >= floor
            || (!any_big
                && (u64::from(w) * u64::from(h) >= MIN_OWN_AREA
                    // A small one is still kept when nothing bigger reaches the rate (a card with
                    // no 720p60 keeps 480p60 rather than a 720p it can only give 30 fps in).
                    || !formats.iter().any(|f| area_of(f) >= MIN_OWN_AREA && f.max_fps + 0.5 >= f64::from(fps.unwrap_or(0))))))
    {
        let want = f64::from(fps.unwrap_or(0));
        let own_candidates: Vec<(usize, &Format)> = formats
            .iter()
            .enumerate()
            .filter(|(_, f)| f.width == w && f.height == h && f.max_fps + 0.5 >= want)
            .collect();
        if let Some(best) = best_rate_and_fourcc(&own_candidates, usb) {
            return Some(best);
        }
    }
    let want_fps = f64::from(fps.unwrap_or(0));
    let area = |(w, h): (u32, u32)| u64::from(w) * u64::from(h);
    // Within 2% of the shape asked.
    let (aw, ah) = size.unwrap_or((16, 9));
    let shaped = |f: &Format| {
        let (a, b) = (f64::from(f.width) * f64::from(ah), f64::from(f.height) * f64::from(aw));
        b > 0.0 && (a / b - 1.0).abs() <= 0.02
    };
    let reaches = |f: &Format| f.max_fps + 0.5 >= want_fps;

    // Explicit size asked: keep shape preference first, then closest area at/under it, then rate.
    if let Some(s) = size {
        let eligible: Vec<(usize, &Format)> =
            formats.iter().enumerate().filter(|(_, f)| area_of(f) <= area(s)).collect();
        let best_key = eligible.iter().map(|(_, f)| (shaped(f), area_of(f), reaches(f))).max()?;
        let tied: Vec<(usize, &Format)> =
            eligible.into_iter().filter(|(_, f)| (shaped(f), area_of(f), reaches(f)) == best_key).collect();
        return best_rate_and_fourcc(&tied, usb);
    }

    // Rate-only request: enforce the floor first (owner's rule: full size before shape/rate),
    // keep shape preference within each floor tier, then prefer reaching the requested rate.
    let best_key = formats.iter().map(|f| (big_enough(f, eff_floor), shaped(f), reaches(f))).max()?;
    let (best_floor, _, best_reaches) = best_key;
    let mut tier: Vec<(usize, &Format)> = formats
        .iter()
        .enumerate()
        .filter(|(_, f)| (big_enough(f, eff_floor), shaped(f), reaches(f)) == best_key)
        .collect();
    if best_floor && !best_reaches {
        // Fallback among floor-eligible modes when none reaches the rate: take the fastest
        // eligible rate first, keep modes within 0.1 fps of it, then pick the smallest area.
        let top_fps = tier.iter().map(|(_, f)| f.max_fps).max_by(f64::total_cmp)?;
        tier.retain(|(_, f)| !top_fps.is_finite() || f.max_fps + 0.1 >= top_fps);
    }
    let best_area = if best_floor {
        tier.iter().map(|(_, f)| area_of(f)).min()?
    } else {
        tier.iter().map(|(_, f)| area_of(f)).max()?
    };
    tier.retain(|(_, f)| area_of(f) == best_area);
    best_rate_and_fourcc(&tier, usb)
}

/// The camera format to use for a size and frame rate asked: among `formats` (width, height,
/// highest frame rate), the asked size that reaches the frame rate; else the asked size at its
/// best rate; else the nearest size at or under it. None when nothing was asked, or no format.
pub fn pick_format(
    formats: &[(u32, u32, f64)],
    size: Option<(u32, u32)>,
    fps: Option<u32>,
    own: Option<(u32, u32)>,
) -> Option<usize> {
    let mapped: Vec<Format> =
        formats.iter().map(|&(width, height, max_fps)| Format { width, height, max_fps, fourcc: 0 }).collect();
    pick_format_for(&mapped, size, fps, own, false, FULL_HD_AREA)
}

/// When a USB capture card defaults to a slow uncompressed format (<24 fps, e.g. MacroSilicon
/// 1080p5 `yuvs`) under "Its own" settings, synthesize a rate-only spec so `configure` picks the
/// full-rate MJPEG mode instead of leaving it stuck at 5 fps.
fn auto_usb_spec(id: &str, own: Option<(u32, u32)>, active_top_fps: f64, formats: &[Format]) -> Option<CameraSpec> {
    if !(active_top_fps > 0.0 && active_top_fps < 24.0) {
        return None;
    }
    if !formats.iter().any(|f| f.max_fps >= 24.0) {
        return None;
    }
    let own_max = own
        .map(|(w, h)| formats.iter().filter(|f| f.width == w && f.height == h).map(|f| f.max_fps).fold(0.0, f64::max))
        .unwrap_or(0.0);
    let target_fps = if own_max >= 59.5 {
        60
    } else if own_max >= 24.0 {
        own_max.round() as u32
    } else {
        30
    };
    Some(CameraSpec { id: id.to_string(), size: None, fps: Some(target_fps) })
}

fn device_formats(
    device: &AVCaptureDevice,
) -> (Retained<NSArray<objc2_av_foundation::AVCaptureDeviceFormat>>, Vec<Format>) {
    // SAFETY: reading formats and immutable format descriptions of live device.
    unsafe {
        let formats = device.formats();
        let list = formats
            .iter()
            .map(|f| {
                let desc = f.formatDescription();
                let d = CMVideoFormatDescriptionGetDimensions(&desc);
                let fourcc = desc.media_sub_type();
                let max_fps = f.videoSupportedFrameRateRanges().iter().map(|r| r.maxFrameRate()).fold(0.0, f64::max);
                Format {
                    width: u32::try_from(d.width).unwrap_or(0),
                    height: u32::try_from(d.height).unwrap_or(0),
                    max_fps,
                    fourcc,
                }
            })
            .collect();
        (formats, list)
    }
}

/// The frame rate a duration stands for (0 when it is not a real duration).
fn fps_of(t: CMTime) -> f64 {
    if t.value <= 0 || t.timescale <= 0 { 0.0 } else { f64::from(t.timescale) / t.value as f64 }
}

/// The rate a device is configured to send: the one its frame duration stands for (rounded), or
/// the one asked when it has none.
fn configured_fps(duration_fps: f64, asked: u32) -> u32 {
    if duration_fps >= 0.5 { duration_fps.round() as u32 } else { asked }
}

/// What the device is set to right now, for the log: size, pixel format, the rates its frame
/// durations stand for and whether another app has it open (a card shared with another app is
/// paced by both).
fn active_setting(device: &AVCaptureDevice) -> String {
    // SAFETY: reading the active format and durations of a live device.
    unsafe {
        let format = device.activeFormat();
        let d = CMVideoFormatDescriptionGetDimensions(&format.formatDescription());
        format!(
            "{}x{} {} min_duration_fps={:.2} max_duration_fps={:.2} in_use_by_another_app={}",
            d.width,
            d.height,
            fourcc_text(format.formatDescription().media_sub_type()),
            fps_of(device.activeVideoMinFrameDuration()),
            fps_of(device.activeVideoMaxFrameDuration()),
            device.isInUseByAnotherApplication(),
        )
    }
}

fn active_top_fps(device: &AVCaptureDevice) -> f64 {
    // SAFETY: reading active format frame rate ranges of live device.
    unsafe {
        device.activeFormat().videoSupportedFrameRateRanges().iter().map(|r| r.maxFrameRate()).fold(0.0, f64::max)
    }
}

fn watch_mode_for_open(
    spec: &CameraSpec,
    effective_spec: Option<CameraSpec>,
    picked: Option<(u32, u32)>,
    active_dims: Option<(u32, u32)>,
    active_fps: f64,
    opened_at: u64,
) -> CameraMode {
    let picked = picked.or(active_dims);
    let watch_spec = effective_spec.unwrap_or_else(|| {
        // Rate-only spec from the active mode so mid-session drops can re-ask for it without
        // having touched the format the camera opened in.
        let fps = if active_fps >= 1.0 { active_fps.round().clamp(1.0, 240.0) as u32 } else { 30 };
        CameraSpec { id: spec.id.clone(), size: None, fps: Some(fps) }
    });
    CameraMode {
        spec: watch_spec,
        preferred_size: picked,
        watch: Mutex::new(ModeWatch { picked, ..ModeWatch::default() }),
        log: Mutex::new(DeliveryLog::new(opened_at)),
        // Only a rate the owner asked for is watched: "its own" is whatever the camera does.
        fps: AtomicU32::new(spec.fps.unwrap_or(0)),
        set_fps: AtomicU32::new(spec.fps.unwrap_or(0)),
        rate: Mutex::new(RateWatch::new(opened_at)),
    }
}

fn auto_usb_spec_for_device(device: &AVCaptureDevice, id: &str) -> Option<CameraSpec> {
    // SAFETY: reading transportType of live device.
    let usb = unsafe { device.transportType() == USB_TRANSPORT };
    if !usb {
        return None;
    }
    let active_top_fps = active_top_fps(device);
    let (_, list) = device_formats(device);
    auto_usb_spec(id, own_of(device), active_top_fps, &list)
}

fn clamp_frame_duration(want_fps: u32, min_dur: CMTime, max_dur: CMTime) -> CMTime {
    // SAFETY: constructing and comparing valid CoreMedia CMTime values.
    unsafe {
        let want = CMTime::new(1, want_fps.clamp(1, 1000) as i32);
        if want.compare(min_dur) < 0 {
            min_dur
        } else if want.compare(max_dur) > 0 {
            max_dur
        } else {
            want
        }
    }
}

struct DeviceLock<'a>(&'a AVCaptureDevice);

impl<'a> DeviceLock<'a> {
    fn acquire(device: &'a AVCaptureDevice) -> Option<Self> {
        // SAFETY: locking live device for configuration; paired with `unlockForConfiguration` on Drop.
        unsafe { device.lockForConfiguration() }.ok().map(|()| Self(device))
    }
}

impl Drop for DeviceLock<'_> {
    fn drop(&mut self) {
        // SAFETY: unlocked 1-to-1 with `DeviceLock::acquire`.
        unsafe { self.0.unlockForConfiguration() };
    }
}

fn pick_format_for_apply(
    list: &[Format],
    spec: &CameraSpec,
    own: Option<(u32, u32)>,
    preferred_own: Option<(u32, u32)>,
    usb: bool,
    floor: u64,
) -> Option<usize> {
    pick_format_for(list, spec.size, spec.fps, preferred_own.or(own), usb, floor)
}

/// Applies the chosen format & clamped frame duration to a device already locked with `DeviceLock`.
fn apply_format(device: &AVCaptureDevice, spec: &CameraSpec) -> (Option<crate::notices::Notice>, Option<(u32, u32)>) {
    apply_format_with_own(device, spec, None)
}

fn apply_format_with_own(
    device: &AVCaptureDevice,
    spec: &CameraSpec,
    preferred_own: Option<(u32, u32)>,
) -> (Option<crate::notices::Notice>, Option<(u32, u32)>) {
    let (formats, list) = device_formats(device);
    let own = if preferred_own.is_none() { own_of(device) } else { None };
    let effective_own = preferred_own.or(own);
    // SAFETY: reading transportType of live device.
    let usb = unsafe { device.transportType() == USB_TRANSPORT };
    let Some(i) = pick_format_for_apply(&list, spec, own, preferred_own, usb, preferred_floor()) else {
        return (None, None);
    };
    let Some(format) = formats.iter().nth(i) else { return (None, None) };
    // `own` is the size the device had when it was first opened by this run: a card left on a
    // lower mode by an earlier run (or another app) keeps it under "Its own" whatever it could do.
    let top = list
        .iter()
        .filter(|f| f.max_fps + 0.5 >= f64::from(spec.fps.unwrap_or(0)))
        .max_by_key(|f| u64::from(f.width) * u64::from(f.height));
    tracing::info!(
        asked = ?(spec.size, spec.fps),
        own = ?effective_own,
        picked = ?list[i],
        biggest_at_that_rate = ?top.map(|f| (f.width, f.height)),
        usb,
        modes = list.len(),
        "the camera's mode for the size and frame rate asked"
    );
    let set = std::panic::AssertUnwindSafe(|| {
        // SAFETY: the format belongs to `device` and every duration is clamped within the format's
        // hardware min/max frame durations via `CMTimeCompare`.
        unsafe {
            device.setActiveFormat(&format);
            if let Some(want_fps) = spec.fps {
                let time = frame_duration_for(&rate_ranges(&format), want_fps);
                if let Some(t) = time {
                    device.setActiveVideoMinFrameDuration(t);
                    device.setActiveVideoMaxFrameDuration(t);
                }
            }
        }
    });
    if let Err(e) = objc2::exception::catch(set) {
        tracing::warn!(
            "the camera wouldn't take that size or frame rate; it keeps its own: {}",
            e.map(|e| e.to_string()).unwrap_or_default()
        );
        return (None, None);
    }
    // SAFETY: reading the name of the live device.
    let name = unsafe { device.localizedName() }.to_string();
    let notice = low_mode_notice(&name, spec.size, &list[i], &list, preferred_floor());
    if notice.is_some() {
        tracing::warn!(device = %name, width = list[i].width, height = list[i].height, "the capture is on a small mode though it can send more");
    }
    (notice, Some((list[i].width, list[i].height)))
}

fn pick_output_pixel_format(available: &[u32]) -> u32 {
    const PREFERRED: [u32; 7] = [
        kCVPixelFormatType_32BGRA,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
        kCVPixelFormatType_422YpCbCr8,
        kCVPixelFormatType_422YpCbCr8_yuvs,
        kCVPixelFormatType_32ARGB,
        kCVPixelFormatType_32RGBA,
    ];
    PREFERRED.into_iter().find(|f| available.contains(f)).unwrap_or(kCVPixelFormatType_32BGRA)
}

impl Capture {
    /// What this capture wants said on the dashboard, once (how a default microphone was chosen).
    pub fn take_notice(&self) -> Option<crate::notices::Notice> {
        self.shared.pending_notice.lock().ok().and_then(|mut n| n.take())
    }

    /// One look at what a camera delivers (the watchdog's, every second or so): logs its rate and
    /// pixel format now and then, asks for the best mode again when it sends less than it was
    /// set to (with a cooldown), and says once when the source really sends less than the canvas
    /// wants.
    pub fn watch_mode(&self) -> Option<crate::notices::Notice> {
        let (av, mode) = (self.av.as_ref()?, self.mode.as_ref()?);
        let frames = self.shared.count.load(Ordering::Acquire);
        let d = self.shared.delivered.load(Ordering::Acquire);
        if d == 0 {
            return None;
        }
        let delivered = ((d >> 32) as u32, d as u32);
        let now = now_ns();
        self.log_delivery(mode, delivered, now);
        let asked = mode.set_fps.load(Ordering::Relaxed);
        if asked >= RATE_WATCH_MIN_FPS {
            let dropped = self.shared.dropped.load(Ordering::Relaxed);
            let go = mode.rate.lock().ok().is_some_and(|mut r| r.step(now, frames, dropped, f64::from(asked)));
            if go {
                self.step_rate_down(av, mode, asked, now);
                return None;
            }
        }
        let step = mode.watch.lock().ok()?.step(now, delivered, frames);
        match step {
            ModeStep::Fine => None,
            ModeStep::Rerequest => {
                // On a thread of its own: the watchdog calls this with the engine's lock held,
                // and a device's configuration lock can take a while (the frame loop would wait).
                // Its notice (if any) comes out through `take_notice` as the open one's does.
                let job = ReaskJob {
                    session: av.session.clone(),
                    device: av.device.clone(),
                    mode: Arc::clone(mode),
                    shared: Arc::clone(&self.shared),
                    delivered,
                };
                if let Err(e) =
                    std::thread::Builder::new().name("ferrocast-camera-reask".into()).spawn(move || job.run())
                {
                    tracing::warn!("couldn't spawn camera mode re-request thread: {e}");
                    if let Ok(mut w) = mode.watch.lock() {
                        w.finish_reask(None, 0);
                    }
                }
                None
            }
            ModeStep::Below((w, h)) => {
                // SAFETY: reading the name of the live device.
                let name = unsafe { av.device.localizedName() }.to_string();
                below_canvas_notice(&name, (w, h), preferred_floor())
            }
        }
    }

    /// The camera has sent far less than the rate it was set to, for long: asks for the next lower
    /// rate its format lists (on a thread of its own, as a mode re-request), or says it lists none.
    fn step_rate_down(&self, av: &AvParts, mode: &Arc<CameraMode>, asked: u32, now: u64) {
        // SAFETY: reading the frame rate ranges of the live device's active format.
        let ranges: Vec<(f64, f64)> =
            rate_ranges(&*unsafe { av.device.activeFormat() }).iter().map(|r| (r.min, r.max)).collect();
        if next_rate_down(&ranges, f64::from(asked)).is_none() {
            tracing::info!(asked_fps = asked, "the camera sends less than it was set to and lists no lower fixed rate");
            if let Ok(mut w) = mode.rate.lock() {
                w.finish(now, RateOutcome::NothingLower);
            }
            return;
        }
        let job = RateJob {
            session: av.session.clone(),
            device: av.device.clone(),
            mode: Arc::clone(mode),
            shared: Arc::clone(&self.shared),
        };
        if let Err(e) = std::thread::Builder::new().name("ferrocast-camera-rate".into()).spawn(move || job.run()) {
            tracing::warn!("couldn't spawn camera rate thread: {e}");
            if let Ok(mut w) = mode.rate.lock() {
                w.finish(now, RateOutcome::Failed);
            }
        }
    }

    /// The rate and pixel format the camera really delivers, in the log: 10 s after it opens, then
    /// every minute (what was asked for and what comes can differ: a card that says 1080p50 and
    /// sends 30, or a format that costs a conversion).
    fn log_delivery(&self, mode: &CameraMode, delivered: (u32, u32), now: u64) {
        let Ok(mut log) = mode.log.lock() else { return };
        let frames = self.shared.count.load(Ordering::Relaxed);
        let Some(fps) = log.step(now, frames) else { return };
        let dropped = log.dropped_since_last(self.shared.dropped.load(Ordering::Relaxed));
        let by_times = log.rate_by_frame_times(
            frames,
            self.shared.first_pts.load(Ordering::Relaxed),
            self.shared.last_pts.load(Ordering::Relaxed),
        );
        let set = self.av.as_ref().map(|av| active_setting(&av.device));
        tracing::info!(
            device_id = %self.shared.device_id,
            delivered_fps = format_args!("{fps:.1}"),
            fps_by_frame_times = format_args!("{:.1}", by_times.unwrap_or(0.0)),
            dropped_frames = dropped,
            dropped_total = self.shared.dropped.load(Ordering::Relaxed),
            asked_fps = ?mode.asked_spec().fps,
            device_set = set.as_deref().unwrap_or(""),
            width = delivered.0,
            height = delivered.1,
            pixel_format = %fourcc_text(self.shared.delivered_format.load(Ordering::Relaxed)),
            "what the camera delivers"
        );
    }

    /// Starts a camera: its frames as BGRA (or supported YUV converted cleanly), at the size and
    /// frame rate asked (or full-rate on slow-default USB capture cards when left "Its own").
    pub fn camera(spec: &CameraSpec) -> Result<Self, AvError> {
        ensure_hotplug_listener();
        let input = open(&spec.id, true)?;
        // SAFETY: reading live device from newly created AVCaptureDeviceInput.
        let device = unsafe { input.device() };
        let shared = Arc::new(Shared { device_id: spec.id.clone(), label: "camera", ..Shared::default() });
        let delegate = Output::new(shared.clone());
        let queue = DispatchQueue::new("ferrocast.camera", DispatchQueueAttr::SERIAL);
        // SAFETY: building and starting a capture session with live objects, on this thread.
        unsafe {
            let session = AVCaptureSession::new();
            let observer = NotificationGuard::attach(shared.clone(), &session);
            let output = AVCaptureVideoDataOutput::new();
            let avail: Vec<u32> =
                output.availableVideoCVPixelFormatTypes().iter().map(|n| n.unsignedIntValue()).collect();
            let pixfmt = pick_output_pixel_format(&avail);
            let key: &NSString = &*(std::ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast::<NSString>());
            let val = NSNumber::new_u32(pixfmt);
            let settings: Retained<NSDictionary<NSString, AnyObject>> =
                NSDictionary::from_slices(&[key], &[val.as_ref()]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));
            session.beginConfiguration();
            if !session.canAddInput(&input) || !session.canAddOutput(&output) {
                session.commitConfiguration();
                return Err(AvError::Source("the camera can't be used this way".into()));
            }
            session.addInput(&input);
            session.addOutput(&output);
            let effective_spec = if spec.size.is_none() && spec.fps.is_none() {
                auto_usb_spec_for_device(&device, &spec.id)
            } else {
                Some(spec.clone())
            };
            let mut picked = None;
            let _dev_lock = effective_spec.as_ref().and_then(|cfg_spec| {
                if session.canSetSessionPreset(AVCaptureSessionPresetInputPriority) {
                    session.setSessionPreset(AVCaptureSessionPresetInputPriority);
                }
                remember_own(&device);
                let lock = DeviceLock::acquire(&device)?;
                let (notice, size) = apply_format(&device, cfg_spec);
                picked = size;
                if let Some(n) = notice
                    && let Ok(mut slot) = shared.pending_notice.lock()
                {
                    *slot = Some(n);
                }
                Some(lock)
            });
            session.commitConfiguration();
            drop(_dev_lock);
            let mode = Arc::new(watch_mode_for_open(
                spec,
                effective_spec,
                picked,
                active_dims(&device),
                active_top_fps(&device),
                now_ns(),
            ));
            mode.sync_set_fps(&device);
            session.startRunning();
            tracing::info!(
                asked = ?(spec.size, spec.fps),
                device_set = active_setting(&device),
                "the camera was started"
            );
            Ok(Self {
                av: Some(AvParts { session, device, _observer: observer, _output: delegate, _queue: queue }),
                au: None,
                mode: Some(mode),
                shared,
                follows: None,
            })
        }
    }

    /// A microphone through its own CoreAudio unit. AVFoundation is asked first whether the
    /// device is there and Ferrocast may use it (nothing is started by that); CoreAudio itself
    /// would hand a refused app silence and no error.
    fn microphone_core_audio(
        uid: &str,
        follows: Option<String>,
        notice: Option<crate::notices::Notice>,
    ) -> Result<Self, AuOpenFailed> {
        drop(open(uid, false).map_err(AuOpenFailed::Final)?);
        let sound = crate::sound_in::SoundIn::start(crate::sound_in::Which::InputId(uid.to_string()))
            .map_err(|e| AuOpenFailed::Other(e.to_string()))?;
        let watch = super::mic_watch::register(uid);
        let shared = Arc::new(Shared {
            device_id: uid.to_string(),
            label: "microphone",
            pending_notice: Mutex::new(notice),
            ..Shared::default()
        });
        tracing::info!(device = uid, "the microphone opened through CoreAudio");
        Ok(Self { av: None, au: Some(AuMic { sound, watch }), mode: None, shared, follows })
    }

    /// Starts a microphone: its sound as interleaved stereo float at 48 kHz.
    pub fn microphone(id: &str) -> Result<Self, AvError> {
        ensure_hotplug_listener();
        let (follows, notice) = if is_default(id) {
            let default = default_microphone().ok_or_else(|| AvError::Source("there's no microphone".into()))?;
            let inputs: Vec<(String, String)> = microphones().into_iter().map(|d| (d.id, d.name)).collect();
            let last = LAST_PLAIN_MIC.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let pick = pick_default_mic(&default, &inputs, last.as_deref(), is_bluetooth_input);
            let notice = pick.swapped_from.as_ref().map(|name| crate::notices::Notice {
                key: "mic-bluetooth",
                line: format!("Using {}: your AirPods mic would drop the sound to phone quality.", pick.name),
                detail: format!(
                    "The system's microphone is {name}, a Bluetooth headset: macOS would switch it to a \
                     16 kHz call mode. Pick it by name in the source's settings to use it anyway."
                ),
            });
            if !is_bluetooth_input(&pick.id) {
                *LAST_PLAIN_MIC.lock().unwrap_or_else(|p| p.into_inner()) = Some(pick.id.clone());
            }
            (Some(pick.id), notice)
        } else {
            (None, None)
        };
        let target = follows.as_deref().unwrap_or(id);
        if mic_backend() == MicBackend::CoreAudio {
            match Self::microphone_core_audio(target, follows.clone(), notice.clone()) {
                Ok(c) => return Ok(c),
                // It isn't there, or Ferrocast isn't allowed: AVFoundation would say the same.
                Err(AuOpenFailed::Final(e)) => return Err(e),
                Err(AuOpenFailed::Other(why)) => {
                    tracing::warn!(device = target, %why, "CoreAudio couldn't open the microphone; using AVFoundation");
                }
            }
        }
        let input = open(follows.as_deref().unwrap_or(id), false)?;
        // SAFETY: reading live device from newly created AVCaptureDeviceInput.
        let device = unsafe { input.device() };
        // SAFETY: reading uniqueID of live device.
        let device_id = unsafe { device.uniqueID() }.to_string();
        let shared = Arc::new(Shared {
            device_id,
            label: "microphone",
            pending_notice: Mutex::new(notice),
            ..Shared::default()
        });
        let delegate = Output::new(shared.clone());
        let queue = DispatchQueue::new("ferrocast.microphone", DispatchQueueAttr::SERIAL);
        // SAFETY: as for the camera.
        unsafe {
            let session = AVCaptureSession::new();
            let observer = NotificationGuard::attach(shared.clone(), &session);
            let output = AVCaptureAudioDataOutput::new();
            let keys = [
                "AVFormatIDKey",
                "AVSampleRateKey",
                "AVNumberOfChannelsKey",
                "AVLinearPCMIsFloatKey",
                "AVLinearPCMBitDepthKey",
                "AVLinearPCMIsNonInterleaved",
            ]
            .map(NSString::from_str);
            let values = [
                NSNumber::new_u32(u32::from_be_bytes(*b"lpcm")),
                NSNumber::new_f64(48_000.0),
                NSNumber::new_u32(2),
                NSNumber::new_bool(true),
                NSNumber::new_u32(32),
                NSNumber::new_bool(false),
            ];
            let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
            let value_refs: Vec<&AnyObject> = values.iter().map(|v| -> &AnyObject { v.as_ref() }).collect();
            let settings: Retained<NSDictionary<NSString, AnyObject>> =
                NSDictionary::from_slices(&key_refs, &value_refs);
            output.setAudioSettings(Some(&settings));
            output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue));
            session.beginConfiguration();
            if !session.canAddInput(&input) || !session.canAddOutput(&output) {
                session.commitConfiguration();
                return Err(AvError::Source("the microphone can't be used this way".into()));
            }
            session.addInput(&input);
            session.addOutput(&output);
            session.commitConfiguration();
            session.startRunning();
            Ok(Self {
                av: Some(AvParts { session, device, _observer: observer, _output: delegate, _queue: queue }),
                au: None,
                mode: None,
                shared,
                follows,
            })
        }
    }

    /// The newest camera frame and its host time (taken). With no copy (the default), frames
    /// come from [`Capture::take_surface`] instead, and this gives a copy of one when asked.
    pub fn take_frame(&self) -> Option<(Picture, u64)> {
        if let Some(f) = self.shared.frame.lock().ok().and_then(|mut f| f.take()) {
            return Some(f);
        }
        let (s, ts) = self.shared.surface.lock().ok().and_then(|mut f| f.take())?;
        Some((s.copy()?, ts))
    }

    /// The newest camera frame as the camera holds it, for the card to read with no copy (taken).
    pub fn take_surface(&self) -> Option<super::screen::Surface> {
        self.shared.surface.lock().ok().and_then(|mut f| f.take()).map(|(s, _)| s)
    }

    /// Every sound piece since the last call, oldest first, each with its host time.
    pub fn take_sound(&self) -> Vec<(Vec<f32>, u64)> {
        if let Some(au) = &self.au {
            return au.sound.take_sound();
        }
        self.shared.sound.lock().map(|mut s| s.drain(..).collect()).unwrap_or_default()
    }

    /// The same, for the sound pump to take from its own thread.
    pub fn sound_drain(&self) -> Option<crate::sound_pump::SoundDrain> {
        if let Some(au) = &self.au {
            return Some(au.sound.sound_drain());
        }
        let shared = Arc::clone(&self.shared);
        Some(crate::sound_pump::SoundDrain::at_48k(&self.shared, move || {
            shared.sound.lock().map(|mut s| s.drain(..).collect()).unwrap_or_default()
        }))
    }

    /// Frames or sound pieces received since the start.
    pub fn received(&self) -> u64 {
        match &self.au {
            Some(au) => au.sound.received(),
            None => self.shared.count.load(Ordering::Relaxed),
        }
    }

    /// A camera or microphone sends all the time: quiet for long means it stopped.
    pub fn steady(&self) -> bool {
        true
    }

    /// True while an AVFoundation session is temporarily interrupted on a still-connected device.
    pub fn interrupted(&self) -> bool {
        let Some(av) = &self.av else { return false };
        if let Ok(stopped) = self.shared.stopped.lock()
            && stopped.is_some()
        {
            return false;
        }
        // SAFETY: checking whether the capture device is still connected and session is interrupted.
        unsafe {
            av.device.isConnected() && (self.shared.interrupted.load(Ordering::Acquire) || av.session.isInterrupted())
        }
    }

    /// Why it ended, if it did: reported immediately on disconnect, permanent stop running, or
    /// session runtime error instead of waiting for `STALL_NS`. Temporary interruptions on a
    /// still-connected device return `None` so [`Self::interrupted`] keeps the session alive for
    /// `AVCaptureSessionInterruptionEndedNotification`.
    pub fn ended(&self) -> Option<String> {
        if let Some(au) = &self.au {
            // Its own unit stopped (the device went, its format changed), or CoreAudio's list no
            // longer has the device: ended at once, not after the quiet time.
            if let Some(why) = au.sound.ended() {
                return Some(why);
            }
            if au.watch.lost.load(Ordering::Acquire) {
                return Some("the microphone isn't connected".into());
            }
        } else if let Some(av) = &self.av {
            let stopped = self.shared.stopped.lock().ok().and_then(|s| s.clone());
            // SAFETY: reading interruption, running, and device connection flags from live AVFoundation handles.
            let (interrupted, running, connected) = unsafe {
                (
                    self.shared.interrupted.load(Ordering::Acquire) || av.session.isInterrupted(),
                    av.session.isRunning(),
                    av.device.isConnected(),
                )
            };
            if let Some(why) =
                session_ended_reason(stopped.as_deref(), interrupted, running, connected, self.shared.label)
            {
                return Some(why);
            }
        }
        // Following the system's microphone, and it changed (headphones with a mic plugged
        // in, another input picked in System Settings): this one is done, the new one opens.
        let now = self.follows.as_ref().and_then(|_| default_microphone());
        let moved = moved_on(self.follows.as_deref(), now.as_deref(), is_bluetooth_input);
        // Said once, not at every look (the watchdog asks every second).
        if moved.is_none()
            && let (Some(was), Some(now)) = (self.follows.as_deref(), now.as_deref())
            && was != now
            && !self.shared.bluetooth_noted.swap(true, Ordering::Relaxed)
        {
            tracing::info!("the system's microphone is now a Bluetooth one; staying on the one in use");
        }
        moved
    }
}

fn session_ended_reason(
    stopped: Option<&str>,
    interrupted: bool,
    running: bool,
    connected: bool,
    label: &'static str,
) -> Option<String> {
    if let Some(reason) = stopped {
        return Some(reason.to_string());
    }
    if !connected {
        return Some("the capture device was disconnected".into());
    }
    if !interrupted && !running {
        return Some(format!("the {label} stopped running"));
    }
    None
}

/// Maximum time `Capture::drop` waits for serialized session stop/teardown before detaching
/// so a stalled reconfiguration or AVFoundation stop never blocks the watchdog.
const TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn run_teardown_bounded<T: Send + 'static>(
    shared: Arc<Shared>,
    resource: T,
    timeout: std::time::Duration,
    stop_resource: impl FnOnce(T) + Send + 'static,
) -> bool {
    shared.dropping.store(true, Ordering::Release);
    struct DoneGuard(Arc<(Mutex<bool>, std::sync::Condvar)>);
    impl Drop for DoneGuard {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_all();
        }
    }
    let slot = Arc::new(Mutex::new(Some((resource, stop_resource))));
    let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let slot_w = Arc::clone(&slot);
    let shared_w = Arc::clone(&shared);
    let done_w = Arc::clone(&done);
    let spawned = std::thread::Builder::new().name("ferrocast-camera-stop".into()).spawn(move || {
        let _done_guard = DoneGuard(done_w);
        let _cfg = shared_w.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((res, stop)) = slot_w.lock().unwrap_or_else(|e| e.into_inner()).take() {
            stop(res);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("couldn't spawn camera teardown thread ({e}); stopping inline");
        let _cfg = shared.config_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((res, stop)) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            stop(res);
        }
        return true;
    }
    let (lock, cv) = &*done;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = cv.wait_timeout_while(guard, timeout, |finished| !*finished).unwrap_or_else(|e| e.into_inner());
    let finished = *guard;
    if !finished {
        tracing::warn!(
            timeout_ms = timeout.as_millis() as u64,
            "camera teardown did not finish before deadline; detaching"
        );
    }
    finished
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.dropping.store(true, Ordering::Release);
        let Some(av) = self.av.take() else { return };
        run_teardown_bounded(Arc::clone(&self.shared), av, TEARDOWN_TIMEOUT, |av| {
            try_objc("the camera wouldn't stop cleanly", || {
                // SAFETY: `config_lock` excludes any open `beginConfiguration`/`commitConfiguration`,
                // and `av.session` is live and owned by `av` until dropped right after.
                unsafe { av.session.stopRunning() };
            });
            drop(av);
        });
    }
}

/// Why a capture following the system's microphone ended: the system's is another one now.
/// (None when there's no system microphone: the one open stays until one comes.)
///
/// Not when it moved to a Bluetooth input from one that isn't: putting on AirPods makes them the
/// system's microphone, and opening it drops them to the 16 kHz call profile, which ruins the
/// stream's voice and the streamer's own headphone sound. The mic open stays; picking the
/// Bluetooth one by name still works (GAPS #7).
fn moved_on(follows: Option<&str>, now: Option<&str>, bluetooth: impl Fn(&str) -> bool) -> Option<String> {
    match (follows, now) {
        (Some(was), Some(now)) if was != now => {
            if bluetooth(now) && !bluetooth(was) {
                return None;
            }
            Some("the system's microphone changed".into())
        }
        _ => None,
    }
}

/// The last microphone a "default" source opened that wasn't a Bluetooth one.
static LAST_PLAIN_MIC: Mutex<Option<String>> = Mutex::new(None);

/// What a "default" microphone opens.
#[derive(Debug, PartialEq, Eq)]
struct DefaultPick {
    id: String,
    name: String,
    /// The Bluetooth headset (its name) the system's microphone is, that this stays off.
    swapped_from: Option<String>,
}

/// The system's microphone, unless it is a Bluetooth hands-free one and any other input exists:
/// then the last plain one this source used, else the first plain one (macOS would drop a
/// Bluetooth headset to a 16 kHz call mode). A Bluetooth mic picked by name never comes here.
fn pick_default_mic(
    default: &str,
    inputs: &[(String, String)],
    last: Option<&str>,
    bluetooth: impl Fn(&str) -> bool,
) -> DefaultPick {
    let name_of = |id: &str| inputs.iter().find(|(i, _)| i == id).map(|(_, n)| n.clone()).unwrap_or_else(|| id.into());
    if !bluetooth(default) {
        return DefaultPick { id: default.into(), name: name_of(default), swapped_from: None };
    }
    let plain = last
        .filter(|l| inputs.iter().any(|(i, _)| i == l) && !bluetooth(l))
        .map(str::to_string)
        .or_else(|| inputs.iter().find(|(i, _)| !bluetooth(i)).map(|(i, _)| i.clone()));
    match plain {
        Some(id) => DefaultPick { name: name_of(&id), id, swapped_from: Some(name_of(default)) },
        None => DefaultPick { id: default.into(), name: name_of(default), swapped_from: None },
    }
}

/// Whether the input with this unique id is a Bluetooth one.
fn is_bluetooth_input(id: &str) -> bool {
    // SAFETY: looking a device up by id and reading its transport type.
    unsafe {
        AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id))
            .is_some_and(|d| matches!(d.transportType(), BLUETOOTH_TRANSPORT | BLUETOOTH_LE_TRANSPORT))
    }
}

#[cfg(test)]
mod tests {
    /// What the tests call a big enough picture: 1080p.
    const TEST_FLOOR: u64 = super::FULL_HD_AREA;

    use super::{MicBackend, is_default, mic_backend_from, moved_on, pick_format};

    #[test]
    fn microphones_open_through_coreaudio_unless_the_one_switch_says_otherwise() {
        assert_eq!(mic_backend_from(None), MicBackend::CoreAudio);
        assert_eq!(mic_backend_from(Some("")), MicBackend::CoreAudio);
        assert_eq!(mic_backend_from(Some("coreaudio")), MicBackend::CoreAudio);
        assert_eq!(mic_backend_from(Some("avfoundation")), MicBackend::AvFoundation);
        assert_eq!(mic_backend_from(Some(" AVF ")), MicBackend::AvFoundation);
    }

    /// A microphone that isn't connected is said so by either way of opening it (CoreAudio asks
    /// AVFoundation first: nothing is started, no microphone is touched).
    #[test]
    fn a_microphone_that_is_not_there_is_refused_with_the_same_words() {
        let e = super::Capture::microphone("ferrocast-test-no-such-microphone").err().map(|e| e.to_string());
        assert!(e.is_some_and(|e| e.contains("microphone isn't connected")), "wrong refusal");
    }

    #[test]
    fn the_systems_microphone_is_followed() {
        assert!(is_default("") && is_default("default") && !is_default("BuiltInMicrophoneDevice"));
        let none = |_: &str| false;
        assert_eq!(moved_on(None, Some("b"), none), None, "a picked mic stays");
        assert_eq!(moved_on(Some("a"), Some("a"), none), None);
        assert_eq!(moved_on(Some("a"), None, none), None, "no system mic now: keep what's open");
        assert!(moved_on(Some("a"), Some("b"), none).is_some(), "the system's changed: open the new one");
    }

    #[test]
    fn a_default_mic_that_is_bluetooth_opens_another_input_when_there_is_one() {
        use super::{DefaultPick, pick_default_mic};
        let inputs: Vec<(String, String)> = [("usb", "KREO KAST"), ("builtin", "MacBook Mic"), ("pods", "AirPods")]
            .into_iter()
            .map(|(i, n)| (i.to_string(), n.to_string()))
            .collect();
        let bt = |id: &str| id == "pods";
        // A plain default is used as is.
        assert_eq!(
            pick_default_mic("builtin", &inputs, None, bt),
            DefaultPick { id: "builtin".into(), name: "MacBook Mic".into(), swapped_from: None }
        );
        // AirPods as the default: the first plain input...
        let first = pick_default_mic("pods", &inputs, None, bt);
        assert_eq!((first.id.as_str(), first.swapped_from.as_deref()), ("usb", Some("AirPods")));
        // ...or the last plain one this source used.
        let last = pick_default_mic("pods", &inputs, Some("builtin"), bt);
        assert_eq!(last.id, "builtin");
        // A remembered mic that's gone, or Bluetooth, isn't used.
        assert_eq!(pick_default_mic("pods", &inputs, Some("gone"), bt).id, "usb");
        assert_eq!(pick_default_mic("pods", &inputs, Some("pods"), bt).id, "usb");
        // Only Bluetooth inputs: it opens it (there's nothing else).
        let only = vec![("pods".to_string(), "AirPods".to_string())];
        let p = pick_default_mic("pods", &only, None, bt);
        assert_eq!((p.id.as_str(), p.swapped_from), ("pods", None));
    }

    #[test]
    fn airpods_becoming_the_systems_mic_dont_take_the_stream_over() {
        let bt = |id: &str| id == "airpods";
        assert_eq!(moved_on(Some("usb-mic"), Some("airpods"), bt), None, "stays on the mic in use");
        assert!(moved_on(Some("airpods"), Some("usb-mic"), bt).is_some(), "leaving Bluetooth follows");
        assert!(moved_on(Some("airpods"), Some("airpods-2"), |id: &str| id.starts_with("airpods")).is_some());
        assert!(moved_on(Some("usb-mic"), Some("builtin"), bt).is_some(), "other moves follow as before");
    }

    // A webcam's formats: (width, height, highest frame rate).
    const CAM: [(u32, u32, f64); 5] =
        [(640, 480, 30.0), (1280, 720, 30.0), (1280, 720, 60.0), (1920, 1080, 30.0), (3840, 2160, 15.0)];

    #[test]
    fn nothing_asked_keeps_the_cameras_own() {
        assert_eq!(pick_format(&CAM, None, None, None), None);
    }

    #[test]
    fn the_asked_size_at_the_asked_rate() {
        assert_eq!(pick_format(&CAM, Some((1280, 720)), Some(60), None), Some(2));
        assert_eq!(pick_format(&CAM, Some((1920, 1080)), Some(30), None), Some(3));
    }

    #[test]
    fn a_rate_it_cant_reach_still_gets_the_size() {
        // 1080p only goes to 30: the size wins, at its best rate.
        assert_eq!(pick_format(&CAM, Some((1920, 1080)), Some(60), None), Some(3));
    }

    #[test]
    fn a_size_it_doesnt_have_gets_the_nearest_under_it() {
        assert_eq!(pick_format(&CAM, Some((1600, 900)), None, None), Some(2));
        assert_eq!(pick_format(&CAM, Some((320, 240)), None, None), None);
    }

    #[test]
    fn only_a_rate_picks_the_biggest_that_reaches_it() {
        // Only 720p reaches 60, but 1080p at 30 is the picture to prefer (1 Dec: size over rate).
        assert_eq!(pick_format(&CAM, None, Some(60), None), Some(3));
        // 30 is reached by 1080p, the biggest that does (4K only goes to 15).
        assert_eq!(pick_format(&CAM, None, Some(30), None), Some(3));
    }

    // Odd modes like a USB capture card's (the owner's, 17 Nov: 4K picked 1920×2160, squeezed,
    // and 60 alone 1280×1024, cropped). Made-up lists around those; the real card has no
    // 1080p60 and now gets 2560×1440 at 30 and 1360×768 at 60.
    const CARD: [(u32, u32, f64); 6] = [
        (1920, 2160, 30.0),
        (1920, 1080, 30.0),
        (1280, 1024, 60.0),
        (1280, 720, 60.0),
        (1920, 1080, 60.0),
        (640, 480, 60.0),
    ];

    #[test]
    fn the_shape_asked_comes_before_a_bigger_odd_mode() {
        assert_eq!(pick_format(&CARD, Some((3840, 2160)), Some(30), None), Some(4));
        assert_eq!(pick_format(&CARD, None, Some(60), None), Some(4));
        let usb2 = &CARD[..4];
        assert_eq!(pick_format(usb2, Some((3840, 2160)), Some(30), None), Some(1));
        assert_eq!(pick_format(usb2, None, Some(60), None), Some(1), "1080p at 30 over 720p at 60");
        // No mode of that shape: the old rules still pick one.
        assert_eq!(pick_format(&[(1280, 1024, 60.0)], None, Some(60), None), Some(0));
    }

    /// "Its own" means the size the camera had: a rate it reaches there keeps it, one it
    /// doesn't moves to the biggest 16:9 that does.
    #[test]
    fn its_own_size_is_kept_when_it_reaches_the_rate() {
        let own = Some((1920, 1080));
        assert_eq!(pick_format(&CARD, None, Some(30), own), Some(4), "1080p's best mode reaching 30");
        let usb2 = &CARD[..4];
        assert_eq!(pick_format(usb2, None, Some(30), own), Some(1));
        assert_eq!(
            pick_format(usb2, None, Some(60), own),
            Some(1),
            "1080p doesn't reach 60 here: it is kept, not 720p60"
        );
        assert_eq!(pick_format(usb2, None, None, own), None, "nothing asked: the session's preset keeps its own");
        assert_eq!(pick_format(usb2, Some((1280, 720)), Some(30), own), Some(3), "a size asked wins");
    }

    /// 29 Nov: a capture card plugged in again came up on 640×480, which "Its own" then kept (it
    /// reached 60) for the rest of the stream. A small mode is a fallback, not a choice: the best
    /// 16:9 mode reaching the rate is picked, while an HD "own" is still kept.
    #[test]
    fn a_small_own_mode_after_a_replug_is_not_kept() {
        let card = [(640, 480, 60.0), (1280, 720, 60.0), (1360, 768, 60.0), (1920, 1080, 30.0)];
        assert_eq!(pick_format(&card, None, Some(60), Some((640, 480))), Some(3), "1080p30 over 1360x768 at 60");
        assert_eq!(pick_format(&card, None, Some(60), Some((1280, 720))), Some(3), "720p60 gives way to 1080p30");
        assert_eq!(pick_format(&card, None, Some(30), Some((640, 480))), Some(3), "1080p reaches 30");
        // Nothing better to move to: it stays on what it has.
        assert_eq!(pick_format(&[(640, 480, 60.0)], None, Some(60), Some((640, 480))), Some(0));
        // Bigger modes that can't reach the rate don't take it from a small one that does.
        assert_eq!(pick_format(&[(640, 480, 60.0), (1280, 720, 30.0)], None, Some(60), Some((640, 480))), Some(0));
    }

    #[test]
    fn a_card_on_a_small_mode_that_can_do_more_says_so() {
        use super::{Format, low_mode_notice};
        let f = |w, h, fps| Format { width: w, height: h, max_fps: fps, fourcc: 0 };
        let list = [f(640, 480, 60.0), f(1280, 720, 60.0), f(1920, 1080, 30.0)];
        let n = low_mode_notice("USB2 Video", None, &list[0], &list, TEST_FLOOR).expect("a notice");
        assert_eq!(n.line, "USB2 Video is sending 640×480: it may look soft.");
        assert!(
            low_mode_notice("USB2 Video", None, &list[1], &list, 1280 * 720).is_none(),
            "720p is big enough for a 720p canvas"
        );
        // It could do better only at a lower rate: that is better, since size comes first now.
        let slow = [f(640, 480, 60.0), f(1920, 1080, 30.0)];
        assert!(low_mode_notice("USB2 Video", None, &slow[0], &slow, TEST_FLOOR).is_some());
        // 720p on a 1080p canvas, when it could send 1080p, is below the canvas too.
        assert!(
            low_mode_notice("USB2 Video", None, &list[1], &list, TEST_FLOOR).is_some(),
            "720p is below a 1080p canvas"
        );
        // Deliberately picking 720p never emits a low-mode warning even on a 1080p canvas.
        assert!(
            low_mode_notice("Webcam", Some((1280, 720)), &list[1], &list, TEST_FLOOR).is_none(),
            "picked size must not emit low-mode notice"
        );
        // A card that has nothing bigger has nothing to say.
        let none = [f(640, 480, 60.0), f(1280, 720, 60.0)];
        assert!(low_mode_notice("USB2 Video", None, &none[1], &none, TEST_FLOOR).is_none());
    }

    #[test]
    fn larger_canvas_never_downgrades_720p_max_camera_and_faster_fallback_wins_when_none_reaches_rate() {
        use super::{Format, floor_for_canvas, pick_format_for};
        let f = |width, height, max_fps| Format { width, height, max_fps, fourcc: 0 };

        // Review example 1: 720p-max camera on 720p, 1080p, and 1440p canvases never drops to 480p60.
        let cam_720 = [f(640, 480, 60.0), f(1280, 720, 30.0)];
        for floor in [floor_for_canvas(1280 * 720), floor_for_canvas(1920 * 1080), floor_for_canvas(2560 * 1440)] {
            assert_eq!(
                pick_format_for(&cam_720, None, Some(60), None, false, floor),
                Some(1),
                "floor {floor} must still pick 1280x720@30 (own=None)"
            );
            assert_eq!(
                pick_format_for(&cam_720, None, Some(60), Some((1280, 720)), false, floor),
                Some(1),
                "floor {floor} must still pick 1280x720@30 (own=720p)"
            );
        }

        // Review example 2: when big-enough modes fail to reach 60 fps, a clearly higher rate wins.
        let cam_slow_big = [f(1920, 1080, 24.0), f(2560, 1440, 50.0)];
        assert_eq!(
            pick_format_for(&cam_slow_big, None, Some(60), None, false, TEST_FLOOR),
            Some(1),
            "50 fps at 1440p must beat 24 fps at 1080p when neither reaches 60"
        );
        // When rates match within tolerance, 1080p still beats 1440p.
        let cam_tied = [f(1920, 1080, 50.0), f(2560, 1440, 50.0)];
        assert_eq!(pick_format_for(&cam_tied, None, Some(60), None, false, TEST_FLOOR), Some(0));
        // Owner's decision stands: 1080p30 beats 480p60.
        let cam_hd = [f(640, 480, 60.0), f(1920, 1080, 30.0)];
        assert_eq!(pick_format_for(&cam_hd, None, Some(60), None, false, TEST_FLOOR), Some(1));
    }

    #[test]
    fn ntsc_5994_reaches_60_fps_ask() {
        let ntsc_card = [(1920, 1080, 59.94), (1280, 720, 60.0)];
        assert_eq!(pick_format(&ntsc_card, None, Some(60), None), Some(0));
    }

    #[test]
    fn pick_format_prefers_usb2_mjpeg_and_fourcc_over_yuvs() {
        use super::{FOURCC_MJPEG_DMB1, Format, auto_usb_spec, pick_format_for};
        use objc2_core_video::{
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            kCVPixelFormatType_422YpCbCr8_yuvs,
        };
        let dmb1 = FOURCC_MJPEG_DMB1;
        let yuvs = kCVPixelFormatType_422YpCbCr8_yuvs;
        let nv12 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        let p010 = kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;

        // Cheap MacroSilicon USB2 capture card listing uncompressed yuvs and compressed MJPEG at 1080p.
        let usb2_modes = [
            Format { width: 1920, height: 1080, max_fps: 60.0, fourcc: yuvs },
            Format { width: 1920, height: 1080, max_fps: 59.94, fourcc: dmb1 },
            Format { width: 1920, height: 1080, max_fps: 30.0, fourcc: p010 },
        ];
        assert_eq!(
            pick_format_for(&usb2_modes, Some((1920, 1080)), Some(60), None, true, TEST_FLOOR),
            Some(1),
            "USB2 HD card must prefer MJPEG (dmb1) over uncompressed yuvs"
        );

        // Continuity Camera / non-USB prefers native 8-bit 420v over compressed MJPEG / 10-bit.
        let phone_modes = [
            Format { width: 1920, height: 1080, max_fps: 30.0, fourcc: dmb1 },
            Format { width: 1920, height: 1080, max_fps: 30.0, fourcc: nv12 },
            Format { width: 1920, height: 1080, max_fps: 30.0, fourcc: p010 },
        ];
        assert_eq!(pick_format_for(&phone_modes, Some((1920, 1080)), Some(30), None, false, TEST_FLOOR), Some(1));

        // When USB card defaults to 1080p@5 yuvs under "Its own", auto_usb_spec upgrades to full rate.
        let throttled_card = [
            Format { width: 1920, height: 1080, max_fps: 5.0, fourcc: yuvs },
            Format { width: 1920, height: 1080, max_fps: 60.0, fourcc: dmb1 },
            Format { width: 1280, height: 720, max_fps: 60.0, fourcc: dmb1 },
        ];
        let spec = auto_usb_spec("usb-card", Some((1920, 1080)), 5.0, &throttled_card)
            .unwrap_or_else(|| panic!("throttled card should upgrade"));
        assert_eq!(spec.fps, Some(60));
        assert_eq!(
            pick_format_for(&throttled_card, spec.size, spec.fps, Some((1920, 1080)), true, TEST_FLOOR),
            Some(1)
        );

        // Card whose 1080p caps at 5 fps falls back to 720p60 rather than staying a slideshow.
        let slow_1080 = [
            Format { width: 1920, height: 1080, max_fps: 5.0, fourcc: yuvs },
            Format { width: 1280, height: 720, max_fps: 60.0, fourcc: dmb1 },
        ];
        let spec = auto_usb_spec("usb-card", Some((1920, 1080)), 5.0, &slow_1080)
            .unwrap_or_else(|| panic!("should step down to full rate"));
        assert_eq!(pick_format_for(&slow_1080, spec.size, spec.fps, Some((1920, 1080)), true, TEST_FLOOR), Some(1));

        // Healthy default already >= 24 fps stays untouched.
        assert!(auto_usb_spec("webcam", Some((1920, 1080)), 30.0, &throttled_card).is_none());
    }

    #[test]
    fn clamp_frame_duration_keeps_ntsc_within_range() {
        use super::clamp_frame_duration;
        use objc2_core_media::CMTime;
        // Hardware range [5.0 .. 59.94] -> min duration 1001/60000, max duration 1/5.
        // SAFETY: constructing and comparing valid CoreMedia CMTimes for unit tests.
        unsafe {
            let min_dur = CMTime::new(1001, 60000);
            let max_dur = CMTime::new(1, 5);
            let clamped_60 = clamp_frame_duration(60, min_dur, max_dur);
            assert_eq!(clamped_60.compare(min_dur), 0, "60 fps must clamp to 1001/60000");

            let clamped_slow = clamp_frame_duration(2, min_dur, max_dur);
            assert_eq!(clamped_slow.compare(max_dur), 0, "2 fps must clamp to 1/5");

            let inside_30 = clamp_frame_duration(30, min_dur, max_dur);
            let want_30 = CMTime::new(1, 30);
            assert_eq!(inside_30.compare(want_30), 0);
        }
    }

    /// A real USB capture card (MacroSilicon, 28 Nov): 720p and under reach 60 fps, 1080p tops at 50. Asked
    /// for 60 with no size, it takes the size it had when it was opened (a lower mode left by an
    /// earlier run keeps it, even at a rate the 1080p mode reaches), else the biggest 16:9-ish one
    /// that reaches 60.
    #[test]
    fn a_usb_capture_card_asked_for_60_with_no_size() {
        use super::{Format, pick_format_for};
        use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as nv12;
        let m = |width, height, max_fps| Format { width, height, max_fps, fourcc: nv12 };
        let card = [
            m(640, 480, 60.0),
            m(1024, 768, 60.0),
            m(1280, 720, 60.0),
            m(1360, 768, 60.0),
            m(1920, 1080, 50.0),
            m(2560, 1440, 30.0),
        ];
        let size_of = |i: Option<usize>| i.map(|i| (card[i].width, card[i].height));
        // Left at 720p by an earlier run: a full-size mode is taken, at 60 (1080p50) and at 30.
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(60), Some((1280, 720)), true, TEST_FLOOR)),
            Some((1920, 1080))
        );
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(30), Some((1280, 720)), true, TEST_FLOOR)),
            Some((1920, 1080))
        );
        // Opened at its 1080p: 60 isn't reached there, and the full size is kept at its best rate.
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(60), Some((1920, 1080)), true, TEST_FLOOR)),
            Some((1920, 1080))
        );
        // On a 720p canvas, 720p is big enough and 60 fps comes back.
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(60), Some((1280, 720)), true, 1280 * 720)),
            Some((1280, 720))
        );
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(50), Some((1920, 1080)), true, TEST_FLOOR)),
            Some((1920, 1080))
        );
        assert_eq!(
            size_of(pick_format_for(&card, None, Some(30), Some((1920, 1080)), true, TEST_FLOOR)),
            Some((1920, 1080))
        );
    }

    #[test]
    fn pick_output_pixel_format_prefers_bgra_with_yuv_fallback() {
        use super::pick_output_pixel_format;
        use objc2_core_video::{
            kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_422YpCbCr8,
        };
        assert_eq!(
            pick_output_pixel_format(&[kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_32BGRA]),
            kCVPixelFormatType_32BGRA
        );
        assert_eq!(
            pick_output_pixel_format(&[kCVPixelFormatType_422YpCbCr8, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange]),
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        );
        assert_eq!(pick_output_pixel_format(&[kCVPixelFormatType_422YpCbCr8]), kCVPixelFormatType_422YpCbCr8);
    }

    /// GAPS #10 said 10-bit (HDR) frames from a card would be dropped by `copy_video_frame`.
    /// They never reach it: the output is told to deliver an 8-bit format, so AVFoundation
    /// converts, and the choice never lands on a 10-bit one even when that is all the card lists.
    #[test]
    fn the_output_is_never_asked_for_a_ten_bit_format() {
        use super::pick_output_pixel_format;
        use objc2_core_video::{kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
        let x420 = u32::from_be_bytes(*b"x420");
        let l10r = u32::from_be_bytes(*b"l10r");
        let p010 = u32::from_be_bytes(*b"p010");
        assert_eq!(
            pick_output_pixel_format(&[x420, l10r, p010, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange]),
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        );
        assert_eq!(pick_output_pixel_format(&[x420, l10r, p010]), kCVPixelFormatType_32BGRA);
    }

    #[test]
    fn disconnect_and_runtime_error_end_capture_immediately() {
        use super::{OWN, Observer, Shared, handle_disconnect};
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2::{AnyThread, msg_send};
        use objc2_av_foundation::AVCaptureSessionErrorKey;
        use objc2_foundation::{NSDictionary, NSError, NSNotification, NSString};
        use std::sync::Arc;

        OWN.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Default::default)
            .insert("cam-target".into(), (1920, 1080));

        let shared = Arc::new(Shared { device_id: "cam-target".into(), label: "camera", ..Shared::default() });
        handle_disconnect(&shared, "cam-other");
        assert!(shared.stopped.lock().ok().and_then(|s| s.clone()).is_none(), "must ignore other device");

        handle_disconnect(&shared, "cam-target");
        assert!(
            shared.stopped.lock().ok().and_then(|s| s.clone()).is_some_and(|m| m.contains("disconnected")),
            "matching disconnect must end capture immediately"
        );
        assert!(
            !OWN.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|m| m.contains_key("cam-target")),
            "disconnect must clear cached OWN size"
        );

        let shared2 = Arc::new(Shared { device_id: "cam-2".into(), label: "camera", ..Shared::default() });
        let obs = Observer::new(shared2.clone());
        let domain = NSString::from_str("AVFoundationErrorDomain");
        // SAFETY: building synthetic NSError + NSDictionary + NSNotification for runtimeError: dispatch test.
        let err = unsafe { NSError::errorWithDomain_code_userInfo(&domain, -11815, None) };
        // SAFETY: `AVCaptureSessionErrorKey` is a static immutable Foundation NSString constant.
        let key: &NSString = unsafe { AVCaptureSessionErrorKey };
        let typed_info: Retained<NSDictionary<NSString, AnyObject>> =
            NSDictionary::from_slices(&[key], &[err.as_ref()]);
        // SAFETY: `NSDictionary<K, V>` and `NSDictionary` have identical Objective-C runtime representation.
        let user_info: &NSDictionary = unsafe { &*(Retained::as_ptr(&typed_info).cast()) };
        let note_name = NSString::from_str("AVCaptureSessionRuntimeErrorNotification");
        // SAFETY: initializing synthetic NSNotification with live strings and dictionary.
        let note = unsafe {
            NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_name, None, Some(user_info))
        };
        // SAFETY: invoking ObjC `runtimeError:` handler on live `Observer`.
        let _: () = unsafe { msg_send![&*obs, runtimeError: &*note] };
        assert!(
            shared2.stopped.lock().ok().and_then(|s| s.clone()).is_some(),
            "runtimeError notification must end capture immediately"
        );
    }

    fn hotplug_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn hotplug_tracker_records_connected_devices() {
        use super::{HOTPLUG_SEQ, record_hotplug_connected, take_hotplug_connected};
        use std::sync::atomic::Ordering;

        let _guard = hotplug_test_lock();
        let mut seq = HOTPLUG_SEQ.load(Ordering::Acquire);
        assert_eq!(take_hotplug_connected(&mut seq), None);
        record_hotplug_connected("cam-usb-replugged".into());
        let connected = take_hotplug_connected(&mut seq).unwrap_or_default();
        assert!(connected.iter().any(|id| id == "cam-usb-replugged"));
        assert_eq!(take_hotplug_connected(&mut seq), None);
    }

    #[test]
    fn session_interruption_and_stop_running_end_capture() {
        use super::{Observer, Shared};
        use objc2::{AnyThread, msg_send, sel};
        use objc2_foundation::{NSNotification, NSObjectProtocol, NSString};
        use std::sync::Arc;

        let _guard = hotplug_test_lock();
        let shared = Arc::new(Shared { device_id: "cam-iphone".into(), label: "camera", ..Shared::default() });
        let obs = Observer::new(shared.clone());
        assert!(obs.respondsToSelector(sel!(sessionInterrupted:)), "must observe WasInterrupted");
        assert!(obs.respondsToSelector(sel!(interruptionEnded:)), "must observe InterruptionEnded");
        assert!(obs.respondsToSelector(sel!(didStopRunning:)), "must observe DidStopRunning");

        let note_int = NSString::from_str("AVCaptureSessionWasInterruptedNotification");
        // SAFETY: creating synthetic NSNotification for sessionInterrupted: handler.
        let int_note =
            unsafe { NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_int, None, None) };
        // SAFETY: invoking sessionInterrupted: on live `Observer`.
        let _: () = unsafe { msg_send![&*obs, sessionInterrupted: &*int_note] };
        assert!(shared.interrupted.load(std::sync::atomic::Ordering::Acquire), "WasInterrupted must flag interrupted");

        let seq_before = super::HOTPLUG_SEQ.load(std::sync::atomic::Ordering::Acquire);
        let note_end = NSString::from_str("AVCaptureSessionInterruptionEndedNotification");
        // SAFETY: creating synthetic NSNotification for interruptionEnded: handler.
        let end_note =
            unsafe { NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_end, None, None) };
        // SAFETY: invoking interruptionEnded: on live `Observer`.
        let _: () = unsafe { msg_send![&*obs, interruptionEnded: &*end_note] };
        assert!(
            !shared.interrupted.load(std::sync::atomic::Ordering::Acquire),
            "InterruptionEnded must clear interrupted"
        );
        assert!(super::HOTPLUG_SEQ.load(std::sync::atomic::Ordering::Acquire) > seq_before);

        let name = NSString::from_str("AVCaptureSessionDidStopRunningNotification");
        // SAFETY: creating synthetic NSNotification for didStopRunning: handler.
        let note = unsafe { NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &name, None, None) };
        // SAFETY: invoking didStopRunning: on live `Observer`.
        let _: () = unsafe { msg_send![&*obs, didStopRunning: &*note] };
        assert!(
            shared.stopped.lock().ok().and_then(|s| s.clone()).is_some(),
            "DidStopRunning must immediately mark capture ended"
        );
    }

    #[test]
    fn dropping_observer_suppresses_interruption_ended_hotplug_bump() {
        use super::{Observer, Shared};
        use objc2::{AnyThread, msg_send};
        use objc2_foundation::{NSNotification, NSString};
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        let _guard = hotplug_test_lock();
        let shared = Arc::new(Shared { device_id: "cam-iphone".into(), label: "camera", ..Shared::default() });
        shared.dropping.store(true, Ordering::Release);
        let obs = Observer::new(shared.clone());

        let seq_before = super::HOTPLUG_SEQ.load(Ordering::Acquire);
        let epoch_before = super::HOTPLUG_EPOCH.load(Ordering::Acquire);
        let note_end = NSString::from_str("AVCaptureSessionInterruptionEndedNotification");
        // SAFETY: creating synthetic NSNotification for interruptionEnded: handler.
        let end_note =
            unsafe { NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_end, None, None) };
        // SAFETY: invoking interruptionEnded: on live `Observer` while dropping is set.
        let _: () = unsafe { msg_send![&*obs, interruptionEnded: &*end_note] };
        assert_eq!(super::HOTPLUG_SEQ.load(Ordering::Acquire), seq_before);
        assert_eq!(super::HOTPLUG_EPOCH.load(Ordering::Acquire), epoch_before);
    }

    #[test]
    fn interrupted_connected_session_keeps_running_while_disconnect_or_stop_ends_it() {
        use super::session_ended_reason;

        // Temporary interruption with device still connected stays alive for interruptionEnded:.
        assert_eq!(session_ended_reason(None, true, true, true, "camera"), None);
        assert_eq!(session_ended_reason(None, true, false, true, "camera"), None);
        // Physical disconnect or permanent stop/error still ends immediately even if interrupted.
        assert!(session_ended_reason(None, true, false, false, "camera").is_some());
        assert!(session_ended_reason(Some("the camera stopped running"), true, false, true, "camera").is_some());
        assert!(session_ended_reason(None, false, false, true, "camera").is_some());
    }

    #[test]
    fn hotplug_epoch_bumps_on_disconnect_and_discovery_diff() {
        use super::{diff_device_sets, hotplug_epoch, record_hotplug_connected, record_hotplug_disconnected};
        use std::collections::HashSet;

        let _guard = hotplug_test_lock();
        let e0 = hotplug_epoch();
        record_hotplug_connected("cam-continuity".into());
        let e1 = hotplug_epoch();
        assert!(e1 > e0, "connect must bump hotplug_epoch");

        record_hotplug_disconnected("cam-continuity");
        let e2 = hotplug_epoch();
        assert!(e2 > e1, "disconnect must bump hotplug_epoch so device lists refresh");

        let prev: HashSet<String> = ["builtin".into(), "iphone".into()].into_iter().collect();
        let next: HashSet<String> = ["builtin".into(), "deskview".into()].into_iter().collect();
        let (added, removed) = diff_device_sets(&prev, &next);
        assert_eq!(added, vec!["deskview"]);
        assert_eq!(removed, vec!["iphone"]);
    }

    #[test]
    fn hotplug_kvo_ignores_wrong_key_path_and_foreign_object() {
        use super::{HOTPLUG_EPOCH, HotplugObserver, camera_discovery_sessions, discovery_device_ids};
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2::{AnyThread, DefinedClass, msg_send};
        use objc2_foundation::{NSNotification, NSString};
        use std::collections::HashSet;
        use std::ffi::c_void;
        use std::sync::atomic::Ordering;

        let _guard = hotplug_test_lock();
        let sessions = camera_discovery_sessions();
        assert!(!sessions.is_empty(), "macOS must provide at least one camera discovery session");

        let mut initial: HashSet<String> = discovery_device_ids(&sessions);
        initial.insert("synthetic-orphan-cam".into());
        let obs = HotplugObserver::new(sessions.clone(), initial);

        let wrong_kp = NSString::from_str("running");
        let devices_kp = NSString::from_str("devices");
        let foreign = NSString::from_str("not-a-discovery-session");
        // SAFETY: live session / foreign NSString cast as &AnyObject for synthetic KVO dispatch.
        let session_obj: &AnyObject = unsafe { &*(Retained::as_ptr(&sessions[0]).cast::<AnyObject>()) };
        let foreign_obj: &AnyObject = foreign.as_ref();
        let null_ctx: *mut c_void = std::ptr::null_mut();

        let epoch0 = HOTPLUG_EPOCH.load(Ordering::Acquire);
        // SAFETY: direct selector dispatch with wrong keyPath must be ignored.
        let _: () = unsafe {
            msg_send![
                &*obs,
                observeValueForKeyPath: &*wrong_kp,
                ofObject: Some(session_obj),
                change: None::<&AnyObject>,
                context: null_ctx
            ]
        };
        assert_eq!(HOTPLUG_EPOCH.load(Ordering::Acquire), epoch0, "wrong keyPath must be ignored");
        assert!(obs.ivars().known.lock().unwrap().contains("synthetic-orphan-cam"));

        // SAFETY: direct selector dispatch with foreign object must be ignored.
        let _: () = unsafe {
            msg_send![
                &*obs,
                observeValueForKeyPath: &*devices_kp,
                ofObject: Some(foreign_obj),
                change: None::<&AnyObject>,
                context: null_ctx
            ]
        };
        assert_eq!(HOTPLUG_EPOCH.load(Ordering::Acquire), epoch0, "foreign object must be ignored");
        assert!(obs.ivars().known.lock().unwrap().contains("synthetic-orphan-cam"));

        // SAFETY: non-AVCaptureDevice notification object must be ignored safely without mutating known.
        let note_name = NSString::from_str("AVCaptureDeviceWasConnectedNotification");
        // SAFETY: creating synthetic NSNotification with non-device object for handler guard test.
        let non_device_note = unsafe {
            NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_name, Some(foreign_obj), None)
        };
        // SAFETY: direct selector dispatch on local HotplugObserver.
        let _: () = unsafe { msg_send![&*obs, hotplugConnected: &*non_device_note] };
        assert_eq!(HOTPLUG_EPOCH.load(Ordering::Acquire), epoch0);

        // SAFETY: valid keyPath ("devices") on an owned discovery session diffs against sessions.
        let _: () = unsafe {
            msg_send![
                &*obs,
                observeValueForKeyPath: &*devices_kp,
                ofObject: Some(session_obj),
                change: None::<&AnyObject>,
                context: null_ctx
            ]
        };
        let epoch1 = HOTPLUG_EPOCH.load(Ordering::Acquire);
        assert!(epoch1 > epoch0, "valid KVO change removing orphan id must bump hotplug epoch");
        assert!(!obs.ivars().known.lock().unwrap().contains("synthetic-orphan-cam"));

        // SAFETY: duplicate KVO callback with identical devices must be a no-op.
        let _: () = unsafe {
            msg_send![
                &*obs,
                observeValueForKeyPath: &*devices_kp,
                ofObject: Some(session_obj),
                change: None::<&AnyObject>,
                context: null_ctx
            ]
        };
        assert_eq!(HOTPLUG_EPOCH.load(Ordering::Acquire), epoch1, "identical discovery set must not bump epoch");
    }

    #[test]
    fn hotplug_notifications_do_not_pollute_discovery_known_set() {
        use super::{HOTPLUG_EPOCH, HotplugObserver, camera_discovery_sessions, discovery_device_ids};
        use objc2::AnyThread;
        use objc2::rc::Retained;
        use objc2::runtime::AnyObject;
        use objc2::{DefinedClass, msg_send};
        use objc2_av_foundation::{AVCaptureDevice, AVMediaTypeAudio};
        use objc2_foundation::{NSNotification, NSString};
        use std::ffi::c_void;
        use std::sync::atomic::Ordering;

        let _guard = hotplug_test_lock();
        let sessions = camera_discovery_sessions();
        let initial = discovery_device_ids(&sessions);
        let obs = HotplugObserver::new(sessions.clone(), initial.clone());

        // Prove notifications (for audio mics or cameras) never alter `known`, so KVO never emits
        // a phantom disconnect for an audio device.
        let audio_dev =
            // SAFETY: querying static AVMediaTypeAudio default device if present on host.
            unsafe { AVMediaTypeAudio.and_then(|k| AVCaptureDevice::defaultDeviceWithMediaType(k)) };
        if let Some(audio_dev) = audio_dev {
            // SAFETY: reading uniqueID from live AVCaptureDevice.
            let dev_id = unsafe { audio_dev.uniqueID() }.to_string();
            let note_name = NSString::from_str("AVCaptureDeviceWasConnectedNotification");
            // SAFETY: Retained<AVCaptureDevice> points to a live ObjC object.
            let dev_obj: &AnyObject = unsafe { &*(Retained::as_ptr(&audio_dev).cast::<AnyObject>()) };
            // SAFETY: creating synthetic NSNotification with real AVCaptureDevice object.
            let note = unsafe {
                NSNotification::initWithName_object_userInfo(NSNotification::alloc(), &note_name, Some(dev_obj), None)
            };
            // SAFETY: direct selector dispatch on local HotplugObserver.
            let _: () = unsafe { msg_send![&*obs, hotplugConnected: &*note] };
            assert_eq!(*obs.ivars().known.lock().unwrap(), initial, "notification must not insert into known");

            // SAFETY: direct selector dispatch on local HotplugObserver for disconnect notification.
            let _: () = unsafe { msg_send![&*obs, hotplugDisconnected: &*note] };
            assert_eq!(*obs.ivars().known.lock().unwrap(), initial, "disconnect notification must not mutate known");

            if !initial.contains(&dev_id) && !sessions.is_empty() {
                let devices_kp = NSString::from_str("devices");
                // SAFETY: Retained<AVCaptureDeviceDiscoverySession> points to a live ObjC object.
                let session_obj: &AnyObject = unsafe { &*(Retained::as_ptr(&sessions[0]).cast::<AnyObject>()) };
                let null_ctx: *mut c_void = std::ptr::null_mut();
                let epoch_before = HOTPLUG_EPOCH.load(Ordering::Acquire);
                // SAFETY: invoking KVO callback must not see audio device as removed from known.
                let _: () = unsafe {
                    msg_send![
                        &*obs,
                        observeValueForKeyPath: &*devices_kp,
                        ofObject: Some(session_obj),
                        change: None::<&AnyObject>,
                        context: null_ctx
                    ]
                };
                assert_eq!(HOTPLUG_EPOCH.load(Ordering::Acquire), epoch_before);
            }
        }
    }

    use super::{BELOW_FOR_NS, ModeStep, ModeWatch, REASK_COOLDOWN_NS, below_canvas_notice, floor_for_canvas};

    const SEC: u64 = 1_000_000_000;

    /// 29 Nov: a card picked 1360×768, then said it was 640×480 forty minutes later. It is asked
    /// for its best mode again once, after it has stayed smaller for a while; not for a blip.
    #[test]
    fn a_card_that_comes_back_smaller_is_asked_for_its_mode_again_once() {
        let mut w = ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() };
        let t0 = 100 * SEC;
        assert_eq!(w.step(t0, (1920, 1080), 1), ModeStep::Fine);
        assert_eq!(w.step(t0 + SEC, (640, 480), 2), ModeStep::Fine, "the first look only starts the count");
        assert_eq!(w.step(t0 + SEC + BELOW_FOR_NS / 2, (640, 480), 3), ModeStep::Fine, "not yet for long enough");
        assert_eq!(w.step(t0 + SEC + BELOW_FOR_NS, (640, 480), 4), ModeStep::Rerequest);
        w.finish_reask(Some((1920, 1080)), 4);
        // Asked: it comes back right.
        assert_eq!(w.step(t0 + 5 * SEC, (1920, 1080), 5), ModeStep::Fine);
        // A blip below that is gone before the time is up asks for nothing.
        assert_eq!(w.step(t0 + 6 * SEC, (640, 480), 6), ModeStep::Fine);
        assert_eq!(w.step(t0 + 6 * SEC + BELOW_FOR_NS / 2, (1920, 1080), 7), ModeStep::Fine);
    }

    /// A source that really is 720p (the console's output) is asked for once and then taken as it
    /// is: no loop of requests every cooldown, and it is said once that it is below the canvas.
    #[test]
    fn a_source_that_really_is_720p_is_not_asked_for_in_a_loop() {
        let mut w = ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() };
        let t = 1_000 * SEC;
        w.step(t, (1280, 720), 1);
        assert_eq!(w.step(t + BELOW_FOR_NS, (1280, 720), 2), ModeStep::Rerequest);
        w.finish_reask(Some((1920, 1080)), 2);
        // Still 720p after the request: accepted, said once, then left alone.
        w.step(t + BELOW_FOR_NS + SEC, (1280, 720), 3);
        assert_eq!(w.step(t + 2 * BELOW_FOR_NS + SEC, (1280, 720), 4), ModeStep::Below((1280, 720)));
        for k in 0..20 {
            assert_eq!(w.step(t + (10 + k * 40) * SEC, (1280, 720), 5 + k), ModeStep::Fine, "look {k}");
        }
    }

    /// A different smaller size is asked for again, but not before the cooldown.
    #[test]
    fn a_new_smaller_size_waits_for_the_cooldown() {
        let mut w = ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() };
        let t = 1_000 * SEC;
        w.step(t, (1280, 720), 1);
        assert_eq!(w.step(t + BELOW_FOR_NS, (1280, 720), 2), ModeStep::Rerequest);
        w.finish_reask(Some((1920, 1080)), 2);
        w.step(t + BELOW_FOR_NS + SEC, (640, 480), 3);
        assert_eq!(w.step(t + 2 * BELOW_FOR_NS + SEC, (640, 480), 4), ModeStep::Fine, "inside the cooldown");
        // It has been smaller all along, so the first look after the cooldown asks.
        let later = t + BELOW_FOR_NS + REASK_COOLDOWN_NS;
        assert_eq!(w.step(later, (640, 480), 5), ModeStep::Rerequest);
    }

    #[test]
    fn the_canvas_sets_what_is_big_enough_and_a_small_source_says_so() {
        assert_eq!(floor_for_canvas(0), 1920 * 1080);
        assert_eq!(floor_for_canvas(2560 * 1440), 1920 * 1080, "never more than 1080p");
        assert_eq!(floor_for_canvas(1280 * 720), 1280 * 720, "a 720p canvas is satisfied by 720p");
        assert_eq!(floor_for_canvas(640 * 360), 1280 * 720, "and never less than 720p");
        let n = below_canvas_notice("USB2 Video", (1280, 720), 1920 * 1080).expect("a notice");
        assert_eq!(n.line, "USB2 Video is sending 1280×720: smaller than the canvas.");
        assert!(below_canvas_notice("USB2 Video", (1920, 1080), 1920 * 1080).is_none());
    }

    #[test]
    fn reask_stops_on_drop_always_commits_and_clears_asked_at_when_lock_fails() {
        use super::{CameraMode, DeliveryLog, Shared, run_reask};
        use crate::engine::CameraSpec;
        use objc2::rc::Retained;
        use objc2_foundation::{NSArray, NSString};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        struct DropMark<'a>(&'a AtomicBool);
        impl Drop for DropMark<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let mk_mode = || CameraMode {
            spec: CameraSpec { id: "cam".into(), size: None, fps: Some(60) },
            preferred_size: Some((1920, 1080)),
            watch: Mutex::new(ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() }),
            log: Mutex::new(DeliveryLog::new(0)),
            fps: Default::default(),
            set_fps: Default::default(),
            rate: Default::default(),
        };

        // 1. Stopping when dropping is set before DeviceLock::acquire.
        let shared = Shared::default();
        shared.dropping.store(true, Ordering::Release);
        let mode = mk_mode();
        let locked = AtomicBool::new(false);
        let applied = AtomicBool::new(false);
        run_reask(
            &shared,
            &mode,
            (640, 480),
            || {
                locked.store(true, Ordering::Release);
                Some(())
            },
            || {},
            || {
                applied.store(true, Ordering::Release);
                (None, None)
            },
            || {},
        );
        assert!(!locked.load(Ordering::Acquire), "must stop before acquiring lock when dropping");
        assert!(!applied.load(Ordering::Acquire));

        // 2. Stopping when dropping flips while waiting for the lock (before beginConfiguration / apply).
        let shared = Shared::default();
        let mode = mk_mode();
        let unlocked = AtomicBool::new(false);
        let began = AtomicBool::new(false);
        let applied = AtomicBool::new(false);
        run_reask(
            &shared,
            &mode,
            (640, 480),
            || {
                shared.dropping.store(true, Ordering::Release);
                Some(DropMark(&unlocked))
            },
            || began.store(true, Ordering::Release),
            || {
                applied.store(true, Ordering::Release);
                (None, None)
            },
            || {},
        );
        assert!(unlocked.load(Ordering::Acquire), "lock must be released");
        assert!(!began.load(Ordering::Acquire));
        assert!(!applied.load(Ordering::Acquire), "must stop before format change when dropping");

        // 3. Failed lock clears in_flight and leaves retry open after cooldown instead of accepting.
        let shared = Shared::default();
        let mode = mk_mode();
        let t = 1_000 * SEC;
        {
            let mut w = mode.watch.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(w.step(t, (640, 480), 1), ModeStep::Fine);
            assert_eq!(w.step(t + BELOW_FOR_NS, (640, 480), 2), ModeStep::Rerequest);
            assert_eq!(w.in_flight, Some((640, 480)));
            assert_eq!(w.asked_at, None);
        }
        run_reask(&shared, &mode, (640, 480), || None::<()>, || {}, || (None, None), || {});
        {
            let mut w = mode.watch.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(w.in_flight, None, "failed lock must clear in_flight");
            assert_eq!(w.asked_at, None, "failed lock must keep asked_at unset");
            assert_eq!(w.accepted, None);
            assert_eq!(w.step(t + 2 * BELOW_FOR_NS, (640, 480), 3), ModeStep::Fine, "waits for cooldown");
            assert_eq!(
                w.step(t + BELOW_FOR_NS + REASK_COOLDOWN_NS, (640, 480), 4),
                ModeStep::Rerequest,
                "must ask again instead of accepting degraded mode"
            );
        }

        // 4. Objective-C exception during format change still commits configuration and unlocks,
        //    and an Objective-C exception during commit is also caught cleanly.
        let shared = Arc::new(Shared::default());
        let mode = mk_mode();
        let unlocked = AtomicBool::new(false);
        let committed = AtomicBool::new(false);
        run_reask(
            &shared,
            &mode,
            (640, 480),
            || Some(DropMark(&unlocked)),
            || {},
            || {
                let empty: Retained<NSArray<NSString>> = NSArray::new();
                let _ = empty.objectAtIndex(0);
                (None, Some((1280, 720)))
            },
            || {
                committed.store(true, Ordering::Release);
                let empty: Retained<NSArray<NSString>> = NSArray::new();
                let _ = empty.objectAtIndex(0);
            },
        );
        assert!(committed.load(Ordering::Acquire), "commitConfiguration must run even on ObjC exception");
        assert!(unlocked.load(Ordering::Acquire), "lock must unlock after ObjC exception");
    }

    #[test]
    fn camera_on_its_own_settings_populates_watch_mode_from_active() {
        use super::{Format, auto_usb_spec, watch_mode_for_open};
        use crate::engine::CameraSpec;

        let formats = [Format { width: 1920, height: 1080, max_fps: 59.94, fourcc: 0 }];
        let spec = CameraSpec { id: "cam-own".into(), size: None, fps: None };
        // Active rate >= 24 fps means auto_usb_spec leaves the opening format untouched.
        let effective = auto_usb_spec(&spec.id, Some((1920, 1080)), 59.94, &formats);
        assert!(effective.is_none());

        let mode = watch_mode_for_open(&spec, effective, None, Some((1920, 1080)), 59.94, 0);
        assert_eq!(mode.spec, CameraSpec { id: "cam-own".into(), size: None, fps: Some(60) });
        assert_eq!(mode.preferred_size, Some((1920, 1080)));
        // Its own rate is not a rate asked for: the rate watch stays off (no re-pacing at 60).
        assert_eq!(mode.fps.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(mode.asked_spec().fps, Some(60), "a size re-request still asks for the active rate");
        let asked_50 = CameraSpec { id: "cam-50".into(), size: None, fps: Some(50) };
        let mode_50 = watch_mode_for_open(&asked_50, Some(asked_50.clone()), None, Some((1920, 1080)), 50.0, 0);
        assert_eq!(mode_50.fps.load(std::sync::atomic::Ordering::Relaxed), 50);
        mode_50.fps.store(30, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(mode_50.asked_spec().fps, Some(30), "a re-request keeps the stepped-down rate");
        let mut w = mode.watch.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(w.picked, Some((1920, 1080)));
        assert_eq!(w.step(10 * SEC, (640, 480), 1), ModeStep::Fine);
        assert_eq!(w.step(10 * SEC + BELOW_FOR_NS, (640, 480), 2), ModeStep::Rerequest);
    }

    #[test]
    fn fallback_mode_selection_is_independent_of_format_order() {
        use super::{FOURCC_MJPEG_DMB1, Format, pick_format_for};
        use objc2_core_video::{
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as nv12, kCVPixelFormatType_422YpCbCr8_yuvs as yuvs,
        };

        let f = |width, height, max_fps, fourcc| Format { width, height, max_fps, fourcc };
        let base = [f(1920, 1080, 29.90, nv12), f(2560, 1440, 29.98, nv12), f(3840, 2160, 30.06, nv12)];
        let perms = [[0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]];
        for usb in [false, true] {
            for p in perms {
                let reordered = [base[p[0]], base[p[1]], base[p[2]]];
                let idx = pick_format_for(&reordered, None, Some(60), None, usb, TEST_FLOOR)
                    .unwrap_or_else(|| panic!("expected fallback match"));
                assert_eq!(
                    (reordered[idx].width, reordered[idx].height, reordered[idx].max_fps),
                    (2560, 1440, 29.98),
                    "order {p:?} (usb={usb}) picked wrong mode"
                );
            }
        }

        // Same-area tolerance tiebreak (59.90 vs 59.98 vs 60.06) must also be order-independent.
        let same_area =
            [f(1920, 1080, 59.90, nv12), f(1920, 1080, 59.98, FOURCC_MJPEG_DMB1), f(1920, 1080, 60.06, yuvs)];
        for p in perms {
            let reordered = [same_area[p[0]], same_area[p[1]], same_area[p[2]]];
            let idx = pick_format_for(&reordered, Some((1920, 1080)), Some(60), None, false, TEST_FLOOR)
                .unwrap_or_else(|| panic!("expected same-area match"));
            assert_eq!(
                (reordered[idx].fourcc, reordered[idx].max_fps),
                (FOURCC_MJPEG_DMB1, 59.98),
                "order {p:?} broke tie inconsistently"
            );
        }
    }

    #[test]
    fn rate_only_request_applies_floor_before_shape_while_keeping_shape_within_tier() {
        use super::{Format, pick_format_for};
        let f = |width, height, max_fps| Format { width, height, max_fps, fourcc: 0 };

        let modes = [f(1280, 720, 60.0), f(1920, 1200, 30.0)];
        assert_eq!(
            pick_format_for(&modes, None, Some(60), None, false, TEST_FLOOR),
            Some(1),
            "1920x1200@30 meets 1080p floor and must beat 1280x720@60 for rate-only"
        );

        let with_16_9 = [f(1280, 720, 60.0), f(1920, 1200, 30.0), f(1920, 1080, 30.0)];
        assert_eq!(
            pick_format_for(&with_16_9, None, Some(60), None, false, TEST_FLOOR),
            Some(2),
            "shape preference must still pick 16:9 within the floor-eligible tier"
        );

        // Explicit-size requests keep shape preference ahead of floor/size tradeoffs.
        assert_eq!(pick_format_for(&modes, Some((2560, 1440)), Some(60), None, false, TEST_FLOOR), Some(0));
    }

    #[test]
    fn its_own_camera_recovers_to_original_active_size_and_falls_back_when_gone() {
        use super::{Format, pick_format_for_apply, watch_mode_for_open};
        use crate::engine::CameraSpec;

        let f = |width, height, max_fps| Format { width, height, max_fps, fourcc: 0 };
        let spec = CameraSpec { id: "card-1440".into(), size: None, fps: None };
        let mode = watch_mode_for_open(&spec, None, None, Some((2560, 1440)), 60.0, 0);
        assert_eq!(mode.spec, CameraSpec { id: "card-1440".into(), size: None, fps: Some(60) });
        assert_eq!(mode.preferred_size, Some((2560, 1440)));

        let all = [f(640, 480, 60.0), f(1920, 1080, 60.0), f(2560, 1440, 60.0)];
        let degraded_active = Some((640, 480));
        // Without recovery preference, degraded active dims cannot restore 1440p60.
        assert_eq!(pick_format_for_apply(&all, &mode.spec, degraded_active, None, false, TEST_FLOOR), Some(1));
        // With the original active dimensions passed as preference, 1440p60 is restored.
        assert_eq!(
            pick_format_for_apply(&all, &mode.spec, degraded_active, mode.preferred_size, false, TEST_FLOOR),
            Some(2)
        );

        // If 1440p is no longer usable at 60 fps, fall back cleanly to 1080p60.
        let no_1440 = [f(640, 480, 60.0), f(1920, 1080, 60.0)];
        assert_eq!(
            pick_format_for_apply(&no_1440, &mode.spec, degraded_active, mode.preferred_size, false, TEST_FLOOR),
            Some(1)
        );
        let slow_1440 = [f(640, 480, 60.0), f(1920, 1080, 60.0), f(2560, 1440, 15.0)];
        assert_eq!(
            pick_format_for_apply(&slow_1440, &mode.spec, degraded_active, mode.preferred_size, false, TEST_FLOOR),
            Some(1)
        );
    }

    #[test]
    fn reask_and_teardown_serialize_open_config_and_bound_wait() {
        use super::{CameraMode, DeliveryLog, Shared, run_reask, run_teardown_bounded};
        use crate::engine::CameraSpec;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        fn push(log: &Mutex<Vec<&'static str>>, ev: &'static str) {
            log.lock().unwrap_or_else(|e| e.into_inner()).push(ev);
        }

        let shared = Arc::new(Shared::default());
        let mode = Arc::new(CameraMode {
            spec: CameraSpec { id: "cam".into(), size: None, fps: Some(60) },
            preferred_size: Some((1920, 1080)),
            watch: Mutex::new(ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() }),
            log: Mutex::new(DeliveryLog::new(0)),
            fps: Default::default(),
            set_fps: Default::default(),
            rate: Default::default(),
        });

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (stop_done_tx, stop_done_rx) = mpsc::sync_channel::<()>(1);

        let shared_w = Arc::clone(&shared);
        let mode_w = Arc::clone(&mode);
        let log_w = Arc::clone(&log);
        let reask_thread = std::thread::spawn(move || {
            run_reask(
                &shared_w,
                &mode_w,
                (640, 480),
                || Some(()),
                || push(&log_w, "begin"),
                || {
                    push(&log_w, "apply");
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    (None, Some((1920, 1080)))
                },
                || push(&log_w, "commit"),
            );
        });

        let _ = entered_rx.recv();
        let log_stop = Arc::clone(&log);
        let finished = run_teardown_bounded(Arc::clone(&shared), (), Duration::from_millis(20), move |_| {
            push(&log_stop, "stop");
            let _ = stop_done_tx.send(());
        });
        assert!(!finished, "teardown must detach at timeout while begin/commitConfiguration is open");
        assert!(
            !log.lock().unwrap_or_else(|e| e.into_inner()).contains(&"stop"),
            "stop must never run while begin/commitConfiguration is open"
        );

        let _ = release_tx.send(());
        let _ = stop_done_rx.recv();
        let _ = reask_thread.join();
        assert_eq!(*log.lock().unwrap_or_else(|e| e.into_inner()), vec!["begin", "apply", "commit", "stop"]);
    }

    #[test]
    fn teardown_does_not_wait_for_device_lock_and_reask_aborts_after_lock() {
        use super::{CameraMode, DeliveryLog, Shared, run_reask, run_teardown_bounded};
        use crate::engine::CameraSpec;
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        fn push(log: &Mutex<Vec<&'static str>>, ev: &'static str) {
            log.lock().unwrap_or_else(|e| e.into_inner()).push(ev);
        }

        let shared = Arc::new(Shared::default());
        let mode = Arc::new(CameraMode {
            spec: CameraSpec { id: "cam".into(), size: None, fps: Some(60) },
            preferred_size: Some((1920, 1080)),
            watch: Mutex::new(ModeWatch {
                picked: Some((1920, 1080)),
                in_flight: Some((640, 480)),
                ..ModeWatch::default()
            }),
            log: Mutex::new(DeliveryLog::new(0)),
            fps: Default::default(),
            set_fps: Default::default(),
            rate: Default::default(),
        });

        let (locked_tx, locked_rx) = mpsc::sync_channel::<()>(1);
        let (unlock_tx, unlock_rx) = mpsc::sync_channel::<()>(1);

        let shared_w = Arc::clone(&shared);
        let mode_w = Arc::clone(&mode);
        let log_w = Arc::clone(&log);
        let reask_thread = std::thread::spawn(move || {
            run_reask(
                &shared_w,
                &mode_w,
                (640, 480),
                || {
                    let _ = locked_tx.send(());
                    let _ = unlock_rx.recv();
                    Some(())
                },
                || push(&log_w, "begin"),
                || {
                    push(&log_w, "apply");
                    (None, Some((1920, 1080)))
                },
                || push(&log_w, "commit"),
            );
        });

        let _ = locked_rx.recv();
        let log_stop = Arc::clone(&log);
        let finished = run_teardown_bounded(Arc::clone(&shared), (), Duration::from_secs(2), move |_| {
            push(&log_stop, "stop");
        });
        assert!(finished, "teardown must not wait for DeviceLock::acquire");
        assert_eq!(*log.lock().unwrap_or_else(|e| e.into_inner()), vec!["stop"]);

        let _ = unlock_tx.send(());
        let _ = reask_thread.join();
        assert_eq!(
            *log.lock().unwrap_or_else(|e| e.into_inner()),
            vec!["stop"],
            "re-ask must abort under config_lock after dropping is set"
        );
        assert_eq!(mode.watch.lock().unwrap_or_else(|e| e.into_inner()).in_flight, None);
    }

    #[test]
    fn smaller_mode_requires_completed_reask_and_fresh_frame_and_retries_after_failure() {
        use super::{CameraMode, DeliveryLog, Shared, run_reask};
        use crate::engine::CameraSpec;
        use objc2::rc::Retained;
        use objc2_foundation::{NSArray, NSString};
        use std::sync::Mutex;
        use std::sync::atomic::Ordering;

        let t = 1_000 * SEC;

        // 1. Slow pending worker must never trigger Below/accepted, and stale pre-apply frame
        //    count after success must still wait for a fresh delivery.
        let mut w = ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() };
        assert_eq!(w.step(t, (1280, 720), 10), ModeStep::Fine);
        assert_eq!(w.step(t + BELOW_FOR_NS, (1280, 720), 11), ModeStep::Rerequest);
        assert_eq!(w.in_flight, Some((1280, 720)));
        assert_eq!(w.asked_at, None);

        for s in 1..=5 {
            assert_eq!(w.step(t + BELOW_FOR_NS + s * SEC, (1280, 720), 11 + s), ModeStep::Fine);
            assert_eq!(w.accepted, None, "must not accept while re-request is in flight (sec {s})");
        }

        // Worker succeeds while count is 20: stale count=20 polls must not start acceptance.
        w.finish_reask(Some((1920, 1080)), 20);
        assert_eq!(w.in_flight, None);
        assert_eq!(w.asked_at, Some(((1280, 720), 20)));
        assert_eq!(w.step(t + 10 * SEC, (1280, 720), 20), ModeStep::Fine);
        assert_eq!(w.step(t + 10 * SEC + BELOW_FOR_NS, (1280, 720), 20), ModeStep::Fine);
        assert_eq!(w.accepted, None, "stale pre-apply frames must not confirm smaller mode");

        // Fresh frame arrives (count=21) and persists for BELOW_FOR_NS: one Below notice, then Fine.
        assert_eq!(w.step(t + 15 * SEC, (1280, 720), 21), ModeStep::Fine);
        assert_eq!(w.step(t + 15 * SEC + BELOW_FOR_NS, (1280, 720), 22), ModeStep::Below((1280, 720)));
        assert_eq!(w.accepted, Some((1280, 720)));
        assert_eq!(w.step(t + 20 * SEC, (1280, 720), 23), ModeStep::Fine);

        // 2. Worker failure after slow polls (apply exception, commit exception, or None size)
        //    clears in_flight, never sets accepted, and keeps retry open after cooldown.
        for case in 0..3 {
            let shared = Shared::default();
            shared.count.store(100, Ordering::Release);
            let mode = CameraMode {
                spec: CameraSpec { id: "cam".into(), size: None, fps: Some(60) },
                preferred_size: Some((1920, 1080)),
                watch: Mutex::new(ModeWatch { picked: Some((1920, 1080)), ..ModeWatch::default() }),
                log: Mutex::new(DeliveryLog::new(0)),
                fps: Default::default(),
                set_fps: Default::default(),
                rate: Default::default(),
            };
            {
                let mut mw = mode.watch.lock().unwrap_or_else(|e| e.into_inner());
                assert_eq!(mw.step(t, (640, 480), 100), ModeStep::Fine);
                assert_eq!(mw.step(t + BELOW_FOR_NS, (640, 480), 101), ModeStep::Rerequest);
                assert_eq!(mw.step(t + 3 * BELOW_FOR_NS, (640, 480), 102), ModeStep::Fine);
                assert_eq!(mw.accepted, None);
            }
            match case {
                0 => run_reask(&shared, &mode, (640, 480), || Some(()), || {}, || (None, None), || {}),
                1 => run_reask(
                    &shared,
                    &mode,
                    (640, 480),
                    || Some(()),
                    || {},
                    || {
                        let empty: Retained<NSArray<NSString>> = NSArray::new();
                        let _ = empty.objectAtIndex(0);
                        (None, Some((1920, 1080)))
                    },
                    || {},
                ),
                _ => run_reask(
                    &shared,
                    &mode,
                    (640, 480),
                    || Some(()),
                    || {},
                    || (None, Some((1920, 1080))),
                    || {
                        let empty: Retained<NSArray<NSString>> = NSArray::new();
                        let _ = empty.objectAtIndex(0);
                    },
                ),
            }
            let mut mw = mode.watch.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(mw.in_flight, None, "case {case} must clear in_flight");
            assert_eq!(mw.asked_at, None, "case {case} must leave asked_at unset");
            assert_eq!(mw.accepted, None, "case {case} must never accept smaller mode");
            assert_eq!(mw.step(t + 4 * BELOW_FOR_NS, (640, 480), 103), ModeStep::Fine);
            assert_eq!(mw.step(t + 5 * BELOW_FOR_NS, (640, 480), 104), ModeStep::Fine, "inside cooldown");
            assert_eq!(mw.accepted, None);
            assert_eq!(
                mw.step(t + BELOW_FOR_NS + REASK_COOLDOWN_NS, (640, 480), 105),
                ModeStep::Rerequest,
                "case {case} must keep retry open after cooldown"
            );
        }
    }

    #[test]
    fn delivery_log_uses_real_elapsed_time_and_survives_zero_frame_first_look() {
        use super::{DeliveryLog, FIRST_LOG_NS, LOG_EVERY_NS};

        // Stall/sleep: 120 s between logs at 30 fps must report 30.0 fps, not 60.0.
        let mut log = DeliveryLog::new(100 * SEC);
        assert!(log.step(100 * SEC + FIRST_LOG_NS - 1, 290).is_none());
        let fps1 = log.step(100 * SEC + FIRST_LOG_NS, 300).expect("first log");
        assert!((fps1 - 30.0).abs() < 1e-6, "got {fps1}");
        let fps2 = log.step(100 * SEC + FIRST_LOG_NS + 2 * LOG_EVERY_NS, 300 + 3600).expect("stalled log");
        assert!((fps2 - 30.0).abs() < 1e-6, "stalled log must divide by actual 120 s elapsed, got {fps2}");

        // 0 frames on first look: next log 60 s later with 1800 frames must report 30.0 fps, not 180.0.
        let mut log_zero = DeliveryLog::new(200 * SEC);
        let first_zero = log_zero.step(200 * SEC + FIRST_LOG_NS, 0).expect("zero-frame first log");
        assert_eq!(first_zero, 0.0);
        let next = log_zero.step(200 * SEC + FIRST_LOG_NS + LOG_EVERY_NS, 1800).expect("second log");
        assert!((next - 30.0).abs() < 1e-6, "must not reuse FIRST_LOG_NS when first look had 0 frames, got {next}");
    }

    /// 5 Dec: the owner's "USB2 Video" HDMI capture card (USB 2.0, behind a hub), as AVFoundation
    /// lists it. 1080p/1200p/1600x1200 lists a fixed 50 fps; asked for it, Ferrocast's log says 25.0 in
    /// 100+ lines, then 30.0 from 21:55Z on 4 Dec with nothing changed in the app (the owner's probe got 30).
    fn usb2_video_formats() -> Vec<super::Format> {
        use objc2_core_video::{
            kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as nv12, kCVPixelFormatType_422YpCbCr8_yuvs as yuvs,
        };
        let f = |width, height, max_fps, fourcc| super::Format { width, height, max_fps, fourcc };
        vec![
            f(640, 480, 60.0, yuvs),
            f(640, 480, 60.0, nv12),
            f(720, 480, 60.0, yuvs),
            f(720, 480, 60.0, nv12),
            f(1024, 768, 60.0, nv12),
            f(1024, 768, 20.0, yuvs),
            f(1280, 720, 60.0, nv12),
            f(1280, 720, 15.0, yuvs),
            f(1280, 960, 60.0, nv12),
            f(1280, 1024, 60.0, nv12),
            f(1360, 768, 60.0, nv12),
            f(1600, 1200, 50.0, nv12),
            f(1600, 1200, 10.0, yuvs),
            f(1920, 1080, 50.0, nv12),
            f(1920, 1080, 10.0, yuvs),
            f(1920, 1200, 50.0, nv12),
            f(1920, 1200, 10.0, yuvs),
            f(1920, 2160, 30.0, nv12),
            f(2048, 1080, 30.0, nv12),
            f(2048, 1152, 30.0, nv12),
            f(2560, 1440, 30.0, nv12),
            f(2560, 1600, 30.0, nv12),
        ]
    }

    /// The fixed rates of that card's 1080p mode, as (min, max) pairs.
    const USB2_VIDEO_1080P_RATES: [(f64, f64); 5] =
        [(50.0, 50.0), (30.00003, 30.00003), (25.0, 25.0), (20.0, 20.0), (10.0, 10.0)];

    #[test]
    fn the_usb2_video_card_asked_for_50_gets_its_1080p_mode_on_the_raw_list() {
        use super::pick_format_for;
        let list = usb2_video_formats();
        for (fps, own) in [(50, (1920, 1080)), (50, (640, 480)), (30, (1920, 1080))] {
            let i = pick_format_for(&list, None, Some(fps), Some(own), true, TEST_FLOOR).expect("a mode");
            assert_eq!((list[i].width, list[i].height), (1920, 1080), "asked {fps} on {own:?}");
            assert_eq!(list[i].max_fps, 50.0, "the 420v 1080p mode, not the 10 fps yuvs one");
        }
    }

    fn range(
        min: f64,
        max: f64,
        min_dur: objc2_core_media::CMTime,
        max_dur: objc2_core_media::CMTime,
    ) -> super::RateRange {
        super::RateRange { min, max, min_dur, max_dur }
    }

    #[test]
    fn a_fixed_rate_takes_that_ranges_own_duration() {
        use super::frame_duration_for;
        use objc2_core_media::CMTime;
        // SAFETY: constructing and comparing valid CoreMedia CMTimes for unit tests.
        unsafe {
            let ranges = [
                range(50.0, 50.0, CMTime::new(1_000_000, 50_000_000), CMTime::new(1_000_000, 50_000_000)),
                range(30.00003, 30.00003, CMTime::new(1_000_000, 30_000_030), CMTime::new(1_000_000, 30_000_030)),
                range(25.0, 25.0, CMTime::new(1_000_000, 25_000_000), CMTime::new(1_000_000, 25_000_000)),
            ];
            let at = |fps| frame_duration_for(&ranges, fps).expect("a duration");
            assert_eq!(at(50).compare(CMTime::new(1_000_000, 50_000_000)), 0);
            assert_eq!(at(30).compare(CMTime::new(1_000_000, 30_000_030)), 0, "30 is the 30.00003 range");
            assert_eq!(at(25).compare(CMTime::new(1_000_000, 25_000_000)), 0);
            // A rate between two fixed ones takes the nearer range, never an invented duration.
            assert_eq!(at(60).compare(CMTime::new(1_000_000, 50_000_000)), 0);
            assert_eq!(at(10).compare(CMTime::new(1_000_000, 25_000_000)), 0);
            assert!(frame_duration_for(&[], 30).is_none());
            // A continuous range is clamped as before.
            let cont = [range(1.0, 60.0, CMTime::new(1, 60), CMTime::new(1, 1))];
            assert_eq!(frame_duration_for(&cont, 30).expect("duration").compare(CMTime::new(1, 30)), 0);
            assert_eq!(frame_duration_for(&cont, 120).expect("duration").compare(CMTime::new(1, 60)), 0);
        }
    }

    #[test]
    fn the_nearest_listed_range_wins_when_two_hold_the_rate() {
        use super::frame_duration_for;
        use objc2_core_media::CMTime;
        // SAFETY: constructing and comparing valid CoreMedia CMTimes for unit tests.
        unsafe {
            let ranges = [
                range(60.0, 60.0, CMTime::new(1, 60), CMTime::new(1, 60)),
                range(29.97, 29.97, CMTime::new(1001, 30000), CMTime::new(1001, 30000)),
                range(30.0, 30.0, CMTime::new(1, 30), CMTime::new(1, 30)),
            ];
            let at = |fps| frame_duration_for(&ranges, fps).expect("a duration");
            assert_eq!(at(30).compare(CMTime::new(1, 30)), 0, "30 is the 30 range, not 29.97");
            assert_eq!(at(60).compare(CMTime::new(1, 60)), 0);
        }
    }

    #[test]
    fn the_rate_watched_is_the_one_the_device_is_set_to() {
        use super::configured_fps;
        // Asked 60 on a format that tops out at 30: set to 30, and 30 delivered is no shortfall.
        assert_eq!(configured_fps(30.00003, 60), 30);
        assert_eq!(configured_fps(50.0, 50), 50);
        assert_eq!(configured_fps(0.0, 50), 50, "a device with no frame duration keeps the ask");
    }

    #[test]
    fn a_new_format_clears_what_was_settled_for_the_last_one() {
        use super::{RateOutcome, RateWatch};
        let mut w = RateWatch::new(0);
        let first = drive_rate_watch(&mut w, 0, 60, 25, 0, 50.0).expect("asked");
        w.finish(first * SEC, RateOutcome::NothingLower);
        assert_eq!(drive_rate_watch(&mut w, first + 1, first + 100, 25, 0, 50.0), None);
        // A size re-request restored a format that lists lower rates: judged again, after a warm-up.
        w.reset((first + 100) * SEC);
        let again = drive_rate_watch(&mut w, first + 101, first + 300, 25, 0, 50.0).expect("asked again");
        assert!(again >= first + 100 + 11, "after a warm-up and a sustained shortfall: {again}");
    }

    #[test]
    fn a_rate_the_card_does_not_send_steps_down_one_listed_rate_at_a_time() {
        use super::next_rate_down;
        let r = USB2_VIDEO_1080P_RATES;
        assert_eq!(next_rate_down(&r, 50.0), Some(30), "50 -> 30 (the probe saw 30 at 1/50)");
        assert_eq!(next_rate_down(&r, 30.0), Some(25));
        assert_eq!(next_rate_down(&r, 25.0), Some(20));
        // Never down to a slideshow.
        assert_eq!(next_rate_down(&r, 20.0), None);
        // A rate a hair over what was asked (59.94/60.00024) is the same rate, not a step.
        let seven20 = [(60.00024, 60.00024), (50.0, 50.0), (30.00003, 30.00003)];
        assert_eq!(next_rate_down(&seven20, 60.0), Some(50));
        // A continuous range (a phone over the air) has no listed rate to step to.
        assert_eq!(next_rate_down(&[(1.0, 60.0)], 60.0), None);
        assert_eq!(next_rate_down(&[], 60.0), None);
    }

    /// Drives a `RateWatch` the way the watchdog does: one look a second, `fps` frames and
    /// `dropped_per_s` drops each.
    fn drive_rate_watch(
        w: &mut super::RateWatch,
        from_s: u64,
        to_s: u64,
        fps: u64,
        dropped_per_s: u64,
        asked: f64,
    ) -> Option<u64> {
        (from_s..=to_s).find(|&s| w.step(s * SEC, s * fps, s * dropped_per_s, asked))
    }

    #[test]
    fn a_card_that_sends_half_the_rate_it_was_set_to_is_stepped_down_after_a_warm_up() {
        use super::{RateOutcome, RateWatch};
        // The owner's log, 4 Dec: asked 50, 25.0 delivered, from the first look on.
        let mut w = RateWatch::new(0);
        let at = drive_rate_watch(&mut w, 0, 60, 25, 0, 50.0).expect("asked again");
        assert!((10..=20).contains(&at), "after the warm-up and a sustained shortfall, not at once: {at}");
        // While the job runs there is no second request.
        assert_eq!(drive_rate_watch(&mut w, at + 1, at + 60, 25, 0, 50.0), None);
        // The lower rate was set: it is judged afresh after a warm-up, and 30 at 30 is not judged.
        w.finish(at * SEC, RateOutcome::Applied);
        assert_eq!(drive_rate_watch(&mut w, at + 1, at + 60, 30, 0, 30.0), None);
    }

    #[test]
    fn a_rate_that_is_kept_a_stall_a_webcam_in_a_dim_room_or_our_own_drops_are_left_alone() {
        use super::RateWatch;
        let mut full = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut full, 0, 120, 50, 0, 50.0), None, "50 at 50");
        let mut a_bit_short = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut a_bit_short, 0, 120, 40, 0, 50.0), None, "40 at 50 is close enough");
        // A 30 fps webcam that halves in a dim room: fixed-rate cards listing 50+ are the case.
        let mut dim = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut dim, 0, 120, 15, 0, 30.0), None, "15 at 30 is the room");
        let mut stalled = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut stalled, 0, 120, 0, 0, 50.0), None, "a stall is the watchdog's");
        // Frames lost on our side (the output discarded them) are not the card's doing.
        let mut ours = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut ours, 0, 120, 25, 25, 50.0), None, "25 got through, 25 dropped");
        // 3 s at half, then back to full: no request.
        let mut blip = RateWatch::new(0);
        assert_eq!(drive_rate_watch(&mut blip, 0, 30, 50, 0, 50.0), None);
        let mut count = 30 * 50;
        for s in 31..=33 {
            count += 25;
            assert!(!blip.step(s * SEC, count, 0, 50.0));
        }
        for s in 34..=120 {
            count += 50;
            assert!(!blip.step(s * SEC, count, 0, 50.0));
        }
    }

    #[test]
    fn a_format_with_no_lower_rate_is_settled_and_a_busy_device_is_tried_again_later() {
        use super::{RateOutcome, RateWatch};
        let mut w = RateWatch::new(0);
        let first = drive_rate_watch(&mut w, 0, 60, 25, 0, 50.0).expect("asked");
        w.finish(first * SEC, RateOutcome::NothingLower);
        assert_eq!(drive_rate_watch(&mut w, first + 1, first + 300, 25, 0, 50.0), None, "settled: never asked again");

        let mut busy = RateWatch::new(0);
        let first = drive_rate_watch(&mut busy, 0, 60, 25, 0, 50.0).expect("asked");
        busy.finish(first * SEC, RateOutcome::Failed);
        let again = drive_rate_watch(&mut busy, first + 1, first + 120, 25, 0, 50.0).expect("asked again");
        assert!(again >= first + 11, "after another warm-up and a sustained shortfall: {first} then {again}");
    }

    #[test]
    fn a_frame_rate_from_the_camera_s_own_frame_times() {
        use super::DeliveryLog;
        // 25 frames a second by their times, 300 frames in the first 12 s, none dropped.
        let mut log = DeliveryLog::new(0);
        let first = 5 * SEC;
        let r = log.rate_by_frame_times(300, first, first + 299 * SEC / 25).expect("rate");
        assert!((r - 25.0).abs() < 0.01, "got {r}");
        // The next line: 60 s later, 1500 more frames.
        let r = log.rate_by_frame_times(1800, first, first + 299 * SEC / 25 + 1500 * SEC / 25).expect("rate");
        assert!((r - 25.0).abs() < 0.01, "got {r}");
        // No new frame: nothing to say, not a divide by zero.
        assert_eq!(log.rate_by_frame_times(1800, first, first + 299 * SEC / 25 + 1500 * SEC / 25), None);
        // Nothing yet.
        assert_eq!(DeliveryLog::new(0).rate_by_frame_times(0, 0, 0), None);
    }

    #[test]
    fn a_duration_stands_for_its_frame_rate() {
        use super::fps_of;
        use objc2_core_media::CMTime;
        // SAFETY: constructing valid CoreMedia CMTimes for unit tests.
        unsafe {
            assert_eq!(fps_of(CMTime::new(1, 50)), 50.0);
            assert!((fps_of(CMTime::new(1_000_000, 30_000_030)) - 30.00003).abs() < 1e-6);
            assert_eq!(fps_of(CMTime::new(0, 30)), 0.0);
            assert_eq!(fps_of(CMTime::new(1, 0)), 0.0);
        }
    }

    #[test]
    fn dropped_frames_are_counted_per_log_line() {
        use super::DeliveryLog;
        let mut log = DeliveryLog::new(0);
        assert_eq!(log.dropped_since_last(7), 7);
        assert_eq!(log.dropped_since_last(7), 0);
        assert_eq!(log.dropped_since_last(12), 5);
    }

    #[test]
    fn teardown_timeout_is_three_seconds() {
        assert_eq!(super::TEARDOWN_TIMEOUT, std::time::Duration::from_secs(3));
    }
}
