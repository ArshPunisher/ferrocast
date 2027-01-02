//! The files a reel is made of: finding them safely, the user's own additions, the small copies
//! the editor plays, waveforms, still pictures and the export itself.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::doc::{FontKind, FontRef, MediaKind, MediaRef, Ms, ReelDoc};
use super::export::{ExportOptions, font_key, render_frame, render_reel};
use super::graph::{InputFormat, ResolvedFont, ResolvedInputs, ResolvedMedia, strict_input_args};
use super::library::secs;
use crate::clips::edit::{ffmpeg_can_draw_captions, write_new_then_rename};
use crate::clips::jobs::{JobCtx, JobKind, JobView, Made, free_stem, hidden, part_path, run_ffmpeg};
use crate::clips::{
    Probe, input_args, io_refuse, is_plain_file, new_stem, open_plain, parse_probe, plain_name, probe_file,
};
use crate::plugin_catalog::hex_bytes;
use crate::{Engine, EngineError};

/// The biggest file a person can add.
pub const MAX_IMPORT: u64 = 1024 * 1024 * 1024;
const MAX_FONT: u64 = 20 * 1024 * 1024;
const MAX_PICTURE: u64 = 40 * 1024 * 1024;
const MAX_SIDE: u32 = 8_192;
const MAX_PIXELS: u64 = 40_000_000;
const MAX_IMPORTS: usize = 500;
/// A small copy reaches this far past the part used, so a cut can be made longer without a new one.
const ROOM: Ms = 15_000;
const PROXY_HEIGHT: u32 = 720;
const PROXIES_KEPT: usize = 30;
const THUMBS_KEPT: usize = 600;
/// Waveform points a second.
const PEAK_RATE: usize = 50;
const PEAK_HZ: usize = 8_000;
const LIMIT: Duration = Duration::from_secs(60);

const MUKTA: &[u8] = include_bytes!("../../assets/reels/Mukta.ttf");
const ANTON: &[u8] = include_bytes!("../../assets/reels/Anton.ttf");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    Video,
    Image,
    Sound,
    Font,
}

/// A font's own measures: what turns the document's text size into a browser's (REELS.md, D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontSize {
    pub units_per_em: u16,
    pub win_ascent: u16,
    pub win_descent: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportedMedia {
    pub id: String,
    pub name: String,
    pub kind: ImportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur: Option<Ms>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub size: Option<FontSize>,
}

/// The part of a file its small copy holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProxyPart {
    pub from: Ms,
    pub to: Ms,
    pub w: u32,
    pub h: u32,
    /// Which file it was made from, as it was then.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub made_of: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxyView {
    pub media: BTreeMap<String, ProxyPart>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Peaks {
    pub rate: usize,
    /// Where in the file the first one is.
    pub from: Ms,
    /// 0 to 100.
    pub peaks: Vec<u8>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportReq {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub fps: Option<u32>,
}

fn refuse(status: u16, code: &'static str, message: impl Into<String>, hint: &str) -> EngineError {
    EngineError::Refused { status, code, message: message.into(), hint: hint.into(), retry_after: None }
}

fn no_such_file() -> EngineError {
    refuse(
        404,
        "reel_file_missing",
        "A file this reel uses isn't there any more.",
        "Put it back, or swap it for another.",
    )
}

/// What a file is, from its own bytes (never its name).
fn sniff(head: &[u8]) -> Option<(ImportKind, &'static str)> {
    use ImportKind::{Font, Image, Sound, Video};
    let at = |i: usize, s: &[u8]| head.get(i..i + s.len()) == Some(s);
    // The box's own size comes first: without the check any file with these letters there would do.
    let size = head.first_chunk::<4>().map_or(0, |b| u32::from_be_bytes(*b));
    let ftyp = size == 1 || ((12..=4096).contains(&size) && size.is_multiple_of(4));
    let boxed = |brand: &[u8]| ftyp && at(4, brand);
    Some(match head {
        h if h.starts_with(b"\x89PNG\r\n\x1a\n") => (Image, "png"),
        h if h.starts_with(b"\xff\xd8\xff") => (Image, "jpg"),
        h if h.starts_with(b"RIFF") && at(8, b"WEBP") => (Image, "webp"),
        h if h.starts_with(b"RIFF") && at(8, b"WAVE") => (Sound, "wav"),
        h if h.starts_with(b"OggS") => (Sound, "ogg"),
        h if h.starts_with(b"fLaC") => (Sound, "flac"),
        h if h.starts_with(b"ID3") => (Sound, "mp3"),
        [0xff, b, ..] if b & 0xe6 == 0xe2 => (Sound, "mp3"),
        _ if boxed(b"ftypM4A") => (Sound, "m4a"),
        _ if boxed(b"ftypqt") => (Video, "mov"),
        _ if boxed(b"ftyp") => (Video, "mp4"),
        h if h.starts_with(b"OTTO") => (Font, "otf"),
        [0, 1, 0, 0, ..] => (Font, "ttf"),
        h if h.starts_with(b"true") => (Font, "ttf"),
        _ => return None,
    })
}

/// A font's measures from its `head` and `OS/2` tables.
pub fn font_size(font: &[u8]) -> Option<FontSize> {
    let u16_at = |i: usize| Some(u16::from_be_bytes(font.get(i..i.checked_add(2)?)?.try_into().ok()?));
    let u32_at = |i: usize| Some(u32::from_be_bytes(font.get(i..i.checked_add(4)?)?.try_into().ok()?) as usize);
    let table = |tag: &[u8; 4]| {
        (0..usize::from(u16_at(4)?))
            .map(|i| 12 + i * 16)
            .find(|r| font.get(*r..*r + 4) == Some(tag))
            .and_then(|r| u32_at(r + 8))
    };
    let (head, os2) = (table(b"head")?, table(b"OS/2")?);
    let s = FontSize {
        units_per_em: u16_at(head.checked_add(18)?)?,
        win_ascent: u16_at(os2.checked_add(74)?)?,
        win_descent: u16_at(os2.checked_add(76)?)?,
    };
    (s.units_per_em > 0 && u32::from(s.win_ascent) + u32::from(s.win_descent) > 0).then_some(s)
}

/// The name libass finds this very file by: its full name, or its PostScript name when its outlines
/// are PostScript's. Not the family: the files of one family share it, and many bold files keep it
/// in a field libass doesn't read ("Mukta" for "Mukta ExtraBold").
pub(super) fn ass_name(font: &[u8]) -> Option<String> {
    let u16_at = |i: usize| Some(usize::from(u16::from_be_bytes(font.get(i..i.checked_add(2)?)?.try_into().ok()?)));
    let u32_at = |i: usize| Some(u32::from_be_bytes(font.get(i..i.checked_add(4)?)?.try_into().ok()?) as usize);
    let wanted = if font.starts_with(b"OTTO") { 6 } else { 4 };
    let table = (0..u16_at(4)?).map(|i| 12 + i * 16).find(|r| font.get(*r..*r + 4) == Some(b"name".as_slice()))?;
    let at = u32_at(table + 8)?;
    let text = at.checked_add(u16_at(at.checked_add(4)?)?)?;
    // Windows' names (UTF-16) are the ones it compares; English first.
    let mut best: Option<(bool, String)> = None;
    for i in 0..u16_at(at + 2)? {
        let rec = at + 6 + i * 12;
        if u16_at(rec)? != 3 || u16_at(rec + 6)? != wanted {
            continue;
        }
        let english = u16_at(rec + 4)? == 0x409;
        let from = text.checked_add(u16_at(rec + 10)?)?;
        let raw = font.get(from..from.checked_add(u16_at(rec + 8)?)?)?;
        let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|b| u16::from_be_bytes(*b)).collect();
        let name = String::from_utf16_lossy(&units).trim().to_string();
        if !name.is_empty() && best.as_ref().is_none_or(|b| english && !b.0) {
            best = Some((english, name));
        }
    }
    best.map(|b| b.1)
}

