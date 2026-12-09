//! Overlays: one OBS browser source holding positioned widgets (API.md §4 Overlays).
//!
//! The widget `config` is a JSON object owned by the overlay bundle; core only checks the
//! parts that keep the server safe (known kinds, sane geometry, bounded size).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::event::{Actor, Content, Event, EventKind, Millis, Platform};
use crate::layer::{Check, is_color, is_font_family};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidgetKind {
    Alerts,
    Chat,
    Events,
    Goal,
    Label,
    Viewers,
    /// A chat poll's live results.
    Poll,
    /// A giveaway: how to enter, then the winner.
    Giveaway,
    /// Scrolling credits roll at stream end.
    EndCredits,
    /// Floating/bouncing chat emotes bursting across the screen.
    EmoteWall,
    /// One pinned chat message shown until dismissed or timed out.
    ChatHighlight,
    /// Follower or paid-subscriber totals from the connected channels (`config.preset`).
    Counter,
    /// A static piece of the scene: image, text, shape, frame, webcam frame or the brand
    /// mark of a built-in design (`config.type`).
    Layer,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Widget {
    pub id: String,
    pub kind: WidgetKind,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    #[serde(default = "empty_object")]
    pub config: Value,
    /// The editor won't move or resize it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    /// Kept in the overlay but not shown on stream.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// Degrees, clockwise, around the centre.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rotation: f32,
    /// 0 (invisible) to 1.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub opacity: f32,
}

impl Widget {
    /// A widget with no rotation, full opacity, unlocked and shown.
    pub fn new(id: &str, kind: WidgetKind, (x, y, w, h): (i32, i32, i32, i32), config: Value) -> Self {
        Widget { id: id.into(), kind, x, y, w, h, config, locked: false, hidden: false, rotation: 0.0, opacity: 1.0 }
    }
}

fn empty_object() -> Value {
    json!({})
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(v: &f32) -> bool {
    *v == 0.0
}

fn one() -> f32 {
    1.0
}

fn is_one(v: &f32) -> bool {
    *v == 1.0
}

/// The design an overlay was made from ("Use" in the gallery), so a built-in keeps its mark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignRef {
    pub id: String,
    /// The scene key (`in_game`, `brb`…).
    pub scene: String,
    /// Set by the engine from the design, never by the client.
    #[serde(default)]
    pub branded: bool,
    /// The overlay changes when its design does (24 Oct pick 6A); set by the engine, and
    /// false once the overlay's layout is edited by hand.
    #[serde(default)]
    pub follows: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    pub id: String,
    pub name: String,
    /// The secret part of the overlay URL. Never logged; regenerating it kills old URLs.
    pub token: String,
    pub width: i32,
    pub height: i32,
    pub widgets: Vec<Widget>,
    pub updated_at: i64,
    /// The gallery design this overlay came from, if any.
    #[serde(default)]
    pub design: Option<DesignRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OverlayError {
    #[error("the name can't be empty or longer than 60 characters")]
    Name,
    #[error("the canvas must be between 320×180 and 7680×4320")]
    Size,
    #[error("an overlay can hold at most {0} widgets")]
    TooManyWidgets(usize),
    #[error("widget '{0}' is outside the canvas or has no size")]
    Geometry(String),
    #[error("widget '{0}': settings must be an object under 64 KB")]
    Config(String),
    #[error("two widgets share the id '{0}'")]
    DuplicateId(String),
    #[error("widget '{0}': rotation must be -360 to 360 degrees and opacity 0 to 1")]
    Transform(String),
    #[error("layer '{id}': {message}")]
    Layer { id: String, message: String },
    #[error("label '{id}': {message}")]
    Label { id: String, message: String },
    #[error("widget '{id}': {message}")]
    Style { id: String, message: String },
}

/// Supported stream label data sources (local only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelSource {
    LatestFollower,
    LatestSub,
    LatestGifter,
    LatestTip,
    LatestBits,
    LatestRaid,
    SessionFollows,
    SessionSubs,
    SessionBits,
    SessionTips,
    SessionRaids,
    TopTipSession,
    TopSupporterSession,
    MonthlyFollows,
    MonthlySubs,
    MonthlyBits,
    MonthlyTips,
    MonthlyRaids,
    TopTipMonthly,
    TopSupporterMonthly,
    AlltimeFollows,
    AlltimeSubs,
    AlltimeBits,
    AlltimeTips,
    AlltimeRaids,
    TopTipAlltime,
    TopSupporterAlltime,
    #[serde(alias = "combo_train")]
    HypeTrain,
}

impl LabelSource {
    pub const ALL: &[Self] = &[
        Self::LatestFollower,
        Self::LatestSub,
        Self::LatestGifter,
        Self::LatestTip,
        Self::LatestBits,
        Self::LatestRaid,
        Self::SessionFollows,
        Self::SessionSubs,
        Self::SessionBits,
        Self::SessionTips,
        Self::SessionRaids,
        Self::TopTipSession,
        Self::TopSupporterSession,
        Self::MonthlyFollows,
        Self::MonthlySubs,
        Self::MonthlyBits,
        Self::MonthlyTips,
        Self::MonthlyRaids,
        Self::TopTipMonthly,
        Self::TopSupporterMonthly,
        Self::AlltimeFollows,
        Self::AlltimeSubs,
        Self::AlltimeBits,
        Self::AlltimeTips,
        Self::AlltimeRaids,
        Self::TopTipAlltime,
        Self::TopSupporterAlltime,
        Self::HypeTrain,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LabelSource::LatestFollower => "latest_follower",
            LabelSource::LatestSub => "latest_sub",
            LabelSource::LatestGifter => "latest_gifter",
            LabelSource::LatestTip => "latest_tip",
            LabelSource::LatestBits => "latest_bits",
            LabelSource::LatestRaid => "latest_raid",
            LabelSource::SessionFollows => "session_follows",
            LabelSource::SessionSubs => "session_subs",
            LabelSource::SessionBits => "session_bits",
            LabelSource::SessionTips => "session_tips",
            LabelSource::SessionRaids => "session_raids",
            LabelSource::TopTipSession => "top_tip_session",
            LabelSource::TopSupporterSession => "top_supporter_session",
            LabelSource::MonthlyFollows => "monthly_follows",
            LabelSource::MonthlySubs => "monthly_subs",
            LabelSource::MonthlyBits => "monthly_bits",
            LabelSource::MonthlyTips => "monthly_tips",
            LabelSource::MonthlyRaids => "monthly_raids",
            LabelSource::TopTipMonthly => "top_tip_monthly",
            LabelSource::TopSupporterMonthly => "top_supporter_monthly",
            LabelSource::AlltimeFollows => "alltime_follows",
            LabelSource::AlltimeSubs => "alltime_subs",
            LabelSource::AlltimeBits => "alltime_bits",
            LabelSource::AlltimeTips => "alltime_tips",
            LabelSource::AlltimeRaids => "alltime_raids",
            LabelSource::TopTipAlltime => "top_tip_alltime",
            LabelSource::TopSupporterAlltime => "top_supporter_alltime",
            LabelSource::HypeTrain => "hype_train",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "latest_follower" => Some(Self::LatestFollower),
            "latest_sub" => Some(Self::LatestSub),
            "latest_gifter" => Some(Self::LatestGifter),
            "latest_tip" => Some(Self::LatestTip),
            "latest_bits" => Some(Self::LatestBits),
            "latest_raid" => Some(Self::LatestRaid),
            "session_follows" => Some(Self::SessionFollows),
            "session_subs" => Some(Self::SessionSubs),
            "session_bits" => Some(Self::SessionBits),
            "session_tips" => Some(Self::SessionTips),
            "session_raids" => Some(Self::SessionRaids),
            "top_tip_session" => Some(Self::TopTipSession),
            "top_supporter_session" => Some(Self::TopSupporterSession),
            "monthly_follows" => Some(Self::MonthlyFollows),
            "monthly_subs" => Some(Self::MonthlySubs),
            "monthly_bits" => Some(Self::MonthlyBits),
            "monthly_tips" => Some(Self::MonthlyTips),
            "monthly_raids" => Some(Self::MonthlyRaids),
            "top_tip_monthly" => Some(Self::TopTipMonthly),
            "top_supporter_monthly" => Some(Self::TopSupporterMonthly),
            "alltime_follows" => Some(Self::AlltimeFollows),
            "alltime_subs" => Some(Self::AlltimeSubs),
            "alltime_bits" => Some(Self::AlltimeBits),
            "alltime_tips" => Some(Self::AlltimeTips),
            "alltime_raids" => Some(Self::AlltimeRaids),
            "top_tip_alltime" => Some(Self::TopTipAlltime),
            "top_supporter_alltime" => Some(Self::TopSupporterAlltime),
            "hype_train" | "combo_train" => Some(Self::HypeTrain),
            _ => None,
        }
    }

    pub fn is_train(self) -> bool {
        matches!(self, Self::HypeTrain)
    }

    pub fn is_monthly(self) -> bool {
        matches!(
            self,
            Self::MonthlyFollows
                | Self::MonthlySubs
                | Self::MonthlyBits
                | Self::MonthlyTips
                | Self::MonthlyRaids
                | Self::TopTipMonthly
                | Self::TopSupporterMonthly
        )
    }
}

fn default_label_template() -> String {
    "{value}".into()
}
fn default_label_theme() -> String {
    "molten".into()
}
fn default_train_window_s() -> u32 {
    120
}
fn default_train_step_s() -> u32 {
    15
}
fn default_train_max_s() -> u32 {
    300
}
fn default_train_threshold() -> u32 {
    3
}

