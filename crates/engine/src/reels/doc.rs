//! The edit document (docs/plan/REELS.md): what the editor saves, and what both the preview and
//! the export are drawn from. Mirrors `packages/api/src/reels.ts` in ferrocast-web; both read
//! `docs/plan/reels-fixtures` in their tests.
//!
//! Everything here comes from outside (a page, a style file): [`ReelDoc::validate`] runs before a
//! document is saved, drawn or exported, and nothing in it is ever a path.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Milliseconds on the reel's own timeline.
pub type Ms = u64;

pub const MIN_SEGMENT: Ms = 100;
pub const MAX_REEL: Ms = 180_000;
const MAX_MEDIA: usize = 200;
const MAX_SEGMENTS: usize = 200;
const MAX_ITEMS: usize = 300;
const MAX_WORDS: usize = 2_000;
const MAX_KEYS: usize = 100;
const MAX_LANE: u8 = 20;
const MAX_TRACKS: usize = 80;
const MAX_MARKERS: usize = 100;
/// The furthest into a source file anything may point.
const MAX_SOURCE: Ms = 48 * 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Clip,
    Import,
    Pack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaRef {
    pub kind: MediaKind,
    #[serde(rename = "ref")]
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontKind {
    /// One the app always has, by family name.
    Builtin,
    Import,
    Pack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FontRef {
    pub kind: FontKind,
    #[serde(rename = "ref")]
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ease {
    Linear,
    Out,
    InOut,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    Split,
    Face,
    Full,
    Pip,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneFrom {
    Main,
    Cam,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pane {
    pub from: PaneFrom,
    pub crop: Rect,
    pub dst: Rect,
    pub radius: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Back {
    Color { color: String },
    Blur,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    pub kind: LayoutKind,
    pub back: Back,
    pub panes: Vec<Pane>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionKind {
    Fade,
    FadeBlack,
    FadeWhite,
    SlideLeft,
    SlideRight,
    SlideUp,
    SlideDown,
    WipeLeft,
    WipeRight,
    WipeUp,
    WipeDown,
    CircleOpen,
    CircleClose,
    ZoomIn,
    Dissolve,
    Pixelize,
    Radial,
    CircleCrop,
    RectCrop,
    SmoothLeft,
    SmoothRight,
    SmoothUp,
    SmoothDown,
    VertOpen,
    VertClose,
    HorzOpen,
    HorzClose,
    DiagTl,
    DiagTr,
    DiagBl,
    DiagBr,
    SliceLeft,
    SliceRight,
    SliceUp,
    SliceDown,
    FadeGrays,
    WipeTl,
    WipeTr,
    WipeBl,
    WipeBr,
    SqueezeH,
    SqueezeV,
    FadeFast,
    FadeSlow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    pub kind: TransitionKind,
    pub dur: Ms,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Zoom {
    pub at: Ms,
    /// The whole of it, `in_dur` and `out_dur` included.
    pub dur: Ms,
    pub in_dur: Ms,
    pub out_dur: Ms,
    pub scale: f64,
    pub cx: f64,
    pub cy: f64,
    pub ease: Ease,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Colour {
    pub look: Option<MediaRef>,
    pub amount: f64,
    pub brightness: f64,
    pub contrast: f64,
    pub saturation: f64,
    pub warmth: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cam {
    pub media: String,
    /// How much later than the main file the camera's own file began.
    pub offset: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Segment {
    pub id: String,
    pub media: String,
    pub cam: Option<Cam>,
    /// Where the camera is inside the main picture, when it has no file of its own (D21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cam_area: Option<Rect>,
    #[serde(rename = "in")]
    pub start: Ms,
    #[serde(rename = "out")]
    pub end: Ms,
    pub speed: f64,
    pub volume: f64,
    /// Its sound was taken out into a `voice` item (D24): the part itself is silent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub detached: bool,
    pub layout: Layout,
    pub zooms: Vec<Zoom>,
    pub colour: Option<Colour>,
    pub transition: Option<Transition>,
}

impl Segment {
    /// Its length on the timeline.
    pub fn len_ms(&self) -> Ms {
        (self.end.saturating_sub(self.start) as f64 / self.speed).round() as Ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub x: f64,
    pub y: f64,
    pub scale: f64,
    pub rotation: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub at: Ms,
    pub ease: Ease,
    pub x: f64,
    pub y: f64,
    pub scale: f64,
    pub rotation: f64,
}

/// An animated sticker: a sheet of equal frames, left to right then down, played in a loop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sprite {
    pub frames: u16,
    pub cols: u16,
    pub fps: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    pub id: String,
    pub media: String,
    pub lane: u8,
    pub at: Ms,
    pub dur: Ms,
    pub w: f64,
    pub h: f64,
    pub place: Place,
    pub opacity: f64,
    pub sprite: Option<Sprite>,
    pub keys: Vec<Key>,
    pub fade_in: Ms,
    pub fade_out: Ms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextAnim {
    None,
    Fade,
    Pop,
    Rise,
    Drop,
    SlideLeft,
    SlideRight,
    Zoom,
    Bounce,
    Blur,
    Typewriter,
    Spin,
    Flip,
    Wipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plate {
    pub colour: String,
    pub opacity: f64,
    pub pad: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextStyle {
    pub font: FontRef,
    pub size: f64,
    pub colour: String,
    pub outline: f64,
    pub outline_colour: String,
    pub shadow: f64,
    pub shadow_colour: String,
    pub plate: Option<Plate>,
    pub spacing: f64,
    pub upper: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextItem {
    pub id: String,
    pub lane: u8,
    pub at: Ms,
    pub dur: Ms,
    pub text: String,
    pub style: TextStyle,
    pub place: Place,
    pub align: Align,
    pub enter: TextAnim,
    pub enter_dur: Ms,
    pub exit: TextAnim,
    pub exit_dur: Ms,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Word {
    pub at: Ms,
    pub end: Ms,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key: bool,
    /// Where the owner broke or joined caption lines by hand; `None` leaves it to `max_words` and pauses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<LineMark>,
}

/// `New` starts a caption line; `Same` stays on the line of the word before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineMark {
    New,
    Same,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionMode {
    None,
    Colour,
    Pop,
    Plate,
    Build,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Captions {
    pub on: bool,
    pub style: TextStyle,
    pub mode: CaptionMode,
    pub active: String,
    pub key: String,
    pub x: f64,
    pub y: f64,
    pub max_words: u8,
    pub words: Vec<Word>,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

// serde calls these with a reference.
#[expect(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !*v
}

#[expect(clippy::trivially_copy_pass_by_ref)]
fn is_normal(v: &f64) -> bool {
    (*v - 1.0).abs() < f64::EPSILON
}

fn normal() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioItem {
    pub id: String,
    pub media: String,
    pub lane: u8,
    pub at: Ms,
    #[serde(rename = "in")]
    pub start: Ms,
    pub dur: Ms,
    pub volume: f64,
    pub fade_in: Ms,
    pub fade_out: Ms,
    #[serde(rename = "loop")]
    pub repeat: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    /// Where in the loop a looping sound begins, in ms from `start`; below 0 when its start was
    /// pulled earlier.
    pub loop_offset: i64,
    pub duck: bool,
    /// `dur * speed` of the source is used, pitch kept (D27). Not with `loop`.
    #[serde(default = "normal", skip_serializing_if = "is_normal")]
    pub speed: f64,
    /// The stream's own sound (D28): on the track `sound`, and music goes quiet under it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub voice: bool,
    /// The part it belongs to (D25). Only the editor uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl AudioItem {
    /// Where the part of the source it plays ends.
    pub fn source_end(&self) -> Ms {
        self.start.saturating_add((self.dur as f64 * self.speed).round() as Ms)
    }

    pub fn track(&self) -> String {
        if self.voice { SOUND.into() } else { format!("audio:{}", self.lane) }
    }
}

/// The track of the stream's sound.
const SOUND: &str = "sound";

/// What is set for a whole track (D29).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Track {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mute: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// Only stops editing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
}

impl Track {
    fn validate(&self) -> Result<(), String> {
        let (kind, lane) = self.id.split_once(':').map_or((self.id.as_str(), None), |(k, l)| (k, Some(l)));
        // Written one way only, so a track can't be listed twice.
        let numbered = lane.is_some_and(|l| l.parse::<u8>().is_ok_and(|n| n <= MAX_LANE && n.to_string() == l));
        let known = match kind {
            "video" | SOUND | "captions" => lane.is_none(),
            "overlay" | "text" | "audio" => numbered,
            _ => false,
        };
        check(known, "This reel has a track that can't be used.")?;
        if let Some(n) = &self.name {
            text(n, 40, "Track name")?;
        }
        if let Some(v) = self.volume {
            within(v, 0.0, 200.0, "Volume")?;
        }
        let sound = matches!(kind, SOUND | "audio");
        check(sound || (!self.mute && self.volume.is_none()), "A picture track has no sound to change.")?;
        check(!sound || !self.hidden, "A sound track has no picture to hide.")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerColour {
    Orange,
    Grey,
    Navy,
}

/// A note on the timeline (D31), never drawn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marker {
    pub id: String,
    pub at: Ms,
    pub colour: MarkerColour,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Canvas {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReelDoc {
    pub v: u8,
    pub title: String,
    pub hashtags: Vec<String>,
    pub canvas: Canvas,
    pub style: Option<String>,
    pub media: BTreeMap<String, MediaRef>,
    pub main: Vec<Segment>,
    pub overlays: Vec<Overlay>,
    pub texts: Vec<TextItem>,
    pub captions: Option<Captions>,
    pub audio: Vec<AudioItem>,
    pub loudness: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Track>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<Marker>,
}

fn check(ok: bool, what: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what.to_string()) }
}

fn within(v: f64, lo: f64, hi: f64, what: &str) -> Result<(), String> {
    check(v.is_finite() && (lo..=hi).contains(&v), &format!("{what}: {lo} to {hi}."))
}

fn crop(q: &Rect) -> Result<(), String> {
    within(q.x, 0.0, 1.0, "Crop")?;
    within(q.y, 0.0, 1.0, "Crop")?;
    within(q.w, 0.02, 1.0, "Crop")?;
    within(q.h, 0.02, 1.0, "Crop")?;
    check(q.x + q.w <= 1.000_1 && q.y + q.h <= 1.000_1, "A crop goes past the picture.")
}

fn hex(s: &str, what: &str) -> Result<(), String> {
    let ok = s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit());
    check(ok, &format!("{what}: use a colour like #ffa424."))
}

fn id(s: &str) -> Result<(), String> {
    let ok = !s.is_empty() && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    check(ok, "An item has an id that can't be used.")
}

fn text(s: &str, max: usize, what: &str) -> Result<(), String> {
    check(s.chars().count() <= max, &format!("{what}: at most {max} characters."))?;
    check(!s.chars().any(|c| c.is_control() && c != '\n'), &format!("{what}: it has a character that can't be shown."))
}

impl MediaRef {
    /// A plain name, or `<pack>/<path>`: no drive, no `..`, no backslash, nothing hidden. Where it
    /// leads is checked again when the file is opened.
    fn validate(&self) -> Result<(), String> {
        let bad = "A file in this reel has a name that can't be used.";
        text(&self.name, 200, "File name")?;
        let parts: Vec<&str> = self.name.split('/').collect();
        let depth = match self.kind {
            MediaKind::Pack => (2..=5).contains(&parts.len()),
            _ => parts.len() == 1,
        };
        let plain = |p: &&str| !p.is_empty() && !p.starts_with('.') && !p.contains(['\\', ':', '\n']);
        check(depth && parts.iter().all(plain), bad)
    }
}

impl TextStyle {
    fn validate(&self) -> Result<(), String> {
        let kind = match self.font.kind {
            FontKind::Pack => MediaKind::Pack,
            _ => MediaKind::Import,
        };
        MediaRef { kind, name: self.font.name.clone() }.validate()?;
        within(self.size, 8.0, 800.0, "Text size")?;
        within(self.outline, 0.0, 60.0, "Outline")?;
        within(self.shadow, 0.0, 60.0, "Shadow")?;
        within(self.spacing, -20.0, 100.0, "Spacing")?;
        hex(&self.colour, "Text colour")?;
        hex(&self.outline_colour, "Outline colour")?;
        hex(&self.shadow_colour, "Shadow colour")?;
        if let Some(p) = &self.plate {
            hex(&p.colour, "Plate colour")?;
            within(p.opacity, 0.0, 100.0, "Plate opacity")?;
            within(p.pad, 0.0, 200.0, "Plate size")?;
        }
        Ok(())
    }
}

impl Place {
    fn validate(&self) -> Result<(), String> {
        within(self.x, -8000.0, 8000.0, "Position")?;
        within(self.y, -8000.0, 8000.0, "Position")?;
        within(self.scale, 0.01, 20.0, "Scale")?;
        within(self.rotation, -3600.0, 3600.0, "Rotation")
    }
}

impl ReelDoc {
    /// Whether the reel shows, plays or writes with this file of the user's own.
    pub fn uses_import(&self, id: &str) -> bool {
        let file = |key: &String| self.media.get(key).is_some_and(|m| m.kind == MediaKind::Import && m.name == id);
        let font = |f: &FontRef| f.kind == FontKind::Import && f.name == id;
        self.main.iter().any(|s| file(&s.media) || s.cam.as_ref().is_some_and(|c| file(&c.media)))
            || self.overlays.iter().any(|o| file(&o.media))
            || self.audio.iter().any(|a| file(&a.media))
            || self.texts.iter().any(|t| font(&t.style.font))
            || self.captions.as_ref().is_some_and(|c| font(&c.style.font))
            || self
                .main
                .iter()
                .filter_map(|s| s.colour.as_ref()?.look.as_ref())
                .any(|l| l.kind == MediaKind::Import && l.name == id)
    }

    fn track(&self, id: &str) -> Option<&Track> {
        self.tracks.iter().find(|t| t.id == id)
    }

    fn hidden(&self, id: &str) -> bool {
        self.track(id).is_some_and(|t| t.hidden)
    }

    /// How loud a sound track is, 1 as it is and 0 when muted.
    fn gain(&self, id: &str) -> f64 {
        self.track(id).map_or(1.0, |t| if t.mute { 0.0 } else { t.volume.unwrap_or(100.0) / 100.0 })
    }

    /// How loud a part's own sound is: 0 when it was taken out or its track is muted.
    pub fn part_gain(&self, s: &Segment) -> f64 {
        if s.detached { 0.0 } else { s.volume / 100.0 * self.gain(SOUND) }
    }

    pub fn item_gain(&self, a: &AudioItem) -> f64 {
        a.volume / 100.0 * self.gain(&a.track())
    }

    /// The main line is hidden: black, with everything above it still drawn.
    pub fn video_hidden(&self) -> bool {
        self.hidden("video")
    }

    /// The reel without what its tracks hide or mute, so a file only they use isn't asked for.
    pub fn shown(mut self) -> Self {
        let off: std::collections::HashSet<String> =
            self.tracks.iter().filter(|t| t.hidden || t.mute).map(|t| t.id.clone()).collect();
        if off.is_empty() {
            return self;
        }
        self.overlays.retain(|o| !off.contains(&format!("overlay:{}", o.lane)));
        self.texts.retain(|t| !off.contains(&format!("text:{}", t.lane)));
        self.audio.retain(|a| !off.contains(&a.track()));
        if off.contains("captions") {
            self.captions = None;
        }
        self
    }

    /// Where each segment starts, and the reel's length.
    pub fn layout_main(&self) -> (Vec<Ms>, Ms) {
        let mut starts = Vec::with_capacity(self.main.len());
        let mut t: Ms = 0;
        for (i, s) in self.main.iter().enumerate() {
            if i > 0
                && let Some(tr) = &s.transition
            {
                t = t.saturating_sub(tr.dur);
            }
            starts.push(t);
            t += s.len_ms();
        }
        (starts, t)
    }

    /// Every limit of the document; the message is for the person editing.
    pub fn validate(&self) -> Result<(), String> {
        check(self.v == 1, "This reel was made by a newer Ferrocast. Update the app to open it.")?;
        text(&self.title, 100, "Title")?;
        check(self.hashtags.len() <= 30, "Hashtags: at most 30.")?;
        for h in &self.hashtags {
            text(h, 60, "Hashtag")?;
        }
        let c = &self.canvas;
        let side = |v: u32| (240..=1920).contains(&v) && v.is_multiple_of(2);
        check(side(c.w) && side(c.h), "Canvas: 240 to 1920, even numbers.")?;
        check(c.fps == 30 || c.fps == 60, "Frame rate: 30 or 60.")?;
        if let Some(s) = &self.style {
            text(s, 120, "Style")?;
        }
        check(self.media.len() <= MAX_MEDIA, "This reel uses too many files.")?;
        for (k, m) in &self.media {
            id(k)?;
            m.validate()?;
        }
        let known = |m: &str| check(self.media.contains_key(m), "A file this reel uses is missing from its list.");

        check(!self.main.is_empty() && self.main.len() <= MAX_SEGMENTS, "A reel has 1 to 200 parts.")?;
        let mut ids = std::collections::HashSet::new();
        let mut unique = |i: &str| -> Result<(), String> {
            id(i)?;
            check(ids.insert(i.to_string()), "Two items share an id.")
        };
        for (i, s) in self.main.iter().enumerate() {
            unique(&s.id)?;
            known(&s.media)?;
            if let Some(cam) = &s.cam {
                known(&cam.media)?;
                check(cam.offset.unsigned_abs() <= 86_400_000, "The camera starts too far from the recording.")?;
            }
            if let Some(a) = &s.cam_area {
                crop(a)?;
            }
            within(s.speed, 0.25, 4.0, "Speed")?;
            within(s.volume, 0.0, 200.0, "Volume")?;
            check(s.end > s.start && s.end <= MAX_SOURCE, "A part ends before it starts.")?;
            check(s.len_ms() >= MIN_SEGMENT, "A part is too short to show.")?;
            if let Back::Color { color } = &s.layout.back {
                hex(color, "Background")?;
            }
            check((1..=4).contains(&s.layout.panes.len()), "A layout has 1 to 4 pictures.")?;
            for p in &s.layout.panes {
                let camera = s.cam.is_some() || s.cam_area.is_some();
                check(p.from == PaneFrom::Main || camera, "This part has no camera recording.")?;
                crop(&p.crop)?;
                let d = &p.dst;
                within(d.x, -4000.0, 4000.0, "Position")?;
                within(d.y, -4000.0, 4000.0, "Position")?;
                within(d.w, 2.0, 8000.0, "Size")?;
                within(d.h, 2.0, 8000.0, "Size")?;
                within(p.radius, 0.0, 4000.0, "Corners")?;
            }
            check(s.zooms.len() <= MAX_KEYS, "A part has too many zooms.")?;
            for z in &s.zooms {
                within(z.scale, 1.0, 5.0, "Zoom")?;
                within(z.cx, 0.0, 1.0, "Zoom centre")?;
                within(z.cy, 0.0, 1.0, "Zoom centre")?;
                check(z.dur > 0 && z.at.saturating_add(z.dur) <= s.len_ms(), "A zoom goes past its part.")?;
                check(z.in_dur.saturating_add(z.out_dur) <= z.dur, "A zoom goes in and out for longer than it lasts.")?;
            }
            check(s.zooms.windows(2).all(|w| w[0].at + w[0].dur <= w[1].at), "Two zooms overlap.")?;
            if let Some(c) = &s.colour {
                if let Some(l) = &c.look {
                    l.validate()?;
                }
                within(c.amount, 0.0, 100.0, "Look")?;
                for v in [c.brightness, c.contrast, c.saturation, c.warmth] {
                    within(v, -100.0, 100.0, "Colour")?;
                }
            }
            if let Some(t) = &s.transition {
                check(i > 0, "The first part can't have a transition before it.")?;
                // Each side keeps some picture of its own, so transitions never meet.
                let room = self.main[i - 1].len_ms().min(s.len_ms()) / 2;
                check(t.dur >= 60 && t.dur <= room, "A transition is longer than the parts allow.")?;
            }
        }
        let (_, total) = self.layout_main();
        check(total <= MAX_REEL, "A reel can be up to 3 minutes long.")?;

        let span = |at: Ms, dur: Ms| check(dur > 0 && at < total && dur <= MAX_REEL, "An item is outside the reel.");
        let items = self.overlays.len() + self.texts.len() + self.audio.len();
        check(items <= MAX_ITEMS, "This reel has too many items.")?;
        for o in &self.overlays {
            unique(&o.id)?;
            known(&o.media)?;
            span(o.at, o.dur)?;
            check(o.lane <= MAX_LANE, "Too many lanes.")?;
            within(o.w, 1.0, 8000.0, "Size")?;
            within(o.h, 1.0, 8000.0, "Size")?;
            o.place.validate()?;
            within(o.opacity, 0.0, 100.0, "Opacity")?;
            if let Some(s) = &o.sprite {
                check(
                    (1..=600).contains(&s.frames) && (1..=s.frames).contains(&s.cols),
                    "That sticker can't be played.",
                )?;
                within(s.fps, 1.0, 60.0, "Sticker speed")?;
            }
            check(o.fade_in.saturating_add(o.fade_out) <= o.dur, "The fades are longer than the item.")?;
            check(o.keys.len() <= MAX_KEYS, "An item has too many keyframes.")?;
            for k in &o.keys {
                Place { x: k.x, y: k.y, scale: k.scale, rotation: k.rotation }.validate()?;
                check(k.at <= o.dur, "A keyframe is outside its item.")?;
            }
            check(o.keys.windows(2).all(|w| w[0].at < w[1].at), "Keyframes are out of order.")?;
        }
        for t in &self.texts {
            unique(&t.id)?;
            span(t.at, t.dur)?;
            check(t.lane <= MAX_LANE, "Too many lanes.")?;
            text(&t.text, 500, "Text")?;
            check(t.enter_dur.saturating_add(t.exit_dur) <= t.dur, "The animations are longer than the text.")?;
            t.style.validate()?;
            t.place.validate()?;
        }
        if let Some(c) = &self.captions {
            c.style.validate()?;
            hex(&c.active, "Caption colour")?;
            hex(&c.key, "Key word colour")?;
            within(c.x, 0.0, f64::from(self.canvas.w), "Caption position")?;
            within(c.y, 0.0, f64::from(self.canvas.h), "Caption position")?;
            check((1..=8).contains(&c.max_words), "Words at a time: 1 to 8.")?;
            check(c.words.len() <= MAX_WORDS, "There are too many caption words.")?;
            for w in &c.words {
                text(&w.text, 80, "Caption word")?;
                check(
                    !w.text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}').is_empty() && w.end > w.at,
                    "A caption word has no text or no time.",
                )?;
                check(w.end <= MAX_SOURCE, "A caption word is outside the reel.")?;
            }
            check(c.words.windows(2).all(|w| w[0].at <= w[1].at), "Caption words are out of order.")?;
        }
        for a in &self.audio {
            unique(&a.id)?;
            known(&a.media)?;
            span(a.at, a.dur)?;
            check(a.lane <= MAX_LANE, "Too many lanes.")?;
            check(a.start <= MAX_SOURCE, "A sound starts past the end of its file.")?;
            check(a.loop_offset.unsigned_abs() <= MAX_SOURCE, "A sound starts past the end of its file.")?;
            within(a.volume, 0.0, 200.0, "Volume")?;
            check(a.fade_in.saturating_add(a.fade_out) <= a.dur, "The fades are longer than the sound.")?;
            within(a.speed, 0.25, 4.0, "Speed")?;
            check(a.repeat || a.source_end() <= MAX_SOURCE, "A sound starts past the end of its file.")?;
            check(!a.repeat || is_normal(&a.speed), "A looping sound plays at its normal speed.")?;
            check(!a.voice || !(a.duck || a.repeat), "The stream's sound can't loop or go quiet under itself.")?;
            if let Some(l) = &a.link {
                id(l)?;
            }
        }
        check(self.tracks.len() <= MAX_TRACKS, "This reel has too many tracks.")?;
        let mut listed = std::collections::HashSet::new();
        for t in &self.tracks {
            t.validate()?;
            check(listed.insert(&t.id), "A track is listed twice.")?;
        }
        check(self.markers.len() <= MAX_MARKERS, "Markers: at most 100.")?;
        for m in &self.markers {
            unique(&m.id)?;
            check(m.at <= MAX_REEL, "A marker is outside the reel.")?;
            text(&m.label, 60, "Marker")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> ReelDoc {
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")).unwrap()
    }

    #[test]
    fn the_shared_fixture_reads_validates_and_comes_back_the_same() {
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/full.json")).unwrap();
        let d = full();
        d.validate().unwrap();
        let again: ReelDoc = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(d, again);
        assert_eq!(raw["main"].as_array().unwrap().len(), d.main.len());
        // 6000 + 4000/2 - 400
        assert_eq!(d.layout_main(), (vec![0, 5600], 7600));
    }

    #[test]
    fn a_name_is_never_a_path() {
        for (kind, name) in [
            (MediaKind::Clip, "../a.mp4"),
            (MediaKind::Clip, "/etc/passwd"),
            (MediaKind::Import, "a/b.png"),
            (MediaKind::Import, "C:evil.png"),
            (MediaKind::Pack, "essentials/../../x"),
            (MediaKind::Pack, "essentials"),
            (MediaKind::Pack, "essentials/a\\b"),
            (MediaKind::Import, ""),
        ] {
            assert!(MediaRef { kind, name: name.into() }.validate().is_err(), "{name}");
        }
        assert!(MediaRef { kind: MediaKind::Pack, name: "essentials/fonts/Anton.ttf".into() }.validate().is_ok());
    }

    #[test]
    fn a_look_of_the_users_own_counts_as_used() {
        let mut d = full();
        let look = Some(MediaRef { kind: MediaKind::Import, name: "grade.cube".into() });
        d.main[0].colour =
            Some(Colour { look, amount: 1.0, brightness: 0.0, contrast: 0.0, saturation: 0.0, warmth: 0.0 });
        assert!(d.uses_import("grade.cube"));
    }

    #[test]
    fn times_have_an_end_and_a_webcam_inside_the_picture_is_a_camera() {
        let mut d = full();
        let word = Word { at: u64::MAX - 5, end: u64::MAX, text: "a".into(), key: false, line: None };
        d.captions.as_mut().unwrap().words = vec![word];
        assert!(d.validate().is_err());
        let mut d = full();
        d.audio[0].start = u64::MAX;
        assert!(d.validate().is_err());
        let mut d = full();
        d.main[0].cam = None;
        d.main[0].cam_area = Some(Rect { x: 0.7, y: 0.7, w: 0.3, h: 0.3 });
        d.validate().unwrap();
    }

    #[test]
    fn limits_are_refused_with_words() {
        let mut d = full();
        d.main[1].transition = Some(Transition { kind: TransitionKind::Fade, dur: 1900 });
        assert_eq!(d.validate().unwrap_err(), "A transition is longer than the parts allow.");
        let mut d = full();
        d.main[0].speed = f64::NAN;
        assert!(d.validate().is_err());
        let mut d = full();
        d.texts[0].style.colour = "#ffa424}{\\p1".into();
        assert!(d.validate().is_err());
        let mut d = full();
        d.media.clear();
        assert!(d.validate().is_err());
        let mut d = full();
        d.main[0].zooms[0].at = u64::MAX;
        assert_eq!(d.validate().unwrap_err(), "A zoom goes past its part.");
        let mut d = full();
        d.main[0].cam = None;
        assert_eq!(d.validate().unwrap_err(), "This part has no camera recording.");
    }

    fn tracks() -> ReelDoc {
        serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/tracks.json")).unwrap()
    }

    #[test]
    fn tracks_and_a_sound_of_its_own_read_and_come_back_the_same() {
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../../../../docs/plan/reels-fixtures/tracks.json")).unwrap();
        let d = tracks();
        d.validate().unwrap();
        let back = serde_json::to_value(&d).unwrap();
        assert_eq!(back["markers"], raw["markers"]);
        // 80 and 80.0 are the same number.
        assert_eq!(serde_json::from_value::<Vec<Track>>(raw["tracks"].clone()).unwrap(), d.tracks);
        assert_eq!(serde_json::from_value::<ReelDoc>(back).unwrap(), d);
        assert!(d.part_gain(&d.main[0]).abs() < 1e-9, "taken out");
        // 80 % of the part on a track at 80 %.
        assert!((d.part_gain(&d.main[1]) - 0.64).abs() < 1e-9);
        let voice = d.audio.iter().find(|a| a.voice).unwrap();
        assert!((d.item_gain(voice) - 0.96).abs() < 1e-9);
        // A reel saved before has none of the new names in it.
        let old = serde_json::to_string(&full()).unwrap();
        for name in ["detached", "tracks", "markers", "voice", "link"] {
            assert!(!old.contains(&format!("\"{name}\"")), "{name}");
        }
    }

    #[test]
    fn hidden_and_muted_tracks_are_left_out() {
        let d = tracks();
        let s = d.clone().shown();
        assert_eq!(s.overlays.len(), d.overlays.iter().filter(|o| o.lane != d.overlays[0].lane).count());
        assert!(s.audio.iter().all(|a| a.voice) && !s.audio.is_empty());
        assert!(s.captions.is_some(), "a locked track still shows");
        let mut d = full();
        d.tracks =
            vec![Track { id: "captions".into(), name: None, mute: false, hidden: true, locked: false, volume: None }];
        assert!(d.shown().captions.is_none());
    }

    #[test]
    fn a_track_or_a_voice_that_makes_no_sense_is_refused() {
        let track =
            |id: &str| Track { id: id.into(), name: None, mute: false, hidden: false, locked: true, volume: None };
        for id in ["", "audio", "audio:", "audio:01", "audio:+1", "audio:200", "video:0", "sound:1", "other:1"] {
            let mut d = full();
            d.tracks = vec![track(id)];
            assert!(d.validate().is_err(), "{id}");
        }
        for t in [
            Track { hidden: true, ..track("sound") },
            Track { mute: true, ..track("video") },
            Track { volume: Some(50.0), ..track("overlay:0") },
            Track { volume: Some(201.0), ..track("audio:0") },
            Track { volume: Some(f64::NAN), ..track("audio:0") },
            Track { name: Some("x".repeat(41)), ..track("audio:0") },
        ] {
            let mut d = full();
            d.tracks = vec![t.clone()];
            assert!(d.validate().is_err(), "{t:?}");
        }
        let mut d = full();
        d.tracks = vec![track("audio:0"), track("audio:0")];
        assert_eq!(d.validate().unwrap_err(), "A track is listed twice.");

        let broken: [fn(&mut AudioItem); 6] = [
            |a| a.speed = 5.0,
            |a| a.speed = f64::NAN,
            |a| (a.speed, a.repeat) = (2.0, true),
            |a| (a.voice, a.duck) = (true, true),
            |a| (a.voice, a.repeat) = (true, true),
            |a| a.link = Some("../x".into()),
        ];
        for (i, breaks) in broken.into_iter().enumerate() {
            let mut d = full();
            breaks(&mut d.audio[0]);
            assert!(d.validate().is_err(), "{i}");
        }
        // A loop goes round inside its file, however late it starts.
        let mut d = full();
        (d.audio[0].start, d.audio[0].dur, d.audio[0].repeat) = (MAX_SOURCE - 1_000, 2_000, true);
        d.validate().unwrap();
        d.audio[0].repeat = false;
        assert!(d.validate().is_err());

        let marker = |id: &str| Marker { id: id.into(), at: 0, colour: MarkerColour::Navy, label: String::new() };
        let mut d = full();
        d.markers = vec![marker("m"), marker("m")];
        assert_eq!(d.validate().unwrap_err(), "Two items share an id.");
        d.markers = vec![Marker { at: u64::MAX, ..marker("m") }];
        assert!(d.validate().is_err());
    }
}
