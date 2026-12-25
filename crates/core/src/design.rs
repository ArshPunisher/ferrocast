//! Designs: alert looks, full overlay themes, single scenes and widget styles, made in the
//! dashboard's designer or shipped with the app (API.md §4 Designs).
//!
//! Built-in designs come with the app, carry a small Ferrocast mark (`branded`) and can't be
//! edited; "Duplicate & customise" makes the streamer's own copy without any branding. A
//! design is plain data: no scripts, no tokens, nothing about viewers, so it can be shared as
//! a `.ferrodesign` file. Everything here is pure, so the overlay preview in the browser can
//! port it one to one.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::alert::{Condition, MAX_DURATION_MS, MIN_DURATION_MS, RenderedAlert, amount_of};
use crate::event::{Event, EventKind, Platform};
use crate::layer::{self, Check, check_css, check_css_canonical, color, font_family, media_ref};
use crate::money::ValueUnit;
use crate::overlay::{Overlay, Widget, WidgetKind};
use crate::template::{Template, TextPart, event_vars, with_plurals};

/// The legacy/compatible design format written by 1.x–3.x engines.
/// Format 2 adds 4.0-only features (`platform_events`, `EventKey::Jewels`, `Condition::TierIs`).
pub const SCHEMA: u32 = 1;
/// Highest design format this build reads. A newer one is refused with "update Ferrocast", never
/// half-read. Format 3 (4.1) adds the quick text entrances and the letters' `text_loop`; format 4
/// lets a streamer's own alert keep one of the app's characters; format 5 adds `text_width` and
/// `text_lines` on alert looks and `config.custom` on scene, theme, and widget designs; format 6
/// adds `shadow_style` on alert looks.
pub const MAX_SCHEMA: u32 = 6;
pub const MAX_ABILITIES: usize = 16;
pub const MAX_ABILITY_LEN: usize = 40;
/// Feature capabilities supported by this Ferrocast build. Catalog items or `.ferrodesign`
/// manifests requiring any slug outside this list are hidden / refused as needing a newer app.
pub const SUPPORTED_ABILITIES: &[&str] = &[
    "design.v1",
    "design.v2",
    "design.v3",
    "design.v4",
    "design.v5",
    "design.v6",
    "alert.sandbox.v1",
    "plugin.wgsl.v1",
    "plugin.wasm.v1",
    "plugin.panel.v1",
    "character.builtin.v1",
];

/// Returns `true` when `s` is a valid ability slug (`[a-z0-9_.-]{1,40}`).
pub fn valid_ability_slug(s: &str) -> bool {
    (1..=MAX_ABILITY_LEN).contains(&s.len())
        && s.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-'))
}

/// Returns `true` when `s` is supported by this build.
pub fn supported_ability(s: &str) -> bool {
    SUPPORTED_ABILITIES.contains(&s)
}

/// Default signed Community Store catalog endpoint (companion `.sig` lives beside it).
pub const STORE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/ArshPunisher/ferrocast-store/main/store-catalog.json";
/// File name the Store catalog is signed under (minisign trusted comment `file:<name>`).
pub const STORE_CATALOG_FILE: &str = "store-catalog.json";
/// Primary public key baked into Ferrocast for Store catalog verification (minisign B82366074F739F2E;
/// replaced 26 Dec 2026 after the earlier private keys were lost).
pub const STORE_CATALOG_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEI4MjM2NjA3NEY3MzlGMkUKUldRdW4zTlBCMllqdUxDa2VGd2t3WERqcjBCYktIaGZDTGE5MllaMTVkN0NiUm1vNnladmd4ak8K";
/// Cold-storage backup public key (minisign B5B1F2C1A2D696C5). Its private half is kept offline;
/// it signs the catalog only if the primary key is lost or must be revoked.
pub const STORE_CATALOG_BACKUP_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEI1QjFGMkMxQTJENjk2QzUKUldURmx0YWl3Zkt4dFpicjYvR0xWM1UvZU1laERTVGxaV1lsRUtYUjRSSE5wSjk0V1BCb3hadSsK";
/// All baked Store catalog public keys (non-empty entries are tried).
pub const STORE_CATALOG_KEYS: &[&str] = &[STORE_CATALOG_KEY, STORE_CATALOG_BACKUP_KEY];
/// Hard byte caps for the signed Store catalog JSON and companion signature.
pub const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SIG_BYTES: usize = 4 * 1024;
pub const MAX_CREATORS: usize = 500;
pub const MAX_ITEMS: usize = 1_000;

/// Non-empty trimmed public keys baked into this build for Store catalog verification.
pub fn baked_catalog_keys() -> Vec<String> {
    STORE_CATALOG_KEYS.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).map(str::to_string).collect()
}

pub const MAX_NAME: usize = 60;
pub const MAX_DESCRIPTION: usize = 200;
pub const MAX_VARIATIONS: usize = 10;
pub const MAX_SCENES: usize = 8;
pub const MAX_TITLE: usize = 300;
pub const MAX_BODY: usize = 500;
/// The alert canvas the designer and the overlay share (offsets and sizes are in it).
pub const ALERT_CANVAS: (u32, u32) = (800, 450);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignKind {
    Alert,
    Theme,
    Scene,
    Widget,
}

impl DesignKind {
    pub fn key(self) -> &'static str {
        match self {
            DesignKind::Alert => "alert",
            DesignKind::Theme => "theme",
            DesignKind::Scene => "scene",
            DesignKind::Widget => "widget",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StyleTag {
    Minimal,
    Bold,
    Retro,
    Playful,
    Tech,
    Cozy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionTag {
    Still,
    Smooth,
    Lively,
    Bouncy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tags {
    pub style: StyleTag,
    pub motion: MotionTag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    BuiltIn,
    Scratch,
    Duplicate,
    Import,
    AssetPack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    #[serde(rename = "type")]
    pub kind: OriginKind,
    /// What it was made from: the template's name, the file's name.
    #[serde(default)]
    pub from: Option<String>,
    /// An imported design's id inside its file: stays the same across versions of a Store
    /// package, so an update finds the design it replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// One design. `kind` and `content` travel side by side (`{ "kind": "alert", "content": … }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Design {
    pub schema: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub tags: Tags,
    /// Built-ins only: part of the paid catalogue. Never set on the streamer's own designs.
    #[serde(default)]
    pub pro: bool,
    #[serde(default)]
    pub built_in: bool,
    /// Shows the small Ferrocast mark. Only built-ins are branded.
    #[serde(default)]
    pub branded: bool,
    pub origin: Origin,
    #[serde(flatten)]
    pub content: DesignContent,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "content", rename_all = "snake_case")]
pub enum DesignContent {
    Alert(AlertContent),
    Theme(ThemeContent),
    Scene(Scene),
    Widget(WidgetContent),
}

impl DesignContent {
    pub fn kind(&self) -> DesignKind {
        match self {
            DesignContent::Alert(_) => DesignKind::Alert,
            DesignContent::Theme(_) => DesignKind::Theme,
            DesignContent::Scene(_) => DesignKind::Scene,
            DesignContent::Widget(_) => DesignKind::Widget,
        }
    }
}

// ------------------------------------------------------------------------------- alerts

/// Which look an event uses. Finer than event kinds: a resub, a YouTube membership and a
/// Kick gift of KICKs can each look different, and fall back to the plainer look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKey {
    Follow,
    Sub,
    Resub,
    Gift,
    Member,
    Bits,
    Kicks,
    Jewels,
    Tip,
    Superchat,
    Raid,
    Redeem,
}

/// The 11 event keys supported by Ferrocast 1.x–3.x (`SCHEMA = 1`).
pub const BASE_EVENT_KEYS: [EventKey; 11] = [
    EventKey::Follow,
    EventKey::Sub,
    EventKey::Resub,
    EventKey::Gift,
    EventKey::Member,
    EventKey::Bits,
    EventKey::Kicks,
    EventKey::Tip,
    EventKey::Superchat,
    EventKey::Raid,
    EventKey::Redeem,
];

pub const EVENT_KEYS: [EventKey; 12] = [
    EventKey::Follow,
    EventKey::Sub,
    EventKey::Resub,
    EventKey::Gift,
    EventKey::Member,
    EventKey::Bits,
    EventKey::Kicks,
    EventKey::Jewels,
    EventKey::Tip,
    EventKey::Superchat,
    EventKey::Raid,
    EventKey::Redeem,
];

impl EventKey {
    pub fn key(self) -> &'static str {
        match self {
            EventKey::Follow => "follow",
            EventKey::Sub => "sub",
            EventKey::Resub => "resub",
            EventKey::Gift => "gift",
            EventKey::Member => "member",
            EventKey::Bits => "bits",
            EventKey::Kicks => "kicks",
            EventKey::Jewels => "jewels",
            EventKey::Tip => "tip",
            EventKey::Superchat => "superchat",
            EventKey::Raid => "raid",
            EventKey::Redeem => "redeem",
        }
    }

    /// Looks tried in order: its own, then the plainer one it resembles.
    pub fn fallbacks(self) -> &'static [EventKey] {
        match self {
            EventKey::Resub => &[EventKey::Resub, EventKey::Sub],
            EventKey::Member => &[EventKey::Member, EventKey::Sub],
            EventKey::Gift => &[EventKey::Gift, EventKey::Sub],
            EventKey::Kicks => &[EventKey::Kicks, EventKey::Bits],
            EventKey::Jewels => &[EventKey::Jewels, EventKey::Bits],
            EventKey::Superchat => &[EventKey::Superchat, EventKey::Tip],
            EventKey::Follow => &[EventKey::Follow],
            EventKey::Sub => &[EventKey::Sub],
            EventKey::Bits => &[EventKey::Bits],
            EventKey::Tip => &[EventKey::Tip],
            EventKey::Raid => &[EventKey::Raid],
            EventKey::Redeem => &[EventKey::Redeem],
        }
    }
}

