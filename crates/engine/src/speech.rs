//! Text-to-speech with the voices the computer already has (no downloads, no cloud):
//! `say` on macOS, System.Speech on Windows, espeak-ng or pico2wave on Linux. With Pro, also
//! Ferrocast voices (Google Cloud TTS through the relay, API.md §9.4): see [`CloudTts`].
//!
//! The text always goes through a file, never a shell or an argument, so a viewer's message
//! can't become a command-line option or a script. The WAV lands in the media library and
//! plays inside the overlay, so OBS captures it with the alert (R-38).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;

/// PowerShell with no console window of its own (`ferrocore::ffenc::hidden`): a spoken alert
/// flashed a terminal on screen, on stream, in an installed Ferrocast.
#[cfg(target_os = "windows")]
fn hidden_powershell() -> Command {
    Command::from(ferrocore::ffenc::hidden(std::process::Command::new("powershell")))
}

mod cloud;
#[cfg(test)]
mod cloud_tests;
pub mod local_neural;
pub(crate) use cloud::CloudTts;
pub use cloud::{
    CLOUD_MAX_CHARS, CLOUD_PREFIX, CLOUD_TIMEOUT, CloudUsage, CloudView, CloudVoice, NOTICE_KEY, Spoken, is_cloud,
    sample_line,
};
pub(crate) use local_neural::LocalNeuralRuntime;

/// The longest a synthesis may take before we give up and the overlay falls back to the
/// browser's own voice.
const SYNTH_TIMEOUT: Duration = Duration::from_secs(20);
/// Hard byte and duration bounds for locally synthesized WAV files.
const MAX_WAV_BYTES: u64 = 5 * 1024 * 1024;
const MAX_WAV_DURATION_MS: u64 = 45_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Voice {
    pub id: String,
    pub name: String,
    pub language: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SpeechError {
    #[error("this computer has no text-to-speech voices Ferrocast can use{0}")]
    NoEngine(&'static str),
    #[error("text-to-speech failed: {0}")]
    Failed(String),
}

/// Voice names are passed as an argument, so they're limited to safe characters.
fn safe_voice(v: &str) -> Option<&str> {
    (!v.is_empty()
        && v.len() <= 80
        && v.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '(' | ')' | '.')))
    .then_some(v)
}

/// macOS ships novelty/singing `say` voices that stretch short text into huge multi-megabyte WAVs
/// and are unusable for alert readouts; exclude them from the voice list.
#[cfg(any(target_os = "macos", test))]
fn is_novelty_macos_voice(name: &str) -> bool {
    matches!(
        name,
        "Albert"
            | "Bad News"
            | "Bahh"
            | "Bells"
            | "Boing"
            | "Bubbles"
            | "Cellos"
            | "Good News"
            | "Jester"
            | "Organ"
            | "Superstar"
            | "Trinoids"
            | "Whisper"
            | "Wobble"
            | "Zarvox"
    )
}

/// Lists installed voices.
pub async fn voices() -> Vec<Voice> {
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = Command::new("say").arg("-v").arg("?").output().await else { return Vec::new() };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let (head, _) = l.split_once('#')?;
                let mut parts: Vec<&str> = head.split_whitespace().collect();
                let lang = parts.pop()?.to_string();
                let name = parts.join(" ");
                (!name.is_empty() && !is_novelty_macos_voice(&name)).then(|| Voice {
                    id: name.clone(),
                    name,
                    language: lang,
                })
            })
            .collect()
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).GetInstalledVoices() | ForEach-Object { $_.VoiceInfo.Name + '|' + $_.VoiceInfo.Culture.Name }";
        let Ok(out) = hidden_powershell().args(["-NoProfile", "-NonInteractive", "-Command", script]).output().await
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                l.split_once('|').map(|(n, c)| Voice {
                    id: n.trim().into(),
                    name: n.trim().into(),
                    language: c.trim().into(),
                })
            })
            .collect()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let Ok(out) = Command::new("espeak-ng").arg("--voices").output().await else { return Vec::new() };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter_map(|l| {
                let cols: Vec<&str> = l.split_whitespace().collect();
                Some(Voice {
                    id: cols.get(4)?.to_string(),
                    name: cols.get(3)?.to_string(),
                    language: cols.get(1)?.to_string(),
                })
            })
            .collect()
    }
}

