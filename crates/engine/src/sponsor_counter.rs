//! Pure, deterministic Sponsor Desk state machine (rules S1–S7).
//!
//! All durations, cooldowns and Oops cut windows advance against caller-supplied monotonic
//! milliseconds (`u64`), never the wall clock (S7), so unit tests drive hours of schedule and
//! platform drops instantaneously with a fake clock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ferrocast_store::repo::sponsors::{PlatformViewerSample, ShowingCheckpoint, SponsorRow};
use serde::{Deserialize, Serialize};

/// Hard cap on saved sponsors per Contract.
pub const MAX_SPONSORS: usize = 20;
/// Maximum sponsor display name length in Unicode scalar values per Contract.
pub const MAX_NAME_CHARS: usize = 60;
/// Periodic schedule bounds (`every_min`, inclusive) per Contract.
pub const MIN_EVERY_MIN: u32 = 5;
pub const MAX_EVERY_MIN: u32 = 180;
/// Per-showing duration bounds (`show_s`, inclusive) per Contract.
pub const MIN_SHOW_S: u32 = 5;
pub const MAX_SHOW_S: u32 = 120;
/// Periodic crash-safe checkpoint interval while a showing is on screen (S7).
pub const CHECKPOINT_EVERY_MS: u64 = 5_000;
/// Maximum lookback kept in memory for retroactive Oops delay cuts (covers 30-min max delay + margin).
const OOPS_WINDOW_MS: u64 = 35 * 60 * 1_000;
/// How soon a due sponsor that was held back is tried again.
const HELD_BACK_RETRY_MS: u64 = 5_000;
/// Delay after showing starts before capturing the program screenshot (~0.5 s).
pub const SCREENSHOT_DELAY_MS: u64 = 500;

/// S6 go-live reminder (in English; plain disclosure nudge, never legal advice).
pub const PRE_LIVE_REMINDER: &str =
    "Sponsor reminder: say this sponsorship aloud on stream and turn on each platform's paid promotion toggle.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SponsorLabel {
    Ad,
    Sponsored,
    PaidPartnership,
}

impl SponsorLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ad => "ad",
            Self::Sponsored => "sponsored",
            Self::PaidPartnership => "paid_partnership",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "ad" => Ok(Self::Ad),
            "sponsored" => Ok(Self::Sponsored),
            "paid_partnership" => Ok(Self::PaidPartnership),
            _ => Err("label: use ad, sponsored or paid_partnership.".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SponsorLang {
    En,
    De,
    Fr,
    Es,
    Pt,
    It,
    Hi,
}

impl SponsorLang {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::De => "de",
            Self::Fr => "fr",
            Self::Es => "es",
            Self::Pt => "pt",
            Self::It => "it",
            Self::Hi => "hi",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "en" => Ok(Self::En),
            "de" => Ok(Self::De),
            "fr" => Ok(Self::Fr),
            "es" => Ok(Self::Es),
            "pt" => Ok(Self::Pt),
            "it" => Ok(Self::It),
            "hi" => Ok(Self::Hi),
            _ => Err("language: use en, de, fr, es, pt, it or hi.".into()),
        }
    }

    /// Maps a general BCP 47 tag (e.g. "de-DE", "hi") to a supported Sponsor Desk language.
    pub fn from_locale_tag(tag: &str) -> Self {
        let base = tag.split(['-', '_']).next().unwrap_or("en").to_ascii_lowercase();
        Self::parse(&base).unwrap_or(Self::En)
    }
}

/// Fixed disclosure words (S6): never free text, always one of the supported languages.
pub const fn disclosure_text(label: SponsorLabel, lang: SponsorLang) -> &'static str {
    match (label, lang) {
        (SponsorLabel::Ad, SponsorLang::En) => "Ad",
        (SponsorLabel::Sponsored, SponsorLang::En) => "Sponsored",
        (SponsorLabel::PaidPartnership, SponsorLang::En) => "Paid partnership",

        (SponsorLabel::Ad, SponsorLang::De) => "Werbung",
        (SponsorLabel::Sponsored, SponsorLang::De) => "Gesponsert",
        (SponsorLabel::PaidPartnership, SponsorLang::De) => "Bezahlte Partnerschaft",

        (SponsorLabel::Ad, SponsorLang::Fr) => "Publicité",
        (SponsorLabel::Sponsored, SponsorLang::Fr) => "Sponsorisé",
        (SponsorLabel::PaidPartnership, SponsorLang::Fr) => "Collaboration commerciale",

        (SponsorLabel::Ad, SponsorLang::Es) => "Publicidad",
        (SponsorLabel::Sponsored, SponsorLang::Es) => "Patrocinado",
        (SponsorLabel::PaidPartnership, SponsorLang::Es) => "Colaboración pagada",

        (SponsorLabel::Ad, SponsorLang::Pt) => "Publicidade",
        (SponsorLabel::Sponsored, SponsorLang::Pt) => "Patrocinado",
        (SponsorLabel::PaidPartnership, SponsorLang::Pt) => "Parceria paga",

        (SponsorLabel::Ad, SponsorLang::It) => "Pubblicità",
        (SponsorLabel::Sponsored, SponsorLang::It) => "Sponsorizzato",
        (SponsorLabel::PaidPartnership, SponsorLang::It) => "Partnership a pagamento",

        (SponsorLabel::Ad, SponsorLang::Hi) => "विज्ञापन",
        (SponsorLabel::Sponsored, SponsorLang::Hi) => "प्रायोजित",
        (SponsorLabel::PaidPartnership, SponsorLang::Hi) => "पेड पार्टनरशिप",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SponsorPosition {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl SponsorPosition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top_left",
            Self::TopRight => "top_right",
            Self::BottomLeft => "bottom_left",
            Self::BottomRight => "bottom_right",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "top_left" => Ok(Self::TopLeft),
            "top_right" => Ok(Self::TopRight),
            "bottom_left" => Ok(Self::BottomLeft),
            "bottom_right" => Ok(Self::BottomRight),
            _ => Err("position: use top_left, top_right, bottom_left or bottom_right.".into()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SponsorSize {
    Small,
    Medium,
    Large,
}

impl SponsorSize {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "small" => Ok(Self::Small),
            "medium" => Ok(Self::Medium),
            "large" => Ok(Self::Large),
            _ => Err("size: use small, medium or large.".into()),
        }
    }
}

/// Where a card was put by hand: its top left corner and width, in ten-thousandths of the picture.
/// In JSON they are fractions. What is outside the picture is brought inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "PlaceWire", into = "PlaceWire")]
pub struct SponsorPlace {
    pub x: u16,
    pub y: u16,
    pub w: u16,
}

#[derive(Serialize, Deserialize)]
struct PlaceWire {
    x: f64,
    y: f64,
    w: f64,
}

const PLACE_UNIT: f64 = 10_000.0;

impl From<PlaceWire> for SponsorPlace {
    fn from(p: PlaceWire) -> Self {
        let part = |v: f64, lo: f64, hi: f64| (v.clamp(lo, hi) * PLACE_UNIT).round() as u16;
        // The label sets the real smallest width when the card is drawn (S6).
        let w = part(p.w, 0.02, 0.6);
        Self { x: part(p.x, 0.0, 1.0).min(10_000 - w), y: part(p.y, 0.0, 1.0), w }
    }
}

impl From<SponsorPlace> for PlaceWire {
    fn from(p: SponsorPlace) -> Self {
        let part = |v: u16| f64::from(v) / PLACE_UNIT;
        Self { x: part(p.x), y: part(p.y), w: part(p.w) }
    }
}

/// Validated sponsor configuration held in the state machine and serialized in Contract JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SponsorConfig {
    pub id: String,
    #[serde(skip)]
    pub sort_order: i64,
    pub name: String,
    pub label: SponsorLabel,
    pub language: SponsorLang,
    pub position: SponsorPosition,
    pub size: SponsorSize,
    /// Put by hand: counts instead of `position` and `size`.
    pub place: Option<SponsorPlace>,
    pub every_min: Option<u32>,
    pub show_s: u32,
    pub enabled: bool,
    pub has_image: bool,
    pub image_version: u32,
}

impl SponsorConfig {
    pub fn is_scheduled(&self) -> bool {
        self.enabled && self.has_image && self.every_min.is_some()
    }

    pub fn disclosure_label(&self) -> &'static str {
        disclosure_text(self.label, self.language)
    }

    pub fn from_row(r: &SponsorRow) -> Option<Self> {
        Some(Self {
            id: r.id.clone(),
            sort_order: r.sort_order,
            name: r.name.clone(),
            label: SponsorLabel::parse(&r.label).ok()?,
            language: SponsorLang::parse(&r.language).ok()?,
            position: SponsorPosition::parse(&r.position).ok()?,
            size: SponsorSize::parse(&r.size).ok()?,
            // One that can't be read leaves the card in its corner.
            place: r.place.as_deref().and_then(|p| serde_json::from_str(p).ok()),
            every_min: r.every_min,
            show_s: r.show_s,
            enabled: r.enabled,
            has_image: r.has_image,
            image_version: r.image_version,
        })
    }
}

/// Validates and normalizes `name` (trimmed, 1..=60 chars, no control characters).
pub fn validate_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("name: enter a sponsor name.".into());
    }
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(format!("name: keep the sponsor name within {MAX_NAME_CHARS} characters."));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("name: remove control characters from the sponsor name.".into());
    }
    Ok(trimmed.to_string())
}

pub fn validate_every_min(v: Option<u32>) -> Result<Option<u32>, String> {
    if let Some(m) = v
        && !(MIN_EVERY_MIN..=MAX_EVERY_MIN).contains(&m)
    {
        return Err(format!("every_min: choose between {MIN_EVERY_MIN} and {MAX_EVERY_MIN} minutes."));
    }
    Ok(v)
}

pub fn validate_show_s(v: u32) -> Result<u32, String> {
    if !(MIN_SHOW_S..=MAX_SHOW_S).contains(&v) {
        return Err(format!("show_s: choose between {MIN_SHOW_S} and {MAX_SHOW_S} seconds."));
    }
    Ok(v)
}

