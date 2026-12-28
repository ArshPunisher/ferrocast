//! The reels calls on the engine: the list, finding moments in a recording and writing down what
//! is said. Finding is a clip job: it reads the sound once, then only looks at and listens to the
//! moments it picked. Nothing leaves this PC.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ferrocast_core::moments::MomentKind;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::doc::{
    CaptionMode, Captions, Colour, LayoutKind, MediaKind, Ms, Rect, ReelDoc, TextStyle, Transition, Word,
};
use super::draft;
use super::find::{self, Mark, Moment, RATE, WhyKind};
use super::store::{NewReel, Reel, ReelStore, ReelSummary};
use crate::clips::edit::write_new_then_rename;
use crate::clips::jobs::{JobCtx, JobKind, JobView, Made, cancelled, hidden};
use crate::clips::{Probe, input_args, io_refuse, probe_file};
use crate::studio::vertical_clip::{CancelOnDrop, stop_and_wait};
use crate::studio_host::{Said, Transcribe};
use crate::{Engine, EngineError};

/// Loudness is read at this rate: speech and shouts are all below 4 kHz.
const EAR_HZ: usize = 8_000;
const BLOCK: usize = EAR_HZ / RATE;
const WHISPER_HZ: usize = 16_000;
/// Pictures looked at to find the webcam.
const LOOKS: usize = 9;
const LOOK_W: u32 = 640;
const LOOK_H: u32 = 360;
const LOOK_LIMIT: Duration = Duration::from_secs(20);
const SOUND_LIMIT: Duration = Duration::from_secs(120);
const STOP_LIMIT: Duration = Duration::from_secs(60);
/// A moment that starts this near one already found is the same one.
const SAME_MS: u64 = 10_000;
/// A recording turned into one reel as it is, when it's longer than a reel can be.
const FIRST_MS: u64 = 60_000;
/// Reading a recording's sound gives up when nothing comes for this long (not a limit on the whole).
const SOUND_STALL: Duration = Duration::from_secs(120);

#[derive(Debug, Serialize)]
pub struct ReelsOverview {
    pub reels: Vec<ReelSummary>,
    pub ffmpeg_ready: bool,
    pub speech_ready: bool,
    pub essentials_ready: bool,
}

/// A look the user keeps, to put on any reel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReelStyle {
    pub id: String,
    pub name: String,
    pub captions: CaptionStyle,
    pub layout: LayoutKind,
    pub look: Option<Colour>,
    pub transition: Option<Transition>,
}

/// [`Captions`] without the words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptionStyle {
    pub style: TextStyle,
    pub mode: CaptionMode,
    pub active: String,
    pub key: String,
    pub x: f64,
    pub y: f64,
    pub max_words: u8,
}

const MAX_STYLES: usize = 50;

impl ReelStyle {
    /// Tried on a small reel: what a reel can't hold, a style can't either.
    fn validate(&self) -> Result<(), String> {
        let ok =
            |s: &str, max: usize| !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control);
        if !ok(&self.id, 40) || !ok(&self.name, 60) {
            return Err("A style needs a name of up to 60 characters.".into());
        }
        let m = Moment { start: 0, end: 20_000, score: 0, why: Vec::new() };
        let mut doc = draft::reel("a.mp4", &m, (1920, 1080), 30.0, None).doc;
        let c = self.captions.clone();
        doc.captions = Some(Captions {
            on: true,
            style: c.style,
            mode: c.mode,
            active: c.active,
            key: c.key,
            x: c.x,
            y: c.y,
            max_words: c.max_words,
            words: Vec::new(),
        });
        doc.main[0].colour = self.look.clone();
        let mut second = doc.main[0].clone();
        second.id = "part_2".into();
        second.transition = self.transition;
        doc.main.push(second);
        doc.validate()
    }
}

fn refuse(status: u16, code: &'static str, message: &str, hint: &str) -> EngineError {
    EngineError::Refused { status, code, message: message.into(), hint: hint.into(), retry_after: None }
}

fn not_heard() -> EngineError {
    refuse(
        422,
        "speech_failed",
        "The words couldn't be made out this time.",
        "Try again. If it keeps happening, download the speech model again in Studio, under Live captions.",
    )
}

