//! Streaming and recording with Ferrocast's own encoders (ENGINE.md E1, behind the "own
//! encoder" switch): libobs still draws and mixes, but its finished frames and sound go through
//! ferrocore's encoders, out over RTMP by Go live's own sender to the same server libobs
//! would send to (Go live's ingest on this computer), or into a crash-safe MP4. Everything after
//! looks the same to the rest of the app.
//!
//! With the engine drawing too (E7, `OwnStream::drawn`), libobs isn't in the picture at all:
//! the collection is opened in ferrocore's engine, which draws, mixes and encodes it, and
//! follows the Studio's scene changes and edits (`OwnStream::follow`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use ferrocast_golive::push::{self, Destination, Health, PushState, Retry};
use ferrocast_golive::{Hub, Target};
use ferrocore::TransitionKind;
use ferrocore::audio::AudioConfig;
use ferrocore::engine::{Canvas as AvCanvas, Engine, EngineConfig, OutputKind};
use ferrocore::pipeline::Tag;
use ferrocore::video::{PixelFormat, RateControl, VideoCodec, VideoConfig};

use crate::collection::VERTICAL_SIZE;
use crate::oops::{self, OopsCut, OopsRefused, OopsState};
use crate::{EncodeSettings, RecordPlan, RecordStats, StreamSettings, StreamStats, StudioError};

const CAMERA_PICKER_KINDS: [&str; 6] =
    ["av_capture_input", "av_capture_input_v2", "macos-avcapture", "macos-avcapture-fast", "dshow_input", "v4l2_input"];

fn matching_camera_holds_session_with(
    stage: &crate::stage::Stage,
    kind: &str,
    key: &str,
    value: &serde_json::Value,
    holds_session: impl Fn(&str) -> bool,
) -> bool {
    if !CAMERA_PICKER_KINDS.contains(&kind) || value.as_str().is_some_and(|s| s.trim().is_empty()) {
        return false;
    }
    for src in stage.sources() {
        if !CAMERA_PICKER_KINDS.contains(&src.kind.as_str()) {
            continue;
        }
        let Ok(settings) = stage.settings(&src.name) else {
            continue;
        };
        let matched = settings.get(key).is_some_and(|v| v == value)
            || ["device", "uid", "video_device_id", "device_id"]
                .iter()
                .any(|k| settings.get(*k).is_some_and(|v| v == value));
        if matched && holds_session(&src.name) {
            return true;
        }
    }
    false
}

/// True when any staged camera matching `(kind, key, value)` still owns an open capture session
/// while waiting or in `no_signal`, so picker stills avoid opening a competing capture session.
pub fn matching_camera_holds_session(
    stage: &crate::stage::Stage,
    kind: &str,
    key: &str,
    value: &serde_json::Value,
) -> bool {
    matching_camera_holds_session_with(stage, kind, key, value, |name| {
        // Gate on `camera_status` before reading `stage.engine()` so unstarted stages do not
        // initialize an engine just to answer a picker check.
        stage.camera_status(name).is_some()
            && stage.engine().is_ok_and(|shared| shared.engine.is_camera_holding_session(name))
    })
}

/// Our encoder's settings for `e` at a picture of this size and rate.
/// A frame rate as a number (29.97 for 30 with broadcast timing).
fn fps_f32(fps: u32, ntsc: bool) -> f32 {
    if ntsc { fps as f32 * 1000.0 / 1001.0 } else { fps as f32 }
}

fn video_config(e: &EncodeSettings, width: u32, height: u32, fps: u32, ntsc: bool) -> VideoConfig {
    let codec = if e.video_encoder.to_ascii_lowercase().contains("hevc") { VideoCodec::Hevc } else { VideoCodec::H264 };
    VideoConfig {
        codec,
        input: PixelFormat::Nv12,
        width,
        height,
        // Broadcast timing (29.97): the rate is told as a fraction.
        fps_num: if ntsc { fps.max(1) * 1000 } else { fps.max(1) },
        fps_den: if ntsc { 1001 } else { 1 },
        bitrate_kbps: e.video_kbps.max(100),
        rate: rate_of(e),
        keyframe_secs: e.keyframe_s,
        software: is_x264(&e.video_encoder),
        profile: ferrocore::video::H264Profile::from_name(&e.profile),
        // Only the Mac's own encoder reorders frames; x264 and FFmpeg's give times back by order.
        bframes: e.bframes && !is_x264(&e.video_encoder),
        preset: x264_option(e, "preset", &ferrocore::video::X264_PRESETS),
        tune: x264_option(e, "tune", &ferrocore::video::X264_TUNES),
    }
}

/// An x264 preset or tune the settings' encoder options carry (`encode.extra`); only x264 uses it.
fn x264_option(e: &EncodeSettings, key: &str, list: &[&str]) -> Option<u8> {
    if !is_x264(&e.video_encoder) {
        return None;
    }
    e.extra.get(key).and_then(|v| v.as_str()).and_then(|n| ferrocore::video::x264_index(list, n))
}

/// A stream's encoder: platforms ask for a keyframe every 2 s, so "let the encoder pick" (0) is 2.
fn for_stream(mut v: VideoConfig) -> VideoConfig {
    if v.keyframe_secs == 0 {
        v.keyframe_secs = 2;
    }
    v
}

/// x264 (and Lossless) run through FFmpeg, which Ferrocast fetches the first time it's needed.
const NO_FFMPEG: &str =
    "x264 or Lossless before FFmpeg is downloaded (Go live › Vertical › Cut it from your stream fetches it)";

/// Why this stream can't use our encoders (it then uses libobs's), or None when it can.
pub(crate) fn unsupported(s: &StreamSettings, main_canvas: bool) -> Option<&'static str> {
    if !main_canvas {
        Some("the vertical picture's stream")
    } else if s.vod_track.is_some_and(|t| !(2..=6).contains(&t)) {
        Some("a VOD track other than 2 to 6")
    } else if is_x264(&s.encode.video_encoder) && !ferrocore::ffenc::available() {
        Some(NO_FFMPEG)
    } else if !own_codec_ok(&s.encode.video_encoder) {
        Some("this encoder (ours is H.264 or HEVC on the Mac's hardware)")
    } else {
        system_unsupported(&s.encode.video_encoder)
    }
}

/// Why this recording can't use our encoders, or None when it can.
pub(crate) fn unsupported_recording(plan: &RecordPlan) -> Option<&'static str> {
    if is_x264(&plan.encode.video_encoder) && !ferrocore::ffenc::available() {
        Some(NO_FFMPEG)
    } else if !own_codec_ok(&plan.encode.video_encoder) {
        Some("this encoder (ours is H.264 or HEVC on the Mac's hardware)")
    } else {
        system_unsupported(&plan.encode.video_encoder)
    }
}

/// What of `encode` and `muxer` Ferrocore doesn't apply, in words (logged when an output
/// starts): OBS's own encoder options and muxer settings were libobs's; profiles saved before
/// Ferrocore drew everything may still carry them. Never a reason to refuse the output.
pub(crate) fn not_applied(encode: &crate::EncodeSettings, muxer: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !encode.extra.is_empty() {
        let keys: Vec<&str> = encode.extra.keys().map(String::as_str).collect();
        out.push(format!("the encoder's own options ({})", keys.join(", ")));
    }
    if !muxer.trim().is_empty() {
        out.push(format!("the muxer settings ({})", muxer.trim()));
    }
    out
}

/// The rate our encoder runs at. Constant quality is libobs's 0 (lossless) … 51 scale: x264's
/// rate factor as it is, or VideoToolbox's 0-1 as libobs turns it (Mac only: FFmpeg's hardware
/// encoders keep a bitrate).
fn rate_of(e: &EncodeSettings) -> RateControl {
    match e.quality {
        Some(q) if is_x264(&e.video_encoder) => RateControl::Crf(q.min(51) as u8),
        Some(q) => RateControl::Quality((100 - q.min(51) * 100 / 51) as f32 / 100.0),
        None if e.vbr => RateControl::Average,
        None if e.strict_cbr => RateControl::CappedCbr,
        None => RateControl::Cbr,
    }
}

/// Off a Mac our encoders go through FFmpeg: H.264 only, and only with an encoder that works.
fn system_unsupported(encoder_id: &str) -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        None
    } else if encoder_id.to_ascii_lowercase().contains("hevc") {
        Some("HEVC on this system (ours does H.264 here so far)")
    } else if ferrocore::ffenc::h264_encoder().is_none() {
        Some("this system without a working FFmpeg H.264 encoder")
    } else {
        None
    }
}

/// Whether the picked encoder is one ours stands in for: the Mac's hardware H.264 or HEVC, or
/// x264 (through FFmpeg).
fn own_codec_ok(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    !(id.contains("av1") || id.contains("aom") || id.contains("svt") || id.contains("prores"))
}

/// x264, OBS's software encoder (`obs_x264`): ours runs it through FFmpeg.
fn is_x264(id: &str) -> bool {
    id.to_ascii_lowercase().contains("x264")
}

#[derive(Debug, Default)]
struct Counts {
    bytes: AtomicU64,
    frames: AtomicU32,
    running: AtomicBool,
    error: Mutex<Option<String>>,
    /// A new bitrate asked for while live (0: none), for the encoder thread to take.
    new_kbps: AtomicU32,
    /// What the stream delay holds now, in bytes (0 without a delay).
    delay_bytes: AtomicU64,
}

/// Where a stream goes: the server, the key, and how it reconnects.
pub(crate) struct Send<'a> {
    pub server: &'a str,
    pub key: &'a str,
    pub reconnect: Option<(u32, u32)>,
}

/// A stream or recording through our encoders; dropping it ends it (the encoders flushed, the
/// server told, the file closed).
#[derive(Debug)]
pub(crate) struct OwnStream {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    counts: Arc<Counts>,
    /// The sender's health and its stop, when streaming.
    health: Option<tokio::sync::watch::Receiver<Health>>,
    stop_push: Option<tokio::sync::watch::Sender<bool>>,
    runtime: Option<tokio::runtime::Runtime>,
    /// Our engine drawing the collection (instead of libobs's frames).
    drawn: Option<Drawn>,
    hub: Option<Arc<Hub>>,
    /// The delayed tail of the stream, sent after it ended.
    drain: Arc<DrainGate>,
    /// Starts a delayed stream on its hub when its first packet is let go.
    begin: Arc<Begin>,
    /// Armed Oops controller shared with `Delayed` when `oops: true`.
    oops_ctrl: Option<Arc<Mutex<ArmedDelayed>>>,
    /// SRT, RIST and WHIP destinations beside the stream, by id.
    directs: std::collections::HashMap<String, DirectRun>,
    /// True for Producer Seat watch outputs (clamped 250–1500 kbps, never Oops or stats-counted).
    watch: bool,
}

/// One SRT, RIST or WHIP destination being sent to.
#[derive(Debug)]
struct DirectRun {
    stop: tokio::sync::watch::Sender<bool>,
    health: tokio::sync::watch::Receiver<Health>,
    telemetry: tokio::sync::watch::Receiver<ferrocast_golive::PushTelemetry>,
}

/// The Studio's one engine, with the collection open: every drawn output (and the preview)
/// shares it, so a camera or a microphone is opened once whatever runs.
#[derive(Debug)]
pub(crate) struct Shared {
    pub engine: Engine,
    seen: Mutex<Seen>,
}

/// What the shared engine last opened.
#[derive(Debug)]
struct Seen {
    /// The collection as last opened, without the scene on air: when it differs, it's opened
    /// again (at most twice a second).
    shown: serde_json::Value,
    opened: std::time::Instant,
    on_air: Option<String>,
    /// What couldn't come over.
    skipped: Vec<String>,
    /// Sources shown on their own (Source Record, projectors, screenshots), reference-counted so
    /// their hidden scenes survive reopens while any holder is open and are removed when the last
    /// holder closes.
    alone: std::collections::HashMap<String, usize>,
    /// Outputs showing the vertical picture: they follow its scene on air.
    vertical: Vec<u64>,
    /// Faded to black (OBS's Fade to Black): black stays on air until it fades back.
    black: bool,
}

impl Shared {
    /// Starts the engine at `canvas` with the collection `doc` open.
    pub(crate) fn open_at(canvas: crate::Canvas, doc: &serde_json::Value) -> Result<Arc<Self>, StudioError> {
        let drawn = engine_doc(doc);
        let doc: &serde_json::Value = &drawn;
        // The strong noise removal, when this build has it.
        #[cfg(feature = "deepfilter")]
        crate::denoiser::install();
        let config = engine_config(&canvas);
        // Each output brings its own encoding; these only fill the gaps.
        let video =
            video_config(&EncodeSettings::with_encoder(""), canvas.width, canvas.height, canvas.fps, config.ntsc);
        let audio = AudioConfig { sample_rate: config.sample_rate, channels: 2, bitrate_kbps: 160 };
        let engine = Engine::new(config, video, audio)
            .map_err(|e| StudioError::Failed(format!("Ferrocast's own engine couldn't start: {e}")))?;
        let skipped = engine.load_obs(doc);
        for s in &skipped {
            tracing::info!("Ferrocast's own engine doesn't bring this over yet: {s}");
        }
        let on_air = doc.get("current_program_scene").and_then(serde_json::Value::as_str).map(String::from);
        engine.set_vertical_scene(vertical_meter_scene(doc));
        tracing::info!("Ferrocast's own engine opened the scenes");
        Ok(Arc::new(Self {
            engine,
            seen: Mutex::new(Seen {
                shown: without_on_air(doc),
                opened: std::time::Instant::now(),
                on_air,
                skipped,
                alone: std::collections::HashMap::new(),
                vertical: Vec::new(),
                black: false,
            }),
        }))
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps a source shown alone (a projector, screenshot, or Source Record) through reopens.
    /// Pair every call with [`Self::release_alone`]. The scene is made again if the last holder
    /// took it away between the caller's `show_alone` and now (the count and the scene change
    /// together, under the lock).
    pub(crate) fn keep_alone(&self, name: &str) {
        let mut seen = self.seen();
        *seen.alone.entry(name.to_string()).or_insert(0) += 1;
        if let Err(e) = keep_alone_scene(&self.engine, name) {
            tracing::warn!("Ferrocast's own engine lost the source it shows alone: {e}");
        }
    }

    /// Releases one holder of `name`'s solo scene; removes the hidden scene once no holders remain.
    pub(crate) fn release_alone(&self, name: &str) {
        let mut seen = self.seen();
        match seen.alone.get_mut(name) {
            Some(n) if *n > 1 => *n -= 1,
            Some(_) => {
                seen.alone.remove(name);
                self.engine.remove_scene(&alone_scene(name));
            }
            None => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn alone_count(&self) -> usize {
        self.seen().alone.len()
    }

    pub(crate) fn skipped(&self) -> Vec<String> {
        self.seen().skipped.clone()
    }

    /// Opens `doc` again now, whatever changed (the scene store calls it after each edit;
    /// unchanged sources keep running).
    pub(crate) fn reopen(&self, doc: &serde_json::Value) {
        self.reopen_with(doc, false);
    }

    /// As [`Self::reopen`]; `full` opens it all again even when only settings changed (Refresh:
    /// sources that couldn't open are tried again).
    pub(crate) fn reopen_with(&self, doc: &serde_json::Value, full: bool) {
        let drawn = engine_doc(doc);
        let doc: &serde_json::Value = &drawn;
        let mut seen = self.seen();
        // Only settings changed (a slider, a filter, a move): applied in place, nothing taken
        // off air. The black scene, scenes recorded alone and the vertical picture's outputs
        // are the engine's own and stay as they are.
        if let Some(skipped) = (!full).then(|| self.engine.apply_same_sources(doc)).flatten() {
            for s in skipped.iter().filter(|s| !seen.skipped.contains(s)) {
                tracing::warn!("Ferrocast's own engine left this out: {s}");
            }
            seen.skipped = skipped;
            seen.shown = without_on_air(doc);
            seen.on_air = doc.get("current_program_scene").and_then(serde_json::Value::as_str).map(String::from);
            let on = vertical_on_air(doc);
            for id in &seen.vertical {
                let _ = self.engine.set_output_scene(*id, on.clone());
            }
            self.engine.set_vertical_scene(vertical_meter_scene(doc));
            return;
        }
        let skipped = self.engine.load_obs(doc);
        // What an edit just left out says why (a shader effect that doesn't compile…).
        for s in skipped.iter().filter(|s| !seen.skipped.contains(s)) {
            tracing::warn!("Ferrocast's own engine left this out: {s}");
        }
        seen.skipped = skipped;
        let alone_names: Vec<String> = seen.alone.keys().cloned().collect();
        for name in alone_names {
            if let Err(e) = keep_alone_scene(&self.engine, &name) {
                tracing::warn!("Ferrocast's own engine lost the source it records: {e}");
            }
        }
        seen.shown = without_on_air(doc);
        seen.opened = std::time::Instant::now();
        seen.on_air = doc.get("current_program_scene").and_then(serde_json::Value::as_str).map(String::from);
        let on = vertical_on_air(doc);
        for id in &seen.vertical {
            let _ = self.engine.set_output_scene(*id, on.clone());
        }
        self.engine.set_vertical_scene(vertical_meter_scene(doc));
        // Opening again cleared the black scene and put the scene on air back: black stays.
        if seen.black {
            self.engine.set_scene(BLACK, Vec::new());
            let _ = self.engine.go(BLACK);
        }
    }

    /// Fades to black over `ms` (on), or back to the scene on air.
    pub(crate) fn fade_black(&self, on: bool, ms: u64) -> Result<(), StudioError> {
        let mut seen = self.seen();
        let to = if on {
            self.engine.set_scene(BLACK, Vec::new());
            BLACK.to_string()
        } else {
            seen.on_air.clone().ok_or_else(|| StudioError::Failed("Nothing's on air to fade back to.".into()))?
        };
        self.engine.go_with(&to, TransitionKind::Fade, ms).map_err(|e| StudioError::Failed(e.to_string()))?;
        seen.black = on;
        Ok(())
    }

    pub(crate) fn is_black(&self) -> bool {
        self.seen().black
    }

    /// Puts `scene` on air now through transition `id` lasting `ms`, with its `settings`
    /// (OBS's keys: a direction, a colour, a wipe's picture, a stinger's video).
    pub(crate) fn go_with(
        &self,
        scene: &str,
        id: &str,
        ms: u64,
        settings: &serde_json::Value,
    ) -> Result<(), StudioError> {
        let fail = |e: ferrocore::AvError| StudioError::Failed(e.to_string());
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if id == "obs_stinger_transition" {
            let path = settings.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
            // OBS keeps the cut in ms (type 0) or frames (type 1, at 60 a second here).
            let point = settings.get("transition_point").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let cut_ms = if settings.get("transition_point_type").and_then(serde_json::Value::as_u64) == Some(1) {
                point * 1000 / 60
            } else {
                point
            };
            if !path.is_empty() {
                match self.engine.go_stinger(scene, std::path::Path::new(path), cut_ms) {
                    Ok(()) => {
                        let mut seen = self.seen();
                        seen.on_air = Some(scene.to_string());
                        seen.black = false;
                        return Ok(());
                    }
                    // A video that's gone or broken mustn't stop the switch: it fades instead.
                    Err(e) => tracing::warn!(error = %e, "the stinger couldn't play: fading instead"),
                }
            }
        }
        let (kind, ms) = transition_of(id, ms, settings);
        self.engine.go_with(scene, kind, ms).map_err(fail)?;
        let mut seen = self.seen();
        seen.on_air = Some(scene.to_string());
        seen.black = false;
        Ok(())
    }
}

/// One engine output, held by the stream and the recording that share its encode (a recording
/// "Same as stream"): the last holder gone stops it, whatever way each went (stopped, failed,
/// replaced, the app quitting; projects-60's review).
#[derive(Debug)]
struct Lease {
    shared: Arc<Shared>,
    output: u64,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Our engine closes its output (encoders flushed).
        if let Err(e) = self.shared.engine.stop_output(self.output) {
            tracing::warn!("Ferrocast's own engine didn't close its output cleanly: {e}");
        }
        self.shared.seen().vertical.retain(|o| *o != self.output);
    }
}

/// What a holder of a shared output is to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Stream,
    Record,
    /// Neither shared nor shareable: a replay buffer, a source shown alone, the vertical stream.
    Alone,
}

/// An output on the shared engine.
#[derive(Debug)]
struct Drawn {
    shared: Arc<Shared>,
    output: u64,
    lease: Arc<Lease>,
    role: Role,
    /// A recording's plan (its names and when to split), and when the file now written began.
    plan: Option<(RecordPlan, std::time::Instant)>,
    /// The scene or source shown on its own, when this is a Source Record.
    solo: Option<String>,
    /// The engine's frames made and skipped when this output began: its stats count from
    /// there (the engine's own count from when the Studio started, so a recording started
    /// later showed every frame skipped before it as its own).
    from: (u64, u64),
    video: Mutex<VideoConfig>,
    audio: AudioConfig,
    oops: bool,
}

/// Where a replay buffer's saves stand: the last file written, or why the last save failed.
#[derive(Debug, Default)]
pub(crate) struct ReplaySaved {
    pub last: Option<std::path::PathBuf>,
    pub failed: Option<String>,
}

/// What a drawn output is: where it goes, how it's encoded, and which picture.
pub(crate) struct Drawing<'a> {
    pub send_to: Option<Send<'a>>,
    pub hub: Option<Arc<Hub>>,
    pub fps: Option<u32>,
    pub record: Option<&'a std::path::Path>,
    pub encode: &'a EncodeSettings,
    /// OBS's sound tracks (1 to 6) a recording carries; empty is track 1.
    pub tracks: &'a [u8],
    /// Seconds the stream is held back.
    pub delay_s: u32,
    /// Arm Oops to cut what the delay holds and fill the gap with a cover.
    pub oops: bool,
    /// The vertical picture (9:16, its own scenes) instead of the main one.
    pub vertical: bool,
    /// A replay buffer instead: seconds kept, and at most this many megabytes (0: no limit).
    pub replay: Option<(u32, u32)>,
    /// One scene or source on its own (OBS's Source Record) instead of what's on air.
    pub solo: Option<&'a str>,
    /// More qualities a stream sends as extra video tracks (Twitch Enhanced Broadcasting).
    pub video_tracks: &'a [(u32, u32, u32)],
}

/// The empty scene Fade to Black shows (no collection names a scene like it).
const BLACK: &str = "\u{1}Ferrocast: black";

/// The scene a source shown alone is drawn from (no collection names a scene like it).
fn alone_scene(name: &str) -> String {
    format!("\u{1}Ferrocast: {name} on its own")
}