/// Typed options for a `WidgetKind::Label` widget config JSON object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelOptions {
    pub source: LabelSource,
    #[serde(default = "default_label_template")]
    pub template: String,
    #[serde(default = "default_label_theme")]
    pub theme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default)]
    pub timezone_offset_min: i32,
    #[serde(default = "default_train_window_s")]
    pub train_window_s: u32,
    #[serde(default = "default_train_step_s")]
    pub train_step_s: u32,
    #[serde(default = "default_train_max_s")]
    pub train_max_s: u32,
    #[serde(default = "default_train_threshold")]
    pub train_threshold: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_anim: Option<crate::design::TextAnim>,
    /// 4.1: what the letters do while the label shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_loop: Option<crate::design::TextLoop>,
}

/// Validates a `WidgetKind::Label` config object and parses its typed [`LabelOptions`].
pub fn validate_label(config: &Value) -> Result<LabelOptions, String> {
    let Some(obj) = config.as_object() else {
        return Err("config: must be an object.".into());
    };
    let Some(raw_src) = obj.get("source").and_then(Value::as_str) else {
        return Err("config.source: pick a label source.".into());
    };
    if LabelSource::parse(raw_src).is_none() {
        return Err(format!("config.source: unknown label source '{raw_src}'."));
    }
    if let Some(t) = obj.get("template") {
        let Some(s) = t.as_str() else {
            return Err("config.template: must be text.".into());
        };
        if s.chars().count() > 240 {
            return Err("config.template: can be up to 240 characters.".into());
        }
        crate::template::Template::parse(s).map_err(|e| format!("config.template: {e}."))?;
    }
    if let Some(theme) = obj.get("theme") {
        let Some(t) = theme.as_str() else {
            return Err("config.theme: must be text.".into());
        };
        if t.is_empty() || t.len() > 40 || !t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            return Err("config.theme: use a valid theme id.".into());
        }
    }
    if let Some(anim) = obj.get("text_anim").filter(|v| !v.is_null()) {
        let Some(s) = anim.as_str() else {
            return Err("config.text_anim: must be text.".into());
        };
        if !crate::design::TEXT_ANIM_NAMES.contains(&s) {
            return Err(format!(
                "config.text_anim: \"{}\" isn't one of {}.",
                s.chars().take(40).collect::<String>(),
                crate::design::TEXT_ANIM_NAMES.join(", ")
            ));
        }
    }
    if let Some(l) = obj.get("text_loop").filter(|v| !v.is_null()) {
        let Some(s) = l.as_str() else {
            return Err("config.text_loop: must be text.".into());
        };
        if !crate::design::TEXT_LOOP_NAMES.contains(&s) {
            return Err(format!(
                "config.text_loop: \"{}\" isn't one of {}.",
                s.chars().take(40).collect::<String>(),
                crate::design::TEXT_LOOP_NAMES.join(", ")
            ));
        }
    }
    let opts: LabelOptions =
        serde_json::from_value(config.clone()).map_err(|e| format!("config: invalid label options ({e})."))?;
    if let Some(ref tz) = opts.timezone
        && !crate::labels::is_supported_timezone(tz)
    {
        return Err(format!("config.timezone: unsupported timezone '{tz}'."));
    }
    if !(-720..=840).contains(&opts.timezone_offset_min) {
        return Err("config.timezone_offset_min: must be -720 to 840 minutes.".into());
    }
    if !(10..=3600).contains(&opts.train_window_s) {
        return Err("config.train_window_s: must be 10 to 3600 seconds.".into());
    }
    if !(1..=600).contains(&opts.train_step_s) {
        return Err("config.train_step_s: must be 1 to 600 seconds.".into());
    }
    if !(10..=7200).contains(&opts.train_max_s) {
        return Err("config.train_max_s: must be 10 to 7200 seconds.".into());
    }
    if opts.train_max_s < opts.train_window_s {
        return Err("config.train_max_s: must be at least train_window_s.".into());
    }
    if !(1..=50).contains(&opts.train_threshold) {
        return Err("config.train_threshold: must be 1 to 50 events.".into());
    }
    Ok(opts)
}

pub const MAX_WIDGETS: usize = 40;
const MAX_CONFIG_BYTES: usize = 64 * 1024;

/// The canvas size every overlay must keep: 320×180 up to 7680×4320.
pub fn check_size(width: i32, height: i32) -> Result<(), OverlayError> {
    if (320..=7680).contains(&width) && (180..=4320).contains(&height) { Ok(()) } else { Err(OverlayError::Size) }
}

impl Overlay {
    /// True when a layer of this overlay shows or plays the library file `media_id` (a picture, a
    /// video, its Mac copy or poster, or a sound).
    pub fn uses_media(&self, media_id: &str) -> bool {
        const LAYER_MEDIA_KEYS: [&str; 5] = ["media", "alt_media", "poster", "on_show_media", "loop_media"];
        self.widgets
            .iter()
            .filter(|w| w.kind == WidgetKind::Layer)
            .any(|w| LAYER_MEDIA_KEYS.iter().any(|k| w.config.get(*k).and_then(Value::as_str) == Some(media_id)))
    }

    pub fn validate(&self) -> Result<(), OverlayError> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(OverlayError::Name);
        }
        check_size(self.width, self.height)?;
        if self.widgets.len() > MAX_WIDGETS {
            return Err(OverlayError::TooManyWidgets(MAX_WIDGETS));
        }
        let mut ids = std::collections::HashSet::new();
        for w in &self.widgets {
            if !ids.insert(w.id.as_str()) {
                return Err(OverlayError::DuplicateId(w.id.clone()));
            }
            let fits = w.w > 0
                && w.h > 0
                && w.x >= 0
                && w.y >= 0
                && w.x.checked_add(w.w).is_some_and(|r| r <= self.width)
                && w.y.checked_add(w.h).is_some_and(|b| b <= self.height);
            if !fits {
                return Err(OverlayError::Geometry(w.id.clone()));
            }
            let size = serde_json::to_string(&w.config).map(|s| s.len()).unwrap_or(usize::MAX);
            if !w.config.is_object() || size > MAX_CONFIG_BYTES {
                return Err(OverlayError::Config(w.id.clone()));
            }
            if !(w.rotation.is_finite() && (-360.0..=360.0).contains(&w.rotation))
                || !(w.opacity.is_finite() && (0.0..=1.0).contains(&w.opacity))
            {
                return Err(OverlayError::Transform(w.id.clone()));
            }
            if w.kind == WidgetKind::Layer {
                crate::layer::validate(&w.config)
                    .map_err(|message| OverlayError::Layer { id: w.id.clone(), message })?;
            } else {
                if w.kind == WidgetKind::Label {
                    validate_label(&w.config).map_err(|message| OverlayError::Label { id: w.id.clone(), message })?;
                }
                validate_widget_config(w.kind, &w.config)
                    .map_err(|message| OverlayError::Style { id: w.id.clone(), message })?;
                if let Some(style) = w.config.get("style") {
                    crate::layer::validate_widget_style(style)
                        .map_err(|message| OverlayError::Style { id: w.id.clone(), message })?;
                }
            }
        }
        if let Some(d) = &self.design
            && (d.id.is_empty() || d.id.len() > 80 || d.scene.is_empty() || d.scene.len() > 40)
        {
            return Err(OverlayError::Layer { id: "design".into(), message: "the design link is damaged".into() });
        }
        Ok(())
    }

    /// Validates the overlay and canonicalizes every widget's CSS and custom HTML in place.
    pub fn canonicalize(&mut self) -> Result<(), OverlayError> {
        self.validate()?;
        for w in &mut self.widgets {
            if w.kind == WidgetKind::Layer {
                crate::layer::canonicalize_layer_config(&mut w.config)
                    .map_err(|message| OverlayError::Layer { id: w.id.clone(), message })?;
            } else {
                canonicalize_widget_config(w.kind, &mut w.config)
                    .map_err(|message| OverlayError::Style { id: w.id.clone(), message })?;
            }
            let size = serde_json::to_string(&w.config).map(|s| s.len()).unwrap_or(usize::MAX);
            if size > MAX_CONFIG_BYTES {
                return Err(OverlayError::Config(w.id.clone()));
            }
        }
        Ok(())
    }

    /// Whether the overlay still shows the brand mark a built-in design carries.
    pub fn has_brand_layer(&self) -> bool {
        self.widgets.iter().any(|w| {
            w.kind == WidgetKind::Layer && !w.hidden && w.config.get("type").and_then(Value::as_str) == Some("brand")
        })
    }

    /// Whether this overlay shows chat (so the server only streams chat where needed).
    pub fn wants_chat(&self) -> bool {
        self.widgets.iter().any(|w| w.kind == WidgetKind::Chat)
    }

    pub fn wants_alerts(&self) -> bool {
        self.widgets.iter().any(|w| w.kind == WidgetKind::Alerts)
    }

    pub fn wants_emotes(&self) -> bool {
        self.widgets.iter().any(|w| w.kind == WidgetKind::EmoteWall)
    }

    /// Live `chat_message` and moderation frames go to both Chat and Emote Wall widgets.
    pub fn wants_chat_events(&self) -> bool {
        self.wants_chat() || self.wants_emotes()
    }

    /// Whether a layer here moves or plays with the music (a motion background, the music
    /// piece or a sound element), so only these overlays get the many `music` frames.
    pub fn wants_music(&self) -> bool {
        self.widgets.iter().any(|w| {
            w.kind == WidgetKind::Layer
                && w.config.get("type").and_then(|t| t.as_str()).is_some_and(|t| matches!(t, "fx" | "music" | "sound"))
        })
    }
}

/// Starting layouts for "New overlay". `starter` is what first-run setup creates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Starter,
    AlertsOnly,
    ChatOnly,
    Blank,
}

