//! Producer Seat (docs/plan/PRODUCER-SEAT.md, rules P1–P12).
//!
//! One guest producer joins via a single-use link to see and steer the live show without any
//! Ferrocast account, Pro secrets, files, local paths, tip notes, or private scenes/sounds:
//!
//! - Scene and sound IDs are keyed SHA-256 hashes generated fresh on every engine start (`run_key`).
//! - Private scenes and sounds (including newly seen whole-screen captures per P5) never leave the
//!   engine, never get hashed IDs, and answer identically to missing ones (`404 not_found`).
//! - P7: whenever the Studio's current scene or a fader changes without the producer having just
//!   changed it, producer changes to that same control are refused (`409 streamer_busy`) for 3 s.
//! - P5 / Watch: [`Watch::blank`] is called `true` before a private scene (or one that shows a
//!   private scene inside it) goes on air through [`Engine::studio_act`], and within one
//!   [`WATCH_TICK`] when the desktop switched by itself (a multiview click, an instant replay).
//!   It is called `false` only once no private scene is on air. [`Watch::stop`] runs as
//!   soon as the seat is removed, expires after 8 h, or ends with the stream / Pro rule (P11).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use ferrocast_core::event::{Event, EventKind};
use ferrocast_core::moments::MomentKind;
use ferrocast_store::repo;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::frames::LiveFrame;
use crate::pro::still_pro;
use crate::studio_host::{AudioCanvas, AudioChange, ItemEdit, StudioAct};
use crate::{Engine, EngineError, ProStatus, now};

const ALERTABLE: [&str; 7] = ["follow", "subscription", "gift_batch", "platform_gift", "paid_message", "tip", "raid"];

const PRIVATE_SETTINGS_KEY: &str = "producer_private";
const STREAMER_COOLDOWN: Duration = Duration::from_secs(3);
const CHANGE_RATE_WINDOW: Duration = Duration::from_secs(1);
const CHANGE_RATE_MAX: usize = 8;
const LIVE_MIN_GAP: Duration = Duration::from_millis(125);
const WATCH_TICK: Duration = Duration::from_millis(100);
const IDLE_TICK: Duration = Duration::from_secs(1);
/// The parts of `/show` that change slowly (live, replay, the streamer's name, new whole-screen
/// captures) are read once in this long: each read waits for the app's main thread.
const SLOW_TICK: Duration = Duration::from_secs(1);
/// A seat the relay couldn't be told to end is tried again this often.
const CLEAR_RETRY: Duration = Duration::from_secs(10);
const VOLUME_EPSILON: f64 = 0.002;
const MAX_OFFER_BYTES: usize = 64 * 1024;
const MAX_LABEL_CHARS: usize = 100;
const MAX_NAME_CHARS: usize = 40;
const MAX_PRIVATE_ITEMS: usize = 500;
const MAX_REVOKED_TRACKED: usize = 128;

/// Allowed cue identifiers (`POST /producer/cue`).
pub const PRODUCER_CUES: [&str; 5] = ["mic", "camera", "loud", "wrap", "chat"];

/// Why [`Watch::start`] could not start the browser picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchNo {
    Unavailable(String),
    InvalidOffer(String),
    Busy(String),
    Failed(String),
}

impl fmt::Display for WatchNo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WatchNo::Unavailable(m) | WatchNo::InvalidOffer(m) | WatchNo::Busy(m) | WatchNo::Failed(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for WatchNo {}

/// Desktop Studio video/audio peer provider for the Producer Seat (`crates/studio` / `apps/desktop`).
#[async_trait::async_trait]
pub trait Watch: Send + Sync + fmt::Debug {
    async fn start(&self, offer: String) -> Result<String, WatchNo>;
    fn stop(&self);
    fn blank(&self, blank: bool);
    fn watching(&self) -> bool;
}

/// Scene choice returned inside `GET /producer/show` and `producer` live frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerScene {
    pub id: String,
    pub name: String,
}

/// Sound fader returned inside `GET /producer/show` and `producer` live frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProducerSound {
    pub id: String,
    pub name: String,
    pub volume: f64,
    pub muted: bool,
}

/// Queue summary visible to a producer (no alert titles or tip words).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerAlerts {
    pub paused: bool,
    pub waiting: usize,
}

/// Oops readiness shown to a producer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerOops {
    pub ready: bool,
    pub back_ms: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why_not_ready: Option<String>,
}

/// Response of `GET /api/v1/producer/show` and payload of the `producer` live frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProducerShow {
    pub live: bool,
    pub live_since: Option<i64>,
    pub on_air: Option<String>,
    pub scenes: Vec<ProducerScene>,
    pub sounds: Vec<ProducerSound>,
    pub alerts: ProducerAlerts,
    pub brb: bool,
    pub oops: Option<ProducerOops>,
    pub replay: bool,
    pub streamer: String,
}

/// Response of `POST /api/v1/producer/oops`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerOopsDone {
    pub cut_ms: u32,
    pub back_ms: u32,
}

/// Response of `POST /api/v1/producer/brb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerBrb {
    pub on: bool,
}

/// Response of `POST /api/v1/producer/replay` (never exposes local file paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerReplaySaved {
    pub saved: bool,
}

/// Response of `POST /api/v1/producer/marker` (never exposes local clip paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerMarkerSaved {
    pub saved: bool,
    pub at: i64,
}

/// One public chat line (`GET /api/v1/producer/chat` item & `producer_chat` live frame).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerChatLine {
    pub platform: String,
    pub name: String,
    pub colour: Option<String>,
    pub text: String,
}

/// Response of `POST /api/v1/producer/watch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerWatchAnswer {
    pub answer: String,
}

/// Payload of the `producer_cue` live frame on the streamer's dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerCueFrame {
    pub cue: String,
    pub at: i64,
}

/// Unused pairing link summary (`GET /api/v1/producer/seat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerSeatLink {
    pub url: String,
    pub expires_at: i64,
}

/// Response of `POST /api/v1/producer/seat` (`201 Created`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerSeatCreated {
    pub url: String,
    pub expires_at: i64,
    pub name: String,
}

/// Active producer inside the seat (`GET /api/v1/producer/seat`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerSeatPerson {
    pub name: String,
    pub joined_at: i64,
    pub watching: bool,
}

/// Private scene & sound names stored in settings (`GET /seat`, `PUT /private`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProducerPrivate {
    pub scenes: Vec<String>,
    pub sounds: Vec<String>,
}

/// Response of `GET /api/v1/producer/seat` and payload of `producer_seat` live frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerSeatView {
    pub link: Option<ProducerSeatLink>,
    pub person: Option<ProducerSeatPerson>,
    pub private: ProducerPrivate,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredPrivate {
    scenes: Vec<String>,
    sounds: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    screen_seen: Vec<String>,
    /// The settings couldn't be read: everything counts as private until they can.
    #[serde(skip)]
    unknown: bool,
}

impl StoredPrivate {
    fn hides_scene(&self, name: &str) -> bool {
        self.unknown || self.scenes.iter().any(|s| s == name)
    }

    fn hides_sound(&self, name: &str) -> bool {
        self.unknown || self.sounds.iter().any(|s| s == name)
    }

    /// Whether any scene has to stay out of the friend's picture.
    fn any_scene(&self) -> bool {
        self.unknown || !self.scenes.is_empty()
    }
}

#[derive(Debug, Clone)]
struct LinkMem {
    url: String,
    expires_at: i64,
    name: String,
}

#[derive(Debug, Clone)]
struct PersonMem {
    device_id: Option<String>,
    name: String,
    joined_at: i64,
    expires_at: i64,
}

#[derive(Debug, Default)]
struct SeatMem {
    link: Option<LinkMem>,
    person: Option<PersonMem>,
    revoked_order: VecDeque<String>,
    revoked_set: HashSet<String>,
    names_by_device: HashMap<String, String>,
    was_live: bool,
    live_since: Option<i64>,
    /// Counts the seats made and ended: what began in an older one (a picture that was still
    /// connecting) ends with it.
    epoch: u64,
    /// Ended here but not yet on the relay (it couldn't be reached), and when it was last tried.
    clear_pending: Option<tokio::time::Instant>,
}

impl SeatMem {
    /// Ends whoever is in, also for this PC (the relay may not be reachable).
    fn end(&mut self) {
        self.epoch += 1;
        self.was_live = false;
        self.link = None;
        // Every device seen in it, also one the relay hasn't told the name of yet.
        let person = self.person.take().and_then(|p| p.device_id);
        for id in person.into_iter().chain(self.names_by_device.keys().cloned()) {
            if self.revoked_set.insert(id.clone()) {
                self.revoked_order.push_back(id);
            }
        }
        while self.revoked_order.len() > MAX_REVOKED_TRACKED {
            if let Some(old) = self.revoked_order.pop_front() {
                self.revoked_set.remove(&old);
            }
        }
    }

    fn allows(&self, device_id: &str) -> bool {
        // Until the relay knows the last seat is over, nobody is let in.
        if self.clear_pending.is_some() || self.revoked_set.contains(device_id) {
            return false;
        }
        !self.person.as_ref().and_then(|p| p.device_id.as_deref()).is_some_and(|active| active != device_id)
    }
}

/// What [`SLOW_TICK`] keeps between reads.
#[derive(Debug, Clone)]
struct SlowFacts {
    at: tokio::time::Instant,
    replay: bool,
    live: bool,
    live_since: Option<i64>,
    streamer: String,
}

#[derive(Debug, Clone, Copy)]
struct SoundBaseline {
    volume: f64,
    muted: bool,
    streamer_touched_at: Option<tokio::time::Instant>,
}