/// Shows a scene, or a source alone, for a Source Record → the scene to draw and the size: a
/// scene at `canvas`; a source at its own size (waited for up to 2 s while it starts; `canvas`
/// if it has none by then), exactly (a recording crops it to even); a group at its box.
pub(crate) fn show_alone(engine: &Engine, name: &str, canvas: (u32, u32)) -> Result<(String, u32, u32), StudioError> {
    if engine.scene_names().iter().any(|s| s == name) {
        return Ok((name.to_string(), canvas.0, canvas.1));
    }
    // A group is a scene of its own inside the engine, its sources placed in its box: drawn
    // at the box's size it's the group alone (owner, 12 Nov: a group's screenshot failed).
    if let Some((w, h)) = engine.group_size(name) {
        return Ok((name.to_string(), w, h));
    }
    let fail = || StudioError::Failed(format!("Ferrocast's own engine can't show \"{name}\" on its own yet."));
    let started = std::time::Instant::now();
    let (id, size) = loop {
        let (id, size) = engine.source_named(name).ok_or_else(fail)?;
        if size.is_some() || started.elapsed() >= Duration::from_secs(2) {
            break (id, size);
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Its own pixels exactly (a screenshot of it is 1:1): rounded to even, a 1917-wide window
    // was scaled a pixel wider and blurred (owner, 12 Nov). A recording crops to even instead.
    let (w, h) = size.map_or(canvas, |(w, h)| (w.max(1), h.max(1)));
    let (w, h) = if (w, h) == (0, 0) { canvas } else { (w, h) };
    let item = ferrocore::engine::SceneItem::new(
        id,
        ferrocore::Placement {
            bounds: ferrocore::Bounds::Fit,
            bounds_width: w as f32,
            bounds_height: h as f32,
            ..Default::default()
        },
    );
    let scene = alone_scene(name);
    engine.set_scene(&scene, vec![item]);
    Ok((scene, w, h))
}

/// A source recorded alone, after the collection was opened again: its scene (the engine's
/// own, kept through the load) points at the source as it is now. Never waits: this runs on the
/// window's thread with every edit, and waiting for a picture that isn't there (a camera
/// unplugged) froze the window two seconds each time.
fn keep_alone_scene(engine: &Engine, name: &str) -> Result<(), StudioError> {
    if engine.scene_names().iter().any(|s| s == name) || engine.group_size(name).is_some() {
        return Ok(());
    }
    let (id, _) = engine
        .source_named(name)
        .ok_or_else(|| StudioError::Failed(format!("Ferrocast's own engine can't show \"{name}\" on its own yet.")))?;
    let scene = alone_scene(name);
    match engine.scene(&scene) {
        Some(items) if items.iter().all(|it| it.source == id) => Ok(()),
        // The source was opened anew: the same place, the new one.
        Some(mut items) => {
            for it in &mut items {
                it.source = id;
            }
            engine.set_scene(&scene, items);
            Ok(())
        }
        None => show_alone_now(engine, name),
    }
}

/// As [`show_alone`], without waiting for the source's size (the canvas's until it has one).
fn show_alone_now(engine: &Engine, name: &str) -> Result<(), StudioError> {
    let (id, size) = engine
        .source_named(name)
        .ok_or_else(|| StudioError::Failed(format!("Ferrocast's own engine can't show \"{name}\" on its own yet.")))?;
    let (w, h) = size.unwrap_or((engine.config().width, engine.config().height));
    let item = ferrocore::engine::SceneItem::new(
        id,
        ferrocore::Placement {
            bounds: ferrocore::Bounds::Fit,
            bounds_width: w.max(1) as f32,
            bounds_height: h.max(1) as f32,
            ..Default::default()
        },
    );
    engine.set_scene(&alone_scene(name), vec![item]);
    Ok(())
}

/// The vertical picture's scene on air in a saved collection.
fn vertical_on_air(doc: &serde_json::Value) -> Option<String> {
    doc.pointer("/ferrocast/vertical/current_scene")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// The scene the vertical meters read: the vertical picture's scene on air while the vertical
/// picture is on (None when it is off: no vertical audio work at all).
fn vertical_meter_scene(doc: &serde_json::Value) -> Option<String> {
    if doc.pointer("/ferrocast/vertical/on").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    vertical_on_air(doc)
}

/// The audio format, from the settings (set before the engine opens or an output starts): the rate
/// the engine mixes at (44100 or 48000, from the next start) and the names of the six audio tracks
/// in a recording's file.
static AUDIO_RATE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(48_000);
static TRACK_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Broadcast timing (29.97, 59.94, 23.976), from the settings; the engine reads it when it opens.
static NTSC: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_ntsc(on: bool) {
    NTSC.store(on, Ordering::Relaxed);
}

pub(crate) fn set_audio_format(rate: u32, names: Vec<String>) {
    AUDIO_RATE.store(if rate == 44_100 { 44_100 } else { 48_000 }, Ordering::Relaxed);
    *TRACK_NAMES.lock().unwrap_or_else(|p| p.into_inner()) = names;
}

/// What the engine runs at for a canvas: its size and rate, and the sound rate set.
fn engine_config(canvas: &crate::Canvas) -> EngineConfig {
    EngineConfig {
        width: canvas.width,
        height: canvas.height,
        fps: canvas.fps.max(1),
        ntsc: NTSC.load(Ordering::Relaxed) && matches!(canvas.fps, 24 | 30 | 60),
        sample_rate: AUDIO_RATE.load(Ordering::Relaxed),
        ..EngineConfig::default()
    }
}

/// The names of the file's audio tracks, for the tracks (1 to 6) a recording carries.
fn names_for(tracks: &[u8]) -> Vec<String> {
    let names = TRACK_NAMES.lock().unwrap_or_else(|p| p.into_inner());
    tracks.iter().map(|t| names.get(usize::from(*t).saturating_sub(1)).cloned().unwrap_or_default()).collect()
}

/// The most a stream delay holds in memory (OBS has no cap: a long delay through an outage grows
/// until it runs out). At the cap the oldest seconds go, from a keyframe to the next.
const DELAY_MAX_MB_DEFAULT: u32 = 256;

/// The cap now, in megabytes (the Studio's setting; set before each stream starts).
static DELAY_CAP_MB: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(DELAY_MAX_MB_DEFAULT);

pub(crate) fn set_delay_cap_mb(mb: u32) {
    DELAY_CAP_MB.store(mb.clamp(16, 4096), Ordering::Relaxed);
}

/// The stream on its way to Go live's hub, held back `delay` first (OBS's stream delay: what
/// you do shows that much later, so viewers can't snipe). Ending does not dump what's still held
/// in one burst (the hub drops what a listener can't take at once): it is sent on at the pace it
/// would have gone, so the last seconds are not lost, and a new stream (or `discard_delay`) cuts
/// the rest short.
struct Delayed {
    hub: Arc<Hub>,
    counts: Arc<Counts>,
    delay: Duration,
    held: std::collections::VecDeque<(std::time::Instant, Tag)>,
    held_bytes: usize,
    cap: usize,
    /// Dropped through the tail without finding a main keyframe: drop inter frames until the next keyframe.
    need_key: bool,
    /// Said once: the cap was reached.
    capped: bool,
    gate: Arc<DrainGate>,
    begin: Arc<Begin>,
    /// Present only when Oops is armed; plain delayed streams never enter `oops.rs`.
    armed: Option<Arc<Mutex<ArmedDelayed>>>,
    /// Held while an unarmed delayed stream or its draining tail is still sending.
    live_token: Option<Arc<()>>,
}

#[derive(Debug, Clone)]
struct CoverCfg {
    video: VideoConfig,
    audio: AudioConfig,
    extra_audio_tracks: usize,
    video_tracks: Vec<(u32, u32, u32)>,
}

#[derive(Debug)]
struct ArmedDelayed {
    hub: Arc<Hub>,
    counts: Arc<Counts>,
    delay: Duration,
    held: std::collections::VecDeque<(std::time::Instant, Tag)>,
    held_bytes: usize,
    cap: usize,
    capped: bool,
    gate: Arc<DrainGate>,
    begin: Arc<Begin>,
    oops: oops::Oops,
    draining: bool,
    ended: bool,
    cover_gen: u64,
    cover_cancel: Arc<AtomicBool>,
    cover_cfg: Option<CoverCfg>,
}

#[derive(Debug)]
enum OopsEntry {
    Unarmed(std::sync::Weak<()>),
    Armed(std::sync::Weak<Mutex<ArmedDelayed>>),
}

#[cfg(not(test))]
fn oops_outputs() -> &'static Mutex<Vec<OopsEntry>> {
    static OOPS_OUTPUTS: Mutex<Vec<OopsEntry>> = Mutex::new(Vec::new());
    &OOPS_OUTPUTS
}

/// Tests run side by side in one process: each has its own streams, so its own list.
#[cfg(test)]
fn oops_outputs() -> &'static Mutex<Vec<OopsEntry>> {
    thread_local! {
        static LIST: &'static Mutex<Vec<OopsEntry>> = Box::leak(Box::default());
    }
    LIST.with(|l| *l)
}

pub(crate) const WATCH_START_KBPS: u32 = 800;
pub(crate) const WATCH_MIN_KBPS: u32 = 250;
pub(crate) const WATCH_MAX_KBPS: u32 = 1500;

/// Computes the watch output dimensions (`<= 960x540`, preserving canvas aspect ratio, even,
/// never upscaling).
pub(crate) fn watch_size(canvas_w: u32, canvas_h: u32) -> (u32, u32) {
    let cw = canvas_w.max(2);
    let ch = canvas_h.max(2);
    if cw <= 960 && ch <= 540 {
        return ((cw & !1).max(2), (ch & !1).max(2));
    }
    if u64::from(cw) * 540 >= u64::from(ch) * 960 {
        let h = ((960 * u64::from(ch) + u64::from(cw) / 2) / u64::from(cw)) as u32;
        let h = ((h + 1) & !1).clamp(2, 540.min(ch & !1).max(2));
        (960, h)
    } else {
        let w = ((540 * u64::from(cw) + u64::from(ch) / 2) / u64::from(ch)) as u32;
        let w = ((w + 1) & !1).clamp(2, 960.min(cw & !1).max(2));
        (w, 540)
    }
}

/// Computes the engine frame divisor so watch output stays at or below 30 fps.
pub(crate) fn watch_fps_divisor(canvas_fps: u32) -> u32 {
    canvas_fps.max(1).div_ceil(30).max(1)
}

/// Picks hardware encoding when it supports H.264 Baseline without B-frame reordering, else x264.
pub(crate) fn watch_use_software() -> bool {
    if cfg!(target_os = "macos") && std::env::var("FERROCAST_AV_ENCODER").as_deref() != Ok("ffmpeg") {
        // Native VideoToolbox supports H.264 Baseline with AllowFrameReordering = false.
        return false;
    }
    ferrocore::ffenc::hw_h264_baseline_no_bframes().is_none()
}

fn register_unarmed(token: &Arc<()>) {
    let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
    prune_oops_list(&mut list);
    list.push(OopsEntry::Unarmed(Arc::downgrade(token)));
}

fn register_armed(ctrl: &Arc<Mutex<ArmedDelayed>>) {
    let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
    prune_oops_list(&mut list);
    list.push(OopsEntry::Armed(Arc::downgrade(ctrl)));
}

fn prune_oops_list(list: &mut Vec<OopsEntry>) {
    list.retain(|e| match e {
        OopsEntry::Unarmed(w) => w.strong_count() > 0,
        OopsEntry::Armed(w) => w.strong_count() > 0,
    });
}

#[cfg(test)]
pub(crate) fn oops_output_count_for_test() -> usize {
    let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
    prune_oops_list(&mut list);
    list.len()
}

pub(crate) fn oops() -> Result<OopsCut, OopsRefused> {
    oops_at(std::time::Instant::now())
}

pub(crate) fn oops_state() -> OopsState {
    oops_state_at(std::time::Instant::now())
}

pub(crate) fn oops_covering() -> bool {
    let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
    prune_oops_list(&mut list);
    list.iter().any(|entry| {
        let OopsEntry::Armed(w) = entry else { return false };
        let Some(arc) = w.upgrade() else { return false };
        let g = arc.lock().unwrap_or_else(|p| p.into_inner());
        !g.ended && g.oops.is_covering()
    })
}

fn oops_at(now: std::time::Instant) -> Result<OopsCut, OopsRefused> {
    let mut gates_to_cancel = Vec::new();
    let res = {
        let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
        oops_on(&mut list, now, &mut gates_to_cancel)
    };
    for gate in gates_to_cancel {
        gate.cancel();
    }
    res
}

fn oops_on(
    list: &mut Vec<OopsEntry>,
    now: std::time::Instant,
    gates_to_cancel: &mut Vec<Arc<DrainGate>>,
) -> Result<OopsCut, OopsRefused> {
    prune_oops_list(list);
    let mut has_unarmed = false;
    let mut armed_arcs = Vec::new();
    for e in &*list {
        match e {
            OopsEntry::Unarmed(_) => has_unarmed = true,
            OopsEntry::Armed(w) => {
                if let Some(a) = w.upgrade() {
                    armed_arcs.push(a);
                }
            }
        }
    }
    if armed_arcs.is_empty() {
        return Err(if has_unarmed { OopsRefused::NotArmed } else { OopsRefused::NotLive });
    }
    let mut guards: Vec<std::sync::MutexGuard<'_, ArmedDelayed>> =
        armed_arcs.iter().map(|a| a.lock().unwrap_or_else(|p| p.into_inner())).collect();
    let active_count = guards.iter().filter(|g| !g.ended).count();
    if active_count == 0 {
        return Err(if has_unarmed { OopsRefused::NotArmed } else { OopsRefused::NotLive });
    }
    // Never a cut that says it worked while another stream goes on showing it.
    if has_unarmed || guards.iter().any(|g| !g.ended && !g.can_cut()) {
        return Err(OopsRefused::NotArmed);
    }
    let mut max_cut_ms = 0u32;
    let mut max_back_ms = 0u32;
    for g in &mut guards {
        if g.ended {
            continue;
        }
        let cut = g.cut_at(now, gates_to_cancel)?;
        max_cut_ms = max_cut_ms.max(cut.cut_ms);
        max_back_ms = max_back_ms.max(cut.back_ms);
    }
    Ok(OopsCut { cut_ms: max_cut_ms, back_ms: max_back_ms })
}

fn oops_state_at(now: std::time::Instant) -> OopsState {
    let mut list = oops_outputs().lock().unwrap_or_else(|p| p.into_inner());
    oops_state_on(&mut list, now)
}

fn oops_state_on(list: &mut Vec<OopsEntry>, now: std::time::Instant) -> OopsState {
    prune_oops_list(list);
    let armed_arcs: Vec<Arc<Mutex<ArmedDelayed>>> = list
        .iter()
        .filter_map(|e| match e {
            OopsEntry::Armed(w) => w.upgrade(),
            OopsEntry::Unarmed(_) => None,
        })
        .collect();
    if armed_arcs.is_empty() {
        return OopsState { armed: false, ready: false, back_ms: 0, why_not_ready: None };
    }
    let mut any_active = false;
    let mut all_ready = true;
    let mut max_back_ms = 0u32;
    let mut why_not_ready = None;
    if list.iter().any(|e| matches!(e, OopsEntry::Unarmed(w) if w.strong_count() > 0)) {
        all_ready = false;
        why_not_ready = Some("Another stream started without Oops.".to_string());
    }
    for arc in armed_arcs {
        let g = arc.lock().unwrap_or_else(|p| p.into_inner());
        if g.ended {
            continue;
        }
        any_active = true;
        max_back_ms = max_back_ms.max(g.back_ms_at(now));
        // Not `can_cut`: before the first picture leaves, a press works with no cover, and the
        // button must not say it's ready only to switch off once the stream is out.
        if !g.draining
            && !g.oops.is_covering()
            && let Err(why) = g.oops.readiness()
        {
            all_ready = false;
            why_not_ready.get_or_insert(why);
        }
    }
    if !any_active {
        return OopsState { armed: false, ready: false, back_ms: 0, why_not_ready: None };
    }
    OopsState { armed: true, ready: all_ready, back_ms: max_back_ms, why_not_ready }
}

/// What starts a delayed stream on its hub (`Hub::start`, then its metadata) when its first packet is
/// let go, not when the stream begins: until then nothing is live, so the sender to Go live's local
/// server, and the platforms behind it, don't connect and sit idle for the whole delay (a server
/// hangs up on a publisher that sends nothing: mediamtx after 10 s, and the local server after 25;
/// every destination reconnected over and over, and auto quality saw it as a struggling upload).
#[derive(Default)]
struct Begin {
    start: Mutex<Option<Starter>>,
    /// Changes to the stream's metadata made (a reshape) before it started: applied once it has.
    patches: Mutex<Vec<Patch>>,
    started: AtomicBool,
}

type Starter = Box<dyn FnOnce(&Hub) + std::marker::Send>;
type Patch = Box<dyn Fn(&mut ferrocast_golive::hub::StreamMetadata) + std::marker::Send>;

impl std::fmt::Debug for Begin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Begin").field("started", &self.started.load(Ordering::Relaxed)).finish_non_exhaustive()
    }
}

impl Begin {
    fn set(&self, f: impl FnOnce(&Hub) + std::marker::Send + 'static) {
        *self.start.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(f));
    }

    /// Changes the metadata platforms are told: now when the stream is live on its hub, else when it
    /// goes live (the hub's start would erase a change made before it).
    fn change(&self, hub: &Hub, f: impl Fn(&mut ferrocast_golive::hub::StreamMetadata) + std::marker::Send + 'static) {
        let mut patches = self.patches.lock().unwrap_or_else(|p| p.into_inner());
        if self.start.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            patches.push(Box::new(f));
        } else {
            drop(patches);
            hub.metadata_changed(f);
        }
    }

    fn run(&self, hub: &Hub) {
        // One lock (taken first, as `change` takes it) over taking the start, starting and the
        // changes queued before: a change made meanwhile waits for all of it. It went to the hub
        // directly once the start was taken, and the start's own metadata (or an older queued
        // change) then overwrote it (CodeRabbit).
        let mut patches = self.patches.lock().unwrap_or_else(|p| p.into_inner());
        let f = self.start.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(f) = f {
            f(hub);
            for p in std::mem::take(&mut *patches) {
                hub.metadata_changed(p);
            }
            self.started.store(true, Ordering::Release);
        }
    }
}

/// A stream's delayed tail being sent after it ended: lets the stream's owner wait for it, and
/// whoever starts the next stream (or discards the delay) cut it short.
#[derive(Debug, Default)]
pub(crate) struct DrainGate {
    state: Mutex<DrainState>,
    cv: std::sync::Condvar,
    /// When the last held tag is sent, and how many bytes are still to go (for the status).
    ends_at: Mutex<Option<std::time::Instant>>,
    left_bytes: AtomicU64,
}

#[derive(Debug, Default)]
struct DrainState {
    running: bool,
    cancel: bool,
}

/// Drains in progress (every stream's tail), so a new stream can end them.
static DRAINS: Mutex<Vec<std::sync::Weak<DrainGate>>> = Mutex::new(Vec::new());

fn discard_drains_in(drains: &mut Vec<std::sync::Weak<DrainGate>>, now: std::time::Instant) -> u64 {
    drains.retain(|w| w.strong_count() > 0);
    let mut cut_ms = 0u64;
    for g in drains.iter().filter_map(std::sync::Weak::upgrade) {
        cut_ms = cut_ms.max(g.cancel_returning_active_ms(now));
    }
    cut_ms
}

/// Ends every delayed tail still being sent (a new stream starts, or the streamer chose to stop
/// at once): what's left of the delay is dropped, returning the maximum cut milliseconds.
pub(crate) fn discard_delay_ms() -> u64 {
    let mut drains = DRAINS.lock().unwrap_or_else(|p| p.into_inner());
    discard_drains_in(&mut drains, std::time::Instant::now())
}

/// Ends every delayed tail still being sent (a new stream starts, or the streamer chose to stop
/// at once): what's left of the delay is dropped.
pub(crate) fn discard_delay() {
    let _ = discard_delay_ms();
}

/// A delayed tail being sent now: seconds to go and megabytes left (None when there is none).
pub(crate) fn delay_drain() -> Option<(f64, f64)> {
    let drains = DRAINS.lock().unwrap_or_else(|p| p.into_inner());
    drains.iter().filter_map(std::sync::Weak::upgrade).filter(|g| g.is_running()).find_map(|g| {
        let ends = (*g.ends_at.lock().unwrap_or_else(|p| p.into_inner()))?;
        let left = ends.saturating_duration_since(std::time::Instant::now()).as_secs_f64();
        Some((left, g.left_bytes.load(Ordering::Relaxed) as f64 / 1e6))
    })
}

impl DrainGate {
    fn cancel_returning_active_ms(&self, now: std::time::Instant) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let was_active = st.running && !st.cancel;
        st.cancel = true;
        self.cv.notify_all();
        drop(st);
        if !was_active {
            return 0;
        }
        let ends = *self.ends_at.lock().unwrap_or_else(|p| p.into_inner());
        ends.map_or(0, |t| t.saturating_duration_since(now).as_millis() as u64)
    }

    fn cancel(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).cancel = true;
        self.cv.notify_all();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).running
    }

    fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).cancel
    }

    /// Blocks until the drain is over (sent, or cancelled).
    fn wait_done(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while st.running {
            st = self.cv.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Waits until `at`; false when the drain was cancelled meanwhile.
    fn wait_until(&self, at: std::time::Instant) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if st.cancel {
                return false;
            }
            let Some(left) = at.checked_duration_since(std::time::Instant::now()).filter(|d| !d.is_zero()) else {
                return true;
            };
            st = self.cv.wait_timeout(st, left).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    fn finish(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).running = false;
        self.cv.notify_all();
    }
}

/// A sequence header: kept whatever else is dropped, or the stream couldn't be decoded.
fn is_header(t: &Tag) -> bool {
    match t {
        Tag::Video { body, .. } => {
            ferrocast_golive::flv::video_is_header(body)
                || ferrocast_golive::flv::video_extra_track(body).is_some_and(|(_, header)| header)
        }
        Tag::Audio { body, .. } => {
            ferrocast_golive::flv::audio_is_header(body)
                || ferrocast_golive::flv::audio_extra_track(body).is_some_and(|(_, header)| header)
        }
    }
}

fn is_keyframe(t: &Tag) -> bool {
    matches!(
        t,
        Tag::Video { body, .. }
            if !is_header(t)
                && body.first().is_some_and(|&b| !(b & 0x80 != 0 && b & 0x0f == 6))
                && ferrocast_golive::flv::video_is_keyframe(body)
    )
}

fn tag_len(t: &Tag) -> usize {
    match t {
        Tag::Video { body, .. } | Tag::Audio { body, .. } => body.len(),
    }
}

struct ArmedInit {
    gop: Duration,
    cover_building: bool,
    cover_cfg: Option<CoverCfg>,
}

struct SendStep {
    out: Vec<Tag>,
    note_idr: bool,
    rebuild: Option<(CoverCfg, u64, Arc<AtomicBool>)>,
}

impl Delayed {
    fn new(hub: Arc<Hub>, counts: Arc<Counts>, delay: Duration, gate: Arc<DrainGate>, begin: Arc<Begin>) -> Self {
        Self {
            hub,
            counts,
            delay,
            held: std::collections::VecDeque::new(),
            held_bytes: 0,
            cap: DELAY_CAP_MB.load(Ordering::Relaxed) as usize * 1024 * 1024,
            need_key: false,
            capped: false,
            gate,
            begin,
            armed: None,
            live_token: None,
        }
    }

    fn new_armed(
        hub: Arc<Hub>,
        counts: Arc<Counts>,
        delay: Duration,
        gate: Arc<DrainGate>,
        begin: Arc<Begin>,
        init: ArmedInit,
    ) -> (Self, Arc<Mutex<ArmedDelayed>>) {
        let cap = DELAY_CAP_MB.load(Ordering::Relaxed) as usize * 1024 * 1024;
        let armed = Arc::new(Mutex::new(ArmedDelayed {
            hub: hub.clone(),
            counts: counts.clone(),
            delay,
            held: std::collections::VecDeque::new(),
            held_bytes: 0,
            cap,
            capped: false,
            gate: gate.clone(),
            begin: begin.clone(),
            oops: oops::Oops::new(delay, init.gop, init.cover_building),
            draining: false,
            ended: false,
            cover_gen: 0,
            cover_cancel: Arc::new(AtomicBool::new(false)),
            cover_cfg: init.cover_cfg,
        }));
        let me = Self {
            hub,
            counts,
            delay,
            held: std::collections::VecDeque::new(),
            held_bytes: 0,
            cap,
            need_key: false,
            capped: false,
            gate,
            begin,
            armed: Some(armed.clone()),
            live_token: None,
        };
        (me, armed)
    }

    fn send(&mut self, t: Tag) {
        if self.armed.is_some() {
            return self.send_at(t, std::time::Instant::now());
        }
        if self.delay.is_zero() {
            return pass(&self.hub, &self.counts, &self.begin, t);
        }
        if self.need_key && !is_header(&t) {
            if is_keyframe(&t) {
                self.need_key = false;
            } else {
                return;
            }
        }
        // Notify upstream watchers that a coded IDR left the encoder, even while delay holds packets.
        if is_keyframe(&t) {
            self.hub.note_encoded_idr();
        }
        self.held_bytes += tag_len(&t);
        self.held.push_back((std::time::Instant::now(), t));
        while self.held.front().is_some_and(|(at, _)| at.elapsed() >= self.delay) {
            if let Some((_, t)) = self.held.pop_front() {
                self.held_bytes -= tag_len(&t);
                pass(&self.hub, &self.counts, &self.begin, t);
            }
        }
        self.keep_under_cap();
        self.counts.delay_bytes.store(self.held_bytes as u64, Ordering::Relaxed);
    }

    fn send_at(&mut self, t: Tag, now: std::time::Instant) {
        let Some(armed) = &self.armed else {
            return self.send(t);
        };
        let step = {
            let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
            st.send_at(t, now)
        };
        if step.note_idr {
            self.hub.note_encoded_idr();
        }
        if let Some((cfg, epoch, cancel)) = step.rebuild {
            spawn_cover_build(armed.clone(), cfg, epoch, cancel);
        }
        for tag in step.out {
            pass(&self.hub, &self.counts, &self.begin, tag);
        }
    }

    /// Over the cap: the oldest seconds are dropped, up to the next keyframe (never a header).
    fn keep_under_cap(&mut self) {
        while self.held_bytes > self.cap {
            let mut headers = Vec::new();
            let mut dropped = false;
            while self.held.front().is_some_and(|(_, t)| !(dropped && is_keyframe(t))) {
                let Some((at, t)) = self.held.pop_front() else { break };
                if is_header(&t) {
                    headers.push((at, t));
                } else {
                    self.held_bytes -= tag_len(&t);
                    dropped = true;
                }
            }
            for h in headers.into_iter().rev() {
                self.held.push_front(h);
            }
            if !dropped {
                break;
            }
            if !self.held.iter().any(|(_, t)| is_keyframe(t)) {
                self.need_key = true;
            }
            if !self.capped {
                self.capped = true;
                tracing::warn!(
                    cap_mb = self.cap / (1024 * 1024),
                    "the stream delay's memory is full: the oldest seconds are dropped"
                );
            }
        }
    }

    #[cfg(test)]
    fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
        if let Some(armed) = &self.armed {
            armed.lock().unwrap_or_else(|p| p.into_inner()).cap = cap;
        }
    }
}

impl ArmedDelayed {
    fn can_cut(&self) -> bool {
        self.draining || self.oops.can_cut()
    }

    fn back_ms_at(&self, now: std::time::Instant) -> u32 {
        let first_kept_at = self.held.iter().find(|(_, t)| !is_header(t)).map(|(at, _)| *at);
        self.oops.back_ms(now, first_kept_at)
    }

    fn cut_at(
        &mut self,
        now: std::time::Instant,
        gates_to_cancel: &mut Vec<Arc<DrainGate>>,
    ) -> Result<OopsCut, OopsRefused> {
        if self.ended {
            return Err(OopsRefused::NotLive);
        }
        if self.draining {
            let last_at = self.held.iter().rev().find(|(_, t)| !is_header(t)).map(|(at, _)| *at);
            let cut_ms = last_at.map_or(0, |at| {
                u32::try_from((at + self.delay).saturating_duration_since(now).as_millis()).unwrap_or(u32::MAX)
            });
            self.held.clear();
            self.held_bytes = 0;
            self.ended = true;
            self.cover_cancel.store(true, Ordering::Release);
            self.gate.left_bytes.store(0, Ordering::Relaxed);
            self.counts.delay_bytes.store(0, Ordering::Relaxed);
            gates_to_cancel.push(self.gate.clone());
            return Ok(OopsCut { cut_ms, back_ms: 0 });
        }
        let oldest_at = self.held.iter().find(|(_, t)| !is_header(t)).map(|(at, _)| *at);
        let cut = self.oops.cut(now, oldest_at)?;
        self.held.retain(|(_, t)| is_header(t));
        self.held_bytes = self.held.iter().map(|(_, t)| tag_len(t)).sum();
        self.counts.delay_bytes.store(self.held_bytes as u64, Ordering::Relaxed);
        Ok(cut)
    }

    /// Drops the cover being made, if any, and says what to make instead (`spawn_cover_build`).
    fn start_cover(&mut self) -> Option<(CoverCfg, u64, Arc<AtomicBool>)> {
        let cfg = self.cover_cfg.clone()?;
        self.cover_cancel.store(true, Ordering::Release);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cover_cancel = cancel.clone();
        self.cover_gen = self.cover_gen.wrapping_add(1);
        self.oops.begin_cover_build(Duration::from_secs(u64::from(cfg.video.gop_secs())));
        Some((cfg, self.cover_gen, cancel))
    }

    /// Takes the cover made for `built_kbps`. If the bitrate changed again meanwhile and the cover
    /// no longer fits, answers with the next one to make: the header that would have asked for it
    /// has already gone by.
    fn cover_made(&mut self, cover: oops::Cover, built_kbps: u32) -> Option<(CoverCfg, u64, Arc<AtomicBool>)> {
        self.oops.set_cover(cover);
        let changed = self.cover_cfg.as_ref().is_some_and(|c| c.video.bitrate_kbps != built_kbps);
        if changed && !self.oops.fits_stream() { self.start_cover() } else { None }
    }

    fn send_at(&mut self, t: Tag, now: std::time::Instant) -> SendStep {
        let mut out = Vec::new();
        self.drain_due_at(now, &mut out);
        let mut rebuild = None;
        if is_header(&t) && self.oops.on_header(&t) && !self.oops.is_building() {
            rebuild = self.start_cover();
        }
        if !self.oops.accept_incoming(&t) {
            self.counts.delay_bytes.store(self.held_bytes as u64, Ordering::Relaxed);
            return SendStep { out, note_idr: false, rebuild };
        }
        let note_idr = is_keyframe(&t);
        self.held_bytes += tag_len(&t);
        self.held.push_back((now, t));
        self.drain_due_at(now, &mut out);
        self.keep_under_cap();
        self.counts.delay_bytes.store(self.held_bytes as u64, Ordering::Relaxed);
        SendStep { out, note_idr, rebuild }
    }

    fn tag_kind_and_track(tag: &Tag) -> (bool, u8) {
        match tag {
            Tag::Video { body, .. } => (true, ferrocast_golive::flv::video_extra_track(body).map_or(0, |(t, _)| t)),
            Tag::Audio { body, .. } => (false, oops::audio_track(body)),
        }
    }

    fn next_live_audio_after(&self, after_ms: u32) -> Vec<(u8, u32)> {
        let mut out: Vec<(u8, u32)> = Vec::new();
        for (_, tag) in &self.held {
            if let Tag::Audio { ms, body } = tag
                && !is_header(tag)
                && oops::ts_before(after_ms, *ms)
            {
                let tr = oops::audio_track(body);
                if let Some((_, best)) = out.iter_mut().find(|(t, _)| *t == tr) {
                    if oops::ts_before(*ms, *best) {
                        *best = *ms;
                    }
                } else {
                    out.push((tr, *ms));
                }
            }
        }
        out
    }

    /// The next video tag, the next audio tag, and the next audio time of each track.
    #[allow(clippy::type_complexity)]
    fn first_video_and_audio(
        &self,
    ) -> (Option<(usize, std::time::Instant, u32)>, Option<(usize, std::time::Instant, u32)>, Vec<(u8, u32)>) {
        const LOOK_AHEAD: Duration = Duration::from_secs(1);
        let mut first_video: Option<(usize, std::time::Instant, u32)> = None;
        let mut seen_video: Vec<u8> = Vec::new();
        let mut first_audio: Option<(usize, std::time::Instant, u32)> = None;
        let mut held_audio: Vec<(u8, u32)> = Vec::new();
        // The queue can hold minutes of tags and this runs for each one: it stops as soon as every
        // track has been seen, and never looks far past the oldest tag for one that went quiet.
        let audio_tracks = if self.oops.has_coded_audio() { self.oops.audio_track_count().max(1) } else { 0 };
        let video_tracks = self.oops.video_track_count();
        let mut oldest = None;
        for (i, (at, tag)) in self.held.iter().enumerate() {
            if is_header(tag) {
                continue;
            }
            let looked = at.saturating_duration_since(*oldest.get_or_insert(*at));
            if (seen_video.len() >= video_tracks && held_audio.len() >= audio_tracks) || looked > LOOK_AHEAD {
                break;
            }
            match tag {
                Tag::Video { .. } => {
                    let (_, track) = Self::tag_kind_and_track(tag);
                    if !seen_video.contains(&track) {
                        seen_video.push(track);
                        let ms = oops::tag_ms(tag);
                        if first_video.is_none_or(|(_, _, prev_ms)| oops::ts_before(ms, prev_ms)) {
                            first_video = Some((i, *at, ms));
                        }
                    }
                }
                Tag::Audio { body, .. } => {
                    let tr = oops::audio_track(body);
                    if !held_audio.iter().any(|(t, _)| *t == tr) {
                        let ms = oops::tag_ms(tag);
                        held_audio.push((tr, ms));
                        if first_audio.is_none_or(|(_, _, prev_ms)| oops::ts_before(ms, prev_ms)) {
                            first_audio = Some((i, *at, ms));
                        }
                    }
                }
            }
        }
        (first_video, first_audio, held_audio)
    }