/// Canvas-space rectangle in pixels used by S2 visibility checks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// S2 visibility attributes for one drawn frame of a sponsor picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerVisibility {
    pub in_scene_on_air: bool,
    pub item_visible: bool,
    pub is_preview_only: bool,
    pub opacity: f32,
    pub rect: CanvasRect,
    pub canvas_size: (u32, u32),
}

impl LayerVisibility {
    /// Convenience visibility for Ferrocast Studio's fixed corner program overlay.
    pub fn full_program(canvas_size: (u32, u32)) -> Self {
        Self {
            in_scene_on_air: true,
            item_visible: true,
            is_preview_only: false,
            opacity: 1.0,
            rect: CanvasRect { x: 0.0, y: 0.0, w: canvas_size.0.max(1) as f64, h: canvas_size.1.max(1) as f64 },
            canvas_size,
        }
    }

    /// True iff this sponsor instance meets S2 (viewer can see at least half, >=50% opacity, on air, visible, non-preview).
    pub fn is_counted(&self) -> bool {
        if self.is_preview_only || !self.in_scene_on_air || !self.item_visible {
            return false;
        }
        if !self.opacity.is_finite() || self.opacity < 0.5 {
            return false;
        }
        if !(self.rect.x.is_finite() && self.rect.y.is_finite() && self.rect.w.is_finite() && self.rect.h.is_finite()) {
            return false;
        }
        let (cw, ch) = self.canvas_size;
        if cw == 0 || ch == 0 || self.rect.w <= 0.0 || self.rect.h <= 0.0 {
            return false;
        }
        let rx0 = self.rect.x;
        let ry0 = self.rect.y;
        let rx1 = self.rect.x + self.rect.w;
        let ry1 = self.rect.y + self.rect.h;
        let ix0 = rx0.max(0.0);
        let iy0 = ry0.max(0.0);
        let ix1 = rx1.min(f64::from(cw));
        let iy1 = ry1.min(f64::from(ch));
        let inter_w = (ix1 - ix0).max(0.0);
        let inter_h = (iy1 - iy0).max(0.0);
        let inter_area = inter_w * inter_h;
        let total_area = self.rect.w * self.rect.h;
        // Include tiny floating-point epsilon tolerance only for exact 0.5 boundaries? No, avoid inflating 49.99%; exact 0.5 floats in IEEE754 cleanly for halves.
        inter_area * 2.0 >= total_area
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Blockers {
    pub oops_active: bool,
    pub brb_active: bool,
    pub alert_on_screen: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TickInput {
    pub stream_live: bool,
    /// Explicitly true when recording without streaming outputs; S3 never counts recording alone.
    pub recording_only: bool,
    /// Explicit signal that Studio itself is stopped while an active showing was present.
    pub studio_stopped: bool,
    /// Explicit signal that Studio's active collection lost its sponsor overlay (e.g. collection switch).
    pub layer_missing_on_studio: bool,
    /// Platforms currently connected and sending output (e.g. `"twitch"`, `"youtube"`, `"kick"`).
    pub sending_platforms: BTreeSet<String>,
    /// Display names keyed by platform key (`"custom:<id>"` -> streamer's label).
    pub dest_names: BTreeMap<String, String>,
    /// Current per-platform viewer counts keyed identically to `sending_platforms`.
    pub viewers: BTreeMap<String, u64>,
    pub blockers: Blockers,
    pub visibility: Option<LayerVisibility>,
    /// Current wall clock timestamp (Unix ms) stored in reports/due projections (never subtracted for durations).
    pub wall_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingReason {
    Alert,
    Oops,
    Brb,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShowingView {
    pub id: String,
    pub since: i64,
    pub until: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueView {
    pub id: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SponsorsStateView {
    pub sponsors: Vec<SponsorConfig>,
    pub showing: Option<ShowingView>,
    pub waiting: Option<WaitingReason>,
    pub due: Option<DueView>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShowRefused {
    NotFound,
    NotReady(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub sponsor_id: String,
    pub sponsor_name: String,
    pub sponsor_label: String,
    pub sponsor_language: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub shown: u32,
    pub planned: u32,
    pub seconds: BTreeMap<String, u64>,
    pub dest_names: BTreeMap<String, String>,
    pub viewers: BTreeMap<String, PlatformViewerSample>,
}

#[derive(Debug, Clone, Default)]
pub struct TickActions {
    /// Target sponsor currently needing display on the Studio program layer (`None` = clear immediately).
    pub desired_layer: Option<SponsorConfig>,
    pub layer_changed: bool,
    pub showing_to_capture_screenshot: Option<String>,
    pub dirty_showings: Vec<ShowingCheckpoint>,
    pub dirty_sessions: Vec<SessionSnapshot>,
    pub state_changed: bool,
}

#[derive(Debug, Clone)]
struct ScheduleSlot {
    next_due_mono: u64,
    nominal_next_due_mono: u64,
}

#[derive(Debug, Clone)]
struct CountedSlice {
    start_mono: u64,
    end_mono: u64,
    showing_id: String,
    platforms: BTreeSet<String>,
    viewers: BTreeMap<String, u64>,
}

#[derive(Debug, Clone)]
struct ActiveShowing {
    showing_id: String,
    session_id: Option<String>,
    session_started_at_wall: i64,
    sponsor: SponsorConfig,
    since_mono: u64,
    ended_mono: u64,
    until_mono: u64,
    started_at_wall: i64,
    until_wall: i64,
    ended_at_wall: Option<i64>,
    finalized: bool,
    manual: bool,
    planned_s: u32,
    platform_ms: BTreeMap<String, u64>,
    viewers: BTreeMap<String, PlatformViewerSample>,
    counted_shown: bool,
    screenshot_requested: bool,
    screenshot_mono: Option<u64>,
    clear_screenshot: bool,
    layer_confirmed: bool,
    last_checkpoint_mono: u64,
    dirty: bool,
}

#[derive(Debug, Clone, Default)]
struct SessionSponsorAcc {
    sponsor_id: String,
    sponsor_name: String,
    sponsor_label: String,
    sponsor_language: String,
    finalized_shown: u32,
    planned: u32,
    persisted: bool,
    finalized_seconds: BTreeMap<String, u64>,
    finalized_viewers: BTreeMap<String, PlatformViewerSample>,
    dirty: bool,
}

impl SessionSponsorAcc {
    fn to_snapshot(&self, sess: &LiveSession, active: Option<&ActiveShowing>) -> SessionSnapshot {
        self.to_snapshot_fields(&sess.id, sess.started_at_wall, sess.ended_at_wall, &sess.dest_names, active)
    }

    fn to_snapshot_fields(
        &self,
        session_id: &str,
        started_at: i64,
        ended_at: Option<i64>,
        dest_names: &BTreeMap<String, String>,
        active: Option<&ActiveShowing>,
    ) -> SessionSnapshot {
        let mut shown = self.finalized_shown;
        let mut seconds = self.finalized_seconds.clone();
        let mut viewers = self.finalized_viewers.clone();

        if let Some(a) = active
            && a.session_id.as_deref() == Some(session_id)
            && a.sponsor.id == self.sponsor_id
        {
            let contrib = showing_contribution(a);
            shown = shown.saturating_add(contrib.shown);
            for (k, v) in contrib.seconds {
                *seconds.entry(k).or_insert(0) += v;
            }
            for (k, vs) in contrib.viewers {
                let dst = viewers.entry(k).or_default();
                dst.sum = dst.sum.saturating_add(vs.sum);
                dst.samples = dst.samples.saturating_add(vs.samples);
            }
        }
        seconds.retain(|_, s| *s > 0);
        viewers.retain(|k, v| v.samples > 0 && seconds.get(k).copied().unwrap_or(0) > 0);

        SessionSnapshot {
            session_id: session_id.to_string(),
            sponsor_id: self.sponsor_id.clone(),
            sponsor_name: self.sponsor_name.clone(),
            sponsor_label: self.sponsor_label.clone(),
            sponsor_language: self.sponsor_language.clone(),
            started_at,
            ended_at,
            shown,
            planned: self.planned,
            seconds,
            dest_names: dest_names.clone(),
            viewers,
        }
    }
}

#[derive(Debug, Clone)]
struct LiveSession {
    id: String,
    started_at_wall: i64,
    ended_at_wall: Option<i64>,
    dest_names: BTreeMap<String, String>,
    sponsors: BTreeMap<String, SessionSponsorAcc>,
}

/// Pure Sponsor Desk runtime core.
#[derive(Debug)]
pub struct SponsorTracker {
    initialized: bool,
    last_mono: u64,
    last_wall_ms: i64,
    stream_live: bool,
    last_blockers: Blockers,
    seq: u64,
    sponsors: Vec<SponsorConfig>,
    slots: BTreeMap<String, ScheduleSlot>,
    round_robin_cursor: usize,
    active_showing: Option<ActiveShowing>,
    session: Option<LiveSession>,
    /// Retained recent showings for Oops retroactive cuts before eviction.
    recent_showings: BTreeMap<String, ActiveShowing>,
    /// Recently closed sessions retained for Oops cuts during a delayed-tail drain.
    recent_closed_sessions: VecDeque<(u64, LiveSession)>,
    recent_slices: VecDeque<CountedSlice>,
    last_view_key: Option<SponsorsStateView>,
}

impl Default for SponsorTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SponsorTracker {
    pub fn new() -> Self {
        Self {
            initialized: false,
            last_mono: 0,
            last_wall_ms: 0,
            stream_live: false,
            last_blockers: Blockers::default(),
            seq: 0,
            sponsors: Vec::new(),
            slots: BTreeMap::new(),
            round_robin_cursor: 0,
            active_showing: None,
            session: None,
            recent_showings: BTreeMap::new(),
            recent_closed_sessions: VecDeque::new(),
            recent_slices: VecDeque::new(),
            last_view_key: None,
        }
    }

    pub fn sponsors(&self) -> &[SponsorConfig] {
        &self.sponsors
    }

    pub fn active_sponsor(&self) -> Option<&SponsorConfig> {
        self.active_showing.as_ref().map(|s| &s.sponsor)
    }

    pub fn has_open_session(&self) -> bool {
        self.session.is_some()
    }

    /// Closes an open session cleanly when the sponsor list is empty and the stream went offline.
    pub fn close_session_when_empty(&mut self, now_mono: u64, wall_ms: i64) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        self.stream_live = false;
        let mut actions = TickActions::default();
        if self.active_showing.is_some() {
            self.finalize_active(now_mono, wall_ms, &mut actions);
        }
        self.close_session(now_mono, wall_ms, &mut actions);
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    pub fn next_wake_mono(&self) -> Option<u64> {
        let mut wake: Option<u64> = None;
        let mut consider = |t: u64| {
            wake = Some(match wake {
                Some(w) => w.min(t),
                None => t,
            });
        };
        if let Some(a) = &self.active_showing {
            consider(a.until_mono);
            if !a.screenshot_requested && a.session_id.is_some() {
                consider(a.since_mono.saturating_add(SCREENSHOT_DELAY_MS));
            }
            if a.session_id.is_some() && a.dirty {
                consider(a.last_checkpoint_mono.saturating_add(CHECKPOINT_EVERY_MS));
            }
        } else if self.stream_live {
            for s in &self.sponsors {
                if s.is_scheduled()
                    && let Some(slot) = self.slots.get(&s.id)
                {
                    // Due but held back (an alert, Oops, Be Right Back): look again soon, because
                    // nothing tells the timer when Oops stops covering.
                    consider(if slot.next_due_mono > self.last_mono {
                        slot.next_due_mono
                    } else {
                        self.last_mono.saturating_add(HELD_BACK_RETRY_MS)
                    });
                }
            }
        }
        wake
    }

    pub fn sync_sponsors(&mut self, sponsors: Vec<SponsorConfig>, now_mono: u64, wall_ms: i64) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        self.sponsors = sponsors;
        self.reconcile_slots(now_mono);

        let mut actions = TickActions::default();
        if let Some(curr) = self.active_showing.as_ref() {
            let matching = self.sponsors.iter().find(|s| s.id == curr.sponsor.id).cloned();
            match matching {
                None => {
                    self.finalize_active(now_mono, wall_ms, &mut actions);
                }
                Some(updated) => {
                    let was = curr.sponsor.clone();
                    let need_hide = !updated.has_image || (!curr.manual && !updated.is_scheduled());
                    if need_hide {
                        self.finalize_active(now_mono, wall_ms, &mut actions);
                    } else if let Some(a) = self.active_showing.as_mut() {
                        a.sponsor = updated.clone();
                        if was != updated {
                            actions.desired_layer = Some(updated);
                            actions.layer_changed = true;
                        }
                    }
                }
            }
        }
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    pub fn request_show_now(
        &mut self,
        sponsor_id: &str,
        studio_running: bool,
        now_mono: u64,
        wall_ms: i64,
        blockers: Blockers,
    ) -> Result<TickActions, ShowRefused> {
        self.ensure_init(now_mono, wall_ms);
        let Some(sponsor) = self.sponsors.iter().find(|s| s.id == sponsor_id).cloned() else {
            return Err(ShowRefused::NotFound);
        };
        if !studio_running {
            return Err(ShowRefused::NotReady("Start Ferrocast Studio to show a sponsor layer."));
        }
        if !sponsor.has_image {
            return Err(ShowRefused::NotReady("Upload a sponsor picture first."));
        }
        if blockers.oops_active {
            return Err(ShowRefused::NotReady("Sponsors cannot be shown while Oops is covering the stream."));
        }
        if blockers.brb_active {
            return Err(ShowRefused::NotReady("Sponsors cannot be shown while Be Right Back is active."));
        }

        let mut actions = TickActions::default();
        if self.active_showing.is_some() {
            self.finalize_active(now_mono, wall_ms, &mut actions);
        }
        self.start_showing(sponsor, true, now_mono, wall_ms);
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        actions.desired_layer = self.active_showing.as_ref().map(|a| a.sponsor.clone());
        actions.layer_changed = true;
        if let Some(a) = &self.active_showing
            && let Some(ck) = a.to_checkpoint()
        {
            actions.dirty_showings.push(ck);
        }
        self.collect_dirty_sessions(&mut actions);
        actions.state_changed = self.refresh_view_changed();
        Ok(actions)
    }

    pub fn request_hide(&mut self, now_mono: u64, wall_ms: i64) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        let mut actions = TickActions::default();
        if self.active_showing.is_some() {
            self.finalize_active(now_mono, wall_ms, &mut actions);
        }
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        self.collect_dirty_sessions(&mut actions);
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    /// Marks the active layer uploaded on air and defers visible-time accounting past compose/upload latency (Finding 19).
    pub fn note_layer_applied(&mut self, applied_mono: u64, wall_ms: i64) {
        self.last_mono = self.last_mono.max(applied_mono);
        if let Some(a) = self.active_showing.as_mut()
            && !a.layer_confirmed
        {
            a.layer_confirmed = true;
            a.since_mono = applied_mono;
            a.ended_mono = applied_mono;
            a.last_checkpoint_mono = applied_mono;
            let show_ms = u64::from(a.sponsor.show_s).saturating_mul(1_000);
            a.until_mono = applied_mono.saturating_add(show_ms);
            // The dashboard counts down to the same moment.
            a.until_wall = wall_ms.saturating_add(i64::try_from(show_ms).unwrap_or(i64::MAX));
        }
        let _ = self.refresh_view_changed();
    }

    /// Clears or finalizes an active showing whose image load or layer upload failed (Finding 16).
    pub fn abort_unapplied_showing(&mut self, sponsor_id: &str, now_mono: u64, wall_ms: i64) -> TickActions {
        let mut actions = TickActions::default();
        let matches = self.active_showing.as_ref().is_some_and(|a| a.sponsor.id == sponsor_id);
        if !matches {
            return actions;
        }
        let unshown =
            self.active_showing.as_ref().is_some_and(|a| !a.counted_shown && a.platform_ms.values().all(|&ms| ms == 0));
        if unshown {
            if let Some(active) = self.active_showing.take() {
                if let Some(every_min) = active.sponsor.every_min.filter(|_| active.sponsor.is_scheduled())
                    && let Some(slot) = self.slots.get_mut(&active.sponsor.id)
                {
                    let interval_ms = u64::from(every_min).saturating_mul(60_000);
                    slot.next_due_mono = now_mono.saturating_add(30_000.min(interval_ms));
                }
                actions.desired_layer = None;
                actions.layer_changed = true;
            }
        } else {
            self.finalize_active(now_mono, wall_ms, &mut actions);
            self.collect_dirty_sessions(&mut actions);
        }
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    /// Handles stream start event queued via the serialized `op` queue.
    pub fn on_stream_started(
        &mut self,
        now_mono: u64,
        wall_ms: i64,
        dest_names: BTreeMap<String, String>,
    ) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        let mut actions = TickActions::default();
        if !self.stream_live {
            self.stream_live = true;
            self.open_session(wall_ms, now_mono, &dest_names, &mut actions);
        } else if let Some(sess) = self.session.as_mut() {
            merge_dest_names(&mut sess.dest_names, &dest_names);
        }
        self.collect_dirty_sessions(&mut actions);
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    /// Handles stream stop event queued via the serialized `op` queue (closes any showing & session cleanly).
    pub fn on_stream_stopped(&mut self, now_mono: u64, wall_ms: i64) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        let mut actions = TickActions::default();
        if self.stream_live || self.has_open_session() {
            self.stream_live = false;
            if self.active_showing.is_some() {
                self.finalize_active(now_mono, wall_ms, &mut actions);
            }
            self.close_session(now_mono, wall_ms, &mut actions);
        }
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    /// Deducts visible milliseconds and viewer samples cut by Oops (`S3`).
    pub fn apply_oops_cut(&mut self, now_mono: u64, wall_ms: i64, cut_ms: u64) -> TickActions {
        self.apply_oops_cut_at(now_mono, now_mono, wall_ms, cut_ms)
    }

    /// Deducts visible milliseconds and viewer samples cut by Oops over `[cut_end_mono - cut_ms, cut_end_mono]`.
    pub fn apply_oops_cut_at(&mut self, now_mono: u64, cut_end_mono: u64, wall_ms: i64, cut_ms: u64) -> TickActions {
        self.ensure_init(now_mono, wall_ms);
        let mut actions = TickActions::default();
        if self.active_showing.is_some() {
            // Oops immediately covers the program and hides any sponsor.
            self.finalize_active(now_mono, wall_ms, &mut actions);
        }
        self.last_mono = self.last_mono.max(now_mono);
        self.last_wall_ms = wall_ms;
        if cut_ms == 0 {
            self.last_blockers.oops_active = true;
            self.collect_dirty_sessions(&mut actions);
            actions.state_changed = self.refresh_view_changed();
            return actions;
        }
        let cut_end = cut_end_mono;
        let cut_start = cut_end_mono.saturating_sub(cut_ms);

        // Identify all showings whose timeline or screenshot overlaps `[cut_start, cut_end]`.
        let mut touched_showings: BTreeSet<String> = BTreeSet::new();
        for (id, sh) in &self.recent_showings {
            let overlaps_span = sh.since_mono < cut_end && sh.ended_mono > cut_start;
            let overlaps_shot = sh.screenshot_mono.is_some_and(|m| m >= cut_start && m <= cut_end);
            if overlaps_span || overlaps_shot {
                touched_showings.insert(id.clone());
            }
        }
        for slice in &self.recent_slices {
            if slice.start_mono.max(cut_start) < slice.end_mono.min(cut_end) {
                touched_showings.insert(slice.showing_id.clone());
            }
        }

        // Snapshot pre-cut showing contributions so session totals remain exact sums of showings.
        let old_contribs: BTreeMap<String, ShowingContribution> = touched_showings
            .iter()
            .filter_map(|id| {
                let sh = self.recent_showings.get(id)?;
                Some((id.clone(), (sh.session_id.clone(), sh.sponsor.id.clone(), showing_contribution(sh))))
            })
            .collect();

        let mut remaining = VecDeque::with_capacity(self.recent_slices.len());
        while let Some(slice) = self.recent_slices.pop_front() {
            let ov_start = slice.start_mono.max(cut_start);
            let ov_end = slice.end_mono.min(cut_end);
            if ov_start >= ov_end {
                remaining.push_back(slice);
                continue;
            }
            let ded_ms = ov_end - ov_start;

            // Subtract overlapped duration and viewer samples from showing record.
            if let Some(sh) = self.recent_showings.get_mut(&slice.showing_id) {
                deduct_acc(&mut sh.platform_ms, &mut sh.viewers, &slice.platforms, &slice.viewers, ded_ms);
                sh.dirty = true;
            }

            // Keep left and/or right uncut remainders so a second Oops never double-subtracts.
            if slice.start_mono < ov_start {
                let mut left = slice.clone();
                left.end_mono = ov_start;
                remaining.push_back(left);
            }
            if ov_end < slice.end_mono {
                let mut right = slice;
                right.start_mono = ov_end;
                remaining.push_back(right);
            }
        }
        self.recent_slices = remaining;

        for id in touched_showings {
            let Some(sh) = self.recent_showings.get_mut(&id) else {
                continue;
            };
            // Privacy (Finding 1): EVERY overlapping showing loses its program screenshot, even when seconds remain!
            sh.clear_screenshot = true;
            sh.counted_shown = sh.platform_ms.values().any(|&ms| ms >= 1_000);
            let new_c = showing_contribution(sh);
            if let Some(ck) = sh.to_checkpoint() {
                actions.dirty_showings.retain(|existing| existing.id != ck.id);
                actions.dirty_showings.push(ck);
                sh.dirty = false;
            }
            if let Some((Some(sess_id), sponsor_id, old_c)) = old_contribs.get(&id)
                && let Some(sess) = self.session_by_id_mut(sess_id)
                && let Some(acc) = sess.sponsors.get_mut(sponsor_id)
            {
                apply_showing_delta(acc, old_c, &new_c);
                acc.dirty = true;
            }
        }
        self.collect_dirty_sessions(&mut actions);
        self.last_blockers.oops_active = true;
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    fn session_by_id_mut(&mut self, session_id: &str) -> Option<&mut LiveSession> {
        if let Some(sess) = self.session.as_mut()
            && sess.id == session_id
        {
            return Some(sess);
        }
        self.recent_closed_sessions.iter_mut().rev().find(|(_, s)| s.id == session_id).map(|(_, s)| s)
    }

    pub fn tick(&mut self, now_mono: u64, input: TickInput) -> TickActions {
        let mut actions = TickActions::default();
        if !self.initialized {
            self.ensure_init(now_mono, input.wall_ms);
        }
        let prev_mono = self.last_mono;
        let dt_ms = now_mono.saturating_sub(prev_mono);
        self.last_mono = now_mono;
        self.last_wall_ms = input.wall_ms;
        self.last_blockers = input.blockers;

        // 1. Account elapsed [prev_mono, now_mono] on active showing BEFORE state transitions.
        if let Some(active) = self.active_showing.as_mut() {
            active.ended_mono = active.ended_mono.max(now_mono);
        }
        if self.active_showing.is_some()
            && dt_ms > 0
            && !input.blockers.oops_active
            && !input.blockers.brb_active
            && !input.recording_only
            && !input.sending_platforms.is_empty()
            && input.visibility.is_some_and(|v| v.is_counted())
        {
            self.record_counted_interval(prev_mono, now_mono, &input.sending_platforms, &input.viewers);
        }

        // 2. Prune stale Oops slice, showing, and closed session history older than OOPS_WINDOW_MS.
        let horizon = now_mono.saturating_sub(OOPS_WINDOW_MS);
        while let Some(front) = self.recent_slices.front() {
            if front.end_mono <= horizon {
                self.recent_slices.pop_front();
            } else {
                break;
            }
        }
        self.recent_showings
            .retain(|id, sh| sh.ended_mono > horizon || self.recent_slices.iter().any(|s| s.showing_id == *id));
        while let Some((closed_at, _)) = self.recent_closed_sessions.front() {
            if *closed_at <= horizon {
                self.recent_closed_sessions.pop_front();
            } else {
                break;
            }
        }

        // 3. Stream live/offline transitions.
        if input.stream_live && !self.stream_live {
            self.stream_live = true;
            self.open_session(input.wall_ms, now_mono, &input.dest_names, &mut actions);
        } else if !input.stream_live && self.stream_live {
            self.stream_live = false;
            if self.active_showing.is_some() {
                self.finalize_active(now_mono, input.wall_ms, &mut actions);
            }
            self.close_session(now_mono, input.wall_ms, &mut actions);
        } else if let Some(sess) = self.session.as_mut() {
            merge_dest_names(&mut sess.dest_names, &input.dest_names);
        }
        if input.studio_stopped && self.active_showing.is_some() {
            self.finalize_active(now_mono, input.wall_ms, &mut actions);
        }

        // 4. Oops or BRB immediately hides active sponsor (S2, S5).
        if (input.blockers.oops_active || input.blockers.brb_active) && self.active_showing.is_some() {
            self.finalize_active(now_mono, input.wall_ms, &mut actions);
        }

        // 5. Complete active showing if its timer expired.
        if let Some(active) = self.active_showing.as_ref()
            && now_mono >= active.until_mono
        {
            self.finalize_active(now_mono, input.wall_ms, &mut actions);
        }

        // 6. Crash-safe showing & session checkpoint every CHECKPOINT_EVERY_MS (S7), plus missing-layer re-apply.
        let mut mark_sess_dirty: Option<(String, String)> = None;
        if let Some(active) = self.active_showing.as_mut() {
            if input.layer_missing_on_studio && !input.blockers.oops_active && !input.blockers.brb_active {
                actions.desired_layer = Some(active.sponsor.clone());
                actions.layer_changed = true;
            }
            if !active.screenshot_requested
                && active.session_id.is_some()
                && now_mono >= active.since_mono.saturating_add(SCREENSHOT_DELAY_MS)
            {
                active.screenshot_requested = true;
                active.screenshot_mono = Some(now_mono);
                actions.showing_to_capture_screenshot = Some(active.showing_id.clone());
            }
            if active.session_id.is_some()
                && active.dirty
                && now_mono >= active.last_checkpoint_mono.saturating_add(CHECKPOINT_EVERY_MS)
            {
                active.last_checkpoint_mono = now_mono;
                active.dirty = false;
                if let Some(ck) = active.to_checkpoint() {
                    actions.dirty_showings.push(ck);
                }
                if let Some(sid) = active.session_id.clone() {
                    mark_sess_dirty = Some((sid, active.sponsor.id.clone()));
                }
            }
        }
        if let Some((sid, sp_id)) = mark_sess_dirty
            && let Some(sess) = self.session.as_mut()
            && sess.id == sid
            && let Some(acc) = sess.sponsors.get_mut(&sp_id)
        {
            acc.dirty = true;
        }

        // 7. Advance nominal planned counts & start next due scheduled sponsor (S5).
        if self.stream_live {
            self.advance_planned_schedule(now_mono);
            let blocked = input.blockers.oops_active || input.blockers.brb_active || input.blockers.alert_on_screen;
            if self.active_showing.is_none()
                && !blocked
                && let Some(next_sponsor) = self.pick_next_due_sponsor(now_mono)
            {
                self.start_showing(next_sponsor, false, now_mono, input.wall_ms);
                actions.desired_layer = self.active_showing.as_ref().map(|a| a.sponsor.clone());
                actions.layer_changed = true;
                if let Some(a) = &self.active_showing
                    && let Some(ck) = a.to_checkpoint()
                {
                    actions.dirty_showings.push(ck);
                }
            }
        }

        self.collect_dirty_sessions(&mut actions);
        actions.state_changed = self.refresh_view_changed();
        actions
    }

    pub fn view(&self) -> SponsorsStateView {
        let showing = self.active_showing.as_ref().map(|a| ShowingView {
            id: a.sponsor.id.clone(),
            since: a.started_at_wall,
            until: a.until_wall,
        });
        let scheduled: Vec<&SponsorConfig> = self.sponsors.iter().filter(|s| s.is_scheduled()).collect();
        let next_due = if self.stream_live { self.next_due_candidate(self.last_mono) } else { None };

        let waiting = if showing.is_some() || scheduled.is_empty() {
            None
        } else if !self.stream_live {
            Some(WaitingReason::Offline)
        } else if next_due.as_ref().is_some_and(|(_, due_mono)| self.last_mono >= *due_mono) {
            if self.last_blockers.oops_active {
                Some(WaitingReason::Oops)
            } else if self.last_blockers.brb_active {
                Some(WaitingReason::Brb)
            } else if self.last_blockers.alert_on_screen {
                Some(WaitingReason::Alert)
            } else {
                None
            }
        } else {
            None
        };

        let due = next_due.map(|(id, due_mono)| {
            let delta = i64::try_from(due_mono.saturating_sub(self.last_mono)).unwrap_or(i64::MAX);
            DueView { id, at: self.last_wall_ms.saturating_add(delta) }
        });

        SponsorsStateView { sponsors: self.sponsors.clone(), showing, waiting, due }
    }

    /// Snapshots current open session reports (if live) for flushing to disk.
    pub fn current_session_snapshots(&self) -> Vec<SessionSnapshot> {
        let Some(sess) = &self.session else {
            return Vec::new();
        };
        let active = self.active_showing.as_ref();
        sess.sponsors
            .values()
            .filter_map(|a| {
                let snap = a.to_snapshot(sess, active);
                (snap.shown > 0 || snap.planned > 0).then_some(snap)
            })
            .collect()
    }

    fn ensure_init(&mut self, now_mono: u64, wall_ms: i64) {
        if !self.initialized {
            self.initialized = true;
            self.last_mono = now_mono;
            self.last_wall_ms = wall_ms;
        }
    }

    fn next_id(&mut self, prefix: &str, wall_ms: i64) -> String {
        self.seq = self.seq.saturating_add(1);
        format!("{prefix}-{wall_ms}-{}", self.seq)
    }

    fn reconcile_slots(&mut self, now_mono: u64) {
        let active_ids: BTreeSet<String> =
            self.sponsors.iter().filter(|s| s.is_scheduled()).map(|s| s.id.clone()).collect();
        self.slots.retain(|id, _| active_ids.contains(id));

        for s in &self.sponsors {
            let Some(every_min) = s.every_min.filter(|_| s.is_scheduled()) else {
                continue;
            };
            let interval_ms = u64::from(every_min).saturating_mul(60_000);
            self.slots.entry(s.id.clone()).or_insert_with(|| ScheduleSlot {
                next_due_mono: now_mono.saturating_add(interval_ms),
                nominal_next_due_mono: now_mono.saturating_add(interval_ms),
            });
            // Keep existing slot cadence unless interval shrunk below remaining Wait? Respect changed interval on next reset; if user shortened interval, clamp max wait to new interval.
            if let Some(slot) = self.slots.get_mut(&s.id) {
                let max_due = now_mono.saturating_add(interval_ms);
                if slot.next_due_mono > max_due {
                    slot.next_due_mono = max_due;
                }
                if slot.nominal_next_due_mono > max_due {
                    slot.nominal_next_due_mono = max_due;
                }
            }
        }
    }

    fn open_session(
        &mut self,
        wall_ms: i64,
        now_mono: u64,
        dest_names: &BTreeMap<String, String>,
        actions: &mut TickActions,
    ) {
        let id = self.next_id("sess", wall_ms);
        let mut sponsors_acc = BTreeMap::new();
        for s in &self.sponsors {
            if let Some(every_min) = s.every_min.filter(|_| s.is_scheduled()) {
                let interval_ms = u64::from(every_min).saturating_mul(60_000);
                self.slots.insert(
                    s.id.clone(),
                    ScheduleSlot {
                        next_due_mono: now_mono.saturating_add(interval_ms),
                        nominal_next_due_mono: now_mono.saturating_add(interval_ms),
                    },
                );
            }
            let acc = SessionSponsorAcc {
                sponsor_id: s.id.clone(),
                sponsor_name: s.name.clone(),
                sponsor_label: s.label.as_str().to_string(),
                sponsor_language: s.language.as_str().to_string(),
                ..Default::default()
            };
            sponsors_acc.insert(s.id.clone(), acc);
        }
        let mut sess = LiveSession {
            id: id.clone(),
            started_at_wall: wall_ms,
            ended_at_wall: None,
            dest_names: dest_names.clone(),
            sponsors: sponsors_acc,
        };
        // Finding 3: if a manual showing started pre-live while outputs were still connecting,
        // attach it cleanly to this new live session and emit an initial DB checkpoint.
        if let Some(active) = self.active_showing.as_mut()
            && active.session_id.is_none()
        {
            let _ = ensure_session_entry(&mut sess, &active.sponsor);
            active.session_id = Some(id);
            active.session_started_at_wall = wall_ms;
            active.since_mono = now_mono;
            active.ended_mono = now_mono;
            active.until_mono = active.until_mono.max(now_mono);
            active.started_at_wall = wall_ms;
            active.last_checkpoint_mono = now_mono;
            active.platform_ms.clear();
            active.viewers.clear();
            active.counted_shown = false;
            active.screenshot_requested = false;
            active.screenshot_mono = None;
            active.clear_screenshot = false;
            active.dirty = true;
            if let Some(ck) = active.to_checkpoint() {
                actions.dirty_showings.push(ck);
            }
        }
        self.session = Some(sess);
    }

    fn close_session(&mut self, now_mono: u64, wall_ms: i64, actions: &mut TickActions) {
        if let Some(mut sess) = self.session.take() {
            sess.ended_at_wall = Some(wall_ms);
            for acc in sess.sponsors.values_mut() {
                let snap =
                    acc.to_snapshot_fields(&sess.id, sess.started_at_wall, sess.ended_at_wall, &sess.dest_names, None);
                if snap.shown > 0 || snap.planned > 0 || acc.persisted {
                    acc.persisted = true;
                    acc.dirty = false;
                    actions.dirty_sessions.push(snap);
                }
            }
            self.recent_closed_sessions.push_back((now_mono, sess));
        }
        self.slots.clear();
    }

    fn record_counted_interval(
        &mut self,
        start_mono: u64,
        end_mono: u64,
        sending: &BTreeSet<String>,
        viewers: &BTreeMap<String, u64>,
    ) {
        let Some(active) = self.active_showing.as_mut() else {
            return;
        };
        let dt_ms = end_mono.saturating_sub(start_mono);
        if dt_ms == 0 || sending.is_empty() {
            return;
        }
        let mut slice_viewers = BTreeMap::new();
        for plat in sending {
            *active.platform_ms.entry(plat.clone()).or_insert(0) += dt_ms;
            if let Some(&v) = viewers.get(plat) {
                slice_viewers.insert(plat.clone(), v);
                let vs = active.viewers.entry(plat.clone()).or_default();
                vs.sum = vs.sum.saturating_add(v.saturating_mul(dt_ms));
                vs.samples = vs.samples.saturating_add(dt_ms);
            }
        }
        active.counted_shown = active.platform_ms.values().any(|&ms| ms >= 1_000);
        active.dirty = true;

        let Some(sess_id) = active.session_id.clone() else {
            return;
        };
        let sponsor = active.sponsor.clone();
        let showing_id = active.showing_id.clone();

        if let Some(sess) = self.session.as_mut()
            && sess.id == sess_id
        {
            let _ = ensure_session_entry(sess, &sponsor);
        }

        self.recent_slices.push_back(CountedSlice {
            start_mono,
            end_mono,
            showing_id,
            platforms: sending.clone(),
            viewers: slice_viewers,
        });
    }

    fn start_showing(&mut self, sponsor: SponsorConfig, manual: bool, now_mono: u64, wall_ms: i64) {
        let dur_ms = u64::from(sponsor.show_s).saturating_mul(1_000);
        let until_mono = now_mono.saturating_add(dur_ms);
        let until_wall = wall_ms.saturating_add(i64::try_from(dur_ms).unwrap_or(i64::MAX));
        let showing_id = self.next_id("show", wall_ms);
        let session_id = self.session.as_ref().map(|s| s.id.clone());
        let session_started_at_wall = self.session.as_ref().map_or(wall_ms, |s| s.started_at_wall);
        let planned_s = sponsor.show_s;
        if let Some(sess_id) = &session_id {
            self.ensure_session_sponsor(&sponsor);
            let _ = sess_id;
        }
        self.active_showing = Some(ActiveShowing {
            showing_id,
            session_id,
            session_started_at_wall,
            sponsor,
            since_mono: now_mono,
            ended_mono: now_mono,
            until_mono,
            started_at_wall: wall_ms,
            until_wall,
            ended_at_wall: None,
            finalized: false,
            manual,
            planned_s,
            platform_ms: BTreeMap::new(),
            viewers: BTreeMap::new(),
            counted_shown: false,
            screenshot_requested: false,
            screenshot_mono: None,
            clear_screenshot: false,
            layer_confirmed: false,
            last_checkpoint_mono: now_mono,
            dirty: true,
        });
    }

    fn finalize_active(&mut self, now_mono: u64, wall_ms: i64, actions: &mut TickActions) {
        let Some(mut active) = self.active_showing.take() else {
            return;
        };
        actions.desired_layer = None;
        actions.layer_changed = true;

        if let Some(every_min) = active.sponsor.every_min.filter(|_| active.sponsor.is_scheduled())
            && let Some(slot) = self.slots.get_mut(&active.sponsor.id)
        {
            // Finding 5: scheduled cadence is start-to-start (`since_mono + every_min`), never `now_mono + every_min`.
            let interval_ms = u64::from(every_min).saturating_mul(60_000);
            let base = if active.manual { now_mono } else { active.since_mono };
            slot.next_due_mono = base.saturating_add(interval_ms).max(now_mono);
        }

        if let Some(pos) = self.sponsors.iter().position(|s| s.id == active.sponsor.id)
            && !active.manual
            && !self.sponsors.is_empty()
        {
            self.round_robin_cursor = (pos + 1) % self.sponsors.len();
        }

        active.ended_mono = now_mono.max(active.since_mono);
        active.until_mono = now_mono;
        active.until_wall = wall_ms;
        active.ended_at_wall = Some(wall_ms);
        active.finalized = true;
        active.counted_shown = active.platform_ms.values().any(|&ms| ms >= 1_000);
        active.dirty = false;

        if let Some(sess_id) = active.session_id.clone() {
            let contrib = showing_contribution(&active);
            if let Some(sess) = self.session_by_id_mut(&sess_id) {
                let acc = ensure_session_entry(sess, &active.sponsor);
                apply_showing_delta(acc, &ShowingContrib::default(), &contrib);
                acc.dirty = true;
            }
            if let Some(ck) = active.to_checkpoint() {
                actions.dirty_showings.push(ck);
            }
            if active.counted_shown || active.screenshot_requested || !active.platform_ms.is_empty() {
                self.recent_showings.insert(active.showing_id.clone(), active);
            }
        }
    }

    fn ensure_session_sponsor(&mut self, s: &SponsorConfig) {
        if let Some(sess) = self.session.as_mut() {
            let _ = ensure_session_entry(sess, s);
        }
    }

    fn advance_planned_schedule(&mut self, now_mono: u64) {
        for idx in 0..self.sponsors.len() {
            let s = &self.sponsors[idx];
            let Some(every_min) = s.every_min.filter(|_| s.is_scheduled()) else {
                continue;
            };
            let sponsor_id = s.id.clone();
            let interval_ms = u64::from(every_min).saturating_mul(60_000);
            let mut ticks = 0u32;
            if let Some(slot) = self.slots.get_mut(&sponsor_id) {
                while slot.nominal_next_due_mono <= now_mono {
                    ticks = ticks.saturating_add(1);
                    slot.nominal_next_due_mono = slot.nominal_next_due_mono.saturating_add(interval_ms);
                }
            }
            if ticks > 0 {
                let s_owned = s.clone();
                if let Some(sess) = self.session.as_mut() {
                    let acc = ensure_session_entry(sess, &s_owned);
                    acc.planned = acc.planned.saturating_add(ticks);
                    acc.dirty = true;
                }
            }
        }
    }

    fn pick_next_due_sponsor(&self, now_mono: u64) -> Option<SponsorConfig> {
        let len = self.sponsors.len();
        if len == 0 {
            return None;
        }
        let start = self.round_robin_cursor % len;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let s = &self.sponsors[idx];
            if s.is_scheduled()
                && let Some(slot) = self.slots.get(&s.id)
                && slot.next_due_mono <= now_mono
            {
                return Some(s.clone());
            }
        }
        None
    }

    fn next_due_candidate(&self, now_mono: u64) -> Option<(String, u64)> {
        let len = self.sponsors.len();
        if len == 0 {
            return None;
        }
        let start = self.round_robin_cursor % len;
        let mut best: Option<(String, u64)> = None;
        for offset in 0..len {
            let idx = (start + offset) % len;
            let s = &self.sponsors[idx];
            if !s.is_scheduled() {
                continue;
            }
            if self.active_showing.as_ref().is_some_and(|a| a.sponsor.id == s.id) {
                continue;
            }
            if let Some(slot) = self.slots.get(&s.id) {
                if slot.next_due_mono <= now_mono {
                    return Some((s.id.clone(), slot.next_due_mono));
                }
                match &best {
                    None => best = Some((s.id.clone(), slot.next_due_mono)),
                    Some((_, b_due)) if slot.next_due_mono < *b_due => {
                        best = Some((s.id.clone(), slot.next_due_mono));
                    }
                    _ => {}
                }
            }
        }
        best
    }

    fn collect_dirty_sessions(&mut self, actions: &mut TickActions) {
        let active = self.active_showing.as_ref();
        if let Some(sess) = self.session.as_mut() {
            collect_dirty_from_session(sess, active, actions);
        }
        for (_, sess) in &mut self.recent_closed_sessions {
            collect_dirty_from_session(sess, None, actions);
        }
    }

    fn refresh_view_changed(&mut self) -> bool {
        let v = self.view();
        if self.last_view_key.as_ref() == Some(&v) {
            false
        } else {
            self.last_view_key = Some(v);
            true
        }
    }
}

#[derive(Default)]
struct ShowingContrib {
    shown: u32,
    seconds: BTreeMap<String, u64>,
    viewers: BTreeMap<String, PlatformViewerSample>,
}

type ShowingContribution = (Option<String>, String, ShowingContrib);

fn showing_contribution(sh: &ActiveShowing) -> ShowingContrib {
    let seconds: BTreeMap<String, u64> = sh
        .platform_ms
        .iter()
        .filter_map(|(k, &ms)| {
            let s = ms / 1000;
            (s > 0).then(|| (k.clone(), s))
        })
        .collect();
    let shown = if sh.platform_ms.values().any(|&ms| ms >= 1_000) { 1 } else { 0 };
    let viewers: BTreeMap<String, PlatformViewerSample> = sh
        .viewers
        .iter()
        .filter(|(k, vs)| vs.samples > 0 && seconds.get(*k).copied().unwrap_or(0) > 0)
        .map(|(k, vs)| (k.clone(), vs.clone()))
        .collect();
    ShowingContrib { shown, seconds, viewers }
}

fn apply_showing_delta(acc: &mut SessionSponsorAcc, old: &ShowingContrib, new: &ShowingContrib) {
    acc.finalized_shown = acc.finalized_shown.saturating_sub(old.shown).saturating_add(new.shown);
    for (k, &s) in &old.seconds {
        if let Some(cur) = acc.finalized_seconds.get_mut(k) {
            *cur = cur.saturating_sub(s);
            if *cur == 0 {
                acc.finalized_seconds.remove(k);
            }
        }
    }
    for (k, &s) in &new.seconds {
        if s > 0 {
            *acc.finalized_seconds.entry(k.clone()).or_insert(0) += s;
        }
    }
    for (k, ov) in &old.viewers {
        if let Some(cur) = acc.finalized_viewers.get_mut(k) {
            cur.sum = cur.sum.saturating_sub(ov.sum);
            cur.samples = cur.samples.saturating_sub(ov.samples);
            if cur.samples == 0 {
                acc.finalized_viewers.remove(k);
            }
        }
    }
    for (k, nv) in &new.viewers {
        if nv.samples > 0 {
            let cur = acc.finalized_viewers.entry(k.clone()).or_default();
            cur.sum = cur.sum.saturating_add(nv.sum);
            cur.samples = cur.samples.saturating_add(nv.samples);
        }
    }
    acc.finalized_viewers.retain(|k, v| v.samples > 0 && acc.finalized_seconds.get(k).copied().unwrap_or(0) > 0);
}

fn merge_dest_names(dst: &mut BTreeMap<String, String>, src: &BTreeMap<String, String>) {
    for (k, v) in src {
        if !v.trim().is_empty() {
            dst.insert(k.clone(), v.clone());
        }
    }
}

fn deduct_acc(
    platform_ms: &mut BTreeMap<String, u64>,
    viewers: &mut BTreeMap<String, PlatformViewerSample>,
    platforms: &BTreeSet<String>,
    slice_viewers: &BTreeMap<String, u64>,
    ded_ms: u64,
) {
    for plat in platforms {
        let next = platform_ms.get(plat).copied().unwrap_or(0).saturating_sub(ded_ms);
        if next == 0 {
            platform_ms.remove(plat);
        } else {
            platform_ms.insert(plat.clone(), next);
        }
        if let Some(&v) = slice_viewers.get(plat)
            && let Some(vs) = viewers.get_mut(plat)
        {
            vs.sum = vs.sum.saturating_sub(v.saturating_mul(ded_ms));
            vs.samples = vs.samples.saturating_sub(ded_ms);
            if vs.samples == 0 || next == 0 {
                viewers.remove(plat);
            }
        }
    }
}

fn collect_dirty_from_session(sess: &mut LiveSession, active: Option<&ActiveShowing>, actions: &mut TickActions) {
    let mut keys: Vec<String> = sess.sponsors.keys().cloned().collect();
    for k in keys.drain(..) {
        let dirty = sess.sponsors.get(&k).is_some_and(|a| a.dirty);
        if !dirty {
            continue;
        }
        let snap = sess.sponsors[&k].to_snapshot(sess, active);
        let should_write = snap.shown > 0 || snap.planned > 0 || sess.sponsors[&k].persisted;
        if let Some(acc) = sess.sponsors.get_mut(&k) {
            acc.dirty = false;
            if should_write {
                acc.persisted = true;
                actions.dirty_sessions.push(snap);
            }
        }
    }
}

fn ensure_session_entry<'a>(sess: &'a mut LiveSession, s: &SponsorConfig) -> &'a mut SessionSponsorAcc {
    let entry = sess.sponsors.entry(s.id.clone()).or_insert_with(|| SessionSponsorAcc {
        sponsor_id: s.id.clone(),
        sponsor_name: s.name.clone(),
        sponsor_label: s.label.as_str().to_string(),
        sponsor_language: s.language.as_str().to_string(),
        ..Default::default()
    });
    entry.sponsor_name = s.name.clone();
    entry.sponsor_label = s.label.as_str().to_string();
    entry.sponsor_language = s.language.as_str().to_string();
    entry
}

impl ActiveShowing {
    fn to_checkpoint(&self) -> Option<ShowingCheckpoint> {
        let sess_id = self.session_id.as_ref()?;
        let seconds: BTreeMap<String, u64> = self
            .platform_ms
            .iter()
            .filter_map(|(k, ms)| {
                let s = ms / 1000;
                (s > 0).then(|| (k.clone(), s))
            })
            .collect();
        let viewers: BTreeMap<String, PlatformViewerSample> = self
            .viewers
            .iter()
            .filter(|(k, vs)| vs.samples > 0 && seconds.get(*k).copied().unwrap_or(0) > 0)
            .map(|(k, vs)| (k.clone(), vs.clone()))
            .collect();
        Some(ShowingCheckpoint {
            id: self.showing_id.clone(),
            session_id: sess_id.clone(),
            session_started_at: self.session_started_at_wall,
            sponsor_id: self.sponsor.id.clone(),
            sponsor_name: self.sponsor.name.clone(),
            sponsor_label: self.sponsor.label.as_str().to_string(),
            sponsor_language: self.sponsor.language.as_str().to_string(),
            started_at: self.started_at_wall,
            ended_at: self.ended_at_wall,
            manual: self.manual,
            planned_s: self.planned_s,
            seconds,
            viewers,
            finalized: self.finalized,
            clear_screenshot: self.clear_screenshot,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_sponsor(id: &str, every_min: Option<u32>, show_s: u32) -> SponsorConfig {
        SponsorConfig {
            id: id.into(),
            sort_order: 0,
            name: format!("Brand {id}"),
            label: SponsorLabel::Ad,
            language: SponsorLang::En,
            position: SponsorPosition::TopRight,
            size: SponsorSize::Medium,
            place: None,
            every_min,
            show_s,
            enabled: true,
            has_image: true,
            image_version: 1,
        }
    }

    fn plats(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn viewer_map(items: &[(&str, u64)]) -> BTreeMap<String, u64> {
        items.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
    }

    #[test]
    fn s2_visibility_gates_canvas_fraction_opacity_on_air_visible_and_preview() {
        let base = LayerVisibility {
            in_scene_on_air: true,
            item_visible: true,
            is_preview_only: false,
            opacity: 1.0,
            rect: CanvasRect { x: 0.0, y: 0.0, w: 200.0, h: 100.0 },
            canvas_size: (1920, 1080),
        };
        assert!(base.is_counted());

        // Exact 50% opacity counts; 49% does not.
        assert!(LayerVisibility { opacity: 0.5, ..base }.is_counted());
        assert!(!LayerVisibility { opacity: 0.49, ..base }.is_counted());

        // Exactly half inside canvas counts (x = -100 of 200 wide -> 100px inside = 50%); -101px does not.
        assert!(LayerVisibility { rect: CanvasRect { x: -100.0, y: 0.0, w: 200.0, h: 100.0 }, ..base }.is_counted());
        assert!(!LayerVisibility { rect: CanvasRect { x: -101.0, y: 0.0, w: 200.0, h: 100.0 }, ..base }.is_counted());

        // Scene not on air, item hidden, or preview-only never count.
        assert!(!LayerVisibility { in_scene_on_air: false, ..base }.is_counted());
        assert!(!LayerVisibility { item_visible: false, ..base }.is_counted());
        assert!(!LayerVisibility { is_preview_only: true, ..base }.is_counted());
    }

    #[test]
    fn the_shown_end_moves_with_the_time_the_picture_took_to_appear() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 15)], 0, 1_000_000);
        tr.request_show_now("a", true, 0, 1_000_000, Blockers::default()).unwrap();
        assert_eq!(tr.view().showing.unwrap().until, 1_015_000);
        tr.note_layer_applied(2_000, 1_002_000);
        assert_eq!(tr.view().showing.unwrap().until, 1_017_000);
    }

    #[test]
    fn a_sponsor_held_back_by_oops_is_looked_at_again_soon_not_when_the_next_one_is_due() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("soon", Some(5), 10), mk_sponsor("later", Some(60), 10)], 0, 0);
        let live = |oops_active| TickInput {
            stream_live: true,
            sending_platforms: plats(&["twitch"]),
            visibility: Some(LayerVisibility::full_program((1920, 1080))),
            blockers: Blockers { oops_active, ..Default::default() },
            ..Default::default()
        };
        tr.tick(0, live(false));
        tr.tick(300_000, live(true));
        assert_eq!(tr.view().waiting, Some(WaitingReason::Oops));
        // Nothing tells the timer that the cover went away: it has to look by itself.
        let wake = tr.next_wake_mono().unwrap();
        assert!((300_001..=305_000).contains(&wake), "looks again within 5 s, not at {wake}");
        tr.tick(wake, live(false));
        assert_eq!(tr.active_sponsor().map(|s| s.id.as_str()), Some("soon"));
    }

    #[test]
    fn s3_counts_per_connected_sending_platform_and_ignores_recording_only() {
        let mut tr = SponsorTracker::new();
        let a = mk_sponsor("a", Some(10), 20);
        tr.sync_sponsors(vec![a], 0, 1_000_000);

        // Start stream live with Twitch & YouTube sending.
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 1_001_000,
                ..Default::default()
            },
        );
        // Trigger manual show.
        tr.request_show_now("a", true, 1_000, 1_001_000, Blockers::default()).unwrap();
        // 10s with both Twitch and YouTube sending.
        tr.tick(
            11_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 1_011_000,
                ..Default::default()
            },
        );
        // Twitch drops for the remaining 10s, while YouTube stays connected.
        tr.tick(
            21_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["youtube"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 1_021_000,
                ..Default::default()
            },
        );

        let snap = tr.current_session_snapshots();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].seconds.get("twitch").copied(), Some(10));
        assert_eq!(snap[0].seconds.get("youtube").copied(), Some(20));

        // Recording alone counts nothing even when manually shown on Studio.
        let mut tr_rec = SponsorTracker::new();
        tr_rec.sync_sponsors(vec![mk_sponsor("r", None, 15)], 0, 1_000);
        tr_rec.request_show_now("r", true, 1_000, 2_000, Blockers::default()).unwrap();
        tr_rec.tick(
            16_000,
            TickInput {
                stream_live: false,
                recording_only: true,
                sending_platforms: BTreeSet::new(),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 17_000,
                ..Default::default()
            },
        );
        assert!(tr_rec.current_session_snapshots().is_empty());
    }