/// ffmpeg's word on a file of a known kind, read as that kind only.
async fn probe_as(ffmpeg: &Path, path: &Path, format: InputFormat) -> Result<Probe, EngineError> {
    let mut cmd = hidden(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin"]).args(strict_input_args(path, format, &[])).kill_on_drop(true);
    match tokio::time::timeout(LIMIT, cmd.output()).await {
        Ok(Ok(o)) => Ok(parse_probe(&String::from_utf8_lossy(&o.stderr))),
        _ => Err(refuse(422, "file_unreadable", "That file couldn't be read.", "Try again in a moment.")),
    }
}

/// Which file this is, as it is now: changed bytes give another one.
fn stamp(path: &Path) -> String {
    let meta = std::fs::symlink_metadata(path);
    let time = meta.as_ref().ok().and_then(|m| m.modified().ok());
    let ms = time.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis());
    format!("{} {} {ms}", path.file_name().unwrap_or_default().to_string_lossy(), meta.map_or(0, |m| m.len()))
}

/// The stretch of each file the reel's main line and the stream's sound use: one span, from its first use to its last
/// (the player plays one small copy of a file).
fn used_parts(doc: &ReelDoc) -> BTreeMap<String, (Ms, Ms)> {
    let mut parts: BTreeMap<String, (Ms, Ms)> = BTreeMap::new();
    let mut add = |media: &str, from: Ms, to: Ms| {
        let p = parts.entry(media.to_string()).or_insert((from, to));
        *p = (p.0.min(from), p.1.max(to));
    };
    for s in &doc.main {
        add(&s.media, s.start, s.end);
        if let Some(c) = &s.cam {
            let shift = |t: Ms| (t as i64).saturating_sub(c.offset).max(0) as Ms;
            add(&c.media, shift(s.start), shift(s.end));
        }
    }
    // A plain sound file has no picture to make a small copy of.
    let video = |m: &MediaRef| InputFormat::from_path(Path::new(&m.name)) == Some(InputFormat::Video);
    for a in doc.audio.iter().filter(|a| a.voice && doc.media.get(&a.media).is_some_and(video)) {
        add(&a.media, a.start, a.source_end());
    }
    parts
}