#[derive(Debug, Default)]
struct ControlState {
    baseline_scene: Option<String>,
    streamer_scene_touched_at: Option<tokio::time::Instant>,
    sounds: HashMap<String, SoundBaseline>,
    /// Changes the producer is making right now, and how often one began or ended: a read that
    /// overlaps one says nothing about what the streamer did.
    producer_changing: usize,
    producer_change_gen: u64,
    rate_times: VecDeque<tokio::time::Instant>,
    blanked: Option<bool>,
    /// Counts every blanking, so a read begun before one can't undo it.
    blank_gen: u64,
    /// Private scenes on their way on air right now: nothing unblanks meanwhile.
    blank_holds: usize,
    slow: Option<SlowFacts>,
    /// The slow facts the seat's end was last checked with.
    checked: Option<tokio::time::Instant>,
    /// The sounds in the last `/show`: name, id, muted.
    shown_sounds: Vec<(String, String, bool)>,
    last_show_sent_at: Option<tokio::time::Instant>,
    last_show_snapshot: Option<ProducerShow>,
    last_levels_sent_at: Option<tokio::time::Instant>,
    show_dirty: bool,
}

/// Engine runtime state for Producer Seat (one per `Engine`).
pub(crate) struct Producer {
    run_key: [u8; 32],
    watch: RwLock<Option<Arc<dyn Watch>>>,
    seat_op: tokio::sync::Mutex<()>,
    seat: Mutex<SeatMem>,
    control: Mutex<ControlState>,
    live_producers: AtomicUsize,
    /// The private lists, read from the settings once (every write goes through here).
    private: Mutex<Option<StoredPrivate>>,
    /// Held from reading the private lists to writing them, so no change is lost.
    private_op: tokio::sync::Mutex<()>,
    /// How often the streamer saved the private lists.
    private_saves: AtomicU64,
    /// One producer change at a time.
    change_op: tokio::sync::Mutex<()>,
    task_started: AtomicBool,
    /// Sources changed: look for new whole-screen captures at the next tick.
    rescan: AtomicBool,
    /// Watches that are connecting right now (a new one can overlap one that is given up).
    watch_starting: AtomicUsize,
    /// Asking the relay who joined.
    learning: AtomicBool,
}

impl fmt::Debug for Producer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Producer")
            .field("live_producers", &self.live_producers.load(Ordering::Relaxed))
            .field("has_watch", &self.watch.read().ok().is_some_and(|w| w.is_some()))
            .finish_non_exhaustive()
    }
}

impl Default for Producer {
    fn default() -> Self {
        let mut run_key = [0u8; 32];
        if getrandom::fill(&mut run_key).is_err() {
            let mut h = Sha256::new();
            h.update(now().0.to_le_bytes());
            h.update(std::process::id().to_le_bytes());
            run_key.copy_from_slice(&h.finalize());
        }
        Producer {
            run_key,
            watch: RwLock::new(None),
            seat_op: tokio::sync::Mutex::new(()),
            seat: Mutex::new(SeatMem::default()),
            control: Mutex::new(ControlState::default()),
            live_producers: AtomicUsize::new(0),
            private: Mutex::new(None),
            private_op: tokio::sync::Mutex::new(()),
            private_saves: AtomicU64::new(0),
            change_op: tokio::sync::Mutex::new(()),
            task_started: AtomicBool::new(false),
            rescan: AtomicBool::new(false),
            watch_starting: AtomicUsize::new(0),
            learning: AtomicBool::new(false),
        }
    }
}

#[derive(Debug, Clone)]
struct StudioSceneRow {
    name: String,
}

#[derive(Debug, Clone)]
struct StudioSoundRow {
    name: String,
    volume: f64,
    muted: bool,
}

#[derive(Debug, Clone, Default)]
struct StudioSnapshot {
    current: Option<String>,
    /// Every scene in the picture: the one on air, those shown inside it, the top layer.
    on_air: Vec<String>,
    scenes: Vec<StudioSceneRow>,
    sounds: Vec<StudioSoundRow>,
    oops: Option<ProducerOops>,
}

impl StudioSnapshot {
    fn private_on_air(&self, private: &StoredPrivate) -> bool {
        private.unknown || self.on_air.iter().any(|s| private.hides_scene(s))
    }
}

/// What a Studio action did to the private lists before it ran (undone when it fails).
#[derive(Debug, Default)]
pub(crate) struct ActNote {
    /// The new name, and the lists it was put on.
    to: String,
    scene: bool,
    seen: bool,
    sound: bool,
    /// Sources change: whole-screen captures are looked for again.
    rescan: bool,
    /// How often the streamer had saved the private list by then.
    saves: u64,
}

impl ActNote {
    fn changed(&self) -> bool {
        self.scene || self.seen || self.sound
    }
}

/// Marks a change the producer makes, so it isn't taken for the streamer's.
struct ProducerChange<'a>(&'a Engine);

impl<'a> ProducerChange<'a> {
    fn begin(engine: &'a Engine) -> Self {
        let mut ctrl = engine.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        ctrl.producer_changing += 1;
        ctrl.producer_change_gen += 1;
        drop(ctrl);
        Self(engine)
    }
}

impl Drop for ProducerChange<'_> {
    fn drop(&mut self) {
        let mut ctrl = self.0.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        ctrl.producer_changing = ctrl.producer_changing.saturating_sub(1);
        ctrl.producer_change_gen += 1;
    }
}

/// A picture that is connecting: private scenes are blanked from here on.
struct WatchStarting<'a>(&'a Engine);

impl<'a> WatchStarting<'a> {
    fn begin(engine: &'a Engine) -> Self {
        engine.inner.producer.watch_starting.fetch_add(1, Ordering::AcqRel);
        Self(engine)
    }
}

impl Drop for WatchStarting<'_> {
    fn drop(&mut self) {
        self.0.inner.producer.watch_starting.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What was counted before a read of the Studio, to tell what happened during it.
#[derive(Debug, Clone, Copy)]
struct ReadMark {
    blank_gen: u64,
    change_gen: u64,
}

fn seat_ended() -> EngineError {
    EngineError::Refused {
        status: 401,
        code: "unauthorized",
        message: "This producer seat was ended.".into(),
        hint: "Ask the streamer for a new link.".into(),
        retry_after: None,
    }
}

/// Keeps the picture blank while a private scene goes on air.
pub(crate) struct BlankHold<'a>(&'a Engine);

impl Drop for BlankHold<'_> {
    fn drop(&mut self) {
        let mut ctrl = self.0.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        ctrl.blank_holds = ctrl.blank_holds.saturating_sub(1);
        ctrl.blank_gen += 1;
    }
}

fn linear_from_db(db: f64) -> f64 {
    raw_from_db(db).clamp(0.0, 1.0)
}

/// Above 1 for a fader over 0 dB, so moving it there is noticed too.
fn raw_from_db(db: f64) -> f64 {
    if !db.is_finite() || db <= -100.0 { 0.0 } else { 10f64.powf(db / 20.0) }
}

fn db_from_linear(vol: f64) -> f32 {
    if !vol.is_finite() || vol <= 0.0 { -100.0 } else { (20.0 * vol.clamp(0.0, 1.0).log10()).clamp(-100.0, 0.0) as f32 }
}

fn is_whole_screen_source(kind: &str, capture: Option<u64>) -> bool {
    match kind {
        "screen_capture" => capture.is_none_or(|c| c == 0),
        "display_capture"
        | "monitor_capture"
        | "xshm_input"
        | "pipewire-screen-capture-source"
        | "pipewire-desktop-capture-source" => true,
        _ => false,
    }
}

fn clean_device_name(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let joined: String =
        cleaned.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_NAME_CHARS).collect();
    if joined.is_empty() { "Producer".into() } else { joined }
}

fn clean_private_list(items: Vec<String>) -> Result<Vec<String>, EngineError> {
    if items.len() > MAX_PRIVATE_ITEMS {
        return Err(EngineError::Invalid("Too many private items in one request.".into()));
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if item.chars().any(char::is_control) || item.chars().count() > 200 {
            return Err(EngineError::Invalid(
                "Private scene or sound names must be plain text (at most 200 chars).".into(),
            ));
        }
        if !item.is_empty() && seen.insert(item.clone()) {
            out.push(item);
        }
    }
    Ok(out)
}