/// Seconds as ffmpeg reads them.
pub(super) fn secs(ms: Ms) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// The level of a stretch of sound, dBFS.
fn level(block: &[f32]) -> f32 {
    let power = block.iter().map(|v| v * v).sum::<f32>() / block.len().max(1) as f32;
    if power > 1e-12 { 10.0 * power.log10() } else { -120.0 }
}

/// What a marker says about the recording, if anything.
fn mark_of(kind: MomentKind) -> Option<WhyKind> {
    match kind {
        MomentKind::Tip | MomentKind::Superchat | MomentKind::Bits => Some(WhyKind::BigTip),
        MomentKind::Gift => Some(WhyKind::GiftedSubs),
        MomentKind::Raid => Some(WhyKind::Raid),
        MomentKind::ChatSpike => Some(WhyKind::ChatSpike),
        MomentKind::Clip => Some(WhyKind::ClipThat),
        MomentKind::Manual => Some(WhyKind::Manual),
        MomentKind::FirstChatter | MomentKind::Scene => None,
    }
}

/// Words heard in `[from, to)` of a file, on the reel's timeline: from `at`, at `speed`.
fn on_timeline(said: &[Said], at: Ms, len: Ms, speed: f64) -> Vec<Word> {
    let t = |ms: u64| at + ((ms as f64 / speed).round() as Ms).min(len);
    said.iter()
        .filter_map(|s| {
            let text: String = s.text.chars().filter(|c| !c.is_control()).take(80).collect();
            let (start, end) = (t(s.start_ms), t(s.end_ms));
            (end > start && !text.trim().is_empty()).then(|| Word {
                at: start,
                end,
                text: text.trim().into(),
                key: false,
                line: None,
            })
        })
        .collect()
}

/// Words as a document takes them: in order, and no more than it holds.
fn in_order(words: &mut Vec<Word>) {
    words.sort_by_key(|w| w.at);
    words.truncate(2_000);
}

/// A recording's loudness as it arrives: at most `most` readings. None when nothing comes for
/// `stall`.
async fn read_levels(
    mut sound: impl AsyncRead + Unpin,
    most: usize,
    stall: Duration,
    mut heard: impl FnMut(usize),
) -> Option<Vec<f32>> {
    let mut bytes = vec![0_u8; BLOCK * 4];
    let mut loud = Vec::new();
    while loud.len() < most {
        // The end, or a last piece shorter than a reading.
        if tokio::time::timeout(stall, sound.read_exact(&mut bytes)).await.ok()?.is_err() {
            break;
        }
        let block: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        loud.push(level(&block));
        heard(loud.len());
    }
    Some(loud)
}

/// A title from what was said: from the exciting words on when there are some, else how it starts.
fn title_of(words: &[Word]) -> Option<String> {
    let line = |w: &[Word]| w.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
    let from = (0..words.len())
        .find(|i| {
            // The phrase begins here, not somewhere in the next few words.
            let end = (i + 4).min(words.len());
            find::said(&line(&words[*i..end])).is_some() && find::said(&line(&words[i + 1..end])).is_none()
        })
        .unwrap_or(0);
    let mut out = String::new();
    for w in words[from..].iter().take(7) {
        if out.chars().count() + w.text.chars().count() > 48 {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&w.text);
        if w.text.ends_with(['.', '!', '?', '।']) {
            break;
        }
    }
    let out = out.trim_end_matches([',', '.', ';', ':', '।']);
    let first = out.chars().next()?;
    Some(first.to_uppercase().chain(out.chars().skip(1)).collect())
}

impl Engine {
    pub(crate) fn reel_store(&self) -> &ReelStore {
        self.studio().reels.get_or_init(|| ReelStore::new(self.data_dir()))
    }