fn has_text(doc: &ReelDoc) -> bool {
    !doc.texts.is_empty() || doc.captions.as_ref().is_some_and(|c| c.on && !c.words.is_empty())
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Keeps the newest `keep` of a folder's entries.
fn prune(dir: &Path, keep: usize) {
    let Ok(list) = std::fs::read_dir(dir) else { return };
    let mut all: Vec<(std::time::SystemTime, PathBuf)> =
        list.flatten().filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    all.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
    for (_, p) in all.into_iter().skip(keep) {
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}

/// What a small copy holds: the part used and some room, inside the file.
fn proxy_span((from, to): (Ms, Ms), file: Option<Ms>) -> (Ms, Ms) {
    let end = file.filter(|d| *d > 0).unwrap_or(Ms::MAX);
    // A file shorter than the part (it was swapped) still gives its last picture.
    let from = from.min(end - 1).saturating_sub(ROOM);
    (from, to.saturating_add(ROOM).min(end).max(from.saturating_add(1)))
}

/// A small copy's file name. Keys that differ only in case are one file name on Windows and
/// macOS, and some are devices there, so the name is the key's bytes in hex.
fn proxy_name(media: &str) -> String {
    format!("{}.mp4", hex_bytes(media.as_bytes()))
}

fn write_index(dir: &Path, view: &ProxyView) -> Result<(), EngineError> {
    let json = serde_json::to_vec(view).map_err(|e| EngineError::Internal(e.to_string()))?;
    write_new_then_rename(&dir.join("index.json"), &json).map_err(|e| io_refuse("Couldn't keep the preview", &e))
}

/// The loudest sample of every 1/[`PEAK_RATE`] of a second (0 to 100), taken as the sound arrives so
/// none of it is held whole. None when nothing comes for `stall` or reading fails.
async fn read_peaks(mut sound: impl AsyncRead + Unpin, most: usize, stall: Duration) -> Option<Vec<u8>> {
    let mut chunk = [0_u8; PEAK_HZ / PEAK_RATE * 2];
    let mut peaks = Vec::new();
    while peaks.len() < most {
        let mut got = 0;
        while got < chunk.len() {
            match tokio::time::timeout(stall, sound.read(&mut chunk[got..])).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => got += n,
                _ => return None,
            }
        }
        if got == 0 {
            break;
        }
        let samples = chunk[..got].as_chunks::<2>().0.iter();
        let loudest = samples.map(|b| i16::from_le_bytes(*b).unsigned_abs()).max().unwrap_or(0);
        peaks.push((u32::from(loudest) * 100 / 32_768) as u8);
    }
    Some(peaks)
}

/// Runs an ffmpeg that writes 16-bit sound to its output → its peaks.
async fn peaks_of(mut cmd: tokio::process::Command, most: usize, stall: Duration) -> Result<Vec<u8>, EngineError> {
    let unreadable = || refuse(422, "sound_unreadable", "That sound couldn't be read.", "Try again in a moment.");
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!(error = %e, "FFmpeg didn't start for a waveform");
        unreadable()
    })?;
    let out = child.stdout.take().ok_or_else(unreadable)?;
    let err = child.stderr.take();
    // Read beside the sound, or a talkative ffmpeg would wait on a full pipe.
    let said = tokio::spawn(async move {
        let mut text = Vec::new();
        if let Some(mut e) = err {
            let _ = (&mut e).take(4096).read_to_end(&mut text).await;
            let _ = tokio::io::copy(&mut e, &mut tokio::io::sink()).await;
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let Some(peaks) = read_peaks(out, most, stall).await else {
        tracing::warn!("reading a waveform stalled or failed");
        return Err(unreadable());
    };
    // All that was asked for is here: what ffmpeg would still write doesn't matter.
    if peaks.len() == most {
        return Ok(peaks);
    }
    match tokio::time::timeout(stall, child.wait()).await {
        Ok(Ok(s)) if s.success() => Ok(peaks),
        _ => {
            let _ = child.start_kill();
            let said = said.await.unwrap_or_default();
            tracing::warn!(said = %said.trim(), "ffmpeg failed on a waveform");
            Err(unreadable())
        }
    }
}

/// Removes a file when dropped (a failure, or a request that went away), unless given up.
struct Gone(Option<PathBuf>);

impl Drop for Gone {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn damaged() -> EngineError {
    refuse(422, "file_unreadable", "That file couldn't be read.", "It may be damaged. Try another copy.")
}

/// The same sound as M4A at `out`, at most `most` bytes → the file, removed again unless kept.
async fn to_m4a(ffmpeg: &Path, from: &Path, format: InputFormat, out: &Path, most: u64) -> Result<Gone, EngineError> {
    let part = part_path(out);
    let mut made = Gone(Some(part.clone()));
    let mut cmd = hidden(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-n"])
        .args(strict_input_args(from, format, &[]))
        .args(["-vn", "-c:a", "aac", "-b:a", "256k", "-fs", &most.to_string(), "-f", "ipod"])
        .arg(&part)
        .kill_on_drop(true);
    let ran = tokio::time::timeout(LIMIT, cmd.output()).await;
    // A file that reached the cap was cut short, whether ffmpeg then calls that a failure or not.
    if tokio::fs::metadata(&part).await.map_or(0, |m| m.len()) >= most {
        return Err(refuse(413, "too_large", "That sound is too long to keep.", "Pick a shorter one."));
    }
    if !matches!(ran, Ok(Ok(o)) if o.status.success()) {
        return Err(damaged());
    }
    tokio::fs::rename(&part, out).await.map_err(|e| io_refuse("Couldn't keep the file", &e))?;
    made.0 = Some(out.to_path_buf());
    Ok(made)
}

impl JobCtx {
    async fn make_proxy(
        &self,
        ffmpeg: &Path,
        id: &str,
        files: Vec<(String, PathBuf, (Ms, Ms))>,
        dir: PathBuf,
    ) -> Result<Made, EngineError> {
        // Read now, not when asked: the job before this one may have made them.
        let have = self.engine.reel_proxy(id).await?;
        tokio::fs::create_dir_all(&dir).await.map_err(|e| io_refuse("Couldn't make the preview folder", &e))?;
        // What the folder holds, kept true after each file so a later failure leaves no false entry.
        let mut held = have.clone();
        let mut view = ProxyView::default();
        let count = files.len().max(1) as f32;
        for (i, (media, path, (from, to))) in files.into_iter().enumerate() {
            let made_of = stamp(&path);
            let out = dir.join(proxy_name(&media));
            let old = have.media.get(&media).filter(|p| p.made_of == made_of && p.from <= from && p.to >= to);
            if let Some(p) = old.filter(|_| is_plain_file(&out)) {
                view.media.insert(media, p.clone());
                continue;
            }
            let probe = probe_file(ffmpeg, &path).await?;
            let (from, to) = proxy_span((from, to), probe.duration_ms);
            let (w, h) = small(probe.width.unwrap_or(1280), probe.height.unwrap_or(720));
            // Made beside the old one, which stays until this one is whole.
            let next = out.with_extension("new");
            let _ = tokio::fs::remove_file(&next).await;
            let args = proxy_args(&path, (from, to), (w, h), &probe, &part_path(&next));
            run_ffmpeg(self, ffmpeg, args, to - from, &part_path(&next), &next, None).await?;
            tokio::fs::rename(&next, &out).await.map_err(|e| io_refuse("Couldn't keep the preview", &e))?;
            let part = ProxyPart { from, to, w, h, made_of };
            view.media.insert(media.clone(), part.clone());
            held.media.insert(media, part);
            write_index(&dir, &held)?;
            self.progress((i + 1) as f32 / count);
        }
        write_index(&dir, &view)?;
        // A reel deleted meanwhile leaves no copies behind. Looked at after writing, so a delete
        // can't slip between the two.
        if matches!(self.engine.reel(id).await, Err(EngineError::Missing { .. })) {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        } else if let Some(all) = dir.parent().map(Path::to_path_buf) {
            let _ = tokio::task::spawn_blocking(move || prune(&all, PROXIES_KEPT)).await;
        }
        Ok(Made { output: None })
    }
}

/// Request body for `POST /reels/{id}/cut-silence`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CutSilenceReq {
    /// Optional unsaved editor document so pending trims are respected before save debounce.
    #[serde(default)]
    pub doc: Option<ReelDoc>,
    #[serde(default)]
    pub min_pause_ms: Option<Ms>,
    #[serde(default)]
    pub pad_ms: Option<Ms>,
}

/// Response from `POST /reels/{id}/cut-silence`: edited document (for undoable editor apply)
/// plus cut statistics.
#[derive(Debug, Clone, Serialize)]
pub struct CutSilenceResult {
    pub doc: ReelDoc,
    pub summary: super::silence::CutSummary,
}

/// Max PCM decode cap per segment (10 minutes @ 48 kHz mono f32 = ~115 MB).
const MAX_VAD_PCM_BYTES: usize = 48_000 * 4 * 600;

async fn decode_pcm_f32_48k(mut cmd: tokio::process::Command, timeout: Duration) -> Result<Vec<f32>, EngineError> {
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| io_refuse("Couldn't run ffmpeg to read audio", &e))?;
    let mut stdout = child.stdout.take().ok_or_else(|| EngineError::Internal("no ffmpeg stdout".into()))?;
    let read_fut = async {
        let mut raw = Vec::new();
        let mut buf = [0u8; 32 * 1024];
        let mut hit_cap = false;
        loop {
            let n = stdout.read(&mut buf).await.map_err(|e| io_refuse("Couldn't read decoded audio", &e))?;
            if n == 0 {
                break;
            }
            let room = MAX_VAD_PCM_BYTES.saturating_sub(raw.len());
            if room == 0 {
                hit_cap = true;
                break;
            }
            raw.extend_from_slice(&buf[..n.min(room)]);
            if raw.len() >= MAX_VAD_PCM_BYTES {
                hit_cap = true;
                break;
            }
        }
        // Close stdout before waiting so ffmpeg never blocks on a full pipe if capped.
        drop(stdout);
        if hit_cap {
            let _ = child.kill().await;
            let _ = child.wait().await;
        } else {
            let status = child.wait().await.map_err(|e| io_refuse("Couldn't finish reading audio", &e))?;
            if !status.success() {
                return Err(EngineError::Internal(format!("ffmpeg audio analysis exited with {status}")));
            }
        }
        Ok::<Vec<u8>, EngineError>(raw)
    };
    let raw = tokio::time::timeout(timeout, read_fut)
        .await
        .map_err(|_| EngineError::Internal("Timed out while analyzing reel audio.".into()))??;
    let mut samples = Vec::with_capacity(raw.len() / 4);
    for &chunk in raw.as_chunks::<4>().0 {
        samples.push(f32::from_le_bytes(chunk));
    }
    Ok(samples)
}

/// Subtracts active-speech / non-silent intervals from candidate silence cuts so a pause in one
/// segment can never cut audible speech in an overlapping transition segment.
fn subtract_active_from_cuts(
    cuts: &[super::silence::SilenceSpan],
    active: &[(Ms, Ms)],
) -> Vec<super::silence::SilenceSpan> {
    if cuts.is_empty() || active.is_empty() {
        return cuts.to_vec();
    }
    let mut merged_active = active.to_vec();
    merged_active.sort_by_key(|&(a, b)| (a, b));
    let mut clean_active: Vec<(Ms, Ms)> = Vec::with_capacity(merged_active.len());
    for (a, b) in merged_active {
        if b <= a {
            continue;
        }
        if let Some(last) = clean_active.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
        } else {
            clean_active.push((a, b));
        }
    }
    let mut out = Vec::with_capacity(cuts.len());
    for &cut in cuts {
        let mut cursor = cut.start_ms;
        for &(aa, ab) in &clean_active {
            if ab <= cursor {
                continue;
            }
            if aa >= cut.end_ms {
                break;
            }
            if aa > cursor {
                out.push(super::silence::SilenceSpan { start_ms: cursor, end_ms: aa });
            }
            cursor = cursor.max(ab);
            if cursor >= cut.end_ms {
                break;
            }
        }
        if cursor < cut.end_ms {
            out.push(super::silence::SilenceSpan { start_ms: cursor, end_ms: cut.end_ms });
        }
    }
    out
}

impl Engine {
    pub(super) fn reels_dir(&self, part: &str) -> PathBuf {
        self.data_dir().join("reels").join(part)
    }

    /// Where a file the document names is. The name is checked, never trusted as a path.
    pub(super) async fn reel_file(&self, m: &MediaRef) -> Result<PathBuf, EngineError> {
        match m.kind {
            MediaKind::Clip => self.clip_path(&m.name).await,
            MediaKind::Import => self.import_file(&m.name),
            MediaKind::Pack => self.pack_file(&m.name),
        }
    }

    fn import_file(&self, id: &str) -> Result<PathBuf, EngineError> {
        let path = self.reels_dir("media").join(plain_name(id)?);
        if path.extension().is_some_and(|e| e != "json") && is_plain_file(&path) {
            Ok(path)
        } else {
            Err(no_such_file())
        }
    }

    async fn reel_font(&self, font: &FontRef) -> Result<ResolvedFont, EngineError> {
        let path = match font.kind {
            FontKind::Builtin => {
                let (bytes, family) = match font.name.as_str() {
                    "Mukta" => (MUKTA, "Mukta"),
                    "Anton" => (ANTON, "Anton"),
                    _ => {
                        return Err(refuse(
                            422,
                            "unknown_font",
                            "This reel uses a font Ferrocast doesn't have.",
                            "Pick another font.",
                        ));
                    }
                };
                let dir = self.reels_dir("fonts");
                let path = dir.join(format!("{family}.ttf"));
                // Written once; again when an update brings a newer one.
                if std::fs::metadata(&path).map_or(0, |m| m.len()) != bytes.len() as u64 {
                    std::fs::create_dir_all(&dir)
                        .and_then(|()| write_new_then_rename(&path, bytes))
                        .map_err(|e| io_refuse("Couldn't keep a font", &e))?;
                }
                return Ok(ResolvedFont { family: String::new(), path: Some(path) });
            }
            FontKind::Import => self.import_file(&font.name)?,
            FontKind::Pack => self.pack_file(&font.name)?,
        };
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if !["ttf", "otf", "ttc"].iter().any(|x| ext.eq_ignore_ascii_case(x)) {
            return Err(refuse(422, "bad_font", "That file isn't a font.", "Pick another font."));
        }
        // The exporter reads the name from the file itself.
        Ok(ResolvedFont { family: String::new(), path: Some(path) })
    }

    /// Every file a document needs, found and checked.
    async fn resolve_reel(&self, ffmpeg: &Path, doc: &ReelDoc) -> Result<ResolvedInputs, EngineError> {
        let mut out = ResolvedInputs::default();
        let used: std::collections::BTreeSet<&String> = (doc.main.iter())
            .flat_map(|s| std::iter::once(&s.media).chain(s.cam.as_ref().map(|c| &c.media)))
            .chain(doc.overlays.iter().map(|o| &o.media))
            .chain(doc.audio.iter().map(|a| &a.media))
            .collect();
        for id in used {
            let m = doc.media.get(id).ok_or_else(no_such_file)?;
            let path = self.reel_file(m).await?;
            let format = InputFormat::from_path(&path).ok_or_else(no_such_file)?;
            let p = if format == InputFormat::Video {
                probe_file(ffmpeg, &path).await?
            } else {
                probe_as(ffmpeg, &path, format).await?
            };
            let media = ResolvedMedia {
                path,
                format,
                duration_ms: p.duration_ms.unwrap_or(0),
                width: p.width.unwrap_or(0),
                height: p.height.unwrap_or(0),
                has_audio: p.has_audio,
                start_s: p.start_s,
            };
            out.media.insert(id.clone(), media);
        }
        for look in doc.main.iter().filter_map(|s| s.colour.as_ref()?.look.as_ref()) {
            let path = self.reel_file(look).await?;
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cube")) {
                return Err(refuse(422, "bad_lut", "That file isn't a colour look.", "Choose another look."));
            }
            out.luts.insert(ResolvedInputs::lut_key(look.kind, &look.name), path);
        }
        // Captions that aren't drawn need no font: its pack may be gone.
        let captions = doc.captions.iter().filter(|c| c.on && !c.words.is_empty()).map(|c| &c.style.font);
        let fonts = doc.texts.iter().map(|t| &t.style.font).chain(captions);
        for f in fonts {
            out.fonts.insert(font_key(f), self.reel_font(f).await?);
        }
        Ok(out)
    }

    /// Some FFmpeg builds (Homebrew's, for one) can't draw text: said before the work, with a way out.
    async fn can_draw(&self, ffmpeg: &Path, doc: &ReelDoc) -> Result<(), EngineError> {
        if !has_text(doc) || ffmpeg_can_draw_captions(ffmpeg).await {
            return Ok(());
        }
        Err(refuse(
            422,
            "ffmpeg_no_captions",
            "This FFmpeg can't draw text or captions.",
            "Get Ferrocast's own FFmpeg in Settings (it's free), then try again.",
        ))
    }

    /// One frame of a reel, exactly as the export draws it → a PNG data URL.
    pub async fn reel_frame(&self, id: &str, at: Ms) -> Result<String, EngineError> {
        let reel = self.reel(id).await?;
        Ok(data_url("image/png", &self.draw_reel(reel.doc, at, 1280, false).await?))
    }

    /// Evaluates up to 6 candidate timestamps locally and returns the top 3 cover-frame candidates.
    pub async fn reel_hook_frames(&self, id: &str) -> Result<Vec<super::thumbs::HookFrame>, EngineError> {
        let reel = self.reel(id).await?;
        let slots = super::thumbs::pick_candidate_slots(&reel.doc, 6);
        if slots.is_empty() {
            return Err(EngineError::Invalid("This reel has no video segments yet.".into()));
        }
        let mut scored = Vec::with_capacity(slots.len());
        for (at_ms, is_kw) in slots {
            let png = self.draw_reel(reel.doc.clone(), at_ms, 640, true).await?;
            let (sc, _, _) = tokio::task::spawn_blocking({
                let png = png.clone();
                move || super::thumbs::score_png_bytes(&png)
            })
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))??;
            scored.push((at_ms, is_kw, sc, data_url("image/png", &png)));
        }
        Ok(super::thumbs::select_top_frames(scored))
    }

    /// Renders a full-resolution PNG cover frame at `at_ms` and saves it atomically in the clips folder.
    pub async fn reel_export_thumbnail(
        &self,
        id: &str,
        at_ms: Ms,
        name: Option<&str>,
    ) -> Result<super::thumbs::SavedThumbnail, EngineError> {
        let reel = self.reel(id).await?;
        let (_, total) = reel.doc.layout_main();
        if total == 0 {
            return Err(EngineError::Invalid("This reel has no video segments yet.".into()));
        }
        if at_ms > total {
            return Err(EngineError::Invalid("That timestamp is past the end of the reel.".into()));
        }
        let root = self.clips_folder().await?;
        let raw_stem = super::thumbs::sanitize_thumb_stem(name, &reel.summary.title);
        let target_h = (reel.doc.canvas.h.clamp(360, 2160)) & !1;
        let png = self.draw_reel(reel.doc, at_ms, target_h, false).await?;
        let (w, h) = tokio::task::spawn_blocking({
            let png = png.clone();
            move || super::thumbs::png_dimensions(&png)
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))??;
        let bytes = png.len() as u64;
        let file = tokio::task::spawn_blocking(move || -> Result<String, EngineError> {
            static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = SAVE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            std::fs::create_dir_all(&root).map_err(|e| EngineError::Internal(e.to_string()))?;
            let stem = free_stem(&root, &raw_stem, "png");
            let filename = format!("{stem}.png");
            write_new_then_rename(&root.join(&filename), &png).map_err(|e| EngineError::Internal(e.to_string()))?;
            Ok(filename)
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))??;
        Ok(super::thumbs::SavedThumbnail { file, width: w, height: h, bytes })
    }

    /// `without_text`: leave the text out when this FFmpeg can't draw it, rather than refuse.
    async fn draw_reel(
        &self,
        mut doc: ReelDoc,
        at: Ms,
        height: u32,
        without_text: bool,
    ) -> Result<Vec<u8>, EngineError> {
        // Pictures are asked for in bursts: one ffmpeg at a time leaves the PC to the stream.
        static ONE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let _turn = ONE.acquire().await.map_err(|e| EngineError::Internal(e.to_string()))?;
        doc = doc.shown();
        let ffmpeg = self.clips_ffmpeg()?;
        if let Err(e) = self.can_draw(&ffmpeg, &doc).await {
            if !without_text {
                return Err(e);
            }
            (doc.captions, doc.texts) = (None, Vec::new());
        }
        let inputs = self.resolve_reel(&ffmpeg, &doc).await?;
        let options = ExportOptions { height: Some(height), fps: Some(30), force_software: false };
        // The last picture starts a frame before the end.
        let (_, total) = doc.layout_main();
        render_frame(&ffmpeg, &doc, &inputs, options, at.min(total.saturating_sub(70))).await
    }

    /// A reel's small picture, kept until the reel changes.
    pub async fn reel_thumbnail(&self, id: &str) -> Result<String, EngineError> {
        let reel = self.reel(id).await?;
        let dir = self.reels_dir("thumbs");
        let file = dir.join(format!("{}-{}.png", reel.summary.id, reel.summary.rev));
        if let Ok(b) = tokio::fs::read(&file).await {
            return Ok(data_url("image/png", &b));
        }
        // The picture alone is better than none.
        let png = self.draw_reel(reel.doc, reel.summary.dur / 3, 480, true).await?;
        let keep = png.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // Without it the picture is only drawn again.
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| write_new_then_rename(&file, &keep)) {
                tracing::warn!(error = %e, "a reel's picture couldn't be kept");
            }
            prune(&dir, THUMBS_KEPT);
        })
        .await;
        Ok(data_url("image/png", &png))
    }

    /// Makes the finished video, a normal clip → the job.
    pub async fn export_reel(&self, id: &str, req: ExportReq) -> Result<JobView, EngineError> {
        if req.height.is_some_and(|h| !(360..=2160).contains(&h) || !h.is_multiple_of(2))
            || req.fps.is_some_and(|f| !matches!(f, 30 | 60))
        {
            return Err(EngineError::Invalid(
                "An export height must be an even number between 360 and 2160, at 30 or 60 frames a second.".into(),
            ));
        }
        let reel = self.reel(id).await?;
        let ffmpeg = self.clips_ffmpeg()?;
        let root = self.clips_folder().await?;
        let name = match req.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => new_stem(n)?,
            None => export_name(&reel.summary.title),
        };
        let doc = reel.doc.shown();
        // What can't work is said now, not from the queue.
        self.can_draw(&ffmpeg, &doc).await?;
        self.resolve_reel(&ffmpeg, &doc).await?;
        let options = ExportOptions { height: req.height, fps: req.fps, force_software: false };
        let id = id.to_string();
        Ok(self.start_clip_job(JobKind::Export, format!("Export {name}"), move |ctx| async move {
            let inputs = ctx.engine.resolve_reel(&ffmpeg, &doc).await?;
            let stem = tokio::task::spawn_blocking({
                let root = root.clone();
                move || free_stem(&root, &name, "mp4")
            })
            .await
            .map_err(|e| EngineError::Internal(e.to_string()))?;
            let clip = format!("{stem}.mp4");
            let out = root.join(&clip);
            render_reel(&ctx, &ffmpeg, &doc, &inputs, options, &part_path(&out), &out).await?;
            let (done, folder) = (clip.clone(), root.clone());
            if let Err(e) = ctx.engine.on_reels(move |s| s.note_export(&done, &folder)).await {
                tracing::warn!(error = %e, "a finished reel wasn't noted: it will list as a recording");
            }
            let done = clip.clone();
            // The video is made either way: a reel deleted meanwhile doesn't undo it.
            if let Err(e) = ctx.engine.on_reels(move |s| s.exported(&id, &done, reel.summary.rev)).await {
                tracing::warn!(error = %e, "an export wasn't noted on its reel");
            }
            Ok(Made { output: Some(clip) })
        }))
    }

    /// Makes the small copies the editor plays → the job. A copy that still fits is kept.
    pub async fn make_reel_proxy(&self, id: &str) -> Result<JobView, EngineError> {
        let reel = self.reel(id).await?;
        let ffmpeg = self.clips_ffmpeg()?;
        let mut files = Vec::new();
        for (media, part) in used_parts(&reel.doc) {
            let m = reel.doc.media.get(&media).ok_or_else(no_such_file)?;
            files.push((media.clone(), self.reel_file(m).await?, part));
        }
        let id = reel.summary.id;
        let dir = self.reels_dir("proxy").join(&id);
        let label = format!("Get {} ready", reel.summary.title);
        Ok(self.start_clip_job(JobKind::Proxy, label, move |ctx| async move {
            ctx.make_proxy(&ffmpeg, &id, files, dir).await
        }))
    }

    /// Which small copies a reel has (none yet: empty).
    pub async fn reel_proxy(&self, id: &str) -> Result<ProxyView, EngineError> {
        let id = self.reel(id).await?.summary.id;
        let dir = self.reels_dir("proxy").join(id);
        let index = tokio::fs::read(dir.join("index.json")).await.ok();
        let mut view: ProxyView = index.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // One that was cleaned away is not there, so the editor asks for it again.
        view.media.retain(|media, _| is_plain_file(&dir.join(proxy_name(media))));
        Ok(view)
    }

    pub async fn reel_proxy_file(&self, id: &str, media: &str) -> Result<PathBuf, EngineError> {
        if !self.reel_proxy(id).await?.media.contains_key(media) {
            return Err(no_such_file());
        }
        // `reel_proxy` checked the id.
        Ok(self.reels_dir("proxy").join(id).join(proxy_name(media)))
    }

    /// Analyzes each segment's audio with local neural VAD (`reels::silence`) and returns an
    /// edited `ReelDoc` with long spoken pauses removed while keeping captions, overlays, linked
    /// audio, and transitions synced. Does not write to disk so the editor can apply it onto its
    /// undo stack cleanly.
    pub async fn cut_reel_silence(&self, id: &str, req: CutSilenceReq) -> Result<CutSilenceResult, EngineError> {
        let reel = self.reel(id).await?;
        let doc = match req.doc {
            Some(d) => {
                d.validate().map_err(EngineError::Invalid)?;
                d
            }
            None => reel.doc,
        };
        let ffmpeg = self.clips_ffmpeg()?;
        let base_cfg = super::silence::SilenceConfig {
            min_pause_ms: req.min_pause_ms.unwrap_or(400).clamp(150, 5_000),
            pad_ms: req.pad_ms.unwrap_or(120).clamp(0, 500),
            ..super::silence::SilenceConfig::default()
        };
        let (orig_starts, _) = doc.layout_main();
        let mut candidate_cuts: Vec<super::silence::SilenceSpan> = Vec::new();
        let mut active_ranges: Vec<(Ms, Ms)> = Vec::new();
        for (idx, seg) in doc.main.iter().enumerate() {
            let seg_origin = orig_starts[idx];
            let seg_len = seg.len_ms();
            let seg_end_tl = seg_origin.saturating_add(seg_len);
            if seg.detached || seg.volume <= 0.0 || seg.end <= seg.start {
                active_ranges.push((seg_origin, seg_end_tl));
                continue;
            }
            let Some(m) = doc.media.get(&seg.media) else {
                active_ranges.push((seg_origin, seg_end_tl));
                continue;
            };
            let path = self.reel_file(m).await?;
            let Some(format) = InputFormat::from_path(&path) else {
                active_ranges.push((seg_origin, seg_end_tl));
                continue;
            };
            let probe = if format == InputFormat::Video {
                probe_file(&ffmpeg, &path).await?
            } else {
                probe_as(&ffmpeg, &path, format).await?
            };
            if !probe.has_audio {
                active_ranges.push((seg_origin, seg_end_tl));
                continue;
            }
            let mut cmd = hidden(&ffmpeg);
            cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
                .args(strict_input_args(&path, format, &["-ss", &secs(seg.start)]))
                .args([
                    "-t",
                    &secs(seg.end - seg.start),
                    "-vn",
                    "-sn",
                    "-dn",
                    "-ac",
                    "1",
                    "-ar",
                    "48000",
                    "-f",
                    "f32le",
                    "-",
                ]);
            let pcm = decode_pcm_f32_48k(cmd, LIMIT).await?;
            if pcm.is_empty() {
                active_ranges.push((seg_origin, seg_end_tl));
                continue;
            }
            let speed = if seg.speed.is_finite() && seg.speed > 0.0 { seg.speed } else { 1.0 };
            let seg_cfg = super::silence::SilenceConfig {
                min_pause_ms: ((base_cfg.min_pause_ms as f64) * speed).round().max(100.0) as Ms,
                pad_ms: ((base_cfg.pad_ms as f64) * speed).round() as Ms,
                ..base_cfg
            };
            let local_spans = tokio::task::spawn_blocking(move || super::silence::find_silences_pcm(&pcm, &seg_cfg))
                .await
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            let mut seg_cursor = seg_origin;
            for sp in local_spans {
                let a = seg_origin.saturating_add(((sp.start_ms as f64) / speed).round() as Ms).min(seg_end_tl);
                let b = seg_origin.saturating_add((((sp.end_ms as f64) / speed).round() as Ms).min(seg_len));
                if a > seg_cursor {
                    active_ranges.push((seg_cursor, a));
                }
                if b > a {
                    candidate_cuts.push(super::silence::SilenceSpan { start_ms: a, end_ms: b });
                    seg_cursor = seg_cursor.max(b);
                }
            }
            if seg_cursor < seg_end_tl {
                active_ranges.push((seg_cursor, seg_end_tl));
            }
        }
        // Only cut intervals where NO overlapping transition segment has active speech/content.
        let timeline_spans = subtract_active_from_cuts(&candidate_cuts, &active_ranges);
        let (cut_doc, summary) = super::silence::cut_silence_from_doc(&doc, &timeline_spans);
        Ok(CutSilenceResult { doc: cut_doc, summary })
    }

    /// The waveform of one of a reel's files: the stretch of a recording the reel uses, or the first
    /// ten minutes of a sound.
    pub async fn reel_peaks(&self, id: &str, media: &str) -> Result<Peaks, EngineError> {
        let reel = self.reel(id).await?;
        let m = reel.doc.media.get(media).ok_or_else(no_such_file)?;
        let ffmpeg = self.clips_ffmpeg()?;
        let path = self.reel_file(m).await?;
        let format = InputFormat::from_path(&path).ok_or_else(no_such_file)?;
        let part = used_parts(&reel.doc).get(media).map(|(a, b)| (a.saturating_sub(ROOM), b.saturating_add(ROOM)));
        let (from, len) = part.map_or((0, 600_000), |(a, b)| (a, b - a));
        let probe = if format == InputFormat::Video {
            probe_file(&ffmpeg, &path).await?
        } else {
            probe_as(&ffmpeg, &path, format).await?
        };
        if !probe.has_audio {
            return Ok(Peaks { rate: PEAK_RATE, from, peaks: Vec::new() });
        }
        let mut cmd = hidden(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(strict_input_args(&path, format, &["-ss", &secs(from)]))
            .args(["-t", &secs(len), "-vn", "-sn", "-dn", "-ac", "1", "-ar", &PEAK_HZ.to_string(), "-f", "s16le", "-"]);
        let most = (len / 1000 + 1) as usize * PEAK_RATE;
        Ok(Peaks { rate: PEAK_RATE, from, peaks: peaks_of(cmd, most, LIMIT).await? })
    }

    /// The files the user added, newest first.
    pub async fn reel_media(&self) -> Result<Vec<ImportedMedia>, EngineError> {
        let dir = self.reels_dir("media");
        tokio::task::spawn_blocking(move || {
            let Ok(list) = std::fs::read_dir(&dir) else { return Vec::new() };
            let mut all: Vec<(std::time::SystemTime, ImportedMedia)> = list
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .filter_map(|e| {
                    let m: ImportedMedia = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
                    is_plain_file(&dir.join(plain_name(&m.id).ok()?))
                        .then_some((e.metadata().ok()?.modified().ok()?, m))
                })
                .collect();
            all.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
            all.into_iter().map(|(_, m)| m).collect()
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))
    }

    pub async fn reel_media_file(&self, id: &str) -> Result<PathBuf, EngineError> {
        self.import_file(id)
    }

    /// Puts one of the user's own files in the Trash, unless a reel still needs it.
    pub async fn remove_reel_media(&self, id: &str) -> Result<(), EngineError> {
        let path = self.import_file(id)?;
        let id = id.to_string();
        self.on_reels(move |s| s.remove_import(&id, &path)).await
    }

    /// Adds the user's own file. `from` (an upload's temporary file) is checked by its bytes and
    /// copied under a name of ours; the caller removes it.
    pub async fn add_reel_media(&self, from: &Path, name: &str) -> Result<ImportedMedia, EngineError> {
        let unsupported = || {
            refuse(
                415,
                "unsupported_type",
                "That kind of file can't be added.",
                "Use MP4, MOV, PNG, JPG, WebP, MP3, M4A, WAV, OGG, FLAC, TTF or OTF.",
            )
        };
        let io = |e: std::io::Error| io_refuse("Couldn't read the file", &e);
        if self.reel_media().await?.len() >= MAX_IMPORTS {
            return Err(refuse(
                409,
                "too_many_files",
                format!("You can keep {MAX_IMPORTS} files of your own."),
                "Remove some first.",
            ));
        }
        let mut head = Vec::new();
        let file = open_plain(from).map_err(io)?;
        let bytes = file.metadata().map_err(io)?.len();
        file.take(64).read_to_end(&mut head).map_err(io)?;
        let (mut kind, mut ext) = sniff(&head).ok_or_else(unsupported)?;
        let (most, label) = match kind {
            ImportKind::Font => (MAX_FONT, "20 MB"),
            ImportKind::Image => (MAX_PICTURE, "40 MB"),
            _ => (MAX_IMPORT, "1 GB"),
        };
        if bytes > most {
            return Err(refuse(413, "too_large", format!("That file is over {label}."), "Pick a smaller one."));
        }
        let shown: String =
            name.rsplit(['/', '\\']).next().unwrap_or("").chars().filter(|c| !c.is_control()).take(120).collect();
        let shown = shown.rsplit_once('.').map_or(shown.as_str(), |(s, _)| s).trim().to_string();
        let mut made = ImportedMedia {
            id: String::new(),
            name: if shown.is_empty() { "My file".into() } else { shown },
            kind,
            dur: None,
            w: None,
            h: None,
            family: None,
            size: None,
        };
        let dir = self.reels_dir("media");
        tokio::fs::create_dir_all(&dir).await.map_err(io)?;
        let stem = ferrocast_store::new_id();
        // The M4A made from a sound, removed again unless its description is kept too.
        let mut converted = Gone(None);
        if kind == ImportKind::Font {
            let data = tokio::fs::read(from).await.map_err(io)?;
            made.family = Some(
                crate::fonts::detect_font_format(&data).and_then(|(_, f)| f.into_iter().next()).ok_or_else(damaged)?,
            );
            made.size = Some(font_size(&data).ok_or_else(damaged)?);
        } else {
            let ffmpeg = self.clips_ffmpeg()?;
            // The checks read it as what its bytes say, whatever the upload was called.
            let format = InputFormat::from_path(Path::new(&format!("x.{ext}"))).ok_or_else(unsupported)?;
            let p = if format == InputFormat::Video {
                // It reads anything but `.mkv` as MP4 or MOV, so the upload keeps its own name.
                probe_file(&ffmpeg, from).await?
            } else {
                probe_as(&ffmpeg, from, format).await?
            };
            // Many phones and sites save a sound as an MP4 with no picture.
            if ext == "mp4" && p.width.is_none() && p.has_audio {
                (kind, ext, made.kind) = (ImportKind::Sound, "m4a", ImportKind::Sound);
            }
            if kind == ImportKind::Sound {
                if !p.has_audio {
                    return Err(damaged());
                }
                made.dur = Some(p.duration_ms.ok_or_else(damaged)?);
            } else {
                let (Some(w), Some(h)) = (p.width, p.height) else { return Err(damaged()) };
                if w == 0 || h == 0 {
                    return Err(damaged());
                }
                if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > MAX_PIXELS {
                    return Err(refuse(
                        413,
                        "too_large",
                        "That picture is too big.",
                        "Use one up to 8192 pixels a side.",
                    ));
                }
                (made.w, made.h) = (Some(w), Some(h));
                if kind == ImportKind::Video {
                    made.dur = Some(p.duration_ms.ok_or_else(damaged)?);
                }
            }
            // Not every system's web view plays these: kept as one that all of them do.
            if matches!(ext, "ogg" | "flac") {
                converted = to_m4a(&ffmpeg, from, format, &dir.join(format!("{stem}.m4a")), MAX_IMPORT).await?;
                ext = "m4a";
            }
        }
        made.id = format!("{stem}.{ext}");
        let to = dir.join(&made.id);
        let from = from.to_path_buf();
        // The file and its description together: a request that goes away can't leave one without
        // the other.
        tokio::task::spawn_blocking(move || {
            let (mut kept, mut converted) = (Gone(Some(to.clone())), converted);
            if !to.exists() {
                let part = part_path(&to);
                std::fs::copy(&from, &part).and_then(|_| std::fs::rename(&part, &to)).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })?;
            }
            let json = serde_json::to_vec(&made).map_err(std::io::Error::other)?;
            write_new_then_rename(&dir.join(format!("{stem}.json")), &json)?;
            (kept.0, converted.0) = (None, None);
            Ok::<_, std::io::Error>(made)
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))?
        .map_err(|e| io_refuse("Couldn't keep the file", &e))
    }
}