/// Lines waiting for the voice, at most; one more is let go (the overlay reads it with the
/// browser's voice). A raid or a gift-sub bomb would else start a speech process per alert.
const MAX_QUEUED: usize = 16;

/// One line is spoken at a time: each is a `say` or a PowerShell with the .NET runtime (60-100 MB
/// and a core on Windows). The app has one [`Line`]; a test can make its own, so a flood of lines
/// in one test never fills the line another is waiting in.
#[derive(Debug)]
pub struct Line {
    gate: tokio::sync::Semaphore,
    /// Lines in the line, the one being spoken included.
    line: std::sync::atomic::AtomicUsize,
}

impl Line {
    pub const fn new() -> Self {
        Self { gate: tokio::sync::Semaphore::const_new(1), line: std::sync::atomic::AtomicUsize::new(0) }
    }
}

impl Default for Line {
    fn default() -> Self {
        Self::new()
    }
}

/// The app's line of text waiting for the voice.
static VOICE: Line = Line::new();

/// How many lines are being spoken at once and the most there were (tests count their own: a
/// process-wide counter picked up other tests' calls and cancelled futures).
#[derive(Debug, Default)]
pub struct Gauge {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

impl Gauge {
    /// The most lines spoken at the same moment so far.
    pub fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Counts one line in a [`Gauge`] for as long as it lives (also when its future is dropped).
struct Counted<'a>(Option<&'a Gauge>);

impl<'a> Counted<'a> {
    fn new(gauge: Option<&'a Gauge>) -> Self {
        if let Some(g) = gauge {
            let now = g.active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            g.peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
        }
        Self(gauge)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        if let Some(g) = self.0 {
            g.active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Takes a place in a voice's line, or says there's no room.
struct Place<'a>(&'a Line);

impl<'a> Place<'a> {
    fn take(voice: &'a Line) -> Option<Self> {
        let before = voice.line.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if before >= MAX_QUEUED {
            voice.line.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            return None;
        }
        Some(Place(voice))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.line.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// A name no other line's input file shares: the process, a counter and the clock (the clock
/// alone repeats on Windows, ~15 ms granularity, and two lines deleted each other's input).
fn input_name() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("tts-{}-{seq}-{}.txt", std::process::id(), rand_suffix())
}

/// Speaks `text` into a WAV file at `out`. One at a time, in order; with a long line of them
/// waiting, the newest are let go (`Err`).
pub async fn synthesize(text: &str, voice: Option<&str>, work: &Path, out: &Path) -> Result<(), SpeechError> {
    synthesize_counted(text, voice, work, out, None).await
}

/// As [`synthesize`], counting the lines spoken at once in `gauge` (tests).
pub async fn synthesize_counted(
    text: &str,
    voice: Option<&str>,
    work: &Path,
    out: &Path,
    gauge: Option<&Gauge>,
) -> Result<(), SpeechError> {
    synthesize_in(&VOICE, text, voice, work, out, gauge).await
}

/// As [`synthesize_counted`] in a line of its own (tests).
pub async fn synthesize_in(
    line: &Line,
    text: &str,
    voice: Option<&str>,
    work: &Path,
    out: &Path,
    gauge: Option<&Gauge>,
) -> Result<(), SpeechError> {
    let Some(_place) = Place::take(line) else {
        return Err(SpeechError::Failed("too many lines are waiting to be read".into()));
    };
    let _turn = line.gate.acquire().await.map_err(|_| SpeechError::Failed("the voice is closed".into()))?;
    let _counted = Counted::new(gauge);
    synthesize_inner(text, voice, work, out).await
}

pub(crate) fn parse_wav_duration_ms(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut byte_rate = 0u32;
    let mut data_bytes = 0u32;
    let mut seen_data = false;
    for _ in 0..64 {
        if pos + 8 > bytes.len() {
            break;
        }
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]);
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(size as usize).min(bytes.len());
        if id == b"fmt " && payload_end.saturating_sub(payload_start) >= 12 {
            byte_rate = u32::from_le_bytes([
                bytes[payload_start + 8],
                bytes[payload_start + 9],
                bytes[payload_start + 10],
                bytes[payload_start + 11],
            ]);
        } else if id == b"data" {
            data_bytes = size;
            seen_data = true;
            break;
        }
        let padded = (size as usize).saturating_add((size as usize) & 1);
        pos = payload_start.saturating_add(padded);
    }
    if byte_rate == 0 || !seen_data || data_bytes == 0 {
        return None;
    }
    Some(u64::from(data_bytes).saturating_mul(1_000).saturating_div(u64::from(byte_rate)))
}

async fn validate_wav_output(out: &Path, voice: Option<&str>, text_chars: usize) -> Result<(), SpeechError> {
    let meta = tokio::fs::metadata(out).await.map_err(|e| SpeechError::Failed(e.to_string()))?;
    if meta.len() > MAX_WAV_BYTES {
        tracing::warn!(
            bytes = meta.len(),
            max_bytes = MAX_WAV_BYTES,
            voice = voice.unwrap_or("<default>"),
            text_chars,
            "local TTS WAV exceeded size limit"
        );
        let _ = tokio::fs::remove_file(out).await;
        return Err(SpeechError::Failed("the voice output exceeded the size limit".into()));
    }
    let bytes = tokio::fs::read(out).await.map_err(|e| SpeechError::Failed(e.to_string()))?;
    let Some(duration_ms) = parse_wav_duration_ms(&bytes) else {
        tracing::warn!(
            bytes = bytes.len(),
            voice = voice.unwrap_or("<default>"),
            text_chars,
            "local TTS did not produce a valid WAV file"
        );
        let _ = tokio::fs::remove_file(out).await;
        return Err(SpeechError::Failed("the voice didn't produce a WAV file".into()));
    };
    if duration_ms > MAX_WAV_DURATION_MS {
        tracing::warn!(
            duration_ms,
            max_duration_ms = MAX_WAV_DURATION_MS,
            bytes = bytes.len(),
            voice = voice.unwrap_or("<default>"),
            text_chars,
            "local TTS WAV exceeded duration limit"
        );
        let _ = tokio::fs::remove_file(out).await;
        return Err(SpeechError::Failed("the voice output exceeded the duration limit".into()));
    }
    Ok(())
}

async fn synthesize_inner(text: &str, voice: Option<&str>, work: &Path, out: &Path) -> Result<(), SpeechError> {
    let safe = ferrocast_core::tts::sanitize_synth_text(text);
    if safe.is_empty() {
        return Err(SpeechError::Failed("nothing to speak".into()));
    }
    tokio::fs::create_dir_all(work).await.map_err(|e| SpeechError::Failed(e.to_string()))?;
    let input: PathBuf = work.join(input_name());
    tokio::fs::write(&input, safe.as_bytes()).await.map_err(|e| SpeechError::Failed(e.to_string()))?;
    let voice = voice.and_then(safe_voice);
    let result = run(&input, voice, out).await;
    let _ = tokio::fs::remove_file(&input).await;
    result?;
    validate_wav_output(out, voice, safe.chars().count()).await
}

fn rand_suffix() -> u32 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0)
}