    /// Runs a store call off the async threads.
    pub(crate) async fn on_reels<T: Send + 'static>(
        &self,
        f: impl FnOnce(&ReelStore) -> Result<T, EngineError> + Send + 'static,
    ) -> Result<T, EngineError> {
        let engine = self.clone();
        tokio::task::spawn_blocking(move || f(engine.reel_store()))
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?
    }

    pub async fn reels(&self) -> Result<ReelsOverview, EngineError> {
        Ok(ReelsOverview {
            reels: self.on_reels(|s| Ok(s.list())).await?,
            ffmpeg_ready: self.ffmpeg_path().is_some(),
            speech_ready: self.speech_ready(),
            essentials_ready: self.has_pack("essentials"),
        })
    }

    fn speech(&self) -> Option<PathBuf> {
        self.speech_model_path("small").or_else(|| self.speech_model_path("base"))
    }

    fn speech_ready(&self) -> bool {
        self.speech().is_some() && self.studio_host().is_ok()
    }

    pub async fn reel(&self, id: &str) -> Result<Reel, EngineError> {
        let id = id.to_string();
        self.on_reels(move |s| s.open(&id)).await
    }

    pub async fn save_reel(&self, id: &str, doc: ReelDoc, rev: u64) -> Result<Reel, EngineError> {
        let id = id.to_string();
        self.on_reels(move |s| s.save(&id, doc, rev)).await
    }

    pub async fn decide_reel(&self, id: &str, keep: Option<bool>) -> Result<ReelSummary, EngineError> {
        let id = id.to_string();
        self.on_reels(move |s| s.decide(&id, keep)).await
    }

    pub async fn delete_reel(&self, id: &str) -> Result<(), EngineError> {
        let gone = id.to_string();
        self.on_reels(move |s| s.remove(&gone)).await?;
        // Its small copies are of no use to anyone else (`remove` checked the id).
        let _ = tokio::fs::remove_dir_all(self.reels_dir("proxy").join(id)).await;
        Ok(())
    }

    pub async fn reel_styles(&self) -> Result<Vec<ReelStyle>, EngineError> {
        let file = self.reels_dir("saved").join("styles.json");
        match tokio::fs::read(file).await {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| {
                tracing::warn!(error = %e, "the saved styles can't be read");
                refuse(
                    422,
                    "styles_unreadable",
                    "Your saved styles can't be read.",
                    "Update the app, or save them again.",
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(io_refuse("Couldn't read your styles", &e)),
        }
    }

    /// Keeps the whole list as it is sent.
    pub async fn save_reel_styles(&self, styles: Vec<ReelStyle>) -> Result<Vec<ReelStyle>, EngineError> {
        if styles.len() > MAX_STYLES {
            return Err(EngineError::Invalid(format!("You can keep {MAX_STYLES} styles.")));
        }
        let mut ids = std::collections::HashSet::new();
        for s in &styles {
            s.validate().map_err(EngineError::Invalid)?;
            if !ids.insert(&s.id) {
                return Err(EngineError::Invalid("Two styles share an id.".into()));
            }
        }
        let dir = self.reels_dir("saved");
        let bytes = serde_json::to_vec(&styles).map_err(|e| EngineError::Internal(e.to_string()))?;
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&dir).and_then(|()| write_new_then_rename(&dir.join("styles.json"), &bytes))
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))?
        .map_err(|e| io_refuse("Couldn't keep your styles", &e))?;
        Ok(styles)
    }

    /// A reel from a document the editor made (a copy, a blank one).
    pub async fn create_reel(&self, doc: ReelDoc) -> Result<Reel, EngineError> {
        self.one_reel(NewReel { doc, why: Vec::new(), score: 0, source: None }).await
    }

    async fn one_reel(&self, new: NewReel) -> Result<Reel, EngineError> {
        let mut made = self.on_reels(move |s| s.create(vec![new])).await?;
        made.pop().ok_or_else(|| EngineError::Internal("no reel was made".into()))
    }

    /// A clip as one reel: all of it, or its first minute when it's longer than a reel can be.
    pub async fn reel_from_clip(&self, clip: &str) -> Result<Reel, EngineError> {
        let path = self.clip_path(clip).await?;
        let ffmpeg = self.clips_ffmpeg()?;
        let probe = probe_file(&ffmpeg, &path).await?;
        let (total, src) = shape(&probe)?;
        let end = if total > super::doc::MAX_REEL { FIRST_MS } else { total };
        let m = Moment { start: 0, end, score: 0, why: Vec::new() };
        let area = self.webcam_in(&ffmpeg, &path, &[(0, end)], src).await;
        let mut new = draft::reel(clip, &m, src, f64::from(probe.fps.unwrap_or(30.0)), area);
        new.doc.title = clip.rsplit_once('.').map_or(clip, |(s, _)| s).chars().take(100).collect();
        self.one_reel(new).await
    }

    /// Finds the best moments of a recording and makes a reel of each → the job.
    pub async fn find_reels(&self, clip: &str, max: Option<usize>) -> Result<JobView, EngineError> {
        let path = self.clip_path(clip).await?;
        let ffmpeg = self.clips_ffmpeg()?;
        let max = max.unwrap_or(find::MAX_MOMENTS);
        if !(1..=find::MAX_MOMENTS).contains(&max) {
            return Err(EngineError::Invalid(format!("max: 1 to {}.", find::MAX_MOMENTS)));
        }
        let clip = clip.to_string();
        let stem = clip.rsplit_once('.').map_or(clip.as_str(), |(s, _)| s).to_string();
        let label = format!("Find moments in {stem}");
        Ok(self.start_clip_job(JobKind::Find, label, move |ctx| async move {
            let probe = probe_file(&ffmpeg, &path).await?;
            let (total, src) = shape(&probe)?;
            if total < find::MIN_LEN {
                return Err(refuse(
                    422,
                    "clip_too_short",
                    "That clip is already short.",
                    "Open it in the editor to make a reel of all of it.",
                ));
            }
            let loud = if probe.has_audio { ctx.levels(&ffmpeg, &path, total).await? } else { Vec::new() };
            let marks = ctx.engine.marks_in(&path, total).await;
            let list = ctx.engine.on_reels(|s| Ok(s.list())).await?;
            let known: Vec<Ms> =
                list.iter().filter_map(|r| r.source.as_ref()).filter(|s| s.clip == clip).map(|s| s.at).collect();
            let picked = find::pick(total, &loud, &marks, max);
            let found = !picked.is_empty();
            let fresh: Vec<Moment> =
                picked.into_iter().filter(|m| known.iter().all(|k| k.abs_diff(m.start) > SAME_MS)).collect();
            if fresh.is_empty() {
                return Err(if found {
                    refuse(
                        409,
                        "no_new_moments",
                        "You have the best moments of this recording already.",
                        "Pick another recording.",
                    )
                } else {
                    refuse(
                        422,
                        "nothing_found",
                        "Nothing stood out in this recording.",
                        "Open it in the editor to pick a part yourself.",
                    )
                });
            }
            let spans: Vec<(Ms, Ms)> = fresh.iter().map(|m| (m.start, m.end)).collect();
            let area = tokio::select! {
                a = ctx.engine.webcam_in(&ffmpeg, &path, &spans, src) => a,
                () = ctx.cancel.wait() => return Err(cancelled()),
            };
            ctx.progress(0.7);
            let fps = f64::from(probe.fps.unwrap_or(30.0));
            let mut new = Vec::new();
            for (i, m) in fresh.iter().enumerate() {
                let mut m = m.clone();
                // No speech model, nothing said, or it failed (logged): the reel is good without words.
                let said = if probe.has_audio {
                    let heard = ctx.hear(&ffmpeg, &path, m.start, m.end).await;
                    if ctx.cancel.is_set() {
                        return Err(cancelled());
                    }
                    heard.unwrap_or_default()
                } else {
                    None
                };
                let mut words = on_timeline(&said.unwrap_or_default(), 0, m.end - m.start, 1.0);
                in_order(&mut words);
                let line = words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
                if let Some(k) = find::said(&line).filter(|k| !m.why.contains(k)) {
                    m.why.push(k);
                }
                let mut r = draft::reel(&clip, &m, src, fps, area);
                if let Some(t) = title_of(&words) {
                    r.doc.title = t;
                }
                if let Some(c) = &mut r.doc.captions {
                    c.words = words;
                }
                new.push(r);
                ctx.progress(0.7 + 0.3 * (i + 1) as f32 / fresh.len() as f32);
            }
            if ctx.cancel.is_set() {
                return Err(cancelled());
            }
            ctx.engine.on_reels(move |s| s.create(new)).await?;
            Ok(Made { output: None })
        }))
    }

    /// Writes down what is said in a reel, with a time for each word → the job. The reel itself
    /// doesn't change: the editor puts them in.
    pub async fn make_reel_words(&self, id: &str) -> Result<JobView, EngineError> {
        let reel = self.reel(id).await?;
        let ffmpeg = self.clips_ffmpeg()?;
        if !self.speech_ready() {
            return Err(refuse(
                422,
                "no_speech_model",
                "Captions need a speech model on this PC.",
                "Download one in Studio, under Live captions, then try again.",
            ));
        }
        // Every file is checked before the job starts.
        let mut parts = Vec::new();
        for s in &reel.doc.main {
            let m = reel.doc.media.get(&s.media).ok_or_else(|| {
                refuse(422, "reel_invalid", "A file this reel uses is missing from its list.", "Add it again.")
            })?;
            if matches!(m.kind, MediaKind::Clip | MediaKind::Import) && s.volume > 0.0 {
                let path = self.reel_file(m).await?;
                // A silent video has nothing to write down.
                parts.push(probe_file(&ffmpeg, &path).await?.has_audio.then_some(path));
            } else {
                parts.push(None);
            }
        }
        let id = id.to_string();
        Ok(self.start_clip_job(JobKind::Words, format!("Captions for {}", reel.summary.title), move |ctx| async move {
            let (starts, _) = reel.doc.layout_main();
            let mut words: Vec<Word> = Vec::new();
            for (i, s) in reel.doc.main.iter().enumerate() {
                if let Some(path) = &parts[i] {
                    let said = ctx.hear(&ffmpeg, path, s.start, s.end).await?.unwrap_or_default();
                    words.extend(on_timeline(&said, starts[i], s.len_ms(), s.speed));
                }
                ctx.progress((i + 1) as f32 / reel.doc.main.len() as f32);
            }
            if words.is_empty() {
                return Err(refuse(422, "nothing_said", "Nothing was said in this reel.", "Add a text instead."));
            }
            // Under a transition both parts are heard.
            in_order(&mut words);
            ctx.engine.on_reels(move |st| st.set_words(&id, &words)).await?;
            Ok(Made { output: None })
        }))
    }

    pub async fn reel_words(&self, id: &str) -> Result<Vec<Word>, EngineError> {
        let id = id.to_string();
        self.on_reels(move |s| s.words(&id)).await
    }

    /// What happened while a recording was made: a file is last written when its recording ends.
    async fn marks_in(&self, path: &Path, total: Ms) -> Vec<Mark> {
        let end = std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok();
        let Some(end) = end.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) else { return Vec::new() };
        let start = end.as_millis() as i64 - total as i64;
        let list = match self.markers(Some(start.clamp(0, crate::now().0))).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "finding moments without the markers");
                return Vec::new();
            }
        };
        list.iter()
            .filter(|m| m.at >= start)
            .filter_map(|m| Some(Mark { at: (m.at - start) as u64, kind: mark_of(m.kind)? }))
            .filter(|m| m.at <= total)
            .collect()
    }

    /// Where the webcam is in a recording, looked for in pictures spread over `spans`. None when
    /// this PC can't find faces, or there is no camera.
    async fn webcam_in(&self, ffmpeg: &Path, path: &Path, spans: &[(Ms, Ms)], src: (u32, u32)) -> Option<Rect> {
        let host = self.studio_host().ok()?;
        let total: Ms = spans.iter().map(|(a, b)| b - a).sum();
        let mut pictures = Vec::new();
        for i in 0..LOOKS as u64 {
            // Evenly over all of them together.
            let mut left = total * (2 * i + 1) / (2 * LOOKS as u64);
            let at = spans.iter().find_map(|(a, b)| {
                let len = b - a;
                if left < len {
                    Some(a + left)
                } else {
                    left -= len;
                    None
                }
            })?;
            let mut cmd = hidden(ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss", &secs(at)])
                .args(input_args(path))
                .args(["-an", "-frames:v", "1", "-vf", &format!("scale={LOOK_W}:{LOOK_H}")])
                .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
                .kill_on_drop(true);
            if let Ok(Ok(o)) = tokio::time::timeout(LOOK_LIMIT, cmd.output()).await
                && o.stdout.len() == (LOOK_W * LOOK_H * 4) as usize
            {
                pictures.push(o.stdout);
            }
        }
        let looks = tokio::time::timeout(LOOK_LIMIT, host.faces(pictures, LOOK_W, LOOK_H)).await.ok()?.ok()?;
        draft::cam_area(&looks, src)
    }
}