/// The size of a small copy: 720 on its shorter side at most, even, the same shape.
fn small(w: u32, h: u32) -> (u32, u32) {
    let k = (f64::from(PROXY_HEIGHT) / f64::from(w.min(h).max(1))).min(1.0);
    let even = |v: u32| ((f64::from(v) * k / 2.0).round() as u32).max(1).saturating_mul(2);
    (even(w), even(h))
}

fn proxy_args(
    path: &Path,
    (from, to): (Ms, Ms),
    (w, h): (u32, u32),
    p: &Probe,
    part: &Path,
) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = vec!["-ss".into(), secs(from).into()];
    a.extend(input_args(path));
    // A key frame every quarter second: the editor's playhead jumps without waiting.
    let fps = p.fps.unwrap_or(30.0).clamp(1.0, 60.0).round() as u32;
    let gop = (fps / 4).max(1).to_string();
    let filter = format!("scale={w}:{h},fps={fps},format=yuv420p");
    a.extend(["-t", &secs(to - from), "-map", "0:v:0", "-map", "0:a:0?", "-vf", &filter, "-g", &gop].map(Into::into));
    let codec: &[&str] = if cfg!(target_os = "macos") {
        &["-c:v", "h264_videotoolbox", "-b:v", "5M", "-allow_sw", "1"]
    } else {
        &["-c:v", "libx264", "-preset", "veryfast", "-crf", "24", "-threads", "2"]
    };
    a.extend(codec.iter().map(Into::into));
    a.extend(["-c:a", "aac", "-b:a", "128k", "-ac", "2", "-movflags", "+faststart", "-f", "mp4"].map(Into::into));
    a.push(part.into());
    a
}

/// A file name from a reel's title.
fn export_name(title: &str) -> String {
    let plain: String =
        title.chars().map(|c| if c.is_control() || "/\\:*?\"<>|.".contains(c) { ' ' } else { c }).collect();
    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut name = String::new();
    for c in words.chars().take(80) {
        if name.len() + c.len_utf8() > 150 {
            break;
        }
        name.push(c);
    }
    new_stem(name.trim()).unwrap_or_else(|_| "Reel".into())
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