/// The widgets for a preset on a 1920×1080 canvas. Ids are stable per preset so tests and
/// the editor can refer to them.
pub fn preset_widgets(preset: Preset) -> Vec<Widget> {
    let alerts =
        Widget::new("alerts", WidgetKind::Alerts, (560, 80, 800, 420), json!({ "theme": "molten", "rule_ids": null }));
    let chat = Widget::new(
        "chat",
        WidgetKind::Chat,
        (40, 560, 520, 480),
        json!({ "platforms": [], "max_messages": 30, "fade_after_s": null, "show_badges": true,
                "show_platform": true, "hide_commands": true, "hide_bots": true, "font_size": 20,
                "theme": "daylight", "style": { "variant": "clean_glass" } }),
    );
    let events = Widget::new(
        "events",
        WidgetKind::Events,
        (1500, 40, 380, 320),
        json!({ "kinds": ["follow", "subscription", "gift_batch", "platform_gift", "paid_message", "tip", "raid"],
                "max_items": 6, "theme": "daylight", "style": { "variant": "clean_glass" } }),
    );
    match preset {
        Preset::Starter => vec![alerts, chat, events],
        Preset::AlertsOnly => vec![alerts],
        Preset::ChatOnly => vec![Widget { x: 40, y: 40, w: 520, h: 1000, ..chat }],
        Preset::Blank => vec![],
    }
}

/// The widgets for a preset on a `width`×`height` canvas: the 1920×1080 layout, scaled.
/// At 1920×1080 this is exactly [`preset_widgets`].
pub fn preset_widgets_for(preset: Preset, width: i32, height: i32) -> Vec<Widget> {
    scale_widgets(&preset_widgets(preset), (1920, 1080), (width, height))
}

/// Moves and resizes widgets from a `from` canvas to a `to` canvas.
///
/// The box scales on each axis in proportion. Both edges are scaled and rounded, so neighbours
/// that touched still touch; a widget keeps at least 1 px and always stays inside the new canvas.
/// Pictures keep their shape: an `image`, `video`, `webcam` or `brand` layer is not stretched
/// with the canvas but fitted inside its scaled box at its own proportions and centred in it (a
/// layer that covers the whole source canvas is a background and still fills it; a turned one
/// is fitted by its turned outline, so it doesn't spill out of the box). Text sizes
/// (`font_size`, a text layer's `size`, a music layer's `title_size`, a widget style's
/// `font_size`, `title_size` and `value_size`, the emote wall's `size`) scale by the smaller of
/// the two axis factors, kept inside the range each allows; a size the config doesn't set stays
/// unset. Everything else in `config` stays as it is. An empty `from` canvas, or the same canvas,
/// returns the widgets unchanged.
pub fn scale_widgets(widgets: &[Widget], from: (i32, i32), to: (i32, i32)) -> Vec<Widget> {
    if from.0 <= 0 || from.1 <= 0 || to.0 <= 0 || to.1 <= 0 || from == to {
        return widgets.to_vec();
    }
    // One axis: (start, length) on a `from`-long axis → the same on a `to`-long axis.
    let axis = |start: i32, len: i32, from: i32, to: i32| -> (i32, i32) {
        let edge = |v: i64| (v * i64::from(to) + i64::from(from) / 2).div_euclid(i64::from(from));
        let a = edge(i64::from(start)).clamp(0, i64::from(to) - 1);
        let b = edge(i64::from(start) + i64::from(len)).clamp(a + 1, i64::from(to));
        (a as i32, (b - a) as i32)
    };
    let factor = (f64::from(to.0) / f64::from(from.0)).min(f64::from(to.1) / f64::from(from.1));
    widgets
        .iter()
        .map(|w| {
            let (mut x, mut nw) = axis(w.x, w.w, from.0, to.0);
            let (mut y, mut nh) = axis(w.y, w.h, from.1, to.1);
            if keeps_its_shape(w, from) && w.w > 0 && w.h > 0 {
                if let Some((fx, fy, fw, fh)) = fit_turned(w, (x, y, nw, nh), to) {
                    (x, y, nw, nh) = (fx, fy, fw, fh);
                } else {
                    // The largest box of the original proportions that fits the scaled one.
                    let (fw, fh) = if i64::from(nw) * i64::from(w.h) <= i64::from(nh) * i64::from(w.w) {
                        (nw, ((i64::from(nw) * i64::from(w.h) + i64::from(w.w) / 2) / i64::from(w.w)).max(1) as i32)
                    } else {
                        ((((i64::from(nh) * i64::from(w.w)) + i64::from(w.h) / 2) / i64::from(w.h)).max(1) as i32, nh)
                    };
                    x += (nw - fw) / 2;
                    y += (nh - fh) / 2;
                    (nw, nh) = (fw, fh);
                }
            }
            let mut out = Widget { x, y, w: nw, h: nh, ..w.clone() };
            scale_text_sizes(&mut out, factor);
            out
        })
        .collect()
}

/// A turned picture (rotation not a half-turn multiple): the box, at its own proportions and
/// centred in the scaled box `(x, y, w, h)`, as large as it can be while the turned shape's
/// bounding box stays inside the scaled box and the unturned box inside the canvas. `None` for a
/// widget that isn't turned this way.
fn fit_turned(w: &Widget, (x, y, nw, nh): (i32, i32, i32, i32), to: (i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let t = f64::from(w.rotation).to_radians();
    let (c, s) = (t.cos().abs(), t.sin().abs());
    if s < 1e-6 || !t.is_finite() {
        return None;
    }
    let (ow, oh) = (f64::from(w.w), f64::from(w.h));
    let (bw, bh) = (ow * c + oh * s, ow * s + oh * c);
    let (cx, cy) = (f64::from(x) + f64::from(nw) / 2.0, f64::from(y) + f64::from(nh) / 2.0);
    let scale = (f64::from(nw) / bw)
        .min(f64::from(nh) / bh)
        .min(2.0 * cx.min(f64::from(to.0) - cx) / ow)
        .min(2.0 * cy.min(f64::from(to.1) - cy) / oh);
    let (fw, fh) = ((ow * scale).round().max(1.0), (oh * scale).round().max(1.0));
    let fx = (cx - fw / 2.0).round().clamp(0.0, f64::from(to.0) - fw);
    let fy = (cy - fh / 2.0).round().clamp(0.0, f64::from(to.1) - fh);
    Some((fx as i32, fy as i32, fw as i32, fh as i32))
}

/// A picture-like layer that isn't a full-canvas background.
fn keeps_its_shape(w: &Widget, from: (i32, i32)) -> bool {
    if w.kind != WidgetKind::Layer {
        return false;
    }
    let picture = matches!(w.config.get("type").and_then(Value::as_str), Some("image" | "video" | "webcam" | "brand"));
    let background = i64::from(w.w) * 100 >= i64::from(from.0) * 95 && i64::from(w.h) * 100 >= i64::from(from.1) * 95;
    picture && !background
}

/// Scales the text sizes in a widget's config by `factor`, inside the range each allows.
fn scale_text_sizes(w: &mut Widget, factor: f64) {
    let layer_type = w.config.get("type").and_then(Value::as_str).map(str::to_owned);
    let top: Option<(&str, f64, f64)> = match (w.kind, layer_type.as_deref()) {
        (WidgetKind::Layer, Some("text")) => Some(("size", 6.0, 400.0)),
        (WidgetKind::Layer, Some("music")) => Some(("title_size", 8.0, 160.0)),
        (WidgetKind::Chat, _) => Some(("font_size", 10.0, 72.0)),
        (WidgetKind::ChatHighlight, _) => Some(("font_size", 14.0, 48.0)),
        (WidgetKind::EmoteWall, _) => Some(("size", 24.0, 128.0)),
        (WidgetKind::Layer, _) => None,
        _ => Some(("font_size", 8.0, 120.0)),
    };
    let Some(config) = w.config.as_object_mut() else { return };
    if let Some((key, lo, hi)) = top {
        scale_number(config, key, factor, lo, hi);
    }
    if let Some(style) = config.get_mut("style").and_then(Value::as_object_mut) {
        for key in ["font_size", "title_size", "value_size"] {
            scale_number(style, key, factor, 8.0, 120.0);
        }
    }
}

/// `obj[key] = clamp(obj[key] × factor)` for a number that is there; a whole number stays whole.
fn scale_number(obj: &mut serde_json::Map<String, Value>, key: &str, factor: f64, lo: f64, hi: f64) {
    let Some(v) = obj.get(key).filter(|v| v.is_number()) else { return };
    let Some(n) = v.as_f64() else { return };
    let scaled = (n * factor).clamp(lo, hi);
    // Leave a size that was already outside the range alone rather than pull it in.
    if n < lo || n > hi {
        return;
    }
    let out =
        if v.is_u64() || v.is_i64() { json!(scaled.round() as i64) } else { json!((scaled * 10.0).round() / 10.0) };
    obj.insert(key.to_string(), out);
}

/// A new overlay's draft (`id`, `token` and time are set when it is saved): a copy of `source`
/// scaled to `size` (its own size when `None`). It keeps the source's design link but stops
/// following that design, because the layout is now its own.
pub fn copy_overlay(source: &Overlay, name: &str, size: Option<(i32, i32)>) -> Overlay {
    let (width, height) = size.unwrap_or((source.width, source.height));
    let design = source.design.clone().map(|d| DesignRef { follows: false, ..d });
    Overlay {
        id: String::new(),
        name: name.to_string(),
        token: String::new(),
        width,
        height,
        widgets: scale_widgets(&source.widgets, (source.width, source.height), (width, height)),
        updated_at: 0,
        design,
    }
}

/// Hostnames Ferrocast already uses for Twitch, Kick, YouTube, 7TV, BTTV, and FFZ emotes.
pub const EMOTE_CDN_HOSTS: &[&str] = &[
    "static-cdn.jtvnw.net",
    "files.kick.com",
    "images.kick.com",
    "cdn.7tv.app",
    "cdn.betterttv.net",
    "cdn.frankerfacez.com",
    "yt3.ggpht.com",
];

pub const CREDITS_SECTIONS: &[&str] = &["followers", "subs", "gifters", "tippers", "raiders", "mods"];
pub const EMOTE_WALL_PHYSICS: &[&str] = &["bounce", "rain", "fountain"];
pub const COUNTER_PRESETS: &[&str] = &["followers", "paid_subs", "custom"];
pub const COUNTER_LOOKS: &[&str] = &["big_number", "compact_pill", "flip", "per_platform"];
pub const COUNTER_MOTIONS: &[&str] = &["roll", "pop", "none"];
pub const COUNTER_PLATFORMS: &[&str] = &["twitch", "youtube", "kick"];
pub const COUNTER_METRICS: &[&str] = &["followers", "paid_subs"];
/// The most a counter's goal can be set to.
pub const COUNTER_MAX_GOAL: u64 = 100_000_000;
pub const WIDGET_THEMES: &[&str] = &["molten", "daylight", "arcade", "minimal", "sticker"];
pub const EMOTE_WALL_MAX_CAP: u64 = 120;

/// Accepts only `https://` URLs with no userinfo/port/backslash/whitespace/control characters and
/// an exact hostname match in [`EMOTE_CDN_HOSTS`].
pub fn is_trusted_emote_cdn(raw: &str) -> bool {
    if raw.len() > 512 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(':')
        || authority.contains('\\')
        || !authority.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        || !rest[authority.len()..].starts_with('/')
        || rest.len() <= authority.len() + 1
    {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    EMOTE_CDN_HOSTS.contains(&host.as_str())
}

/// A pinned chat message displayed in a `chat_highlight` overlay widget until dismissed or timed out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatHighlight {
    pub id: String,
    pub event_id: String,
    pub source_id: Option<String>,
    pub platform: Platform,
    pub actor: Actor,
    pub content: Content,
    pub is_action: bool,
    pub pinned_at: Millis,
    pub expires_at: Option<Millis>,
}

impl ChatHighlight {
    pub fn from_event(id: String, event: &Event, pinned_at: Millis, expires_at: Option<Millis>) -> Option<Self> {
        let EventKind::ChatMessage { actor, content, is_action, .. } = &event.kind else {
            return None;
        };
        Some(Self {
            id,
            event_id: event.id.clone(),
            source_id: event.source_id.clone(),
            platform: event.platform,
            actor: actor.clone(),
            content: content.clone(),
            is_action: *is_action,
            pinned_at,
            expires_at,
        })
    }
}

fn check_theme(obj: &serde_json::Map<String, Value>) -> Check {
    if let Some(theme) = obj.get("theme").filter(|v| !v.is_null()) {
        let s = theme.as_str().ok_or_else(|| "config.theme: must be text.".to_string())?;
        if !WIDGET_THEMES.contains(&s) {
            return Err("config.theme: choose molten, daylight, arcade, minimal or sticker.".into());
        }
    }
    Ok(())
}

fn check_optional_color(obj: &serde_json::Map<String, Value>, key: &str) -> Check {
    if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
        let s = v.as_str().ok_or_else(|| format!("config.{key}: must be a hex colour like #eef0f5."))?;
        if !s.is_empty() && !is_color(s) {
            return Err(format!("config.{key}: use a hex colour like #eef0f5 or clear it for the theme default."));
        }
    }
    Ok(())
}