    /// Returns `Ok(idx)` when `held[idx]` should pop next, or `Err(Some(wake))` / `Err(None)` to wait.
    fn next_non_cover_step(&self, now: std::time::Instant) -> Result<usize, Option<std::time::Instant>> {
        const MAX_AUDIO_SYNC_HOLD: Duration = Duration::from_millis(350);
        let (first_video, first_audio, held_audio) = self.first_video_and_audio();
        if first_video.is_none() && first_audio.is_none() {
            return Err(None);
        }
        if !self.oops.has_live_sent() {
            if let Some((vi, v_at, _)) = first_video {
                let v_due = v_at + self.delay;
                let sync_limit = v_due + MAX_AUDIO_SYNC_HOLD;
                if !self.oops.has_coded_audio() {
                    return if now >= v_due { Ok(vi) } else { Err(Some(v_due)) };
                }
                let ready_at =
                    first_audio.map_or(sync_limit, |(_, a_at, _)| v_due.max(a_at + self.delay).min(sync_limit));
                return if now >= ready_at { Ok(vi) } else { Err(Some(ready_at)) };
            }
            if let Some((ai, a_at, _)) = first_audio {
                let fallback = a_at + self.delay + MAX_AUDIO_SYNC_HOLD;
                return if now >= fallback { Ok(ai) } else { Err(Some(fallback)) };
            }
            return Err(None);
        }
        match (first_video, first_audio) {
            (Some((vi, v_at, v_ms)), Some((ai, a_at, a_ms))) => {
                if oops::ts_at_or_before(a_ms, v_ms) {
                    let a_due = a_at + self.delay;
                    let v_limit = v_at + self.delay + MAX_AUDIO_SYNC_HOLD;
                    if now >= a_due {
                        Ok(ai)
                    } else if now >= v_limit {
                        Ok(vi)
                    } else {
                        Err(Some(a_due.min(v_limit)))
                    }
                } else {
                    let v_due = v_at + self.delay;
                    let v_limit = v_due + MAX_AUDIO_SYNC_HOLD;
                    if self.oops.audio_caught_up_or_held(v_ms, &held_audio) {
                        if now >= v_due { Ok(vi) } else { Err(Some(v_due)) }
                    } else if now >= v_limit {
                        Ok(vi)
                    } else if now < v_due {
                        Err(Some(v_due))
                    } else {
                        Err(Some(v_limit))
                    }
                }
            }
            (Some((vi, v_at, v_ms)), None) => {
                let v_due = v_at + self.delay;
                let v_limit = v_due + MAX_AUDIO_SYNC_HOLD;
                if self.oops.audio_caught_up_or_held(v_ms, &held_audio) {
                    if now >= v_due { Ok(vi) } else { Err(Some(v_due)) }
                } else if now >= v_limit {
                    Ok(vi)
                } else if now < v_due {
                    Err(Some(v_due))
                } else {
                    Err(Some(v_limit))
                }
            }
            (None, Some((ai, a_at, _))) => {
                let a_due = a_at + self.delay;
                if now >= a_due { Ok(ai) } else { Err(Some(a_due)) }
            }
            (None, None) => Err(None),
        }
    }

    fn pop_with_matching_headers(&mut self, target_idx: usize, out: &mut Vec<Tag>) {
        let Some((_, target_tag)) = self.held.get(target_idx) else { return };
        let target_kt = Self::tag_kind_and_track(target_tag);
        let any_audio = self.oops.has_coded_audio();
        let mut i = 0;
        let mut target = target_idx;
        while i < target {
            let matches_hdr = self.held.get(i).is_some_and(|(_, tag)| {
                is_header(tag)
                    && (Self::tag_kind_and_track(tag) == target_kt || (!any_audio && matches!(tag, Tag::Audio { .. })))
            });
            if matches_hdr {
                if let Some((_, hdr)) = self.held.remove(i) {
                    self.held_bytes = self.held_bytes.saturating_sub(tag_len(&hdr));
                    if let Some(clean) = self.oops.filter_outgoing(hdr) {
                        out.push(clean);
                    }
                }
                target -= 1;
            } else {
                i += 1;
            }
        }
        if let Some((_, popped)) = self.held.remove(target) {
            self.held_bytes = self.held_bytes.saturating_sub(tag_len(&popped));
            if let Some(clean) = self.oops.filter_outgoing(popped) {
                out.push(clean);
            }
        }
    }

    fn drain_due_at(&mut self, now: std::time::Instant, out: &mut Vec<Tag>) {
        loop {
            let first_non_header =
                self.held.iter().find(|(_, tag)| !is_header(tag)).map(|(at, tag)| (*at, oops::tag_ms(tag)));
            if self.oops.is_covering() {
                match first_non_header {
                    Some((first_at, k_ms)) if now.saturating_duration_since(first_at) >= self.delay => {
                        let return_at = first_at + self.delay;
                        self.oops.pace_cover(return_at.min(now), Some(k_ms), out);
                        let next_live_audio = self.next_live_audio_after(k_ms);
                        self.oops.catchup_cover_before_return(k_ms, &next_live_audio, out);
                        self.oops.finish_cover(k_ms);
                    }
                    Some((_, k_ms)) => {
                        self.oops.pace_cover(now, Some(k_ms), out);
                        self.oops.set_non_cover_wake(None);
                        break;
                    }
                    None => {
                        self.oops.pace_cover(now, None, out);
                        self.oops.set_non_cover_wake(None);
                        break;
                    }
                }
            }
            match self.next_non_cover_step(now) {
                Ok(idx) => self.pop_with_matching_headers(idx, out),
                Err(wake) => {
                    self.oops.set_non_cover_wake(wake);
                    break;
                }
            }
        }
    }

    fn next_drain_wakeup(&self) -> Option<std::time::Instant> {
        if self.oops.is_covering() {
            let (first_at, k_ms) =
                self.held.iter().find(|(_, t)| !is_header(t)).map(|(at, t)| (*at, oops::tag_ms(t)))?;
            let held_due = first_at + self.delay;
            if let Some(cover_due) = self.oops.next_cover_due(Some(k_ms)) {
                return Some(cover_due.min(held_due));
            }
            return Some(held_due);
        }
        self.oops.non_cover_wake()
    }

    fn drain_step(&mut self, now: std::time::Instant) -> (Vec<Tag>, u64) {
        let before = self.held_bytes;
        let mut out = Vec::new();
        self.drain_due_at(now, &mut out);
        let popped_bytes = before.saturating_sub(self.held_bytes) as u64;
        (out, popped_bytes)
    }

    fn keep_under_cap(&mut self) {
        while self.held_bytes > self.cap {
            let mut headers = Vec::new();
            let mut dropped = false;
            while self.held.front().is_some_and(|(_, t)| !(dropped && is_keyframe(t))) {
                let Some((at, t)) = self.held.pop_front() else { break };
                if is_header(&t) {
                    headers.push((at, t));
                } else {
                    self.held_bytes -= tag_len(&t);
                    dropped = true;
                }
            }
            for h in headers.into_iter().rev() {
                self.held.push_front(h);
            }
            if !dropped {
                break;
            }
            if !self.held.iter().any(|(_, t)| is_keyframe(t)) {
                self.oops.mark_all_need_key();
            }
            if !self.capped {
                self.capped = true;
                tracing::warn!(
                    cap_mb = self.cap / (1024 * 1024),
                    "the stream delay's memory is full: the oldest seconds are dropped"
                );
            }
        }
    }
}

fn spawn_cover_build(shared: Arc<Mutex<ArmedDelayed>>, cfg: CoverCfg, epoch: u64, cancel: Arc<AtomicBool>) {
    let weak = Arc::downgrade(&shared);
    let spawned = std::thread::Builder::new().name("ferrocast-oops-cover".into()).spawn(move || {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let built_kbps = cfg.video.bitrate_kbps;
        // Made here, not by the caller: that can be the encoder's own thread.
        let spec = oops::CoverSpec {
            video: cfg.video,
            audio: cfg.audio,
            extra_audio_tracks: cfg.extra_audio_tracks,
            video_tracks: cfg.video_tracks,
            rgba: oops::dark_rgba(cfg.video.width, cfg.video.height),
        };
        let res = oops::make_cover(&spec, &cancel);
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let Some(shared) = weak.upgrade() else { return };
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        if st.cover_gen != epoch || st.ended {
            return;
        }
        let again = match res {
            Ok(cover) => st.cover_made(cover, built_kbps),
            Err(why) => {
                tracing::warn!(error = %why, "Oops cover couldn't be made; Oops stays unavailable");
                st.oops.set_cover_error(why);
                None
            }
        };
        drop(st);
        if let Some((cfg, epoch, cancel)) = again {
            spawn_cover_build(shared, cfg, epoch, cancel);
        }
    });
    if let Err(e) = spawned {
        let reason = format!("Oops cover thread couldn't start ({e})");
        tracing::warn!(error = %e, "Oops cover thread couldn't start; Oops stays unavailable");
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        if st.cover_gen == epoch && !st.ended {
            st.oops.set_cover_error(reason);
        }
    }
}

fn pass(hub: &Hub, counts: &Counts, begin: &Begin, t: Tag) {
    begin.run(hub);
    match t {
        Tag::Video { ms, body } => {
            counts.bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
            hub.video(ms, body.into());
        }
        Tag::Audio { ms, body } => {
            counts.bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
            hub.audio(ms, body.into());
        }
    }
}

impl Drop for Delayed {
    fn drop(&mut self) {
        if let Some(armed) = self.armed.take() {
            drop_armed(armed);
            return;
        }
        if self.held.is_empty() || self.gate.is_cancelled() {
            self.held.clear();
            self.counts.delay_bytes.store(0, Ordering::Relaxed);
            return;
        }
        // The tail goes on at its own pace (each tag when it is `delay` old), on a thread of its
        // own; the stream's owner waits for it (`gate`) before it ends the hub.
        let (hub, counts, delay, gate) = (self.hub.clone(), self.counts.clone(), self.delay, self.gate.clone());
        let begin = self.begin.clone();
        let live_token = self.live_token.take();
        let held = std::mem::take(&mut self.held);
        *gate.ends_at.lock().unwrap_or_else(|p| p.into_inner()) = held.back().map(|(at, _)| *at + delay);
        gate.left_bytes.store(self.held_bytes as u64, Ordering::Relaxed);
        self.counts.delay_bytes.store(0, Ordering::Relaxed);
        gate.state.lock().unwrap_or_else(|p| p.into_inner()).running = true;
        {
            let mut drains = DRAINS.lock().unwrap_or_else(|p| p.into_inner());
            drains.retain(|w| w.strong_count() > 0);
            drains.push(Arc::downgrade(&gate));
        }
        let spawned = std::thread::Builder::new().name("ferrocast-delay-drain".into()).spawn({
            let gate = gate.clone();
            move || {
                for (at, t) in held {
                    if !gate.wait_until(at + delay) {
                        break;
                    }
                    let n = tag_len(&t) as u64;
                    pass(&hub, &counts, &begin, t);
                    // (This thread is the only writer.)
                    gate.left_bytes.store(gate.left_bytes.load(Ordering::Relaxed).saturating_sub(n), Ordering::Relaxed);
                }
                drop(live_token);
                gate.finish();
            }
        });
        if spawned.is_err() {
            gate.finish();
        }
    }
}

fn drop_armed(armed: Arc<Mutex<ArmedDelayed>>) {
    let (hub, counts, begin, gate) = {
        let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
        if st.ended {
            return;
        }
        let has_coded = st.held.iter().any(|(_, t)| !is_header(t));
        if !has_coded || st.gate.is_cancelled() {
            st.held.clear();
            st.held_bytes = 0;
            st.ended = true;
            st.cover_cancel.store(true, Ordering::Release);
            st.counts.delay_bytes.store(0, Ordering::Relaxed);
            return;
        }
        st.draining = true;
        let last_at = st.held.iter().rev().find(|(_, t)| !is_header(t)).map(|(at, _)| *at);
        *st.gate.ends_at.lock().unwrap_or_else(|p| p.into_inner()) = last_at.map(|at| at + st.delay);
        st.gate.left_bytes.store(st.held_bytes as u64, Ordering::Relaxed);
        st.counts.delay_bytes.store(0, Ordering::Relaxed);
        st.gate.state.lock().unwrap_or_else(|p| p.into_inner()).running = true;
        (st.hub.clone(), st.counts.clone(), st.begin.clone(), st.gate.clone())
    };
    {
        let mut drains = DRAINS.lock().unwrap_or_else(|p| p.into_inner());
        drains.retain(|w| w.strong_count() > 0);
        drains.push(Arc::downgrade(&gate));
    }
    let spawned = std::thread::Builder::new().name("ferrocast-delay-drain".into()).spawn({
        let armed = armed.clone();
        let gate = gate.clone();
        move || {
            loop {
                let wake = {
                    let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                    if st.ended || st.gate.is_cancelled() {
                        st.held.clear();
                        st.held_bytes = 0;
                        st.ended = true;
                        st.cover_cancel.store(true, Ordering::Release);
                        break;
                    }
                    let Some(at) = st.next_drain_wakeup() else {
                        st.held.clear();
                        st.held_bytes = 0;
                        st.ended = true;
                        st.cover_cancel.store(true, Ordering::Release);
                        break;
                    };
                    at
                };
                if !gate.wait_until(wake) {
                    let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                    st.held.clear();
                    st.held_bytes = 0;
                    st.ended = true;
                    st.cover_cancel.store(true, Ordering::Release);
                    break;
                }
                let (out, popped_bytes) = {
                    let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                    if st.ended || st.gate.is_cancelled() {
                        st.held.clear();
                        st.held_bytes = 0;
                        st.ended = true;
                        st.cover_cancel.store(true, Ordering::Release);
                        break;
                    }
                    st.drain_step(std::time::Instant::now())
                };
                for tag in out {
                    pass(&hub, &counts, &begin, tag);
                }
                if popped_bytes > 0 {
                    gate.left_bytes
                        .store(gate.left_bytes.load(Ordering::Relaxed).saturating_sub(popped_bytes), Ordering::Relaxed);
                }
            }
            gate.finish();
        }
    });
    if spawned.is_err() {
        let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
        st.held.clear();
        st.held_bytes = 0;
        st.ended = true;
        st.cover_cancel.store(true, Ordering::Release);
        gate.left_bytes.store(0, Ordering::Relaxed);
        gate.finish();
    }
}

/// The collection as the engine draws it: in Studio Mode, the copy of the scene on air (and
/// the one before it, while a transition plays) as hidden scenes of their own, one of them on
/// air; else as it is.
pub(crate) fn engine_doc(doc: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    use serde_json::{Value, json};
    let f = &doc["ferrocast"];
    if !f["studio_mode"].is_string() {
        return std::borrow::Cow::Borrowed(doc);
    }
    let copies: Vec<&Value> = ["program_copy", "program_prev"]
        .iter()
        .map(|k| &f[*k])
        .filter(|c| {
            c["private"].as_str().is_some_and(|p| crate::stage::PROGRAM_COPY.contains(&p)) && c["items"].is_array()
        })
        .collect();
    let Some(on) = f["program_on_air"].as_str().filter(|p| copies.iter().any(|c| c["private"] == *p)) else {
        return std::borrow::Cow::Borrowed(doc);
    };
    let mut d = doc.clone();
    if let Some(list) = d["sources"].as_array_mut() {
        for c in &copies {
            list.push(json!({ "id": "scene", "versioned_id": "scene", "name": c["private"], "settings": { "items": c["items"] } }));
        }
    }
    d["current_program_scene"] = json!(on);
    std::borrow::Cow::Owned(d)
}

/// A collection without which scene is on air (what a reopen depends on).
fn without_on_air(doc: &serde_json::Value) -> serde_json::Value {
    let mut d = doc.clone();
    if let Some(m) = d.as_object_mut() {
        m.remove("current_scene");
        m.remove("current_program_scene");
    }
    // Studio Mode's preview scene doesn't change what's drawn either.
    if let Some(f) = d.get_mut("ferrocast").and_then(serde_json::Value::as_object_mut) {
        f.remove("studio_mode");
    }
    d
}

/// The engine's transition for one of OBS's ids with its settings (OBS's keys). A wipe whose
/// picture can't be read, and anything else, fades.
pub(crate) fn transition_of(id: &str, ms: u64, s: &serde_json::Value) -> (TransitionKind, u64) {
    use ferrocore::Direction;
    let direction = || match s.get("direction").and_then(serde_json::Value::as_str) {
        Some("right") => Direction::Right,
        Some("up") => Direction::Up,
        Some("down") => Direction::Down,
        _ => Direction::Left,
    };
    let kind = match id {
        "cut_transition" => return (TransitionKind::Cut, 0),
        "ferrocast_move" | "move_transition" => TransitionKind::Move,
        "slide_transition" => TransitionKind::Slide(direction()),
        "swipe_transition" => TransitionKind::Swipe {
            direction: direction(),
            swipe_in: s.get("swipe_in").and_then(serde_json::Value::as_bool).unwrap_or(false),
        },
        "fade_to_color_transition" => {
            // OBS's colour is 0xAABBGGRR; the switch point a percentage.
            let c = s.get("color").and_then(serde_json::Value::as_u64).unwrap_or(0xFF00_0000) as u32;
            TransitionKind::FadeToColor {
                rgb: [(c & 0xFF) as u8, (c >> 8 & 0xFF) as u8, (c >> 16 & 0xFF) as u8],
                switch_point: s
                    .get("switch_point")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(50.0)
                    .clamp(0.0, 100.0) as f32
                    / 100.0,
            }
        }
        "wipe_transition" => {
            let path = s.get("luma_image").and_then(serde_json::Value::as_str).unwrap_or("");
            match ferrocore::source::image::ImageSource::open(std::path::Path::new(path)) {
                Ok(img) => TransitionKind::LumaWipe {
                    luma: img.frame_at(std::time::Duration::ZERO).clone(),
                    invert: s.get("luma_invert").and_then(serde_json::Value::as_bool).unwrap_or(false),
                    softness: s.get("luma_softness").and_then(serde_json::Value::as_f64).unwrap_or(0.03) as f32,
                },
                Err(_) => TransitionKind::Fade,
            }
        }
        _ => TransitionKind::Fade,
    };
    (kind, ms)
}