async fn run(input: &Path, voice: Option<&str>, out: &Path) -> Result<(), SpeechError> {
    let mut cmd = command(input, voice, out)?;
    cmd.kill_on_drop(true);
    let status = tokio::time::timeout(SYNTH_TIMEOUT, cmd.status())
        .await
        .map_err(|_| SpeechError::Failed("took too long".into()))?
        .map_err(|e| SpeechError::Failed(e.to_string()))?;
    if status.success() { Ok(()) } else { Err(SpeechError::Failed(format!("exit status {status}"))) }
}

#[cfg(target_os = "macos")]
fn command(input: &Path, voice: Option<&str>, out: &Path) -> Result<Command, SpeechError> {
    let mut c = Command::new("say");
    if let Some(v) = voice {
        c.arg("-v").arg(v);
    }
    c.arg("-f").arg(input).arg("--file-format=WAVE").arg("--data-format=LEI16@22050").arg("-o").arg(out);
    Ok(c)
}

#[cfg(target_os = "windows")]
fn command(input: &Path, voice: Option<&str>, out: &Path) -> Result<Command, SpeechError> {
    // Paths and the voice reach PowerShell as environment variables, not as script text.
    let script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
        if ($env:FC_VOICE) { $s.SelectVoice($env:FC_VOICE) }; $s.SetOutputToWaveFile($env:FC_OUT); \
        $s.Speak([System.IO.File]::ReadAllText($env:FC_IN)); $s.Dispose()";
    let mut c = hidden_powershell();
    c.args(["-NoProfile", "-NonInteractive", "-Command", script]).env("FC_IN", input).env("FC_OUT", out);
    if let Some(v) = voice {
        c.env("FC_VOICE", v);
    }
    Ok(c)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn command(input: &Path, voice: Option<&str>, out: &Path) -> Result<Command, SpeechError> {
    let has =
        |bin: &str| std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).exists()));
    if has("espeak-ng") {
        let mut c = Command::new("espeak-ng");
        if let Some(v) = voice {
            c.arg("-v").arg(v);
        }
        c.arg("-f").arg(input).arg("-w").arg(out);
        Ok(c)
    } else {
        Err(SpeechError::NoEngine(" (install espeak-ng from your package manager)"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_names_cant_smuggle_options() {
        assert_eq!(safe_voice("Samantha"), Some("Samantha"));
        assert_eq!(safe_voice("Microsoft Zira Desktop"), Some("Microsoft Zira Desktop"));
        for bad in ["", "-o /etc/passwd", "a;rm -rf", "x`y`", "$(boom)", &"v".repeat(81)] {
            assert_eq!(safe_voice(bad), None, "{bad}");
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn speaks_hostile_text_into_a_real_wav() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("a.wav");
        // Looks like options and shell, must just be read aloud.
        synthesize("-o /tmp/pwned $(say hacked) `id`; hello", None, dir.path(), &out).await.unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.starts_with(b"RIFF") && bytes.len() > 1_000);
        assert!(!std::path::Path::new("/tmp/pwned").exists());
        assert!(!voices().await.is_empty());
    }

    #[test]
    fn input_names_never_repeat_even_across_threads() {
        let all: Vec<String> = (0..8)
            .map(|_| std::thread::spawn(|| (0..2_000).map(|_| input_name()).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();
        let unique: std::collections::HashSet<_> = all.iter().collect();
        assert_eq!(unique.len(), all.len());
    }

    /// A raid's worth of lines at once: one voice at a time, a long line of them let go (review
    /// GAPS #11).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn an_alert_flood_speaks_one_at_a_time_and_lets_a_long_line_go() {
        let dir = tempfile::tempdir().unwrap();
        // The old behaviour (no gate, every line at once): several voices at the same time.
        let ungated_gauge = std::sync::Arc::new(Gauge::default());
        let ungated: Vec<_> = (0..6)
            .map(|i| {
                let (work, out) = (dir.path().to_path_buf(), dir.path().join(format!("old{i}.wav")));
                let gauge = ungated_gauge.clone();
                tokio::spawn(async move {
                    let _counted = Counted::new(Some(&gauge));
                    synthesize_inner("hi", None, &work, &out).await
                })
            })
            .collect();
        for t in ungated {
            t.await.unwrap().unwrap();
        }
        assert!(ungated_gauge.peak() > 1, "without the gate, voices overlap");
        let gauge = std::sync::Arc::new(Gauge::default());
        // This test's own line: its flood never fills the global one other tests wait in.
        let own = std::sync::Arc::new(Line::new());
        let work = dir.path().to_path_buf();
        let tasks: Vec<_> = (0..40)
            .map(|i| {
                let (work, out) = (work.clone(), dir.path().join(format!("{i}.wav")));
                let gauge = gauge.clone();
                let own = own.clone();
                tokio::spawn(async move { synthesize_in(&own, "hi", None, &work, &out, Some(&gauge)).await })
            })
            .collect();
        let mut done = 0;
        let mut dropped = 0;
        for t in tasks {
            match t.await.unwrap() {
                Ok(()) => done += 1,
                Err(e) if e.to_string().contains("too many") => dropped += 1,
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(gauge.peak(), 1, "never two voices at once");
        assert!(dropped > 0 && done >= 1 && done + dropped == 40, "done {done}, dropped {dropped}");
        assert!(done <= MAX_QUEUED + 1);
        // No input file is left behind.
        let left = std::fs::read_dir(&work)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == "txt"))
            .count();
        assert_eq!(left, 0);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn embedded_say_commands_do_not_extend_wav_duration_or_bypass_text() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("slnc.wav");
        synthesize("[[slnc 5000]] hi", None, dir.path(), &out).await.unwrap();
        let bytes = std::fs::read(&out).unwrap();
        let ms = cloud::wav_duration_ms(&bytes);
        assert!(ms > 0 && ms < 2_500, "[[slnc 5000]] must be neutralised, got {ms} ms");

        let out_phon = dir.path().join("phon.wav");
        synthesize("[[inpt PHON]] [[slnc 99999]] [[inpt TEXT]] ok", None, dir.path(), &out_phon).await.unwrap();
        let phon_bytes = std::fs::read(&out_phon).unwrap();
        let phon_ms = cloud::wav_duration_ms(&phon_bytes);
        assert!(phon_ms > 0 && phon_ms < 10_000, "[[slnc 99999]] must be neutralised, got {phon_ms} ms");
    }

    #[tokio::test]
    async fn validate_wav_output_enforces_size_and_duration_caps() {
        let dir = tempfile::tempdir().unwrap();

        // Synthetic WAV header claiming ~98 s at 44,100 bytes/s (under MAX_WAV_BYTES).
        let over_dur = dir.path().join("long.wav");
        let mut hdr = Vec::with_capacity(44);
        hdr.extend_from_slice(b"RIFF");
        hdr.extend_from_slice(&(44u32 + 4_321_800).to_le_bytes());
        hdr.extend_from_slice(b"WAVE");
        hdr.extend_from_slice(b"fmt ");
        hdr.extend_from_slice(&16u32.to_le_bytes());
        hdr.extend_from_slice(&1u16.to_le_bytes()); // PCM
        hdr.extend_from_slice(&1u16.to_le_bytes()); // mono
        hdr.extend_from_slice(&22_050u32.to_le_bytes());
        hdr.extend_from_slice(&44_100u32.to_le_bytes());
        hdr.extend_from_slice(&2u16.to_le_bytes());
        hdr.extend_from_slice(&16u16.to_le_bytes());
        hdr.extend_from_slice(b"data");
        hdr.extend_from_slice(&4_321_800u32.to_le_bytes());
        std::fs::write(&over_dur, &hdr).unwrap();
        let err = validate_wav_output(&over_dur, Some("Samantha"), 42).await.unwrap_err();
        assert!(err.to_string().contains("duration limit"), "{err}");
        assert!(!over_dur.exists());

        // Oversized output (> MAX_WAV_BYTES) is rejected and deleted.
        let over_size = dir.path().join("big.wav");
        std::fs::write(&over_size, vec![0u8; usize::try_from(MAX_WAV_BYTES).unwrap() + 1]).unwrap();
        let err = validate_wav_output(&over_size, Some("Cellos"), 55).await.unwrap_err();
        assert!(err.to_string().contains("size limit"), "{err}");
        assert!(!over_size.exists());
    }

    #[test]
    fn novelty_macos_voices_are_filtered_while_normal_voices_stay() {
        for novelty in ["Cellos", "Bells", "Organ", "Bubbles", "Boing", "Zarvox", "Bad News", "Good News"] {
            assert!(is_novelty_macos_voice(novelty), "expected {novelty} to be filtered");
        }
        for normal in ["Samantha", "Lekha", "Daniel", "Rishi", "Karen", ""] {
            assert!(!is_novelty_macos_voice(normal), "expected {normal} to be kept");
        }
    }
}