fn check_optional_bool(obj: &serde_json::Map<String, Value>, key: &str) -> Check {
    if let Some(v) = obj.get(key)
        && !v.is_null()
        && !v.is_boolean()
    {
        return Err(format!("config.{key}: must be true or false."));
    }
    Ok(())
}

/// Live-state variable names a widget's `config.custom.html` may interpolate in addition to
/// `KNOWN_VARS` and its declared `custom.fields` keys.
pub fn widget_builtin_vars(kind: WidgetKind) -> &'static [&'static str] {
    match kind {
        WidgetKind::Alerts | WidgetKind::Chat | WidgetKind::Events => &[],
        WidgetKind::ChatHighlight => &["color"],
        WidgetKind::EmoteWall => &["total"],
        WidgetKind::Goal => &["title", "kind", "current", "target", "percent", "remaining"],
        WidgetKind::Label => &["label"],
        WidgetKind::Viewers => &["total", "twitch", "youtube", "kick"],
        WidgetKind::Poll => &["question", "total", "closed", "status"],
        WidgetKind::Giveaway => &["prize", "keyword", "entries", "winner", "open", "status"],
        WidgetKind::EndCredits => &["title", "total"],
        WidgetKind::Counter => &["label", "goal", "percent", "remaining", "twitch", "youtube", "kick"],
        WidgetKind::Layer => &["text", "label", "time", "title", "artist", "playing"],
    }
}

/// Re-canonicalizes widget `config.css` and `config.custom` at render time, dropping any
/// unsafe blocks so previously saved overlays render safely.
pub fn safe_render_widgets(widgets: &[Widget]) -> Vec<Widget> {
    widgets
        .iter()
        .cloned()
        .map(|mut w| {
            if w.kind == WidgetKind::Layer {
                crate::layer::safe_render_layer_config(&mut w.config);
            } else if let Some(custom) =
                w.config.as_object_mut().and_then(|o| o.get_mut("custom")).filter(|v| !v.is_null())
            {
                crate::layer::safe_render_widget_custom(custom);
            }
            w
        })
        .collect()
}

/// Validates and canonicalizes `config.custom` (if present) on a non-layer widget config.
pub fn canonicalize_widget_config(kind: WidgetKind, config: &mut Value) -> Check {
    validate_widget_config(kind, config)?;
    if let Some(custom) = config.as_object_mut().and_then(|o| o.get_mut("custom")).filter(|v| !v.is_null()) {
        crate::layer::canonicalize_widget_custom(custom, widget_builtin_vars(kind))?;
    }
    Ok(())
}

/// Validates widget `config` for custom code (`config.custom`, any kind) and interactive
/// widget kinds (`end_credits`, `emote_wall`, `chat_highlight`, `counter`).
pub fn validate_widget_config(kind: WidgetKind, config: &Value) -> Check {
    let obj = config.as_object().ok_or_else(|| "config: must be an object.".to_string())?;
    if let Some(custom) = obj.get("custom").filter(|v| !v.is_null()) {
        crate::layer::validate_widget_custom(custom, widget_builtin_vars(kind))?;
    }
    if !matches!(kind, WidgetKind::EndCredits | WidgetKind::EmoteWall | WidgetKind::ChatHighlight | WidgetKind::Counter)
    {
        return Ok(());
    }
    check_theme(obj)?;
    match kind {
        WidgetKind::EndCredits => {
            if let Some(title) = obj.get("title").filter(|v| !v.is_null()) {
                let t = title.as_str().ok_or_else(|| "config.title: must be text.".to_string())?;
                if t.chars().count() > 80 || t.chars().any(char::is_control) {
                    return Err("config.title: keep the heading on one line up to 80 characters.".into());
                }
            }
            if let Some(sections) = obj.get("sections") {
                let arr =
                    sections.as_array().ok_or_else(|| "config.sections: must be a list of sections.".to_string())?;
                if arr.is_empty() || arr.len() > CREDITS_SECTIONS.len() {
                    return Err("config.sections: choose 1 to 6 credits sections.".into());
                }
                let mut seen = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item.as_str().ok_or_else(|| "config.sections: each section must be text.".to_string())?;
                    if !CREDITS_SECTIONS.contains(&s) {
                        return Err(format!("config.sections: unknown section '{s}'."));
                    }
                    if seen.contains(&s) {
                        return Err(format!("config.sections: '{s}' is listed twice."));
                    }
                    seen.push(s);
                }
            }
            if let Some(speed) = obj.get("speed") {
                let n = speed
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| "config.speed: scroll speed must be a number from 20 to 300.".to_string())?;
                if !(20.0..=300.0).contains(&n) {
                    return Err("config.speed: scroll speed must be between 20 and 300.".into());
                }
            }
            if let Some(font) = obj.get("font").filter(|v| !v.is_null()) {
                let f = font.as_str().ok_or_else(|| "config.font: must be a font name.".to_string())?;
                if !is_font_family(f) {
                    return Err("config.font: choose one of the built-in fonts or \"system\".".into());
                }
            }
            check_optional_color(obj, "text_color")?;
            check_optional_color(obj, "accent_color")?;
            check_optional_color(obj, "background")?;
            check_optional_bool(obj, "loop")?;
        }
        WidgetKind::EmoteWall => {
            if let Some(platforms) = obj.get("platforms") {
                let arr =
                    platforms.as_array().ok_or_else(|| "config.platforms: must be a list of platforms.".to_string())?;
                if arr.len() > 3 {
                    return Err("config.platforms: choose from twitch, youtube and kick.".into());
                }
                let mut seen = Vec::with_capacity(arr.len());
                for item in arr {
                    let p = item.as_str().ok_or_else(|| "config.platforms: each platform must be text.".to_string())?;
                    if !matches!(p, "twitch" | "youtube" | "kick") {
                        return Err("config.platforms: choose from twitch, youtube and kick.".into());
                    }
                    if seen.contains(&p) {
                        return Err(format!("config.platforms: '{p}' is listed twice."));
                    }
                    seen.push(p);
                }
            }
            if let Some(max) = obj.get("max_emotes") {
                let n = max
                    .as_u64()
                    .ok_or_else(|| "config.max_emotes: must be a whole number from 5 to 120.".to_string())?;
                if !(5..=EMOTE_WALL_MAX_CAP).contains(&n) {
                    return Err("config.max_emotes: must be a whole number from 5 to 120.".into());
                }
            }
            if let Some(size) = obj.get("size") {
                let n = size
                    .as_u64()
                    .ok_or_else(|| "config.size: must be a whole number from 24 to 128 px.".to_string())?;
                if !(24..=128).contains(&n) {
                    return Err("config.size: must be between 24 and 128 px.".into());
                }
            }
            if let Some(lifetime) = obj.get("lifetime_s") {
                let n = lifetime
                    .as_f64()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| "config.lifetime_s: must be a number from 1 to 20 seconds.".to_string())?;
                if !(1.0..=20.0).contains(&n) {
                    return Err("config.lifetime_s: must be between 1 and 20 seconds.".into());
                }
            }
            if let Some(physics) = obj.get("physics") {
                let p =
                    physics.as_str().ok_or_else(|| "config.physics: must be bounce, rain or fountain.".to_string())?;
                if !EMOTE_WALL_PHYSICS.contains(&p) {
                    return Err("config.physics: choose bounce, rain or fountain.".into());
                }
            }
        }
        WidgetKind::ChatHighlight => {
            if let Some(dur) = obj.get("duration_s").filter(|v| !v.is_null()) {
                let n = dur.as_u64().ok_or_else(|| {
                    "config.duration_s: leave empty to stay until dismissed, or pick 5 to 3600 seconds.".to_string()
                })?;
                if !(5..=3600).contains(&n) {
                    return Err(
                        "config.duration_s: leave empty to stay until dismissed, or pick 5 to 3600 seconds.".into()
                    );
                }
            }
            if let Some(size) = obj.get("font_size") {
                let n = size
                    .as_u64()
                    .ok_or_else(|| "config.font_size: must be a whole number from 14 to 48 px.".to_string())?;
                if !(14..=48).contains(&n) {
                    return Err("config.font_size: must be between 14 and 48 px.".into());
                }
            }
            check_optional_bool(obj, "show_badges")?;
            check_optional_bool(obj, "show_platform")?;
        }
        WidgetKind::Counter => check_counter(obj)?,
        _ => {}
    }
    Ok(())
}