/// How long a recording is and how big its picture is; refused when it has none.
fn shape(p: &Probe) -> Result<(Ms, (u32, u32)), EngineError> {
    match (p.duration_ms, p.width, p.height) {
        (Some(ms), Some(w), Some(h)) if ms > 0 && w > 0 && h > 0 && p.has_video => Ok((ms, (w, h))),
        _ => Err(refuse(
            422,
            "not_a_video",
            "That file has no picture to make a reel from.",
            "Pick a recording with video.",
        )),
    }
}

impl JobCtx {
    /// How loud a file is all the way through, [`RATE`] times a second. Up to 0.65 of the job.
    async fn levels(&self, ffmpeg: &Path, path: &Path, total: Ms) -> Result<Vec<f32>, EngineError> {
        let mut cmd = hidden(ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"]).args(input_args(path)).args([
            "-vn",
            "-sn",
            "-dn",
            "-ac",
            "1",
            "-ar",
            &EAR_HZ.to_string(),
            "-f",
            "f32le",
            "-",
        ]);
        let most = (find::MOST_MS / 1000) as usize * RATE;
        self.levels_from(cmd, total, most, SOUND_STALL).await
    }

    async fn levels_from(
        &self,
        mut cmd: tokio::process::Command,
        total: Ms,
        most: usize,
        stall: Duration,
    ) -> Result<Vec<f32>, EngineError> {
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| EngineError::Internal(e.to_string()))?;
        let out = child.stdout.take().ok_or_else(|| EngineError::Internal("no sound from ffmpeg".into()))?;
        let unreadable = || {
            refuse(
                422,
                "sound_unreadable",
                "The sound of that recording couldn't be read.",
                "The file may be damaged. Try another recording.",
            )
        };
        let work = async {
            let loud = read_levels(out, most, stall, |n| {
                if n.is_multiple_of(RATE * 30) {
                    self.progress((0.65 * (n * 1000 / RATE) as f32 / total as f32).min(0.65));
                }
            })
            .await?;
            // All that is wanted is here: what else ffmpeg would write doesn't matter.
            if loud.len() == most {
                return Some((loud, true));
            }
            let status = tokio::time::timeout(stall, child.wait()).await.ok()?;
            Some((loud, status.is_ok_and(|s| s.success())))
        };
        let done = tokio::select! {
            r = work => r,
            () = self.cancel.wait() => {
                let _ = child.kill().await;
                return Err(cancelled());
            }
        };
        let Some((loud, ok)) = done else {
            tracing::warn!("reading a recording's sound stalled");
            return Err(unreadable());
        };
        // A recording cut off by a crash still has most of its sound.
        if !ok && loud.len() < RATE * 10 {
            return Err(unreadable());
        }
        Ok(loud)
    }

    /// What is said from `from` to `to` in a file, word by word, timed from `from`. None without a
    /// speech model; a failure is an error of its own, never "nothing was said".
    async fn hear(&self, ffmpeg: &Path, path: &Path, from: Ms, to: Ms) -> Result<Option<Vec<Said>>, EngineError> {
        let (Some(model), Ok(host)) = (self.engine.speech(), self.engine.studio_host()) else { return Ok(None) };
        let run = hidden(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-ss", &secs(from)])
            .args(input_args(path))
            .args(["-t", &secs(to - from), "-vn", "-ac", "1", "-ar", &WHISPER_HZ.to_string(), "-f", "f32le", "-"])
            .kill_on_drop(true)
            .output();
        let sound = tokio::select! {
            r = tokio::time::timeout(SOUND_LIMIT, run) => match r {
                Ok(Ok(o)) if o.status.success() => o.stdout,
                Ok(Ok(o)) => {
                    let said = String::from_utf8_lossy(&o.stderr).chars().take(300).collect::<String>();
                    tracing::warn!(status = %o.status, said, "a reel's sound couldn't be read for captions");
                    return Err(not_heard());
                }
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "FFmpeg didn't start for a reel's captions");
                    return Err(not_heard());
                }
                Err(_) => {
                    tracing::warn!("reading a reel's sound took too long");
                    return Err(not_heard());
                }
            },
            () = self.cancel.wait() => return Err(cancelled()),
        };
        let sound: Vec<f32> = sound.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let flag = Arc::new(AtomicBool::new(false));
        let _stop_when_gone = CancelOnDrop(flag.clone());
        let how = Transcribe { model, language: "auto".into(), translate: false, words: true, cancel: flag.clone() };
        let mut work = tokio::spawn(async move { host.transcribe(sound, how).await });
        tokio::select! {
            r = &mut work => match r {
                Ok(Ok(said)) => Ok(Some(said)),
                other => {
                    tracing::warn!(?other, "a reel couldn't be transcribed");
                    Err(not_heard())
                }
            },
            () = self.cancel.wait() => {
                stop_and_wait(&flag, work, STOP_LIMIT).await;
                Err(cancelled())
            }
        }
    }
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