impl OwnStream {
    /// A stream or recording drawn by our engine from the collection `doc` (as
    /// `Collection::save` gives it), as `how` says.
    pub(crate) fn drawn(shared: Arc<Shared>, doc: &serde_json::Value, how: Drawing<'_>) -> Result<Self, StudioError> {
        let Drawing {
            send_to,
            hub: injected_hub,
            fps: target_fps,
            record,
            encode: e,
            tracks,
            delay_s,
            oops,
            vertical,
            replay,
            solo,
            video_tracks,
        } = how;
        let streaming = send_to.is_some() || injected_hub.is_some();
        let fail = |e: String| StudioError::Failed(format!("Ferrocast's own engine couldn't start: {e}"));
        if oops && (!streaming || record.is_some() || replay.is_some()) {
            return Err(fail("Oops is only for live streams.".into()));
        }
        if oops && delay_s < 5 {
            return Err(fail("Oops needs a stream delay of at least 5 seconds.".into()));
        }
        let target = match &send_to {
            Some(d) => Some(Target::parse(d.server).map_err(|e| fail(e.to_string()))?),
            None => None,
        };
        let engine = &shared.engine;
        let config = engine.config();
        let every = target_fps.filter(|&f| streaming && f > 0 && f < config.fps).map_or(1, |f| (config.fps / f).max(1));
        let eff_fps = (config.fps / every).max(1);
        let video = video_config(e, config.width, config.height, eff_fps, config.ntsc);
        let mut video = if streaming { for_stream(video) } else { video };
        if oops {
            video.bframes = false;
        }
        let audio =
            AudioConfig { sample_rate: config.sample_rate, channels: 2, bitrate_kbps: e.audio_kbps.clamp(64, 320) };
        let counts = Arc::new(Counts { running: AtomicBool::new(true), ..Default::default() });
        let drain = Arc::new(DrainGate::default());
        let begin = Arc::new(Begin::default());
        // OBS's output resolution: the whole canvas, scaled (sides kept even for the encoder).
        let filter = ferrocore::Filter::downscale_named(&e.scale_filter).unwrap_or(ferrocore::Filter::Bicubic);
        let mut out = match (vertical, e.scale) {
            // The vertical picture: its own size and scene on air, optionally downscaled for an encode group.
            (true, Some((w, h))) if (w.max(2) & !1, h.max(2) & !1) != VERTICAL_SIZE => {
                let sw = w.max(2) & !1;
                let sh = h.max(2) & !1;
                AvCanvas {
                    width: sw,
                    height: sh,
                    scene: vertical_on_air(doc),
                    scaled_from: Some((VERTICAL_SIZE.0, VERTICAL_SIZE.1, filter)),
                    is_vertical: true,
                    ..AvCanvas::main(config)
                }
            }
            (true, _) => AvCanvas {
                width: VERTICAL_SIZE.0,
                height: VERTICAL_SIZE.1,
                scene: vertical_on_air(doc),
                is_vertical: true,
                ..AvCanvas::main(config)
            },
            (false, Some((w, h))) => AvCanvas::scaled_with(config, w.max(2) & !1, h.max(2) & !1, filter),
            (false, None) => AvCanvas::main(config),
        };
        out.every = every;
        if let Some(name) = solo {
            let (scene, w, h) = show_alone(engine, name, (config.width, config.height))?;
            // The encoders' NV12 wants even sides: an odd last row or column is left out,
            // the picture never scaled for it.
            (out.scene, out.width, out.height, out.scaled_from) = (Some(scene), w.max(2) & !1, h.max(2) & !1, None);
            shared.keep_alone(name);
        }
        // OBS's tracks (1 to 6): the first is the file's first sound track, the rest follow.
        let mut picked = tracks.iter().filter(|t| (1..=6).contains(*t)).map(|t| usize::from(*t) - 1);
        if let Some(first) = picked.next() {
            out.track = first;
            out.more_tracks = picked.collect();
        }
        // The vertical picture sends the vertical canvas's own mix (its scene's sounds and the
        // global ones, at the vertical faders) where it would send track 1; a track the owner
        // picked other than 1 is still that track.
        if vertical && out.track == 0 {
            out.track = ferrocore::mix::VERTICAL_BUS;
        }
        // The names the streamer gave the tracks go into a recording's file.
        if record.is_some() {
            let carried: Vec<u8> = tracks.iter().copied().filter(|t| (1..=6).contains(t)).collect();
            out.track_names = names_for(&carried);
        }
        if streaming && !vertical && solo.is_none() {
            out.video_tracks = video_tracks.to_vec();
        }
        let (fps_num, fps_den) = config.frame_rate();
        let mut cover_video = video;
        cover_video.width = out.width;
        cover_video.height = out.height;
        cover_video.fps_num = (fps_num / out.every.max(1)).max(1);
        cover_video.fps_den = fps_den;
        let cover_cfg = CoverCfg {
            video: cover_video,
            audio,
            extra_audio_tracks: out.more_tracks.len(),
            video_tracks: out.video_tracks.clone(),
        };
        let is_injected = injected_hub.is_some();
        let (hub, runtime, health, stop_push) = match injected_hub {
            Some(h) => (h, None, None, None),
            None => {
                let h = Hub::new();
                let (rt, hp, sp) = sender(send_to, target, &h).map_err(fail)?;
                (h, rt, hp, sp)
            }
        };
        // A delayed stream is live on its hub only once its first packet is let go.
        struct HubGuard(Option<Arc<Hub>>);
        impl Drop for HubGuard {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    h.end();
                }
            }
        }
        let deferred = streaming && delay_s > 0;
        let mut hub_guard = if streaming && !deferred {
            hub.start();
            HubGuard(Some(hub.clone()))
        } else {
            HubGuard(None)
        };
        let mut armed_init = None;
        let mut unarmed_tok = None;
        let kind = match (record, replay) {
            (_, Some((seconds, mb))) => OutputKind::Replay { seconds, mb },
            (Some(p), None) => OutputKind::Record(p.to_path_buf()),
            (None, None) if oops => {
                let (mut delayed, armed) = Delayed::new_armed(
                    hub.clone(),
                    counts.clone(),
                    Duration::from_secs(u64::from(delay_s)),
                    drain.clone(),
                    begin.clone(),
                    ArmedInit {
                        gop: Duration::from_secs(u64::from(cover_video.gop_secs())),
                        cover_building: true,
                        cover_cfg: Some(cover_cfg.clone()),
                    },
                );
                armed_init = Some((armed, cover_cfg));
                OutputKind::Stream(Box::new(move |t: Tag| delayed.send(t)))
            }
            (None, None) => {
                let mut delayed = Delayed::new(
                    hub.clone(),
                    counts.clone(),
                    Duration::from_secs(u64::from(delay_s)),
                    drain.clone(),
                    begin.clone(),
                );
                if streaming {
                    let tok = Arc::new(());
                    delayed.live_token = Some(tok.clone());
                    unarmed_tok = Some(tok);
                }
                OutputKind::Stream(Box::new(move |t: Tag| delayed.send(t)))
            }
        };
        if streaming {
            let meta = metadata_of(&video, &audio, out.width, out.height, fps_f32(eff_fps, config.ntsc));
            if deferred {
                begin.set(move |hub| {
                    hub.start();
                    hub.metadata(meta);
                });
            } else {
                hub.metadata(meta);
            }
        }
        let replaces_tail = !is_injected && record.is_none() && replay.is_none();
        let output = match engine.start_output_with(kind, out, video, audio) {
            Ok(id) => id,
            Err(e) => {
                if let Some(name) = solo {
                    shared.release_alone(name);
                }
                return Err(fail(e.to_string()));
            }
        };
        // A new stream ends the tail of the last one, once it has started: one that fails to
        // start (here or before) leaves the last stream's last seconds going (CodeRabbit).
        if replaces_tail {
            discard_delay();
        }
        if vertical {
            shared.seen().vertical.push(output);
        }
        let oops_ctrl = if let Some((armed, cfg)) = armed_init {
            register_armed(&armed);
            let cancel = armed.lock().unwrap_or_else(|p| p.into_inner()).cover_cancel.clone();
            spawn_cover_build(armed.clone(), cfg, 0, cancel);
            Some(armed)
        } else {
            if let Some(tok) = unarmed_tok {
                register_unarmed(&tok);
            }
            None
        };
        let begun = engine.stats();
        let from = (begun.frames, begun.skipped);
        hub_guard.0 = None;
        tracing::info!(codec = ?video.codec, kbps = video.bitrate_kbps, recording = record.is_some(), "Ferrocast's own engine draws");
        Ok(Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            counts,
            health,
            stop_push,
            runtime,
            drawn: Some(Drawn {
                lease: Arc::new(Lease { shared: shared.clone(), output }),
                role: match (streaming, record.is_some()) {
                    _ if replay.is_some() || vertical || solo.is_some() => Role::Alone,
                    (true, _) => Role::Stream,
                    (false, true) => Role::Record,
                    _ => Role::Alone,
                },
                shared,
                output,
                plan: None,
                solo: solo.map(String::from),
                from,
                video: Mutex::new(cover_video),
                audio,
                oops,
            }),
            hub: Some(hub),
            drain,
            begin,
            oops_ctrl,
            directs: Default::default(),
            watch: false,
        })
    }

    /// Starts the Producer Seat watch output of the main program into `hub`: H.264 Baseline,
    /// no B-frames, `<= 960x540`, `<= 30 fps`, 800 kbps CBR, zero delay, never Oops, never
    /// registered for Oops, and excluded from global stats/drops.
    pub(crate) fn watch(shared: Arc<Shared>, hub: Arc<Hub>) -> Result<Self, StudioError> {
        let fail = |e: String| StudioError::Failed(format!("Producer watch output couldn't start: {e}"));
        let config = shared.engine.config();
        let (w, h) = watch_size(config.width, config.height);
        let every = watch_fps_divisor(config.fps);
        let eff_fps = (config.fps / every).max(1);
        let scaled_from = ((w, h) != (config.width, config.height)).then_some((
            config.width,
            config.height,
            ferrocore::Filter::Bicubic,
        ));
        let out = AvCanvas { width: w, height: h, every, scaled_from, ..AvCanvas::main(config) };
        let mut video = VideoConfig {
            codec: VideoCodec::H264,
            input: PixelFormat::Nv12,
            width: w,
            height: h,
            fps_num: if config.ntsc { eff_fps * 1000 } else { eff_fps },
            fps_den: if config.ntsc { 1001 } else { 1 },
            bitrate_kbps: WATCH_START_KBPS,
            rate: RateControl::Cbr,
            keyframe_secs: 2,
            software: watch_use_software(),
            profile: ferrocore::video::H264Profile::Baseline,
            bframes: false,
            preset: ferrocore::video::x264_index(&ferrocore::video::X264_PRESETS, "ultrafast"),
            tune: ferrocore::video::x264_index(&ferrocore::video::X264_TUNES, "zerolatency"),
        };
        let audio = AudioConfig { sample_rate: config.sample_rate, channels: 2, bitrate_kbps: 128 };
        let counts = Arc::new(Counts { running: AtomicBool::new(true), ..Default::default() });
        let drain = Arc::new(DrainGate::default());
        let begin = Arc::new(Begin::default());

        struct HubGuard(Option<Arc<Hub>>);
        impl Drop for HubGuard {
            fn drop(&mut self) {
                if let Some(h) = self.0.take() {
                    h.end();
                }
            }
        }
        hub.start();
        hub.metadata(metadata_of(&video, &audio, w, h, fps_f32(eff_fps, config.ntsc)));
        let mut hub_guard = HubGuard(Some(hub.clone()));

        let make_sink = || {
            let h = hub.clone();
            let c = counts.clone();
            let b = begin.clone();
            Box::new(move |t: Tag| pass(&h, &c, &b, t))
        };
        let output = match shared.engine.start_watch_output(out.clone(), video, audio, make_sink()) {
            Ok(id) => id,
            Err(first_err) if !video.software => {
                tracing::warn!(error = %first_err, "hardware watch encoder unavailable; falling back to x264 ultrafast/zerolatency");
                video.software = true;
                shared.engine.start_watch_output(out, video, audio, make_sink()).map_err(|e| fail(e.to_string()))?
            }
            Err(e) => return Err(fail(e.to_string())),
        };
        let begun = shared.engine.stats();
        hub_guard.0 = None;
        tracing::info!(
            width = w,
            height = h,
            fps = eff_fps,
            kbps = video.bitrate_kbps,
            software = video.software,
            "Producer watch output started"
        );
        Ok(Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            counts,
            health: None,
            stop_push: None,
            runtime: None,
            drawn: Some(Drawn {
                lease: Arc::new(Lease { shared: shared.clone(), output }),
                role: Role::Alone,
                shared,
                output,
                plan: None,
                solo: None,
                from: (begun.frames, begun.skipped),
                video: Mutex::new(video),
                audio,
                oops: false,
            }),
            hub: Some(hub),
            drain,
            begin,
            oops_ctrl: None,
            directs: Default::default(),
            watch: true,
        })
    }

    /// A recording "Same as stream" joining this running stream's encode, into `path` (one
    /// encode for both: the Mac's one video encoder can't do two at 4K60). Its stats count from
    /// now; when either ends the other goes on.
    /// A stream and a recording are on this output together (Same as stream): one encode, so one
    /// picture for both.
    pub(crate) fn shares_encoder(&self) -> bool {
        self.drawn.as_ref().is_some_and(|d| Arc::strong_count(&d.lease) > 1)
    }

    /// Whether this output runs on engine `e` (each collection has its own).
    pub(crate) fn runs_on(&self, e: &Arc<Shared>) -> bool {
        self.drawn.as_ref().is_some_and(|d| Arc::ptr_eq(&d.shared, e))
    }

    pub(crate) fn record_joining(&self, path: &std::path::Path, plan: &RecordPlan) -> Result<Self, StudioError> {
        let d = self.drawn.as_ref().filter(|d| d.role == Role::Stream).ok_or_else(|| {
            StudioError::Failed("Only a running stream's encoder can be shared with a recording.".into())
        })?;
        d.shared.engine.record_on(d.output, path).map_err(|e| StudioError::Failed(e.to_string()))?;
        let begun = d.shared.engine.stats();
        tracing::info!(file = %path.display(), "the recording shares the stream's encoder");
        Ok(Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            counts: Arc::new(Counts { running: AtomicBool::new(true), ..Default::default() }),
            health: None,
            stop_push: None,
            runtime: None,
            drawn: Some(Drawn {
                shared: d.shared.clone(),
                output: d.output,
                lease: d.lease.clone(),
                role: Role::Record,
                plan: Some((plan.clone(), std::time::Instant::now())),
                solo: None,
                from: (begun.frames, begun.skipped),
                video: Mutex::new(*d.video.lock().unwrap_or_else(|p| p.into_inner())),
                audio: d.audio,
                oops: false,
            }),
            hub: None,
            drain: Arc::new(DrainGate::default()),
            begin: Arc::new(Begin::default()),
            oops_ctrl: None,
            directs: Default::default(),
            watch: false,
        })
    }

    /// A stream joining this running recording's encode (a recording "Same as stream" that
    /// started first), sent as `drawn` sends one: from the encoder's next keyframe.
    pub(crate) fn stream_joining(
        &self,
        send_to: Send<'_>,
        e: &EncodeSettings,
        delay_s: u32,
        oops: bool,
    ) -> Result<Self, StudioError> {
        self.stream_joining_target(Some(send_to), None, e, delay_s, oops)
    }

    pub(crate) fn stream_joining_to_hub(
        &self,
        hub: Arc<Hub>,
        e: &EncodeSettings,
        delay_s: u32,
        oops: bool,
    ) -> Result<Self, StudioError> {
        self.stream_joining_target(None, Some(hub), e, delay_s, oops)
    }

    fn stream_joining_target(
        &self,
        send_to: Option<Send<'_>>,
        injected_hub: Option<Arc<Hub>>,
        e: &EncodeSettings,
        delay_s: u32,
        oops: bool,
    ) -> Result<Self, StudioError> {
        let d = self.drawn.as_ref().filter(|d| d.role == Role::Record).ok_or_else(|| {
            StudioError::Failed("Only a running recording's encoder can be shared with a stream.".into())
        })?;
        let fail = |e: String| StudioError::Failed(format!("Ferrocast's own engine couldn't start: {e}"));
        if oops && delay_s < 5 {
            return Err(fail("Oops needs a stream delay of at least 5 seconds.".into()));
        }
        let rec_video = *d.video.lock().unwrap_or_else(|p| p.into_inner());
        if oops && rec_video.bframes {
            return Err(fail("Oops needs frame reordering off, which this recording has on.".into()));
        }
        let target = match &send_to {
            Some(s) => Some(Target::parse(s.server).map_err(|err| fail(err.to_string()))?),
            None => None,
        };
        let config = d.shared.engine.config();
        let mut video = for_stream(video_config(e, config.width, config.height, config.fps, config.ntsc));
        if oops {
            video.bframes = false;
        }
        let audio =
            AudioConfig { sample_rate: config.sample_rate, channels: 2, bitrate_kbps: e.audio_kbps.clamp(64, 320) };
        let cover_video = VideoConfig { bitrate_kbps: e.video_kbps.max(100), ..rec_video };
        let cover_cfg =
            CoverCfg { video: cover_video, audio: d.audio, extra_audio_tracks: 0, video_tracks: Vec::new() };
        let is_injected = injected_hub.is_some();
        let (hub, runtime, health, stop_push) = match injected_hub {
            Some(h) => (h, None, None, None),
            None => {
                let h = Hub::new();
                let (rt, hp, sp) = sender(send_to, target, &h).map_err(fail)?;
                (h, rt, hp, sp)
            }
        };
        let drain = Arc::new(DrainGate::default());
        let counts = Arc::new(Counts { running: AtomicBool::new(true), ..Default::default() });
        let meta = metadata_of(&video, &audio, config.width, config.height, fps_f32(config.fps, config.ntsc));
        let begin = Arc::new(Begin::default());
        if delay_s > 0 {
            // Live on its hub once the first packet is let go (see `Begin`).
            begin.set(move |hub| {
                hub.start();
                hub.metadata(meta);
            });
        } else {
            hub.start();
            hub.metadata(meta);
        }
        let mut armed_init = None;
        let mut unarmed_tok = None;
        let sink: Box<dyn FnMut(Tag) + std::marker::Send> = if oops {
            let (mut out, armed) = Delayed::new_armed(
                hub.clone(),
                counts.clone(),
                Duration::from_secs(u64::from(delay_s)),
                drain.clone(),
                begin.clone(),
                ArmedInit {
                    gop: Duration::from_secs(u64::from(cover_video.gop_secs())),
                    cover_building: true,
                    cover_cfg: Some(cover_cfg.clone()),
                },
            );
            armed_init = Some((armed, cover_cfg));
            Box::new(move |t: Tag| out.send(t))
        } else {
            let mut out = Delayed::new(
                hub.clone(),
                counts.clone(),
                Duration::from_secs(u64::from(delay_s)),
                drain.clone(),
                begin.clone(),
            );
            let tok = Arc::new(());
            out.live_token = Some(tok.clone());
            unarmed_tok = Some(tok);
            Box::new(move |t: Tag| out.send(t))
        };
        if let Err(err) = d.shared.engine.stream_on(d.output, sink) {
            // The push started above ends with it (projects-60).
            if delay_s == 0 {
                hub.end();
            }
            return Err(fail(err.to_string()));
        }
        // The last stream's tail ends once this one has started (not when it fails to).
        if !is_injected {
            discard_delay();
        }
        let oops_ctrl = if let Some((armed, cfg)) = armed_init {
            register_armed(&armed);
            let cancel = armed.lock().unwrap_or_else(|p| p.into_inner()).cover_cancel.clone();
            spawn_cover_build(armed.clone(), cfg, 0, cancel);
            Some(armed)
        } else {
            if let Some(tok) = unarmed_tok {
                register_unarmed(&tok);
            }
            None
        };
        // The shared encode takes the stream's bitrate (what "Same as stream" means): the
        // recording's file follows it from here.
        if let Err(err) = d.shared.engine.set_output_kbps(d.output, e.video_kbps) {
            tracing::warn!(error = %err, kbps = e.video_kbps, "the shared encode kept the recording's bitrate");
        } else {
            d.video.lock().unwrap_or_else(|p| p.into_inner()).bitrate_kbps = e.video_kbps.max(100);
        }
        let begun = d.shared.engine.stats();
        tracing::info!("the stream shares the recording's encoder");
        Ok(Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            counts,
            health,
            stop_push,
            runtime,
            drawn: Some(Drawn {
                shared: d.shared.clone(),
                output: d.output,
                lease: d.lease.clone(),
                role: Role::Stream,
                plan: None,
                solo: None,
                from: (begun.frames, begun.skipped),
                video: Mutex::new(cover_video),
                audio: d.audio,
                oops,
            }),
            hub: Some(hub),
            drain,
            begin,
            oops_ctrl,
            directs: Default::default(),
            watch: false,
        })
    }

    /// Optimize while live: the stream on air takes `e`'s encoder, bitrate and output size, at
    /// `fps` (the canvas's rate or a whole fraction of it), without stopping. The vertical
    /// picture's stream and a source shown alone keep theirs.
    pub(crate) fn reshape(&self, e: &EncodeSettings, fps: u32) -> Result<(), StudioError> {
        let fail = |m: &str| StudioError::Failed(m.to_string());
        let d = self.drawn.as_ref().ok_or_else(|| fail("This stream can't change while it's live."))?;
        if d.solo.is_some() || d.shared.seen().vertical.contains(&d.output) {
            return Err(fail("Only the main picture's stream changes while it's live."));
        }
        if Arc::strong_count(&d.lease) > 1 {
            return Err(fail(
                "The stream shares its encoder with the recording (Same as stream): it changes at the next start.",
            ));
        }
        let config = d.shared.engine.config();
        let fps = fps.clamp(1, config.fps);
        if !config.fps.is_multiple_of(fps) {
            return Err(fail("While live, the frame rate can only go to a whole part of the canvas's (60 → 30)."));
        }
        let (w, h) = e.scale.map_or((config.width, config.height), |(w, h)| (w.max(2) & !1, h.max(2) & !1));
        let mut video = for_stream(video_config(e, w, h, fps, config.ntsc));
        if d.oops {
            video.bframes = false;
        }
        d.shared
            .engine
            .reshape_output(d.output, w, h, config.fps / fps, video)
            .map_err(|e| StudioError::Failed(format!("The stream couldn't change while live: {e}")))?;
        let (fps_num, fps_den) = config.frame_rate();
        let mut cover_video = video;
        cover_video.width = w;
        cover_video.height = h;
        cover_video.fps_num = (fps_num / (config.fps / fps).max(1)).max(1);
        cover_video.fps_den = fps_den;
        *d.video.lock().unwrap_or_else(|p| p.into_inner()) = cover_video;
        if let Some(ctrl) = &self.oops_ctrl {
            let (cfg, epoch, cancel) = {
                let mut st = ctrl.lock().unwrap_or_else(|p| p.into_inner());
                st.cover_cancel.store(true, Ordering::Release);
                let cancel = Arc::new(AtomicBool::new(false));
                st.cover_cancel = cancel.clone();
                st.cover_gen = st.cover_gen.wrapping_add(1);
                let extra_audio_tracks = st.cover_cfg.as_ref().map_or(0, |c| c.extra_audio_tracks);
                let video_tracks = st.cover_cfg.as_ref().map_or_else(Vec::new, |c| c.video_tracks.clone());
                let cfg = CoverCfg { video: cover_video, audio: d.audio, extra_audio_tracks, video_tracks };
                st.cover_cfg = Some(cfg.clone());
                st.oops.begin_cover_build(Duration::from_secs(u64::from(cover_video.gop_secs())));
                (cfg, st.cover_gen, cancel)
            };
            spawn_cover_build(ctrl.clone(), cfg, epoch, cancel);
        }
        // A platform that reconnects from now on is told the new picture, not the old one.
        if let Some(hub) = &self.hub {
            let (rate, kbps, codec) = (fps_f32(fps, config.ntsc), video.bitrate_kbps, video.codec);
            self.begin.change(hub, move |m| {
                m.video_width = Some(w);
                m.video_height = Some(h);
                m.video_frame_rate = Some(rate);
                m.video_bitrate_kbps = Some(kbps);
                m.video_codec_id = Some(if codec == VideoCodec::Hevc { 12 } else { 7 });
            });
        }
        Ok(())
    }

    /// Requests a keyframe on the next encoded frame when supported by the encoder.
    pub(crate) fn request_keyframe(&self) {
        if let Some(d) = &self.drawn
            && let Err(e) = d.shared.engine.request_output_keyframe(d.output)
        {
            tracing::warn!("Producer watch keyframe request failed: {e}");
        }
    }

    /// Current video target bitrate in kbps while running.
    pub(crate) fn video_kbps(&self) -> Option<u32> {
        self.drawn.as_ref().map(|d| d.video.lock().unwrap_or_else(|p| p.into_inner()).bitrate_kbps)
    }

    #[cfg(test)]
    pub(crate) fn drain_handle_for_test(&self) -> Arc<DrainGate> {
        self.drain.clone()
    }

    /// A new video bitrate while live (the stream doctor's lighter one, a manual change).
    pub(crate) fn set_video_kbps(&self, kbps: u32) {
        let kbps = if self.watch { kbps.clamp(WATCH_MIN_KBPS, WATCH_MAX_KBPS) } else { kbps };
        match &self.drawn {
            Some(d) => {
                // The cover's settings change first: a header the new bitrate brings can start a
                // new cover before the engine's call is back.
                let cover_kbps = |kbps: u32| {
                    let ctrl = self.oops_ctrl.as_ref()?;
                    let mut st = ctrl.lock().unwrap_or_else(|p| p.into_inner());
                    Some(std::mem::replace(&mut st.cover_cfg.as_mut()?.video.bitrate_kbps, kbps))
                };
                let before = cover_kbps(kbps.max(100));
                if let Err(e) = d.shared.engine.set_output_kbps(d.output, kbps) {
                    tracing::warn!("Ferrocast's own engine kept its bitrate: {e}");
                    if let Some(before) = before {
                        cover_kbps(before);
                    }
                } else {
                    d.video.lock().unwrap_or_else(|p| p.into_inner()).bitrate_kbps = kbps.max(100);
                }
            }
            None => self.counts.new_kbps.store(kbps, Ordering::Release),
        }
    }

    /// Aborts any buffered stream-delay tail immediately rather than draining on drop.
    pub(crate) fn abort_without_drain(&self) {
        self.drain.cancel();
    }

    /// Keeps a recording's plan: what the next file is called, and when it splits on its own.
    pub(crate) fn set_plan(&mut self, plan: &RecordPlan) {
        if let Some(d) = self.drawn.as_mut() {
            d.plan = Some((plan.clone(), std::time::Instant::now()));
        }
    }

    pub(crate) fn plan(&self) -> Option<&RecordPlan> {
        self.drawn.as_ref().and_then(|d| d.plan.as_ref()).map(|(p, _)| p)
    }

    /// Saves what a replay buffer holds to `path`, written on a thread of its own; `last`
    /// is set to the file once it's there (or `failed` to why not).
    pub(crate) fn save_replay(&self, path: &std::path::Path, done: Arc<Mutex<ReplaySaved>>) -> Result<(), StudioError> {
        let d = self.drawn.as_ref().ok_or_else(|| StudioError::Failed("The replay buffer couldn't save.".into()))?;
        let clip = d.shared.engine.replay_clip(d.output).map_err(|e| StudioError::Failed(e.to_string()))?;
        let path = path.to_path_buf();
        std::thread::Builder::new()
            .name("ferrocast-replay-save".into())
            .spawn(move || {
                let result = clip.write(&path);
                let mut d = done.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(()) => {
                        tracing::info!(file = %path.display(), "a replay was saved");
                        d.last = Some(path);
                    }
                    Err(e) => d.failed = Some(e.to_string()),
                }
            })
            .map_err(|e| StudioError::Failed(format!("The replay couldn't be saved: {e}")))?;
        Ok(())
    }

    /// Pauses or resumes the recording (no gap in the file).
    pub(crate) fn pause(&self, on: bool) -> Result<(), StudioError> {
        let d = self.drawn.as_ref().ok_or_else(|| StudioError::Failed("This recording can't pause.".into()))?;
        // Sharing the stream's encode (Same as stream), only the file pauses: the stream goes
        // on (the engine picks; CodeRabbit, 19 Nov: pause was refused once both had started).
        d.shared.engine.pause_recording(d.output, on).map_err(|e| StudioError::Failed(e.to_string()))
    }

    /// A chapter mark in the recording here (named, or "Chapter n").
    pub(crate) fn chapter(&self, name: &str) -> Result<(), StudioError> {
        let d = self.drawn.as_ref().ok_or_else(|| StudioError::Failed("Chapter marks go in a recording.".into()))?;
        d.shared
            .engine
            .chapter_output(d.output, name)
            .map_err(|e| StudioError::Failed(format!("The chapter mark couldn't be added: {e}.")))
    }

    /// Goes on in a new file at `path` from the next frame.
    pub(crate) fn split(&mut self, path: &std::path::Path) -> Result<(), StudioError> {
        let d = self.drawn.as_mut().ok_or_else(|| StudioError::Failed("This recording can't be split.".into()))?;
        d.shared.engine.split_output(d.output, path).map_err(|e| StudioError::Failed(e.to_string()))?;
        if let Some((_, since)) = d.plan.as_mut() {
            *since = std::time::Instant::now();
        }
        tracing::info!(file = %path.display(), "the recording goes on in a new file");
        Ok(())
    }

    /// Whether the plan says it's time for a new file (its minutes or megabytes are reached).
    pub(crate) fn split_due(&self) -> bool {
        let Some(d) = &self.drawn else { return false };
        let Some((plan, since)) = &d.plan else { return false };
        let Ok(state) = d.shared.engine.output_record_state(d.output) else { return false };
        // A recording that stopped has nothing to split (and no new file to try for, ten times a
        // second: M7-01).
        if state.splitting || state.failed.is_some() {
            return false;
        }
        // The video encoder was rebuilt with other parameter sets: a new file now (its frames wait).
        if state.split_wanted {
            return true;
        }
        let bytes = state.bytes;
        (plan.split_minutes > 0 && since.elapsed() >= Duration::from_secs(u64::from(plan.split_minutes) * 60))
            || (plan.split_mb > 0 && bytes >= u64::from(plan.split_mb) * 1024 * 1024)
    }

    /// What our engine couldn't bring over (empty when libobs draws).
    pub(crate) fn skipped(&self) -> Vec<String> {
        self.drawn.as_ref().map(|d| d.shared.skipped()).unwrap_or_default()
    }

    /// Why this recording stopped by itself (a full disk, a drive taken away), if it did. Only
    /// for a recording's own handle: the stream that shares its output goes on.
    pub(crate) fn record_problem(&self) -> Option<ferrocore::pipeline::RecordProblem> {
        let d = self.drawn.as_ref()?;
        d.plan.as_ref()?;
        d.shared.engine.output_record_state(d.output).ok()?.failed
    }

    pub(crate) fn stats(&self) -> StreamStats {
        let state = self.health.as_ref().map(|h| h.borrow().state.clone());
        // Dropped, as OBS means it: what the network side couldn't send. Frames drawn late are
        // the engine's own count (its `lagged`); counted here too, they read as "your upload
        // can't keep up" and auto quality lowered the bitrate for them (owner, 15 Nov).
        let sent_dropped = self.health.as_ref().map_or(0, |h| h.borrow().dropped);
        let (failed, attempts, reason, detail, refused) = match &state {
            Some(PushState::Failed { attempts, reason, detail, refused }) => {
                (true, *attempts, Some(reason.clone()), detail.clone(), *refused)
            }
            _ => (false, 0, None, None, false),
        };
        let stopped_or_failed = matches!(state, Some(PushState::Failed { .. } | PushState::Stopped));
        if let Some(d) = &self.drawn {
            let s = d.shared.engine.stats();
            return StreamStats {
                active: d.shared.engine.output_error(d.output).is_none()
                    && self.record_problem().is_none()
                    && !stopped_or_failed,
                reconnecting: matches!(state, Some(PushState::Reconnecting { .. } | PushState::Connecting)),
                bytes: self.counts.bytes.load(Ordering::Relaxed),
                frames: s.frames.saturating_sub(d.from.0).min(u64::from(u32::MAX)) as u32,
                dropped: sent_dropped.min(u64::from(u32::MAX)) as u32,
                link: None,
                reason,
                failed,
                attempts,
                detail,
                refused,
                delay_mb: self.counts.delay_bytes.load(Ordering::Relaxed) as f32 / 1e6,
                telemetry: None,
            };
        }
        StreamStats {
            active: self.counts.running.load(Ordering::Acquire) && !stopped_or_failed,
            reconnecting: matches!(state, Some(PushState::Reconnecting { .. } | PushState::Connecting)),
            bytes: self.counts.bytes.load(Ordering::Relaxed),
            frames: self.counts.frames.load(Ordering::Relaxed),
            dropped: 0,
            link: None,
            reason,
            failed,
            attempts,
            detail,
            refused,
            delay_mb: 0.0,
            telemetry: None,
        }
    }

    /// Sends the stream to an SRT, RIST or WHIP destination too (`id` replaces one before).
    /// The stream's hub (another stream's WebRTC simulcast layer), while it streams.
    pub(crate) fn hub(&self) -> Option<Arc<Hub>> {
        self.hub.clone()
    }

    /// `layer`: WebRTC only, a lower layer sent beside the stream (simulcast).
    pub(crate) fn add_direct(
        &mut self,
        id: &str,
        url: &str,
        key: &str,
        layer: Option<Arc<Hub>>,
    ) -> Result<(), StudioError> {
        use ferrocast_golive::direct::{Direct, Kind};
        let kind = Kind::of(url)
            .ok_or_else(|| StudioError::Failed("url: an srt://, rist:// or https:// (WHIP) address.".into()))?;
        if self.hub.is_none() {
            return Err(StudioError::Failed(
                "SRT, RIST and WebRTC go out with a stream: start streaming first.".into(),
            ));
        }
        self.remove_direct(id);
        if self.runtime.is_none() {
            self.runtime =
                Some(push::sender_runtime("ferrocast-direct").map_err(|e| StudioError::Failed(e.to_string()))?);
        }
        let (Some(rt), Some(hub)) = (self.runtime.as_ref(), self.hub.as_ref()) else { return Ok(()) };
        let d = Direct {
            id: id.to_string(),
            kind,
            url: url.trim().to_string(),
            key: key.to_string(),
            retry: Retry::default(),
            layer: layer.filter(|_| kind == Kind::Whip),
        };
        ferrocast_golive::direct::check(&d).map_err(|e| StudioError::Failed(e.to_string()))?;
        let (health_tx, health) = tokio::sync::watch::channel(Health {
            state: PushState::Waiting,
            kbps: 0,
            dropped: 0,
            sent: 0,
            link: None,
            via: None,
            since_ms: 0,
        });
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (telemetry_tx, telemetry) = tokio::sync::watch::channel(ferrocast_golive::PushTelemetry::default());
        rt.spawn(ferrocast_golive::direct::run_with_telemetry(d, hub.clone(), health_tx, stop_rx, Some(telemetry_tx)));
        self.directs.insert(id.to_string(), DirectRun { stop, health, telemetry });
        Ok(())
    }

    pub(crate) fn remove_direct(&mut self, id: &str) {
        if let Some(run) = self.directs.remove(id) {
            let _ = run.stop.send(true);
        }
    }

    /// A direct destination's stats: live, trying again, or failed, and what it lost.
    pub(crate) fn direct_stats(&self, id: &str) -> Option<StreamStats> {
        let run = self.directs.get(id)?;
        let h = run.health.borrow();
        let (failed, attempts, reason, detail, refused) = match &h.state {
            PushState::Reconnecting { reason, .. } => (false, 0, Some(reason.clone()), None, false),
            PushState::Failed { attempts, reason, detail, refused } => {
                (true, *attempts, Some(reason.clone()), detail.clone(), *refused)
            }
            _ => (false, 0, None, None, false),
        };
        Some(StreamStats {
            active: h.state == PushState::Live,
            reconnecting: matches!(h.state, PushState::Reconnecting { .. } | PushState::Connecting),
            bytes: h.sent,
            frames: 0,
            dropped: h.dropped.min(u64::from(u32::MAX)) as u32,
            link: h.link,
            reason,
            failed,
            attempts,
            detail,
            refused,
            delay_mb: 0.0,
            telemetry: Some(run.telemetry.borrow().clone()),
        })
    }

    pub(crate) fn record_stats(&self) -> RecordStats {
        let s = self.stats();
        let state = self.drawn.as_ref().and_then(|d| d.shared.engine.output_record_state(d.output).ok());
        let paused = state.as_ref().is_some_and(|r| r.paused);
        // A recording our engine writes counts its bytes in the file itself (nothing is sent):
        // the Stats panel's recording size and rate were always 0 before.
        let bytes = state.as_ref().map_or(s.bytes, |r| r.bytes.max(s.bytes));
        let auto_splits = state.as_ref().map_or(0, |r| r.auto_splits);
        let error = state.and_then(|r| r.failed).filter(|_| self.plan().is_some()).map(|p| p.reason);
        RecordStats { active: s.active, paused, bytes, frames: s.frames, error, auto_splits }
    }

    /// Which encoder our engine's output uses ("h264_nvenc"…), while it runs.
    pub(crate) fn encoder(&self) -> Option<String> {
        self.drawn.as_ref().and_then(|d| d.shared.engine.output_encoder(d.output))
    }

    /// Approximate per-frame encode time in milliseconds for this output's encoder, while it runs.
    pub(crate) fn encode_ms(&self) -> Option<f64> {
        self.drawn.as_ref().and_then(|d| d.shared.engine.output_encode_ms(d.output)).map(f64::from)
    }

    /// Engine-skipped frames observed since this output started.
    pub(crate) fn engine_skipped(&self) -> u64 {
        self.drawn.as_ref().map(|d| d.shared.engine.stats().skipped.saturating_sub(d.from.1)).unwrap_or(0)
    }

    pub(crate) fn last_error(&self) -> Option<String> {
        if let Some(e) = self.drawn.as_ref().and_then(|d| d.shared.engine.output_error(d.output)) {
            return Some(e);
        }
        if let Some(e) = self.counts.error.lock().ok().and_then(|e| e.clone()) {
            return Some(e);
        }
        // Only terminal failure surfaces as `error`; transient `Reconnecting` is already shown
        // via `reconnecting: true` and must not make vertical/light sync kill secondary streams.
        match self.health.as_ref().map(|h| h.borrow().state.clone()) {
            Some(PushState::Failed { reason, .. }) => Some(reason),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_failed(error: &str) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
            counts: Arc::new(Counts {
                running: AtomicBool::new(false),
                error: Mutex::new(Some(error.to_string())),
                ..Default::default()
            }),
            health: None,
            stop_push: None,
            runtime: None,
            drawn: None,
            hub: None,
            drain: Arc::new(DrainGate::default()),
            begin: Arc::new(Begin::default()),
            oops_ctrl: None,
            directs: std::collections::HashMap::new(),
            watch: false,
        }
    }
}