fn check_counter_choice(obj: &serde_json::Map<String, Value>, key: &str, allowed: &[&str]) -> Check {
    if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
        let s = v.as_str().ok_or_else(|| format!("config.{key}: must be text."))?;
        if !allowed.contains(&s) {
            return Err(format!("config.{key}: choose {}.", allowed.join(", ")));
        }
    }
    Ok(())
}

/// A list of distinct names from `allowed` (1 to all of them).
fn check_counter_list(obj: &serde_json::Map<String, Value>, key: &str, allowed: &[&str]) -> Check {
    let Some(v) = obj.get(key).filter(|v| !v.is_null()) else {
        return Ok(());
    };
    let arr = v.as_array().ok_or_else(|| format!("config.{key}: must be a list."))?;
    if arr.is_empty() || arr.len() > allowed.len() {
        return Err(format!("config.{key}: choose at least one of {}.", allowed.join(", ")));
    }
    let mut seen: Vec<&str> = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| format!("config.{key}: each entry must be text."))?;
        if !allowed.contains(&s) {
            return Err(format!("config.{key}: choose from {}.", allowed.join(", ")));
        }
        if seen.contains(&s) {
            return Err(format!("config.{key}: '{s}' is listed twice."));
        }
        seen.push(s);
    }
    Ok(())
}