    #[test]
    fn s3_oops_cut_removes_overlapping_seconds_and_hides_immediately() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", Some(10), 20)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        // Show for 20s from 10s..30s.
        tr.request_show_now("a", true, 10_000, 11_000, Blockers::default()).unwrap();
        tr.tick(
            30_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                viewers: viewer_map(&[("twitch", 150)]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 31_000,
                ..Default::default()
            },
        );
        assert_eq!(tr.current_session_snapshots()[0].seconds.get("twitch").copied(), Some(20));

        // 5s later (at t=35s), Oops cuts 15s (cuts [20s..35s], overlapping [20s..30s] = 10s!).
        let oops_act = tr.apply_oops_cut(35_000, 36_000, 15_000);
        assert!(oops_act.desired_layer.is_none());
        let snaps = tr.current_session_snapshots();
        assert_eq!(snaps[0].seconds.get("twitch").copied(), Some(10));

        // Overlapping a second Oops of 30s at 35s only cuts the remaining 10s, never underflows!
        let _ = tr.apply_oops_cut(35_000, 36_000, 30_000);
        let snaps2 = tr.current_session_snapshots();
        assert!(snaps2.is_empty(), "fully cut showing resets shown back to 0: {snaps2:?}");
    }

    #[test]
    fn s4_viewers_average_only_inside_visible_showings_per_platform() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 20)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                // Huge peak OUTSIDE showing: must be ignored!
                viewers: viewer_map(&[("twitch", 9_999), ("youtube", 5_000)]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        // Outside showing for 60s.
        tr.tick(
            61_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                viewers: viewer_map(&[("twitch", 9_999), ("youtube", 5_000)]),
                wall_ms: 62_000,
                ..Default::default()
            },
        );
        // Inside showing: first 10s at 100/40, next 10s at 200/80 -> avg twitch 150, youtube 60!
        tr.request_show_now("a", true, 61_000, 62_000, Blockers::default()).unwrap();
        tr.tick(
            71_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                viewers: viewer_map(&[("twitch", 100), ("youtube", 40)]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 72_000,
                ..Default::default()
            },
        );
        tr.tick(
            81_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch", "youtube"]),
                viewers: viewer_map(&[("twitch", 200), ("youtube", 80)]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 82_000,
                ..Default::default()
            },
        );
        let snap = &tr.current_session_snapshots()[0];
        assert_eq!(snap.viewers.get("twitch").and_then(|v| v.average()), Some(150));
        assert_eq!(snap.viewers.get("youtube").and_then(|v| v.average()), Some(60));
    }

    #[test]
    fn s5_timer_takes_turns_waits_for_alert_oops_brb_and_reports_fewer_than_planned() {
        let mut tr = SponsorTracker::new();
        let a = mk_sponsor("a", Some(10), 20);
        let b = mk_sponsor("b", Some(10), 15);
        tr.sync_sponsors(vec![a, b], 0, 1_000_000);

        // Offline shows waiting = Offline.
        assert_eq!(tr.view().waiting, Some(WaitingReason::Offline));

        // Go live at t = 0. Both due at 10m = 600_000ms.
        let t_go = 0;
        let vis = Some(LayerVisibility::full_program((1920, 1080)));
        tr.tick(
            t_go,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: 0,
                ..Default::default()
            },
        );
        assert_eq!(tr.view().waiting, None);

        // At 10m (600s), alert is on screen -> waits with waiting = Alert!
        let t_10m = 600_000;
        let act = tr.tick(
            t_10m,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                blockers: Blockers { alert_on_screen: true, ..Default::default() },
                visibility: vis,
                wall_ms: t_10m as i64,
                ..Default::default()
            },
        );
        assert!(act.desired_layer.is_none());
        assert_eq!(tr.view().waiting, Some(WaitingReason::Alert));

        // Alert clears at 10m + 5s -> sponsor A starts first!
        let t_clear = t_10m + 5_000;
        let act = tr.tick(
            t_clear,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: t_clear as i64,
                ..Default::default()
            },
        );
        assert_eq!(act.desired_layer.as_ref().map(|s| s.id.as_str()), Some("a"));

        // 20s later, A finishes -> B takes its turn right after!
        let t_a_end = t_clear + 20_000;
        let act = tr.tick(
            t_a_end,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: t_a_end as i64,
                ..Default::default()
            },
        );
        assert_eq!(act.desired_layer.as_ref().map(|s| s.id.as_str()), Some("b"));

        // Oops turns on 5s into B -> B hides immediately!
        let act = tr.tick(
            t_a_end + 5_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                blockers: Blockers { oops_active: true, ..Default::default() },
                visibility: vis,
                wall_ms: (t_a_end + 5_000) as i64,
                ..Default::default()
            },
        );
        assert!(act.desired_layer.is_none());

        // BRB holds from 19m through 31m -> A & B miss their 20m and 30m windows so shown < planned!
        let t_brb = 31 * 60_000;
        let _ = tr.tick(
            t_brb,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                blockers: Blockers { brb_active: true, ..Default::default() },
                visibility: vis,
                wall_ms: t_brb as i64,
                ..Default::default()
            },
        );
        assert_eq!(tr.view().waiting, Some(WaitingReason::Brb));
        let snaps = tr.current_session_snapshots();
        let snap_a = snaps.iter().find(|s| s.sponsor_id == "a").unwrap();
        assert_eq!(snap_a.planned, 3);
        assert_eq!(snap_a.shown, 1);
    }

    #[test]
    fn s7_wall_clock_jumps_backward_never_corrupt_durations_and_checkpoints_every_5s() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 20)], 1_000, 5_000_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 5_000_000,
                ..Default::default()
            },
        );
        tr.request_show_now("a", true, 1_000, 5_000_000, Blockers::default()).unwrap();

        // Advance monotonic clock 5s while wall clock jumps BACKWARDS by 10 hours!
        let act = tr.tick(
            6_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 1_000,
                ..Default::default()
            },
        );
        assert_eq!(tr.current_session_snapshots()[0].seconds.get("twitch").copied(), Some(5));
        assert_eq!(act.dirty_showings.len(), 1, "5s checkpoint emitted on steady clock");
        assert!(act.dirty_showings[0].seconds.get("twitch").copied() == Some(5));
    }

    #[test]
    fn s6_fixed_disclosure_labels_cover_all_combinations() {
        assert_eq!(disclosure_text(SponsorLabel::Ad, SponsorLang::De), "Werbung");
        assert_eq!(disclosure_text(SponsorLabel::PaidPartnership, SponsorLang::Fr), "Collaboration commerciale");
        assert_eq!(disclosure_text(SponsorLabel::Ad, SponsorLang::En), "Ad");
        assert!(!disclosure_text(SponsorLabel::Sponsored, SponsorLang::Hi).is_empty());
    }

    #[test]
    fn s3_oops_delay_20_min_partly_inside_cut_keeps_right_seconds() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 20)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        // Showing runs 20s at t = 10s..30s.
        tr.request_show_now("a", true, 10_000, 11_000, Blockers::default()).unwrap();
        tr.tick(
            30_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 31_000,
                ..Default::default()
            },
        );
        // Advance to t = 20m20s with a 20m (1200s) Oops delay -> Oops at 1220s cuts [20s..1220s].
        // Showing [10s..30s] was partly inside [20s..1220s], so [10s..20s] (10s) was already sent and kept!
        tr.tick(
            1_220_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: None,
                wall_ms: 1_221_000,
                ..Default::default()
            },
        );
        let _ = tr.apply_oops_cut(1_220_000, 1_221_000, 1_200_000);
        let snaps = tr.current_session_snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].seconds.get("twitch").copied(), Some(10));
    }

    #[test]
    fn s3_oops_full_cut_of_persisted_manual_showing_emits_zeroed_dirty_session() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 10)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        tr.request_show_now("a", true, 1_000, 2_000, Blockers::default()).unwrap();
        let tick_act = tr.tick(
            11_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 12_000,
                ..Default::default()
            },
        );
        assert_eq!(tick_act.dirty_sessions.len(), 1);
        assert_eq!(tick_act.dirty_sessions[0].shown, 1);

        // Cut the entire 10s manual showing -> dirty_sessions must flush shown=0, seconds={} to DB.
        let oops_act = tr.apply_oops_cut(15_000, 16_000, 15_000);
        assert_eq!(oops_act.dirty_sessions.len(), 1);
        assert_eq!(oops_act.dirty_sessions[0].shown, 0);
        assert!(oops_act.dirty_sessions[0].seconds.is_empty());
    }

    #[test]
    fn s3_oops_partial_cut_of_finalized_showing_preserves_ended_at_and_finalized() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 10)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        tr.request_show_now("a", true, 1_000, 2_000, Blockers::default()).unwrap();
        let fin = tr.tick(
            11_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 12_000,
                ..Default::default()
            },
        );
        assert_eq!(fin.dirty_showings[0].ended_at, Some(12_000));
        assert!(fin.dirty_showings[0].finalized);

        // Oops cuts the last 6s (keeps first 4s). Showing checkpoint must stay finalized with ended_at=12_000!
        let oops_act = tr.apply_oops_cut(17_000, 18_000, 12_000);
        assert_eq!(oops_act.dirty_showings.len(), 1);
        assert_eq!(oops_act.dirty_showings[0].seconds.get("twitch").copied(), Some(4));
        assert_eq!(oops_act.dirty_showings[0].ended_at, Some(12_000));
        assert!(oops_act.dirty_showings[0].finalized);
    }

    #[test]
    fn s3_oops_during_draining_tail_after_session_closed_cuts_closed_session() {
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 10)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        tr.request_show_now("a", true, 1_000, 2_000, Blockers::default()).unwrap();
        tr.tick(
            11_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: Some(LayerVisibility::full_program((1920, 1080))),
                wall_ms: 12_000,
                ..Default::default()
            },
        );
        // Stream stops at mono = 15_000 -> session closes into recent_closed_sessions.
        tr.tick(15_000, TickInput { stream_live: false, wall_ms: 16_000, ..Default::default() });
        assert!(!tr.has_open_session());

        // 10s into draining tail (now = 25_000), Oops cuts last 6s of stream material ending at cut_end_mono = 15_000 ([9_000..15_000]).
        let oops_act = tr.apply_oops_cut_at(25_000, 15_000, 26_000, 6_000);
        assert_eq!(oops_act.dirty_showings.len(), 1);
        assert_eq!(oops_act.dirty_showings[0].seconds.get("twitch").copied(), Some(8));
        assert_eq!(oops_act.dirty_sessions.len(), 1);
        assert_eq!(oops_act.dirty_sessions[0].seconds.get("twitch").copied(), Some(8));
        assert_eq!(oops_act.dirty_sessions[0].ended_at, Some(16_000));
    }

    #[test]
    fn fail_first_privacy_and_finding_invariants() {
        // 1) Finding 1: clear_screenshot must trigger for overlapping showings even when seconds remain or in-flight.
        let mut tr = SponsorTracker::new();
        tr.sync_sponsors(vec![mk_sponsor("a", None, 10)], 0, 1_000);
        tr.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        // Showing A: 1s..11s (BEFORE cut 15s..35s)
        tr.request_show_now("a", true, 1_000, 2_000, Blockers::default()).unwrap();
        let vis = Some(LayerVisibility::full_program((1920, 1080)));
        tr.tick(
            2_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: 3_000,
                ..Default::default()
            },
        );
        tr.tick(
            11_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: 12_000,
                ..Default::default()
            },
        );
        // Showing B: 13s..19s (PARTLY INSIDE cut 15s..35s -> keeps 2s, loses 4s)
        tr.request_show_now("a", true, 13_000, 14_000, Blockers::default()).unwrap();
        let s_b = tr
            .tick(
                14_000,
                TickInput {
                    stream_live: true,
                    sending_platforms: plats(&["twitch"]),
                    visibility: vis,
                    wall_ms: 15_000,
                    ..Default::default()
                },
            )
            .showing_to_capture_screenshot
            .unwrap();
        tr.tick(
            19_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                visibility: vis,
                wall_ms: 20_000,
                ..Default::default()
            },
        );
        let oops_b = tr.apply_oops_cut(35_000, 36_000, 20_000);
        assert!(
            oops_b.dirty_showings.iter().any(|ck| ck.id == s_b && ck.clear_screenshot),
            "partial cut with remaining seconds must clear screenshot"
        );

        // 2) Finding 3: manual showing must finalize on stream stop.
        let mut tr3 = SponsorTracker::new();
        tr3.sync_sponsors(vec![mk_sponsor("m", None, 60)], 0, 1_000);
        tr3.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 2_000,
                ..Default::default()
            },
        );
        tr3.request_show_now("m", true, 1_000, 2_000, Blockers::default()).unwrap();
        tr3.tick(
            5_000,
            TickInput { stream_live: false, sending_platforms: plats(&[]), wall_ms: 6_000, ..Default::default() },
        );
        assert!(tr3.active_sponsor().is_none(), "manual showing must end when stream ends");

        // 3) Finding 4: ShowingCheckpoint.session_started_at equals stream start, not showing start.
        let mut tr4 = SponsorTracker::new();
        tr4.sync_sponsors(vec![mk_sponsor("a", None, 10)], 0, 100_000);
        tr4.tick(
            1_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                wall_ms: 100_000,
                ..Default::default()
            },
        );
        let sh4 = tr4.request_show_now("a", true, 1_800_000, 1_900_000, Blockers::default()).unwrap();
        assert_eq!(sh4.dirty_showings[0].session_started_at, 100_000);

        // 4) Finding 5: unblocked every_min=5 show_s=120 over 60m + 2m (completing 12th showing started at 60m) has shown == planned == 12.
        let mut tr5 = SponsorTracker::new();
        tr5.sync_sponsors(vec![mk_sponsor("s", Some(5), 120)], 0, 0);
        tr5.tick(
            0,
            TickInput { stream_live: true, sending_platforms: plats(&["twitch"]), wall_ms: 0, ..Default::default() },
        );
        let mut now_m = 0u64;
        while now_m < 62 * 60_000 {
            let next = tr5.next_wake_mono().unwrap_or(now_m + 1_000).min(62 * 60_000);
            now_m = next.max(now_m + 250);
            tr5.tick(
                now_m,
                TickInput {
                    stream_live: true,
                    sending_platforms: plats(&["twitch"]),
                    visibility: vis,
                    wall_ms: now_m as i64,
                    ..Default::default()
                },
            );
        }
        let snaps5 = tr5.current_session_snapshots();
        assert_eq!(
            snaps5[0].shown, snaps5[0].planned,
            "unblocked stream must not miss planned showings due to +show_s drift"
        );

        // 5) Finding 8: blocked due sponsor must not return past next_wake_mono.
        let mut tr8 = SponsorTracker::new();
        tr8.sync_sponsors(vec![mk_sponsor("s", Some(5), 10)], 0, 0);
        tr8.tick(
            0,
            TickInput { stream_live: true, sending_platforms: plats(&["twitch"]), wall_ms: 0, ..Default::default() },
        );
        tr8.tick(
            305_000,
            TickInput {
                stream_live: true,
                sending_platforms: plats(&["twitch"]),
                blockers: Blockers { alert_on_screen: true, ..Default::default() },
                wall_ms: 305_000,
                ..Default::default()
            },
        );
        assert!(
            tr8.next_wake_mono().is_none_or(|w| w > 305_000),
            "next_wake_mono must not spin in the past while blocked"
        );

        // 6) Finding 11: 4 x 14_800ms showings -> session total == 56s (4 * 14), no 4Hz dirty session, <1s not counted as shown.
        let mut tr11 = SponsorTracker::new();
        tr11.sync_sponsors(vec![mk_sponsor("a", None, 20)], 0, 0);
        tr11.tick(
            0,
            TickInput { stream_live: true, sending_platforms: plats(&["twitch"]), wall_ms: 0, ..Default::default() },
        );
        let mut cur = 0u64;
        for _ in 0..4 {
            tr11.request_show_now("a", true, cur, cur as i64, Blockers::default()).unwrap();
            let sub = tr11.tick(
                cur + 250,
                TickInput {
                    stream_live: true,
                    sending_platforms: plats(&["twitch"]),
                    visibility: vis,
                    wall_ms: (cur + 250) as i64,
                    ..Default::default()
                },
            );
            assert!(sub.dirty_sessions.is_empty(), "sub-5s tick must not churn dirty_sessions at 4Hz");
            cur += 14_800;
            tr11.tick(
                cur,
                TickInput {
                    stream_live: true,
                    sending_platforms: plats(&["twitch"]),
                    visibility: vis,
                    wall_ms: cur as i64,
                    ..Default::default()
                },
            );
            tr11.request_hide(cur, cur as i64);
        }
        assert_eq!(tr11.current_session_snapshots()[0].seconds.get("twitch").copied(), Some(56));
    }
}