/// The stream's `onMetaData`, as OBS sends it before any packet: size, frame rate, codecs and
/// rates. Kick (Amazon IVS) hung up every few seconds on a stream without it (owner, 15 Nov),
/// where the same platform took OBS's stream through Go live.
fn metadata_of(
    video: &VideoConfig,
    audio: &AudioConfig,
    width: u32,
    height: u32,
    fps: f32,
) -> ferrocast_golive::hub::StreamMetadata {
    let mut m = ferrocast_golive::hub::StreamMetadata::new();
    m.video_width = Some(width);
    m.video_height = Some(height);
    // FLV's codec ids: 7 is H.264 (AVC); HEVC goes as 12, the id OBS and FFmpeg use.
    m.video_codec_id = Some(if video.codec == VideoCodec::Hevc { 12 } else { 7 });
    m.video_frame_rate = Some(fps);
    m.video_bitrate_kbps = Some(video.bitrate_kbps);
    // 10 is AAC.
    m.audio_codec_id = Some(10);
    m.audio_bitrate_kbps = Some(audio.bitrate_kbps);
    m.audio_sample_rate = Some(audio.sample_rate);
    m.audio_channels = Some(audio.channels);
    m.audio_is_stereo = Some(audio.channels >= 2);
    m.encoder = Some(format!("Ferrocast {}", env!("CARGO_PKG_VERSION")));
    m
}

/// The sender's runtime, its health and its stop switch (none when nothing is sent).
type Sender = (
    Option<tokio::runtime::Runtime>,
    Option<tokio::sync::watch::Receiver<Health>>,
    Option<tokio::sync::watch::Sender<bool>>,
);

fn sender(send_to: Option<Send<'_>>, target: Option<Target>, hub: &Arc<Hub>) -> Result<Sender, String> {
    let (Some(d), Some(target)) = (send_to, target) else { return Ok((None, None, None)) };
    let rt = push::sender_runtime("ferrocast-own-stream").map_err(|e| e.to_string())?;
    let retry = match d.reconnect {
        Some((retries, every)) => Retry {
            first: Duration::from_secs(u64::from(every.max(1))),
            max_attempts: retries.max(1),
            ..Retry::default()
        },
        // Reconnecting turned off: the first failure is final.
        None => Retry::never(),
    };
    // Every track goes on (Go live then gives Twitch's VOD track and Enhanced Broadcasting's
    // other qualities to Twitch only); a stream without one has none to send.
    let dest = Destination {
        id: "studio".into(),
        target,
        key: d.key.to_string(),
        retry,
        extra_audio: true,
        extra_video: true,
        backup: None,
    };
    let (health_tx, h) = tokio::sync::watch::channel(Health {
        state: PushState::Waiting,
        kbps: 0,
        dropped: 0,
        sent: 0,
        link: None,
        via: None,
        since_ms: 0,
    });
    let (sp, stop_rx) = tokio::sync::watch::channel(false);
    rt.spawn(push::run(dest, hub.clone(), health_tx, stop_rx));
    Ok((Some(rt), Some(h), Some(sp)))
}