/// `counter` config: `preset` (followers, paid_subs or custom), for custom the `platforms` and
/// `metrics` to add up, `look`, `label`, an optional `goal` and the digit `motion`. (`style` is
/// the widget's own appearance object, so the counter's look is `look`.)
fn check_counter(obj: &serde_json::Map<String, Value>) -> Check {
    check_counter_choice(obj, "preset", COUNTER_PRESETS)?;
    check_counter_choice(obj, "look", COUNTER_LOOKS)?;
    check_counter_choice(obj, "motion", COUNTER_MOTIONS)?;
    check_counter_list(obj, "platforms", COUNTER_PLATFORMS)?;
    check_counter_list(obj, "metrics", COUNTER_METRICS)?;
    if let Some(label) = obj.get("label").filter(|v| !v.is_null()) {
        let t = label.as_str().ok_or_else(|| "config.label: must be text.".to_string())?;
        if t.chars().count() > 40 || t.chars().any(char::is_control) {
            return Err("config.label: keep the label on one line up to 40 characters.".into());
        }
    }
    if let Some(goal) = obj.get("goal").filter(|v| !v.is_null()) {
        let n = goal.as_u64().ok_or_else(|| "config.goal: must be a whole number, or empty for none.".to_string())?;
        if !(1..=COUNTER_MAX_GOAL).contains(&n) {
            return Err(format!("config.goal: must be between 1 and {COUNTER_MAX_GOAL}, or empty for none."));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(widgets: Vec<Widget>) -> Overlay {
        Overlay {
            id: "o".into(),
            name: "Main".into(),
            token: "t".into(),
            width: 1920,
            height: 1080,
            widgets,
            updated_at: 0,
            design: None,
        }
    }

    #[test]
    fn a_layer_that_names_a_library_file_uses_it() {
        let layer = Widget::new(
            "l",
            WidgetKind::Layer,
            (0, 0, 10, 10),
            json!({ "type": "video", "media": "m1", "alt_media": "m2", "poster": "m3" }),
        );
        // Another kind of widget never counts, even with the same key.
        let other = Widget::new("c", WidgetKind::Chat, (0, 0, 10, 10), json!({ "media": "m4" }));
        let o = overlay(vec![layer, other]);
        for id in ["m1", "m2", "m3"] {
            assert!(o.uses_media(id), "{id}");
        }
        assert!(!o.uses_media("m4"));
        assert!(!o.uses_media("nope"));
    }

    #[test]
    fn scaling_keeps_every_widget_inside_the_new_canvas_at_any_size() {
        let src: Vec<Widget> = [Preset::Starter, Preset::ChatOnly].into_iter().flat_map(preset_widgets).collect();
        for (w, h) in
            [(320, 180), (320, 4320), (7680, 180), (1080, 1920), (2560, 1440), (1280, 720), (7680, 4320), (1921, 1081)]
        {
            for p in [Preset::Starter, Preset::AlertsOnly, Preset::ChatOnly] {
                let mut o = overlay(preset_widgets_for(p, w, h));
                (o.width, o.height) = (w, h);
                assert_eq!(o.validate(), Ok(()), "{p:?} at {w}x{h}");
            }
            let mut o = overlay(vec![]);
            (o.width, o.height) = (w, h);
            o.widgets = scale_widgets(&src[..3], (1920, 1080), (w, h));
            assert_eq!(o.validate(), Ok(()), "starter widgets at {w}x{h}");
        }
    }

    #[test]
    fn scaling_is_proportional_and_leaves_settings_alone() {
        let chat = Widget {
            rotation: 15.0,
            opacity: 0.5,
            locked: true,
            ..Widget::new("c", WidgetKind::Chat, (40, 560, 520, 480), json!({ "font_size": 20 }))
        };
        let half = scale_widgets(std::slice::from_ref(&chat), (1920, 1080), (960, 540));
        assert_eq!((half[0].x, half[0].y, half[0].w, half[0].h), (20, 280, 260, 240));
        assert_eq!(
            half[0].config,
            json!({ "font_size": 10 }),
            "text scales by the same factor, down to the chat's floor"
        );
        assert_eq!((half[0].rotation, half[0].opacity, half[0].locked), (15.0, 0.5, true));
        let same = scale_widgets(std::slice::from_ref(&chat), (1920, 1080), (1920, 1080));
        assert_eq!(same, vec![chat.clone()]);
        // Two widgets that touch still touch.
        let a = Widget::new("a", WidgetKind::Chat, (0, 0, 333, 100), json!({}));
        let b = Widget::new("b", WidgetKind::Chat, (333, 0, 333, 100), json!({}));
        let s = scale_widgets(&[a, b], (1920, 1080), (1000, 1000));
        assert_eq!(s[0].x + s[0].w, s[1].x);
        // No canvas to scale from: unchanged, not a divide by zero.
        assert_eq!(scale_widgets(std::slice::from_ref(&chat), (0, 0), (960, 540)), vec![chat]);
    }

    fn layer(id: &str, b: (i32, i32, i32, i32), config: Value) -> Widget {
        Widget::new(id, WidgetKind::Layer, b, config)
    }

    #[test]
    fn a_picture_keeps_its_shape_when_the_canvas_changes_shape() {
        // A square logo in the corner of 1920x1080 on a 1080x1920 canvas: the box is 90x284
        // when each axis scales on its own; the logo must stay square, centred in that box.
        let logo = layer("logo", (1700, 900, 160, 160), json!({ "type": "image", "media": "m1" }));
        let cam = layer("cam", (40, 700, 640, 360), json!({ "type": "webcam" }));
        let clip = layer("clip", (100, 100, 480, 270), json!({ "type": "video", "media": "m2" }));
        let mark = layer("mark", (1800, 20, 100, 100), json!({ "type": "brand" }));
        let out = scale_widgets(&[logo, cam, clip, mark], (1920, 1080), (1080, 1920));
        let ratio = |w: &Widget| f64::from(w.w) / f64::from(w.h);
        assert_eq!((out[0].w, out[0].h), (90, 90));
        // Centred in the scaled box: x 956..1046, y 1600..1884.
        assert_eq!((out[0].x, out[0].y), (956, 1697));
        for (w, r) in [(&out[1], 16.0 / 9.0), (&out[2], 16.0 / 9.0), (&out[3], 1.0)] {
            assert!((ratio(w) - r).abs() < 0.03, "{} is {}x{}", w.id, w.w, w.h);
        }
        // Still inside the canvas.
        for w in &out {
            assert!(w.x >= 0 && w.y >= 0 && w.x + w.w <= 1080 && w.y + w.h <= 1920, "{}", w.id);
        }
        // Same shape of canvas (uniform scale): the box is exactly the scaled box.
        let up = scale_widgets(
            &[layer("l", (1700, 900, 160, 160), json!({ "type": "image", "media": "m1" }))],
            (1920, 1080),
            (3840, 2160),
        );
        assert_eq!((up[0].x, up[0].y, up[0].w, up[0].h), (3400, 1800, 320, 320));
    }

    #[test]
    fn a_rotated_picture_still_fits_its_scaled_box() {
        // Rotated boxes are drawn turned around their centre, so it is the turned shape that
        // must fit; the unturned box must stay inside the canvas too (validate checks that).
        let (from, to) = ((1920, 1080), (1080, 1920));
        for rot in [15.0_f32, 45.0, 90.0, 135.0, 180.0, 270.0, -30.0] {
            for b in [(1700, 900, 160, 160), (40, 700, 640, 360), (1800, 20, 100, 100), (900, 400, 300, 120)] {
                let src = Widget { rotation: rot, ..layer("r", b, json!({ "type": "image", "media": "m1" })) };
                let out = scale_widgets(std::slice::from_ref(&src), from, to);
                let o = &out[0];
                assert_eq!(o.rotation, rot);
                // The scaled box (what an unrotated widget would get).
                let (sx, sy) = (f64::from(to.0) / f64::from(from.0), f64::from(to.1) / f64::from(from.1));
                let (bx0, bx1) = (f64::from(b.0) * sx, f64::from(b.0 + b.2) * sx);
                let (by0, by1) = (f64::from(b.1) * sy, f64::from(b.1 + b.3) * sy);
                let t = f64::from(rot).to_radians();
                let (c, sn) = (t.cos().abs(), t.sin().abs());
                let (w, h) = (f64::from(o.w), f64::from(o.h));
                let (bw, bh) = (w * c + h * sn, w * sn + h * c);
                let (cx, cy) = (f64::from(o.x) + w / 2.0, f64::from(o.y) + h / 2.0);
                let tol = 2.0;
                assert!(cx - bw / 2.0 >= bx0 - tol && cx + bw / 2.0 <= bx1 + tol, "{rot} {b:?}: {o:?} x");
                assert!(cy - bh / 2.0 >= by0 - tol && cy + bh / 2.0 <= by1 + tol, "{rot} {b:?}: {o:?} y");
                // Same proportions as before (rounding aside), and the box stays in the canvas.
                assert!(
                    (w / h - f64::from(b.2) / f64::from(b.3)).abs() < 0.12 * f64::from(b.2) / f64::from(b.3),
                    "{rot} {b:?}: {o:?}"
                );
                assert!(o.x >= 0 && o.y >= 0 && o.x + o.w <= to.0 && o.y + o.h <= to.1, "{rot} {b:?}: {o:?}");
            }
        }
        // A turned half-turn is the same shape: unchanged from the unturned fit.
        let at = |r: f32| {
            let w =
                Widget { rotation: r, ..layer("r", (1700, 900, 160, 160), json!({ "type": "image", "media": "m1" })) };
            let o = scale_widgets(&[w], from, to).remove(0);
            (o.x, o.y, o.w, o.h)
        };
        assert_eq!(at(0.0), (956, 1697, 90, 90));
        assert_eq!(at(180.0), at(0.0));
        assert_ne!(at(45.0), at(0.0), "a square turned 45 degrees needs a smaller box");
    }

    #[test]
    fn shapes_frames_and_full_canvas_pictures_still_fill_their_box() {
        let bg = layer("bg", (0, 0, 1920, 1080), json!({ "type": "image", "media": "m1", "fit": "cover" }));
        let shape = layer("s", (0, 900, 1920, 180), json!({ "type": "shape", "shape": "rect" }));
        let out = scale_widgets(&[bg, shape], (1920, 1080), (1080, 1920));
        assert_eq!(
            (out[0].x, out[0].y, out[0].w, out[0].h),
            (0, 0, 1080, 1920),
            "a background still covers the canvas"
        );
        assert_eq!((out[1].x, out[1].y, out[1].w, out[1].h), (0, 1600, 1080, 320));
    }

    #[test]
    fn text_sizes_scale_by_the_smaller_axis_factor_and_stay_valid() {
        let text = layer("t", (40, 30, 700, 100), json!({ "type": "text", "text": "Hi", "size": 96 }));
        let music = layer("m", (0, 0, 400, 200), json!({ "type": "music", "title_size": 28 }));
        let chat = Widget::new("c", WidgetKind::Chat, (40, 560, 520, 480), json!({ "font_size": 20 }));
        let hl = Widget::new("h", WidgetKind::ChatHighlight, (40, 800, 620, 220), json!({ "font_size": 24 }));
        let emotes = Widget::new("e", WidgetKind::EmoteWall, (0, 0, 1920, 1080), json!({ "size": 56 }));
        let styled = Widget::new("g", WidgetKind::Goal, (0, 0, 400, 100), json!({ "style": { "font_size": 22 } }));
        let all = [text, music, chat, hl, emotes, styled];
        // 1920x1080 -> 1080x1920: x factor 0.5625, y 1.7778; the smaller one, 0.5625, wins.
        let v = scale_widgets(&all, (1920, 1080), (1080, 1920));
        assert_eq!(v[0].config["size"], json!(54));
        assert_eq!(v[1].config["title_size"], json!(16));
        assert_eq!(v[2].config["font_size"], json!(11));
        assert_eq!(v[3].config["font_size"], json!(14), "the highlight's own floor is 14");
        assert_eq!(v[4].config["size"], json!(32));
        assert_eq!(v[5].config["style"]["font_size"], json!(12));
        // Bigger canvas: 2560x1440 is 4/3 on both axes.
        let b = scale_widgets(&all, (1920, 1080), (2560, 1440));
        assert_eq!(b[0].config["size"], json!(128));
        assert_eq!(b[2].config["font_size"], json!(27));
        // Everything stays valid at the extremes (the sizes are clamped to what validate allows).
        for (w, h) in [(320, 180), (320, 4320), (7680, 180), (7680, 4320), (1080, 1920)] {
            let mut o = overlay(vec![]);
            (o.width, o.height) = (w, h);
            o.widgets = scale_widgets(&all, (1920, 1080), (w, h));
            assert_eq!(o.validate(), Ok(()), "{w}x{h}");
        }
        // No size in the config: none is made up. The same canvas changes nothing.
        let none = Widget::new("n", WidgetKind::Chat, (0, 0, 100, 100), json!({ "theme": "molten" }));
        assert_eq!(scale_widgets(std::slice::from_ref(&none), (1920, 1080), (1080, 1920))[0].config, none.config);
        assert_eq!(scale_widgets(&all, (1920, 1080), (1920, 1080)), all.to_vec());
    }

    #[test]
    fn widget_style_title_and_value_sizes_scale_within_bounds() {
        let widget = Widget::new(
            "g",
            WidgetKind::Goal,
            (0, 0, 640, 120),
            json!({
                "style": {
                    "font_size": 22,
                    "title_size": 28,
                    "value_size": 40,
                    "bar_height": 16,
                    "border_width": 2,
                    "outline_width": 1,
                    "radius": 12,
                    "anim_ms": 300
                }
            }),
        );
        // 1920x1080 -> 1080x1920: factor = min(0.5625, 1.7778) = 0.5625.
        let tall = scale_widgets(std::slice::from_ref(&widget), (1920, 1080), (1080, 1920));
        assert_eq!(tall[0].config["style"]["font_size"], json!(12));
        assert_eq!(tall[0].config["style"]["title_size"], json!(16));
        assert_eq!(tall[0].config["style"]["value_size"], json!(23));
        // Non-text pixel and timing fields keep the existing rule: left untouched.
        assert_eq!(tall[0].config["style"]["bar_height"], json!(16));
        assert_eq!(tall[0].config["style"]["border_width"], json!(2));
        assert_eq!(tall[0].config["style"]["outline_width"], json!(1));
        assert_eq!(tall[0].config["style"]["radius"], json!(12));
        assert_eq!(tall[0].config["style"]["anim_ms"], json!(300));

        // Clamped to 8..120 at small and large canvases, and stays valid.
        let tiny = scale_widgets(std::slice::from_ref(&widget), (1920, 1080), (320, 180));
        assert_eq!(tiny[0].config["style"]["title_size"], json!(8));
        assert_eq!(tiny[0].config["style"]["value_size"], json!(8));

        let huge = scale_widgets(std::slice::from_ref(&widget), (1920, 1080), (7680, 4320));
        assert_eq!(huge[0].config["style"]["title_size"], json!(112));
        assert_eq!(huge[0].config["style"]["value_size"], json!(120));

        let floats = Widget::new(
            "f",
            WidgetKind::Counter,
            (0, 0, 400, 100),
            json!({ "style": { "title_size": 24.5, "value_size": 36.5 } }),
        );
        let half = scale_widgets(std::slice::from_ref(&floats), (1920, 1080), (960, 540));
        assert_eq!(half[0].config["style"]["title_size"], json!(12.3));
        assert_eq!(half[0].config["style"]["value_size"], json!(18.3));

        for (w, h) in [(320, 180), (1080, 1920), (2560, 1440), (7680, 4320)] {
            let mut o = overlay(vec![]);
            (o.width, o.height) = (w, h);
            o.widgets = scale_widgets(&[widget.clone(), floats.clone()], (1920, 1080), (w, h));
            assert_eq!(o.validate(), Ok(()), "{w}x{h}");
        }

        // Unset, null, and already-out-of-range sizes stay untouched.
        let edge = Widget::new(
            "e",
            WidgetKind::Goal,
            (0, 0, 400, 100),
            json!({ "style": { "title_size": 4, "value_size": null } }),
        );
        let scaled_edge = scale_widgets(std::slice::from_ref(&edge), (1920, 1080), (960, 540));
        assert_eq!(scaled_edge[0].config, edge.config);
    }

    #[test]
    fn a_copy_is_scaled_and_stops_following_its_design() {
        let mut src = overlay(preset_widgets(Preset::Starter));
        src.design = Some(DesignRef { id: "builtin.forge".into(), scene: "live".into(), branded: true, follows: true });
        let same = copy_overlay(&src, "Copy", None);
        assert_eq!((same.width, same.height, &same.widgets), (1920, 1080, &src.widgets));
        let d = same.design.as_ref().unwrap();
        assert!(d.branded && !d.follows, "keeps the built-in's mark rule, but its layout is its own");
        let small = copy_overlay(&src, "Copy", Some((960, 540)));
        assert_eq!((small.width, small.height), (960, 540));
        assert_eq!(small.validate(), Ok(()));
        assert!(src.design.as_ref().unwrap().follows, "the source is untouched");
    }

    #[test]
    fn presets_are_valid() {
        for p in [Preset::Starter, Preset::AlertsOnly, Preset::ChatOnly, Preset::Blank] {
            overlay(preset_widgets(p)).validate().unwrap();
        }
        assert!(overlay(preset_widgets(Preset::Starter)).wants_chat());
        assert!(!overlay(preset_widgets(Preset::AlertsOnly)).wants_chat());

        let starter = preset_widgets(Preset::Starter);
        assert_eq!(starter[0].kind, WidgetKind::Alerts);
        assert_eq!(starter[0].config["theme"], "molten");
        assert!(starter[0].config.get("style").is_none());
        for w in &starter[1..] {
            assert!(matches!(w.kind, WidgetKind::Chat | WidgetKind::Events));
            assert_eq!(w.config["theme"], "daylight");
            assert_eq!(w.config["style"], json!({ "variant": "clean_glass" }));
        }

        let alerts_only = preset_widgets(Preset::AlertsOnly);
        assert_eq!(alerts_only.len(), 1);
        assert_eq!(alerts_only[0].kind, WidgetKind::Alerts);
        assert_eq!(alerts_only[0].config["theme"], "molten");

        let chat_only = preset_widgets(Preset::ChatOnly);
        assert_eq!(chat_only.len(), 1);
        assert_eq!(chat_only[0].kind, WidgetKind::Chat);
        assert_eq!(chat_only[0].config["theme"], "daylight");
        assert_eq!(chat_only[0].config["style"], json!({ "variant": "clean_glass" }));
        assert_eq!(chat_only[0].config["font_size"], 20);

        assert!(preset_widgets(Preset::Blank).is_empty());
    }

    #[test]
    fn rejects_bad_geometry_names_sizes_and_configs() {
        let mut o = overlay(preset_widgets(Preset::AlertsOnly));
        o.widgets[0].x = 1800;
        assert!(matches!(o.validate(), Err(OverlayError::Geometry(_))));
        o.widgets[0].x = i32::MAX;
        assert!(matches!(o.validate(), Err(OverlayError::Geometry(_))), "no overflow");
        let mut o = overlay(preset_widgets(Preset::AlertsOnly));
        o.widgets[0].w = 0;
        assert!(matches!(o.validate(), Err(OverlayError::Geometry(_))));
        let mut o = overlay(vec![]);
        o.name = "  ".into();
        assert_eq!(o.validate(), Err(OverlayError::Name));
        o.name = "x".repeat(61);
        assert_eq!(o.validate(), Err(OverlayError::Name));
        let mut o = overlay(vec![]);
        o.width = 100;
        assert_eq!(o.validate(), Err(OverlayError::Size));
        let mut o = overlay(preset_widgets(Preset::AlertsOnly));
        o.widgets[0].config = json!("not an object");
        assert!(matches!(o.validate(), Err(OverlayError::Config(_))));
        o.widgets[0].config = json!({ "big": "x".repeat(70_000) });
        assert!(matches!(o.validate(), Err(OverlayError::Config(_))));
        let mut o = overlay(preset_widgets(Preset::AlertsOnly));
        o.widgets.push(o.widgets[0].clone());
        assert!(matches!(o.validate(), Err(OverlayError::DuplicateId(_))));
        let many: Vec<Widget> =
            (0..41).map(|i| Widget::new(&i.to_string(), WidgetKind::Label, (0, 0, 10, 10), json!({}))).collect();
        assert!(matches!(overlay(many).validate(), Err(OverlayError::TooManyWidgets(_))));
    }

    #[test]
    fn validates_label_sources_templates_and_train_bounds() {
        let mut o = overlay(vec![Widget::new(
            "lbl",
            WidgetKind::Label,
            (10, 10, 420, 64),
            json!({
                "source": "hype_train",
                "template": "Hype {value}",
                "theme": "molten",
                "text_anim": "wave",
                "train_window_s": 120,
                "train_step_s": 15,
                "train_max_s": 300,
                "train_threshold": 3,
                "timezone": "America/New_York",
                "timezone_offset_min": 330
            }),
        )]);
        assert!(o.validate().is_ok());
        o.widgets[0].config = json!({ "source": "monthly_tips", "text_anim": "fade_up", "text_loop": "jello" });
        assert!(o.validate().is_ok());
        // An unknown loop is refused with a message that names the field and the choices.
        for bad in [json!("explode"), json!(3)] {
            o.widgets[0].config = json!({ "source": "monthly_tips", "text_loop": bad });
            match o.validate() {
                Err(OverlayError::Label { message, .. }) => {
                    assert!(message.starts_with("config.text_loop"), "{message}")
                }
                other => panic!("expected a label error, got {other:?}"),
            }
        }

        for bad in [
            json!({}),
            json!({ "source": "cloud_unknown" }),
            json!({ "source": "monthly_tips", "template": "{unclosed" }),
            json!({ "source": "monthly_tips", "text_anim": "explode" }),
            json!({ "source": "monthly_tips", "text_loop": "explode" }),
            json!({ "source": "monthly_tips", "text_loop": 3 }),
            json!({ "source": "hype_train", "train_window_s": 5 }),
            json!({ "source": "hype_train", "train_window_s": 120, "train_max_s": 60 }),
            json!({ "source": "hype_train", "train_threshold": 0 }),
            json!({ "source": "monthly_subs", "timezone_offset_min": 900 }),
            json!({ "source": "monthly_subs", "timezone": "Mars/Olympus" }),
        ] {
            o.widgets[0].config = bad;
            assert!(matches!(o.validate(), Err(OverlayError::Label { .. })), "should fail: {}", o.widgets[0].config);
        }
    }

    #[test]
    fn validates_new_interactive_widget_configs_and_caps() {
        let ok_credits = Widget::new(
            "ec",
            WidgetKind::EndCredits,
            (100, 100, 800, 700),
            json!({
                "theme": "molten",
                "title": "Thanks for watching",
                "sections": ["followers", "subs", "gifters", "tippers", "raiders", "mods"],
                "speed": 60,
                "font": "system",
                "text_color": "#eef0f5",
                "accent_color": "#ffb347",
                "background": null,
                "loop": true
            }),
        );
        overlay(vec![ok_credits.clone()]).validate().unwrap();

        let mut bad_credits = ok_credits.clone();
        bad_credits.config["speed"] = json!(500);
        assert!(matches!(overlay(vec![bad_credits]).validate(), Err(OverlayError::Style { .. })));

        let mut bad_color = ok_credits.clone();
        bad_color.config["text_color"] = json!("javascript:alert(1)");
        assert!(matches!(overlay(vec![bad_color]).validate(), Err(OverlayError::Style { .. })));

        let mut bad_font = ok_credits.clone();
        bad_font.config["font"] = json!("Comic Sans; background: url(x)");
        assert!(matches!(overlay(vec![bad_font]).validate(), Err(OverlayError::Style { .. })));

        let mut bad_sections = ok_credits;
        bad_sections.config["sections"] = json!([]);
        assert!(matches!(overlay(vec![bad_sections]).validate(), Err(OverlayError::Style { .. })));

        let ok_emotes = Widget::new(
            "ew",
            WidgetKind::EmoteWall,
            (0, 0, 1920, 1080),
            json!({ "theme": "molten", "platforms": ["twitch", "kick"], "max_emotes": 60, "size": 56, "lifetime_s": 6, "physics": "fountain" }),
        );
        overlay(vec![ok_emotes.clone()]).validate().unwrap();
        assert!(overlay(vec![ok_emotes.clone()]).wants_emotes());
        assert!(overlay(vec![ok_emotes.clone()]).wants_chat_events());
        assert!(!overlay(vec![ok_emotes.clone()]).wants_chat());

        let mut bad_cap = ok_emotes.clone();
        bad_cap.config["max_emotes"] = json!(999);
        assert!(matches!(overlay(vec![bad_cap]).validate(), Err(OverlayError::Style { .. })));

        let mut bad_physics = ok_emotes;
        bad_physics.config["physics"] = json!("explode");
        assert!(matches!(overlay(vec![bad_physics]).validate(), Err(OverlayError::Style { .. })));

        let ok_highlight = Widget::new(
            "ch",
            WidgetKind::ChatHighlight,
            (40, 800, 620, 220),
            json!({ "theme": "arcade", "duration_s": 30, "font_size": 24, "show_badges": true, "show_platform": true }),
        );
        overlay(vec![ok_highlight.clone()]).validate().unwrap();

        let mut bad_hl = ok_highlight;
        bad_hl.config["duration_s"] = json!(2);
        assert!(matches!(overlay(vec![bad_hl]).validate(), Err(OverlayError::Style { .. })));
    }

    #[test]
    fn emote_cdn_allowlist_blocks_hostile_urls() {
        for ok in [
            "https://static-cdn.jtvnw.net/emoticons/v2/25/static/dark/2.0",
            "https://files.kick.com/emotes/4148074/fullsize",
            "https://images.kick.com/emotes/1/fullsize",
            "https://cdn.7tv.app/emote/01F6N/2x.webp",
            "https://cdn.betterttv.net/emote/abc/2x",
            "https://cdn.frankerfacez.com/emote/123/2",
            "https://yt3.ggpht.com/abc=w48-h48-c-k-nd",
        ] {
            assert!(is_trusted_emote_cdn(ok), "expected trusted: {ok}");
        }
        for bad in [
            "http://static-cdn.jtvnw.net/emoticons/v2/25/static/dark/2.0",
            "https://static-cdn.jtvnw.net.evil.com/x.png",
            "https://evil.com/@static-cdn.jtvnw.net/x.png",
            "https://user@static-cdn.jtvnw.net/x.png",
            "https://static-cdn.jtvnw.net:8443/x.png",
            "https://evil.com\\@static-cdn.jtvnw.net/x.png",
            "https://evil.com/https://static-cdn.jtvnw.net/x.png",
            "data:image/svg+xml,<svg onload=alert(1)>",
            "javascript:alert(1)",
            "//cdn.7tv.app/emote/1/1x.webp",
            "https://static\u{ad}-cdn.jtvnw.net/x.png",
            "https://static-cdn.jtvnw.net",
            "https://static-cdn.jtvnw.net/",
            "https://yt3.ggpht.com?a=1",
            "https://static-cdn.jtvnw.net#x",
        ] {
            assert!(!is_trusted_emote_cdn(bad), "expected rejected: {bad}");
        }
    }

    #[test]
    fn validates_counter_configs() {
        let counter = |config: Value| Widget::new("c", WidgetKind::Counter, (0, 0, 300, 100), config);
        let ok = |config: Value| overlay(vec![counter(config)]).validate();
        ok(json!({})).unwrap();
        ok(json!({ "preset": "followers", "look": "flip", "motion": "roll", "label": "Followers", "goal": 5000 }))
            .unwrap();
        ok(json!({ "preset": "custom", "platforms": ["twitch", "kick"], "metrics": ["followers", "paid_subs"],
                   "look": "per_platform", "motion": "none", "goal": null, "theme": "sticker" }))
        .unwrap();
        for bad in [
            json!({ "preset": "everyone" }),
            json!({ "look": "ticker" }),
            json!({ "motion": "spin" }),
            json!({ "platforms": [] }),
            json!({ "platforms": ["twitch", "twitch"] }),
            json!({ "platforms": ["facebook"] }),
            json!({ "platforms": "twitch" }),
            json!({ "metrics": ["tips"] }),
            json!({ "label": "x".repeat(41) }),
            json!({ "label": "a\nb" }),
            json!({ "goal": 0 }),
            json!({ "goal": -5 }),
            json!({ "goal": 1.5 }),
            json!({ "goal": COUNTER_MAX_GOAL + 1 }),
            json!({ "theme": "neon" }),
        ] {
            assert!(
                matches!(ok(bad.clone()), Err(OverlayError::Style { .. })),
                "{bad} should be refused, got {:?}",
                ok(bad.clone())
            );
        }
    }

    #[test]
    fn widget_custom_code_is_validated_across_kinds_and_overlay() {
        let valid_custom = |html: &str| {
            json!({
                "enabled": true,
                "html": html,
                "css": ".w { color: #eef0f4; border: 1px solid var(--field-accent_color); }",
                "fields": [
                    { "key": "accent_color", "label": "Accent", "type": "color", "default": "#33d4ff" },
                    { "key": "badge_label", "label": "Badge", "type": "text", "default": "LIVE" }
                ],
                "field_values": { "badge_label": "TOP" }
            })
        };

        // Accepted across every widget kind with its own live tokens + custom fields.
        let valid_widgets = vec![
            Widget::new(
                "alerts",
                WidgetKind::Alerts,
                (0, 0, 400, 200),
                json!({ "custom": valid_custom("<p>{name} {badge_label}</p>") }),
            ),
            Widget::new(
                "chat",
                WidgetKind::Chat,
                (0, 0, 400, 300),
                json!({ "custom": valid_custom("<p>{name}: {message}</p>") }),
            ),
            Widget::new(
                "events",
                WidgetKind::Events,
                (0, 0, 400, 300),
                json!({ "custom": valid_custom("<p>{name} {amount}</p>") }),
            ),
            Widget::new(
                "goal",
                WidgetKind::Goal,
                (0, 0, 400, 120),
                json!({ "custom": valid_custom("<div>{title}: {current}/{target} ({percent}%) {remaining}</div>") }),
            ),
            Widget::new(
                "label",
                WidgetKind::Label,
                (0, 0, 300, 80),
                json!({ "source": "latest_follower", "custom": valid_custom("<span>{label}: {value}</span>") }),
            ),
            Widget::new(
                "viewers",
                WidgetKind::Viewers,
                (0, 0, 300, 80),
                json!({ "custom": valid_custom("<span>{total} ({twitch}/{youtube}/{kick})</span>") }),
            ),
            Widget::new(
                "poll",
                WidgetKind::Poll,
                (0, 0, 400, 200),
                json!({ "custom": valid_custom("<div>{question} ({total}) {status}</div>") }),
            ),
            Widget::new(
                "giveaway",
                WidgetKind::Giveaway,
                (0, 0, 400, 200),
                json!({ "custom": valid_custom("<div>{prize} {keyword} {entries} {winner}</div>") }),
            ),
            Widget::new(
                "credits",
                WidgetKind::EndCredits,
                (0, 0, 500, 400),
                json!({ "custom": valid_custom("<div>{title} ({total})</div>") }),
            ),
            Widget::new(
                "emotes",
                WidgetKind::EmoteWall,
                (0, 0, 500, 400),
                json!({ "custom": valid_custom("<div>{total}</div>") }),
            ),
            Widget::new(
                "hl",
                WidgetKind::ChatHighlight,
                (0, 0, 500, 200),
                json!({ "custom": valid_custom("<div data-color=\"{color}\">{name}: {message}</div>") }),
            ),
            Widget::new(
                "counter",
                WidgetKind::Counter,
                (0, 0, 300, 100),
                json!({ "custom": valid_custom("<div>{label}: {count}/{goal} ({percent}%)</div>") }),
            ),
            Widget::new(
                "layer",
                WidgetKind::Layer,
                (0, 0, 400, 120),
                json!({ "type": "text", "text": "Hi", "custom": valid_custom("<span>{text} {time}</span>") }),
            ),
        ];
        overlay(valid_widgets.clone()).validate().unwrap();

        // Explicit null custom object is accepted, and scaling leaves custom untouched.
        let goal_null = Widget::new("g0", WidgetKind::Goal, (0, 0, 400, 100), json!({ "custom": null }));
        overlay(vec![goal_null]).validate().unwrap();
        let scaled = scale_widgets(&[valid_widgets[3].clone()], (1920, 1080), (960, 540));
        assert_eq!(scaled[0].config["custom"], valid_widgets[3].config["custom"]);

        // Reject script tags, event handlers, url() fetches, oversize html/css, undeclared field_values, and unknown tokens.
        for bad_custom in [
            json!({ "enabled": true, "html": "<script>alert(1)</script>" }),
            json!({ "enabled": false, "html": "<div onclick=\"alert(1)\">x</div>" }),
            json!({ "enabled": true, "html": "<img src=\"x\" onerror=\"alert(1)\">" }),
            json!({ "enabled": true, "css": ".x { background: url(https://evil.example/a.png); }" }),
            json!({ "enabled": true, "html": "<style>.x{background:url(https://evil.example/a.png)}</style>" }),
            json!({ "enabled": true, "html": "<div style=\"background:url(https://evil.example/a.png)\">x</div>" }),
            json!({ "enabled": true, "html": "x".repeat(crate::layer::MAX_CUSTOM_HTML + 1) }),
            json!({ "enabled": true, "css": "a".repeat(crate::layer::MAX_CSS + 1) }),
            json!({
                "enabled": true,
                "fields": [{ "key": "badge", "label": "Badge", "type": "text", "default": "A" }],
                "field_values": { "undeclared": "B" }
            }),
            json!({ "enabled": true, "html": "<p>{bogus}</p>" }),
        ] {
            let w_goal = Widget::new("g", WidgetKind::Goal, (0, 0, 400, 100), json!({ "custom": bad_custom.clone() }));
            assert!(
                matches!(overlay(vec![w_goal]).validate(), Err(OverlayError::Style { .. })),
                "goal should reject: {bad_custom}"
            );
            let w_lbl = Widget::new(
                "l",
                WidgetKind::Label,
                (0, 0, 300, 80),
                json!({ "source": "latest_follower", "custom": bad_custom.clone() }),
            );
            assert!(
                matches!(overlay(vec![w_lbl]).validate(), Err(OverlayError::Style { .. })),
                "label should reject: {bad_custom}"
            );
            let w_layer = Widget::new(
                "ly",
                WidgetKind::Layer,
                (0, 0, 300, 80),
                json!({ "type": "text", "text": "Hi", "custom": bad_custom.clone() }),
            );
            assert!(
                matches!(overlay(vec![w_layer]).validate(), Err(OverlayError::Layer { .. })),
                "layer should reject: {bad_custom}"
            );
        }

        // Custom field keys cannot collide with the widget kind's live-state tokens, while non-colliding
        // keys (including keys that are live tokens on *other* kinds) pass.
        let goal_collision = Widget::new(
            "g-col",
            WidgetKind::Goal,
            (0, 0, 400, 100),
            json!({ "custom": { "fields": [{ "key": "current", "label": "Cur", "type": "text", "default": "0" }] } }),
        );
        assert!(matches!(overlay(vec![goal_collision]).validate(), Err(OverlayError::Style { .. })));

        let counter_collision = Widget::new(
            "c-col",
            WidgetKind::Counter,
            (0, 0, 300, 100),
            json!({ "custom": { "fields": [{ "key": "twitch", "label": "Tw", "type": "text", "default": "0" }] } }),
        );
        assert!(matches!(overlay(vec![counter_collision]).validate(), Err(OverlayError::Style { .. })));

        let chat_non_collision = Widget::new(
            "ch-ok",
            WidgetKind::Chat,
            (0, 0, 400, 300),
            json!({ "custom": { "fields": [{ "key": "title", "label": "Title", "type": "text", "default": "Chat" }] } }),
        );
        overlay(vec![chat_non_collision]).validate().unwrap();
    }
}