fn hash_id(key: &[u8; 32], domain: &str, name: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key);
    hasher.update(domain.as_bytes());
    hasher.update([0]);
    hasher.update(name.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn map_watch_error(err: WatchNo) -> EngineError {
    match err {
        WatchNo::InvalidOffer(msg) => EngineError::Invalid(msg),
        WatchNo::Busy(msg) => EngineError::Refused {
            status: 409,
            code: "busy",
            message: msg,
            hint: "Only one producer can watch the picture at once.".into(),
            retry_after: None,
        },
        WatchNo::Unavailable(msg) | WatchNo::Failed(msg) => EngineError::Refused {
            status: 503,
            code: "picture_unavailable",
            message: msg,
            hint: "Open Ferrocast Studio on the streaming PC, then try again.".into(),
            retry_after: None,
        },
    }
}

fn map_producer_relay_error(status: u16, wait: Option<u64>, v: &Value) -> EngineError {
    let code_str = v.pointer("/error/code").and_then(Value::as_str).unwrap_or("");
    let message = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("").to_string();
    let hint = v.pointer("/error/hint").and_then(Value::as_str).unwrap_or("").to_string();
    if status == StatusCode::UNAUTHORIZED.as_u16() {
        return EngineError::Refused {
            status: 503,
            code: "relay_unrecognised",
            message: "The Ferrocast relay didn't recognise this install.".into(),
            hint: "Try again in a moment.".into(),
            retry_after: None,
        };
    }
    let mapped_code = match code_str {
        "pro_required" => "pro_required",
        "seat_taken" => "seat_taken",
        "remote_unavailable" => "remote_unavailable",
        "rate_limited" => "rate_limited",
        "invalid" => "invalid",
        "unsupported_type" => "unsupported_type",
        "not_found" => "not_found",
        _ => "relay_error",
    };
    let clamped_status = match status {
        s @ (400 | 402 | 403 | 404 | 409 | 413 | 415 | 422 | 429 | 502 | 503) => s,
        _ => 502,
    };
    EngineError::Refused {
        status: clamped_status,
        code: mapped_code,
        message: if message.is_empty() { "The Ferrocast relay refused that.".into() } else { message },
        hint,
        retry_after: (clamped_status == 429).then(|| wait.unwrap_or(60)),
    }
}

impl Engine {
    /// Registers the video/audio WebRTC provider used for `POST/DELETE /producer/watch` and
    /// private-scene blanking (like `Engine::set_studio_host`).
    pub fn set_watch(&self, watch: Arc<dyn Watch>) {
        *self.inner.producer.watch.write().unwrap_or_else(|p| p.into_inner()) = Some(watch);
        // The new one knows nothing of what the last was told.
        self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).blanked = None;
    }

    /// Starts the loop the first time a seat is used. Only from async code: it needs the runtime
    /// (`set_watch` is called on the app's main thread, which has none).
    pub(crate) fn ensure_producer_loop(&self) {
        if self.inner.producer.task_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            engine.producer_background_loop().await;
        });
    }

    fn watch(&self) -> Option<Arc<dyn Watch>> {
        self.inner.producer.watch.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Somebody watches, or their picture is connecting.
    fn picture_on(&self) -> bool {
        self.inner.producer.watch_starting.load(Ordering::Acquire) > 0 || self.watch().is_some_and(|w| w.watching())
    }

    /// Blanks or shows the picture. `seen` is the [`ControlState::blank_gen`] from before the
    /// Studio was read: showing it again is dropped when a blanking came in between. The lock is
    /// kept over the call, so two callers can't end the wrong way round.
    fn set_watch_blank(&self, blank: bool, seen: u64) {
        let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        let watch = self.watch();
        if blank {
            ctrl.blank_gen += 1;
        } else if ctrl.blank_holds > 0 || ctrl.blank_gen != seen {
            return;
        }
        if ctrl.blanked == Some(blank) {
            return;
        }
        if let Some(w) = watch {
            ctrl.blanked = Some(blank);
            w.blank(blank);
        }
    }

    fn read_mark(&self) -> ReadMark {
        let ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        ReadMark { blank_gen: ctrl.blank_gen, change_gen: ctrl.producer_change_gen }
    }

    /// Before a Studio action runs: blanks the friend's picture when it puts a private scene on
    /// air. Keep what it returns until the action is done.
    pub(crate) async fn producer_before_act(&self, act: &StudioAct) -> Option<BlankHold<'_>> {
        if !self.picture_on() {
            return None;
        }
        // `None`: what comes on air can't be told from the action alone.
        let scene = match act {
            StudioAct::SetCurrent { scene } | StudioAct::SetTopLayer { scene: Some(scene) } => Some(scene.clone()),
            StudioAct::TransitionNow { .. } | StudioAct::SwapScenes | StudioAct::TBar { .. } => {
                // Read now: the preview kept from the last look may be another one already.
                let scenes = match self.studio_host() {
                    Ok(host) => host.act(StudioAct::Scenes).await.unwrap_or(Value::Null),
                    Err(_) => return None,
                };
                scenes["preview"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
            }
            StudioAct::AddSource { source, .. } => {
                if !is_whole_screen_source(&source.kind, source.settings["capture"].as_u64()) {
                    return None;
                }
                None
            }
            StudioAct::EditItem { scene, id, edit: ItemEdit::Show }
            | StudioAct::PushItem { scene, id, visible: true, .. } => {
                let Ok(host) = self.studio_host() else { return None };
                let items = host.act(StudioAct::Items { scene: scene.clone() }).await.unwrap_or(Value::Null);
                match items.as_array().and_then(|l| l.iter().find(|i| i["id"].as_i64() == Some(*id))) {
                    Some(i) if i["kind"].as_str() == Some("scene") => i["name"].as_str().map(str::to_string),
                    Some(i) if i["kind"].as_str() != Some("group") => return None,
                    _ => None,
                }
            }
            // A window's capture turned into the whole screen.
            StudioAct::Update { settings, .. } if settings["capture"].as_u64() == Some(0) => None,
            StudioAct::AddExisting { .. } | StudioAct::PasteSource { .. } | StudioAct::Undo | StudioAct::Redo => None,
            _ => return None,
        };
        let adds_capture = matches!(
            act,
            StudioAct::AddSource { .. }
                | StudioAct::AddExisting { .. }
                | StudioAct::PasteSource { .. }
                | StudioAct::Update { .. }
        );
        let private = self.private_now(false).await;
        if !private.any_scene() && !adds_capture {
            return None;
        }
        if let Some(scene) = &scene
            && !self.shows_private(scene, &private).await
        {
            return None;
        }
        self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).blank_holds += 1;
        let hold = BlankHold(self);
        self.set_watch_blank(true, 0);
        Some(hold)
    }

    /// Whether `scene` is private or shows a private scene inside it. One that can't be read
    /// counts as private.
    async fn shows_private(&self, scene: &str, private: &StoredPrivate) -> bool {
        let Ok(host) = self.studio_host() else { return false };
        let (mut seen, mut todo) = (HashSet::new(), vec![scene.to_string()]);
        while let Some(name) = todo.pop() {
            if private.hides_scene(&name) {
                return true;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            let Ok(items) = host.act(StudioAct::Items { scene: name }).await else { return true };
            for item in items.as_array().into_iter().flatten() {
                if item["kind"].as_str() == Some("scene")
                    && item["visible"].as_bool() != Some(false)
                    && let Some(n) = item["name"].as_str()
                {
                    todo.push(n.to_string());
                }
            }
        }
        false
    }

    /// Before `act` runs: the new name of a private scene or sound is private at once, so no read
    /// in between shows it. The old name is kept too (Undo brings it back).
    pub(crate) async fn producer_act_note(&self, act: &StudioAct) -> Option<ActNote> {
        let (from, to, renames) = match act {
            StudioAct::Rename { name, new_name } => (name, new_name, true),
            StudioAct::DuplicateScene { scene, name } => (scene, name, false),
            StudioAct::AddSource { .. }
            | StudioAct::AddExisting { .. }
            | StudioAct::PasteSource { .. }
            | StudioAct::Update { .. }
            | StudioAct::Undo
            | StudioAct::Redo => return Some(ActNote { rescan: true, ..ActNote::default() }),
            _ => return None,
        };
        let _op = self.inner.producer.private_op.lock().await;
        let mut stored = self.load_private().await;
        let add = |list: &mut Vec<String>| {
            let add = list.contains(from) && !list.contains(to);
            if add {
                list.push(to.clone());
            }
            add
        };
        let saves = self.inner.producer.private_saves.load(Ordering::Acquire);
        let mut note = ActNote { to: to.clone(), rescan: true, saves, ..ActNote::default() };
        if !stored.unknown {
            note.scene = add(&mut stored.scenes);
            note.seen = add(&mut stored.screen_seen);
            note.sound = renames && add(&mut stored.sounds);
            if note.changed()
                && let Err(e) = self.save_private_stored(&stored).await
            {
                tracing::warn!(error = %e, "couldn't save which scenes are hidden from the producer");
            }
        }
        Some(note)
    }

    /// After a Studio action: what [`Self::producer_act_note`] did stays when it `worked`.
    pub(crate) async fn producer_after_act(&self, note: ActNote, worked: bool) {
        if worked && note.rescan {
            self.inner.producer.rescan.store(true, Ordering::Release);
            // While somebody watches, a new whole-screen capture is private before the picture
            // may come back.
            if self.picture_on() {
                self.private_now(false).await;
            }
        }
        if !note.changed() {
            return;
        }
        if !worked {
            let _op = self.inner.producer.private_op.lock().await;
            // The streamer saved the list meanwhile: what's private in it is their choice now.
            if self.inner.producer.private_saves.load(Ordering::Acquire) != note.saves {
                return;
            }
            let mut stored = self.load_private().await;
            for (added, list) in [
                (note.scene, &mut stored.scenes),
                (note.seen, &mut stored.screen_seen),
                (note.sound, &mut stored.sounds),
            ] {
                if added {
                    list.retain(|n| *n != note.to);
                }
            }
            if !stored.unknown
                && let Err(e) = self.save_private_stored(&stored).await
            {
                tracing::warn!(error = %e, "couldn't save which scenes are hidden from the producer");
            }
            return;
        }
        self.emit_seat_frame().await;
    }

    /// Ending the picture waits for its encoder: never on one of the runtime's own threads.
    async fn stop_watch(&self) {
        {
            let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            ctrl.blanked = None;
        }
        if let Some(w) = self.watch()
            && let Err(e) = tokio::task::spawn_blocking(move || w.stop()).await
        {
            tracing::warn!(error = %e, "the producer's picture didn't end cleanly");
        }
    }

    fn scene_id(&self, name: &str) -> String {
        hash_id(&self.inner.producer.run_key, "scene", name)
    }

    fn sound_id(&self, name: &str) -> String {
        hash_id(&self.inner.producer.run_key, "sound", name)
    }

    /// Notes the active producer device id and name from the relay tunnel (`req` or `live_open`).
    pub(crate) fn producer_note_device(&self, device_id: &str, name: &str) {
        self.ensure_producer_loop();
        let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        if seat.revoked_set.contains(device_id) {
            return;
        }
        if !name.is_empty() {
            seat.names_by_device.insert(device_id.to_string(), name.to_string());
        }
        if let Some(p) = seat.person.as_mut() {
            if p.device_id.is_none() {
                p.device_id = Some(device_id.to_string());
            }
            if !name.is_empty() && p.name.is_empty() {
                p.name = name.to_string();
            }
        }
        let known = seat.person.as_ref().is_some_and(|p| p.device_id.as_deref() == Some(device_id));
        drop(seat);
        if !known {
            self.learn_who_joined();
        }
    }

    /// Somebody the engine doesn't know uses the seat: they just joined, or the app was started
    /// again while they were in. Asks the relay once a second at most, then tells the dashboard.
    fn learn_who_joined(&self) {
        if self.inner.producer.learning.swap(true, Ordering::AcqRel) {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            {
                let _guard = engine.inner.producer.seat_op.lock().await;
                engine.sync_seat_from_relay().await;
            }
            engine.emit_seat_frame().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            engine.inner.producer.learning.store(false, Ordering::Release);
        });
    }

    /// Returns true unless this `device_id` was explicitly removed/expired on this PC.
    pub fn producer_device_allowed(&self, device_id: &str) -> bool {
        self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).allows(device_id)
    }

    /// The seat was ended here but the relay doesn't know yet: its sockets get nothing more.
    pub(crate) fn producer_seat_ending(&self) -> bool {
        self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).clear_pending.is_some()
    }

    /// Display name for logs on the PC (`tracing::info!`) given a remote `device_id`.
    pub fn producer_name_for(&self, device_id: Option<&str>) -> String {
        let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(id) = device_id {
            if let Some(n) = seat.names_by_device.get(id) {
                return n.clone();
            }
            if let Some(p) = &seat.person
                && p.device_id.as_deref() == Some(id)
            {
                return p.name.clone();
            }
        }
        seat.person
            .as_ref()
            .map(|p| p.name.clone())
            .or_else(|| seat.link.as_ref().map(|l| l.name.clone()))
            .unwrap_or_else(|| "Producer".to_string())
    }

    /// Updates count of currently open producer live WebSockets (`remote.rs`).
    pub(crate) fn producer_set_live_count(&self, count: usize) {
        self.inner.producer.live_producers.store(count, Ordering::Relaxed);
        if count > 0 {
            self.ensure_producer_loop();
        }
    }

    fn has_live_producers(&self) -> bool {
        self.inner.producer.live_producers.load(Ordering::Relaxed) > 0
    }

    pub(crate) fn producer_has_seat(&self) -> bool {
        let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        let now_ms = now().0;
        seat.link.as_ref().is_some_and(|l| l.expires_at > now_ms)
            || seat.person.as_ref().is_some_and(|p| p.expires_at > now_ms)
    }

    /// True if a joined producer seat is currently active while a stream is live (P11 tunnel keep-alive).
    pub(crate) async fn producer_seat_kept_while_live(&self) -> bool {
        let has_seat = {
            let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            let now_ms = now().0;
            seat.person.as_ref().is_some_and(|p| p.expires_at > now_ms)
                || seat.link.as_ref().is_some_and(|l| l.expires_at > now_ms)
        };
        if !has_seat {
            return false;
        }
        self.producer_is_live_now().await.0
    }

    async fn load_private(&self) -> StoredPrivate {
        if let Some(p) = self.inner.producer.private.lock().unwrap_or_else(|p| p.into_inner()).clone() {
            return p;
        }
        match self.db(|s| repo::settings::get::<StoredPrivate>(s, PRIVATE_SETTINGS_KEY)).await {
            Ok(stored) => {
                let stored = stored.unwrap_or_default();
                let mut kept = self.inner.producer.private.lock().unwrap_or_else(|p| p.into_inner());
                kept.get_or_insert(stored).clone()
            }
            Err(e) => {
                tracing::warn!(error = %e, "couldn't read which scenes are hidden from the producer: all are for now");
                StoredPrivate { unknown: true, ..StoredPrivate::default() }
            }
        }
    }

    /// In force at once, also when it can't be written.
    async fn save_private_stored(&self, stored: &StoredPrivate) -> Result<(), EngineError> {
        *self.inner.producer.private.lock().unwrap_or_else(|p| p.into_inner()) = Some(stored.clone());
        let copy = stored.clone();
        self.db(move |s| repo::settings::set(s, PRIVATE_SETTINGS_KEY, &copy)).await?;
        Ok(())
    }

    /// P5: automatically marks newly seen scenes containing a whole-screen capture as private.
    async fn synced_private(&self) -> StoredPrivate {
        let sources = match self.studio_host() {
            Ok(host) => host.act(StudioAct::Sources).await,
            Err(_) => return self.load_private().await,
        };
        let Ok(Value::Array(sources)) = sources else {
            // Looked for again at the next tick. Until then a new capture could be anywhere.
            self.inner.producer.rescan.store(true, Ordering::Release);
            return StoredPrivate { unknown: true, ..self.load_private().await };
        };
        let _op = self.inner.producer.private_op.lock().await;
        let mut stored = self.load_private().await;
        if stored.unknown {
            return stored;
        }
        let mut changed = false;
        for src in &sources {
            let kind = src.get("kind").and_then(Value::as_str).unwrap_or("");
            let capture = src.get("capture").and_then(Value::as_u64);
            if !is_whole_screen_source(kind, capture) {
                continue;
            }
            for sc in src.get("scenes").and_then(Value::as_array).into_iter().flatten() {
                let Some(scene_name) = sc.as_str() else { continue };
                if scene_name.is_empty() {
                    continue;
                }
                if !stored.screen_seen.iter().any(|s| s == scene_name) {
                    stored.screen_seen.push(scene_name.to_string());
                    if !stored.scenes.iter().any(|s| s == scene_name) {
                        stored.scenes.push(scene_name.to_string());
                    }
                    changed = true;
                }
            }
        }
        if changed && let Err(e) = self.save_private_stored(&stored).await {
            tracing::warn!(error = %e, "couldn't save which scenes are hidden from the producer");
        }
        stored
    }

    /// The private lists; new whole-screen captures are looked for when `look` or sources changed.
    async fn private_now(&self, look: bool) -> StoredPrivate {
        let rescan = self.inner.producer.rescan.swap(false, Ordering::AcqRel);
        if look || rescan { self.synced_private().await } else { self.load_private().await }
    }

    async fn read_studio_snapshot(&self, private: &StoredPrivate) -> StudioSnapshot {
        let Ok(host) = self.studio_host() else {
            return StudioSnapshot::default();
        };
        let mut snap = StudioSnapshot::default();
        // The scenes, the mixer of the one on air and what is shown in it: one read.
        if let Ok(v) = host.act(StudioAct::WatchSnapshot).await {
            let name = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
            let scenes = &v["scenes"];
            snap.current = name(&scenes["current"]);
            for item in scenes["scenes"].as_array().into_iter().flatten() {
                if let Some(name) = name(&item["name"]) {
                    snap.scenes.push(StudioSceneRow { name });
                }
            }
            snap.on_air.extend(snap.current.clone());
            snap.on_air.extend(v["items"].as_object().into_iter().flat_map(|m| m.keys().cloned()));
            snap.on_air.extend(name(&scenes["top_layer"]));
            // A private scene's own sounds stay out, also when it is shown inside another one; the
            // global ones (mic, desktop) are in every scene.
            let private_on_air = snap.private_on_air(private);
            for row in v["audio"].as_array().into_iter().flatten() {
                let Some(name) = name(&row["name"]) else { continue };
                if private_on_air && !row["global_main"].as_bool().unwrap_or(false) {
                    continue;
                }
                let volume = row["volume_db"].as_f64().map(raw_from_db).unwrap_or(1.0);
                snap.sounds.push(StudioSoundRow { name, volume, muted: row["muted"].as_bool().unwrap_or(false) });
            }
        }
        snap.oops = host.oops_state().map(|o| ProducerOops {
            ready: o.ready,
            back_ms: o.back_ms,
            why_not_ready: o.why_not_ready,
        });
        snap
    }

    /// The slow part of `/show`; read again when it's older than [`SLOW_TICK`] or `fresh`.
    async fn slow_facts(&self, fresh: bool) -> SlowFacts {
        let kept = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).slow.clone();
        if let Some(k) = kept
            && !fresh
            && k.at.elapsed() < SLOW_TICK
        {
            return k;
        }
        let (live, live_since) = self.producer_is_live_now().await;
        let replay = match self.studio_host() {
            Ok(host) => host
                .stats()
                .await
                .ok()
                .and_then(|st| st.pointer("/replay/active").and_then(Value::as_bool))
                .unwrap_or(false),
            Err(_) => false,
        };
        let streamer = self.read_streamer_name().await;
        let facts = SlowFacts { at: tokio::time::Instant::now(), replay, live, live_since, streamer };
        self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).slow = Some(facts.clone());
        facts
    }

    async fn producer_is_live_now(&self) -> (bool, Option<i64>) {
        let (platform_live, session_started) = {
            let st = self.state();
            (st.live.values().any(|v| *v), st.session.started_at.map(|m| m.0))
        };
        let hub_live = self.golive().any_hub_live();
        let (studio_live, studio_started) = match self.studio_host() {
            Ok(host) => match host.stream_stats().await {
                Ok(ss) => (
                    ss.get("active").and_then(Value::as_bool).unwrap_or(false),
                    ss.get("started_at").and_then(Value::as_i64),
                ),
                Err(_) => (false, None),
            },
            Err(_) => (false, None),
        };
        let live = platform_live || hub_live || studio_live;
        let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        if live {
            if seat.live_since.is_none() {
                seat.live_since = session_started.or(studio_started).or_else(|| Some(now().0));
            } else if session_started.is_some() {
                seat.live_since = session_started;
            }
            seat.was_live = true;
            (true, seat.live_since)
        } else {
            seat.live_since = None;
            (false, None)
        }
    }

    /// `mark`: [`Self::read_mark`] from before `snap` was read.
    fn record_observed_studio(&self, snap: &StudioSnapshot, private: &StoredPrivate, mark: ReadMark) {
        let now_inst = tokio::time::Instant::now();
        if snap.private_on_air(private) {
            self.set_watch_blank(true, mark.blank_gen);
        } else if snap.current.is_some() {
            self.set_watch_blank(false, mark.blank_gen);
        }

        let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        if ctrl.producer_changing > 0 || ctrl.producer_change_gen != mark.change_gen {
            // Half of a producer's change may be in it: the next read tells what the streamer did.
            return;
        }
        if let Some(cur) = &snap.current
            && ctrl.baseline_scene.as_ref() != Some(cur)
            && ctrl.baseline_scene.replace(cur.clone()).is_some()
        {
            ctrl.streamer_scene_touched_at = Some(now_inst);
        }
        for snd in &snap.sounds {
            let kept = ctrl.sounds.entry(snd.name.clone()).or_insert(SoundBaseline {
                volume: snd.volume,
                muted: snd.muted,
                streamer_touched_at: None,
            });
            if (snd.volume - kept.volume).abs() > VOLUME_EPSILON || snd.muted != kept.muted {
                *kept = SoundBaseline { volume: snd.volume, muted: snd.muted, streamer_touched_at: Some(now_inst) };
            }
        }
    }

    /// Takes the Studio as the producer's change left it, so it isn't read as the streamer's.
    /// Only while a [`ProducerChange`] is held.
    async fn adopt_studio(&self, private: &StoredPrivate) {
        let snap = self.read_studio_snapshot(private).await;
        let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        if snap.current.is_some() {
            ctrl.baseline_scene = snap.current;
        }
        for snd in snap.sounds {
            let touched = ctrl.sounds.get(&snd.name).and_then(|k| k.streamer_touched_at);
            ctrl.sounds
                .insert(snd.name, SoundBaseline { volume: snd.volume, muted: snd.muted, streamer_touched_at: touched });
        }
    }

    async fn read_streamer_name(&self) -> String {
        if let Ok(accounts) = self.db(repo::settings::accounts).await {
            for a in accounts {
                let name = a.display_name.trim();
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
        "Streamer".to_string()
    }

    async fn build_show(&self, fresh: bool) -> ProducerShow {
        let slow_due = {
            let ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            ctrl.slow.as_ref().is_none_or(|k| k.at.elapsed() >= SLOW_TICK)
        };
        // Before the private lists: a scene made private meanwhile must not be unblanked.
        let mark = self.read_mark();
        let private = self.private_now(fresh || slow_due).await;
        let snap = self.read_studio_snapshot(&private).await;
        self.record_observed_studio(&snap, &private, mark);
        let SlowFacts { replay, live, live_since, streamer, .. } = self.slow_facts(fresh).await;
        let on_air = snap.current.as_deref().filter(|c| !private.hides_scene(c)).map(|c| self.scene_id(c));

        let scenes: Vec<ProducerScene> = snap
            .scenes
            .iter()
            .filter(|s| !private.hides_scene(&s.name))
            .map(|s| ProducerScene { id: self.scene_id(&s.name), name: s.name.clone() })
            .collect();

        let sounds: Vec<ProducerSound> = snap
            .sounds
            .iter()
            .filter(|s| !private.hides_sound(&s.name))
            .map(|s| ProducerSound {
                id: self.sound_id(&s.name),
                name: s.name.clone(),
                volume: s.volume.clamp(0.0, 1.0),
                muted: s.muted,
            })
            .collect();

        self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).shown_sounds =
            sounds.iter().map(|s| (s.name.clone(), s.id.clone(), s.muted)).collect();

        let q = self.queue().await;
        let brb = !self.studio().brb_holds.lock().unwrap_or_else(|p| p.into_inner()).is_empty();

        ProducerShow {
            live,
            live_since,
            on_air,
            scenes,
            sounds,
            alerts: ProducerAlerts { paused: q.paused, waiting: q.waiting.len() },
            brb,
            oops: snap.oops,
            replay,
            streamer,
        }
    }

    /// Public snapshot for `GET /api/v1/producer/show` and initial WebSocket push.
    pub async fn producer_show(&self) -> Result<ProducerShow, EngineError> {
        self.ensure_producer_loop();
        let show = self.build_show(true).await;
        {
            let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            ctrl.last_show_snapshot = Some(show.clone());
        }
        Ok(show)
    }

    /// Checks and consumes one slot in the 8/s rate limiter for producer scene & fader changes.
    fn take_change_rate(&self) -> Result<(), EngineError> {
        let now_inst = tokio::time::Instant::now();
        let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(&front) = ctrl.rate_times.front() {
            if now_inst.saturating_duration_since(front) >= CHANGE_RATE_WINDOW {
                ctrl.rate_times.pop_front();
            } else {
                break;
            }
        }
        if ctrl.rate_times.len() >= CHANGE_RATE_MAX {
            return Err(EngineError::Refused {
                status: 429,
                code: "producer_rate",
                message: "Slow down a little: at most 8 scene or fader changes a second.".into(),
                hint: "Wait a fraction of a second and try again.".into(),
                retry_after: Some(1),
            });
        }
        ctrl.rate_times.push_back(now_inst);
        Ok(())
    }

    /// Emits a `producer` live frame (throttled to at most 8/sec) if anything in `/show` changed.
    async fn notify_show_changed(&self) {
        self.notify_show(false).await;
    }

    async fn notify_show(&self, fresh: bool) {
        let show = self.build_show(fresh).await;
        let now_inst = tokio::time::Instant::now();
        let send_now = {
            let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            if ctrl.last_show_snapshot.as_ref() == Some(&show) {
                false
            } else {
                ctrl.last_show_snapshot = Some(show.clone());
                let ok_rate =
                    ctrl.last_show_sent_at.is_none_or(|t| now_inst.saturating_duration_since(t) >= LIVE_MIN_GAP);
                if ok_rate {
                    ctrl.last_show_sent_at = Some(now_inst);
                    ctrl.show_dirty = false;
                    true
                } else {
                    ctrl.show_dirty = true;
                    false
                }
            }
        };
        if send_now && self.has_live_producers() {
            self.send_live(LiveFrame::new("producer", &show));
        }
    }

    /// `POST /api/v1/producer/scene { id }`.
    pub async fn producer_set_scene(&self, id: &str) -> Result<(), EngineError> {
        self.ensure_producer_loop();
        if id.trim().is_empty() {
            return Err(EngineError::Invalid("id: pick a scene id.".into()));
        }
        self.take_change_rate()?;
        let _one = self.inner.producer.change_op.lock().await;

        let mark = self.read_mark();
        let private = self.private_now(false).await;
        let snap = self.read_studio_snapshot(&private).await;
        self.record_observed_studio(&snap, &private, mark);

        let target = snap
            .scenes
            .iter()
            .filter(|s| !private.hides_scene(&s.name))
            .find(|s| self.scene_id(&s.name) == id)
            .map(|s| s.name.clone())
            .ok_or(EngineError::NotFound("scene"))?;

        {
            let ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(t) = ctrl.streamer_scene_touched_at
                && tokio::time::Instant::now().saturating_duration_since(t) < STREAMER_COOLDOWN
            {
                return Err(EngineError::Refused {
                    status: 409,
                    code: "streamer_busy",
                    message: "The streamer just changed scenes.".into(),
                    hint: "Wait 3 seconds before changing scenes again.".into(),
                    retry_after: Some(3),
                });
            }
        }

        {
            let _change = ProducerChange::begin(self);
            self.studio_act(StudioAct::SetCurrent { scene: target.clone() }).await?;
            self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).baseline_scene = Some(target);
        }
        self.notify_show_changed().await;
        Ok(())
    }

    /// `PUT /api/v1/producer/sounds/{id} { volume?, muted? }`.
    pub async fn producer_set_sound(
        &self,
        id: &str,
        volume: Option<f64>,
        muted: Option<bool>,
    ) -> Result<(), EngineError> {
        self.ensure_producer_loop();
        if volume.is_none() && muted.is_none() {
            return Err(EngineError::Invalid("Send volume, muted, or both.".into()));
        }
        if let Some(v) = volume
            && (!v.is_finite() || !(0.0..=1.0).contains(&v))
        {
            return Err(EngineError::Invalid("volume: a number from 0 to 1 (never louder).".into()));
        }
        // P12: volume fader moves are capped at 8/s; mute-only changes are never refused for rate.
        if volume.is_some() {
            self.take_change_rate()?;
        }
        let _one = self.inner.producer.change_op.lock().await;

        let mark = self.read_mark();
        let private = self.private_now(false).await;
        let snap = self.read_studio_snapshot(&private).await;
        self.record_observed_studio(&snap, &private, mark);

        let sound = snap
            .sounds
            .iter()
            .filter(|s| !private.hides_sound(&s.name))
            .find(|s| self.sound_id(&s.name) == id)
            .cloned()
            .ok_or(EngineError::NotFound("sound"))?;

        {
            let ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(t) = ctrl.sounds.get(&sound.name).and_then(|k| k.streamer_touched_at)
                && tokio::time::Instant::now().saturating_duration_since(t) < STREAMER_COOLDOWN
            {
                return Err(EngineError::Refused {
                    status: 409,
                    code: "streamer_busy",
                    message: "The streamer just adjusted that sound.".into(),
                    hint: "Wait 3 seconds before adjusting it again.".into(),
                    retry_after: Some(3),
                });
            }
        }

        let next_db = volume.map(db_from_linear);
        let next_vol = next_db.map(|d| linear_from_db(f64::from(d))).unwrap_or(sound.volume);
        let next_muted = muted.unwrap_or(sound.muted);
        let change = AudioChange { canvas: AudioCanvas::Main, volume_db: next_db, muted, ..Default::default() };
        {
            let _change = ProducerChange::begin(self);
            self.studio_act(StudioAct::SetAudio { name: sound.name.clone(), change }).await?;
            self.inner
                .producer
                .control
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .sounds
                .insert(sound.name, SoundBaseline { volume: next_vol, muted: next_muted, streamer_touched_at: None });
        }
        self.notify_show_changed().await;
        Ok(())
    }

    /// `POST /api/v1/producer/oops`.
    pub async fn producer_oops(&self) -> Result<ProducerOopsDone, EngineError> {
        let res = self.studio_oops()?;
        self.notify_show_changed().await;
        Ok(ProducerOopsDone { cut_ms: res.cut_ms, back_ms: res.back_ms })
    }

    /// `POST /api/v1/producer/brb { on }`.
    pub async fn producer_brb(&self, on: bool) -> Result<ProducerBrb, EngineError> {
        let _one = self.inner.producer.change_op.lock().await;
        // What the streamer changed just before stays theirs.
        let mark = self.read_mark();
        let private = self.private_now(false).await;
        let snap = self.read_studio_snapshot(&private).await;
        self.record_observed_studio(&snap, &private, mark);
        let out = {
            let _change = ProducerChange::begin(self);
            let out = self.set_brb(on).await;
            // BRB changes the scene and mutes sounds, also when only half of it worked.
            let private = self.private_now(false).await;
            self.adopt_studio(&private).await;
            out?
        };
        // Never leak `out["scene"]`; only return `on` and resync blank/show cleanly.
        self.notify_show_changed().await;
        Ok(ProducerBrb { on: out.get("on").and_then(Value::as_bool).unwrap_or(on) })
    }

    /// `POST /api/v1/producer/replay`.
    pub async fn producer_replay(&self) -> Result<ProducerReplaySaved, EngineError> {
        let _ = self.studio_replay_save().await?;
        self.notify_show_changed().await;
        Ok(ProducerReplaySaved { saved: true })
    }

    /// `POST /api/v1/producer/marker`.
    pub async fn producer_marker(&self, label: Option<&str>) -> Result<ProducerMarkerSaved, EngineError> {
        let clean: String =
            label.unwrap_or("").trim().chars().filter(|c| !c.is_control()).take(MAX_LABEL_CHARS).collect();
        let label = if clean.is_empty() { "Producer marker".to_string() } else { clean };
        let marker = self.add_marker_now(MomentKind::Manual, &label, None, false).await?;
        Ok(ProducerMarkerSaved { saved: true, at: marker.at })
    }

    /// `POST /api/v1/producer/alerts/{pause|resume|skip|again}`.
    pub async fn producer_alerts_action(&self, action: &str) -> Result<ProducerAlerts, EngineError> {
        let view = match action {
            "pause" => self.queue_pause().await,
            "resume" => self.queue_resume().await,
            "skip" => self.queue_skip().await,
            "again" => {
                let kinds: Vec<String> = ALERTABLE.iter().map(|s| s.to_string()).collect();
                let list = self.db(move |s| repo::events::recent_visible(s, None, 20, &kinds)).await?;
                let target = list
                    .into_iter()
                    .map(|(_, e)| e)
                    .find(|e| e.kind.is_alertable())
                    .ok_or(EngineError::NotFound("alert"))?;
                self.replay(&target.id).await?;
                self.queue().await
            }
            _ => return Err(EngineError::NotFound("action")),
        };
        let alerts = ProducerAlerts { paused: view.paused, waiting: view.waiting.len() };
        self.notify_show_changed().await;
        Ok(alerts)
    }

    /// `POST /api/v1/producer/cue { cue }`.
    pub async fn producer_cue(&self, cue: &str) -> Result<(), EngineError> {
        if !PRODUCER_CUES.contains(&cue) {
            return Err(EngineError::Invalid("cue: mic, camera, loud, wrap or chat.".into()));
        }
        self.send_live(LiveFrame::new("producer_cue", &ProducerCueFrame { cue: cue.to_string(), at: now().0 }));
        Ok(())
    }

    /// `GET /api/v1/producer/chat` — last 100 public chat lines (`platform`, `name`, `colour`, `text`).
    pub async fn producer_chat(&self) -> Result<Vec<ProducerChatLine>, EngineError> {
        let mut list = self
            .db(|s| repo::events::recent_visible(s, None, 100, &["chat_message".into()]))
            .await?
            .into_iter()
            .map(|(_, e)| e)
            .collect::<Vec<_>>();
        let cutoff = self.chat_cutoff();
        list.retain(|e| {
            e.occurred_at.0 >= cutoff && !e.source_id.as_deref().is_some_and(|id| self.is_hidden(e.platform, id))
        });
        list.reverse();
        Ok(list.into_iter().filter_map(|e| Self::chat_line_from_event(&e)).collect())
    }

    fn chat_line_from_event(e: &Event) -> Option<ProducerChatLine> {
        let EventKind::ChatMessage { actor, content, .. } = &e.kind else {
            return None;
        };
        Some(ProducerChatLine {
            platform: crate::platform_key(e.platform).to_string(),
            name: actor.display_name.clone(),
            colour: actor.color.clone(),
            text: content.text.clone(),
        })
    }

    /// Converts a broadcast `event` LiveFrame JSON string into a `producer_chat` LiveFrame when it
    /// is a non-hidden chat message; returns `None` for all other events (tips, bans, alerts…).
    pub(crate) fn producer_chat_frame_from_event(&self, raw_frame: &str) -> Option<LiveFrame> {
        let v = serde_json::from_str::<Value>(raw_frame).ok()?;
        if v.get("type").and_then(Value::as_str) != Some("event") {
            return None;
        }
        let e: Event = serde_json::from_value(v.get("data")?.clone()).ok()?;
        if e.source_id.as_deref().is_some_and(|id| self.is_hidden(e.platform, id)) {
            return None;
        }
        let line = Self::chat_line_from_event(&e)?;
        Some(LiveFrame::new("producer_chat", &line))
    }

    /// `POST /api/v1/producer/watch { offer }`.
    pub async fn producer_watch_start(
        &self,
        device_id: Option<&str>,
        offer: &str,
    ) -> Result<ProducerWatchAnswer, EngineError> {
        let epoch = {
            let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            if device_id.is_some_and(|id| !seat.allows(id)) {
                return Err(seat_ended());
            }
            seat.epoch
        };
        let offer = offer.trim();
        if offer.is_empty() || offer.len() > MAX_OFFER_BYTES || offer.chars().any(|c| c == '\0') {
            return Err(EngineError::Invalid("offer: a valid SDP offer is required.".into()));
        }
        let Some(watch) = self.watch() else {
            return Err(EngineError::Refused {
                status: 503,
                code: "picture_unavailable",
                message: "The streamer's Studio isn't ready to share the picture.".into(),
                hint: "Open Studio on the streaming PC first.".into(),
                retry_after: None,
            });
        };
        // Blank until the Studio has been read with the picture on: a scene can change while the
        // two sides connect.
        let starting = WatchStarting::begin(self);
        self.set_watch_blank(true, 0);
        let answer = watch.start(offer.to_string()).await.map_err(map_watch_error)?;
        drop(starting);
        // The seat was ended while the two sides connected: so is its picture.
        if self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).epoch != epoch {
            self.stop_watch().await;
            return Err(seat_ended());
        }
        let mark = self.read_mark();
        let private = self.private_now(true).await;
        let snap = self.read_studio_snapshot(&private).await;
        self.record_observed_studio(&snap, &private, mark);
        self.emit_seat_frame().await;
        Ok(ProducerWatchAnswer { answer })
    }

    /// `DELETE /api/v1/producer/watch`.
    pub async fn producer_watch_stop(&self) -> Result<(), EngineError> {
        let Some(watch) = self.watch() else {
            return Err(EngineError::Refused {
                status: 503,
                code: "picture_unavailable",
                message: "The streamer's Studio isn't ready to share the picture.".into(),
                hint: "Open Studio on the streaming PC first.".into(),
                retry_after: None,
            });
        };
        drop(watch);
        self.stop_watch().await;
        self.emit_seat_frame().await;
        Ok(())
    }

    /// Reads the seat from the relay → whether an unused link waits there. A seat that still has
    /// to be ended there is not taken back in.
    async fn sync_seat_from_relay(&self) -> bool {
        let epoch = {
            let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            if seat.clear_pending.is_some() {
                return false;
            }
            seat.epoch
        };
        let (Ok(url), Ok(auth)) = (self.relay_url(), self.relay_auth().await) else {
            return false;
        };
        let Ok(res) = self.relay_http().get(format!("{url}/v1/pro/producer/seat")).bearer_auth(auth).send().await
        else {
            return false;
        };
        if !res.status().is_success() {
            return false;
        }
        let Ok(v) = res.json::<Value>().await else {
            return false;
        };
        let link_waits = v.get("link").is_some_and(|l| !l.is_null());
        let expired_or_gone = {
            let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            // Ended here while the relay answered: the answer is about the old seat.
            if seat.epoch != epoch {
                return false;
            }
            let had_person = seat.person.is_some();
            let now_ms = now().0;
            if v.get("link").is_none_or(Value::is_null) {
                seat.link = None;
            } else if let Some(link) = seat.link.as_mut()
                && let Some(exp) = v.pointer("/link/expires_at").and_then(Value::as_i64)
            {
                link.expires_at = exp;
            }
            if let Some(p) = v.get("person").and_then(Value::as_object) {
                let id = p.get("id").and_then(Value::as_str).map(str::to_string);
                let name = p.get("name").and_then(Value::as_str).unwrap_or("Producer").to_string();
                let joined_at = p.get("joined_at").and_then(Value::as_i64).unwrap_or(now_ms);
                let expires_at = p.get("expires_at").and_then(Value::as_i64).unwrap_or(joined_at + 8 * 3_600_000);
                if let Some(ref did) = id {
                    seat.names_by_device.insert(did.clone(), name.clone());
                }
                seat.person = Some(PersonMem { device_id: id, name, joined_at, expires_at });
            } else {
                seat.person = None;
            }
            let gone = had_person && seat.person.is_none();
            if gone {
                seat.epoch += 1;
            }
            gone
        };
        if expired_or_gone {
            self.stop_watch().await;
        }
        link_waits
    }

    fn build_seat_view_with_private(&self, private: StoredPrivate) -> ProducerSeatView {
        let now_ms = now().0;
        let watching = self.watch().is_some_and(|w| w.watching());
        // Only looked at: what ran out is ended by the tick, which also ends the picture.
        let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        let link = seat.link.as_ref().filter(|l| l.expires_at > now_ms);
        let person = seat.person.as_ref().filter(|p| p.expires_at > now_ms);
        ProducerSeatView {
            link: link.map(|l| ProducerSeatLink { url: l.url.clone(), expires_at: l.expires_at }),
            person: person.map(|p| ProducerSeatPerson { name: p.name.clone(), joined_at: p.joined_at, watching }),
            private: ProducerPrivate { scenes: private.scenes, sounds: private.sounds },
        }
    }

    async fn emit_seat_frame(&self) {
        let private = self.synced_private().await;
        let view = self.build_seat_view_with_private(private);
        self.send_live(LiveFrame::new("producer_seat", &view));
    }

    /// `GET /api/v1/producer/seat` (PC only).
    pub async fn producer_seat(&self) -> Result<ProducerSeatView, EngineError> {
        self.ensure_producer_loop();
        let _guard = self.inner.producer.seat_op.lock().await;
        self.sync_seat_from_relay().await;
        let private = self.synced_private().await;
        Ok(self.build_seat_view_with_private(private))
    }

    /// `POST /api/v1/producer/seat { name?, replace? }` (PC only).
    pub async fn producer_create_seat(
        &self,
        name: Option<&str>,
        replace: bool,
    ) -> Result<ProducerSeatCreated, EngineError> {
        self.ensure_producer_loop();
        let _guard = self.inner.producer.seat_op.lock().await;
        let clean = name.map(clean_device_name).unwrap_or_else(|| "Producer".to_string());
        // A link made before the app was started again waits on the relay, but its address is gone
        // (only its hash is kept there) and nobody is in: a new one takes its place. So does one
        // for a seat that was ended while the relay couldn't be reached.
        let link_waits = self.sync_seat_from_relay().await;
        let replace = replace || {
            let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            seat.clear_pending.is_some() || (link_waits && seat.link.is_none() && seat.person.is_none())
        };
        let url = self.relay_url()?;
        let auth = self.relay_auth().await?;
        let res = self
            .relay_http()
            .post(format!("{url}/v1/pro/producer/seat"))
            .bearer_auth(auth)
            .json(&json!({ "name": clean, "replace": replace }))
            .send()
            .await
            .map_err(|e| EngineError::Refused {
                status: 503,
                code: "remote_unavailable",
                message: format!("Couldn't reach the Ferrocast relay: {}", e.without_url()),
                hint: "Check your internet connection and try again.".into(),
                retry_after: None,
            })?;
        let status = res.status().as_u16();
        let wait = res
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let v: Value = res.json().await.unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(map_producer_relay_error(status, wait, &v));
        }
        let link_url = v.get("url").and_then(Value::as_str).unwrap_or("").to_string();
        let expires_at = v.get("expires_at").and_then(Value::as_i64).unwrap_or(now().0 + 2 * 3_600_000);
        let returned_name = v.get("name").and_then(Value::as_str).unwrap_or(&clean).to_string();

        {
            let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            seat.end();
            seat.clear_pending = None;
            seat.link = Some(LinkMem { url: link_url.clone(), expires_at, name: returned_name.clone() });
        }
        self.stop_watch().await;
        // Made during a stream, it ends with that one (this notes that it is live).
        let _ = self.producer_is_live_now().await;
        self.set_remote_wanted(true).await;
        self.emit_seat_frame().await;
        Ok(ProducerSeatCreated { url: link_url, expires_at, name: returned_name })
    }

    /// Tells the relay the seat is over; tried again later when it can't be reached.
    async fn end_seat_on_relay(&self, why: &str) {
        let failed = match (self.relay_url(), self.relay_auth().await) {
            (Ok(url), Ok(auth)) => {
                match self.relay_http().delete(format!("{url}/v1/pro/producer/seat")).bearer_auth(auth).send().await {
                    // An older relay has no seats, and an install it doesn't know has none.
                    Ok(res) if res.status().is_success() || matches!(res.status().as_u16(), 401 | 404) => None,
                    Ok(res) => Some(format!("HTTP {}", res.status().as_u16())),
                    Err(e) => Some(e.without_url().to_string()),
                }
            }
            // No relay to tell.
            (Err(_), _) => None,
            (_, Err(e)) => Some(e.to_string()),
        };
        if let Some(e) = &failed {
            tracing::warn!(reason = why, error = %e, "couldn't end the producer's seat on the relay; trying again");
        }
        self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).clear_pending =
            failed.map(|_| tokio::time::Instant::now());
    }

    /// Ends the seat on this PC, at once: nothing here waits for the relay. `epoch`: only that one.
    async fn end_seat_here(&self, epoch: Option<u64>) -> bool {
        {
            let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            if epoch.is_some_and(|e| e != seat.epoch) {
                return false;
            }
            seat.end();
            // Refused here from now on; cleared once the relay has it too.
            seat.clear_pending = Some(tokio::time::Instant::now());
        }
        self.stop_watch().await;
        true
    }

    /// Ends the seat counted `epoch`, unless another one took its place.
    async fn clear_seat_of(&self, epoch: u64, why: &str) {
        if !self.end_seat_here(Some(epoch)).await {
            return;
        }
        self.emit_seat_frame().await;
        let _guard = self.inner.producer.seat_op.lock().await;
        // A new link made meanwhile has replaced it on the relay too.
        if self.producer_seat_ending() {
            self.end_seat_on_relay(why).await;
        }
    }

    /// `DELETE /api/v1/producer/seat` (PC only): stops video, revokes token & cuts live socket.
    pub async fn producer_delete_seat(&self) -> Result<(), EngineError> {
        self.ensure_producer_loop();
        self.end_seat_here(None).await;
        self.emit_seat_frame().await;
        let _guard = self.inner.producer.seat_op.lock().await;
        // Also a link that was being made while this waited.
        if !self.producer_seat_ending() {
            self.end_seat_here(None).await;
            self.emit_seat_frame().await;
        }
        self.end_seat_on_relay("streamer_removed").await;
        Ok(())
    }

    /// `PUT /api/v1/producer/private { scenes, sounds }` (PC only).
    pub async fn producer_set_private(
        &self,
        scenes: Vec<String>,
        sounds: Vec<String>,
    ) -> Result<ProducerPrivate, EngineError> {
        let clean_scenes = clean_private_list(scenes)?;
        let clean_sounds = clean_private_list(sounds)?;
        {
            let _op = self.inner.producer.private_op.lock().await;
            // Load persisted state directly without pre-seeding `screen_seen` for scenes that were
            // not yet synced and shown to the user.
            let existing = self.load_private().await;
            let next = StoredPrivate {
                scenes: clean_scenes,
                sounds: clean_sounds,
                screen_seen: existing.screen_seen,
                unknown: false,
            };
            self.save_private_stored(&next).await?;
            self.inner.producer.private_saves.fetch_add(1, Ordering::AcqRel);
        }
        let synced = self.synced_private().await;
        self.notify_show_changed().await;
        self.emit_seat_frame().await;
        Ok(ProducerPrivate { scenes: synced.scenes, sounds: synced.sounds })
    }

    /// Sample audio levels (`{ id: linear_peak_0_to_1 }`) for non-private sounds.
    pub(crate) async fn producer_sample_levels(&self) -> Option<BTreeMap<String, f64>> {
        let shown = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner()).shown_sounds.clone();
        if shown.is_empty() {
            return None;
        }
        let host = self.studio_host().ok()?;
        let names: Vec<String> = shown.iter().map(|(n, ..)| n.clone()).collect();
        let raw = if let Some(v) = host.levels_now(&names, true) {
            v
        } else {
            host.act(StudioAct::Levels { names, canvas: AudioCanvas::Main }).await.ok()?
        };
        let obj = raw.as_object()?;
        let mut out = BTreeMap::new();
        for (name, id, muted) in shown {
            let level = if muted {
                0.0
            } else if let Some(entry) = obj.get(&name) {
                let db = entry
                    .get("peak")
                    .and_then(|p| {
                        p.as_array()
                            .and_then(|arr| arr.iter().filter_map(Value::as_f64).reduce(f64::max))
                            .or_else(|| p.as_f64())
                    })
                    .or_else(|| entry.as_f64())
                    .unwrap_or(-100.0);
                linear_from_db(db)
            } else {
                0.0
            };
            out.insert(id, level);
        }
        (!out.is_empty()).then_some(out)
    }

    /// Periodic enforcement & monitoring step (also callable synchronously from deterministic tests).
    pub async fn producer_tick(&self) {
        self.producer_tick_with(true).await;
    }

    /// `fresh`: read the slow facts now and check the seat's end too (else both wait their turn).
    async fn producer_tick_with(&self, fresh: bool) {
        // 1. Check live stream state transition & studio state (private scenes / P7 / show diff).
        self.notify_show(fresh).await;

        let now_inst = tokio::time::Instant::now();

        // 2. Flush any pending coalesced `producer` update if 125 ms rate window opened.
        let flush_show = {
            let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            if ctrl.show_dirty
                && ctrl.last_show_sent_at.is_none_or(|t| now_inst.saturating_duration_since(t) >= LIVE_MIN_GAP)
            {
                ctrl.show_dirty = false;
                ctrl.last_show_sent_at = Some(now_inst);
                ctrl.last_show_snapshot.clone()
            } else {
                None
            }
        };
        if let Some(show) = flush_show
            && self.has_live_producers()
        {
            self.send_live(LiveFrame::new("producer", &show));
        }

        // 3. Emit `producer_levels` at most 8/s while a producer live socket is connected.
        if self.has_live_producers() {
            let due = {
                let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
                let ok = ctrl.last_levels_sent_at.is_none_or(|t| now_inst.saturating_duration_since(t) >= LIVE_MIN_GAP);
                if ok {
                    ctrl.last_levels_sent_at = Some(now_inst);
                }
                ok
            };
            if due && let Some(levels) = self.producer_sample_levels().await {
                self.send_live(LiveFrame::new("producer_levels", &levels));
            }
        }

        // Also when somebody else (`GET /show`) read them.
        let (news, live_now) = {
            let mut ctrl = self.inner.producer.control.lock().unwrap_or_else(|p| p.into_inner());
            let at = ctrl.slow.as_ref().map(|k| k.at);
            (std::mem::replace(&mut ctrl.checked, at) != at, ctrl.slow.as_ref().is_some_and(|k| k.live))
        };
        if !fresh && !news {
            return;
        }
        let retry = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).clear_pending;
        if retry.is_some_and(|t| t.elapsed() >= CLEAR_RETRY) {
            let _guard = self.inner.producer.seat_op.lock().await;
            // A new link may have taken its place while this waited.
            if self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()).clear_pending.is_some() {
                self.end_seat_on_relay("retry").await;
            }
        }

        // 4. Seat lifecycle: stream ended, 8 h / 2 h expiry, or Pro ended when not live (P11).
        let (has_seat, expired, was_live_now_ended, epoch) = {
            let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            let now_ms = now().0;
            let person_expired = seat.person.as_ref().is_some_and(|p| p.expires_at <= now_ms);
            let active_person = seat.person.as_ref().is_some_and(|p| p.expires_at > now_ms);
            let link_expired = seat.link.as_ref().is_some_and(|l| l.expires_at <= now_ms);
            // An old link running out never ends the seat of somebody who is in.
            if link_expired && active_person {
                seat.link = None;
            }
            let link_expired = link_expired && !active_person;
            let active_link = seat.link.as_ref().is_some_and(|l| l.expires_at > now_ms);
            (active_person || active_link, person_expired || link_expired, seat.was_live, seat.epoch)
        };
        // Somebody whose name the relay couldn't tell yet counts too.
        let in_use = self.has_live_producers() || self.watch().is_some_and(|w| w.watching());
        if was_live_now_ended && !live_now {
            {
                let mut seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
                seat.was_live = false;
            }
            if has_seat || expired || in_use {
                self.clear_seat_of(epoch, "stream_ended").await;
                return;
            }
        }
        if expired {
            self.clear_seat_of(epoch, "expired").await;
            return;
        }
        // P11: if cached Pro status explicitly reports Pro ended while NOT live, end the seat & stop().
        // Once: the relay is told again by the retry above.
        if !live_now
            && !self.producer_seat_ending()
            && let Ok(Some(cached_pro)) = self.db(|s| repo::settings::get::<ProStatus>(s, "pro_status")).await
            && !still_pro(&cached_pro, now().0)
            && (has_seat || in_use)
        {
            self.clear_seat_of(epoch, "pro_ended").await;
        }
    }

    /// As if the app had been started again: what was only in memory is gone.
    #[doc(hidden)]
    pub fn producer_forget_for_tests(&self) {
        *self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner()) = SeatMem::default();
    }

    #[doc(hidden)]
    pub fn producer_person_for_tests(&self) -> Option<String> {
        let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
        seat.person.as_ref().map(|p| p.name.clone())
    }

    async fn producer_background_loop(&self) {
        loop {
            let (seated, quick) = {
                let seat = self.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
                let quick = self.has_live_producers() || self.watch().is_some_and(|w| w.watching());
                (quick || seat.link.is_some() || seat.person.is_some() || seat.clear_pending.is_some(), quick)
            };
            // Nobody in and no link: nothing to read.
            if seated {
                self.producer_tick_with(false).await;
            }
            tokio::time::sleep(if quick { WATCH_TICK } else { IDLE_TICK }).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    struct TestWatch {
        watching: AtomicBool,
        stops: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Watch for TestWatch {
        async fn start(&self, offer: String) -> Result<String, WatchNo> {
            self.watching.store(true, Ordering::SeqCst);
            Ok(format!("ans:{offer}"))
        }

        fn stop(&self) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.watching.store(false, Ordering::SeqCst);
        }

        fn blank(&self, _blank: bool) {}

        fn watching(&self) -> bool {
            self.watching.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn an_unreadable_private_list_hides_everything() {
        let unknown = StoredPrivate { unknown: true, ..StoredPrivate::default() };
        assert!(unknown.hides_scene("Main") && unknown.hides_sound("Mic") && unknown.any_scene());
        assert!(StudioSnapshot::default().private_on_air(&unknown));
        let known = StoredPrivate { scenes: vec!["Desk".into()], ..StoredPrivate::default() };
        assert!(known.hides_scene("Desk") && !known.hides_scene("Main") && !known.hides_sound("Mic"));
    }

    /// Ended while the relay can't be reached: refused here, also for somebody this PC never heard
    /// the id of (the app was started again meanwhile).
    #[test]
    fn an_ended_seat_lets_nobody_in_until_the_relay_knows() {
        let mut seat = SeatMem { was_live: true, ..SeatMem::default() };
        assert!(seat.allows("dv_x"));
        let before = seat.epoch;
        seat.end();
        seat.clear_pending = Some(tokio::time::Instant::now());
        assert!(!seat.allows("dv_x"));
        assert!(!seat.was_live, "an old stream's end must not end the next seat");
        assert_ne!(seat.epoch, before);
        seat.clear_pending = None;
        assert!(seat.allows("dv_x"));
    }

    /// The relay's answer about a seat that was ended meanwhile brings nobody back.
    #[tokio::test]
    async fn a_late_answer_never_brings_a_removed_friend_back() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let relay = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", relay.local_addr().unwrap());
        let (asked, go) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let (asked2, go2) = (asked.clone(), go.clone());
        tokio::spawn(async move {
            while let Ok((mut c, _)) = relay.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = c.read(&mut buf).await.unwrap_or(0);
                let body = if buf[..n].starts_with(b"GET /v1/pro/producer/seat") {
                    asked2.notify_one();
                    go2.notified().await;
                    let later = now().0 + 3_600_000;
                    json!({ "link": null, "person": { "id": "dv_x", "name": "Sam", "joined_at": 1, "expires_at": later } })
                } else {
                    json!({ "id": "in_1", "secret": "s" })
                }
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(format!("{head}{body}").as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let apps = crate::PlatformApps { relay_url: Some(url), ..Default::default() };
        let engine = Engine::start_with(dir.path(), secrets, apps).await.unwrap();
        let look = engine.clone();
        let looking = tokio::spawn(async move { look.producer_seat().await });
        tokio::time::timeout(Duration::from_secs(5), asked.notified()).await.expect("the relay is asked");
        engine.end_seat_here(None).await;
        go.notify_one();
        assert!(looking.await.unwrap().unwrap().person.is_none());
        assert!(engine.producer_person_for_tests().is_none());
        assert!(!engine.producer_device_allowed("dv_x"));
    }

    /// Removing the friend never waits for a relay that doesn't answer.
    #[tokio::test]
    async fn a_removed_seat_ends_here_before_the_relay_answers() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let apps = crate::PlatformApps { relay_url: Some(url), ..Default::default() };
        let engine = Engine::start_with(dir.path(), secrets, apps).await.unwrap();
        let watch = Arc::new(TestWatch::default());
        engine.set_watch(watch.clone());
        engine.producer_watch_start(None, "sdp").await.unwrap();
        // Something else is already waiting for the relay.
        let _busy = engine.inner.producer.seat_op.lock().await;
        let remover = engine.clone();
        let gone = tokio::spawn(async move { remover.producer_delete_seat().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while watch.watching() || engine.producer_device_allowed("dv_x") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the friend is out at once");
        gone.abort();
    }

    #[tokio::test]
    async fn engine_seat_expires_after_eight_hours_and_stops_watch() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(ferrocast_secrets::MemorySecrets::default());
        let engine = Engine::start_with_secrets(dir.path(), secrets).await.unwrap();
        let watch = Arc::new(TestWatch::default());
        engine.set_watch(watch.clone());

        engine.producer_watch_start(None, "sdp").await.unwrap();
        assert!(watch.watching());

        {
            let mut seat = engine.inner.producer.seat.lock().unwrap_or_else(|p| p.into_inner());
            seat.person = Some(PersonMem {
                device_id: Some("dv_8h".into()),
                name: "Sam".into(),
                joined_at: now().0 - 8 * 3_600_000 - 1_000,
                expires_at: now().0 - 1_000,
            });
        }
        // Somebody looking at the seat first must not hide from the tick that it ran out.
        assert!(engine.producer_seat().await.unwrap().person.is_none());
        engine.producer_tick().await;
        // The app's own loop may have ended it first, and is still stopping the picture.
        tokio::time::timeout(Duration::from_secs(5), async {
            while watch.watching() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("8-hour expiry must call Watch::stop()");
        assert_eq!(watch.stops.load(Ordering::SeqCst), 1);
        assert!(engine.producer_seat().await.unwrap().person.is_none());
    }
}