impl Drop for OwnStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(ctrl) = self.oops_ctrl.take() {
            ctrl.lock().unwrap_or_else(|p| p.into_inner()).cover_cancel.store(true, Ordering::Release);
        }
        if let Some(d) = self.drawn.take() {
            // Shared: only this holder's part ends (the stream leaves, or the file is finished)
            // and the output goes on for the other; the last holder's lease stops it.
            if Arc::strong_count(&d.lease) > 1 {
                let left = match d.role {
                    Role::Stream => d.shared.engine.stream_off(d.output),
                    Role::Record => d.shared.engine.record_off(d.output),
                    Role::Alone => Ok(()),
                };
                if let Err(e) = left {
                    tracing::warn!(role = ?d.role, "a shared output's part didn't end cleanly: {e}");
                }
            }
            // A source no longer recorded alone needn't come back after a reopen; release after
            // `drop(d)` stops the output so the hidden scene is never removed while still rendered.
            let solo_release = d.solo.as_ref().map(|name| (d.shared.clone(), name.clone()));
            // The last holder's lease stops the output first, so its last tags reach the hub
            // before it ends.
            drop(d);
            if let Some((shared, name)) = solo_release {
                shared.release_alone(&name);
            }
            // The stream's delayed tail is still being sent: the hub ends, the sender stops, after
            // it, on a thread of its own so stopping doesn't wait out the delay.
            if self.drain.is_running() {
                let (gate, hub) = (self.drain.clone(), self.hub.take());
                let (stop_push, runtime) = (self.stop_push.take(), self.runtime.take());
                let finish = move || {
                    gate.wait_done();
                    if let Some(hub) = hub {
                        hub.end();
                    }
                    if let Some(sp) = stop_push {
                        std::thread::sleep(Duration::from_millis(300));
                        let _ = sp.send(true);
                    }
                    if let Some(rt) = runtime {
                        rt.shutdown_timeout(Duration::from_secs(5));
                    }
                };
                if let Err(e) = std::thread::Builder::new().name("ferrocast-delay-end".into()).spawn(finish) {
                    tracing::warn!(error = %e, "the delayed stream's end couldn't be waited for");
                }
                return;
            }
            if let Some(hub) = self.hub.take() {
                hub.end();
            }
        }
        // A moment for the last packets to leave, then the sender stops.
        if let Some(sp) = self.stop_push.take() {
            std::thread::sleep(Duration::from_millis(300));
            let _ = sp.send(true);
        }
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EncodeSettings;

    fn settings(id: &str) -> StreamSettings {
        StreamSettings {
            encode: EncodeSettings::with_encoder(id),
            reconnect: None,
            delay_s: 0,
            oops: false,
            vod_track: None,
            own_encoder: true,
            video_tracks: Vec::new(),
        }
    }

    /// The picked profile and keyframe interval reach the encoder config (the profile was
    /// dropped and 0 was forced to 2 everywhere).
    #[test]
    fn the_profile_and_keyframe_choices_reach_the_encoder_config() {
        let mut e = EncodeSettings::with_encoder("com.apple.videotoolbox.videoencoder.ave.avc");
        e.profile = "main".into();
        e.keyframe_s = 0;
        let v = video_config(&e, 1920, 1080, 60, false);
        assert_eq!(v.profile, ferrocore::video::H264Profile::Main);
        assert_eq!((v.keyframe_secs, v.gop_secs()), (0, 10), "a recording lets the encoder pick");
        assert_eq!(for_stream(v).keyframe_secs, 2, "a stream is held to 2 s");
        e.keyframe_s = 4;
        assert_eq!(for_stream(video_config(&e, 1920, 1080, 60, false)).keyframe_secs, 4);
    }

    /// A picked x264 preset and tune (the recording's "Your own" options) reach the encoder
    /// config; another encoder ignores them and an unknown name is dropped.
    #[test]
    fn a_picked_encoder_option_reaches_the_recording_encoder() {
        let mut e = EncodeSettings::with_encoder("obs_x264");
        e.extra.insert("preset".into(), "SLOW".into());
        e.extra.insert("tune".into(), "film".into());
        let v = video_config(&e, 1280, 720, 30, false);
        let at = |l: &[&str], n: &str| ferrocore::video::x264_index(l, n);
        assert_eq!(
            (v.preset, v.tune),
            (at(&ferrocore::video::X264_PRESETS, "slow"), at(&ferrocore::video::X264_TUNES, "film"))
        );
        assert!(v.preset.is_some() && v.tune.is_some());
        e.extra.insert("preset".into(), "ludicrous".into());
        assert_eq!(video_config(&e, 1280, 720, 30, false).preset, None);
        let mut vt = EncodeSettings::with_encoder("com.apple.videotoolbox.videoencoder.ave.avc");
        vt.extra.insert("preset".into(), "slow".into());
        assert_eq!(video_config(&vt, 1280, 720, 30, false).preset, None);
        assert_eq!(ferrocast_studio_options_len("obs_x264"), 2);
    }

    fn ferrocast_studio_options_len(id: &str) -> usize {
        crate::kinds::own_encoder_options(id).len()
    }

    #[test]
    fn the_stream_says_what_it_is_like_obs() {
        let e = EncodeSettings::with_encoder("com.apple.videotoolbox.videoencoder.ave.avc");
        let video = video_config(&e, 1920, 1080, 60, false);
        let audio = AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 160 };
        let m = metadata_of(&video, &audio, 1920, 1080, 60.0);
        assert_eq!((m.video_width, m.video_height, m.video_frame_rate), (Some(1920), Some(1080), Some(60.0)));
        assert_eq!((m.video_codec_id, m.audio_codec_id), (Some(7), Some(10)), "H.264 and AAC");
        assert_eq!((m.audio_sample_rate, m.audio_channels, m.audio_is_stereo), (Some(48_000), Some(2), Some(true)));
        assert_eq!(m.video_bitrate_kbps, Some(video.bitrate_kbps));
        assert!(m.encoder.unwrap().starts_with("Ferrocast "));
        let hevc = video_config(&EncodeSettings::with_encoder("hevc"), 1920, 1080, 60, false);
        assert_eq!(metadata_of(&hevc, &audio, 1920, 1080, 60.0).video_codec_id, Some(12));
    }

    #[test]
    fn transitions_map_and_scene_changes_dont_reopen() {
        assert_eq!(transition_of("cut_transition", 700, &serde_json::Value::Null), (TransitionKind::Cut, 0));
        assert_eq!(transition_of("fade_transition", 500, &serde_json::Value::Null), (TransitionKind::Fade, 500));
        assert_eq!(transition_of("ferrocast_move", 400, &serde_json::Value::Null), (TransitionKind::Move, 400));
        use ferrocore::Direction;
        let j = |v: serde_json::Value| v;
        assert_eq!(
            transition_of("slide_transition", 300, &j(serde_json::json!({ "direction": "up" }))).0,
            TransitionKind::Slide(Direction::Up)
        );
        assert_eq!(
            transition_of("swipe_transition", 300, &j(serde_json::json!({ "direction": "right", "swipe_in": true }))).0,
            TransitionKind::Swipe { direction: Direction::Right, swipe_in: true }
        );
        // OBS's 0xAABBGGRR: a red one, the switch at a quarter.
        assert_eq!(
            transition_of(
                "fade_to_color_transition",
                900,
                &j(serde_json::json!({ "color": 0xFF00_00FFu32, "switch_point": 25 }))
            )
            .0,
            TransitionKind::FadeToColor { rgb: [255, 0, 0], switch_point: 0.25 }
        );
        // A wipe whose picture isn't there fades.
        assert_eq!(
            transition_of("wipe_transition", 500, &j(serde_json::json!({ "luma_image": "/nope.png" }))).0,
            TransitionKind::Fade
        );
        // Only which scene is on air changed: not a reopen.
        let a = serde_json::json!({ "current_program_scene": "A", "current_scene": "A", "sources": [1] });
        let b = serde_json::json!({ "current_program_scene": "B", "current_scene": "B", "sources": [1] });
        assert_eq!(without_on_air(&a), without_on_air(&b));
    }

    fn delayed(delay_ms: u64) -> (Delayed, Arc<Counts>) {
        let counts = Arc::new(Counts::default());
        let out = Delayed::new(
            Hub::new(),
            counts.clone(),
            Duration::from_millis(delay_ms),
            Arc::new(DrainGate::default()),
            Arc::new(Begin::default()),
        );
        (out, counts)
    }

    fn video(ms: u32, key: bool, len: usize) -> Tag {
        let mut body = vec![0u8; len];
        body[0] = if key { 0x17 } else { 0x27 };
        body[1] = 1;
        Tag::Video { ms, body }
    }

    /// Each packet goes when it is the delay old, never sooner: while the stream runs, and after it
    /// ends (no burst of what was held). Checked as "not before" from when each was sent, so a
    /// slow computer (a CI runner oversleeping) can't fail it: one that slept past 300 ms let the
    /// first go before the end, as it should, and the old "nothing sent at the end" check failed.
    #[test]
    fn a_delayed_stream_holds_back_then_sends_the_rest_after_it_ends_at_its_own_pace() {
        let delay = Duration::from_millis(300);
        let (mut out, counts) = delayed(300);
        let gate = out.gate.clone();
        let sent = || counts.bytes.load(Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        out.send(video(0, true, 10));
        assert!(sent() == 0 || t0.elapsed() >= delay, "held back");
        std::thread::sleep(Duration::from_millis(100));
        let t1 = std::time::Instant::now();
        out.send(video(100, false, 5));
        std::thread::sleep(Duration::from_millis(100));
        let t2 = std::time::Instant::now();
        out.send(video(200, false, 7));
        // Ending: no burst. Each goes when it is 300 ms old, as it would have.
        drop(out);
        // (Unless this thread was held up past the last one's time: then it has gone.)
        assert!(gate.is_running() || t2.elapsed() >= delay, "the last is still held");
        // When each amount was first seen sent (stamped after it was read, so never before it went).
        let mut seen: Vec<(u64, std::time::Instant)> = Vec::new();
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while gate.is_running() && std::time::Instant::now() < end {
            let n = sent();
            if seen.last().is_none_or(|(m, _)| *m != n) {
                seen.push((n, std::time::Instant::now()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        gate.wait_done();
        seen.push((sent(), std::time::Instant::now()));
        // Every amount was seen at some point (the last one at least after the end), and never
        // sooner than the delay after its packet was sent.
        let not_before = |bytes: u64, at: std::time::Instant| {
            seen.iter().any(|(n, _)| *n >= bytes)
                && seen.iter().filter(|(n, _)| *n >= bytes).all(|(_, when)| *when >= at + delay)
        };
        assert!(not_before(10, t0), "the first not before it is 300 ms old: {seen:?}");
        assert!(not_before(15, t1), "the second not before it is: {seen:?}");
        assert!(not_before(22, t2), "the last not before it is: {seen:?}");
        assert!(t0.elapsed() >= delay + Duration::from_millis(200), "the end waited for the last");
        assert_eq!(sent(), 22, "all of it, after the delay");
    }

    /// A delayed stream is not live on its hub (so nothing connects to a platform, and nothing idles
    /// there) until its first packet is let go: it began live at once, the platforms' connections sat
    /// silent for the whole delay and servers hung up on them.
    #[test]
    fn a_delayed_stream_goes_live_on_its_hub_when_its_first_packet_is_let_go() {
        let (mut out, _) = delayed(300);
        let hub = out.hub.clone();
        out.begin.set(|hub| {
            hub.start();
            hub.metadata(ferrocast_golive::hub::StreamMetadata::new());
        });
        // A reshape while everything is held isn't lost when the hub starts.
        out.begin.change(&hub, |m| m.video_width = Some(1280));
        out.send(video(0, true, 10));
        assert!(!hub.live().borrow().on, "nothing is live while everything is held");
        std::thread::sleep(Duration::from_millis(350));
        out.send(video(350, false, 10));
        assert!(hub.live().borrow().on, "live when the first is let go");
        assert_eq!(hub.subscribe().headers.metadata.and_then(|m| m.video_width), Some(1280), "the reshape was kept");
        // Stopped while still holding: the tail goes out as a stream of its own, started by its first.
        let (mut out, _) = delayed(200);
        let (hub, gate) = (out.hub.clone(), out.gate.clone());
        out.begin.set(|hub| hub.start());
        out.send(video(0, true, 10));
        drop(out);
        assert!(!hub.live().borrow().on);
        gate.wait_done();
        assert!(hub.live().borrow().on, "the tail started it");
    }

    /// A reshape made while the hub is being started (its start taken, its metadata not set yet)
    /// waits for it and lands after it: it went to the hub directly and the start's own metadata
    /// then overwrote it (or, made before metadata existed, was lost).
    #[test]
    fn a_reshape_while_the_hub_starts_lands_after_it() {
        let hub = Hub::new();
        let begin = Arc::new(Begin::default());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        begin.set(move |hub| {
            hub.start();
            let _ = started_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_millis(500));
            let mut m = ferrocast_golive::hub::StreamMetadata::new();
            m.video_width = Some(640);
            hub.metadata(m);
        });
        let runner = {
            let (b, h) = (begin.clone(), hub.clone());
            std::thread::spawn(move || b.run(&h))
        };
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok(), "the start runs");
        let changer = {
            let (b, h) = (begin.clone(), hub.clone());
            std::thread::spawn(move || b.change(&h, |m| m.video_width = Some(1280)))
        };
        // Time for the change to land while the start is still under way (it waits now).
        std::thread::sleep(Duration::from_millis(50));
        let _ = go_tx.send(());
        let _ = runner.join();
        let _ = changer.join();
        assert_eq!(hub.subscribe().headers.metadata.and_then(|m| m.video_width), Some(1280), "the reshape was kept");
    }

    /// A new stream that fails to start leaves the last one's delayed tail going: it was cut before
    /// the engine took the new one, and a failed start lost the last seconds of the stream before.
    /// (The only test that starts an output that could end every tail: `discard_delay` is global.)
    #[test]
    fn a_new_stream_that_fails_to_start_leaves_the_last_ones_tail() {
        let doc = serde_json::json!({ "sources": [] });
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 30 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        let (mut out, _) = delayed(5_000);
        let gate = out.gate.clone();
        out.send(video(0, true, 10));
        drop(out);
        assert!(gate.is_running());
        let enc = EncodeSettings::with_encoder("obs_x264");
        let how = Drawing {
            send_to: None,
            hub: None,
            fps: None,
            record: None,
            encode: &enc,
            tracks: &[],
            delay_s: 0,
            oops: false,
            vertical: false,
            replay: None,
            solo: Some("Nothing called this"),
            video_tracks: &[],
        };
        assert!(OwnStream::drawn(shared, &doc, how).is_err(), "it can't start");
        let cancelled = gate.state.lock().unwrap_or_else(|p| p.into_inner()).cancel;
        gate.cancel();
        gate.wait_done();
        assert!(!cancelled, "the last stream's tail goes on");
    }

    #[test]
    fn a_new_stream_or_discarding_ends_the_delayed_tail_at_once() {
        let (mut out, counts) = delayed(5_000);
        let gate = out.gate.clone();
        out.send(video(0, true, 10));
        out.send(video(10, false, 10));
        drop(out);
        assert!(gate.is_running());
        let t = std::time::Instant::now();
        // (This gate only: `discard_delay` ends every stream's tail, and tests run side by side.)
        gate.cancel();
        gate.wait_done();
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        assert_eq!(counts.bytes.load(Ordering::Relaxed), 0, "what was left is dropped");
    }

    #[test]
    fn the_delay_never_holds_more_than_its_cap_and_resumes_at_a_keyframe() {
        let (mut out, counts) = delayed(60_000);
        out.cap = 1_000;
        // Headers first (they must survive), then GOPs of a keyframe and four more, 100 bytes each.
        out.send(Tag::Video { ms: 0, body: vec![0x17, 0, 0, 0, 0] });
        out.send(Tag::Audio { ms: 0, body: vec![0xAF, 0, 0x12, 0x10] });
        let mut ms = 0;
        for gop in 0..6 {
            for i in 0..5 {
                ms += 33;
                out.send(video(ms, i == 0, 100));
            }
            assert!(out.held_bytes <= 1_000 + 500, "over the cap after gop {gop}: {}", out.held_bytes);
        }
        assert!(out.held_bytes <= 1_000, "{}", out.held_bytes);
        assert!(is_header(&out.held[0].1) && is_header(&out.held[1].1), "the headers are kept");
        assert!(is_keyframe(&out.held[2].1), "what's kept starts at a keyframe");
        assert_eq!(counts.bytes.load(Ordering::Relaxed), 0, "nothing was sent early");
        // The count of bytes is true.
        assert_eq!(out.held_bytes, out.held.iter().map(|(_, t)| tag_len(t)).sum::<usize>());
    }

    #[test]
    fn delayed_cap_ignores_multitrack_keyframes_and_keeps_multitrack_headers() {
        let (mut out, _) = delayed(60_000);
        out.cap = 380;
        // Main video & audio headers, plus Enhanced RTMP extra video & audio track headers.
        out.send(Tag::Video { ms: 0, body: vec![0x17, 0x00, 0, 0, 0] });
        out.send(Tag::Audio { ms: 0, body: vec![0xAF, 0x00, 0x12, 0x10] });
        out.send(Tag::Video { ms: 0, body: b"\x96\x00avc1\x01\x01\x00".to_vec() });
        out.send(Tag::Audio { ms: 0, body: b"\x95\x00mp4a\x01\x12\x10".to_vec() });
        // Main GOP 1: keyframe + inter + multitrack extra-track keyframe + inter.
        out.send(video(33, true, 100));
        out.send(video(66, false, 100));
        out.send(Tag::Video { ms: 66, body: [b"\x96\x03avc1\x01".as_slice(), &[7u8; 40]].concat() });
        out.send(video(99, false, 100));
        // Main GOP 2: real main keyframe -> exceeds cap 380, must skip \x96\x03 and land here.
        out.send(video(132, true, 100));
        assert!(out.held_bytes <= out.cap, "{}", out.held_bytes);
        let first_non_header = out.held.iter().find(|(_, t)| !is_header(t)).map(|(_, t)| t.clone());
        assert!(
            matches!(first_non_header, Some(Tag::Video { body, .. }) if body[0] == 0x17 && body[1] == 1),
            "must trim up to a main-track keyframe, not an extra track keyframe or inter: {:?}",
            out.held
                .iter()
                .map(|(_, t)| match t {
                    Tag::Video { body, .. } => body[0],
                    Tag::Audio { body, .. } => body[0],
                })
                .collect::<Vec<_>>()
        );
        assert!(out.held.iter().any(|(_, t)| matches!(t, Tag::Video { body, .. } if body[0] == 0x96 && body[1] == 0)));
        assert!(out.held.iter().any(|(_, t)| matches!(t, Tag::Audio { body, .. } if body[0] == 0x95 && body[1] == 0)));

        // If a tight cap drops the whole GOP before the next keyframe arrives, trailing inters must not orphan.
        let (mut tight, _) = delayed(60_000);
        tight.cap = 150;
        tight.send(Tag::Video { ms: 0, body: vec![0x17, 0x00, 0, 0, 0] });
        tight.send(video(33, true, 100));
        tight.send(video(66, false, 100)); // drops GOP 1 -> need_key = true
        tight.send(video(99, false, 100)); // must be dropped, not left orphaned after headers
        assert_eq!(tight.held.iter().filter(|(_, t)| !is_header(t)).count(), 0);
        tight.send(video(132, true, 100));
        assert_eq!(tight.held.iter().filter(|(_, t)| !is_header(t)).count(), 1);
    }

    #[test]
    fn the_sound_rate_and_track_names_set_reach_the_engine_and_the_file() {
        // (This test is the only one that sets them; the others run at the defaults.)
        let canvas = crate::Canvas { width: 1920, height: 1080, fps: 60 };
        assert_eq!(engine_config(&canvas).sample_rate, 48_000);
        assert!(!engine_config(&canvas).ntsc);
        set_ntsc(true);
        assert!(engine_config(&canvas).ntsc, "59.94");
        assert!(!engine_config(&crate::Canvas { fps: 50, ..canvas }).ntsc, "only 24, 30 and 60 have a broadcast rate");
        set_ntsc(false);
        set_audio_format(44_100, vec!["Mic".into(), "".into(), "Game".into()]);
        assert_eq!(engine_config(&canvas).sample_rate, 44_100, "from the setting, not a fixed 48 kHz");
        assert_eq!((engine_config(&canvas).width, engine_config(&canvas).fps), (1920, 60));
        // Tracks 3 and 1, in the file's order: Game, Mic; track 2 has no name.
        assert_eq!(names_for(&[3, 1, 2]), vec!["Game", "Mic", ""]);
        // The helper engines (the network-media probe, the headless page) build their own
        // `EngineConfig` and never read these settings: they stay at 48 kHz and the plain clock
        // while the Studio's is at 44.1 kHz / 59.94. (The statics are read in `engine_config`, which
        // only `Shared::open_at` calls: the one engine the app makes outside tests.)
        set_ntsc(true);
        let helper = EngineConfig { width: 1280, height: 720, fps: 30, ..Default::default() };
        assert_eq!((helper.sample_rate, helper.ntsc), (48_000, false));
        assert_eq!(helper.frame_ns(), 33_333_333);
        set_ntsc(false);
        // Anything but 44100 is 48000.
        set_audio_format(96_000, Vec::new());
        assert_eq!(engine_config(&canvas).sample_rate, 48_000);
        assert_eq!(names_for(&[1]), vec![""]);
    }

    #[test]
    fn only_what_ours_does_goes_through_ours() {
        let hw = "com.apple.videotoolbox.videoencoder.ave.avc";
        if cfg!(target_os = "macos") {
            assert_eq!(unsupported(&settings(hw), true), None);
            assert_eq!(unsupported(&settings("com.apple.videotoolbox.videoencoder.ave.hevc"), true), None);
        }
        assert!(unsupported(&settings(hw), false).is_some(), "vertical");
        // x264 runs through FFmpeg, wherever FFmpeg is.
        assert_eq!(unsupported(&settings("obs_x264"), true).is_none(), ferrocore::ffenc::available());
        assert!(unsupported(&settings("av1_texture_amf"), true).is_some());
        // OBS's own encoder options (a profile from before Ferrocore) don't stop a stream: they
        // aren't applied, and the log says so.
        let mut extra = settings(hw);
        extra.encode.extra.insert("preset".into(), serde_json::json!("fast"));
        assert_eq!(unsupported(&extra, true), unsupported(&settings(hw), true));
        assert_eq!(not_applied(&extra.encode, ""), vec!["the encoder's own options (preset)".to_string()]);
        // The VOD track on a track that exists goes through ours (the Mac's encoder: it's only there).
        if cfg!(target_os = "macos") {
            assert!(unsupported(&StreamSettings { vod_track: Some(2), ..settings(hw) }, true).is_none());
        }
        assert!(unsupported(&StreamSettings { vod_track: Some(7), ..settings(hw) }, true).is_some());
    }

    #[test]
    fn recordings_ours_can_write() {
        let plan = RecordPlan {
            encode: EncodeSettings::with_encoder("com.apple.videotoolbox.videoencoder.ave.avc"),
            ..RecordPlan::default()
        };
        if cfg!(target_os = "macos") {
            assert_eq!(unsupported_recording(&plan), None);
        }
        // Every format Settings ever offered records (19 Nov: MOV, FLV, TS and HLS were refused
        // only when Record was pressed), as the file ours writes for it.
        for (format, ext) in [
            ("mp4", "mp4"),
            ("fmp4", "mp4"),
            ("mov", "mov"),
            ("fmov", "mov"),
            ("mkv", "mkv"),
            ("flv", "mkv"),
            ("ts", "mkv"),
            ("hls", "mkv"),
        ] {
            let p = RecordPlan { format: format.into(), muxer: "movflags=faststart".into(), ..plan.clone() };
            assert_eq!(unsupported_recording(&p), unsupported_recording(&plan), "{format}");
            assert_eq!(p.extension(), ext, "{format}");
        }
        // Splitting is never why one is refused (off a Mac this held only because constant
        // quality refused every recording there).
        assert_eq!(
            unsupported_recording(&RecordPlan { split_minutes: 10, ..plan.clone() }),
            unsupported_recording(&plan)
        );
        // Constant quality ("high" recordings): ours does it everywhere (FFmpeg's encoders
        // through their own quality options off a Mac), so it's never why one is refused.
        let mut cq = plan.clone();
        cq.encode.quality = Some(16);
        assert_eq!(unsupported_recording(&cq), unsupported_recording(&plan));
        assert_eq!(rate_of(&cq.encode), RateControl::Quality(0.69));
        cq.encode.quality = None;
        assert_eq!(rate_of(&cq.encode), RateControl::Cbr);
        cq.encode.strict_cbr = true;
        assert_eq!(rate_of(&cq.encode), RateControl::CappedCbr);
        cq.encode.strict_cbr = false;
        // Lossless: x264 at rate factor 0.
        cq.encode.video_encoder = "obs_x264".into();
        cq.encode.quality = Some(0);
        assert_eq!(rate_of(&cq.encode), RateControl::Crf(0));
    }

    #[test]
    fn matching_camera_holds_session_detects_no_signal_devices_without_starting_engine() {
        let stage = crate::stage::Stage::new(crate::Canvas { width: 320, height: 180, fps: 30 }, "Main").unwrap();
        let _ = stage
            .add_source("Main", "av_capture_input_v2", "Card", &serde_json::json!({ "device": "hdmi-card-0" }), false)
            .unwrap();
        let _ = stage
            .add_source(
                "Main",
                "color_source_v3",
                "Color",
                &serde_json::json!({ "width": 16, "height": 16, "color": 0xFF00_00FFu32 }),
                false,
            )
            .unwrap();

        // Must never start an engine lazily when none is running.
        assert!(!super::matching_camera_holds_session(
            &stage,
            "av_capture_input_v2",
            "device",
            &serde_json::json!("hdmi-card-0"),
        ));
        assert!(stage.camera_status("Card").is_none());

        assert!(super::matching_camera_holds_session_with(
            &stage,
            "macos-avcapture",
            "uid",
            &serde_json::json!("hdmi-card-0"),
            |n| n == "Card",
        ));
        assert!(!super::matching_camera_holds_session_with(
            &stage,
            "av_capture_input_v2",
            "device",
            &serde_json::json!("other-card"),
            |_| true,
        ));
        assert!(!super::matching_camera_holds_session_with(
            &stage,
            "av_capture_input_v2",
            "device",
            &serde_json::json!(""),
            |_| true,
        ));
        assert!(!super::matching_camera_holds_session_with(
            &stage,
            "color_source_v3",
            "device",
            &serde_json::json!("hdmi-card-0"),
            |_| true,
        ));
    }

    #[test]
    fn direct_hub_injection_streams_without_rtmp_loopback_and_decimates_fps() {
        let doc = serde_json::json!({ "sources": [], "current_scene": "Main", "scenes": { "Main": [] } });
        if !ferrocore::ffenc::available() {
            eprintln!("skipped: x264 needs FFmpeg here");
            return;
        }
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 60 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        let hub = Hub::new();
        let mut enc = EncodeSettings::with_encoder("obs_x264");
        enc.scale = Some((320, 180));
        enc.video_kbps = 1_200;
        let how = Drawing {
            send_to: None,
            hub: Some(hub.clone()),
            fps: Some(30),
            record: None,
            encode: &enc,
            tracks: &[1],
            delay_s: 0,
            oops: false,
            vertical: false,
            replay: None,
            solo: None,
            video_tracks: &[],
        };
        let own = OwnStream::drawn(shared, &doc, how).unwrap();
        assert!(own.runtime.is_none(), "direct Hub injection must not spawn loopback RTMP sender runtime");
        assert!(hub.live().borrow().on, "injected Hub must go live immediately");
        let mut sub = hub.subscribe();
        let meta = sub.headers.metadata.expect("Hub metadata set");
        assert_eq!((meta.video_width, meta.video_height, meta.video_frame_rate), (Some(320), Some(180), Some(30.0)));
        drop(own);
        assert!(!hub.live().borrow().on, "dropping OwnStream must end injected Hub");
        let _ = sub.rx.try_recv();
    }

    #[test]
    fn vertical_direct_hub_scales_and_decimates_fps() {
        let doc = serde_json::json!({
            "sources": [
                { "id": "scene", "versioned_id": "scene", "name": "Main", "settings": { "items": [] } },
                { "id": "scene", "versioned_id": "scene", "name": "VScene", "settings": { "items": [] } }
            ],
            "current_scene": "Main",
            "scene_order": [{ "name": "Main" }],
            "ferrocast": {
                "vertical": { "on": true, "current_scene": "VScene", "scene_order": [{ "name": "VScene" }] }
            }
        });
        if !ferrocore::ffenc::available() {
            eprintln!("skipped: x264 needs FFmpeg here");
            return;
        }
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 60 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        let hub = Hub::new();
        let mut enc = EncodeSettings::with_encoder("obs_x264");
        enc.scale = Some((720, 1280));
        enc.video_kbps = 2_000;
        let how = Drawing {
            send_to: None,
            hub: Some(hub.clone()),
            fps: Some(30),
            record: None,
            encode: &enc,
            tracks: &[],
            delay_s: 0,
            oops: false,
            vertical: true,
            replay: None,
            solo: None,
            video_tracks: &[],
        };
        let own = OwnStream::drawn(shared, &doc, how).unwrap();
        let mut sub = hub.subscribe();
        let meta = sub.headers.metadata.expect("vertical Hub metadata set");
        assert_eq!((meta.video_width, meta.video_height, meta.video_frame_rate), (Some(720), Some(1280), Some(30.0)));
        drop(own);
        let _ = sub.rx.try_recv();
    }

    /// The vertical picture sends the vertical canvas's own mix (its scene's sounds and the global
    /// ones at the vertical faders) where it would send track 1; the main picture, and a track the
    /// owner picked other than 1, are as they were.
    #[test]
    fn the_vertical_meters_follow_the_vertical_picture_being_on() {
        use serde_json::json;
        let mut doc = json!({
            "sources": [
                { "id": "scene", "versioned_id": "scene", "name": "Main", "settings": { "items": [] } },
                { "id": "scene", "versioned_id": "scene", "name": "VScene", "settings": { "items": [] } }
            ],
            "current_scene": "Main",
            "scene_order": [{ "name": "Main" }],
            "ferrocast": {
                "vertical": { "on": true, "current_scene": "VScene", "scene_order": [{ "name": "VScene" }] }
            }
        });
        assert_eq!(vertical_meter_scene(&doc), Some("VScene".into()));
        doc["ferrocast"]["vertical"]["on"] = json!(false);
        assert_eq!(vertical_meter_scene(&doc), None, "the vertical picture off: no vertical audio work");
        doc["ferrocast"]["vertical"]["on"] = json!(true);
        doc["ferrocast"]["vertical"]["current_scene"] = json!("");
        assert_eq!(vertical_meter_scene(&doc), None, "no scene on air there");
        doc["ferrocast"]["vertical"]["current_scene"] = json!("VScene");
        // The engine is told at open and at every edit, with no output sending the vertical mix.
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 60 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        assert_eq!(shared.engine.vertical_scene(), Some("VScene".into()));
        doc["ferrocast"]["vertical"]["on"] = json!(false);
        shared.reopen(&doc);
        assert_eq!(shared.engine.vertical_scene(), None);
        doc["ferrocast"]["vertical"]["on"] = json!(true);
        shared.reopen_with(&doc, true);
        assert_eq!(shared.engine.vertical_scene(), Some("VScene".into()));
    }

    #[test]
    fn the_vertical_picture_sends_its_own_mix_where_it_would_send_track_one() {
        let doc = serde_json::json!({
            "sources": [
                { "id": "scene", "versioned_id": "scene", "name": "Main", "settings": { "items": [] } },
                { "id": "scene", "versioned_id": "scene", "name": "VScene", "settings": { "items": [] } }
            ],
            "current_scene": "Main",
            "scene_order": [{ "name": "Main" }],
            "ferrocast": {
                "vertical": { "on": true, "current_scene": "VScene", "scene_order": [{ "name": "VScene" }] }
            }
        });
        if !ferrocore::ffenc::available() {
            eprintln!("skipped: x264 needs FFmpeg here");
            return;
        }
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 60 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        let enc = EncodeSettings::with_encoder("obs_x264");
        let track_of = |vertical: bool, tracks: &[u8]| {
            let how = Drawing {
                send_to: None,
                hub: Some(Hub::new()),
                fps: Some(30),
                record: None,
                encode: &enc,
                tracks,
                delay_s: 0,
                oops: false,
                vertical,
                replay: None,
                solo: None,
                video_tracks: &[],
            };
            let own = OwnStream::drawn(shared.clone(), &doc, how).unwrap();
            let id = own.drawn.as_ref().map(|d| d.output).unwrap_or_else(|| panic!("an output"));
            let track = shared.engine.output_track(id);
            drop(own);
            track
        };
        assert_eq!(track_of(true, &[1]), Some(ferrocore::mix::VERTICAL_BUS));
        assert_eq!(track_of(true, &[]), Some(ferrocore::mix::VERTICAL_BUS), "no track named is track 1");
        assert_eq!(track_of(true, &[2]), Some(1), "a track the owner picked stays that track");
        assert_eq!(track_of(false, &[1]), Some(0), "the main picture is track 1 as before");
    }

    #[test]
    fn failed_start_does_not_leave_injected_hub_live() {
        let doc = serde_json::json!({ "sources": [], "current_scene": "Main", "scenes": { "Main": [] } });
        let Ok(shared) = Shared::open_at(crate::Canvas { width: 640, height: 360, fps: 60 }, &doc) else {
            eprintln!("skipped: no engine here");
            return;
        };
        let hub = Hub::new();
        let enc = EncodeSettings::with_encoder("obs_x264");
        let how = Drawing {
            send_to: None,
            hub: Some(hub.clone()),
            fps: Some(60),
            record: None,
            encode: &enc,
            tracks: &[1],
            delay_s: 0,
            oops: false,
            vertical: false,
            replay: None,
            solo: Some("__missing_source__"),
            video_tracks: &[],
        };
        assert!(OwnStream::drawn(shared, &doc, how).is_err());
        assert!(!hub.live().borrow().on, "failed OwnStream::drawn must not leave injected Hub marked live");
    }

    #[test]
    fn delayed_emits_encoded_idr_before_delay_and_abort_skips_drain() {
        let hub = Hub::new();
        let counts = Arc::new(Counts::default());
        let drain = Arc::new(DrainGate::default());
        let begin = Arc::new(Begin::default());
        begin.set(|h| h.start());
        let mut delayed = Delayed::new(hub.clone(), counts.clone(), Duration::from_secs(10), drain.clone(), begin);

        delayed.send(Tag::Video { ms: 0, body: vec![0x17, 0x00, 1, 2] });
        assert_eq!(hub.encoded_idr_count(), 0, "sequence header must not notify encoded_idr");

        delayed.send(Tag::Video { ms: 0, body: vec![0x17, 0x01, 0, 0, 0] });
        assert!(!hub.live().borrow().on, "delay must keep Hub deferred while holding packet");
        assert_eq!(hub.encoded_idr_count(), 1, "coded IDR must notify Hub before delay expires");

        drain.cancel();
        drop(delayed);
        assert!(!drain.is_running(), "cancelled drain must drop held tags without spawning drain thread");
        assert_eq!(counts.delay_bytes.load(Ordering::Relaxed), 0);
    }

    mod oops_tests {
        use super::*;

        static GLOBAL_OOPS_LOCK: Mutex<()> = Mutex::new(());

        fn marker_cover(extra_audio: usize) -> oops::Cover {
            let frames = (0..30)
                .map(|i| oops::CoverFrame {
                    offset_us: i * 33_333,
                    key: i == 0,
                    body: vec![if i == 0 { 0x17 } else { 0x27 }, 0x01, 0, 0, 0, 0xCC, i as u8],
                })
                .collect();
            let mut audio = vec![oops::CoverAudioTrack {
                track: 0,
                header: vec![0xAF, 0x00, 0x11, 0x90],
                frame: vec![0xAF, 0x01, 0xCC, 0x00],
                sample_rate: 48_000,
            }];
            for t in 1..=extra_audio as u8 {
                audio.push(oops::CoverAudioTrack {
                    track: t,
                    header: vec![0x95, 0x00, b'm', b'p', b'4', b'a', t, 0x11, 0x90],
                    frame: vec![0x95, 0x01, b'm', b'p', b'4', b'a', t, 0xCC, 0x00],
                    sample_rate: 48_000,
                });
            }
            oops::Cover {
                video_header: vec![0x17, 0x00, 0, 0, 0, 1, 2, 3],
                frames,
                group_dur_us: 1_000_000,
                extra_video: Vec::new(),
                audio,
            }
        }

        fn vid_hdr(ver: u8) -> Tag {
            Tag::Video { ms: 0, body: vec![0x17, 0x00, 0, 0, 0, 1, 2, ver] }
        }

        fn vid_frame(ms: u32, key: bool, marker: u8, seq: u8) -> Tag {
            Tag::Video { ms, body: vec![if key { 0x17 } else { 0x27 }, 0x01, 0, 0, 0, marker, seq] }
        }

        fn aud_hdr(track: u8) -> Tag {
            if track == 0 {
                Tag::Audio { ms: 0, body: vec![0xAF, 0x00, 0x11, 0x90] }
            } else {
                Tag::Audio { ms: 0, body: vec![0x95, 0x00, b'm', b'p', b'4', b'a', track, 0x11, 0x90] }
            }
        }

        fn aud_frame(ms: u32, track: u8, marker: u8, seq: u8) -> Tag {
            if track == 0 {
                Tag::Audio { ms, body: vec![0xAF, 0x01, marker, seq] }
            } else {
                Tag::Audio { ms, body: vec![0x95, 0x01, b'm', b'p', b'4', b'a', track, marker, seq] }
            }
        }

        type ArmedHarness = (
            Delayed,
            Arc<Mutex<ArmedDelayed>>,
            Arc<Hub>,
            Arc<Counts>,
            Arc<DrainGate>,
            ferrocast_golive::hub::Subscription,
        );

        fn armed_delayed_at_ms(
            delay_s: u32,
            extra_audio: usize,
            cover: Option<oops::Cover>,
            cover_building: bool,
            t0: std::time::Instant,
            hdr_ms: u32,
        ) -> ArmedHarness {
            let hub = Hub::new();
            let sub = hub.subscribe();
            let counts = Arc::new(Counts::default());
            let drain = Arc::new(DrainGate::default());
            let begin = Arc::new(Begin::default());
            begin.set(|h| h.start());
            let (mut delayed, armed) = Delayed::new_armed(
                hub.clone(),
                counts.clone(),
                Duration::from_secs(u64::from(delay_s)),
                drain.clone(),
                begin,
                ArmedInit { gop: Duration::from_secs(2), cover_building, cover_cfg: None },
            );
            if let Some(cov) = cover {
                delayed.send_at(Tag::Video { ms: hdr_ms, body: vec![0x17, 0x00, 0, 0, 0, 1, 2, 3] }, t0);
                for t in 0..=extra_audio as u8 {
                    let Tag::Audio { body, .. } = aud_hdr(t) else { continue };
                    delayed.send_at(Tag::Audio { ms: hdr_ms, body }, t0);
                }
                armed.lock().unwrap_or_else(|p| p.into_inner()).oops.set_cover(cov);
            }
            (delayed, armed, hub, counts, drain, sub)
        }

        fn armed_delayed(
            delay_s: u32,
            extra_audio: usize,
            cover: Option<oops::Cover>,
            cover_building: bool,
            t0: std::time::Instant,
        ) -> ArmedHarness {
            armed_delayed_at_ms(delay_s, extra_audio, cover, cover_building, t0, 0)
        }

        fn drain_sub(sub: &mut ferrocast_golive::hub::Subscription) -> Vec<Tag> {
            let mut out = Vec::new();
            while let Ok(f) = sub.rx.try_recv() {
                match f {
                    ferrocast_golive::hub::Frame::Video { ts, data, .. } => {
                        out.push(Tag::Video { ms: ts, body: data.to_vec() });
                    }
                    ferrocast_golive::hub::Frame::Audio { ts, data } => {
                        out.push(Tag::Audio { ms: ts, body: data.to_vec() });
                    }
                    ferrocast_golive::hub::Frame::Metadata(_) | ferrocast_golive::hub::Frame::End => {}
                }
            }
            out
        }

        fn marker_of(t: &Tag) -> Option<u8> {
            if is_header(t) {
                return None;
            }
            match t {
                Tag::Video { body, .. } => body.get(5).copied(),
                Tag::Audio { body, .. } => {
                    if body.first() == Some(&0xAF) {
                        body.get(2).copied()
                    } else {
                        body.get(7).copied()
                    }
                }
            }
        }

        fn assert_monotonic_by_track(tags: &[Tag]) {
            let all: Vec<u32> = tags.iter().map(oops::tag_ms).collect();
            assert!(
                all.windows(2).all(|w| oops::ts_at_or_before(w[0], w[1])),
                "combined stream must not go back: {all:?}"
            );
            let mut per_track: std::collections::BTreeMap<(bool, u8), Vec<u32>> = std::collections::BTreeMap::new();
            for t in tags {
                let key = match t {
                    Tag::Video { body, .. } => {
                        let tr = ferrocast_golive::flv::video_extra_track(body).map_or(0, |(tr, _)| tr);
                        (true, tr)
                    }
                    Tag::Audio { body, .. } => {
                        let tr = ferrocast_golive::flv::audio_extra_track(body).map_or(0, |(tr, _)| tr);
                        (false, tr)
                    }
                };
                per_track.entry(key).or_default().push(oops::tag_ms(t));
            }
            for (track, ts) in per_track {
                assert!(
                    ts.windows(2).all(|w| oops::ts_at_or_before(w[0], w[1])),
                    "track {track:?} went backwards: {ts:?}"
                );
            }
        }

        #[test]
        fn oops_never_sends_anything_held_at_press() {
            let t0 = std::time::Instant::now();
            let cov = marker_cover(1);
            let (mut delayed, armed, hub, counts, _drain, mut sub) = armed_delayed(5, 1, Some(cov), false, t0);

            // Pre-cut live window: 0s..=2s (marker 1), released by t0 + 7.5s.
            for s in 0u32..=2 {
                let at = t0 + Duration::from_secs(u64::from(s));
                let ms = s * 1000;
                delayed.send_at(vid_frame(ms, true, 1, s as u8), at);
                delayed.send_at(aud_frame(ms + 10, 0, 1, s as u8), at + Duration::from_millis(10));
                delayed.send_at(aud_frame(ms + 10, 1, 1, s as u8), at + Duration::from_millis(10));
                delayed.send_at(vid_frame(ms + 33, false, 1, s as u8), at + Duration::from_millis(33));
            }
            // Held at press: 3s..=7s (marker 2), all inside 5s delay at t0 + 7.5s.
            for s in 3u32..=7 {
                let at = t0 + Duration::from_secs(u64::from(s));
                let ms = s * 1000;
                delayed.send_at(vid_frame(ms, s % 2 == 1, 2, s as u8), at);
                delayed.send_at(aud_frame(ms + 10, 0, 2, s as u8), at + Duration::from_millis(10));
                delayed.send_at(aud_frame(ms + 10, 1, 2, s as u8), at + Duration::from_millis(10));
                delayed.send_at(vid_frame(ms + 33, false, 2, s as u8), at + Duration::from_millis(33));
            }
            assert!(hub.live().borrow().on);
            assert!(counts.delay_bytes.load(Ordering::Relaxed) > 40);
            let pre_idr = hub.encoded_idr_count();

            // Press Oops at t0 + 7.5s: everything held (marker 2) is dropped immediately.
            let cut = {
                let mut cancel = Vec::new();
                armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0 + Duration::from_millis(7500), &mut cancel)
                    .unwrap_or_else(|e| panic!("cut failed: {e:?}"))
            };
            assert_eq!(cut.cut_ms, 4500);
            assert!(cut.back_ms > 0);
            assert_eq!(
                counts.delay_bytes.load(Ordering::Relaxed),
                0,
                "held_bytes shrinks to 0 after headers already left"
            );

            // Post-cut before next keyframe (marker 3): cover starts emitting (bumping hub IDR via cover),
            // while rejected pre-keyframe input does not increment encoded_idr_count.
            let before_non_key = hub.encoded_idr_count();
            delayed.send_at(vid_frame(8000, false, 3, 1), t0 + Duration::from_millis(8000));
            assert!(hub.encoded_idr_count() >= before_non_key);
            let after_cover_kf = hub.encoded_idr_count();
            delayed.send_at(vid_frame(8050, false, 3, 2), t0 + Duration::from_millis(8050));
            delayed.send_at(aud_frame(8060, 0, 3, 1), t0 + Duration::from_millis(8060));
            delayed.send_at(aud_frame(8060, 1, 3, 1), t0 + Duration::from_millis(8060));
            assert_eq!(hub.encoded_idr_count(), after_cover_kf, "dropped inter frames must not count as IDRs");

            // Post-cut keyframe K_next arrives at t0 + 8.45s (ms = 8500, marker 4), plus stale & fresh audio.
            delayed.send_at(aud_frame(8400, 0, 4, 0), t0 + Duration::from_millis(8400));
            let before_k_next = hub.encoded_idr_count();
            delayed.send_at(vid_frame(8500, true, 4, 1), t0 + Duration::from_millis(8450));
            assert_eq!(
                hub.encoded_idr_count(),
                before_k_next + 1,
                "real encoded K_next notifies note_encoded_idr while held"
            );
            delayed.send_at(aud_frame(8490, 0, 4, 2), t0 + Duration::from_millis(8460));
            delayed.send_at(aud_frame(8500, 1, 4, 3), t0 + Duration::from_millis(8470));
            delayed.send_at(vid_frame(8533, false, 4, 4), t0 + Duration::from_millis(8533));
            delayed.send_at(aud_frame(8540, 0, 4, 5), t0 + Duration::from_millis(8540));
            delayed.send_at(aud_frame(8540, 1, 4, 6), t0 + Duration::from_millis(8540));
            let _ = pre_idr;

            // Step clock through cover + recovery past t0 + 14s.
            for step in 86..=150u64 {
                delayed.send_at(
                    vid_frame((step * 100) as u32, false, 5, step as u8),
                    t0 + Duration::from_millis(step * 100),
                );
            }

            let sent = drain_sub(&mut sub);
            assert!(
                sent.iter().all(|t| !matches!(marker_of(t), Some(2 | 3))),
                "nothing held at press may ever be sent"
            );
            let first_after_cover = sent
                .iter()
                .skip_while(|t| marker_of(t) != Some(0xCC))
                .find(|t| !is_header(t) && marker_of(t) != Some(0xCC))
                .unwrap_or_else(|| panic!("expected real tag after cover"));
            assert!(is_keyframe(first_after_cover), "first real tag after cover must be keyframe");
            assert_eq!(marker_of(first_after_cover), Some(4));
            assert_eq!(oops::tag_ms(first_after_cover), 8500);
            assert!(!sent.iter().any(|t| matches!(t, Tag::Audio { ms: 8490 | 8500, .. } if marker_of(t) == Some(4))));
            assert!(sent.iter().any(|t| matches!(t, Tag::Audio { ms: 8540, .. } if marker_of(t) == Some(4))));
            assert_monotonic_by_track(&sent);
        }

        /// As a real encoder does it: the picture arrives 90 ms after the sound of the same moment.
        #[test]
        fn oops_no_track_goes_back_when_sound_runs_ahead_of_the_picture() {
            // Whatever went out last at the press: sound, or a picture older than that sound.
            for press in 800..806 {
                sound_ahead(press);
            }
        }

        fn sound_ahead(press: u64) {
            let t0 = std::time::Instant::now();
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) =
                armed_delayed(5, 0, Some(marker_cover(0)), false, t0);
            let mut sent = Vec::new();
            for i in 0..2_000u64 {
                let now_ms = i * 10;
                let at = t0 + Duration::from_millis(now_ms);
                if i == press {
                    armed.lock().unwrap_or_else(|p| p.into_inner()).cut_at(at, &mut Vec::new()).unwrap();
                }
                if i % 2 == 0 {
                    delayed.send_at(aud_frame(now_ms as u32, 0, 1, 0), at);
                }
                if i >= 9 && (i - 9) % 3 == 0 {
                    delayed.send_at(vid_frame((now_ms - 90) as u32, (i - 9) % 200 == 0, 1, 0), at);
                }
                sent.extend(drain_sub(&mut sub));
            }
            for video in [true, false] {
                let ms: Vec<u32> = sent
                    .iter()
                    .filter(|t| !is_header(t) && matches!(t, Tag::Video { .. }) == video)
                    .map(oops::tag_ms)
                    .collect();
                assert!(ms.windows(2).all(|w| w[0] < w[1]), "press {press}: video={video} went back");
                let gap = ms.windows(2).map(|w| w[1] - w[0]).max().unwrap();
                assert!(gap <= 200, "press {press}: video={video} has a hole of {gap} ms");
            }
            assert!(sent.iter().any(|t| marker_of(t) == Some(0xCC)));
            assert_eq!(sent.last().and_then(marker_of), Some(1), "the stream is back");
        }

        /// Live, cover, live from real encoders, read back by ffmpeg as one stream.
        #[test]
        fn oops_real_encoders_make_one_clean_stream() {
            use ferrocore::video::{Frame, H264Profile, VideoEncoder};
            let Some(ffmpeg) = std::env::var_os("FERROCAST_TEST_FFMPEG") else {
                eprintln!("SKIPPED: set FERROCAST_TEST_FFMPEG");
                return;
            };
            let mut cases = vec![(VideoCodec::H264, true)];
            if cfg!(target_os = "macos") {
                cases.extend([(VideoCodec::H264, false), (VideoCodec::Hevc, false)]);
            }
            for (codec, software) in cases {
                let (w, h) = (640usize, 360usize);
                let video = VideoConfig {
                    codec,
                    input: PixelFormat::Nv12,
                    width: 640,
                    height: 360,
                    fps_num: 30,
                    fps_den: 1,
                    bitrate_kbps: 2_000,
                    rate: RateControl::Cbr,
                    keyframe_secs: 2,
                    software,
                    profile: H264Profile::High,
                    bframes: false,
                    preset: None,
                    tune: None,
                };
                let audio = AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 160 };
                let spec = oops::CoverSpec {
                    video,
                    audio,
                    extra_audio_tracks: 0,
                    video_tracks: Vec::new(),
                    rgba: oops::dark_rgba(640, 360),
                };
                let cover = oops::make_cover(&spec, &Arc::new(AtomicBool::new(false))).unwrap();
                let name = software.then(|| "libx264".to_string());
                let mut enc = VideoEncoder::for_benchmark(video, name.as_deref(), Some(8), None).unwrap();
                let mut snd = ferrocore::audio::AudioEncoder::new(audio).unwrap();
                let t0 = std::time::Instant::now();
                let (mut delayed, armed, _hub, _counts, _drain, mut sub) = armed_delayed(5, 0, None, false, t0);
                armed.lock().unwrap_or_else(|p| p.into_inner()).oops.set_cover(cover);
                let (mut sent, mut told) = (Vec::new(), (false, false));
                let mut heard = 0usize;
                // 24 s of a bright moving picture with a tone, Oops at 11.3 s.
                for i in 0..720usize {
                    let at = t0 + Duration::from_millis(i as u64 * 1000 / 30);
                    if i == 339 {
                        let cut = armed.lock().unwrap_or_else(|p| p.into_inner()).cut_at(at, &mut Vec::new()).unwrap();
                        assert!(cut.cut_ms > 4_800, "{codec:?} sw={software}: {cut:?}");
                    }
                    while heard < (i + 1) * 1600 {
                        let pcm: Vec<f32> =
                            (0..1024usize).flat_map(|n| [(((heard + n) as f32) * 0.06).sin() * 0.3; 2]).collect();
                        for p in snd.encode(&pcm).unwrap() {
                            if !told.1 {
                                told.1 = true;
                                delayed.send_at(
                                    Tag::Audio { ms: 0, body: ferrocore::flv::audio_header(&snd.header()) },
                                    at,
                                );
                            }
                            let ms = (p.pts_us / 1000) as u32;
                            delayed.send_at(Tag::Audio { ms, body: ferrocore::flv::audio_tag(&p.data) }, at);
                        }
                        heard += 1024;
                    }
                    let y: Vec<u8> = (0..w * h).map(|p| 120 + ((p % w + i * 4) % 100) as u8).collect();
                    let uv = vec![128u8; w * h / 2];
                    let frame = Frame::Nv12 { y: &y, y_stride: w, uv: &uv, uv_stride: w };
                    for p in enc.encode(frame, i as i64 * 1_000_000 / 30, i == 0).unwrap() {
                        if !told.0 {
                            told.0 = true;
                            let head = ferrocore::flv::video_header(codec, &enc.header().unwrap());
                            delayed.send_at(Tag::Video { ms: 0, body: head }, at);
                        }
                        let (ms, body) = ferrocore::flv::video_tag(codec, &p, 0);
                        delayed.send_at(Tag::Video { ms, body }, at);
                    }
                    sent.extend(drain_sub(&mut sub));
                }
                let mut flv = ferrocore::flv::FlvFile::new(true, true);
                for t in &sent {
                    match t {
                        Tag::Video { ms, body } => flv.tag(9, *ms, body),
                        Tag::Audio { ms, body } => flv.tag(8, *ms, body),
                    }
                }
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("joined.flv");
                std::fs::write(&file, &flv.bytes).unwrap();
                // (HEVC inside FLV is only read by ffmpeg 6.1 and newer; the app's own copy is 6.0.)
                let run = |args: &[&str]| {
                    let out = std::process::Command::new(&ffmpeg)
                        .args(["-hide_banner", "-nostdin", "-i"])
                        .arg(&file)
                        .args(args)
                        .output()
                        .unwrap();
                    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
                };
                let (ok, log) = run(&["-loglevel", "warning", "-xerror", "-f", "null", "-"]);
                if codec == VideoCodec::Hevc && log.contains("Video codec (0) is not implemented") {
                    eprintln!("SKIPPED HEVC: this ffmpeg can't read it in FLV");
                    continue;
                }
                assert!(ok && !log.contains("rror") && !log.contains("on-monotonic"), "{codec:?} sw={software}: {log}");
                // The cover shows (black) for the delay plus the wait for a keyframe, and nothing freezes.
                let (_, log) = run(&["-vf", "blackdetect=d=1:pix_th=0.1", "-an", "-f", "null", "-"]);
                let black: Vec<f64> = log
                    .split("black_duration:")
                    .skip(1)
                    .filter_map(|s| s.split_whitespace().next()?.parse().ok())
                    .collect();
                assert_eq!(black.len(), 1, "{codec:?} sw={software}: {log}");
                assert!((5.0..=7.2).contains(&black[0]), "{codec:?} sw={software}: black for {} s", black[0]);
                let ms: Vec<u32> =
                    sent.iter().filter(|t| !is_header(t) && matches!(t, Tag::Video { .. })).map(oops::tag_ms).collect();
                let gap = ms.windows(2).map(|w| w[1] - w[0]).max().unwrap();
                assert!(gap <= 200, "{codec:?} sw={software}: a hole of {gap} ms");
                eprintln!("{codec:?} software={software}: black {:.2} s, biggest hole {gap} ms", black[0]);
            }
        }

        #[test]
        fn oops_times_only_rise_and_survive_u32_wrap() {
            let t0 = std::time::Instant::now();
            let cov = marker_cover(1);
            let base = u32::MAX - 2500;
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) =
                armed_delayed_at_ms(5, 1, Some(cov), false, t0, base);
            for step in 0u32..=4 {
                let at = t0 + Duration::from_secs(u64::from(step));
                let ms = base.wrapping_add(step * 1000);
                delayed.send_at(vid_frame(ms, step % 2 == 0, 1, step as u8), at);
                delayed.send_at(aud_frame(ms.wrapping_add(10), 0, 1, step as u8), at + Duration::from_millis(10));
                delayed.send_at(aud_frame(ms.wrapping_add(10), 1, 1, step as u8), at + Duration::from_millis(10));
            }
            // At t0 + 6.5s, pre-cut sent up through base + 1000 (u32::MAX - 1500), held has base + 2000..4000.
            delayed.send_at(vid_frame(base.wrapping_add(5000), false, 2, 0), t0 + Duration::from_millis(6500));
            {
                let mut cancel = Vec::new();
                armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0 + Duration::from_millis(6600), &mut cancel)
                    .unwrap_or_else(|e| panic!("cut failed: {e:?}"));
            }
            // Pace cover across u32::MAX rollover into positive timestamps; return on K_next at ms = 3500.
            let k_ms = base.wrapping_add(6000);
            assert!(k_ms < 5000, "K_next wraps past u32::MAX");
            delayed.send_at(vid_frame(k_ms, true, 4, 0), t0 + Duration::from_millis(8500));
            delayed.send_at(aud_frame(k_ms.wrapping_sub(5), 0, 4, 1), t0 + Duration::from_millis(8510));
            delayed.send_at(aud_frame(k_ms, 1, 4, 2), t0 + Duration::from_millis(8510));
            delayed.send_at(aud_frame(k_ms.wrapping_add(25), 0, 4, 3), t0 + Duration::from_millis(8525));
            delayed.send_at(aud_frame(k_ms.wrapping_add(25), 1, 4, 4), t0 + Duration::from_millis(8525));
            for step in 86..=150u64 {
                let at = t0 + Duration::from_millis(step * 100);
                let ms = k_ms.wrapping_add((step as u32 - 85) * 100);
                delayed.send_at(vid_frame(ms, false, 4, step as u8), at);
            }

            let sent = drain_sub(&mut sub);
            assert_monotonic_by_track(&sent);
            assert!(sent.iter().any(|t| oops::tag_ms(t) > u32::MAX - 3000));
            assert!(sent.iter().any(|t| !is_header(t) && oops::tag_ms(t) < 5000));
            // Sound from before the return picture stays out; sound right at it only fills a free slot.
            let sound: Vec<&Tag> = sent
                .iter()
                .filter(|t| !is_header(t) && matches!(t, Tag::Audio { body, .. } if oops::audio_track(body) == 1))
                .collect();
            assert!(!sent.iter().any(|t| marker_of(t) == Some(4) && oops::ts_before(oops::tag_ms(t), k_ms)));
            let at = sound.iter().position(|t| marker_of(t) == Some(4)).unwrap_or_else(|| panic!("no sound after"));
            assert!(oops::tag_ms(sound[at]).wrapping_sub(oops::tag_ms(sound[at - 1])) >= 14);
        }

        #[test]
        fn oops_keeps_headers_across_cut_and_new_header_drops_cover() {
            let t0 = std::time::Instant::now();
            let mut cov = marker_cover(0);
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) =
                armed_delayed(5, 0, Some(cov.clone()), false, t0);

            delayed.send_at(vid_frame(0, true, 1, 0), t0);
            // Send changed video header at t0 + 6s along with held frame.
            delayed.send_at(vid_hdr(9), t0 + Duration::from_secs(6));
            delayed.send_at(vid_frame(6000, true, 2, 1), t0 + Duration::from_secs(6));
            {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                assert!(
                    st.oops.readiness().is_ok(),
                    "while old header is still on air, Oops stays ready with the old cover"
                );
                assert!(!st.oops.fits_stream(), "new buffered header must request a rebuild");
                cov.video_header = vec![0x17, 0x00, 0, 0, 0, 1, 2, 9];
                st.oops.set_cover(cov);
                assert!(st.oops.readiness().is_ok());
                let mut cancel = Vec::new();
                st.cut_at(t0 + Duration::from_millis(6200), &mut cancel).unwrap_or_else(|e| panic!("cut: {e:?}"));
                assert!(st.held.iter().any(|(_, t)| matches!(t, Tag::Video { body, .. } if body.ends_with(&[9]))));
            }
            // During cover before K_next is due, header remains held in queue.
            delayed.send_at(vid_frame(7000, true, 3, 2), t0 + Duration::from_secs(7));
            assert!(armed.lock().unwrap_or_else(|p| p.into_inner()).held.len() == 2);
            delayed.send_at(vid_frame(13000, false, 3, 3), t0 + Duration::from_secs(13));
            let sent = drain_sub(&mut sub);
            let hdr_pos = sent.iter().position(|t| matches!(t, Tag::Video { body, .. } if body.ends_with(&[9])));
            let k3_pos = sent.iter().position(|t| marker_of(t) == Some(3));
            assert!(
                hdr_pos.is_some() && k3_pos.is_some() && hdr_pos < k3_pos,
                "retained header goes right before K_next"
            );
        }

        #[test]
        fn oops_second_press_during_cover_stays_smooth_and_drops_between_presses() {
            let t0 = std::time::Instant::now();
            let cov = marker_cover(0);
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) = armed_delayed(5, 0, Some(cov), false, t0);

            delayed.send_at(vid_frame(0, true, 1, 0), t0);
            delayed.send_at(vid_frame(6000, false, 1, 1), t0 + Duration::from_secs(6));
            {
                let mut cancel = Vec::new();
                armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0 + Duration::from_millis(6100), &mut cancel)
                    .unwrap_or_else(|e| panic!("cut1: {e:?}"));
            }
            // First post-cut keyframe K_1 arrives, then second press hits before K_1's delay elapses.
            delayed.send_at(vid_frame(6500, true, 2, 1), t0 + Duration::from_millis(6500));
            delayed.send_at(vid_frame(6533, false, 2, 2), t0 + Duration::from_millis(6533));
            {
                let mut cancel = Vec::new();
                let c2 = armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0 + Duration::from_millis(7000), &mut cancel)
                    .unwrap_or_else(|e| panic!("cut2: {e:?}"));
                assert_eq!(c2.cut_ms, 500);
            }
            delayed.send_at(vid_frame(8000, true, 3, 1), t0 + Duration::from_millis(8000));
            for s in 9..=15u64 {
                delayed.send_at(vid_frame((s * 1000) as u32, false, 3, s as u8), t0 + Duration::from_secs(s));
            }
            let sent = drain_sub(&mut sub);
            assert!(!sent.iter().any(|t| marker_of(t) == Some(2)), "between-press frames must never be sent");
            assert_eq!(
                sent.iter().filter(|t| matches!(t, Tag::Video { body, .. } if body[1] == 0x00)).count(),
                1,
                "cover must not emit duplicate sequence headers on second press"
            );
            assert_monotonic_by_track(&sent);
        }

        #[test]
        fn oops_handles_empty_queue_live_and_before_start() {
            let t0 = std::time::Instant::now();
            let cov = marker_cover(0);
            let (mut delayed, armed, hub, _counts, _drain, mut sub) = armed_delayed(5, 0, Some(cov), false, t0);

            // Empty queue before anything went live.
            {
                let mut cancel = Vec::new();
                let cut = armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0, &mut cancel)
                    .unwrap_or_else(|e| panic!("pre-live cut: {e:?}"));
                assert_eq!(cut, OopsCut { cut_ms: 0, back_ms: 0 });
                assert!(!hub.live().borrow().on);
            }
            // Go live, then let queue empty again.
            delayed.send_at(vid_frame(0, true, 1, 0), t0 + Duration::from_secs(1));
            delayed.send_at(vid_frame(6500, true, 1, 1), t0 + Duration::from_secs(7));
            assert!(hub.live().borrow().on);
            // Force held to drain by advancing past t0 + 12s with only a later frame, leaving an empty window via cut?
            // Even cleaner: drain frame at t0 + 7s with no further frame held right after t0 + 13s.
            {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                let mut out = Vec::new();
                st.drain_due_at(t0 + Duration::from_secs(13), &mut out);
                assert!(st.held.is_empty());
                let mut cancel = Vec::new();
                let cut = st
                    .cut_at(t0 + Duration::from_secs(13), &mut cancel)
                    .unwrap_or_else(|e| panic!("empty live cut: {e:?}"));
                assert_eq!(cut.cut_ms, 0);
                assert_eq!(cut.back_ms, 7000);
            }
            delayed.send_at(vid_frame(14000, true, 4, 0), t0 + Duration::from_secs(14));
            delayed.send_at(vid_frame(20000, false, 4, 1), t0 + Duration::from_secs(20));
            let sent = drain_sub(&mut sub);
            assert!(sent.iter().any(|t| marker_of(t) == Some(0xCC)));
            assert!(sent.iter().any(|t| marker_of(t) == Some(4)));
        }

        #[test]
        fn oops_before_stream_goes_live_drops_held_without_cover() {
            let t0 = std::time::Instant::now();
            let (mut delayed, armed, hub, counts, _drain, mut sub) = armed_delayed(5, 0, None, true, t0);

            delayed.send_at(vid_hdr(1), t0);
            delayed.send_at(vid_frame(0, true, 1, 0), t0);
            delayed.send_at(aud_frame(20, 0, 1, 1), t0 + Duration::from_millis(20));
            assert!(!hub.live().borrow().on);

            // No cover yet: the button isn't shown as ready, though a press before live still works.
            let mut list = vec![OopsEntry::Armed(Arc::downgrade(&armed))];
            let st_pre = oops_state_on(&mut list, t0 + Duration::from_secs(2));
            assert!(st_pre.armed && !st_pre.ready && st_pre.why_not_ready.is_some());

            // Cut at t0 + 2s before anything left delay -> no cover needed.
            let cut = {
                let mut cancel = Vec::new();
                oops_on(&mut list, t0 + Duration::from_secs(2), &mut cancel)
                    .unwrap_or_else(|e| panic!("pre-start cut: {e:?}"))
            };
            assert_eq!(cut, OopsCut { cut_ms: 2000, back_ms: 0 });
            assert_eq!(counts.delay_bytes.load(Ordering::Relaxed), 8, "header survives cut");

            // Even after t0 + 6s elapses, header must wait for next keyframe so Hub stays offline.
            delayed.send_at(vid_frame(6000, false, 2, 0), t0 + Duration::from_secs(6));
            assert!(!hub.live().borrow().on);

            delayed.send_at(vid_frame(7000, true, 3, 0), t0 + Duration::from_secs(7));
            delayed.send_at(vid_frame(13000, false, 3, 1), t0 + Duration::from_secs(13));
            assert!(hub.live().borrow().on);
            let sent = drain_sub(&mut sub);
            assert!(!sent.iter().any(|t| matches!(marker_of(t), Some(1 | 2 | 0xCC))));
            assert_eq!(marker_of(&sent[0]), None, "header first");
            assert_eq!(marker_of(&sent[1]), Some(3), "K_next first real tag");
        }

        #[test]
        fn oops_press_while_draining_and_end_during_cover() {
            let _guard = GLOBAL_OOPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let t0 = std::time::Instant::now();
            let cov = marker_cover(0);

            // Part A: stream ends during cover with empty held -> no dangling drain thread.
            {
                let (mut delayed, armed, _hub, _counts, gate, _sub) = armed_delayed(5, 0, Some(cov.clone()), false, t0);
                delayed.send_at(vid_frame(0, true, 1, 0), t0);
                delayed.send_at(vid_frame(6000, true, 1, 1), t0 + Duration::from_secs(6));
                let mut cancel = Vec::new();
                armed.lock().unwrap_or_else(|p| p.into_inner()).cut_at(t0 + Duration::from_secs(6), &mut cancel).ok();
                drop(delayed);
                assert!(!gate.is_running(), "empty queue on end during cover must not spawn drain");
            }

            // Part B: deterministic drain step during cover when K_next is in held.
            {
                let (mut delayed, armed, _hub, _counts, _gate, _sub) =
                    armed_delayed(5, 0, Some(cov.clone()), false, t0);
                delayed.send_at(vid_frame(0, true, 1, 0), t0);
                delayed.send_at(vid_frame(6000, true, 1, 1), t0 + Duration::from_secs(6));
                {
                    let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                    let mut cancel = Vec::new();
                    st.cut_at(t0 + Duration::from_millis(6100), &mut cancel).unwrap_or_else(|e| panic!("{e:?}"));
                }
                delayed.send_at(vid_frame(6500, true, 2, 0), t0 + Duration::from_millis(6500));
                delayed.send_at(vid_frame(6533, false, 2, 1), t0 + Duration::from_millis(6533));
                let mut drained = Vec::new();
                {
                    let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                    st.draining = true;
                    while let Some(wake) = st.next_drain_wakeup() {
                        let (out, _) = st.drain_step(wake);
                        drained.extend(out);
                    }
                }
                assert!(drained.iter().any(|t| marker_of(t) == Some(0xCC)));
                assert!(drained.iter().any(|t| marker_of(t) == Some(2)));
                assert_monotonic_by_track(&drained);
            }

            // Part C: oops() during live drain cancels drain gate cleanly.
            {
                let (mut delayed, armed, _hub, _counts, gate, _sub) = armed_delayed(30, 0, Some(cov), false, t0);
                // Its own list: other tests' outputs come and go in the shared one.
                let mut list = vec![OopsEntry::Armed(Arc::downgrade(&armed))];
                delayed.send_at(vid_frame(0, true, 1, 0), std::time::Instant::now());
                drop(delayed);
                assert!(gate.is_running());
                let mut gates = Vec::new();
                let res = oops_on(&mut list, std::time::Instant::now(), &mut gates)
                    .unwrap_or_else(|e| panic!("drain cut: {e:?}"));
                gates.iter().for_each(|g| g.cancel());
                assert_eq!(res.back_ms, 0);
                gate.wait_done();
                assert!(!gate.is_running());
                assert_eq!(oops_on(&mut list, std::time::Instant::now(), &mut Vec::new()), Err(OopsRefused::NotLive));
            }
        }

        #[test]
        fn oops_before_anything_is_on_air_keeps_late_sound_from_before_it_out() {
            let t0 = std::time::Instant::now();
            let (mut delayed, armed, _hub, _counts, _gate, mut sub) =
                armed_delayed(5, 0, Some(marker_cover(0)), false, t0);
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            for ms in (0..1_900u32).step_by(100) {
                delayed.send_at(vid_frame(ms, ms == 0, 99, 0), at(u64::from(ms)));
            }
            let mut cancel = Vec::new();
            let _ = armed.lock().unwrap_or_else(|p| p.into_inner()).cut_at(at(2_000), &mut cancel);
            // The new keyframe comes first, then sound that was made before the press.
            delayed.send_at(vid_frame(2_020, true, 1, 0), at(2_020));
            delayed.send_at(aud_frame(1_900, 0, 99, 0), at(2_050));
            for ms in (2_100..9_000u32).step_by(100) {
                delayed.send_at(vid_frame(ms, false, 1, 0), at(u64::from(ms)));
                delayed.send_at(aud_frame(ms, 0, 1, 0), at(u64::from(ms) + 5));
            }
            let sent = drain_sub(&mut sub);
            assert!(sent.iter().any(|t| marker_of(t) == Some(1)), "the stream goes on");
            assert!(sent.iter().all(|t| marker_of(t) != Some(99)), "nothing from before the press is sent");
        }

        #[test]
        fn oops_sends_the_qualities_in_time_order_when_one_encoder_is_slower() {
            let t0 = std::time::Instant::now();
            let (mut delayed, _armed, _hub, _counts, _gate, mut sub) =
                armed_delayed(5, 0, Some(marker_cover(0)), false, t0);
            let small = |ms: u32| Tag::Video { ms, body: vec![0x96, 0x03, b'a', b'v', b'c', b'1', 1, 0] };
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            delayed.send_at(vid_frame(0, true, 1, 0), at(0));
            // The small picture's encoder hands its frames over two frames before the main one's.
            for i in 1..200u32 {
                let ms = i * 33;
                delayed.send_at(small(ms + 66), at(u64::from(ms)));
                delayed.send_at(vid_frame(ms, false, 1, 0), at(u64::from(ms)));
                delayed.send_at(aud_frame(ms, 0, 1, 0), at(u64::from(ms)));
            }
            let sent: Vec<u32> = drain_sub(&mut sub).iter().filter(|t| !is_header(t)).map(oops::tag_ms).collect();
            assert!(sent.len() > 50, "{}", sent.len());
            assert!(sent.windows(2).all(|w| w[0] <= w[1]), "{sent:?}");
        }

        #[test]
        fn oops_keep_under_cap_sets_need_key_and_keeps_cover_until_next_keyframe() {
            let t0 = std::time::Instant::now();
            let cov = marker_cover(0);
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) = armed_delayed(5, 0, Some(cov), false, t0);
            delayed.set_cap(200);

            delayed.send_at(vid_frame(0, true, 1, 0), t0);
            delayed.send_at(vid_frame(6000, true, 1, 1), t0 + Duration::from_secs(6));
            {
                let mut cancel = Vec::new();
                armed
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cut_at(t0 + Duration::from_secs(6), &mut cancel)
                    .unwrap_or_else(|e| panic!("{e:?}"));
            }
            // Send K_1 then an oversized P-frame exceeding 200 bytes so keep_under_cap drops [K_1, P_1] and sets need_key.
            delayed.send_at(vid_frame(6500, true, 2, 0), t0 + Duration::from_millis(6500));
            let big_p = Tag::Video {
                ms: 6533,
                body: {
                    let mut b = vec![0x27, 1, 0, 0, 0, 2, 1];
                    b.resize(260, 0xAB);
                    b
                },
            };
            delayed.send_at(big_p, t0 + Duration::from_millis(6533));
            // Subsequent P-frame (marker 2) must be rejected by need_key instead of sneaking into held.
            delayed.send_at(vid_frame(6600, false, 2, 2), t0 + Duration::from_millis(6600));
            // Advance past K_1's would-be return time: cover must keep running cleanly.
            delayed.send_at(vid_frame(12000, true, 3, 0), t0 + Duration::from_secs(12));
            for s in 13..=18u64 {
                delayed.send_at(vid_frame((s * 1000) as u32, false, 3, s as u8), t0 + Duration::from_secs(s));
            }
            let sent = drain_sub(&mut sub);
            assert!(!sent.iter().any(|t| marker_of(t) == Some(2)));
            let first_real = sent
                .iter()
                .skip_while(|t| marker_of(t) != Some(0xCC))
                .find(|t| !is_header(t) && marker_of(t) != Some(0xCC))
                .unwrap_or_else(|| panic!("expected keyframe after cover"));
            assert!(is_keyframe(first_real));
            assert_eq!(marker_of(first_real), Some(3));
        }

        #[test]
        fn oops_off_keeps_output_and_bframes_identical_while_oops_on_disables_bframes() {
            let hub_a = Hub::new();
            let hub_b = Hub::new();
            let mut sub_a = hub_a.subscribe();
            let mut sub_b = hub_b.subscribe();
            let (ba, bb) = (Arc::new(Begin::default()), Arc::new(Begin::default()));
            ba.set(|h| h.start());
            bb.set(|h| h.start());
            let mut da =
                Delayed::new(hub_a, Arc::new(Counts::default()), Duration::ZERO, Arc::new(DrainGate::default()), ba);
            let mut db =
                Delayed::new(hub_b, Arc::new(Counts::default()), Duration::ZERO, Arc::new(DrainGate::default()), bb);
            let tags = vec![vid_hdr(1), aud_hdr(0), vid_frame(0, true, 1, 0), aud_frame(20, 0, 1, 1)];
            for t in &tags {
                da.send(t.clone());
                db.send(t.clone());
            }
            assert_eq!(drain_sub(&mut sub_a), drain_sub(&mut sub_b));

            // Config checks via OwnStream::drawn (if engine available).
            let doc = serde_json::json!({ "sources": [], "current_scene": "Main", "scenes": { "Main": [] } });
            if let Ok(shared) = Shared::open_at(crate::Canvas { width: 320, height: 180, fps: 30 }, &doc) {
                let mut enc = EncodeSettings::with_encoder("com.apple.videotoolbox.videoencoder.ave.avc");
                enc.bframes = true;
                let too_short = Drawing {
                    send_to: None,
                    hub: Some(Hub::new()),
                    fps: Some(30),
                    record: None,
                    encode: &enc,
                    tracks: &[1],
                    delay_s: 4,
                    oops: true,
                    vertical: false,
                    replay: None,
                    solo: None,
                    video_tracks: &[],
                };
                assert!(OwnStream::drawn(shared.clone(), &doc, too_short).is_err());

                if cfg!(target_os = "macos") && std::env::var("FERROCAST_AV_ENCODER").as_deref() != Ok("ffmpeg") {
                    let off = Drawing {
                        send_to: None,
                        hub: Some(Hub::new()),
                        fps: Some(30),
                        record: None,
                        encode: &enc,
                        tracks: &[1],
                        delay_s: 5,
                        oops: false,
                        vertical: false,
                        replay: None,
                        solo: None,
                        video_tracks: &[],
                    };
                    if let Ok(s_off) = OwnStream::drawn(shared.clone(), &doc, off) {
                        assert!(
                            s_off.drawn.as_ref().is_some_and(|d| d
                                .video
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .bframes)
                        );
                        // Reshape with bframes=false keeps Stored Drawn.video in sync for shared recordings.
                        let no_bf = EncodeSettings { bframes: false, ..enc.clone() };
                        if s_off.reshape(&no_bf, 30).is_ok() {
                            assert!(
                                s_off.drawn.as_ref().is_some_and(|d| !d
                                    .video
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .bframes)
                            );
                        }
                        drop(s_off);
                    }
                    let on = Drawing {
                        send_to: None,
                        hub: Some(Hub::new()),
                        fps: Some(30),
                        record: None,
                        encode: &enc,
                        tracks: &[1],
                        delay_s: 5,
                        oops: true,
                        vertical: false,
                        replay: None,
                        solo: None,
                        video_tracks: &[],
                    };
                    if let Ok(s_on) = OwnStream::drawn(shared, &doc, on) {
                        assert!(
                            s_on.drawn.as_ref().is_some_and(|d| !d
                                .video
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .bframes)
                        );
                        drop(s_on);
                    }
                }
            }
        }

        #[test]
        fn second_bitrate_change_while_a_cover_is_made_makes_another() {
            let t0 = std::time::Instant::now();
            let (_delayed, armed, _hub, _counts, _gate, _sub) = armed_delayed(5, 0, Some(marker_cover(0)), false, t0);
            // Straight to the state, so no real cover is made in the background.
            let send = |t: Tag| armed.lock().unwrap_or_else(|p| p.into_inner()).send_at(t, t0);
            let header = |n: u8| Tag::Video { ms: 0, body: vec![0x17, 0x00, 0, 0, 0, 1, 2, n] };
            let cover = |n: u8| {
                let mut c = marker_cover(0);
                c.video_header = vec![0x17, 0x00, 0, 0, 0, 1, 2, n];
                c
            };
            let kbps = |kbps: u32| {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(c) = st.cover_cfg.as_mut() {
                    c.video.bitrate_kbps = kbps;
                }
            };
            armed.lock().unwrap_or_else(|p| p.into_inner()).cover_cfg = Some(CoverCfg {
                video: VideoConfig {
                    codec: VideoCodec::H264,
                    input: ferrocore::video::PixelFormat::Nv12,
                    width: 320,
                    height: 180,
                    fps_num: 30,
                    fps_den: 1,
                    bitrate_kbps: 4000,
                    rate: ferrocore::video::RateControl::Cbr,
                    keyframe_secs: 2,
                    software: true,
                    profile: ferrocore::video::H264Profile::High,
                    bframes: false,
                    preset: None,
                    tune: None,
                },
                audio: AudioConfig { sample_rate: 48_000, channels: 2, bitrate_kbps: 160 },
                extra_audio_tracks: 0,
                video_tracks: Vec::new(),
            });
            kbps(3000);
            assert!(send(header(7)).rebuild.is_some(), "the first change asks for a new cover");
            kbps(2000);
            assert!(send(header(8)).rebuild.is_none(), "one is being made already");

            let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
            let gen_before = st.cover_gen;
            let (cfg, epoch, _) = st.cover_made(cover(7), 3000).expect("made for the bitrate before: make another");
            assert_eq!((cfg.video.bitrate_kbps, epoch), (2000, gen_before.wrapping_add(1)));
            assert!(st.cover_made(cover(8), 2000).is_none());
            assert!(st.oops.fits_stream());
            // Doesn't fit though nothing changed since: another would come out the same.
            assert!(st.cover_made(cover(9), 2000).is_none());
        }

        #[test]
        fn global_oops_reaches_multiple_outputs_and_reports_refused_states() {
            let _guard = GLOBAL_OOPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let t0 = std::time::Instant::now();
            // Isolated output list cannot race parallel OwnStream tests in the same test binary.
            let mut list = Vec::new();
            let mut cancel = Vec::new();
            assert_eq!(oops_on(&mut list, t0, &mut cancel), Err(OopsRefused::NotLive));
            assert!(!oops_state_on(&mut list, t0).armed);

            let unarmed = Arc::new(());
            list.push(OopsEntry::Unarmed(Arc::downgrade(&unarmed)));
            assert_eq!(oops_on(&mut list, t0, &mut cancel), Err(OopsRefused::NotArmed));
            drop(unarmed);
            assert_eq!(oops_on(&mut list, t0, &mut cancel), Err(OopsRefused::NotLive));

            let cov = marker_cover(0);
            let (mut d1, a1, _h1, c1, _g1, _s1) = armed_delayed(5, 0, Some(cov.clone()), false, t0);
            let (mut d2, a2, _h2, c2, _g2, _s2) = armed_delayed(5, 0, Some(cov.clone()), false, t0);
            list.push(OopsEntry::Armed(Arc::downgrade(&a1)));
            list.push(OopsEntry::Armed(Arc::downgrade(&a2)));

            d1.send_at(vid_frame(0, true, 1, 0), t0);
            d2.send_at(vid_frame(0, true, 1, 0), t0);
            d1.send_at(vid_frame(6000, true, 1, 1), t0 + Duration::from_secs(6));
            d2.send_at(vid_frame(6000, true, 1, 1), t0 + Duration::from_secs(6));

            // If output 2 has a cover build error, press refuses cleanly without cutting output 1.
            a2.lock().unwrap_or_else(|p| p.into_inner()).oops.set_cover_error("cover failed".into());
            let st_err = oops_state_on(&mut list, t0 + Duration::from_secs(6));
            assert!(st_err.armed && !st_err.ready && st_err.why_not_ready.is_some());
            assert_eq!(oops_on(&mut list, t0 + Duration::from_secs(6), &mut cancel), Err(OopsRefused::NotArmed));
            assert!(c1.delay_bytes.load(Ordering::Relaxed) > 0);

            // Clear error on output 2 -> both ready, single oops() cuts both simultaneously.
            a2.lock().unwrap_or_else(|p| p.into_inner()).oops.set_cover(cov);

            // A third stream without Oops would go on showing it: refused, and said beforehand.
            let plain = Arc::new(());
            list.push(OopsEntry::Unarmed(Arc::downgrade(&plain)));
            let mixed = oops_state_on(&mut list, t0 + Duration::from_secs(6));
            assert!(mixed.armed && !mixed.ready && mixed.why_not_ready.is_some());
            assert_eq!(oops_on(&mut list, t0 + Duration::from_secs(6), &mut cancel), Err(OopsRefused::NotArmed));
            assert!(c1.delay_bytes.load(Ordering::Relaxed) > 0);
            drop(plain);
            d1.send_at(vid_frame(7000, true, 2, 0), t0 + Duration::from_secs(7));
            d2.send_at(vid_frame(7500, true, 2, 0), t0 + Duration::from_millis(7500));
            let st_ok = oops_state_on(&mut list, t0 + Duration::from_secs(8));
            assert!(st_ok.armed && st_ok.ready && st_ok.why_not_ready.is_none());

            let cut = oops_on(&mut list, t0 + Duration::from_secs(8), &mut cancel)
                .unwrap_or_else(|e| panic!("cut both: {e:?}"));
            assert!(cut.cut_ms >= 1000 && cut.back_ms > 0);
            assert_eq!(c1.delay_bytes.load(Ordering::Relaxed), 0, "output 1 cut");
            assert_eq!(c2.delay_bytes.load(Ordering::Relaxed), 0, "output 2 cut");
            let st_after = oops_state_on(&mut list, t0 + Duration::from_secs(8));
            assert!(st_after.back_ms > 0);

            // Also smoke-test the public crate::oops_state() / crate::oops() wrapper via `oops_outputs`.
            register_armed(&a1);
            register_armed(&a2);
            let st_pub = crate::oops_state();
            assert!(st_pub.armed && st_pub.ready);
            let cut_pub = crate::oops().unwrap_or_else(|e| panic!("public oops(): {e:?}"));
            assert_eq!(cut_pub.cut_ms, 0);

            drop(d1);
            drop(d2);
            assert_eq!(oops_on(&mut list, t0 + Duration::from_secs(8), &mut cancel), Err(OopsRefused::NotLive));

            // Unarmed delayed stream retains registration until its draining tail finishes or cancels.
            let tok = Arc::new(());
            let mut unarmed_list = vec![OopsEntry::Unarmed(Arc::downgrade(&tok))];
            let u_hub = Hub::new();
            let u_begin = Arc::new(Begin::default());
            u_begin.set(|h| h.start());
            let u_gate = Arc::new(DrainGate::default());
            let mut u_delay =
                Delayed::new(u_hub, Arc::new(Counts::default()), Duration::from_secs(30), u_gate.clone(), u_begin);
            u_delay.live_token = Some(tok);
            u_delay.send(vid_frame(0, true, 1, 0));
            drop(u_delay);
            assert!(u_gate.is_running());
            assert_eq!(
                oops_on(&mut unarmed_list, std::time::Instant::now(), &mut cancel),
                Err(OopsRefused::NotArmed),
                "unarmed tail must remain registered while draining"
            );
            u_gate.cancel();
            u_gate.wait_done();
            for _ in 0..100 {
                if oops_on(&mut unarmed_list, std::time::Instant::now(), &mut cancel) == Err(OopsRefused::NotLive) {
                    break;
                }
                std::thread::yield_now();
            }
            assert_eq!(oops_on(&mut unarmed_list, std::time::Instant::now(), &mut cancel), Err(OopsRefused::NotLive));
        }

        #[test]
        fn discard_delay_ms_returns_cancelled_tail_ms_without_double_counting() {
            let hub = Hub::new();
            let begin = Arc::new(Begin::default());
            begin.set(|h| h.start());
            let gate = Arc::new(DrainGate::default());
            let mut delay =
                Delayed::new(hub, Arc::new(Counts::default()), Duration::from_secs(30), gate.clone(), begin);
            delay.send(vid_frame(0, true, 1, 0));
            drop(delay);
            assert!(gate.is_running());

            let mut local_drains = vec![Arc::downgrade(&gate)];
            let cut_ms = super::super::discard_drains_in(&mut local_drains, std::time::Instant::now());
            assert!((25_000..=30_500).contains(&cut_ms), "expected ~30s discarded tail, got {cut_ms}ms");
            assert_eq!(
                super::super::discard_drains_in(&mut local_drains, std::time::Instant::now()),
                0,
                "cancelling already-cancelled drain must not double-cut"
            );
            gate.wait_done();
        }

        #[test]
        fn watch_size_fits_canvas_even_never_upscales() {
            assert_eq!(super::super::watch_size(1920, 1080), (960, 540));
            assert_eq!(super::super::watch_size(3840, 2160), (960, 540));
            assert_eq!(super::super::watch_size(1280, 720), (960, 540));
            assert_eq!(super::super::watch_size(1080, 1920), (304, 540));
            assert_eq!(super::super::watch_size(800, 600), (720, 540));
            assert_eq!(super::super::watch_size(640, 360), (640, 360));
            assert_eq!(super::super::watch_size(321, 181), (320, 180));
            assert_eq!(super::super::watch_size(1001, 501), (960, 480));
            for (cw, ch) in [(1920, 1080), (1080, 1920), (1280, 800), (640, 480), (480, 854), (320, 240)] {
                let (w, h) = super::super::watch_size(cw, ch);
                assert!(w <= 960 && h <= 540, "{cw}x{ch} -> {w}x{h}");
                assert!(w <= cw && h <= ch, "never upscale {cw}x{ch} -> {w}x{h}");
                assert_eq!((w % 2, h % 2), (0, 0), "even dims {w}x{h}");
            }
        }

        #[test]
        fn watch_fps_divisor_caps_at_30() {
            for fps in [15, 24, 25, 30, 48, 50, 60, 120, 144] {
                let d = super::super::watch_fps_divisor(fps);
                assert!(fps / d <= 30 && d >= 1, "fps={fps} d={d}");
            }
            assert_eq!(super::super::watch_fps_divisor(60), 2);
            assert_eq!(super::super::watch_fps_divisor(50), 2);
            assert_eq!(super::super::watch_fps_divisor(30), 1);
            assert_eq!(super::super::watch_fps_divisor(24), 1);
        }

        #[derive(Debug, Clone)]
        struct RtmpTag {
            video: bool,
            ts: u32,
            data: Vec<u8>,
        }

        fn write_sine_wav(path: &std::path::Path, sample_rate: u32, secs: u32) {
            let channels: u16 = 2;
            let frames = sample_rate * secs;
            let data_bytes = frames * u32::from(channels) * 2;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&channels.to_le_bytes());
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
            wav.extend_from_slice(&(channels * 2).to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for n in 0..frames {
                let s = ((f64::from(n) * 2.0 * std::f64::consts::PI * 600.0 / f64::from(sample_rate)).sin() * 12000.0)
                    as i16;
                let bytes = s.to_le_bytes();
                wav.extend_from_slice(&bytes);
                wav.extend_from_slice(&bytes);
            }
            std::fs::write(path, wav).unwrap_or_else(|e| panic!("write wav: {e}"));
        }

        type FakeRtmpServer = (u16, Arc<Mutex<Vec<RtmpTag>>>, Arc<AtomicBool>, JoinHandle<()>);

        fn spawn_fake_rtmp_server() -> FakeRtmpServer {
            use rml_rtmp::handshake::{Handshake, HandshakeProcessResult, PeerType};
            use rml_rtmp::sessions::{ServerSession, ServerSessionConfig, ServerSessionEvent, ServerSessionResult};
            use std::io::{Read, Write};
            use std::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("bind fake rtmp: {e}"));
            let port = listener.local_addr().unwrap_or_else(|e| panic!("local_addr: {e}")).port();
            let tags = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let tags_bg = tags.clone();
            let stop_bg = stop.clone();
            let handle = std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let mut sock = loop {
                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                };
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
                let mut hs = Handshake::new(PeerType::Server);
                let mut buf = vec![0u8; 65536];
                let rest = loop {
                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    match sock.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => match hs.process_bytes(&buf[..n]) {
                            Ok(HandshakeProcessResult::InProgress { response_bytes }) => {
                                if sock.write_all(&response_bytes).is_err() {
                                    return;
                                }
                            }
                            Ok(HandshakeProcessResult::Completed { response_bytes, remaining_bytes }) => {
                                if sock.write_all(&response_bytes).is_err() {
                                    return;
                                }
                                break remaining_bytes;
                            }
                            Err(_) => return,
                        },
                        Err(ref e)
                            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                        Err(_) => return,
                    }
                };
                let Ok((mut s, mut queue)) = ServerSession::new(ServerSessionConfig::new()) else {
                    return;
                };
                if let Ok(more) = s.handle_input(&rest) {
                    queue.extend(more);
                }
                loop {
                    while !queue.is_empty() {
                        for r in std::mem::take(&mut queue) {
                            match r {
                                ServerSessionResult::OutboundResponse(p) => {
                                    if sock.write_all(&p.bytes).is_err() {
                                        return;
                                    }
                                }
                                ServerSessionResult::RaisedEvent(ev) => match ev {
                                    ServerSessionEvent::ConnectionRequested { request_id, .. }
                                    | ServerSessionEvent::PublishStreamRequested { request_id, .. } => {
                                        if let Ok(more) = s.accept_request(request_id) {
                                            queue.extend(more);
                                        }
                                    }
                                    ServerSessionEvent::VideoDataReceived { data, timestamp, .. } => {
                                        tags_bg.lock().unwrap_or_else(|p| p.into_inner()).push(RtmpTag {
                                            video: true,
                                            ts: timestamp.value,
                                            data: data.to_vec(),
                                        });
                                    }
                                    ServerSessionEvent::AudioDataReceived { data, timestamp, .. } => {
                                        tags_bg.lock().unwrap_or_else(|p| p.into_inner()).push(RtmpTag {
                                            video: false,
                                            ts: timestamp.value,
                                            data: data.to_vec(),
                                        });
                                    }
                                    _ => {}
                                },
                                ServerSessionResult::UnhandleableMessageReceived(_) => {}
                            }
                        }
                    }
                    if stop_bg.load(Ordering::Acquire) {
                        return;
                    }
                    match sock.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => {
                            if let Ok(more) = s.handle_input(&buf[..n]) {
                                queue.extend(more);
                            }
                        }
                        Err(ref e)
                            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                        Err(_) => return,
                    }
                }
            });
            (port, tags, stop, handle)
        }

        #[test]
        fn oops_fake_rtmp_server_measures_audio_joins_without_gap_or_overlap() {
            let _guard = GLOBAL_OOPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if !(cfg!(target_os = "macos") || ferrocore::ffenc::h264_encoder().is_some()) {
                return;
            }
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
            let wav = dir.path().join("tone.wav");
            write_sine_wav(&wav, 48_000, 20);

            let stage = crate::stage::Stage::new(crate::Canvas { width: 320, height: 180, fps: 30 }, "Main")
                .unwrap_or_else(|e| panic!("stage: {e}"));
            if stage.engine().is_err() {
                return;
            }
            if let Ok(shared) = stage.engine() {
                let _ = shared.engine.set_monitoring(false, None);
            }
            stage
                .add_source("Main", "color_source_v3", "Back", &serde_json::json!({ "color": 0xFF22_66CCu32 }), false)
                .unwrap_or_else(|e| panic!("color: {e}"));
            stage
                .add_source(
                    "Main",
                    "ffmpeg_source",
                    "Tone",
                    &serde_json::json!({ "local_file": wav.display().to_string(), "looping": true }),
                    false,
                )
                .unwrap_or_else(|e| panic!("tone: {e}"));

            let (port, tags, stop, srv) = spawn_fake_rtmp_server();
            let enc_id =
                if cfg!(target_os = "macos") { "com.apple.videotoolbox.videoencoder.ave.avc" } else { "obs_x264" };
            let settings = StreamSettings {
                encode: EncodeSettings { video_kbps: 1200, ..EncodeSettings::with_encoder(enc_id) },
                reconnect: None,
                delay_s: 5,
                oops: true,
                vod_track: None,
                own_encoder: true,
                video_tracks: Vec::new(),
            };
            let stream = stage
                .stream(&format!("rtmp://127.0.0.1:{port}/live"), "key", &settings)
                .unwrap_or_else(|e| panic!("stream: {e}"));

            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            let mut ready_and_live = false;
            while std::time::Instant::now() < deadline {
                let audio_count = tags
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .filter(|t| !t.video && !ferrocast_golive::flv::audio_is_header(&t.data))
                    .count();
                if crate::oops_state().ready && audio_count >= 80 {
                    ready_and_live = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(ready_and_live, "stream did not become ready with live audio: {:?}", crate::oops_state());

            let cut = crate::oops().unwrap_or_else(|e| panic!("oops failed: {e:?}"));
            assert!(cut.cut_ms > 0 && cut.back_ms > 0, "unexpected cut: {cut:?}");

            // Wait until cover starts and ends, then collect ~1.5s of post-cover audio.
            let mut saw_cover = false;
            let mut post_cover_at: Option<std::time::Instant> = None;
            let deadline2 = std::time::Instant::now() + Duration::from_secs(16);
            while std::time::Instant::now() < deadline2 {
                if crate::oops_covering() {
                    saw_cover = true;
                } else if saw_cover && post_cover_at.is_none() {
                    post_cover_at = Some(std::time::Instant::now());
                }
                if post_cover_at.is_some_and(|at| at.elapsed() >= Duration::from_millis(1500)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(saw_cover && post_cover_at.is_some(), "cover never started and finished");

            stream.abort_without_drain();
            drop(stream);
            drop(stage);
            stop.store(true, Ordering::Release);
            let _ = srv.join();

            let captured = tags.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let coded_audio: Vec<(u32, &[u8])> = captured
                .iter()
                .filter(|t| !t.video && !ferrocast_golive::flv::audio_is_header(&t.data))
                .map(|t| (t.ts, t.data.as_slice()))
                .collect();
            assert!(coded_audio.len() > 200, "too few coded audio packets: {}", coded_audio.len());

            // Identify the cover silence run: the longest contiguous run of identical silent AAC frames.
            let mut best_run = (0usize, 0usize);
            let mut cur_start = 0usize;
            for i in 1..coded_audio.len() {
                if coded_audio[i].1 == coded_audio[cur_start].1 {
                    let len = i + 1 - cur_start;
                    if len > best_run.1 {
                        best_run = (cur_start, len);
                    }
                } else {
                    cur_start = i;
                }
            }
            assert!(best_run.1 >= 50, "could not locate cover silence run: {best_run:?}");
            let cover_start = best_run.0;
            let cover_end = best_run.0 + best_run.1;

            let join1_pre = coded_audio[cover_start - 1].0;
            let join1_cov = coded_audio[cover_start].0;
            let join2_cov = coded_audio[cover_end - 1].0;
            let join2_post = coded_audio[cover_end].0;
            let dt_join1 = join1_cov as i64 - join1_pre as i64;
            let dt_join2 = join2_post as i64 - join2_cov as i64;
            let dts: Vec<i64> = coded_audio.windows(2).map(|w| w[1].0 as i64 - w[0].0 as i64).collect();
            let min_dt = *dts.iter().min().unwrap_or(&0);
            let max_dt = *dts.iter().max().unwrap_or(&0);
            eprintln!(
                "MEASURED AUDIO JOINS: total_frames={}, cover_range={}..{}, join1={}->{} (dt={}ms), join2={}->{} (dt={}ms), min_dt={}ms, max_dt={}ms",
                coded_audio.len(),
                cover_start,
                cover_end,
                join1_pre,
                join1_cov,
                dt_join1,
                join2_cov,
                join2_post,
                dt_join2,
                min_dt,
                max_dt,
            );
            for (idx, (ts, data)) in coded_audio
                .iter()
                .enumerate()
                .take((cover_start + 3).min(coded_audio.len()))
                .skip(cover_start.saturating_sub(3))
            {
                eprintln!("  join1[{idx}] ts={ts} len={}", data.len());
            }
            for (idx, (ts, data)) in coded_audio
                .iter()
                .enumerate()
                .take((cover_end + 3).min(coded_audio.len()))
                .skip(cover_end.saturating_sub(3))
            {
                eprintln!("  join2[{idx}] ts={ts} len={}", data.len());
            }
            let video_near = |lo: u32, hi: u32| -> Vec<(u32, usize, bool)> {
                captured
                    .iter()
                    .filter(|t| t.video && t.ts >= lo && t.ts <= hi)
                    .map(|t| (t.ts, t.data.len(), ferrocast_golive::flv::video_is_header(&t.data)))
                    .collect()
            };
            eprintln!("  video around join1: {:?}", video_near(join1_pre.saturating_sub(150), join1_cov + 200));
            eprintln!("  video around join2: {:?}", video_near(join2_cov.saturating_sub(150), join2_post + 200));

            // Every 1024-sample AAC frame at 48 kHz is 21.333... ms -> consecutive FLV ms deltas must be 21 or 22 ms.
            assert!(
                dts.iter().all(|&d| (21..=22).contains(&d)),
                "audio timestamp discontinuity/overlap: join1 dt={dt_join1}ms, join2 dt={dt_join2}ms, min={min_dt}ms, max={max_dt}ms"
            );

            // Picture and sound must stay in step at both joins (no ~150ms A/V skew).
            let first_cov_vid = captured
                .iter()
                .find(|t| {
                    t.video && !ferrocast_golive::flv::video_is_header(&t.data) && t.ts >= join1_cov.saturating_sub(35)
                })
                .map(|t| t.ts)
                .unwrap_or_else(|| panic!("no picture at the cover's first sound"));
            let first_post_vid = captured
                .iter()
                .find(|t| t.video && !ferrocast_golive::flv::video_is_header(&t.data) && t.ts >= join2_cov)
                .map(|t| t.ts)
                .unwrap_or_else(|| panic!("no picture where the stream comes back"));
            assert!(
                join1_cov.abs_diff(first_cov_vid) <= 35,
                "join1 picture/sound drifted apart: audio={join1_cov}, video={first_cov_vid}"
            );
            assert!(
                join2_post.abs_diff(first_post_vid) <= 35,
                "join2 picture/sound drifted apart: audio={join2_post}, video={first_post_vid}"
            );
        }

        #[test]
        fn oops_stays_usable_during_and_after_quality_reshape_while_live() {
            let _guard = GLOBAL_OOPS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            if !(cfg!(target_os = "macos") || ferrocore::ffenc::h264_encoder().is_some()) {
                return;
            }
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
            let wav = dir.path().join("tone.wav");
            write_sine_wav(&wav, 48_000, 30);

            let stage = crate::stage::Stage::new(crate::Canvas { width: 640, height: 360, fps: 30 }, "Main")
                .unwrap_or_else(|e| panic!("stage: {e}"));
            if stage.engine().is_err() {
                return;
            }
            if let Ok(shared) = stage.engine() {
                let _ = shared.engine.set_monitoring(false, None);
            }
            stage
                .add_source("Main", "color_source_v3", "Back", &serde_json::json!({ "color": 0xFF22_66CCu32 }), false)
                .unwrap_or_else(|e| panic!("color: {e}"));
            stage
                .add_source(
                    "Main",
                    "ffmpeg_source",
                    "Tone",
                    &serde_json::json!({ "local_file": wav.display().to_string(), "looping": true }),
                    false,
                )
                .unwrap_or_else(|e| panic!("tone: {e}"));

            let (port, tags, stop, srv) = spawn_fake_rtmp_server();
            let enc_id =
                if cfg!(target_os = "macos") { "com.apple.videotoolbox.videoencoder.ave.avc" } else { "obs_x264" };
            let settings = StreamSettings {
                encode: EncodeSettings { video_kbps: 1800, ..EncodeSettings::with_encoder(enc_id) },
                reconnect: None,
                delay_s: 5,
                oops: true,
                vod_track: None,
                own_encoder: true,
                video_tracks: Vec::new(),
            };
            let stream = stage
                .stream(&format!("rtmp://127.0.0.1:{port}/live"), "key", &settings)
                .unwrap_or_else(|e| panic!("stream: {e}"));

            let deadline = std::time::Instant::now() + Duration::from_secs(12);
            let mut ready_and_live = false;
            while std::time::Instant::now() < deadline {
                let video_count = tags
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .filter(|t| t.video && !ferrocast_golive::flv::video_is_header(&t.data))
                    .count();
                if crate::oops_state().ready && video_count >= 15 {
                    ready_and_live = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(ready_and_live, "stream did not become ready: {:?}", crate::oops_state());

            // Change stream quality while live (scale 640x360 -> 320x180, bitrate 1800 -> 900).
            let reshaped_enc = EncodeSettings { scale: Some((320, 180)), video_kbps: 900, ..settings.encode.clone() };
            stream.reshape(&reshaped_enc, 30).unwrap_or_else(|e| panic!("reshape: {e}"));

            // Observe oops_state across the immediate post-reshape window (both cover build & header change).
            let mut saw_not_ready = None;
            for _ in 0..40 {
                let st = crate::oops_state();
                if !st.ready {
                    saw_not_ready = Some(st);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(saw_not_ready.is_none(), "Oops became unavailable after live quality change: {saw_not_ready:?}");
            let cut = crate::oops().unwrap_or_else(|e| panic!("Oops refused right after quality change: {e:?}"));
            assert!(cut.cut_ms > 0 && cut.back_ms > 0);

            // Wait until the cover finishes and the reshaped 320x180 stream is on air.
            let mut saw_cover = false;
            let mut saw_reshaped_hdr = false;
            let deadline2 = std::time::Instant::now() + Duration::from_secs(16);
            while std::time::Instant::now() < deadline2 {
                if crate::oops_covering() {
                    saw_cover = true;
                } else if saw_cover {
                    let has_320 = tags.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|t| {
                        t.video
                            && ferrocast_golive::flv::video_is_header(&t.data)
                            && ferrocast_golive::flv::avcc_sps_dimensions(&t.data) == Some((320, 180))
                    });
                    if has_320 && crate::oops_state().ready {
                        saw_reshaped_hdr = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(saw_cover && saw_reshaped_hdr, "reshaped stream did not resume cleanly: {:?}", crate::oops_state());

            // Pressing Oops again on the reshaped quality succeeds immediately.
            let cut2 = crate::oops().unwrap_or_else(|e| panic!("second Oops after reshape failed: {e:?}"));
            assert!(cut2.back_ms > 0);

            stream.abort_without_drain();
            drop(stream);
            drop(stage);
            stop.store(true, Ordering::Release);
            let _ = srv.join();

            let captured = tags.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let sps_sizes: Vec<(u32, u32)> = captured
                .iter()
                .filter(|t| t.video && ferrocast_golive::flv::video_is_header(&t.data))
                .filter_map(|t| ferrocast_golive::flv::avcc_sps_dimensions(&t.data))
                .collect();
            assert_eq!(sps_sizes.first().copied(), Some((640, 360)));
            assert!(sps_sizes.contains(&(320, 180)), "missing reshaped SPS: {sps_sizes:?}");
            let coded_audio_ts: Vec<u32> = captured
                .iter()
                .filter(|t| !t.video && !ferrocast_golive::flv::audio_is_header(&t.data))
                .map(|t| t.ts)
                .collect();
            assert!(
                coded_audio_ts.windows(2).all(|w| (21..=22).contains(&(w[1] - w[0]))),
                "audio gap/overlap across reshape+oops: {:?}",
                coded_audio_ts.windows(2).map(|w| w[1] - w[0]).filter(|&d| !(21..=22).contains(&d)).collect::<Vec<_>>()
            );
        }

        #[test]
        fn oops_delayed_aligns_lagging_audio_and_joins_without_hole() {
            let t0 = std::time::Instant::now();
            let mut cov = marker_cover(0);
            cov.audio[0].header = vec![0xAF, 0x00, 0x11, 0x90];
            cov.audio[0].sample_rate = 48_000;
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) =
                armed_delayed(5, 0, Some(cov.clone()), false, t0);
            {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                st.oops.on_header(&Tag::Audio { ms: 0, body: cov.audio[0].header.clone() });
                let mut c = cov;
                c.audio[0].header = vec![0xAF, 0x00, 0x11, 0x90];
                st.oops.set_cover(c);
            }
            let vid =
                |ms: u32, key: bool, m: u8| Tag::Video { ms, body: vec![if key { 0x17 } else { 0x27 }, 1, 0, 0, 0, m] };
            let aud = |ms: u32, m: u8| Tag::Audio { ms, body: vec![0xAF, 0x01, m] };

            // 30 fps video, and 48 kHz audio that comes 150 ms late, in the order they arrive.
            let feed = |delayed: &mut Delayed, from: u32, to: u32, key_marker: u8, marker: u8| {
                let video = (from..=to)
                    .step_by(33)
                    .map(|ms| (ms, vid(ms, ms == from, if ms == from { key_marker } else { marker })));
                let audio = (0u64..)
                    .map(|k| ((k * 1024 * 1000) / 48_000) as u32)
                    .skip_while(|ms| ms + 150 < from)
                    .take_while(|ms| ms + 150 <= to)
                    .map(|ms| (ms + 150, aud(ms, marker)));
                let mut all: Vec<(u32, Tag)> = video.chain(audio).collect();
                all.sort_by_key(|(at, _)| *at);
                for (at, tag) in all {
                    delayed.send_at(tag, t0 + Duration::from_millis(u64::from(at)));
                }
            };
            feed(&mut delayed, 0, 6_500, 1, 1);
            // Cut at t0 + 6600ms (around 1600ms sent to air), hiding 1600..6600 (`m=99`).
            let cut_at = t0 + Duration::from_millis(6_600);
            delayed.send_at(vid(6600, false, 99), cut_at);
            let cut = {
                let mut cancel = Vec::new();
                armed.lock().unwrap_or_else(|p| p.into_inner()).cut_at(cut_at, &mut cancel)
            };
            assert!(cut.is_ok(), "cut refused: {cut:?}");

            // The next keyframe comes at 8000 ms; on until it is well past the return.
            feed(&mut delayed, 8_000, 15_000, 2, 3);
            let sent = drain_sub(&mut sub);
            assert!(sent.iter().all(|t| marker_of(t) != Some(99)), "hidden tag must never leave Delayed");
            let audio_ts: Vec<u32> = sent
                .iter()
                .filter(|t| !is_header(t))
                .filter_map(|t| match t {
                    Tag::Audio { ms, .. } => Some(*ms),
                    Tag::Video { .. } => None,
                })
                .collect();
            // The stream's own sound, then the cover's, then the stream's again: once each.
            let mut parts: Vec<u8> = sent
                .iter()
                .filter(|t| !is_header(t))
                .filter_map(|t| match t {
                    Tag::Audio { body, .. } => Some(body[2]),
                    Tag::Video { .. } => None,
                })
                .collect();
            parts.dedup();
            assert_eq!(parts, [1, 0xCC, 3]);
            for w in audio_ts.windows(2) {
                let dt = oops::tag_ms(&Tag::Audio { ms: w[1], body: Vec::new() })
                    .wrapping_sub(oops::tag_ms(&Tag::Audio { ms: w[0], body: Vec::new() }));
                assert!((21..=22).contains(&dt), "audio discontinuity: {} -> {} (dt={dt}ms)", w[0], w[1]);
            }
        }

        #[test]
        fn oops_reshape_cut_keeps_on_air_cover_and_excludes_hidden_frames() {
            let t0 = std::time::Instant::now();
            let cov1 = marker_cover(0);
            let mut cov2 = cov1.clone();
            cov2.video_header = vec![0x17, 0x00, 0, 0, 0, 1, 2, 9];
            let (mut delayed, armed, _hub, _counts, _drain, mut sub) = armed_delayed(5, 0, Some(cov1), false, t0);

            // Live stream goes on air with H1.
            delayed.send_at(vid_frame(0, true, 1, 0), t0);
            delayed.send_at(vid_frame(6000, true, 2, 1), t0 + Duration::from_secs(6));

            // Reshape begins building cov2 while H2 + hidden frame (marker=99) enter held BEFORE cov2 finishes!
            {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                st.oops.begin_cover_build(Duration::from_secs(2));
            }
            delayed.send_at(vid_hdr(9), t0 + Duration::from_millis(6100));
            delayed.send_at(vid_frame(6100, true, 99, 1), t0 + Duration::from_millis(6100));

            {
                let mut st = armed.lock().unwrap_or_else(|p| p.into_inner());
                assert!(st.oops.readiness().is_ok(), "old cover remains ready while H1 is on air");
                let mut cancel = Vec::new();
                st.cut_at(t0 + Duration::from_millis(6200), &mut cancel).unwrap_or_else(|e| panic!("cut: {e:?}"));
            }

            // Finish cov2 while covering, then send post-cut keyframe (marker=100) under H2 and advance 6s.
            {
                armed.lock().unwrap_or_else(|p| p.into_inner()).oops.set_cover(cov2);
            }
            delayed.send_at(vid_frame(7000, true, 100, 2), t0 + Duration::from_secs(7));
            delayed.send_at(vid_frame(13000, false, 101, 3), t0 + Duration::from_secs(13));

            let sent = drain_sub(&mut sub);
            assert!(sent.iter().all(|t| marker_of(t) != Some(99)), "hidden post-reshape frame leaked");
            assert!(sent.iter().any(|t| marker_of(t) == Some(100)), "post-cut reshaped keyframe missing");
            let st = armed.lock().unwrap_or_else(|p| p.into_inner());
            assert!(st.oops.readiness().is_ok(), "new cover ready after H2 drained to air");
        }
    }
}