/// The look key for an event, `None` for events that never alert.
pub fn event_key(event: &Event) -> Option<EventKey> {
    Some(match &event.kind {
        EventKind::Follow { .. } => EventKey::Follow,
        EventKind::Subscription { .. } if event.platform == Platform::Youtube => EventKey::Member,
        EventKind::Subscription { months, .. } if *months >= 2 => EventKey::Resub,
        EventKind::Subscription { .. } => EventKey::Sub,
        EventKind::GiftBatch { .. } => EventKey::Gift,
        EventKind::PlatformGift { value, .. } if matches!(value.unit, ValueUnit::Kicks) => EventKey::Kicks,
        EventKind::PlatformGift { value, .. } if matches!(value.unit, ValueUnit::Jewels) => EventKey::Jewels,
        EventKind::PlatformGift { .. } => EventKey::Bits,
        EventKind::PaidMessage { .. } => EventKey::Superchat,
        EventKind::Tip { .. } => EventKey::Tip,
        EventKind::Raid { .. } => EventKey::Raid,
        EventKind::RewardRedemption { .. } => EventKey::Redeem,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertContent {
    pub events: BTreeMap<EventKey, EventLooks>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub platform_events: BTreeMap<Platform, BTreeMap<EventKey, EventLooks>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventLooks {
    pub variations: Vec<DesignVariation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesignVariation {
    pub id: String,
    pub name: String,
    /// `None` is the default look for the event; exactly one per event.
    pub condition: Option<Condition>,
    /// Higher wins when several variations match.
    #[serde(default)]
    pub priority: i32,
    /// Among matching looks of the same priority, how often this one is chosen (default 1; 0 is
    /// never while another has a weight). Optional and only written when changed, so a design
    /// without it is byte for byte what 4.1 wrote and 4.1 reads one that has it.
    #[serde(default = "default_weight", skip_serializing_if = "is_default_weight")]
    pub weight: u32,
    pub look: AlertLook,
}

fn default_weight() -> u32 {
    1
}

fn is_default_weight(w: &u32) -> bool {
    *w == 1
}

/// The decoration around the text: each one is a different structure, not a recolour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frame {
    /// Dark plate with a molten top edge.
    Plate,
    /// A glowing tube outline.
    Neon,
    /// A starburst behind tilted, inked text.
    Comic,
    /// Frosted panel.
    Glass,
    /// Stepped pixel border, 8-bit.
    Pixel,
    /// Slanted full-width bar with a tag.
    Banner,
    /// One slim line.
    Pill,
    /// Text on its own.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    Above,
    Left,
    Right,
    Over,
    Text,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    None,
    /// The event's icon drawn in the look's colours.
    Emblem,
    Image,
    Video,
    /// One of the app's own drawn, animated characters (`MediaSlot::graphic`). The overlay
    /// draws it as SVG; there is no file. Built-ins use it, and so does a streamer's copy of one.
    Graphic,
}

/// The alert design a new install (a new database, a new cloud account) starts with.
pub const DEFAULT_ALERT: &str = "builtin.sparky-peeks";

/// The alert design a saved choice plays with now. A built-in the catalogue no longer has (the
/// generic icon-tile designs were removed on 6 Dec 2026) plays as [`DEFAULT_ALERT`]; any other id,
/// and the choice of no design, is itself. `catalogue_loaded` is false while the app has not read
/// its built-ins yet (every built-in is then unknown, and none is replaced). The saved value is
/// never rewritten, so an older app that still ships the design reads it as it was.
pub fn live_alert_id(id: &str, catalogue_loaded: bool, in_catalogue: impl FnOnce(&str) -> bool) -> String {
    if catalogue_loaded && id.starts_with("builtin.") && !in_catalogue(id) {
        DEFAULT_ALERT.to_string()
    } else {
        id.to_string()
    }
}

/// The characters a built-in alert design may name in `media.graphic` (drawn by the overlay).
pub const GRAPHIC_IDS: [&str; 8] = [
    "spark-buddy",
    "spark-burst",
    "spark-glow",
    "spark-snap",
    "sparky-cheers",
    "sparky-reacts",
    "sparky-peeks",
    "sparky-presents",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSlot {
    pub kind: MediaKind,
    /// A media id from the library, or `asset:<path>` for a file bundled with the app.
    #[serde(rename = "ref", default)]
    pub media_ref: Option<String>,
    /// For a video: the Mac copy (an HEVC MP4 with alpha) that Safari and the Mac app's
    /// webview play, because they drop the see-through part of a WebM. Same shape as a video
    /// layer's `alt_media`. Older apps ignore it (they play the WebM, as before).
    #[serde(rename = "alt_ref", default, skip_serializing_if = "Option::is_none")]
    pub alt_ref: Option<String>,
    /// For `MediaKind::Graphic`: which of the app's own drawn characters to show (one of
    /// `GRAPHIC_IDS`). Built-in designs only; the streamer's copy swaps it for the event icon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphic: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Offsets {
    pub text_x: i32,
    pub text_y: i32,
    pub media_x: i32,
    pub media_y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontSource {
    /// Shipped with Ferrocast (Bricolage Grotesque, Hanken Grotesk, JetBrains Mono).
    Bundled,
    /// A Google Fonts family (open licence).
    Google,
    /// Installed on the computer.
    System,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Font {
    pub family: String,
    pub source: FontSource,
    pub size: u32,
    pub weight: u32,
    #[serde(default)]
    pub uppercase: bool,
    #[serde(default)]
    pub italic: bool,
    /// In em.
    #[serde(default)]
    pub letter_spacing: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Colors {
    pub text: String,
    /// The name and amount.
    pub highlight: String,
    pub plate: String,
    pub accent: String,
    pub outline: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shadow {
    None,
    Soft,
    Hard,
    Glow,
}

/// Custom alert text shadow parameters (format 6). Absent = use the preset in `shadow`.
/// `shadow: Shadow::None` always means no shadow even when `shadow_style` is `Some`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowStyle {
    pub color: String,
    pub opacity: u8,
    pub blur: f32,
    pub distance: f32,
    pub angle: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimIn {
    None,
    Fade,
    Rise,
    Drop,
    SlideLeft,
    SlideRight,
    Zoom,
    Pop,
    Bounce,
    Flip,
    Wipe,
    Magnet,
    // The motion designer's entrances (1.1): springs, impacts and particles, tuned by `Motion`.
    Slam,
    Elastic,
    Bolt,
    Glitch,
    Portal,
    Shatter,
    Pour,
    FlipShine,
    ConfettiPop,
    Dash,
    Neon,
}

/// The entrances a scene layer can use (`config.anim.in`): the simple ones only. Alert looks
/// also take the motion designer's (`AnimIn`).
pub const ANIM_IN_NAMES: [&str; 12] =
    ["none", "fade", "rise", "drop", "slide_left", "slide_right", "zoom", "pop", "bounce", "flip", "wipe", "magnet"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimOut {
    None,
    Fade,
    Sink,
    Lift,
    SlideLeft,
    SlideRight,
    Zoom,
    Shrink,
    Flip,
    Wipe,
    // The motion designer's exits (1.1).
    Dissolve,
    BlackHole,
    Zip,
    Fold,
    Shatter,
    TvOff,
    Fall,
    Iris,
    Glitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAnim {
    None,
    Wave,
    Wiggle,
    Bounce,
    Pop,
    /// Typewriter: the letters type out behind a cursor (1.0's "type", now with the cursor).
    Type,
    Glow,
    // The motion designer's text effects (1.1).
    Cascade,
    PopWave,
    Decode,
    Shine,
    Neon,
    Rgb,
    Stretch,
    Spin,
    /// 4.0: each letter is revealed by a sharp angled mask. 3.8.x doesn't know it.
    Slice,
    /// 4.0: a colour gradient flows through the letters without stopping.
    Flow,
    /// 4.0: the words form out of liquid (an SVG ripple that settles into readable text).
    Liquid,
    /// 4.1: each letter rises a little and fades in, one after another.
    FadeUp,
    /// 4.1: each letter shrinks down from big into place.
    ZoomIn,
    /// 4.1: each letter flips up to face you.
    FlipIn,
    /// 4.1: letters slide in from the left and fade in.
    SlideIn,
    /// 4.1: whole words lift into place, one after another.
    WordRise,
}

impl TextAnim {
    /// The headline motions 3.8.x can't read (its alert looks refuse them).
    pub fn is_new_in_4_0(self) -> bool {
        matches!(self, TextAnim::Slice | TextAnim::Flow | TextAnim::Liquid)
    }

    /// The entrances 4.0.x can't read (its alert looks and scene layers refuse them).
    pub fn is_new_in_4_1(self) -> bool {
        matches!(self, TextAnim::FadeUp | TextAnim::ZoomIn | TextAnim::FlipIn | TextAnim::SlideIn | TextAnim::WordRise)
    }
}

/// All `TextAnim` variant names in wire snake_case order.
pub const TEXT_ANIM_NAMES: [&str; 23] = [
    "none",
    "wave",
    "wiggle",
    "bounce",
    "pop",
    "type",
    "glow",
    "cascade",
    "pop_wave",
    "decode",
    "shine",
    "neon",
    "rgb",
    "stretch",
    "spin",
    "slice",
    "flow",
    "liquid",
    "fade_up",
    "zoom_in",
    "flip_in",
    "slide_in",
    "word_rise",
];

/// 4.1: what the letters do while the headline shows, after it has arrived. Transform and opacity
/// only. Absent on the wire means `None`; any other value makes the design schema 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextLoop {
    #[default]
    None,
    Wave,
    Wiggle,
    Bounce,
    Jello,
    Rubberband,
    Swing,
    Tada,
    Heartbeat,
    Pulse,
    Wobble,
    Shake,
    Float,
    Halo,
}

/// All `TextLoop` variant names in wire snake_case order (also what a layer's or a label's
/// `text_loop` accepts).
pub const TEXT_LOOP_NAMES: [&str; 14] = [
    "none",
    "wave",
    "wiggle",
    "bounce",
    "jello",
    "rubberband",
    "swing",
    "tada",
    "heartbeat",
    "pulse",
    "wobble",
    "shake",
    "float",
    "halo",
];

impl TextLoop {
    pub fn is_none(&self) -> bool {
        *self == TextLoop::None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Anim {
    #[serde(rename = "in")]
    pub enter: AnimIn,
    #[serde(rename = "out")]
    pub exit: AnimOut,
    pub text: TextAnim,
    /// 4.1: the letters' loop while the headline shows (absent = none).
    #[serde(default, skip_serializing_if = "TextLoop::is_none")]
    pub text_loop: TextLoop,
    pub in_ms: u32,
    pub out_ms: u32,
    /// The text appears this long after the alert starts coming in.
    #[serde(default)]
    pub text_delay_ms: u32,
}

/// What the alert does while it's on screen, between its entrance and its exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Idle {
    #[default]
    None,
    Breathe,
    Float,
    Shimmer,
    Glow,
    Jelly,
    Heartbeat,
}

/// The particles that fly when the alert lands. `Auto` uses the entrance's own (the simple
/// entrances have none).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Particles {
    #[default]
    Auto,
    None,
    Confetti,
    Sparks,
    Petals,
    Coins,
    Embers,
    Stars,
}

/// The particles' colours. `Brand` takes the look's own colours; `Custom` uses `custom_color`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticleColors {
    #[default]
    Brand,
    Rainbow,
    Gold,
    White,
    Custom,
}

/// Where the card sits on the alert canvas: rows top, middle, bottom × columns left, centre,
/// right. `mc` is the middle, where every 1.0 alert sat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Spot {
    Tl,
    Tc,
    Tr,
    Ml,
    #[default]
    Mc,
    Mr,
    Bl,
    Bc,
    Br,
}

/// The side a directional entrance (Elastic drop, Dash in, Flip and shine) or the Slide and
/// blur exit uses. `Auto` lets each one pick its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Auto,
    Top,
    Left,
    Right,
    Bottom,
}

/// The recipe the motion came from, so the designer can show it; any change clears it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recipe {
    Heavy,
    Arcade,
    Cyber,
    Molten,
    Storm,
    Party,
    Clean,
}

pub const MOTION_BOUNCE_MAX: u8 = 100;
pub const MOTION_SPEED: (u16, u16) = (60, 160);
pub const MOTION_STAGGER_MAX: u16 = 90;
pub const MOTION_BPM: (u16, u16) = (70, 170);

/// The motion designer's settings for a look (1.1). Looks saved before it have none and read
/// as `Motion::default()`, which changes nothing about how they play: no idle loop, the card
/// in the middle, and the 1.0 entrances carry no impacts or particles. Every field has a
/// default, so a partial object from a newer build still reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Motion {
    pub idle: Idle,
    pub particles: Particles,
    pub colors: ParticleColors,
    pub custom_color: String,
    /// Spring bounce, 0 (firm) to 100 (springy).
    pub bounce: u8,
    /// Playback speed in percent, 60 (relaxed) to 160 (snappy).
    pub speed: u16,
    /// Milliseconds between letters for the per-letter text effects, 0 to 90.
    pub stagger: u16,
    pub shake: bool,
    pub flash: bool,
    pub vignette: bool,
    pub zoom_punch: bool,
    /// Bigger amounts shake harder, throw more particles and hit louder (`intensity`).
    pub by_amount: bool,
    pub position: Spot,
    pub direction: Direction,
    /// Short synthesised hits on each landing, at the look's sound volume. Off by default.
    pub impact_sounds: bool,
    /// Start a little later so the entrance's hit lands on a downbeat of the alert's sound.
    pub beat: bool,
    pub bpm: u16,
    pub recipe: Option<Recipe>,
}

impl Default for Motion {
    fn default() -> Self {
        Motion {
            idle: Idle::None,
            particles: Particles::Auto,
            colors: ParticleColors::Brand,
            custom_color: "#ff5aa5".into(),
            bounce: 45,
            speed: 100,
            stagger: 34,
            shake: true,
            flash: true,
            vignette: true,
            zoom_punch: true,
            by_amount: true,
            position: Spot::Mc,
            direction: Direction::Auto,
            impact_sounds: false,
            beat: false,
            bpm: 120,
            recipe: None,
        }
    }
}

impl Motion {
    fn validate(&self, path: &str) -> Check {
        color(&format!("{path}.custom_color"), &self.custom_color)?;
        within(&format!("{path}.bounce"), u32::from(self.bounce), 0, u32::from(MOTION_BOUNCE_MAX), "")?;
        within(&format!("{path}.speed"), u32::from(self.speed), MOTION_SPEED.0.into(), MOTION_SPEED.1.into(), "%")?;
        within(&format!("{path}.stagger"), u32::from(self.stagger), 0, u32::from(MOTION_STAGGER_MAX), " ms")?;
        within(&format!("{path}.bpm"), u32::from(self.bpm), MOTION_BPM.0.into(), MOTION_BPM.1.into(), " BPM")
    }
}

/// The overlay's built-in alert sounds (files in the overlay bundle). Chime, Coin, Whoosh,
/// Boing and Bass retired in 1.1 but stay valid: saved designs keep their id and the overlay
/// plays the closest new sound (Glint, Tally, Lift, Droplet, Ember).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinSound {
    None,
    // Retired in 1.1, kept so saved designs load.
    Chime,
    Coin,
    Whoosh,
    Boing,
    Bass,
    // Crystal
    Sparkle,
    Glint,
    Cascade,
    Bloom,
    Lift,
    Tally,
    Halo,
    Droplet,
    // Felt
    Kalimba,
    Marimba,
    Glow,
    Ember,
    Pebble,
    Feather,
    Hearth,
    Wink,
    /// The pre-1.1 Sparkle.
    SparkleClassic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sound {
    /// A sound from the media library; plays instead of `builtin`.
    #[serde(rename = "ref", default)]
    pub media_ref: Option<String>,
    pub builtin: BuiltinSound,
    pub volume: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Tts {
    pub enabled: bool,
    /// Major units; 0 reads every message. Events without an amount aren't limited.
    pub min_amount: f64,
}

/// Where the small Spark mark sits on a branded design.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrandSpot {
    #[default]
    Corner,
    Divider,
    Watermark,
    Notch,
    Badge,
    Edge,
}

pub const BRAND_SPOT_NAMES: [&str; 6] = ["corner", "divider", "watermark", "notch", "badge", "edge"];

/// How wide the alert text block grows before wrapping or auto-shrinking (`narrow` | `normal` |
/// `wide`). Absent on the wire means `Normal`; any other value makes the design schema 5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextWidth {
    Narrow,
    #[default]
    Normal,
    Wide,
}

impl TextWidth {
    pub fn is_normal(&self) -> bool {
        *self == TextWidth::Normal
    }
}

/// All `TextWidth` variant names in wire snake_case order.
pub const TEXT_WIDTH_NAMES: [&str; 3] = ["narrow", "normal", "wide"];
pub const MIN_TEXT_LINES: u8 = 1;
pub const MAX_TEXT_LINES: u8 = 3;
pub const DEFAULT_TEXT_LINES: u8 = 2;

fn default_text_lines() -> u8 {
    DEFAULT_TEXT_LINES
}

fn is_default_text_lines(lines: &u8) -> bool {
    *lines == DEFAULT_TEXT_LINES
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertLook {
    pub frame: Frame,
    pub layout: Layout,
    pub media: MediaSlot,
    pub media_size: u32,
    #[serde(default)]
    pub offsets: Offsets,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Width of the text block (`narrow`, `normal`, `wide`; absent = `normal`).
    #[serde(default, skip_serializing_if = "TextWidth::is_normal")]
    pub text_width: TextWidth,
    /// Maximum lines for the alert text (`1`, `2`, `3`; absent = `2`).
    #[serde(default = "default_text_lines", skip_serializing_if = "is_default_text_lines")]
    pub text_lines: u8,
    pub font: Font,
    pub colors: Colors,
    pub plate: bool,
    pub shadow: Shadow,
    /// Format 6: custom shadow parameters (absent = use the preset in `shadow`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_style: Option<ShadowStyle>,
    #[serde(default)]
    pub outline: f32,
    pub anim: Anim,
    /// Missing on looks saved before 1.1: they read as the default, which plays as before.
    #[serde(default)]
    pub motion: Motion,
    pub sound: Sound,
    pub duration_ms: u32,
    #[serde(default)]
    pub tts: Tts,
    #[serde(default)]
    pub brand: BrandSpot,
    #[serde(default)]
    pub css: String,
}

// ------------------------------------------------------------------------------- themes

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThemeContent {
    pub scenes: Vec<Scene>,
    /// The alert design that goes with the theme (used when "Use" also takes its alerts).
    #[serde(default)]
    pub alert_design: Option<String>,
}

/// The standard scene keys; `custom_<n>` are allowed too. `getting_ready`, `paused` and
/// `offline` are the 25 Oct break screens (Ending also covers "stream over").
pub const SCENE_KEYS: [&str; 8] =
    ["in_game", "just_chatting", "starting_soon", "getting_ready", "brb", "paused", "offline", "ending"];

/// Screens shown while the streamer is away from the game: they get the mic when asked.
pub const BREAK_KEYS: [&str; 6] = ["starting_soon", "getting_ready", "brb", "paused", "offline", "ending"];

/// One screen: layers are overlay widgets, bottom to top, so "Use" turns a scene into an
/// overlay as is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub key: String,
    pub name: String,
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub background: Option<String>,
    pub layers: Vec<Widget>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WidgetContent {
    pub widget: WidgetKind,
    pub w: i32,
    pub h: i32,
    /// Starting settings for the widget (its `config`, without the style).
    #[serde(default = "empty_config")]
    pub config: serde_json::Value,
    /// How it looks; copied into `config.style` when the widget is added.
    pub style: serde_json::Value,
}

fn empty_config() -> serde_json::Value {
    serde_json::json!({})
}

// ------------------------------------------------------------------------------- checks

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesignError {
    /// A field is wrong; the message names it and says what to do.
    #[error("{0}")]
    Invalid(String),
    /// Made by a newer Ferrocast.
    #[error("This design was made by a newer Ferrocast (design format {0}). Update Ferrocast, then try again.")]
    TooNew(u32),
}

fn invalid(m: impl Into<String>) -> DesignError {
    DesignError::Invalid(m.into())
}

fn within<T: PartialOrd + std::fmt::Display + Copy>(path: &str, v: T, lo: T, hi: T, unit: &str) -> Check {
    if v >= lo && v <= hi { Ok(()) } else { Err(format!("{path}: must be {lo} to {hi}{unit}.")) }
}

fn within_f(path: &str, v: f32, lo: f32, hi: f32) -> Check {
    within_f_unit(path, v, lo, hi, "")
}

fn within_f_unit(path: &str, v: f32, lo: f32, hi: f32, unit: &str) -> Check {
    if v.is_finite() && v >= lo && v <= hi { Ok(()) } else { Err(format!("{path}: must be {lo} to {hi}{unit}.")) }
}

fn is_slug(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn template(path: &str, src: &str, max: usize) -> Check {
    if src.chars().count() > max {
        return Err(format!("{path}: can be up to {max} characters."));
    }
    Template::parse(src).map(|_| ()).map_err(|e| format!("{path}: {e}."))
}

impl Design {
    /// Checks everything the editor and importers must refuse. Messages name the field.
    pub fn validate(&self) -> Result<(), DesignError> {
        if self.schema > MAX_SCHEMA {
            return Err(DesignError::TooNew(self.schema));
        }
        if self.schema == 0 {
            return Err(invalid("schema: must be 1 or 2."));
        }
        if !is_slug(&self.id, 80) {
            return Err(invalid("id: use letters, digits, dots, dashes or underscores (up to 80)."));
        }
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > MAX_NAME {
            return Err(invalid(format!("name: give the design a name of 1 to {MAX_NAME} characters.")));
        }
        if self.description.chars().count() > MAX_DESCRIPTION {
            return Err(invalid(format!("description: can be up to {MAX_DESCRIPTION} characters.")));
        }
        if let Some(from) = &self.origin.from
            && from.chars().count() > 120
        {
            return Err(invalid("origin.from: can be up to 120 characters."));
        }
        if self.branded && !self.built_in {
            return Err(invalid("branded: only built-in designs carry the Ferrocast mark."));
        }
        if !self.branded && self.has_brand_layer() {
            return Err(invalid("content: the Ferrocast mark layer is only in built-in designs; remove it."));
        }
        match &self.content {
            DesignContent::Alert(a) => {
                a.validate().map_err(invalid)?;
                Ok(())
            }
            DesignContent::Theme(t) => t.validate().map_err(invalid),
            DesignContent::Scene(s) => s.validate("content").map_err(invalid),
            DesignContent::Widget(w) => w.validate().map_err(invalid),
        }
    }

    /// Validates the design and canonicalizes every CSS and custom HTML field in place so stored
    /// designs match what the browser renders.
    pub fn canonicalize(&mut self) -> Result<(), DesignError> {
        self.validate()?;
        match &mut self.content {
            DesignContent::Alert(a) => a.canonicalize().map_err(invalid),
            DesignContent::Theme(t) => t.canonicalize().map_err(invalid),
            DesignContent::Scene(s) => s.canonicalize("content").map_err(invalid),
            DesignContent::Widget(w) => w.canonicalize().map_err(invalid),
        }
    }

    pub fn kind(&self) -> DesignKind {
        self.content.kind()
    }

    /// True if this design uses any 4.0-only field and therefore requires schema 2, so a 3.x
    /// engine says "made by a newer Ferrocast" instead of failing on it later:
    /// `platform_events`, `EventKey::Jewels`, `Condition::TierIs`, the `slice`, `flow` and `liquid` headline motions on
    /// an alert, and on a scene layer the `roll` countdown look or the `drift` loop (3.8.x
    /// validation refuses both). A layer's `slice` text motion stays schema 1: 3.8.x ignores it.
    pub fn uses_v2_features(&self) -> bool {
        match &self.content {
            DesignContent::Alert(a) => {
                if !a.platform_events.is_empty() || a.events.contains_key(&EventKey::Jewels) {
                    return true;
                }
                a.events
                    .values()
                    .flat_map(|looks| &looks.variations)
                    .any(|v| v.look.anim.text.is_new_in_4_0() || v.condition.as_ref().is_some_and(condition_uses_v2))
            }
            DesignContent::Theme(t) => t.scenes.iter().any(|s| layers_use_v2(&s.layers)),
            DesignContent::Scene(s) => layers_use_v2(&s.layers),
            DesignContent::Widget(_) => false,
        }
    }

    /// True if this design uses a format-6 feature: `shadow_style` present on an alert look.
    pub fn uses_v6_features(&self) -> bool {
        match &self.content {
            DesignContent::Alert(a) => a
                .events
                .values()
                .chain(a.platform_events.values().flat_map(|m| m.values()))
                .flat_map(|looks| &looks.variations)
                .any(|v| v.look.shadow_style.is_some()),
            DesignContent::Theme(_) | DesignContent::Scene(_) | DesignContent::Widget(_) => false,
        }
    }

    /// True if this design uses a format-5 feature: a non-default `text_width` or `text_lines` on
    /// an alert look, or `config.custom` enabled or carrying non-empty `html`/`css` on a scene,
    /// theme, or widget design. Older engines would drop these, so format 5 makes them say "made
    /// by a newer Ferrocast".
    pub fn uses_v5_features(&self) -> bool {
        match &self.content {
            DesignContent::Alert(a) => a
                .events
                .values()
                .chain(a.platform_events.values().flat_map(|m| m.values()))
                .flat_map(|looks| &looks.variations)
                .any(|v| !v.look.text_width.is_normal() || v.look.text_lines != DEFAULT_TEXT_LINES),
            DesignContent::Theme(t) => t.scenes.iter().any(|s| s.layers.iter().any(|w| config_uses_custom(&w.config))),
            DesignContent::Scene(s) => s.layers.iter().any(|w| config_uses_custom(&w.config)),
            DesignContent::Widget(w) => config_uses_custom(&w.config),
        }
    }

    /// True if a streamer's own alert draws one of the app's characters (`MediaKind::Graphic`):
    /// 4.1.x and older can't read that media kind, so they say "made by a newer Ferrocast". A
    /// built-in never leaves the app's own catalogue, so it stays at its old number.
    pub fn uses_v4_features(&self) -> bool {
        !self.built_in && matches!(&self.content, DesignContent::Alert(a) if a.uses_graphic())
    }

    /// True if this design uses any 4.1-only field and therefore requires schema 3, so a 4.0.x
    /// engine says "made by a newer Ferrocast" instead of refusing the entrance or silently
    /// dropping the loop: the quick text entrances or any `text_loop` on an alert look, and the
    /// quick entrances on a scene layer's text (4.0.x validation refuses them there).
    pub fn uses_v3_features(&self) -> bool {
        match &self.content {
            DesignContent::Alert(a) => a
                .events
                .values()
                .chain(a.platform_events.values().flat_map(|m| m.values()))
                .flat_map(|looks| &looks.variations)
                .any(|v| v.look.anim.text.is_new_in_4_1() || !v.look.anim.text_loop.is_none()),
            DesignContent::Theme(t) => t.scenes.iter().any(|s| layers_use_v3(&s.layers)),
            DesignContent::Scene(s) => layers_use_v3(&s.layers),
            DesignContent::Widget(w) => w.widget == WidgetKind::Label && config_uses_new_text_anim(&w.config),
        }
    }

    /// Returns `1` when compatible with Ferrocast 1.x–3.x, `2` when 4.0-only fields are used,
    /// `3` when 4.1-only fields are used, `4` when a streamer's alert draws a character, or `5`
    /// `5` when an alert look sets a non-default `text_width` or `text_lines`, or a scene, theme, or
    /// widget design carries active/non-empty `config.custom`, or `6` when an alert look carries
    /// `shadow_style`.
    pub fn required_schema(&self) -> u32 {
        if self.uses_v6_features() {
            6
        } else if self.uses_v5_features() {
            5
        } else if self.uses_v4_features() {
            4
        } else if self.uses_v3_features() {
            3
        } else if self.uses_v2_features() {
            2
        } else {
            SCHEMA
        }
    }

    /// The streamer's own copy: never built-in, never branded, never Pro, a fresh id. Every
    /// design the API creates passes through here, so the branding rule can't be skipped.
    pub fn into_user(mut self, id: String, origin: Origin, now: i64) -> Design {
        self.id = id;
        self.built_in = false;
        self.branded = false;
        self.pro = false;
        self.origin = origin;
        self.created_at = now;
        self.updated_at = now;
        self.schema = self.required_schema();
        // The characters stay (6 Dec: Duplicate & customise on Sparky keeps Sparky, editable);
        // only the small Ferrocast mark layers go.
        self.strip_brand_layers();
        self.schema = self.required_schema();
        self
    }

    /// Removes the Spark mark layers a built-in theme or scene carries.
    pub fn strip_brand_layers(&mut self) {
        let keep = |l: &Widget| !is_brand_layer(l);
        match &mut self.content {
            DesignContent::Theme(t) => t.scenes.iter_mut().for_each(|s| s.layers.retain(keep)),
            DesignContent::Scene(s) => s.layers.retain(keep),
            DesignContent::Alert(_) | DesignContent::Widget(_) => {}
        }
        if let DesignContent::Widget(w) = &mut self.content
            && let Some(obj) = w.style.as_object_mut()
        {
            obj.remove("brand");
        }
    }

    fn has_brand_layer(&self) -> bool {
        match &self.content {
            DesignContent::Theme(t) => t.scenes.iter().flat_map(|s| &s.layers).any(is_brand_layer),
            DesignContent::Scene(s) => s.layers.iter().any(is_brand_layer),
            DesignContent::Alert(_) | DesignContent::Widget(_) => false,
        }
    }

    /// Every media id from the library this design uses (not bundled `asset:` files).
    pub fn media_ids(&self) -> Vec<String> {
        const LAYER_MEDIA_KEYS: [&str; 5] = ["media", "alt_media", "poster", "on_show_media", "loop_media"];
        let mut out = Vec::new();
        let mut push = |r: Option<&str>| {
            if let Some(r) = r
                && !r.starts_with("asset:")
                && !out.iter().any(|x: &String| x == r)
            {
                out.push(r.to_string());
            }
        };
        let mut push_layer = |l: &Widget| {
            for key in LAYER_MEDIA_KEYS {
                push(l.config.get(key).and_then(serde_json::Value::as_str));
            }
        };
        match &self.content {
            DesignContent::Alert(a) => {
                for v in a
                    .events
                    .values()
                    .chain(a.platform_events.values().flat_map(|m| m.values()))
                    .flat_map(|e| &e.variations)
                {
                    push(v.look.media.media_ref.as_deref());
                    push(v.look.media.alt_ref.as_deref());
                    push(v.look.sound.media_ref.as_deref());
                }
            }
            DesignContent::Theme(t) => {
                for s in &t.scenes {
                    for l in &s.layers {
                        push_layer(l);
                    }
                }
            }
            DesignContent::Scene(s) => {
                for l in &s.layers {
                    push_layer(l);
                }
            }
            DesignContent::Widget(_) => {}
        }
        out
    }

    /// Replaces media ids (after an import copied the files under new ids). Ids not in
    /// `map` are left alone.
    pub fn remap_media(&mut self, map: &BTreeMap<String, String>) {
        const LAYER_MEDIA_KEYS: [&str; 5] = ["media", "alt_media", "poster", "on_show_media", "loop_media"];
        let swap = |r: &mut Option<String>| {
            if let Some(new) = r.as_ref().and_then(|old| map.get(old)) {
                *r = Some(new.clone());
            }
        };
        let swap_layer = |l: &mut Widget| {
            let Some(obj) = l.config.as_object_mut() else { return };
            for key in LAYER_MEDIA_KEYS {
                if let Some(new) =
                    obj.get(key).and_then(serde_json::Value::as_str).and_then(|old| map.get(old)).cloned()
                {
                    obj.insert(key.into(), serde_json::Value::String(new));
                }
            }
        };
        match &mut self.content {
            DesignContent::Alert(a) => {
                for v in a
                    .events
                    .values_mut()
                    .chain(a.platform_events.values_mut().flat_map(|m| m.values_mut()))
                    .flat_map(|e| &mut e.variations)
                {
                    swap(&mut v.look.media.media_ref);
                    swap(&mut v.look.media.alt_ref);
                    swap(&mut v.look.sound.media_ref);
                }
            }
            DesignContent::Theme(t) => t.scenes.iter_mut().flat_map(|s| &mut s.layers).for_each(swap_layer),
            DesignContent::Scene(s) => s.layers.iter_mut().for_each(swap_layer),
            DesignContent::Widget(_) => {}
        }
    }
}

fn validate_event_looks(base: &str, looks: &EventLooks) -> Check {
    if looks.variations.is_empty() || looks.variations.len() > MAX_VARIATIONS {
        return Err(format!("{base}: needs 1 to {MAX_VARIATIONS} looks."));
    }
    let defaults = looks.variations.iter().filter(|v| v.condition.is_none()).count();
    if defaults != 1 {
        return Err(format!("{base}: needs exactly one default look (a look without a condition)."));
    }
    let mut ids = std::collections::HashSet::new();
    for (i, v) in looks.variations.iter().enumerate() {
        let path = format!("{base}.variations[{i}]");
        if !is_slug(&v.id, 64) {
            return Err(format!("{path}.id: use letters, digits, dots, dashes or underscores."));
        }
        if !ids.insert(v.id.as_str()) {
            return Err(format!("{path}.id: two looks share the id \"{}\".", v.id));
        }
        let n = v.name.trim().chars().count();
        if n == 0 || n > 40 {
            return Err(format!("{path}.name: give the look a name of 1 to 40 characters."));
        }
        if v.weight > crate::alert::MAX_WEIGHT {
            return Err(format!("{path}.weight: use 0 to {}.", crate::alert::MAX_WEIGHT));
        }
        if let Some(c) = &v.condition {
            check_condition(&format!("{path}.condition"), c, 0)?;
        }
        v.look.validate(&format!("{path}.look"))?;
    }
    Ok(())
}

impl AlertContent {
    /// True when any look draws one of the app's own characters (`MediaKind::Graphic`).
    pub fn uses_graphic(&self) -> bool {
        self.events
            .values()
            .chain(self.platform_events.values().flat_map(|m| m.values()))
            .flat_map(|e| &e.variations)
            .any(|v| v.look.media.kind == MediaKind::Graphic)
    }

    fn canonicalize(&mut self) -> Check {
        for (key, looks) in &mut self.events {
            let base = format!("content.events.{}", key.key());
            for (i, v) in looks.variations.iter_mut().enumerate() {
                v.look.canonicalize(&format!("{base}.variations[{i}].look"))?;
            }
        }
        for (platform, map) in &mut self.platform_events {
            for (key, looks) in map {
                let base = format!("content.platform_events.{}.{}", platform.key(), key.key());
                for (i, v) in looks.variations.iter_mut().enumerate() {
                    v.look.canonicalize(&format!("{base}.variations[{i}].look"))?;
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Check {
        if self.events.is_empty() && self.platform_events.values().all(BTreeMap::is_empty) {
            return Err("content.events: add a look for at least one event.".into());
        }
        for (key, looks) in &self.events {
            let base = format!("content.events.{}", key.key());
            validate_event_looks(&base, looks)?;
        }
        for (platform, map) in &self.platform_events {
            if matches!(platform, Platform::Facebook | Platform::Ferrocast) {
                return Err(format!(
                    "content.platform_events.{}: that platform doesn't have stream alerts.",
                    platform.key()
                ));
            }
            for (key, looks) in map {
                let base = format!("content.platform_events.{}.{}", platform.key(), key.key());
                validate_event_looks(&base, looks)?;
            }
        }
        Ok(())
    }
}

/// True when a scene layer uses a 4.0-only value 3.8.x validation refuses.
fn layers_use_v2(layers: &[Widget]) -> bool {
    layers.iter().filter(|w| w.kind == WidgetKind::Layer).any(|w| {
        w.config.get("countdown_look").and_then(|v| v.as_str()) == Some("roll")
            || w.config.pointer("/anim/loop").and_then(|v| v.as_str()) == Some("drift")
    })
}

/// True when a widget config carries `config.custom` that is enabled or has non-empty `html`/`css`.
fn config_uses_custom(config: &serde_json::Value) -> bool {
    let Some(custom) = config.get("custom").and_then(serde_json::Value::as_object) else {
        return false;
    };
    let enabled = custom.get("enabled").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let has_html = custom.get("html").and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty());
    let has_css = custom.get("css").and_then(serde_json::Value::as_str).is_some_and(|s| !s.is_empty());
    enabled || has_html || has_css
}

/// True when a widget config names a 4.1-only text entrance or a `text_loop`.
fn config_uses_new_text_anim(config: &serde_json::Value) -> bool {
    let anim = config.get("text_anim").and_then(|v| v.as_str());
    let looped = config.get("text_loop").and_then(|v| v.as_str());
    anim.is_some_and(|a| ["fade_up", "zoom_in", "flip_in", "slide_in", "word_rise"].contains(&a))
        || looped.is_some_and(|l| l != "none")
}

/// True when a scene's layers use a 4.1-only entrance that 4.0.x validation refuses: a text
/// layer's `text_anim`, or a live label's (4.0.x checks both lists).
fn layers_use_v3(layers: &[Widget]) -> bool {
    layers.iter().any(|w| match w.kind {
        WidgetKind::Layer => {
            w.config.get("type").and_then(|v| v.as_str()) == Some("text") && config_uses_new_text_anim(&w.config)
        }
        WidgetKind::Label => config_uses_new_text_anim(&w.config),
        _ => false,
    })
}

fn condition_uses_v2(c: &Condition) -> bool {
    match c {
        Condition::TierIs { .. } => true,
        Condition::All { of } | Condition::Any { of } => of.iter().any(condition_uses_v2),
        _ => false,
    }
}

fn check_condition(path: &str, c: &Condition, depth: usize) -> Check {
    if depth > 4 {
        return Err(format!("{path}: conditions can be nested at most 4 deep."));
    }
    match c {
        Condition::AmountAtLeast { value, currency } | Condition::AmountBelow { value, currency } => {
            if !value.is_finite() || *value < 0.0 || *value > 1e12 {
                return Err(format!("{path}.value: must be a number from 0 up."));
            }
            if let Some(cur) = currency
                && !(cur.len() == 3 && cur.bytes().all(|b| b.is_ascii_alphabetic()))
            {
                return Err(format!("{path}.currency: use a 3-letter currency code like INR."));
            }
        }
        Condition::TierAtLeast { tier } | Condition::TierIs { tier } => {
            within(&format!("{path}.tier"), *tier, 1, 3, "")?
        }
        Condition::MonthsAtLeast { months } => within(&format!("{path}.months"), *months, 0, 1200, " months")?,
        Condition::MessageContains { text } => {
            if text.chars().count() > 100 {
                return Err(format!("{path}.text: can be up to 100 characters."));
            }
        }
        Condition::All { of } | Condition::Any { of } => {
            if of.is_empty() || of.len() > 10 {
                return Err(format!("{path}.of: combine 1 to 10 conditions."));
            }
            for (i, inner) in of.iter().enumerate() {
                check_condition(&format!("{path}.of[{i}]"), inner, depth + 1)?;
            }
        }
        Condition::PlatformIs { .. } | Condition::IsGifted | Condition::HasMessage => {}
    }
    Ok(())
}

impl ShadowStyle {
    fn validate(&self, path: &str) -> Check {
        color(&format!("{path}.color"), &self.color)?;
        within(&format!("{path}.opacity"), u32::from(self.opacity), 0, 100, "")?;
        within_f_unit(&format!("{path}.blur"), self.blur, 0.0, 40.0, " px")?;
        within_f_unit(&format!("{path}.distance"), self.distance, 0.0, 40.0, " px")?;
        within(&format!("{path}.angle"), u32::from(self.angle), 0, 359, " degrees")
    }
}

impl AlertLook {
    fn validate(&self, path: &str) -> Check {
        within(&format!("{path}.media_size"), self.media_size, 24, 480, " px")?;
        match self.media.kind {
            MediaKind::Image | MediaKind::Video => {
                let r = self
                    .media
                    .media_ref
                    .as_deref()
                    .ok_or_else(|| format!("{path}.media.ref: pick the picture or video to show."))?;
                media_ref(&format!("{path}.media.ref"), r)?;
            }
            MediaKind::None | MediaKind::Emblem => {
                if let Some(r) = &self.media.media_ref {
                    media_ref(&format!("{path}.media.ref"), r)?;
                }
            }
            MediaKind::Graphic => {
                if let Some(r) = &self.media.media_ref {
                    media_ref(&format!("{path}.media.ref"), r)?;
                }
                match self.media.graphic.as_deref() {
                    Some(g) if GRAPHIC_IDS.contains(&g) => {}
                    Some(g) => {
                        return Err(format!(
                            "{path}.media.graphic: \"{}\" isn't one of Ferrocast's characters.",
                            g.chars().take(40).collect::<String>()
                        ));
                    }
                    None => return Err(format!("{path}.media.graphic: pick the character to show.")),
                }
            }
        }
        if self.media.kind != MediaKind::Graphic && self.media.graphic.is_some() {
            return Err(format!("{path}.media.graphic: only the Character picture takes one."));
        }
        if let Some(r) = &self.media.alt_ref {
            if self.media.kind != MediaKind::Video {
                return Err(format!("{path}.media.alt_ref: a Mac copy is only for a video."));
            }
            media_ref(&format!("{path}.media.alt_ref"), r)?;
        }
        let o = &self.offsets;
        for (name, v) in [("text_x", o.text_x), ("text_y", o.text_y), ("media_x", o.media_x), ("media_y", o.media_y)] {
            within(&format!("{path}.offsets.{name}"), v, -400, 400, " px")?;
        }
        template(&format!("{path}.title"), &self.title, MAX_TITLE)?;
        template(&format!("{path}.body"), &self.body, MAX_BODY)?;
        within(
            &format!("{path}.text_lines"),
            u32::from(self.text_lines),
            u32::from(MIN_TEXT_LINES),
            u32::from(MAX_TEXT_LINES),
            "",
        )?;
        font_family(&format!("{path}.font.family"), &self.font.family)?;
        within(&format!("{path}.font.size"), self.font.size, 10, 160, " px")?;
        within(&format!("{path}.font.weight"), self.font.weight, 100, 900, "")?;
        within_f(&format!("{path}.font.letter_spacing"), self.font.letter_spacing, -0.2, 0.5)?;
        let c = &self.colors;
        for (name, v) in [
            ("text", &c.text),
            ("highlight", &c.highlight),
            ("plate", &c.plate),
            ("accent", &c.accent),
            ("outline", &c.outline),
        ] {
            color(&format!("{path}.colors.{name}"), v)?;
        }
        within_f(&format!("{path}.outline"), self.outline, 0.0, 12.0)?;
        if let Some(s) = &self.shadow_style {
            s.validate(&format!("{path}.shadow_style"))?;
        }
        within(&format!("{path}.anim.in_ms"), self.anim.in_ms, 0, 3000, " ms")?;
        within(&format!("{path}.anim.out_ms"), self.anim.out_ms, 0, 3000, " ms")?;
        within(&format!("{path}.anim.text_delay_ms"), self.anim.text_delay_ms, 0, 10_000, " ms")?;
        self.motion.validate(&format!("{path}.motion"))?;
        if let Some(r) = &self.sound.media_ref {
            media_ref(&format!("{path}.sound.ref"), r)?;
        }
        within(&format!("{path}.sound.volume"), self.sound.volume, 0, 100, "")?;
        if !(MIN_DURATION_MS..=MAX_DURATION_MS).contains(&self.duration_ms) {
            return Err(format!("{path}.duration_ms: an alert stays 1 to 60 seconds."));
        }
        if self.anim.in_ms.saturating_add(self.anim.out_ms) >= self.duration_ms {
            return Err(format!("{path}.duration_ms: leave time to read it between coming in and going out."));
        }
        if !self.tts.min_amount.is_finite() || self.tts.min_amount < 0.0 || self.tts.min_amount > 1e9 {
            return Err(format!("{path}.tts.min_amount: must be a number from 0 up."));
        }
        check_css(&format!("{path}.css"), &self.css)
    }

    fn canonicalize(&mut self, path: &str) -> Check {
        self.validate(path)?;
        self.css = check_css_canonical(&format!("{path}.css"), &self.css)?;
        Ok(())
    }
}

impl ThemeContent {
    fn canonicalize(&mut self) -> Check {
        self.validate()?;
        for (i, s) in self.scenes.iter_mut().enumerate() {
            s.canonicalize(&format!("content.scenes[{i}]"))?;
        }
        Ok(())
    }

    fn validate(&self) -> Check {
        if self.scenes.is_empty() || self.scenes.len() > MAX_SCENES {
            return Err(format!("content.scenes: a theme has 1 to {MAX_SCENES} scenes."));
        }
        let mut keys = std::collections::HashSet::new();
        for (i, s) in self.scenes.iter().enumerate() {
            if !keys.insert(s.key.as_str()) {
                return Err(format!("content.scenes[{i}].key: two scenes are both \"{}\".", s.key));
            }
            s.validate(&format!("content.scenes[{i}]"))?;
        }
        if let Some(a) = &self.alert_design
            && !is_slug(a, 80)
        {
            return Err("content.alert_design: that isn't a design id.".into());
        }
        Ok(())
    }
}

impl Scene {
    fn validate(&self, path: &str) -> Check {
        let custom = self
            .key
            .strip_prefix("custom_")
            .is_some_and(|n| !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()));
        if !SCENE_KEYS.contains(&self.key.as_str()) && !custom {
            return Err(format!("{path}.key: use one of {} (or custom_1 to custom_999).", SCENE_KEYS.join(", ")));
        }
        let n = self.name.trim().chars().count();
        if n == 0 || n > 40 {
            return Err(format!("{path}.name: give the scene a name of 1 to 40 characters."));
        }
        if let Some(bg) = &self.background {
            color(&format!("{path}.background"), bg)?;
        }
        let as_overlay = self.as_overlay("scene", None);
        as_overlay.validate().map_err(|e| format!("{path}.layers: {e}."))
    }

    fn canonicalize(&mut self, path: &str) -> Check {
        self.validate(path)?;
        let mut as_overlay = self.as_overlay("scene", None);
        as_overlay.canonicalize().map_err(|e| format!("{path}.layers: {e}."))?;
        self.layers = as_overlay.widgets;
        Ok(())
    }

    /// The overlay this scene becomes (also how its layers are checked).
    pub fn as_overlay(&self, id: &str, design: Option<crate::overlay::DesignRef>) -> Overlay {
        Overlay {
            id: id.into(),
            name: self.name.clone(),
            token: String::new(),
            width: self.width,
            height: self.height,
            widgets: self.layers.clone(),
            updated_at: 0,
            design,
        }
    }
}

impl WidgetContent {
    fn validate(&self) -> Check {
        if self.widget == WidgetKind::Layer {
            return Err("content.widget: a widget design styles a live widget, not a layer.".into());
        }
        within("content.w", self.w, 40, 1920, " px")?;
        within("content.h", self.h, 20, 1080, " px")?;
        if !self.config.is_object() || self.config.get("style").is_some() {
            return Err("content.config: must be the widget's settings, without its style.".into());
        }
        if serde_json::to_string(&self.config).map(|s| s.len()).unwrap_or(usize::MAX) > 16 * 1024 {
            return Err("content.config: the settings are too big.".into());
        }
        layer::validate_widget_style(&self.style).map_err(|e| e.replacen("config.style", "content.style", 1))?;
        crate::overlay::validate_widget_config(self.widget, &self.config)
            .map_err(|e| e.replacen("config.", "content.config.", 1))
    }

    fn canonicalize(&mut self) -> Check {
        self.validate()?;
        crate::overlay::canonicalize_widget_config(self.widget, &mut self.config)
            .map_err(|e| e.replacen("config.", "content.config.", 1))?;
        if serde_json::to_string(&self.config).map(|s| s.len()).unwrap_or(usize::MAX) > 16 * 1024 {
            return Err("content.config: the settings are too big.".into());
        }
        Ok(())
    }

    /// The widget config with the style folded in, as an overlay stores it.
    pub fn config_with_style(&self, design_id: &str, branded: bool) -> serde_json::Value {
        let mut cfg = self.config.clone();
        if let Some(obj) = cfg.as_object_mut() {
            obj.insert("style".into(), self.style.clone());
            obj.insert("design_id".into(), serde_json::Value::String(design_id.into()));
            obj.insert("branded".into(), serde_json::Value::Bool(branded));
        }
        cfg
    }
}

/// A layer that draws the Spark mark of a built-in design.
pub fn is_brand_layer(l: &Widget) -> bool {
    l.kind == WidgetKind::Layer && l.config.get("type").and_then(serde_json::Value::as_str) == Some("brand")
}

// ------------------------------------------------------------------------------- render

/// What the overlay gets with an alert that uses a design: the look itself plus the text
/// already split into highlighted runs (the name, the amount).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertDesignView {
    pub design_id: String,
    pub variation_id: String,
    pub event_key: EventKey,
    pub branded: bool,
    pub look: AlertLook,
    pub title_parts: Vec<TextPart>,
    pub body_parts: Vec<TextPart>,
    /// How hard the alert lands when the look's `motion.by_amount` is on (`intensity_of`).
    #[serde(default = "one")]
    pub intensity: f32,
}

fn one() -> f32 {
    1.0
}

/// How hard a "Bigger tips hit harder" alert lands: 1 for a usual amount, down to 0.6 for a
/// tenth of it and up to 2 for a hundred times it. Money is compared with a usual tip in its
/// own currency, Bits, KICKs and Jewels with 500, a batch of gifts with 5. Other events
/// (follows, subs, raids) are 1.
pub fn intensity_of(event: &Event) -> f32 {
    let (amount, usual) = match &event.kind {
        EventKind::Tip { money, .. } | EventKind::PaidMessage { money, .. } => {
            (money.major(), usual_tip(&money.currency))
        }
        EventKind::PlatformGift { value, .. } => (value.amount as f64, 500.0),
        EventKind::GiftBatch { count, .. } => (f64::from(*count), 5.0),
        _ => return 1.0,
    };
    intensity_for(amount / usual)
}

/// `intensity_of` for an amount `ratio` times the usual one.
pub fn intensity_for(ratio: f64) -> f32 {
    if !ratio.is_finite() || ratio <= 0.0 {
        return 1.0;
    }
    let l = ratio.log10();
    let k = if l >= 0.0 { 1.0 + 0.5 * l } else { 1.0 + 0.4 * l };
    k.clamp(0.6, 2.0) as f32
}

/// A usual tip in major units: about five US dollars, rounded to what people send.
fn usual_tip(currency: &str) -> f64 {
    match currency.to_ascii_uppercase().as_str() {
        "INR" => 500.0,
        "JPY" => 700.0,
        "KRW" => 7000.0,
        "IDR" => 80_000.0,
        "VND" => 120_000.0,
        "PHP" => 250.0,
        "PKR" => 1400.0,
        "BDT" => 600.0,
        "THB" => 170.0,
        "TWD" => 160.0,
        "HUF" => 1800.0,
        "CZK" => 110.0,
        "TRY" => 170.0,
        "RUB" => 450.0,
        "MXN" => 90.0,
        "BRL" => 25.0,
        "ARS" => 5000.0,
        "CLP" => 4500.0,
        "COP" => 20_000.0,
        "ZAR" => 90.0,
        "NGN" => 7500.0,
        _ => 5.0,
    }
}

/// Variables shown in the highlight colour.
pub const HIGHLIGHT_VARS: [&str; 8] =
    ["name", "amount", "value", "count", "count_text", "viewers", "viewers_text", "reward"];

/// The look a design gives `event`: its own look (or the plainer one it falls back to), and
/// in it the highest-priority matching variation, else the default.
pub fn pick<'a>(design: &'a Design, event: &Event) -> Option<(EventKey, &'a DesignVariation)> {
    pick_with(design, event, &mut crate::alert::Rng::from_clock())
}

/// [`pick`] with the generator that settles a tie by weight (a test can seed it).
pub fn pick_with<'a>(
    design: &'a Design,
    event: &Event,
    rng: &mut crate::alert::Rng,
) -> Option<(EventKey, &'a DesignVariation)> {
    let DesignContent::Alert(a) = &design.content else { return None };
    let key = event_key(event)?;
    let plat = a.platform_events.get(&event.platform);
    let looks = key
        .fallbacks()
        .iter()
        .find_map(|k| plat.and_then(|m| m.get(k)))
        .or_else(|| key.fallbacks().iter().find_map(|k| a.events.get(k)))?;
    let matching: Vec<&DesignVariation> =
        looks.variations.iter().filter(|v| v.condition.as_ref().is_some_and(|c| c.matches(event))).collect();
    let top = matching.iter().map(|v| v.priority).max();
    // The first of the highest priority, as before; looks the streamer gave a chance share the
    // alerts by it (all at the default: the first, so existing designs play as they did).
    let tied: Vec<&DesignVariation> = matching.into_iter().filter(|v| Some(v.priority) == top).collect();
    let best = match tied.as_slice() {
        [] => None,
        [only] => Some(*only),
        _ if tied.iter().all(|v| v.weight == 1) => Some(tied[0]),
        _ => Some(pick_by_weight(&tied, rng)),
    };
    best.or_else(|| looks.variations.iter().find(|v| v.condition.is_none())).map(|v| (key, v))
}

/// One of `tied` by weight. A zero weight is never chosen while another has weight; when all
/// are zero they are equally likely (an alert is never dropped over a weight of 0).
fn pick_by_weight<'a>(tied: &[&'a DesignVariation], rng: &mut crate::alert::Rng) -> &'a DesignVariation {
    let total: u64 = tied.iter().map(|v| u64::from(v.weight)).sum();
    if total == 0 {
        return tied[rng.below(tied.len() as u64) as usize];
    }
    let mut roll = rng.below(total);
    for v in tied {
        let w = u64::from(v.weight);
        if roll < w {
            return v;
        }
        roll -= w;
    }
    tied[tied.len() - 1]
}

/// Whether the look lets text-to-speech read this event's message (the TTS policy still
/// decides on top of this).
pub fn allows_tts(look: &AlertLook, event: &Event) -> bool {
    look.tts.enabled && paid_amount(event).is_none_or(|a| a >= look.tts.min_amount)
}

/// What the TTS minimum compares against: money (major units) or Bits/KICKs. Sub months,
/// raid viewers and gift counts aren't amounts someone paid, so they're never held back.
fn paid_amount(event: &Event) -> Option<f64> {
    match &event.kind {
        EventKind::Tip { .. } | EventKind::PaidMessage { .. } | EventKind::PlatformGift { .. } => {
            amount_of(event, None)
        }
        _ => None,
    }
}

/// Fills `alert` (already rendered from the rule) with the design's look: text from the
/// look's templates, its media, sound, length and CSS.
pub fn render_onto(alert: &mut RenderedAlert, design: &Design, key: EventKey, v: &DesignVariation, event: &Event) {
    // A rule's custom HTML/CSS look is the streamer's explicit choice for this alert: the
    // overlay would draw the design over it, so the design stays off (as the editor preview shows).
    if alert.custom.is_some() {
        return;
    }
    let vars = event_vars(event);
    let parts = |src: &str| {
        Template::parse(&with_plurals(src))
            .map(|t| t.render_parts(&vars, &HIGHLIGHT_VARS))
            .unwrap_or_else(|_| vec![TextPart { text: src.to_string(), hl: false }])
    };
    let join = |p: &[TextPart]| p.iter().map(|t| t.text.as_str()).collect::<String>();
    let look = &v.look;
    let title_parts = parts(&look.title);
    let body_parts = parts(&look.body);
    alert.title = join(&title_parts);
    alert.body = join(&body_parts);
    let user_media = |r: &Option<String>| r.clone().filter(|r| !r.starts_with("asset:"));
    alert.image = match look.media.kind {
        MediaKind::Image | MediaKind::Video => user_media(&look.media.media_ref),
        MediaKind::None | MediaKind::Emblem | MediaKind::Graphic => None,
    };
    alert.sound = user_media(&look.sound.media_ref);
    alert.volume = look.sound.volume.min(100);
    alert.duration_ms = look.duration_ms.clamp(MIN_DURATION_MS, MAX_DURATION_MS);
    alert.layout = "design".into();
    let safe_css = layer::render_safe_css(&look.css);
    let mut view_look = look.clone();
    view_look.css = safe_css.clone();
    alert.css = safe_css;
    alert.design = Some(AlertDesignView {
        design_id: design.id.clone(),
        variation_id: v.id.clone(),
        event_key: key,
        branded: design.branded,
        look: view_look,
        title_parts,
        body_parts,
        intensity: intensity_of(event),
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::alert::{AlertRule, Variation, render, select};
    use crate::event::{Millis, Origin as EventOrigin};
    use crate::money::{Money, PlatformValue};
    use crate::sample::{any_sample, sample};
    use serde_json::json;

    #[test]
    fn ability_slugs_and_supported_set_are_checked() {
        for ok in SUPPORTED_ABILITIES {
            assert!(valid_ability_slug(ok), "{ok}");
            assert!(supported_ability(ok), "{ok}");
        }
        assert!(valid_ability_slug("character.data.v1"));
        assert!(!supported_ability("character.data.v1"));
        for bad in ["", "Bad.Cap", "has space", "a/b", &"x".repeat(41)] {
            assert!(!valid_ability_slug(bad), "{bad}");
            assert!(!supported_ability(bad), "{bad}");
        }
    }

    #[test]
    fn a_removed_built_in_alert_plays_as_the_default_and_nothing_else_changes() {
        let has = |i: &str| i == "builtin.sparky-cheers";
        assert_eq!(live_alert_id("builtin.molten-plate", true, has), DEFAULT_ALERT);
        assert_eq!(live_alert_id("builtin.sparky-cheers", true, has), "builtin.sparky-cheers");
        // Before the app has read its built-ins nothing is known: nothing is replaced.
        assert_eq!(live_alert_id("builtin.sparky-cheers", false, |_| false), "builtin.sparky-cheers");
        // The streamer's own designs are never mapped.
        assert_eq!(live_alert_id("01hzownid", true, |_| false), "01hzownid");
    }

    #[test]
    fn every_built_in_sound_id_reads_and_writes_back() {
        for id in [
            "none",
            "sparkle",
            "glint",
            "cascade",
            "bloom",
            "lift",
            "tally",
            "halo",
            "droplet",
            "kalimba",
            "marimba",
            "glow",
            "ember",
            "pebble",
            "feather",
            "hearth",
            "wink",
            "sparkle_classic",
            // retired in 1.1, still valid in saved designs
            "chime",
            "coin",
            "whoosh",
            "boing",
            "bass",
        ] {
            let s: BuiltinSound = serde_json::from_value(serde_json::json!(id)).expect(id);
            assert_eq!(serde_json::to_value(s).unwrap(), serde_json::json!(id));
        }
        assert!(serde_json::from_value::<BuiltinSound>(serde_json::json!("airhorn")).is_err());
    }

    pub(crate) fn look(title: &str) -> AlertLook {
        AlertLook {
            frame: Frame::Plate,
            layout: Layout::Above,
            media: MediaSlot { kind: MediaKind::Emblem, media_ref: None, alt_ref: None, graphic: None },
            media_size: 150,
            offsets: Offsets::default(),
            title: title.into(),
            body: "{message}".into(),
            text_width: TextWidth::Normal,
            text_lines: DEFAULT_TEXT_LINES,
            font: Font {
                family: "Bricolage Grotesque".into(),
                source: FontSource::Bundled,
                size: 42,
                weight: 800,
                uppercase: false,
                italic: false,
                letter_spacing: 0.0,
            },
            colors: Colors {
                text: "#eef0f4".into(),
                highlight: "#ffa424".into(),
                plate: "#101216".into(),
                accent: "#33d4ff".into(),
                outline: "#07080a".into(),
            },
            plate: true,
            shadow: Shadow::Soft,
            shadow_style: None,
            outline: 0.0,
            anim: Anim {
                enter: AnimIn::Magnet,
                exit: AnimOut::Sink,
                text: TextAnim::Wave,
                text_loop: TextLoop::None,
                in_ms: 650,
                out_ms: 450,
                text_delay_ms: 300,
            },
            motion: Motion::default(),
            sound: Sound { media_ref: None, builtin: BuiltinSound::Chime, volume: 70 },
            duration_ms: 6000,
            tts: Tts { enabled: true, min_amount: 0.0 },
            brand: BrandSpot::Corner,
            css: String::new(),
        }
    }

    pub(crate) fn alert_design(id: &str) -> Design {
        let mut events = BTreeMap::new();
        for key in BASE_EVENT_KEYS {
            events.insert(
                key,
                EventLooks {
                    variations: vec![DesignVariation {
                        id: format!("{}-0", key.key()),
                        name: "Every one".into(),
                        condition: None,
                        priority: 0,
                        weight: 1,
                        look: look("{name} did a thing"),
                    }],
                },
            );
        }
        Design {
            schema: SCHEMA,
            id: id.into(),
            name: "Molten plate".into(),
            description: String::new(),
            tags: Tags { style: StyleTag::Bold, motion: MotionTag::Smooth },
            pro: false,
            built_in: false,
            branded: false,
            origin: Origin { kind: OriginKind::Scratch, from: None, source: None },
            content: DesignContent::Alert(AlertContent { events, platform_events: BTreeMap::new() }),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn live(kind: &str, p: Platform) -> Event {
        let mut e = sample(kind, p, Millis(0)).unwrap();
        e.origin = EventOrigin::Live;
        e
    }

    #[test]
    fn json_shape_is_kind_plus_content() {
        let d = alert_design("d1");
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["kind"], "alert");
        assert!(v["content"]["events"]["follow"]["variations"][0]["look"]["anim"]["in"] == "magnet");
        assert_eq!(v["origin"]["type"], "scratch");
        let back: Design = serde_json::from_value(v).unwrap();
        assert_eq!(back, d);
        d.validate().unwrap();
    }

    #[test]
    fn events_map_to_finer_keys_and_fall_back() {
        assert_eq!(event_key(&live("follow", Platform::Twitch)), Some(EventKey::Follow));
        let mut sub = live("subscription", Platform::Twitch);
        assert_eq!(event_key(&sub), Some(EventKey::Resub), "the sample is 6 months");
        if let EventKind::Subscription { months, .. } = &mut sub.kind {
            *months = 1;
        }
        assert_eq!(event_key(&sub), Some(EventKey::Sub));
        assert_eq!(event_key(&live("subscription", Platform::Youtube)), Some(EventKey::Member));
        assert_eq!(event_key(&live("platform_gift", Platform::Twitch)), Some(EventKey::Bits));
        let mut kicks = live("platform_gift", Platform::Twitch);
        if let EventKind::PlatformGift { value, .. } = &mut kicks.kind {
            *value = PlatformValue { unit: ValueUnit::Kicks, amount: 100 };
        }
        assert_eq!(event_key(&kicks), Some(EventKey::Kicks));
        assert_eq!(event_key(&any_sample("paid_message", Millis(0)).unwrap()), Some(EventKey::Superchat));
        assert_eq!(event_key(&any_sample("raid", Millis(0)).unwrap()), Some(EventKey::Raid));
        assert_eq!(event_key(&any_sample("reward_redemption", Millis(0)).unwrap()), Some(EventKey::Redeem));
        assert_eq!(event_key(&any_sample("gift_batch", Millis(0)).unwrap()), Some(EventKey::Gift));

        // A design with only a sub look still covers resubs and members.
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.retain(|k, _| *k == EventKey::Sub || *k == EventKey::Tip);
        }
        assert_eq!(pick(&d, &live("subscription", Platform::Youtube)).unwrap().1.id, "sub-0");
        assert_eq!(pick(&d, &any_sample("paid_message", Millis(0)).unwrap()).unwrap().1.id, "tip-0");
        assert!(pick(&d, &live("follow", Platform::Twitch)).is_none(), "no look: the rule's own look plays");
    }

    fn tip_with_weights(weights: &[u32]) -> (Design, Event) {
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            let tip = a.events.get_mut(&EventKey::Tip).unwrap();
            let base = tip.variations[0].clone();
            tip.variations.clear();
            tip.variations.push(DesignVariation {
                id: "default".into(),
                name: "Default".into(),
                condition: None,
                ..base.clone()
            });
            for (i, w) in weights.iter().enumerate() {
                tip.variations.push(DesignVariation {
                    id: format!("w{i}"),
                    name: format!("Look {i}"),
                    condition: Some(Condition::HasMessage),
                    priority: 5,
                    weight: *w,
                    ..base.clone()
                });
            }
        }
        let mut e = any_sample("tip", Millis(0)).unwrap();
        if let EventKind::Tip { message, .. } = &mut e.kind {
            *message = Some("hello".into());
        }
        (d, e)
    }

    fn picks(d: &Design, e: &Event, seed: u64, n: u32) -> BTreeMap<String, u32> {
        let mut rng = crate::alert::Rng::seeded(seed);
        let mut out = BTreeMap::new();
        for _ in 0..n {
            *out.entry(pick_with(d, e, &mut rng).unwrap().1.id.clone()).or_insert(0) += 1;
        }
        out
    }

    #[test]
    fn a_look_weight_shapes_the_pick_among_equal_priority_looks() {
        let (d, e) = tip_with_weights(&[1, 3]);
        let c = picks(&d, &e, 7, 20_000);
        let (a, b) = (c["w0"] as f64, c["w1"] as f64);
        assert!((b / a - 3.0).abs() < 0.3, "{c:?}");
        assert!(!c.contains_key("default"));
    }

    #[test]
    fn equal_default_weights_keep_the_first_look_as_before() {
        let (d, e) = tip_with_weights(&[1, 1]);
        assert_eq!(picks(&d, &e, 3, 200), BTreeMap::from([("w0".to_string(), 200)]));
    }

    #[test]
    fn a_zero_weight_is_never_picked_beside_a_weighted_look_and_all_zero_still_alerts() {
        let (d, e) = tip_with_weights(&[0, 2, 0]);
        assert_eq!(picks(&d, &e, 1, 500), BTreeMap::from([("w1".to_string(), 500)]));
        let (d, e) = tip_with_weights(&[0, 0]);
        let c = picks(&d, &e, 3, 2_000);
        assert!(c["w0"] > 800 && c["w1"] > 800, "{c:?}");
    }

    #[test]
    fn weight_never_beats_a_higher_priority() {
        let (mut d, e) = tip_with_weights(&[1, 1]);
        if let DesignContent::Alert(a) = &mut d.content {
            let v = &mut a.events.get_mut(&EventKey::Tip).unwrap().variations[2];
            v.priority = 9;
            v.weight = 0;
        }
        assert_eq!(picks(&d, &e, 5, 100), BTreeMap::from([("w1".to_string(), 100)]));
    }

    #[test]
    fn the_default_weight_is_never_written_and_old_files_still_load() {
        let (d, _) = tip_with_weights(&[1, 4]);
        let value = serde_json::to_value(&d).unwrap();
        let looks = value["content"]["events"]["tip"]["variations"].as_array().unwrap();
        // default look and the weight-1 look carry no key; the weight-4 look does.
        assert!(looks[0].get("weight").is_none());
        assert!(looks[1].get("weight").is_none());
        assert_eq!(looks[2]["weight"], 4);
        let back: Design = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(back, d);
        // A 4.1 file has no weight field at all.
        let mut old = value;
        old["content"]["events"]["tip"]["variations"][2].as_object_mut().unwrap().remove("weight");
        let loaded: Design = serde_json::from_value(old).unwrap();
        let DesignContent::Alert(a) = &loaded.content else { panic!() };
        assert!(a.events[&EventKey::Tip].variations.iter().all(|v| v.weight == 1));
    }

    #[test]
    fn a_weight_above_the_limit_is_refused() {
        let (mut d, _) = tip_with_weights(&[1, 1]);
        d.validate().unwrap();
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.get_mut(&EventKey::Tip).unwrap().variations[1].weight = crate::alert::MAX_WEIGHT + 1;
        }
        assert!(d.validate().unwrap_err().to_string().contains("weight"));
    }

    #[test]
    fn variations_pick_like_rules_do() {
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            let tip = a.events.get_mut(&EventKey::Tip).unwrap();
            let mut big = tip.variations[0].clone();
            big.id = "big".into();
            big.name = "Big tips".into();
            big.priority = 5;
            big.condition = Some(Condition::AmountAtLeast { value: 1000.0, currency: Some("INR".into()) });
            let mut huge = big.clone();
            huge.id = "huge".into();
            huge.priority = 9;
            huge.condition = Some(Condition::AmountAtLeast { value: 5000.0, currency: None });
            tip.variations.extend([big, huge]);
        }
        d.validate().unwrap();
        let tip_of = |minor: i64| {
            let mut e = any_sample("tip", Millis(0)).unwrap();
            if let EventKind::Tip { money, .. } = &mut e.kind {
                *money = Money::new(minor, "INR");
            }
            e
        };
        assert_eq!(pick(&d, &tip_of(50_000)).unwrap().1.id, "tip-0");
        assert_eq!(pick(&d, &tip_of(150_000)).unwrap().1.id, "big");
        assert_eq!(pick(&d, &tip_of(900_000)).unwrap().1.id, "huge");
    }

    #[test]
    fn rendering_fills_text_parts_media_and_keeps_viewer_text_plain() {
        let rules = crate::alert::default_rules();
        let mut e = any_sample("tip", Millis(0)).unwrap();
        if let EventKind::Tip { actor, message, .. } = &mut e.kind {
            actor.display_name = "<img src=x onerror=alert(1)>".into();
            *message = Some("{name} lol".into());
        }
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a1", rule, var, &e);
        let mut d = alert_design("d9");
        d.branded = true;
        d.built_in = true;
        if let DesignContent::Alert(c) = &mut d.content {
            let l = &mut c.events.get_mut(&EventKey::Tip).unwrap().variations[0].look;
            l.title = "{name} tipped {amount}!".into();
            l.media = MediaSlot {
                kind: MediaKind::Image,
                media_ref: Some("asset:alerts/coin.png".into()),
                alt_ref: None,
                graphic: None,
            };
            l.sound = Sound { media_ref: Some("01hzsound".into()), builtin: BuiltinSound::Coin, volume: 55 };
            l.duration_ms = 999_999;
        }
        let (key, v) = pick(&d, &e).unwrap();
        render_onto(&mut a, &d, key, v, &e);
        let view = a.design.as_ref().unwrap();
        assert_eq!(a.title, "<img src=x onerror=alert(1)> tipped ₹500!");
        assert_eq!(view.title_parts[0], TextPart { text: "<img src=x onerror=alert(1)>".into(), hl: true });
        assert_eq!(view.title_parts[1], TextPart { text: " tipped ".into(), hl: false });
        assert_eq!(view.title_parts[2], TextPart { text: "₹500".into(), hl: true });
        assert_eq!(a.body, "{name} lol", "a viewer's message is never a template");
        assert_eq!(a.image, None, "bundled art travels in the look, not as a media id");
        assert_eq!(a.sound.as_deref(), Some("01hzsound"));
        assert_eq!(a.volume, 55);
        assert_eq!(a.duration_ms, MAX_DURATION_MS);
        assert_eq!(a.layout, "design");
        assert!(view.branded);
        assert_eq!(view.event_key, EventKey::Tip);
        // The view survives the alert queue's JSON round trip.
        let back: RenderedAlert = serde_json::from_value(serde_json::to_value(&a).unwrap()).unwrap();
        assert_eq!(back, a);
        // Old alerts in a saved queue (no `design` key) still load.
        let mut old = serde_json::to_value(&a).unwrap();
        old.as_object_mut().unwrap().remove("design");
        assert!(serde_json::from_value::<RenderedAlert>(old).unwrap().design.is_none());
    }

    #[test]
    fn tts_follows_the_look_and_its_minimum() {
        let mut l = look("x");
        let tip = any_sample("tip", Millis(0)).unwrap(); // ₹500
        assert!(allows_tts(&l, &tip));
        l.tts.min_amount = 501.0;
        assert!(!allows_tts(&l, &tip));
        l.tts.min_amount = 500.0;
        assert!(allows_tts(&l, &tip));
        let follow = any_sample("follow", Millis(0)).unwrap();
        assert!(allows_tts(&l, &follow), "no amount, no minimum");
        let mut raid = any_sample("raid", Millis(0)).unwrap();
        if let EventKind::Raid { viewers, .. } = &mut raid.kind {
            *viewers = 3;
        }
        assert!(allows_tts(&l, &raid), "raid viewers aren't a paid amount");
        l.tts.enabled = false;
        assert!(!allows_tts(&l, &tip));
    }

    #[test]
    fn a_copy_of_a_character_alert_keeps_the_character_and_its_look() {
        let mut d = with_tip_look(|l| {
            l.media = graphic_slot("sparky-peeks");
            l.anim.in_ms = 777;
        });
        d.id = "builtin.sparky-peeks".into();
        d.built_in = true;
        d.branded = true;
        let mine = d.into_user("01abc".into(), Origin { kind: OriginKind::Duplicate, from: None, source: None }, 7);
        assert!(!mine.built_in && !mine.branded);
        let DesignContent::Alert(a) = &mine.content else { unreachable!() };
        assert!(a.uses_graphic(), "the character stays");
        let look = &a.events[&EventKey::Tip].variations[0].look;
        assert_eq!(look.media.graphic.as_deref(), Some("sparky-peeks"));
        assert_eq!(look.anim.in_ms, 777, "the motion stays");
        assert_eq!(mine.schema, 4, "a copy with a character is the new file format");
        mine.validate().unwrap();
        // A plain alert's copy stays schema 1.
        let plain = alert_design("builtin.molten").into_user(
            "01abd".into(),
            Origin { kind: OriginKind::Duplicate, from: None, source: None },
            7,
        );
        assert_eq!(plain.schema, 1);
    }

    #[test]
    fn duplicating_always_strips_branding() {
        let mut d = alert_design("builtin.molten");
        d.built_in = true;
        d.branded = true;
        d.pro = true;
        let mine = d.into_user(
            "01abc".into(),
            Origin { kind: OriginKind::Duplicate, from: Some("Molten".into()), source: None },
            7,
        );
        assert!(!mine.built_in && !mine.branded && !mine.pro);
        assert_eq!(mine.created_at, 7);
        mine.validate().unwrap();
        let mut forged = alert_design("x");
        forged.branded = true;
        assert!(matches!(forged.validate(), Err(DesignError::Invalid(m)) if m.starts_with("branded:")));
    }

    fn err(d: &Design) -> String {
        match d.validate() {
            Err(DesignError::Invalid(m)) => m,
            other => panic!("expected invalid, got {other:?}"),
        }
    }

    fn with_tip_look(f: impl FnOnce(&mut AlertLook)) -> Design {
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            f(&mut a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look);
        }
        d
    }

    #[test]
    fn every_look_field_is_checked_with_a_named_message() {
        type Edit = Box<dyn Fn(&mut AlertLook)>;
        let cases: Vec<(Edit, &str)> = vec![
            (Box::new(|l| l.media_size = 9_000), "look.media_size"),
            (
                Box::new(|l| {
                    l.media = MediaSlot { kind: MediaKind::Image, media_ref: None, alt_ref: None, graphic: None }
                }),
                "look.media.ref",
            ),
            (
                Box::new(|l| {
                    l.media = MediaSlot {
                        kind: MediaKind::Video,
                        media_ref: Some("https://x".into()),
                        alt_ref: None,
                        graphic: None,
                    }
                }),
                "look.media.ref",
            ),
            (Box::new(|l| l.offsets.text_x = 401), "look.offsets.text_x"),
            (Box::new(|l| l.title = "{name".into()), "look.title"),
            (Box::new(|l| l.title = "x".repeat(MAX_TITLE + 1)), "look.title"),
            (Box::new(|l| l.body = "x".repeat(MAX_BODY + 1)), "look.body"),
            (Box::new(|l| l.text_lines = 0), "look.text_lines"),
            (Box::new(|l| l.text_lines = 4), "look.text_lines"),
            (Box::new(|l| l.font.family = "Comic;}body{".into()), "look.font.family"),
            (Box::new(|l| l.font.size = 2), "look.font.size"),
            (Box::new(|l| l.font.weight = 1000), "look.font.weight"),
            (Box::new(|l| l.font.letter_spacing = f32::NAN), "look.font.letter_spacing"),
            (Box::new(|l| l.colors.highlight = "red".into()), "look.colors.highlight"),
            (
                Box::new(|l| {
                    l.shadow_style =
                        Some(ShadowStyle { color: "red".into(), opacity: 70, blur: 4.0, distance: 1.0, angle: 90 })
                }),
                "look.shadow_style.color",
            ),
            (
                Box::new(|l| {
                    l.shadow_style =
                        Some(ShadowStyle { color: "#000000".into(), opacity: 101, blur: 4.0, distance: 1.0, angle: 90 })
                }),
                "look.shadow_style.opacity",
            ),
            (
                Box::new(|l| {
                    l.shadow_style =
                        Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: 40.5, distance: 1.0, angle: 90 })
                }),
                "look.shadow_style.blur",
            ),
            (
                Box::new(|l| {
                    l.shadow_style =
                        Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: 4.0, distance: -0.1, angle: 90 })
                }),
                "look.shadow_style.distance",
            ),
            (
                Box::new(|l| {
                    l.shadow_style =
                        Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: 4.0, distance: 1.0, angle: 360 })
                }),
                "look.shadow_style.angle",
            ),
            (Box::new(|l| l.outline = 13.0), "look.outline"),
            (Box::new(|l| l.anim.in_ms = 5000), "look.anim.in_ms"),
            (Box::new(|l| l.anim.text_delay_ms = 20_000), "look.anim.text_delay_ms"),
            (Box::new(|l| l.sound.media_ref = Some("../x".into())), "look.sound.ref"),
            (Box::new(|l| l.sound.volume = 101), "look.sound.volume"),
            (Box::new(|l| l.duration_ms = 500), "look.duration_ms"),
            (Box::new(|l| l.duration_ms = 1000), "look.duration_ms"),
            (Box::new(|l| l.tts.min_amount = -1.0), "look.tts.min_amount"),
            (Box::new(|l| l.css = "@import url(x);".into()), "look.css"),
            (Box::new(|l| l.motion.bounce = 101), "look.motion.bounce"),
            (Box::new(|l| l.motion.speed = 59), "look.motion.speed"),
            (Box::new(|l| l.motion.speed = 161), "look.motion.speed"),
            (Box::new(|l| l.motion.stagger = 91), "look.motion.stagger"),
            (Box::new(|l| l.motion.bpm = 69), "look.motion.bpm"),
            (Box::new(|l| l.motion.bpm = 171), "look.motion.bpm"),
            (Box::new(|l| l.motion.custom_color = "url(x)".into()), "look.motion.custom_color"),
        ];
        for (f, field) in cases {
            let m = err(&with_tip_look(f));
            assert!(m.contains(field), "{field}: {m}");
            assert!(m.starts_with("content.events.tip.variations[0]"), "{m}");
            assert!(m.ends_with('.'), "{m}");
        }
    }

    #[test]
    fn design_level_mistakes_are_refused() {
        let mut d = alert_design("d");
        d.name = "  ".into();
        assert!(err(&d).starts_with("name:"));
        let mut d = alert_design("d");
        d.id = "has spaces".into();
        assert!(err(&d).starts_with("id:"));
        let mut d = alert_design("d");
        d.description = "x".repeat(201);
        assert!(err(&d).starts_with("description:"));
        let mut d = alert_design("d");
        d.schema = MAX_SCHEMA + 1;
        assert_eq!(d.validate(), Err(DesignError::TooNew(MAX_SCHEMA + 1)));
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.clear();
        }
        assert!(err(&d).starts_with("content.events:"));
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            let v = &mut a.events.get_mut(&EventKey::Raid).unwrap().variations;
            v[0].condition = Some(Condition::HasMessage);
        }
        assert!(err(&d).contains("exactly one default look"));
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            let v = &mut a.events.get_mut(&EventKey::Raid).unwrap().variations;
            let copy = v[0].clone();
            v.push(DesignVariation { condition: Some(Condition::HasMessage), ..copy });
        }
        assert!(err(&d).contains("share the id"));
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            let v = &mut a.events.get_mut(&EventKey::Raid).unwrap().variations;
            let mut c = v[0].clone();
            c.id = "deep".into();
            let mut cond = Condition::HasMessage;
            for _ in 0..6 {
                cond = Condition::All { of: vec![cond] };
            }
            c.condition = Some(cond);
            v.push(c);
        }
        assert!(err(&d).contains("nested at most"));
    }

    #[test]
    fn unknown_events_kinds_and_fields_of_the_wrong_type_never_parse() {
        let mut v = serde_json::to_value(alert_design("d")).unwrap();
        v["content"]["events"]["tiktok_gift"] = v["content"]["events"]["tip"].clone();
        assert!(serde_json::from_value::<Design>(v).is_err());
        let mut v = serde_json::to_value(alert_design("d")).unwrap();
        v["kind"] = json!("script");
        assert!(serde_json::from_value::<Design>(v).is_err());
        let mut v = serde_json::to_value(alert_design("d")).unwrap();
        v["content"]["events"]["tip"]["variations"][0]["look"]["frame"] = json!("iframe");
        assert!(serde_json::from_value::<Design>(v).is_err());
    }

    pub(crate) fn theme() -> Design {
        let scene = |key: &str, name: &str| Scene {
            key: key.into(),
            name: name.into(),
            width: 1920,
            height: 1080,
            background: Some("#0a0b0d".into()),
            layers: vec![
                Widget::new(
                    "bg",
                    WidgetKind::Layer,
                    (0, 0, 1920, 1080),
                    json!({ "type": "shape", "shape": "rect", "fill": "#101216" }),
                ),
                Widget::new(
                    "title",
                    WidgetKind::Layer,
                    (160, 420, 1600, 160),
                    json!({ "type": "text", "text": name, "size": 96 }),
                ),
                Widget::new("goal", WidgetKind::Goal, (660, 900, 600, 80), json!({ "goal_id": "", "theme": "molten" })),
                Widget::new(
                    "mark",
                    WidgetKind::Layer,
                    (1820, 1000, 64, 48),
                    json!({ "type": "brand", "variant": "mark" }),
                ),
            ],
        };
        Design {
            schema: SCHEMA,
            id: "builtin.forge".into(),
            name: "Forge".into(),
            description: "Molten edges".into(),
            tags: Tags { style: StyleTag::Bold, motion: MotionTag::Smooth },
            pro: false,
            built_in: true,
            branded: true,
            origin: Origin { kind: OriginKind::BuiltIn, from: None, source: None },
            content: DesignContent::Theme(ThemeContent {
                scenes: SCENE_KEYS.iter().map(|k| scene(k, "Starting soon")).collect(),
                alert_design: Some("builtin.molten".into()),
            }),
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn a_copy_of_a_built_in_theme_loses_its_mark_layers() {
        let t = theme();
        assert!(t.has_brand_layer());
        let mine =
            t.clone().into_user("mine".into(), Origin { kind: OriginKind::Duplicate, from: None, source: None }, 0);
        assert!(!mine.has_brand_layer());
        mine.validate().unwrap();
        let mut sneaky = t;
        sneaky.built_in = false;
        sneaky.branded = false;
        assert!(err(&sneaky).contains("only in built-in designs"));
    }

    #[test]
    fn themes_and_scenes_check_their_layers_like_overlays() {
        let t = theme();
        t.validate().unwrap();
        assert_eq!(serde_json::to_value(&t).unwrap()["kind"], "theme");
        let mut bad = t.clone();
        if let DesignContent::Theme(c) = &mut bad.content {
            c.scenes[0].layers[1].x = 5000;
        }
        assert!(err(&bad).starts_with("content.scenes[0].layers:"));
        let mut bad = t.clone();
        if let DesignContent::Theme(c) = &mut bad.content {
            c.scenes[1].key = "in_game".into();
        }
        assert!(err(&bad).contains("two scenes"));
        let mut bad = t.clone();
        if let DesignContent::Theme(c) = &mut bad.content {
            c.scenes[0].key = "lobby".into();
        }
        assert!(err(&bad).starts_with("content.scenes[0].key"));
        let mut bad = t.clone();
        if let DesignContent::Theme(c) = &mut bad.content {
            c.scenes[0].layers[1].config = json!({ "type": "text", "color": "javascript:" });
        }
        assert!(err(&bad).contains("config.color"));
        let mut bad = t;
        if let DesignContent::Theme(c) = &mut bad.content {
            c.scenes.clear();
        }
        assert!(err(&bad).starts_with("content.scenes:"));
    }

    #[test]
    fn widget_designs_style_live_widgets_only() {
        let w = Design {
            content: DesignContent::Widget(WidgetContent {
                widget: WidgetKind::Goal,
                w: 640,
                h: 96,
                config: json!({ "goal_id": "", "theme": "molten" }),
                style: json!({ "variant": "segments", "accent": "#ffa424", "track": "#16191e", "radius": 12 }),
            }),
            ..alert_design("w")
        };
        w.validate().unwrap();
        let DesignContent::Widget(c) = &w.content else { unreachable!() };
        let cfg = c.config_with_style("w", false);
        assert_eq!(cfg["style"]["variant"], "segments");
        assert_eq!(cfg["design_id"], "w");
        let mut layer = w.clone();
        if let DesignContent::Widget(c) = &mut layer.content {
            c.widget = WidgetKind::Layer;
        }
        assert!(err(&layer).starts_with("content.widget"));
        let mut styled = w;
        if let DesignContent::Widget(c) = &mut styled.content {
            c.style = json!({ "accent": "nope" });
        }
        assert!(err(&styled).starts_with("content.style.accent"));
    }

    #[test]
    fn an_alert_video_can_name_a_mac_copy_with_the_same_checks() {
        // A see-through alert video comes as a WebM plus a Mac copy (HEVC with alpha), like a
        // video layer's `alt_media`: the look keeps both, remaps both and checks both.
        let mut d = with_tip_look(|l| {
            l.media = MediaSlot {
                kind: MediaKind::Video,
                media_ref: Some("webm1".into()),
                alt_ref: Some("mp41".into()),
                graphic: None,
            };
        });
        assert_eq!(d.validate(), Ok(()));
        assert_eq!(d.media_ids(), vec!["webm1".to_string(), "mp41".to_string()]);
        d.remap_media(&BTreeMap::from([
            ("webm1".to_string(), "webm2".to_string()),
            ("mp41".to_string(), "mp42".to_string()),
        ]));
        assert_eq!(d.media_ids(), vec!["webm2".to_string(), "mp42".to_string()]);
        // It survives a save and load, and a bundled `asset:` copy is not a library id.
        let back: Design = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(back, d);
        let bundled = with_tip_look(|l| {
            l.media = MediaSlot {
                kind: MediaKind::Video,
                media_ref: Some("asset:alerts/a.webm".into()),
                alt_ref: Some("asset:alerts/a.mp4".into()),
                graphic: None,
            };
        });
        assert_eq!(bundled.validate(), Ok(()));
        assert!(bundled.media_ids().is_empty());
    }

    #[test]
    fn a_look_without_a_mac_copy_saves_exactly_as_before() {
        let d = with_tip_look(|l| {
            l.media = MediaSlot { kind: MediaKind::Video, media_ref: Some("v1".into()), alt_ref: None, graphic: None };
        });
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("alt_ref"), "older apps must see the same file: {json}");
        // A file written before the field existed still loads.
        let back: Design = serde_json::from_str(&json).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn the_mac_copy_of_an_alert_is_only_for_a_video_and_must_be_a_library_file() {
        type Edit = Box<dyn Fn(&mut AlertLook)>;
        let cases: Vec<Edit> = vec![
            Box::new(|l| {
                l.media = MediaSlot {
                    kind: MediaKind::Video,
                    media_ref: Some("v1".into()),
                    alt_ref: Some("../x".into()),
                    graphic: None,
                }
            }),
            Box::new(|l| {
                l.media = MediaSlot {
                    kind: MediaKind::Image,
                    media_ref: Some("i1".into()),
                    alt_ref: Some("m1".into()),
                    graphic: None,
                }
            }),
            Box::new(|l| {
                l.media =
                    MediaSlot { kind: MediaKind::Emblem, media_ref: None, alt_ref: Some("m1".into()), graphic: None }
            }),
        ];
        for f in cases {
            let m = err(&with_tip_look(f));
            assert!(m.contains("look.media.alt_ref"), "{m}");
        }
    }

    fn graphic_slot(id: &str) -> MediaSlot {
        MediaSlot { kind: MediaKind::Graphic, media_ref: None, alt_ref: None, graphic: Some(id.into()) }
    }

    #[test]
    fn the_apps_characters_are_valid_in_built_ins_and_in_a_streamers_own_design() {
        for id in GRAPHIC_IDS {
            let mut d = with_tip_look(|l| l.media = graphic_slot(id));
            d.built_in = true;
            d.branded = true;
            assert_eq!(d.validate(), Ok(()), "{id}");
            assert!(d.media_ids().is_empty(), "a character is not a library file");
            assert_eq!(d.required_schema(), 1, "it never leaves the built-in catalogue, so no new format");
            // The file shape: `graphic` is there for a character, absent for everything else.
            let j = serde_json::to_value(&d).unwrap();
            let media = &j["content"]["events"]["tip"]["variations"][0]["look"]["media"];
            assert_eq!(media["kind"], "graphic");
            assert_eq!(media["graphic"], id);
            let back: Design = serde_json::from_value(j).unwrap();
            assert_eq!(back, d);
        }
        // The streamer's own design may keep one too (6 Dec: Duplicate & customise on Sparky keeps
        // Sparky), but it is a new file format: 4.1.x and older say "made by a newer Ferrocast".
        let mut mine = with_tip_look(|l| l.media = graphic_slot("spark-buddy"));
        assert_eq!(mine.validate(), Ok(()));
        assert_eq!(mine.required_schema(), 4);
        mine.schema = 4;
        let back: Design = serde_json::from_value(serde_json::to_value(&mine).unwrap()).unwrap();
        assert_eq!(back, mine);
        // An unknown character is still refused in a streamer's design.
        let bad = with_tip_look(|l| l.media = graphic_slot("sparky-dances"));
        assert!(err(&bad).contains("isn't one of Ferrocast's characters"));
        // Old files (no `graphic` key) load, and an event icon doesn't write the key.
        let plain = alert_design("old");
        let j = serde_json::to_value(&plain).unwrap();
        let media = &j["content"]["events"]["tip"]["variations"][0]["look"]["media"];
        assert!(media.get("graphic").is_none());
        assert_eq!(serde_json::from_value::<Design>(j).unwrap(), plain);
    }

    #[test]
    fn a_character_needs_a_known_id_and_nothing_else_takes_one() {
        let cases: Vec<(MediaSlot, &str)> = vec![
            (
                MediaSlot { kind: MediaKind::Graphic, media_ref: None, alt_ref: None, graphic: None },
                "pick the character",
            ),
            (graphic_slot("sparky-dances"), "isn't one of Ferrocast's characters"),
            (graphic_slot("../x"), "isn't one of Ferrocast's characters"),
            (
                MediaSlot {
                    kind: MediaKind::Emblem,
                    media_ref: None,
                    alt_ref: None,
                    graphic: Some("spark-buddy".into()),
                },
                "only the Character picture takes one",
            ),
            (
                MediaSlot {
                    kind: MediaKind::Image,
                    media_ref: Some("i1".into()),
                    alt_ref: None,
                    graphic: Some("spark-buddy".into()),
                },
                "only the Character picture takes one",
            ),
        ];
        for (slot, want) in cases {
            let mut d = with_tip_look(|l| l.media = slot.clone());
            d.built_in = true;
            d.branded = true;
            let m = err(&d);
            assert!(m.starts_with("content.events.tip.variations[0].look.media.graphic:") && m.contains(want), "{m}");
        }
    }

    #[test]
    fn duplicating_keeps_every_character_the_platform_and_conditional_looks_included() {
        let mut d = with_tip_look(|l| l.media = graphic_slot("sparky-reacts"));
        d.built_in = true;
        d.branded = true;
        if let DesignContent::Alert(a) = &mut d.content {
            let extra = a.events[&EventKey::Tip].variations[0].clone();
            a.platform_events
                .insert(Platform::Twitch, BTreeMap::from([(EventKey::Tip, EventLooks { variations: vec![extra] })]));
        }
        let mine = d.into_user(
            "01abc".into(),
            Origin { kind: OriginKind::Duplicate, from: Some("Sparky reacts".into()), source: None },
            7,
        );
        assert_eq!(mine.validate(), Ok(()));
        let DesignContent::Alert(a) = &mine.content else { panic!("alert") };
        assert!(a.uses_graphic());
        let all = a.events.values().chain(a.platform_events.values().flat_map(|m| m.values()));
        let mut seen = 0;
        for e in all {
            for v in &e.variations {
                if v.look.media.kind == MediaKind::Graphic {
                    assert_eq!(v.look.media.graphic.as_deref(), Some("sparky-reacts"));
                    seen += 1;
                }
            }
        }
        assert!(seen >= 2, "the platform look keeps it too");
    }

    #[test]
    fn a_character_alert_carries_no_media_id() {
        let e = live("tip", Platform::Twitch);
        let mut d = alert_design("builtin.x");
        d.built_in = true;
        d.branded = true;
        if let DesignContent::Alert(c) = &mut d.content {
            c.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.media = graphic_slot("spark-snap");
        }
        let rules = crate::alert::default_rules();
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a1", rule, var, &e);
        let (key, v) = pick(&d, &e).unwrap();
        render_onto(&mut a, &d, key, v, &e);
        assert_eq!(a.image, None);
        assert_eq!(a.design.as_ref().unwrap().look.media.graphic.as_deref(), Some("spark-snap"));
    }

    #[test]
    fn media_ids_and_remapping_skip_bundled_files() {
        let mut d = with_tip_look(|l| {
            l.media =
                MediaSlot { kind: MediaKind::Image, media_ref: Some("old1".into()), alt_ref: None, graphic: None };
            l.sound.media_ref = Some("asset:sounds/coin.mp3".into());
        });
        assert_eq!(d.media_ids(), vec!["old1".to_string()]);
        d.remap_media(&BTreeMap::from([("old1".to_string(), "new1".to_string())]));
        assert_eq!(d.media_ids(), vec!["new1".to_string()]);
        let mut t = theme();
        if let DesignContent::Theme(c) = &mut t.content {
            c.scenes[0].layers.push(Widget::new(
                "pic",
                WidgetKind::Layer,
                (0, 0, 10, 10),
                json!({ "type": "image", "media": "pic1" }),
            ));
        }
        assert_eq!(t.media_ids(), vec!["pic1".to_string()]);
        t.remap_media(&BTreeMap::from([("pic1".to_string(), "pic2".to_string())]));
        assert_eq!(t.media_ids(), vec!["pic2".to_string()]);

        let mut video_theme = theme();
        if let DesignContent::Theme(c) = &mut video_theme.content {
            c.scenes[0].layers.push(Widget::new(
                "vid",
                WidgetKind::Layer,
                (0, 0, 640, 360),
                json!({
                    "type": "video",
                    "media": "vidwebm1",
                    "alt_media": "vidmp41",
                    "poster": "poster1",
                }),
            ));
            c.scenes[0].layers.push(Widget::new(
                "vid-bundled",
                WidgetKind::Layer,
                (0, 0, 320, 180),
                json!({
                    "type": "video",
                    "media": "asset:themes/bg.webm",
                    "alt_media": "asset:themes/bg.mp4",
                    "poster": "asset:themes/bg.webp",
                }),
            ));
            c.scenes[0].layers.push(Widget::new(
                "snd",
                WidgetKind::Layer,
                (0, 0, 8, 8),
                json!({
                    "type": "sound",
                    "on_show_media": "sfx1",
                    "loop_media": "asset:sounds/rain.ogg",
                }),
            ));
        }
        assert_eq!(
            video_theme.media_ids(),
            vec!["vidwebm1".to_string(), "vidmp41".to_string(), "poster1".to_string(), "sfx1".to_string()]
        );
        video_theme.remap_media(&BTreeMap::from([
            ("vidwebm1".to_string(), "vidwebm2".to_string()),
            ("vidmp41".to_string(), "vidmp42".to_string()),
            ("poster1".to_string(), "poster2".to_string()),
            ("sfx1".to_string(), "sfx2".to_string()),
        ]));
        assert_eq!(
            video_theme.media_ids(),
            vec!["vidwebm2".to_string(), "vidmp42".to_string(), "poster2".to_string(), "sfx2".to_string()]
        );

        let mut scene_design = Design {
            content: DesignContent::Scene(Scene {
                key: "in_game".into(),
                name: "In game".into(),
                width: 1920,
                height: 1080,
                background: None,
                layers: vec![Widget::new(
                    "vid",
                    WidgetKind::Layer,
                    (0, 0, 640, 360),
                    json!({
                        "type": "video",
                        "media": "swebm",
                        "alt_media": "smp4",
                        "poster": "sposter",
                    }),
                )],
            }),
            ..alert_design("scene-test")
        };
        assert_eq!(scene_design.media_ids(), vec!["swebm".to_string(), "smp4".to_string(), "sposter".to_string()]);
        scene_design.remap_media(&BTreeMap::from([("swebm".to_string(), "swebm2".to_string())]));
        assert_eq!(scene_design.media_ids(), vec!["swebm2".to_string(), "smp4".to_string(), "sposter".to_string()]);
    }

    #[test]
    fn a_rule_without_a_design_renders_exactly_as_before() {
        let e = any_sample("follow", Millis(0)).unwrap();
        let rule = AlertRule {
            id: "r".into(),
            name: "r".into(),
            enabled: true,
            kinds: vec!["follow".into()],
            platforms: vec![],
            variations: vec![Variation::new("v", "{name} followed!")],
            interrupt: false,
        };
        let a = render("a", &rule, &rule.variations[0], &e);
        assert!(a.design.is_none());
        assert!(!serde_json::to_string(&a).unwrap().contains("\"design\""), "the wire shape is unchanged");
    }

    // ------------------------------------------------------------- motion (1.1)

    /// A look as 1.0 saved it: no `motion` key.
    fn look_1_0() -> serde_json::Value {
        let mut v = serde_json::to_value(look("{name} tipped")).unwrap();
        v.as_object_mut().unwrap().remove("motion");
        v
    }

    #[test]
    fn a_1_0_look_reads_with_motion_that_changes_nothing() {
        let v = look_1_0();
        assert!(v.get("motion").is_none());
        let l: AlertLook = serde_json::from_value(v).unwrap();
        assert_eq!(l.motion, Motion::default());
        assert_eq!(l.motion.idle, Idle::None, "no loop that 1.0 didn't have");
        assert_eq!(l.motion.position, Spot::Mc, "the card stays in the middle");
        assert!(!l.motion.impact_sounds, "impact hits are off by default");
        assert!(!l.motion.beat);
        assert_eq!(l.anim.enter, AnimIn::Magnet, "the entrance keeps its own id");
        // Saved again it carries the motion block, and reads back the same.
        let again = serde_json::to_value(&l).unwrap();
        assert_eq!(again["motion"]["position"], "mc");
        assert_eq!(serde_json::from_value::<AlertLook>(again).unwrap(), l);
        let mut d = alert_design("d");
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look = l;
        }
        d.validate().unwrap();
    }

    #[test]
    fn the_shipped_fixture_from_1_0_still_reads_and_validates() {
        let d: Design = serde_json::from_str(include_str!("../fixtures/designs/alert-design.json")).unwrap();
        d.validate().unwrap();
        let DesignContent::Alert(a) = &d.content else { panic!("alert") };
        for looks in a.events.values() {
            for v in &looks.variations {
                assert_eq!(v.look.motion, Motion::default());
            }
        }
    }

    #[test]
    fn every_1_0_animation_id_maps_to_itself() {
        let ins = [
            "none",
            "fade",
            "rise",
            "drop",
            "slide_left",
            "slide_right",
            "zoom",
            "pop",
            "bounce",
            "flip",
            "wipe",
            "magnet",
        ];
        let outs = ["none", "fade", "sink", "lift", "slide_left", "slide_right", "zoom", "shrink", "flip", "wipe"];
        let texts = ["none", "wave", "wiggle", "bounce", "pop", "type", "glow"];
        for id in ins {
            let a: AnimIn = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in outs {
            let a: AnimOut = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in texts {
            let a: TextAnim = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        assert_eq!(ANIM_IN_NAMES, ins, "scene layers keep the simple entrances only");
    }

    #[test]
    fn the_motion_designers_ids_read_and_write() {
        let ins = [
            "slam",
            "elastic",
            "bolt",
            "glitch",
            "portal",
            "shatter",
            "pour",
            "flip_shine",
            "confetti_pop",
            "dash",
            "neon",
        ];
        let outs = ["dissolve", "black_hole", "zip", "fold", "shatter", "tv_off", "fall", "iris", "glitch"];
        let texts = ["cascade", "pop_wave", "decode", "shine", "neon", "rgb", "stretch", "spin"];
        for id in ins {
            let a: AnimIn = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in outs {
            let a: AnimOut = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in texts {
            let a: TextAnim = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in TEXT_ANIM_NAMES {
            let a: TextAnim = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for id in TEXT_LOOP_NAMES {
            let a: TextLoop = serde_json::from_value(json!(id)).unwrap();
            assert_eq!(serde_json::to_value(a).unwrap(), json!(id));
        }
        for bad in ["Slam", "slam ", "", "flip-shine"] {
            assert!(serde_json::from_value::<AnimIn>(json!(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_partial_motion_block_fills_the_rest_with_defaults() {
        let mut v = look_1_0();
        v["motion"] = json!({ "idle": "jelly", "position": "br", "recipe": "arcade" });
        let l: AlertLook = serde_json::from_value(v).unwrap();
        assert_eq!(l.motion.idle, Idle::Jelly);
        assert_eq!(l.motion.position, Spot::Br);
        assert_eq!(l.motion.recipe, Some(Recipe::Arcade));
        assert_eq!(l.motion.bpm, 120);
        assert_eq!(l.motion.speed, 100);
        // Wrong types and unknown names are refused, not half-read.
        for bad in [
            json!({ "idle": "spin" }),
            json!({ "position": "middle" }),
            json!({ "bounce": -1 }),
            json!({ "bpm": "fast" }),
            json!({ "speed": 1e9 }),
        ] {
            let mut v = look_1_0();
            v["motion"] = bad.clone();
            assert!(serde_json::from_value::<AlertLook>(v).is_err(), "{bad}");
        }
    }

    #[test]
    fn motion_edges_are_allowed() {
        let d = with_tip_look(|l| {
            l.motion = Motion {
                bounce: 100,
                speed: 160,
                stagger: 90,
                bpm: 170,
                custom_color: "#ABCDEF".into(),
                ..Motion::default()
            };
        });
        d.validate().unwrap();
        let d = with_tip_look(|l| {
            l.motion = Motion { bounce: 0, speed: 60, stagger: 0, bpm: 70, ..Motion::default() };
        });
        d.validate().unwrap();
    }

    #[test]
    fn intensity_follows_the_amount_on_a_log_scale() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-4;
        assert!(close(intensity_for(1.0), 1.0));
        assert!(close(intensity_for(10.0), 1.5));
        assert!(close(intensity_for(100.0), 2.0));
        assert!(close(intensity_for(10_000.0), 2.0), "capped");
        assert!(close(intensity_for(0.1), 0.6));
        assert!(close(intensity_for(0.0001), 0.6), "floored");
        for odd in [0.0, -3.0, f64::NAN, f64::INFINITY] {
            assert!(close(intensity_for(odd), 1.0), "{odd}");
        }
        assert!(close(intensity_of(&live("follow", Platform::Twitch)), 1.0));
    }

    #[test]
    fn tips_compare_with_a_usual_tip_in_their_own_currency() {
        let tip = |minor: i64, cur: &str| {
            let mut e = live("tip", Platform::Twitch);
            if let EventKind::Tip { money, .. } = &mut e.kind {
                *money = Money::new(minor, cur);
            }
            intensity_of(&e)
        };
        let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
        assert!(close(tip(50_000, "INR"), 1.0), "₹500");
        assert!(close(tip(5_000_000, "INR"), 2.0), "₹50,000");
        assert!(close(tip(5_000, "INR"), 0.6), "₹50");
        assert!(close(tip(500, "USD"), 1.0), "$5");
        assert!(close(tip(500, "usd"), 1.0), "case doesn't matter");
        assert!(close(tip(700, "JPY"), 1.0), "¥700 (no minor unit)");
    }

    #[test]
    fn the_overlay_gets_the_intensity_and_old_views_read_as_one() {
        let d = alert_design("d");
        let mut e = live("tip", Platform::Twitch);
        if let EventKind::Tip { money, .. } = &mut e.kind {
            *money = Money::new(5_000_000, "INR");
        }
        let (key, v) = pick(&d, &e).unwrap();
        let rules = crate::alert::default_rules();
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a1", rule, var, &e);
        render_onto(&mut a, &d, key, v, &e);
        let view = a.design.clone().unwrap();
        assert!((view.intensity - 2.0).abs() < 1e-3);
        let mut j = serde_json::to_value(&view).unwrap();
        j.as_object_mut().unwrap().remove("intensity");
        let back: AlertDesignView = serde_json::from_value(j).unwrap();
        assert!((back.intensity - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn a_custom_look_is_not_overridden_by_the_active_design() {
        let d = alert_design("d");
        let e = live("tip", Platform::Twitch);
        let (key, v) = pick(&d, &e).unwrap();
        let mut rules = crate::alert::default_rules();
        let rule = rules.iter_mut().find(|r| r.kinds.iter().any(|k| k == "tip")).unwrap();
        rule.variations[0].custom_enabled = true;
        rule.variations[0].html = "<p>{name}</p>".into();
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a1", rule, var, &e);
        assert!(a.custom.is_some());
        render_onto(&mut a, &d, key, v, &e);
        assert!(a.design.is_none(), "the overlay prefers a design, so a custom look must keep it off");
        assert!(a.custom.is_some());
    }

    #[test]
    fn pick_tie_picks_first_match_and_descending_drag_order_wins() {
        let mut d = alert_design("tie");
        let e = live("tip", Platform::Twitch);
        if let DesignContent::Alert(a) = &mut d.content {
            let tip = a.events.get_mut(&EventKey::Tip).unwrap();
            let base = tip.variations[0].look.clone();
            tip.variations.push(DesignVariation {
                id: "first".into(),
                name: "First".into(),
                condition: Some(Condition::AmountAtLeast { value: 100.0, currency: None }),
                priority: 10,
                weight: 1,
                look: base.clone(),
            });
            tip.variations.push(DesignVariation {
                id: "second".into(),
                name: "Second".into(),
                condition: Some(Condition::AmountAtLeast { value: 100.0, currency: None }),
                priority: 10,
                weight: 1,
                look: base,
            });
        }
        // Regression test: previously `>=` caused "second" (last match) to win.
        assert_eq!(pick(&d, &e).unwrap().1.id, "first");

        // Descending priority (n - idx) * 10 also guarantees drag order picks top match.
        if let DesignContent::Alert(a) = &mut d.content {
            let vars = &mut a.events.get_mut(&EventKey::Tip).unwrap().variations;
            vars[1].priority = 20;
            vars[2].priority = 10;
        }
        assert_eq!(pick(&d, &e).unwrap().1.id, "first");
    }

    /// A look limited to one platform (the editor's "Only on") is a `platform_is` condition, alone or
    /// with another: the highest-priority matching look plays, so the platform look beats the default
    /// and the looks for every platform, and the others fall back to the default.
    #[test]
    fn a_platform_look_is_picked_first_and_other_platforms_fall_back_to_the_default() {
        let mut d = alert_design("d-only-on");
        let kick_sub = {
            let mut e = live("subscription", Platform::Kick);
            if let EventKind::Subscription { months, .. } = &mut e.kind {
                *months = 1;
            }
            e
        };
        let twitch_sub = {
            let mut e = live("subscription", Platform::Twitch);
            if let EventKind::Subscription { months, .. } = &mut e.kind {
                *months = 1;
            }
            e
        };
        let DesignContent::Alert(a) = &mut d.content else { panic!("alert design") };
        let sub = a.events.get_mut(&EventKey::Sub).expect("the sample design has a sub look");
        let base = sub.variations[0].look.clone();
        let default_id = sub.variations[0].id.clone();
        // A look for every platform that plays for sub months, and one just for Kick: priority 100 + n.
        sub.variations.push(DesignVariation {
            id: "months".into(),
            name: "Any platform, 1+ months".into(),
            condition: Some(Condition::MonthsAtLeast { months: 1 }),
            priority: 5,
            weight: 1,
            look: base.clone(),
        });
        sub.variations.push(DesignVariation {
            id: "kick".into(),
            name: "Kick subs".into(),
            condition: Some(Condition::PlatformIs { platform: Platform::Kick }),
            priority: 105,
            weight: 1,
            look: base.clone(),
        });
        d.validate().unwrap();
        assert_eq!(pick(&d, &kick_sub).unwrap().1.id, "kick", "the Kick look wins on Kick");
        assert_eq!(pick(&d, &twitch_sub).unwrap().1.id, "months", "Twitch keeps the look for every platform");
        // With no look for every platform that matches, Twitch falls back to the default.
        let DesignContent::Alert(a) = &mut d.content else { unreachable!() };
        a.events.get_mut(&EventKey::Sub).unwrap().variations.retain(|v| v.id != "months");
        assert_eq!(pick(&d, &twitch_sub).unwrap().1.id, default_id);
        assert_eq!(pick(&d, &kick_sub).unwrap().1.id, "kick");

        // Together with another condition ("all of"), it plays only when both hold.
        let DesignContent::Alert(a) = &mut d.content else { unreachable!() };
        let v = a.events.get_mut(&EventKey::Sub).unwrap().variations.iter_mut().find(|v| v.id == "kick").unwrap();
        v.condition = Some(Condition::All {
            of: vec![Condition::MonthsAtLeast { months: 1 }, Condition::PlatformIs { platform: Platform::Kick }],
        });
        d.validate().unwrap();
        assert_eq!(pick(&d, &kick_sub).unwrap().1.id, "kick");
        assert_eq!(pick(&d, &twitch_sub).unwrap().1.id, default_id, "right months, wrong platform");
        let DesignContent::Alert(a) = &mut d.content else { unreachable!() };
        let v = a.events.get_mut(&EventKey::Sub).unwrap().variations.iter_mut().find(|v| v.id == "kick").unwrap();
        v.condition = Some(Condition::All {
            of: vec![Condition::MonthsAtLeast { months: 2 }, Condition::PlatformIs { platform: Platform::Kick }],
        });
        assert_eq!(pick(&d, &kick_sub).unwrap().1.id, default_id, "right platform, too few months");
    }

    #[test]
    fn youtube_jewels_maps_to_jewels_and_falls_back_to_bits() {
        let mut e = live("platform_gift", Platform::Youtube);
        if let EventKind::PlatformGift { value, .. } = &mut e.kind {
            assert_eq!(value.unit, ValueUnit::Jewels);
        } else {
            panic!("expected platform_gift");
        }
        assert_eq!(event_key(&e), Some(EventKey::Jewels));

        // Design without explicit Jewels still falls back to global Bits look.
        let mut d = alert_design("d-fallback");
        let picked = pick(&d, &e).unwrap();
        assert_eq!(picked.0, EventKey::Jewels);
        assert_eq!(picked.1.id, "bits-0");

        // When global Jewels look exists, it beats Bits fallback.
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.insert(
                EventKey::Jewels,
                EventLooks {
                    variations: vec![DesignVariation {
                        id: "jewels-0".into(),
                        name: "Jewels".into(),
                        condition: None,
                        priority: 0,
                        weight: 1,
                        look: look("{name} sent {value}"),
                    }],
                },
            );
        }
        assert_eq!(pick(&d, &e).unwrap().1.id, "jewels-0");
    }

    #[test]
    fn platform_events_take_precedence_and_track_media() {
        let mut d = alert_design("d-plat");
        let mid = "m12345".to_string();
        if let DesignContent::Alert(a) = &mut d.content {
            let mut l = look("{name} on YouTube");
            l.media = MediaSlot { kind: MediaKind::Image, media_ref: Some(mid.clone()), alt_ref: None, graphic: None };
            a.platform_events.insert(
                Platform::Youtube,
                BTreeMap::from([(
                    EventKey::Member,
                    EventLooks {
                        variations: vec![DesignVariation {
                            id: "yt-member".into(),
                            name: "YT Member".into(),
                            condition: None,
                            priority: 0,
                            weight: 1,
                            look: l,
                        }],
                    },
                )]),
            );
        }
        d.validate().unwrap();
        assert_eq!(pick(&d, &live("subscription", Platform::Youtube)).unwrap().1.id, "yt-member");
        assert_eq!(pick(&d, &live("subscription", Platform::Twitch)).unwrap().1.id, "resub-0");
        assert!(d.media_ids().contains(&mid));
        d.remap_media(&BTreeMap::from([(mid, "m_new".to_string())]));
        assert_eq!(d.media_ids(), vec!["m_new".to_string()]);
    }

    #[test]
    fn empty_platform_events_only_is_rejected_while_nonempty_platform_only_is_valid() {
        let mut d = alert_design("empty-plat-only");
        if let DesignContent::Alert(a) = &mut d.content {
            a.events.clear();
            a.platform_events.insert(Platform::Youtube, BTreeMap::new());
        }
        assert!(err(&d).starts_with("content.events:"));

        if let DesignContent::Alert(a) = &mut d.content {
            a.platform_events.insert(Platform::Kick, BTreeMap::new());
        }
        assert!(err(&d).starts_with("content.events:"));

        let mut valid_plat_only = alert_design("nonempty-plat-only");
        if let DesignContent::Alert(a) = &mut valid_plat_only.content {
            let member = a.events.remove(&EventKey::Member).unwrap();
            a.events.clear();
            a.platform_events.insert(Platform::Youtube, BTreeMap::from([(EventKey::Member, member)]));
        }
        valid_plat_only.validate().unwrap();
        assert_eq!(pick(&valid_plat_only, &live("subscription", Platform::Youtube)).unwrap().0, EventKey::Member);
        assert!(pick(&valid_plat_only, &live("subscription", Platform::Twitch)).is_none());
    }

    /// 3.8.x refuses `roll` and `drift` on a layer and `slice` on an alert, so a design that uses
    /// them is schema 2 (a 3.x engine then says "made by a newer Ferrocast"). `slice` as a scene
    /// layer's `text_anim` is ignored by 3.8.x, so that stays schema 1.
    #[test]
    fn layer_motion_that_3_8_refuses_needs_schema_2() {
        fn theme_with(config: serde_json::Value) -> Design {
            let mut d = alert_design("t");
            let layer = Widget::new("l", WidgetKind::Layer, (0, 0, 100, 100), config);
            d.content = DesignContent::Theme(ThemeContent {
                scenes: vec![Scene {
                    key: "in_game".into(),
                    name: "Game".into(),
                    width: 1920,
                    height: 1080,
                    background: None,
                    layers: vec![layer],
                }],
                alert_design: None,
            });
            d
        }
        let plain = theme_with(json!({ "type": "text", "text": "Hi", "text_anim": "cascade" }));
        assert_eq!(plain.required_schema(), 1);
        let slice = theme_with(json!({ "type": "text", "text": "Hi", "text_anim": "slice", "split": "letters" }));
        assert_eq!(slice.required_schema(), 1);
        let roll = theme_with(json!({ "type": "text", "text": "{time}", "countdown": 60, "countdown_look": "roll" }));
        assert_eq!(roll.required_schema(), 2);
        let flip = theme_with(json!({ "type": "text", "text": "{time}", "countdown": 60, "countdown_look": "flip" }));
        assert_eq!(flip.required_schema(), 1);
        let drift = theme_with(
            json!({ "type": "image", "media": "abc", "anim": { "in": "none", "delay_ms": 0, "loop": "drift" } }),
        );
        assert_eq!(drift.required_schema(), 2);
        let float = theme_with(
            json!({ "type": "image", "media": "abc", "anim": { "in": "none", "delay_ms": 0, "loop": "float" } }),
        );
        assert_eq!(float.required_schema(), 1);
        let user = drift.into_user("u".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
        assert_eq!(user.schema, 2);

        // A scene design is checked the same way.
        let mut scene = alert_design("s");
        scene.content = DesignContent::Scene(Scene {
            key: "brb".into(),
            name: "BRB".into(),
            width: 1920,
            height: 1080,
            background: None,
            layers: vec![Widget::new(
                "l",
                WidgetKind::Layer,
                (0, 0, 10, 10),
                json!({ "type": "text", "countdown_look": "roll" }),
            )],
        });
        assert_eq!(scene.required_schema(), 2);

        // On an alert, `slice` is the headline motion 3.8.x can't read.
        let mut a = alert_design("a");
        assert_eq!(a.required_schema(), 1);
        if let DesignContent::Alert(c) = &mut a.content {
            for looks in c.events.values_mut() {
                for v in &mut looks.variations {
                    v.look.anim.text = TextAnim::Slice;
                }
            }
        }
        assert_eq!(a.required_schema(), 2);
        assert_eq!(serde_json::to_value(TextAnim::Slice).unwrap(), json!("slice"));
        fn set_text(d: &mut Design, t: TextAnim) {
            if let DesignContent::Alert(c) = &mut d.content {
                for looks in c.events.values_mut() {
                    for v in &mut looks.variations {
                        v.look.anim.text = t;
                    }
                }
            }
        }
        for t in [TextAnim::Flow, TextAnim::Liquid] {
            assert!(t.is_new_in_4_0());
            set_text(&mut a, TextAnim::Cascade);
            assert_eq!(a.required_schema(), 1);
            set_text(&mut a, t);
            assert_eq!(a.required_schema(), 2);
        }
        assert!(!TextAnim::Cascade.is_new_in_4_0());
    }

    fn set_look_text(d: &mut Design, text: TextAnim, text_loop: TextLoop) {
        if let DesignContent::Alert(c) = &mut d.content {
            for looks in c.events.values_mut() {
                for v in &mut looks.variations {
                    v.look.anim.text = text;
                    v.look.anim.text_loop = text_loop;
                }
            }
        }
    }

    /// 4.0.x refuses the 4.1 entrances (on an alert and on a scene layer) and would drop a loop
    /// without a word, so any of them makes the design schema 3, and only them.
    #[test]
    fn text_entrances_and_loops_new_in_4_1_need_schema_3() {
        let mut a = alert_design("a");
        assert_eq!(a.required_schema(), 1);
        for t in [TextAnim::FadeUp, TextAnim::ZoomIn, TextAnim::FlipIn, TextAnim::SlideIn, TextAnim::WordRise] {
            assert!(t.is_new_in_4_1() && !t.is_new_in_4_0());
            set_look_text(&mut a, TextAnim::Cascade, TextLoop::None);
            assert_eq!(a.required_schema(), 1);
            set_look_text(&mut a, t, TextLoop::None);
            assert_eq!(a.required_schema(), 3, "{t:?}");
        }
        for l in [
            TextLoop::Wave,
            TextLoop::Wiggle,
            TextLoop::Bounce,
            TextLoop::Jello,
            TextLoop::Rubberband,
            TextLoop::Swing,
            TextLoop::Tada,
            TextLoop::Heartbeat,
            TextLoop::Pulse,
            TextLoop::Wobble,
            TextLoop::Shake,
            TextLoop::Float,
            TextLoop::Halo,
        ] {
            set_look_text(&mut a, TextAnim::None, l);
            assert_eq!(a.required_schema(), 3, "{l:?}");
        }
        // 4.0's slice stays schema 2; the loop wins when both are used.
        set_look_text(&mut a, TextAnim::Slice, TextLoop::None);
        assert_eq!(a.required_schema(), 2);
        set_look_text(&mut a, TextAnim::Slice, TextLoop::Jello);
        assert_eq!(a.required_schema(), 3);
        let user = a.clone().into_user("u".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
        assert_eq!(user.schema, 3);
        user.validate().unwrap();

        // A scene layer's text with a quick entrance is schema 3; older ids keep their schema.
        let layer = |cfg: serde_json::Value| {
            let mut d = alert_design("t");
            d.content = DesignContent::Scene(Scene {
                key: "brb".into(),
                name: "BRB".into(),
                width: 1920,
                height: 1080,
                background: None,
                layers: vec![Widget::new("l", WidgetKind::Layer, (0, 0, 10, 10), cfg)],
            });
            d
        };
        assert_eq!(layer(json!({ "type": "text", "text": "Hi", "text_anim": "fade_up" })).required_schema(), 3);
        assert_eq!(layer(json!({ "type": "text", "text": "Hi", "text_anim": "word_rise" })).required_schema(), 3);
        assert_eq!(layer(json!({ "type": "text", "text": "Hi", "text_anim": "cascade" })).required_schema(), 1);
        assert_eq!(layer(json!({ "type": "text", "text": "Hi", "text_anim": "slice" })).required_schema(), 1);
        layer(json!({ "type": "text", "text": "Hi", "text_anim": "zoom_in" })).validate().unwrap();

        // A live label in a scene carries its own `text_anim`; 4.0.x refuses a new id there too.
        let label = |cfg: serde_json::Value| {
            let mut d = alert_design("scene");
            d.content = DesignContent::Scene(Scene {
                key: "brb".into(),
                name: "BRB".into(),
                width: 1920,
                height: 1080,
                background: None,
                layers: vec![Widget::new("l", WidgetKind::Label, (0, 0, 200, 60), cfg)],
            });
            d
        };
        assert_eq!(label(json!({ "source": "latest_follower", "text_anim": "slide_in" })).required_schema(), 3);
        assert_eq!(label(json!({ "source": "latest_follower", "text_anim": "wave" })).required_schema(), 1);
        // A loop on a text layer or a live label is 4.1-only as well (4.0.x would drop it).
        let looped = |kind: WidgetKind, cfg: serde_json::Value| {
            let mut d = alert_design("scene");
            d.content = DesignContent::Scene(Scene {
                key: "brb".into(),
                name: "BRB".into(),
                width: 1920,
                height: 1080,
                background: None,
                layers: vec![Widget::new("l", kind, (0, 0, 200, 60), cfg)],
            });
            d
        };
        assert_eq!(
            looped(WidgetKind::Layer, json!({ "type": "text", "text": "Hi", "text_loop": "jello" })).required_schema(),
            3
        );
        assert_eq!(
            looped(WidgetKind::Layer, json!({ "type": "text", "text": "Hi", "text_loop": "none" })).required_schema(),
            1
        );
        assert_eq!(
            looped(WidgetKind::Label, json!({ "source": "latest_follower", "text_loop": "halo" })).required_schema(),
            3
        );
        // And a styled widget design of a label.
        let mut w = alert_design("w");
        w.content = DesignContent::Widget(WidgetContent {
            widget: WidgetKind::Label,
            w: 300,
            h: 60,
            config: json!({ "source": "latest_follower", "text_anim": "word_rise" }),
            style: json!({}),
        });
        assert_eq!(w.required_schema(), 3);
    }

    /// A design saved with a loop reads back the same; without one the wire has no `text_loop`
    /// at all (so a 4.1 engine writes byte-for-byte what 4.0 wrote), and an unknown name is refused.
    #[test]
    fn text_loop_round_trips_and_is_absent_when_none() {
        let mut a = alert_design("a");
        let plain = serde_json::to_value(&a).unwrap().to_string();
        assert!(!plain.contains("text_loop"), "a plain design carries no loop");
        set_look_text(&mut a, TextAnim::FadeUp, TextLoop::Halo);
        let json = serde_json::to_value(&a).unwrap();
        assert!(json.to_string().contains("\"text_loop\":\"halo\""));
        let back: Design = serde_json::from_value(json).unwrap();
        assert_eq!(back, a);
        let mut bad = serde_json::to_value(&a).unwrap().to_string();
        bad = bad.replace("\"text_loop\":\"halo\"", "\"text_loop\":\"explode\"");
        assert!(serde_json::from_str::<Design>(&bad).is_err());
        // The names a 4.0 look carries still parse, with no loop.
        let v: Anim = serde_json::from_value(json!({
            "in": "fade", "out": "fade", "text": "wave", "in_ms": 400, "out_ms": 300, "text_delay_ms": 0
        }))
        .unwrap();
        assert_eq!(v.text_loop, TextLoop::None);
        // A format newer than this build's is refused, never half-read.
        let mut d = alert_design("d");
        d.schema = MAX_SCHEMA + 1;
        assert_eq!(d.validate(), Err(DesignError::TooNew(MAX_SCHEMA + 1)));
        assert_eq!(MAX_SCHEMA, 6);
    }

    #[test]
    fn text_width_and_lines_default_validate_round_trip_and_bump_schema() {
        // Older looks (no `text_width` / `text_lines`) default to `normal` and `2`, keep
        // schema 1, and never write the defaults on the wire.
        let mut old_look = serde_json::to_value(look("{name} tipped")).unwrap();
        assert!(old_look.get("text_width").is_none());
        assert!(old_look.get("text_lines").is_none());
        let parsed_old: AlertLook = serde_json::from_value(old_look.clone()).unwrap();
        assert_eq!(parsed_old.text_width, TextWidth::Normal);
        assert_eq!(parsed_old.text_lines, 2);

        // Explicit defaults parse cleanly and still write nothing extra, keeping schema 1.
        old_look["text_width"] = json!("normal");
        old_look["text_lines"] = json!(2);
        let parsed_explicit_defaults: AlertLook = serde_json::from_value(old_look).unwrap();
        assert_eq!(parsed_explicit_defaults, parsed_old);
        let plain = alert_design("plain");
        assert_eq!(plain.required_schema(), SCHEMA);
        assert!(!serde_json::to_string(&plain).unwrap().contains("text_width"));
        assert!(!serde_json::to_string(&plain).unwrap().contains("text_lines"));

        // Every allowed `text_width` and `text_lines` bound (`1..=3`) validates and round-trips.
        for width_name in TEXT_WIDTH_NAMES {
            let width: TextWidth = serde_json::from_value(json!(width_name)).unwrap();
            assert_eq!(serde_json::to_value(width).unwrap(), json!(width_name));
        }
        for width in [TextWidth::Narrow, TextWidth::Normal, TextWidth::Wide] {
            for lines in MIN_TEXT_LINES..=MAX_TEXT_LINES {
                let mut d = with_tip_look(|l| {
                    l.text_width = width;
                    l.text_lines = lines;
                });
                d.validate().unwrap();
                let wants_v5 = width != TextWidth::Normal || lines != DEFAULT_TEXT_LINES;
                assert_eq!(d.required_schema(), if wants_v5 { 5 } else { 1 });
                d.schema = d.required_schema();
                let j = serde_json::to_value(&d).unwrap();
                let back: Design = serde_json::from_value(j).unwrap();
                assert_eq!(back, d);
            }
        }

        // Platform-specific looks with non-default text_width / text_lines also require schema 5.
        let mut plat = alert_design("plat-v5");
        if let DesignContent::Alert(a) = &mut plat.content {
            let mut l = look("{name} subbed");
            l.text_width = TextWidth::Wide;
            l.text_lines = 3;
            a.platform_events.insert(
                Platform::Kick,
                BTreeMap::from([(
                    EventKey::Sub,
                    EventLooks {
                        variations: vec![DesignVariation {
                            id: "kick-sub".into(),
                            name: "Kick sub".into(),
                            condition: None,
                            priority: 0,
                            weight: 1,
                            look: l,
                        }],
                    },
                )]),
            );
        }
        assert_eq!(plat.required_schema(), 5);
        let user = plat.into_user("u5".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
        assert_eq!(user.schema, 5);
        user.validate().unwrap();

        // Bounds and invalid inputs are rejected.
        for bad_lines in [0u8, 4, 255] {
            let msg = err(&with_tip_look(|l| l.text_lines = bad_lines));
            assert!(msg.contains("look.text_lines: must be 1 to 3."), "{msg}");
        }
        for bad_width in [json!("extra_wide"), json!("Narrow"), json!(""), json!(1), json!(null)] {
            let mut v = serde_json::to_value(look("x")).unwrap();
            v["text_width"] = bad_width.clone();
            assert!(serde_json::from_value::<AlertLook>(v).is_err(), "{bad_width}");
        }
        for bad_lines in [json!(-1), json!(2.5), json!("2"), json!(null)] {
            let mut v = serde_json::to_value(look("x")).unwrap();
            v["text_lines"] = bad_lines.clone();
            assert!(serde_json::from_value::<AlertLook>(v).is_err(), "{bad_lines}");
        }
    }

    #[test]
    fn shadow_style_validates_round_trips_bumps_schema_and_keeps_older_looks_unchanged() {
        // Older looks (no `shadow_style`) deserialize with `None`, serialize without the key,
        // and keep schema 1.
        let l_plain = look("{name} tipped");
        let raw_plain = serde_json::to_string(&l_plain).unwrap();
        assert!(!raw_plain.contains("shadow_style"));
        let parsed_old: AlertLook = serde_json::from_str(&raw_plain).unwrap();
        assert_eq!(parsed_old.shadow_style, None);
        assert_eq!(serde_json::to_string(&parsed_old).unwrap(), raw_plain);

        let plain = alert_design("plain");
        assert_eq!(plain.required_schema(), SCHEMA);

        // `shadow_style` present requires schema 6 (including with `shadow: none`), validates,
        // round-trips, and passes through `into_user` and `render_onto`.
        let style = ShadowStyle { color: "#112233".into(), opacity: 70, blur: 4.0, distance: 4.2, angle: 45 };
        let mut d = with_tip_look(|l| {
            l.shadow = Shadow::Soft;
            l.shadow_style = Some(style.clone());
        });
        assert!(d.uses_v6_features());
        assert_eq!(d.required_schema(), 6);
        d.schema = d.required_schema();
        d.validate().unwrap();
        let j = serde_json::to_value(&d).unwrap();
        let back: Design = serde_json::from_value(j).unwrap();
        assert_eq!(back, d);

        // Even with `shadow: none`, a present `shadow_style` bumps schema to 6 and round-trips.
        let d_none = with_tip_look(|l| {
            l.shadow = Shadow::None;
            l.shadow_style = Some(style.clone());
        });
        assert_eq!(d_none.required_schema(), 6);
        d_none.validate().unwrap();

        // Platform-specific looks with `shadow_style` also require schema 6.
        let mut plat = alert_design("plat-v6");
        if let DesignContent::Alert(a) = &mut plat.content {
            let mut l = look("{name} subbed");
            l.shadow_style = Some(style.clone());
            a.platform_events.insert(
                Platform::Kick,
                BTreeMap::from([(
                    EventKey::Sub,
                    EventLooks {
                        variations: vec![DesignVariation {
                            id: "kick-sub".into(),
                            name: "Kick sub".into(),
                            condition: None,
                            priority: 0,
                            weight: 1,
                            look: l,
                        }],
                    },
                )]),
            );
        }
        assert_eq!(plat.required_schema(), 6);
        let user = plat.into_user("u6".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
        assert_eq!(user.schema, 6);
        user.validate().unwrap();

        // `render_onto` preserves `shadow_style` on the rendered alert payload.
        let rules = crate::alert::default_rules();
        let e = live("tip", Platform::Twitch);
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a6", rule, var, &e);
        let (key, v) = pick(&d, &e).unwrap();
        render_onto(&mut a, &d, key, v, &e);
        let payload = serde_json::to_value(&a).unwrap();
        assert_eq!(payload["design"]["look"]["shadow_style"]["distance"], json!(4.2_f32));
        let rendered_back: RenderedAlert = serde_json::from_value(payload).unwrap();
        assert_eq!(rendered_back.design.unwrap().look.shadow_style, Some(style));

        // Exact plain error texts for invalid fields.
        let msg = err(&with_tip_look(|l| {
            l.shadow_style =
                Some(ShadowStyle { color: "nope".into(), opacity: 70, blur: 4.0, distance: 1.0, angle: 90 })
        }));
        assert!(msg.contains("look.shadow_style.color: \"nope\" isn't a colour; use #rrggbb."), "{msg}");
        let msg = err(&with_tip_look(|l| {
            l.shadow_style =
                Some(ShadowStyle { color: "#000000".into(), opacity: 101, blur: 4.0, distance: 1.0, angle: 90 })
        }));
        assert!(msg.contains("look.shadow_style.opacity: must be 0 to 100."), "{msg}");
        for bad_blur in [-0.1_f32, 40.1, f32::NAN, f32::INFINITY] {
            let msg = err(&with_tip_look(|l| {
                l.shadow_style =
                    Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: bad_blur, distance: 1.0, angle: 90 })
            }));
            assert!(msg.contains("look.shadow_style.blur: must be 0 to 40 px."), "{msg}");
        }
        for bad_dist in [-0.1_f32, 40.1, f32::NAN] {
            let msg = err(&with_tip_look(|l| {
                l.shadow_style =
                    Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: 4.0, distance: bad_dist, angle: 90 })
            }));
            assert!(msg.contains("look.shadow_style.distance: must be 0 to 40 px."), "{msg}");
        }
        let msg = err(&with_tip_look(|l| {
            l.shadow_style =
                Some(ShadowStyle { color: "#000000".into(), opacity: 70, blur: 4.0, distance: 1.0, angle: 360 })
        }));
        assert!(msg.contains("look.shadow_style.angle: must be 0 to 359 degrees."), "{msg}");
    }

    #[test]
    fn text_width_and_lines_pass_through_to_rendered_alert_payload() {
        let rules = crate::alert::default_rules();
        let e = live("tip", Platform::Twitch);
        let (rule, var) = select(&rules, &e).unwrap();
        let mut a = render("a1", rule, var, &e);
        let mut d = with_tip_look(|l| {
            l.text_width = TextWidth::Narrow;
            l.text_lines = 1;
        });
        d.schema = d.required_schema();
        let (key, v) = pick(&d, &e).unwrap();
        render_onto(&mut a, &d, key, v, &e);
        let payload = serde_json::to_value(&a).unwrap();
        assert_eq!(payload["design"]["look"]["text_width"], "narrow");
        assert_eq!(payload["design"]["look"]["text_lines"], 1);
        let back: RenderedAlert = serde_json::from_value(payload).unwrap();
        let look_out = &back.design.unwrap().look;
        assert_eq!(look_out.text_width, TextWidth::Narrow);
        assert_eq!(look_out.text_lines, 1);
    }

    #[test]
    fn tier_is_and_schema_bump_work_without_breaking_v1() {
        let v1 = alert_design("v1");
        assert_eq!(v1.required_schema(), SCHEMA);
        let u1 = v1.clone().into_user("u1".into(), Origin { kind: OriginKind::Duplicate, from: None, source: None }, 1);
        assert_eq!(u1.schema, 1);

        // TierIs bumps schema to 2 and validates 1..=3.
        let mut d_tier = alert_design("tier");
        if let DesignContent::Alert(a) = &mut d_tier.content {
            let sub = a.events.get_mut(&EventKey::Sub).unwrap();
            let mut t2 = sub.variations[0].clone();
            t2.id = "t2-only".into();
            t2.condition = Some(Condition::All { of: vec![Condition::TierIs { tier: 2 }] });
            sub.variations.push(t2);
        }
        assert_eq!(d_tier.required_schema(), 2);
        let u_tier =
            d_tier.clone().into_user("u2".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
        assert_eq!(u_tier.schema, 2);

        if let DesignContent::Alert(a) = &mut d_tier.content {
            a.events.get_mut(&EventKey::Sub).unwrap().variations[1].condition = Some(Condition::TierIs { tier: 4 });
        }
        assert!(d_tier.validate().is_err());

        // Jewels and platform_events also require schema 2.
        let mut d_jewels = alert_design("jewels");
        if let DesignContent::Alert(a) = &mut d_jewels.content {
            a.events.insert(
                EventKey::Jewels,
                EventLooks {
                    variations: vec![DesignVariation {
                        id: "j0".into(),
                        name: "J".into(),
                        condition: None,
                        priority: 0,
                        weight: 1,
                        look: look("{name}"),
                    }],
                },
            );
        }
        assert_eq!(d_jewels.required_schema(), 2);

        let mut d_plat = alert_design("plat");
        if let DesignContent::Alert(a) = &mut d_plat.content {
            a.platform_events.insert(Platform::Kick, BTreeMap::new());
        }
        assert_eq!(d_plat.required_schema(), 2);
    }

    #[test]
    fn scene_and_widget_design_validate_custom_code_with_schema_bump() {
        let mut scene = alert_design("scene-custom");
        scene.content = DesignContent::Scene(Scene {
            key: "in_game".into(),
            name: "In game".into(),
            width: 1920,
            height: 1080,
            background: None,
            layers: vec![Widget::new(
                "goal-1",
                WidgetKind::Goal,
                (40, 40, 400, 100),
                json!({
                    "goal_id": "",
                    "theme": "molten",
                    "custom": {
                        "enabled": true,
                        "html": "<div class=\"goal\">{title}: {current}/{target}</div>",
                        "css": ".goal { color: #eef0f4; }",
                        "fields": [{ "key": "bar_color", "label": "Bar", "type": "color", "default": "#33d4ff" }],
                        "field_values": { "bar_color": "#ffa424" }
                    }
                }),
            )],
        });
        assert_eq!(scene.required_schema(), 5);
        scene.validate().unwrap();

        if let DesignContent::Scene(ref mut s) = scene.content {
            s.layers[0].config["custom"]["html"] = json!("<script>alert(1)</script>");
        }
        assert!(scene.validate().is_err());

        let mut widget = alert_design("widget-custom");
        widget.content = DesignContent::Widget(WidgetContent {
            widget: WidgetKind::Counter,
            w: 320,
            h: 96,
            config: json!({
                "preset": "followers",
                "custom": {
                    "enabled": true,
                    "html": "<div>{label}: {count}</div>",
                    "css": "",
                    "fields": [],
                    "field_values": {}
                }
            }),
            style: json!({}),
        });
        assert_eq!(widget.required_schema(), 5);
        widget.validate().unwrap();

        if let DesignContent::Widget(ref mut w) = widget.content {
            w.config["custom"]["field_values"] = json!({ "undeclared": 1 });
        }
        let err = widget.validate().unwrap_err().to_string();
        assert!(err.starts_with("content.config.custom.field_values:"), "{err}");
    }

    #[test]
    fn custom_code_requires_schema_5_across_scene_theme_and_widget_designs() {
        assert_eq!(MAX_SCHEMA, 6);
        let mk_scene = |custom: serde_json::Value| {
            let mut d = alert_design("sc");
            d.content = DesignContent::Scene(Scene {
                key: "in_game".into(),
                name: "In game".into(),
                width: 1920,
                height: 1080,
                background: None,
                layers: vec![Widget::new("g", WidgetKind::Goal, (0, 0, 400, 100), json!({ "custom": custom }))],
            });
            d
        };
        let mk_theme = |custom: serde_json::Value| {
            let mut d = alert_design("th");
            d.content = DesignContent::Theme(ThemeContent {
                scenes: vec![Scene {
                    key: "in_game".into(),
                    name: "In game".into(),
                    width: 1920,
                    height: 1080,
                    background: None,
                    layers: vec![Widget::new(
                        "l",
                        WidgetKind::Label,
                        (0, 0, 300, 80),
                        json!({ "source": "latest_follower", "custom": custom }),
                    )],
                }],
                alert_design: None,
            });
            d
        };
        let mk_widget = |custom: serde_json::Value| {
            let mut d = alert_design("wg");
            d.content = DesignContent::Widget(WidgetContent {
                widget: WidgetKind::Goal,
                w: 400,
                h: 100,
                config: json!({ "custom": custom }),
                style: json!({}),
            });
            d
        };

        for custom in [
            json!({ "enabled": true }),
            json!({ "enabled": false, "html": "<p>{title}</p>" }),
            json!({ "enabled": false, "css": ".w{color:#fff}" }),
        ] {
            for d in [mk_scene(custom.clone()), mk_theme(custom.clone()), mk_widget(custom.clone())] {
                assert_eq!(d.required_schema(), 5, "custom={custom}");
                let u = d.into_user("u".into(), Origin { kind: OriginKind::Scratch, from: None, source: None }, 1);
                assert_eq!(u.schema, 5);
            }
        }

        for custom in [json!(null), json!({}), json!({ "enabled": false, "html": "", "css": "" })] {
            for d in [mk_scene(custom.clone()), mk_theme(custom.clone()), mk_widget(custom.clone())] {
                assert!(d.required_schema() <= 4, "custom={custom} got {}", d.required_schema());
            }
        }
    }

    fn release_env_enabled() -> bool {
        std::env::var("FERROCAST_RELEASE").ok().is_some_and(|v| {
            let t = v.trim();
            !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
        })
    }

    fn validate_backup_key_for_release(
        require_backup: bool,
        primary: &str,
        backup: &str,
        baked: &[String],
    ) -> std::result::Result<(), &'static str> {
        if primary.trim().is_empty() {
            return Err("primary STORE_CATALOG_KEY must be baked");
        }
        if require_backup {
            if backup.trim().is_empty() {
                return Err("STORE_CATALOG_BACKUP_KEY must be baked before release");
            }
            if baked.len() < 2 {
                return Err("release builds must bake both primary and backup Store catalog keys");
            }
            if primary.trim() == backup.trim() {
                return Err("STORE_CATALOG_BACKUP_KEY must differ from STORE_CATALOG_KEY");
            }
        } else if !backup.trim().is_empty() && primary.trim() == backup.trim() {
            return Err("STORE_CATALOG_BACKUP_KEY must differ from STORE_CATALOG_KEY");
        }
        Ok(())
    }

    #[test]
    fn release_build_requires_baked_store_catalog_backup_key() {
        assert!(validate_backup_key_for_release(false, STORE_CATALOG_KEY, "", &[STORE_CATALOG_KEY.into()]).is_ok());
        assert!(validate_backup_key_for_release(true, STORE_CATALOG_KEY, "", &[STORE_CATALOG_KEY.into()]).is_err());
        assert!(validate_backup_key_for_release(true, "keyA", "keyA", &["keyA".into(), "keyA".into()]).is_err());
        assert!(validate_backup_key_for_release(true, "keyA", "keyB", &["keyA".into(), "keyB".into()]).is_ok());

        let require_backup = cfg!(not(debug_assertions)) || release_env_enabled();
        assert_eq!(
            validate_backup_key_for_release(
                require_backup,
                STORE_CATALOG_KEY,
                STORE_CATALOG_BACKUP_KEY,
                &baked_catalog_keys(),
            ),
            Ok(())
        );
    }

    #[test]
    fn canonicalizable_and_41_css_render_kept_while_unsafe_css_drops_on_render() {
        let mut builtin = alert_design("builtin.plain");
        builtin.built_in = true;
        builtin.branded = true;
        if let DesignContent::Alert(ref mut a) = builtin.content {
            a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
                "/* v4.1 */ .fa-plate{border-radius:12px} .fa-text::before{content:\"PLAY \\25B6\\00a0\\00a0SP 00:00:12\"}".into();
        }
        builtin.canonicalize().unwrap();
        if let DesignContent::Alert(ref a) = builtin.content {
            let tip_css = &a.events.get(&EventKey::Tip).unwrap().variations[0].look.css;
            assert_eq!(
                tip_css,
                " .fa-plate{border-radius:12px} .fa-text::before{content:\"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"}"
            );
        }

        // Uncanonicalized 4.1 neon-kanban CSS still renders cleanly via render-time canonicalization.
        let mut kanban = alert_design("saved.neon_kanban");
        if let DesignContent::Alert(ref mut a) = kanban.content {
            a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css =
                ".fa-text::before{content:\"L\\A I\\A V\\A E\"}".into();
        }
        kanban.validate().unwrap();
        let e = live("tip", Platform::Twitch);
        let (k_key, k_dv) = pick(&kanban, &e).unwrap();
        let rules = crate::alert::default_rules();
        let (rule, var) = select(&rules, &e).unwrap();
        let mut rendered_kanban = render("a-kanban", rule, var, &e);
        render_onto(&mut rendered_kanban, &kanban, k_key, k_dv, &e);
        assert_eq!(rendered_kanban.css, ".fa-text::before{content:\"L\\A I\\A V\\A E\"}");
        assert_eq!(rendered_kanban.design.unwrap().look.css, ".fa-text::before{content:\"L\\A I\\A V\\A E\"}");

        let mut bad = builtin.clone();
        for unsafe_css in [
            "a{background:u\\72l(https://evil.test/p.png)}",
            "url(data:image/png;/*);background:url(https://x);b:url(*/)",
        ] {
            if let DesignContent::Alert(ref mut a) = bad.content {
                a.events.get_mut(&EventKey::Tip).unwrap().variations[0].look.css = unsafe_css.into();
            }
            assert!(bad.validate().is_err(), "{unsafe_css}");

            // Saved user design with blocked URL drops cleanly on render.
            let (key, dv) = pick(&bad, &e).unwrap();
            let mut a = render("a-saved", rule, var, &e);
            render_onto(&mut a, &bad, key, dv, &e);
            assert_eq!(a.css, "");
            assert_eq!(a.design.unwrap().look.css, "");
        }
    }
}
