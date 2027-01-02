//! Local Neural TTS synthesizer & pure-Rust permissive G2P (`local:kokoro:*`).
//!
//! Zero GPL dependencies (`espeak-ng` is never linked). Provides:
//! - Rule-based Devanagari → IPA phonemizer for Hindi (vowels, matras, consonants, halant,
//!   anusvara, nukta, and basic schwa deletion).
//! - Clean English + Roman-Hinglish lexicon + grapheme-to-IPA phonemizer.
//! - Kokoro vocabulary token-ID encoder (`text_to_tokens`) with sentence-aware chunking.
//! - In-process ONNX Runtime inference via `ort` (`load-dynamic`) pinned to 2 CPU threads so
//!   synthesis steals 0% GPU from games or `wgpu`, with pure-Rust NPZ/NPY voice embedding
//!   loading, single-slot concurrency gate, lazy-load + real 15-min idle session unload, WAV
//!   bounds validation, and optional external runner override (`FERROCAST_TTS_RUNNER`).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::Engine;
use crate::tts_model::{KOKORO_SPEC, LOCAL_VOICES, ORT_RUNTIME_FILE, is_model_installed_at, local_voice};

/// Unload in-memory ONNX session after 15 minutes without alerts.
pub const IDLE_UNLOAD: Duration = Duration::from_secs(900);

/// Maximum Kokoro token context length (excluding BOS/EOS pad tokens).
const MAX_KOKORO_TOKENS: usize = 510;

/// Kokoro-82M v1.0 native audio output sample rate (Hz, mono).
const KOKORO_SAMPLE_RATE: u32 = 24_000;

/// Kokoro speaker style embedding dimension (`shape = (510, 1, 256)`).
const KOKORO_STYLE_DIM: usize = 256;

/// Hard upper bound for a single `.npy` voice style table inside `voices-v1.0.bin` (2 MiB).
const MAX_VOICE_NPY_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum local neural synthesis requests permitted to wait or run at once (matches `speech.rs`).
const MAX_QUEUED: usize = 16;

/// Process-wide dynamically loaded ONNX Runtime environment (`ort::init_from` binds once).
static ORT_ENV: Mutex<Option<Arc<ort::environment::Environment>>> = Mutex::new(None);

/// Backend abstraction for local neural TTS synthesis returning valid PCM WAV bytes.
pub trait LocalNeuralBackend: Send + Sync + std::fmt::Debug {
    fn synthesize(&self, voice_id: &str, text: &str, model_dir: &Path) -> Result<Vec<u8>, String>;

    /// Whether this build/platform can run the local neural voice pack once downloaded.
    fn is_runtime_supported(&self) -> bool {
        true
    }

    /// Whether the underlying synthesis runtime (e.g. ONNX dylib, external helper, or test fake)
    /// is present and ready to synthesize right now.
    fn is_runtime_ready(&self, _model_dir: &Path) -> bool {
        true
    }

    /// Frees any cached in-memory ONNX session / voice embeddings when idle or when the model
    /// pack is removed.
    fn unload_idle(&self) {}

    /// Cancellable, deadline-bounded synthesis entry point. Backends spawning external processes
    /// or running multi-chunk inference override this to stop cleanly when `cancel` becomes
    /// `true` or `deadline` passes.
    fn synthesize_with_cancel(
        &self,
        voice_id: &str,
        text: &str,
        model_dir: &Path,
        _cancel: &AtomicBool,
        _deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        self.synthesize(voice_id, text, model_dir)
    }
}

type CancelRegistry = Arc<Mutex<Vec<(u64, Arc<AtomicBool>)>>>;

/// Per-engine runtime state for local neural synthesis:
/// - `gate`: `Semaphore(1)` so synthesis never spawns concurrent CPU spikes while gaming.
/// - `queued`: bounded waiter counter (`MAX_QUEUED`) so alert floods don't build unbounded queues.
/// - `last_used` / `loaded_model_dir`: lazy-load + 15-min idle unload tracking.
/// - `active_cancels`: live synthesis cancel tokens signalled immediately by `unload_now()`.
/// - `backend`: replaceable backend (default in-process ONNX runner or test fake).
#[derive(Debug)]
pub(crate) struct LocalNeuralRuntime {
    gate: Arc<tokio::sync::Semaphore>,
    queued: AtomicUsize,
    loaded_model_dir: Mutex<Option<PathBuf>>,
    last_used: Mutex<Option<Instant>>,
    idle_timer: Mutex<Option<tokio::task::AbortHandle>>,
    active_cancels: CancelRegistry,
    next_synth_id: AtomicU64,
    unloaded_generation: AtomicU64,
    backend: Mutex<Arc<dyn LocalNeuralBackend>>,
}

impl Default for LocalNeuralRuntime {
    fn default() -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            queued: AtomicUsize::new(0),
            loaded_model_dir: Mutex::new(None),
            last_used: Mutex::new(None),
            idle_timer: Mutex::new(None),
            active_cancels: Arc::new(Mutex::new(Vec::new())),
            next_synth_id: AtomicU64::new(1),
            unloaded_generation: AtomicU64::new(0),
            backend: Mutex::new(Arc::new(DefaultLocalNeuralBackend::default())),
        }
    }
}

impl LocalNeuralRuntime {
    fn take_idle_backend(&self, now: Instant) -> Option<Arc<dyn LocalNeuralBackend>> {
        let should_unload = {
            let mut last = self.last_used.lock().unwrap_or_else(|p| p.into_inner());
            let mut loaded = self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(prev) = *last
                && now.saturating_duration_since(prev) >= IDLE_UNLOAD
            {
                *loaded = None;
                *last = None;
                true
            } else {
                false
            }
        };
        should_unload.then(|| self.backend.lock().unwrap_or_else(|p| p.into_inner()).clone())
    }

    /// Checks if the idle threshold has elapsed and unloads cached session state if so.
    /// Returns `false` if a synthesis currently holds the concurrency gate.
    #[cfg(test)]
    pub(crate) fn maybe_unload_if_idle(&self, now: Instant) -> bool {
        let Ok(_permit) = self.gate.try_acquire() else {
            return false;
        };
        if let Some(backend) = self.take_idle_backend(now) {
            if let Some(handle) = self.idle_timer.lock().unwrap_or_else(|p| p.into_inner()).take() {
                handle.abort();
            }
            backend.unload_idle();
            true
        } else {
            false
        }
    }

    /// Immediately cancels any active synthesis and unloads any cached session (called when the
    /// user removes the local model pack or during engine shutdown).
    pub(crate) fn unload_now(&self) {
        self.unloaded_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(handle) = self.idle_timer.lock().unwrap_or_else(|p| p.into_inner()).take() {
            handle.abort();
        }
        {
            let cancels = self.active_cancels.lock().unwrap_or_else(|p| p.into_inner());
            for (_, token) in cancels.iter() {
                token.store(true, Ordering::Release);
            }
        }
        *self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner()) = None;
        *self.last_used.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let backend = self.backend.lock().unwrap_or_else(|p| p.into_inner()).clone();
        backend.unload_idle();
    }

    pub(crate) fn mark_loaded(&self, dir: &Path, now: Instant) {
        *self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner()) = Some(dir.to_path_buf());
        *self.last_used.lock().unwrap_or_else(|p| p.into_inner()) = Some(now);
    }

    pub(crate) fn schedule_idle_unload(&self, inner: Weak<crate::Inner>) {
        let mut slot = self.idle_timer.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = slot.take() {
            prev.abort();
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task = handle.spawn(async move {
                tokio::time::sleep(IDLE_UNLOAD).await;
                let Some(inner) = inner.upgrade() else { return };
                let rt = &inner.local_neural;
                let Ok(permit) = rt.gate.clone().try_acquire_owned() else { return };
                if let Some(backend) = rt.take_idle_backend(Instant::now()) {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        backend.unload_idle();
                    })
                    .await;
                }
            });
            *slot = Some(task.abort_handle());
        }
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

struct LoadedKokoroSession {
    model_dir: PathBuf,
    session: ort::session::Session,
    tokens_input_name: String,
    voices: HashMap<String, Vec<f32>>,
}

impl std::fmt::Debug for LoadedKokoroSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedKokoroSession")
            .field("model_dir", &self.model_dir)
            .field("tokens_input_name", &self.tokens_input_name)
            .field("voices_count", &self.voices.len())
            .finish()
    }
}

/// Default CPU-friendly in-process ONNX Runtime backend (`ort` with `load-dynamic`), pinned to
/// 2 intra-op CPU threads so local TTS steals 0% GPU from games or the Studio compositor.
/// Also honours an explicit `FERROCAST_TTS_RUNNER` override when configured.
#[derive(Debug, Default)]
pub struct DefaultLocalNeuralBackend {
    loaded: Mutex<Option<LoadedKokoroSession>>,
}

pub(crate) fn find_ort_dylib(model_dir: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        let pb = PathBuf::from(p.trim());
        if std::fs::metadata(&pb).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Some(pb);
        }
    }
    if let Some(rt) = ORT_RUNTIME_FILE {
        let in_model = model_dir.join(rt.name);
        if std::fs::metadata(&in_model).is_ok_and(|m| m.is_file() && m.len() == rt.bytes) {
            return Some(in_model);
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            let beside = parent.join(rt.name);
            if std::fs::metadata(&beside).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return Some(beside);
            }
        }
    }
    None
}

pub(crate) fn find_runner_binary(model_dir: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FERROCAST_TTS_RUNNER") {
        let pb = PathBuf::from(p.trim());
        if std::fs::metadata(&pb).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Some(pb);
        }
    }
    let bin_name = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
    let in_model = model_dir.join(bin_name);
    if std::fs::metadata(&in_model).is_ok_and(|m| m.is_file() && m.len() > 0) {
        return Some(in_model);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let beside = parent.join(bin_name);
        if std::fs::metadata(&beside).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Some(beside);
        }
    }
    None
}

fn ensure_ort_environment(dylib_path: &Path) -> Result<Arc<ort::environment::Environment>, String> {
    let mut guard = ORT_ENV.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(env) = guard.as_ref() {
        return Ok(env.clone());
    }
    let builder = ort::init_from(dylib_path)
        .map_err(|e| format!("couldn't load ONNX Runtime library ({}): {e}", dylib_path.display()))?;
    let env = Arc::new(
        builder
            .with_name("ferrocast_tts")
            .with_telemetry(false)
            .build()
            .map_err(|e| format!("couldn't start ONNX Runtime environment: {e}"))?,
    );
    *guard = Some(env.clone());
    Ok(env)
}

/// Extracts the raw value slice following `'key':` or `"key":` in a NumPy `.npy` header dict.
fn npy_header_field<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    for quote in ['\'', '"'] {
        let needle = format!("{quote}{key}{quote}");
        let mut search_from = 0;
        while let Some(rel) = header[search_from..].find(&needle) {
            let idx = search_from + rel;
            let boundary_ok =
                idx == 0 || matches!(header.as_bytes()[idx - 1], b'{' | b',' | b' ' | b'\t' | b'\n' | b'\r');
            let after = idx + needle.len();
            if boundary_ok && let Some(colon_rel) = header[after..].find(':') {
                let between = &header[after..after + colon_rel];
                if between.chars().all(|c| c.is_ascii_whitespace()) {
                    return Some(header[after + colon_rel + 1..].trim_start());
                }
            }
            search_from = after;
        }
    }
    None
}

fn parse_npy_shape(header: &str) -> Result<Vec<usize>, String> {
    let rest = npy_header_field(header, "shape").ok_or("missing shape in NPY voice embedding")?;
    let inner = rest.strip_prefix('(').ok_or("invalid shape tuple in NPY voice embedding")?;
    let close = inner.find(')').ok_or("unterminated shape tuple in NPY voice embedding")?;
    let dims: Result<Vec<usize>, _> = inner[..close]
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<usize>().map_err(|_| format!("invalid shape dimension '{part}' in NPY header")))
        .collect();
    dims
}

/// Parses a NumPy `.npy` v1.0 / v2.0 little-endian `<f4` C-order style tensor of shape
/// `(N, 1, 256)` or `(N, 256)` into a flat `Vec<f32>` of `N * 256` finite floats.
fn parse_npy_f32_style_table(bytes: &[u8]) -> Result<Vec<f32>, String> {
    if bytes.len() < 10 || &bytes[0..6] != b"\x93NUMPY" {
        return Err("invalid NPY magic in voice embedding".into());
    }
    let major = bytes[6];
    let (hdr_start, hdr_len) = match major {
        1 => (10usize, u16::from_le_bytes([bytes[8], bytes[9]]) as usize),
        2 | 3 => {
            if bytes.len() < 12 {
                return Err("truncated NPY v2 header".into());
            }
            (12usize, u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize)
        }
        other => return Err(format!("unsupported NPY version {other}")),
    };
    let data_start = hdr_start.checked_add(hdr_len).ok_or("NPY header length overflow")?;
    if data_start > bytes.len() {
        return Err("truncated NPY header".into());
    }
    let header = std::str::from_utf8(&bytes[hdr_start..data_start]).map_err(|_| "non-UTF8 NPY header")?;
    let descr = npy_header_field(header, "descr").ok_or("missing descr in NPY voice embedding")?;
    if !(descr.starts_with("'<f4'")
        || descr.starts_with("\"<f4\"")
        || descr.starts_with("'f4'")
        || descr.starts_with("\"f4\""))
    {
        return Err(format!("unsupported NPY dtype in voice embedding: {}", header.trim()));
    }
    let fortran = npy_header_field(header, "fortran_order").ok_or("missing fortran_order in NPY voice embedding")?;
    let is_c_order = fortran.strip_prefix("False").is_some_and(|rest| {
        rest.is_empty() || matches!(rest.as_bytes()[0], b',' | b'}' | b' ' | b'\t' | b'\n' | b'\r')
    });
    if !is_c_order {
        return Err("Fortran-order NPY voice embeddings are not supported".into());
    }
    let shape = parse_npy_shape(header)?;
    let n_rows = match shape.as_slice() {
        [n, KOKORO_STYLE_DIM] | [n, 1, KOKORO_STYLE_DIM] if *n >= 1 => *n,
        _ => return Err(format!("unexpected voice embedding shape: {shape:?}")),
    };
    let expected_floats = n_rows.checked_mul(KOKORO_STYLE_DIM).ok_or("voice embedding shape overflow")?;

    let data = &bytes[data_start..];
    if !data.len().is_multiple_of(4) {
        return Err("voice embedding data is not 4-byte aligned".into());
    }
    let floats: Vec<f32> = data.as_chunks::<4>().0.iter().map(|chunk| f32::from_le_bytes(*chunk)).collect();
    if floats.len() != expected_floats {
        return Err(format!("voice embedding float count {} does not match shape {shape:?}", floats.len()));
    }
    if !floats.iter().all(|x| x.is_finite()) {
        return Err("voice embedding contains non-finite values".into());
    }
    Ok(floats)
}

/// Loads our required Kokoro speaker style tables from the `voices-v1.0.bin` NPZ archive.
fn load_voices_npz(voices_path: &Path) -> Result<HashMap<String, Vec<f32>>, String> {
    let file = std::fs::File::open(voices_path)
        .map_err(|e| format!("couldn't open local voice pack ({}): {e}", voices_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("local voice embeddings archive is corrupted: {e}"))?;
    let mut voices = HashMap::with_capacity(LOCAL_VOICES.len());
    for v in LOCAL_VOICES {
        let entry_name = format!("{}.npy", v.speaker_id);
        let mut entry = archive
            .by_name(&entry_name)
            .map_err(|e| format!("voice '{}' missing from voice pack: {e}", v.speaker_id))?;
        let declared = entry.size();
        if declared > MAX_VOICE_NPY_BYTES {
            return Err(format!(
                "voice '{}' entry exceeds maximum size ({declared} > {MAX_VOICE_NPY_BYTES} bytes)",
                v.speaker_id
            ));
        }
        let cap = (declared as usize).min(MAX_VOICE_NPY_BYTES as usize);
        let mut buf = Vec::with_capacity(cap);
        (&mut entry)
            .take(MAX_VOICE_NPY_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("couldn't read voice '{}': {e}", v.speaker_id))?;
        if buf.len() > MAX_VOICE_NPY_BYTES as usize {
            return Err(format!("voice '{}' entry exceeded {MAX_VOICE_NPY_BYTES} bytes while reading", v.speaker_id));
        }
        let table = parse_npy_f32_style_table(&buf)?;
        voices.insert(v.speaker_id.to_string(), table);
    }
    Ok(voices)
}

fn trim_space_tokens(slice: &[i64]) -> &[i64] {
    let Some(start) = slice.iter().position(|&t| t != 16) else {
        return &[];
    };
    let end = slice.iter().rposition(|&t| t != 16).map_or(start, |p| p + 1);
    &slice[start..end]
}

fn push_clean_chunk(chunks: &mut Vec<Vec<i64>>, slice: &[i64]) {
    let trimmed = trim_space_tokens(slice);
    if trimmed.is_empty() {
        return;
    }
    // Punctuation/space-only tails (e.g. a trailing `.` or `!`) must never be synthesized as
    // standalone chunks; merge into the previous chunk if it fits, otherwise drop.
    let only_punct_or_space = trimmed.iter().all(|&t| (1..=16).contains(&t));
    if only_punct_or_space {
        if let Some(prev) = chunks.last_mut()
            && prev.len() + trimmed.len() <= MAX_KOKORO_TOKENS
        {
            prev.extend_from_slice(trimmed);
        }
        return;
    }
    chunks.push(trimmed.to_vec());
}

/// Splits raw IPA token IDs (without BOS/EOS 0 pads) into sentence/clause-aware chunks of at most
/// `MAX_KOKORO_TOKENS` tokens so long alerts speak completely without hitting Kokoro's 512 limit.
fn split_token_chunks(raw_tokens: &[i64]) -> Vec<Vec<i64>> {
    let raw_tokens = trim_space_tokens(raw_tokens);
    if raw_tokens.is_empty() {
        return Vec::new();
    }
    if raw_tokens.len() <= MAX_KOKORO_TOKENS {
        let mut chunks = Vec::new();
        push_clean_chunk(&mut chunks, raw_tokens);
        return chunks;
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < raw_tokens.len() {
        let remaining = raw_tokens.len() - start;
        if remaining <= MAX_KOKORO_TOKENS {
            push_clean_chunk(&mut chunks, &raw_tokens[start..]);
            break;
        }
        let window = &raw_tokens[start..start + MAX_KOKORO_TOKENS];
        // Prefer breaking after sentence punctuation (., !, ?, ;), then comma/colon, then space.
        let split_at = window
            .iter()
            .rposition(|&t| matches!(t, 4 | 5 | 6 | 1))
            .map(|p| p + 1)
            .filter(|&p| p >= MAX_KOKORO_TOKENS / 4)
            .or_else(|| {
                window.iter().rposition(|&t| matches!(t, 3 | 2)).map(|p| p + 1).filter(|&p| p >= MAX_KOKORO_TOKENS / 4)
            })
            .or_else(|| window.iter().rposition(|&t| t == 16).map(|p| p + 1).filter(|&p| p > 0))
            .unwrap_or(MAX_KOKORO_TOKENS);
        push_clean_chunk(&mut chunks, &raw_tokens[start..start + split_at]);
        start += split_at;
        while start < raw_tokens.len() && raw_tokens[start] == 16 {
            start += 1;
        }
    }
    chunks
}

/// Encodes mono 24 kHz float samples (`[-1.0, 1.0]`) into a standard 44-byte RIFF/WAVE 16-bit
/// signed PCM WAV buffer, rejecting all-non-finite or >1% non-finite model outputs and applying a
/// 5 ms edge de-click fade.
fn encode_pcm16_wav_24k(samples: &[f32]) -> Result<Vec<u8>, String> {
    if samples.is_empty() {
        return Err("local neural TTS produced empty audio".into());
    }
    let non_finite = samples.iter().filter(|s| !s.is_finite()).count();
    if non_finite == samples.len() || non_finite.saturating_mul(100) > samples.len() {
        return Err("local neural TTS produced corrupt non-finite audio".into());
    }
    let data_len = samples.len().checked_mul(2).ok_or("local neural TTS output too large for WAV")?;
    let data_bytes = u32::try_from(data_len).map_err(|_| "local neural TTS output too large for WAV".to_string())?;
    let riff_size = 36u32.checked_add(data_bytes).ok_or("local neural TTS output too large for WAV")?;
    let total_bytes = 44usize.checked_add(data_len).ok_or("local neural TTS output too large for WAV")?;
    let fade_len = (KOKORO_SAMPLE_RATE as usize / 200).min(samples.len() / 4); // 5 ms
    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&KOKORO_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(KOKORO_SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    let n = samples.len();
    for (idx, &raw) in samples.iter().enumerate() {
        let mut s = if raw.is_finite() { raw.clamp(-0.99, 0.99) } else { 0.0 };
        if fade_len > 0 {
            if idx < fade_len {
                s *= idx as f32 / fade_len as f32;
            } else if idx >= n - fade_len {
                s *= (n - 1 - idx) as f32 / fade_len as f32;
            }
        }
        let pcm = (s * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    Ok(out)
}

impl DefaultLocalNeuralBackend {
    fn synthesize_in_process(
        &self,
        speaker_id: &str,
        raw_tokens: &[i64],
        model_dir: &Path,
        dylib_path: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        let chunks = split_token_chunks(raw_tokens);
        if chunks.is_empty() {
            return Err("Nothing to speak.".into());
        }

        let mut guard = self.loaded.lock().unwrap_or_else(|p| p.into_inner());
        let needs_load = guard.as_ref().is_none_or(|s| s.model_dir != model_dir);
        if needs_load {
            let env = ensure_ort_environment(dylib_path)?;
            let model_path = model_dir.join(KOKORO_SPEC.files[0].name);
            let voices_path = model_dir.join(KOKORO_SPEC.files[1].name);
            let session = ort::session::Session::builder(&env)
                .map_err(|e| format!("couldn't create ONNX session builder: {e}"))?
                .with_optimization_level(ort::session::builder::GraphOptimizationLevel::Level3)
                .map_err(|e| format!("couldn't set ONNX optimization level: {e}"))?
                .with_intra_threads(2)
                .map_err(|e| format!("couldn't set ONNX CPU threads: {e}"))?
                .with_inter_threads(1)
                .map_err(|e| format!("couldn't set ONNX inter threads: {e}"))?
                .with_parallel_execution(false)
                .map_err(|e| format!("couldn't configure ONNX execution mode: {e}"))?
                .commit_from_file(&model_path)
                .map_err(|e| format!("couldn't load Kokoro ONNX model: {e}"))?;
            let tokens_input_name = session
                .inputs()
                .iter()
                .map(|o| o.name())
                .find(|&n| n == "tokens" || n == "input_ids")
                .unwrap_or("tokens")
                .to_string();
            let voices = load_voices_npz(&voices_path)?;
            *guard =
                Some(LoadedKokoroSession { model_dir: model_dir.to_path_buf(), session, tokens_input_name, voices });
        }

        let loaded = guard.as_mut().ok_or("local TTS session wasn't initialized")?;
        let voice_table = loaded
            .voices
            .get(speaker_id)
            .ok_or_else(|| format!("voice '{speaker_id}' isn't available in the local voice pack"))?
            .clone();
        let max_style_rows = voice_table.len() / KOKORO_STYLE_DIM;
        if max_style_rows == 0 {
            return Err(format!("voice '{speaker_id}' style table is empty"));
        }

        let mut all_samples: Vec<f32> = Vec::new();
        let pause_samples = (KOKORO_SAMPLE_RATE as usize) * 80 / 1000; // 80 ms between chunks
        for (chunk_idx, chunk) in chunks.iter().enumerate() {
            if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err("local neural TTS timed out".into());
            }
            // Kokoro indexes style vectors zero-based by unpadded phoneme count (`n - 1`).
            let style_row = chunk.len().saturating_sub(1).min(max_style_rows - 1);
            let style_start = style_row * KOKORO_STYLE_DIM;
            let style_vec = voice_table[style_start..style_start + KOKORO_STYLE_DIM].to_vec();

            let mut padded = Vec::with_capacity(chunk.len() + 2);
            padded.push(0i64);
            padded.extend_from_slice(chunk);
            padded.push(0i64);
            let seq_len = padded.len();

            let tokens_tensor = ort::value::Tensor::from_array(([1usize, seq_len], padded))
                .map_err(|e| format!("couldn't build token tensor: {e}"))?;
            let style_tensor = ort::value::Tensor::from_array(([1usize, KOKORO_STYLE_DIM], style_vec))
                .map_err(|e| format!("couldn't build style tensor: {e}"))?;
            let speed_tensor = ort::value::Tensor::from_array(([1usize], vec![1.0f32]))
                .map_err(|e| format!("couldn't build speed tensor: {e}"))?;

            let run_options = Arc::new(
                ort::session::RunOptions::new().map_err(|e| format!("couldn't create ONNX run options: {e}"))?,
            );
            let finished = (Mutex::new(false), std::sync::Condvar::new());
            let tokens_key = loaded.tokens_input_name.as_str();
            let outputs = std::thread::scope(|s| {
                let ro = Arc::clone(&run_options);
                let fin = &finished;
                s.spawn(move || {
                    let mut done = fin.0.lock().unwrap_or_else(|p| p.into_inner());
                    while !*done {
                        if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                            let _ = ro.terminate();
                            break;
                        }
                        let wait = deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(25));
                        let (guard, _) = fin.1.wait_timeout(done, wait).unwrap_or_else(|p| p.into_inner());
                        done = guard;
                    }
                });
                let res = loaded.session.run_with_options(
                    ort::inputs![
                        tokens_key => tokens_tensor,
                        "style" => style_tensor,
                        "speed" => speed_tensor,
                    ],
                    &*run_options,
                );
                {
                    let mut done = finished.0.lock().unwrap_or_else(|p| p.into_inner());
                    *done = true;
                    finished.1.notify_all();
                }
                res
            })
            .map_err(|e| {
                if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                    "local neural TTS timed out".to_string()
                } else {
                    format!("Kokoro inference failed: {e}")
                }
            })?;
            if outputs.len() == 0 {
                return Err("Kokoro inference produced no outputs".into());
            }
            let (_shape, audio_slice) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("couldn't extract Kokoro audio output: {e}"))?;

            let max_samples = (KOKORO_SAMPLE_RATE as usize) * (super::MAX_WAV_DURATION_MS as usize) / 1000;
            let pause = if chunk_idx > 0 && !all_samples.is_empty() { pause_samples } else { 0 };
            if all_samples.len().saturating_add(pause).saturating_add(audio_slice.len()) > max_samples {
                return Err("the local neural voice output exceeded the duration limit".into());
            }
            if pause > 0 {
                all_samples.resize(all_samples.len() + pause, 0.0);
            }
            all_samples.extend_from_slice(audio_slice);
        }

        encode_pcm16_wav_24k(&all_samples)
    }

    fn synthesize_via_external_runner(
        runner: &Path,
        voice: &crate::tts_model::LocalNeuralVoice,
        phonemes: &str,
        tokens: &[i64],
        model_dir: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        let work_out = std::env::temp_dir().join(format!(
            "ferrocast-kokoro-{}-{}.wav",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        ));
        let payload = json!({
            "voice_id": voice.id,
            "speaker_id": voice.speaker_id,
            "language": voice.language,
            "phonemes": phonemes,
            "tokens": tokens,
            "model_dir": model_dir,
            "out_wav": work_out,
            "intra_threads": 2,
        });

        let mut child = std::process::Command::new(runner)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| format!("couldn't start local TTS runner: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(payload.to_string().as_bytes());
        }
        let stderr_reader = child.stderr.take().map(|mut err_pipe| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = err_pipe.read_to_end(&mut buf);
                buf
            })
        });

        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = std::fs::remove_file(&work_out);
                        if let Some(handle) = stderr_reader {
                            let _ = handle.join();
                        }
                        return Err("local neural TTS timed out".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&work_out);
                    if let Some(handle) = stderr_reader {
                        let _ = handle.join();
                    }
                    return Err(format!("local TTS runner failed: {e}"));
                }
            }
        };
        let stderr_bytes = stderr_reader.and_then(|h| h.join().ok()).unwrap_or_default();
        if !status.success() {
            let _ = std::fs::remove_file(&work_out);
            let err = String::from_utf8_lossy(&stderr_bytes);
            return Err(format!("local TTS runner exited {status}: {}", err.trim()));
        }
        let wav = std::fs::read(&work_out).map_err(|e| format!("couldn't read local TTS audio: {e}"));
        let _ = std::fs::remove_file(&work_out);
        wav
    }
}

impl LocalNeuralBackend for DefaultLocalNeuralBackend {
    fn is_runtime_supported(&self) -> bool {
        ORT_RUNTIME_FILE.is_some()
            || std::env::var_os("ORT_DYLIB_PATH").is_some()
            || std::env::var_os("FERROCAST_TTS_RUNNER").is_some()
    }

    fn is_runtime_ready(&self, model_dir: &Path) -> bool {
        find_ort_dylib(model_dir).is_some() || find_runner_binary(model_dir).is_some()
    }

    fn unload_idle(&self) {
        *self.loaded.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn synthesize(&self, voice_id: &str, text: &str, model_dir: &Path) -> Result<Vec<u8>, String> {
        let cancel = AtomicBool::new(false);
        self.synthesize_with_cancel(voice_id, text, model_dir, &cancel, Instant::now() + super::SYNTH_TIMEOUT)
    }

    fn synthesize_with_cancel(
        &self,
        voice_id: &str,
        text: &str,
        model_dir: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<Vec<u8>, String> {
        if !is_model_installed_at(model_dir, &KOKORO_SPEC) {
            return Err("Local neural TTS model files are missing.".into());
        }
        let voice = local_voice(voice_id).ok_or_else(|| format!("Unknown local neural voice: {voice_id}"))?;
        let phonemes = phonemize(text, voice.language);
        let vocab = kokoro_vocab();
        let raw_tokens: Vec<i64> = phonemes.chars().filter_map(|ch| vocab.get(&ch).copied()).collect();
        if raw_tokens.is_empty() {
            return Err("Nothing to speak.".into());
        }

        // Explicit external runner override takes precedence when configured.
        if let Ok(env_runner) = std::env::var("FERROCAST_TTS_RUNNER") {
            let pb = PathBuf::from(env_runner.trim());
            if pb.is_file() {
                let mut padded = Vec::with_capacity(raw_tokens.len().min(MAX_KOKORO_TOKENS) + 2);
                padded.push(0);
                padded.extend_from_slice(&raw_tokens[..raw_tokens.len().min(MAX_KOKORO_TOKENS)]);
                padded.push(0);
                return Self::synthesize_via_external_runner(
                    &pb, voice, &phonemes, &padded, model_dir, cancel, deadline,
                );
            }
        }

        if let Some(dylib_path) = find_ort_dylib(model_dir) {
            return self.synthesize_in_process(voice.speaker_id, &raw_tokens, model_dir, &dylib_path, cancel, deadline);
        }

        if let Some(runner) = find_runner_binary(model_dir) {
            let mut padded = Vec::with_capacity(raw_tokens.len().min(MAX_KOKORO_TOKENS) + 2);
            padded.push(0);
            padded.extend_from_slice(&raw_tokens[..raw_tokens.len().min(MAX_KOKORO_TOKENS)]);
            padded.push(0);
            return Self::synthesize_via_external_runner(
                &runner, voice, &phonemes, &padded, model_dir, cancel, deadline,
            );
        }

        Err("Local neural voice runtime isn't available on this computer yet.".into())
    }
}

struct SynthCancelGuard {
    id: u64,
    token: Arc<AtomicBool>,
    registry: CancelRegistry,
}

impl Drop for SynthCancelGuard {
    fn drop(&mut self) {
        self.token.store(true, Ordering::Release);
        let mut reg = self.registry.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(pos) = reg.iter().position(|(id, _)| *id == self.id) {
            reg.swap_remove(pos);
        }
    }
}

struct NeuralQueueSlot<'a>(&'a AtomicUsize);

impl<'a> NeuralQueueSlot<'a> {
    fn take(counter: &'a AtomicUsize) -> Option<Self> {
        let before = counter.fetch_add(1, Ordering::AcqRel);
        if before >= MAX_QUEUED {
            counter.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(counter))
    }
}

impl Drop for NeuralQueueSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Engine {
    pub(crate) fn local_neural(&self) -> &LocalNeuralRuntime {
        &self.inner.local_neural
    }

    pub(crate) fn local_neural_runtime_supported(&self) -> bool {
        let backend = self.local_neural().backend.lock().unwrap_or_else(|p| p.into_inner()).clone();
        backend.is_runtime_supported()
    }

    pub(crate) fn local_neural_runtime_ready(&self, model_dir: &Path) -> bool {
        let backend = self.local_neural().backend.lock().unwrap_or_else(|p| p.into_inner()).clone();
        backend.is_runtime_ready(model_dir)
    }

    /// Replaces the local neural synthesis backend for tests.
    #[cfg(test)]
    pub(crate) fn set_local_neural_backend_for_test(&self, backend: Arc<dyn LocalNeuralBackend>) {
        *self.local_neural().backend.lock().unwrap_or_else(|p| p.into_inner()) = backend;
    }

    /// Synthesizes `text` using the installed local neural voice (`local:kokoro:*`), respecting
    /// the single-slot CPU concurrency gate, bounded waiter queue, lazy-load / idle-unload state,
    /// and WAV bounds.
    pub(crate) async fn synthesize_local_neural(
        &self,
        voice_id: &str,
        text: &str,
        model_dir: &Path,
    ) -> Result<Vec<u8>, String> {
        let safe = ferrocast_core::tts::sanitize_synth_text(text);
        if safe.is_empty() {
            return Err("nothing to speak".into());
        }
        let rt = self.local_neural();
        let Some(_queue_slot) = NeuralQueueSlot::take(&rt.queued) else {
            return Err("too many local neural voice lines are waiting".into());
        };

        let permit =
            rt.gate.clone().acquire_owned().await.map_err(|_| "local neural voice queue closed".to_string())?;
        // Abort any pending idle timer right after taking the concurrency gate so it cannot wake
        // and race against this synthesis.
        if let Some(handle) = rt.idle_timer.lock().unwrap_or_else(|p| p.into_inner()).take() {
            handle.abort();
        }
        let synth_unload_gen = rt.unloaded_generation.load(Ordering::Acquire);
        let backend = rt.backend.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let voice_owned = voice_id.to_string();
        let dir_owned = model_dir.to_path_buf();
        let cancel = Arc::new(AtomicBool::new(false));
        let synth_id = rt.next_synth_id.fetch_add(1, Ordering::Relaxed);
        {
            rt.active_cancels.lock().unwrap_or_else(|p| p.into_inner()).push((synth_id, cancel.clone()));
        }
        let cancel_guard =
            SynthCancelGuard { id: synth_id, token: cancel.clone(), registry: rt.active_cancels.clone() };
        let deadline = Instant::now() + super::SYNTH_TIMEOUT;

        // Keep `permit` inside the blocking task so the single-slot concurrency guarantee holds
        // until the synthesis thread and child process actually exit (even on timeout/cancellation).
        let synth_fut = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            backend.synthesize_with_cancel(&voice_owned, &safe, &dir_owned, &cancel, deadline)
        });
        let wav_res = match tokio::time::timeout(super::SYNTH_TIMEOUT, synth_fut).await {
            Ok(Ok(Ok(bytes))) => Ok(bytes),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(e)) => Err(format!("local TTS task failed: {e}")),
            Err(_) => {
                drop(cancel_guard);
                if rt.unloaded_generation.load(Ordering::Acquire) == synth_unload_gen {
                    // Track activity even on timeout so any session loaded before the timeout still
                    // gets unloaded automatically after `IDLE_UNLOAD`.
                    rt.mark_loaded(model_dir, Instant::now());
                    rt.schedule_idle_unload(Arc::downgrade(&self.inner));
                }
                return Err("local neural TTS timed out".into());
            }
        };
        drop(cancel_guard);
        if rt.unloaded_generation.load(Ordering::Acquire) == synth_unload_gen {
            // Track session residency on both success and failure paths and arm the 15-min idle timer.
            rt.mark_loaded(model_dir, Instant::now());
            rt.schedule_idle_unload(Arc::downgrade(&self.inner));
        }

        let wav = wav_res?;
        if wav.len() as u64 > super::MAX_WAV_BYTES {
            return Err("the local neural voice output exceeded the size limit".into());
        }
        let Some(dur_ms) = super::parse_wav_duration_ms(&wav) else {
            return Err("the local neural voice didn't produce a valid WAV file".into());
        };
        if dur_ms > super::MAX_WAV_DURATION_MS {
            return Err("the local neural voice output exceeded the duration limit".into());
        }

        Ok(wav)
    }
}

// ============================================================================
// Pure-Rust Permissive G2P + Kokoro Token Encoder (Zero GPL dependencies)
// ============================================================================

/// Converts `text` into IPA phonemes appropriate for `lang` (`"hi-IN"` or `"en-*"`).
/// Handles mixed Devanagari + Latin text cleanly so Hinglish / code-switched lines still encode.
pub fn phonemize(text: &str, lang: &str) -> String {
    let mut out = String::new();
    let prefer_hi = lang.to_ascii_lowercase().starts_with("hi");
    let mut i = 0;
    let chars: Vec<char> = text.chars().collect();

    while i < chars.len() {
        let c = chars[i];
        if is_devanagari(c) {
            let start = i;
            while i < chars.len() && is_devanagari(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            out.push_str(&phonemize_devanagari_word(&word));
        } else if c.is_ascii_alphabetic() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphabetic() || chars[i] == '\'') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if prefer_hi {
                out.push_str(&phonemize_hinglish_word(&word));
            } else {
                out.push_str(&phonemize_english_word(&word));
            }
        } else if matches!(c, '₹' | '$' | '€' | '£') && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
            let sym = c;
            i += 1;
            let (whole, next_i) = scan_grouped_digits(&chars, i);
            i = next_i;
            // Parse optional fractional cents/paise before appending currency unit (e.g. "$12.50").
            let frac = if chars.get(i) == Some(&'.') && chars.get(i + 1).is_some_and(char::is_ascii_digit) {
                i += 1;
                let f_start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                Some(chars[f_start..i].iter().collect::<String>())
            } else {
                None
            };
            out.push_str(&phonemize_number(&whole, prefer_hi));
            out.push(' ');
            out.push_str(match (sym, prefer_hi) {
                ('₹', true) => "ɾʊpəjeː",
                ('₹', false) => "ɹuːpiːz",
                ('$', _) => "dɑːlɚz",
                ('€', _) => "jʊɹoʊz",
                ('£', _) => "paʊndz",
                _ => "",
            });
            if let Some(f) = frac
                && f.bytes().any(|b| b != b'0')
            {
                out.push(' ');
                out.push_str(&phonemize_number(&f, prefer_hi));
            }
        } else if c.is_ascii_digit() {
            let (digits, next_i) = scan_grouped_digits(&chars, i);
            i = next_i;
            out.push_str(&phonemize_number(&digits, prefer_hi));
        } else if c == '।' || c == '॥' {
            out.push('.');
            i += 1;
        } else if c.is_whitespace() {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            i += 1;
        } else if matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '-') {
            out.push(c);
            i += 1;
        } else {
            i += 1;
        }
    }
    out.trim().to_string()
}

/// Encodes `text` into Kokoro v1.0 vocabulary token IDs wrapped with `[0, ...tokens, 0]`.
pub fn text_to_tokens(text: &str, lang: &str) -> Vec<i64> {
    let ipa = phonemize(text, lang);
    let vocab = kokoro_vocab();
    let mut ids = Vec::with_capacity(ipa.chars().count() + 2);
    ids.push(0);
    for ch in ipa.chars() {
        if let Some(&id) = vocab.get(&ch) {
            if ids.len() > MAX_KOKORO_TOKENS {
                break;
            }
            ids.push(id);
        }
    }
    ids.push(0);
    ids
}

fn is_devanagari(c: char) -> bool {
    ('\u{0900}'..='\u{097F}').contains(&c) && !matches!(c, '।' | '॥')
}

fn devanagari_vowel(c: char) -> Option<&'static str> {
    match c {
        'अ' => Some("ə"),
        'आ' => Some("aː"),
        'इ' => Some("ɪ"),
        'ई' => Some("iː"),
        'उ' => Some("ʊ"),
        'ऊ' => Some("uː"),
        'ऋ' => Some("ɾɪ"),
        'ए' => Some("eː"),
        'ऐ' => Some("ɛː"),
        'ओ' => Some("oː"),
        'औ' => Some("ɔː"),
        'ऑ' => Some("ɒ"),
        _ => None,
    }
}

fn devanagari_matra(c: char) -> Option<&'static str> {
    match c {
        '\u{093E}' => Some("aː"), // ा
        '\u{093F}' => Some("ɪ"),  // ि
        '\u{0940}' => Some("iː"), // ी
        '\u{0941}' => Some("ʊ"),  // ु
        '\u{0942}' => Some("uː"), // ू
        '\u{0943}' => Some("ɾɪ"), // ृ
        '\u{0947}' => Some("eː"), // े
        '\u{0948}' => Some("ɛː"), // ै
        '\u{094B}' => Some("oː"), // ो
        '\u{094C}' => Some("ɔː"), // ौ
        '\u{0949}' => Some("ɒ"),  // ॉ
        _ => None,
    }
}

fn devanagari_consonant(c: char, nukta: bool) -> Option<&'static str> {
    if nukta {
        return Some(match c {
            'क' => "q",
            'ख' => "x",
            'ग' => "ɣ",
            'ज' => "z",
            'ड' => "ɽ",
            'ढ' => "ɽʰ",
            'फ' => "f",
            _ => return devanagari_consonant(c, false),
        });
    }
    match c {
        'क' => Some("k"),
        'ख' => Some("kʰ"),
        'ग' => Some("ɡ"),
        'घ' => Some("ɡʰ"),
        'ङ' => Some("ŋ"),
        'च' => Some("ʧ"),
        'छ' => Some("ʧʰ"),
        'ज' => Some("ʤ"),
        'झ' => Some("ʤʰ"),
        'ञ' => Some("ɲ"),
        'ट' => Some("ʈ"),
        'ठ' => Some("ʈʰ"),
        'ड' => Some("ɖ"),
        'ढ' => Some("ɖʰ"),
        'ण' => Some("ɳ"),
        'त' => Some("t̪"),
        'थ' => Some("t̪ʰ"),
        'द' => Some("d̪"),
        'ध' => Some("d̪ʰ"),
        'न' => Some("n"),
        'प' => Some("p"),
        'फ' => Some("pʰ"),
        'ब' => Some("b"),
        'भ' => Some("bʰ"),
        'म' => Some("m"),
        'य' => Some("j"),
        'र' => Some("ɾ"),
        'ल' => Some("l"),
        'व' => Some("ʋ"),
        'श' => Some("ʃ"),
        'ष' => Some("ʂ"),
        'स' => Some("s"),
        'ह' => Some("h"),
        'ळ' => Some("l"),
        // Precomposed nukta codepoints (U+0958..=U+095F)
        '\u{0958}' => Some("q"),
        '\u{0959}' => Some("x"),
        '\u{095A}' => Some("ɣ"),
        '\u{095B}' => Some("z"),
        '\u{095C}' => Some("ɽ"),
        '\u{095D}' => Some("ɽʰ"),
        '\u{095E}' => Some("f"),
        '\u{095F}' => Some("j"),
        _ => None,
    }
}

/// Rule-based Devanagari word → IPA phonemizer with basic Hindi schwa-deletion.
fn phonemize_devanagari_word(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut consonant_count = 0usize;

    // Count consonants to avoid deleting schwa in single-consonant words (e.g. न / व).
    for &c in &chars {
        if devanagari_consonant(c, false).is_some() {
            consonant_count += 1;
        }
    }

    while i < chars.len() {
        let c = chars[i];
        if let Some(v) = devanagari_vowel(c) {
            out.push_str(v);
            i += 1;
            continue;
        }

        // Standard Hindi conjunct ज्ञ (ज + ् + ञ) is pronounced /ɡj/ (e.g. ज्ञान -> ɡjaːn).
        if c == 'ज' && chars.get(i + 1) == Some(&'\u{094D}') && chars.get(i + 2) == Some(&'ञ') {
            out.push_str("ɡj");
            i += 3;
            if i < chars.len() && chars[i] == '\u{094D}' {
                i += 1;
            } else if i < chars.len()
                && let Some(m) = devanagari_matra(chars[i])
            {
                out.push_str(m);
                i += 1;
            } else if i < chars.len() {
                out.push('ə');
            }
            continue;
        }

        // Check optional combining nukta right after base consonant.
        let has_nukta = chars.get(i + 1) == Some(&'\u{093C}');
        if let Some(cons) = devanagari_consonant(c, has_nukta) {
            out.push_str(cons);
            i += if has_nukta { 2 } else { 1 };

            if i < chars.len() && chars[i] == '\u{094D}' {
                // Halant / virama: suppress inherent schwa.
                i += 1;
            } else if i < chars.len()
                && let Some(m) = devanagari_matra(chars[i])
            {
                // Explicit vowel matra replaces inherent schwa.
                out.push_str(m);
                i += 1;
            } else {
                // Basic schwa deletion: drop word-final inherent schwa in multi-consonant words
                // unless followed by anusvara/chandrabindu/visarga or preceded by a conjunct.
                let at_word_end = i == chars.len();
                let prev_was_halant = i >= 2 && chars[i.saturating_sub(if has_nukta { 3 } else { 2 })] == '\u{094D}';
                if !(at_word_end && consonant_count >= 2 && !prev_was_halant) {
                    out.push('ə');
                }
            }
            continue;
        }

        match c {
            // Homorganic nasal for Anusvara before Devanagari stops (हिंदी -> hɪnd̪iː, मुंबई -> mʊmbəiː).
            '\u{0902}' => {
                let nasal = match chars.get(i + 1).copied() {
                    Some('क' | 'ख' | 'ग' | 'घ' | 'ङ') => 'ŋ',
                    Some('च' | 'छ' | 'ज' | 'झ' | 'ञ') => 'ɲ',
                    Some('ट' | 'ठ' | 'ड' | 'ढ' | 'ण') => 'ɳ',
                    Some('त' | 'थ' | 'द' | 'ध' | 'न') => 'n',
                    Some('प' | 'फ' | 'ब' | 'भ' | 'म') => 'm',
                    _ => '̃',
                };
                out.push(nasal);
            }
            '\u{0901}' => out.push('̃'),  // Chandrabindu
            '\u{0903}' => out.push('h'), // Visarga
            _ => {}
        }
        i += 1;
    }

    out
}

/// English permissive mini-lexicon for frequent streaming, function, & TTS preview words.
fn english_lexicon(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "a" => "ə",
        "about" => "əbaʊt",
        "all" => "ɔːl",
        "amazing" => "əmeɪzɪŋ",
        "an" => "æn",
        "and" => "ænd",
        "are" => "ɑːɹ",
        "asha" => "ɑːʃɑː",
        "awesome" => "ɔːsəm",
        "be" => "biː",
        "been" => "bɪn",
        "bits" => "bɪts",
        "bro" => "bɹoʊ",
        "but" => "bʌt",
        "by" => "baɪ",
        "channel" => "ʧænəl",
        "chat" => "ʧæt",
        "cheers" => "ʧɪɹz",
        "come" => "kʌm",
        "do" => "duː",
        "does" => "dʌz",
        "donated" => "doʊneɪtɪd",
        "donation" => "doʊneɪʃən",
        "done" => "dʌn",
        "dude" => "duːd",
        "every" => "ɛvɹi",
        "ferrocast" => "fɛɹoʊkæst",
        "follow" => "fɑːloʊ",
        "followed" => "fɑːloʊd",
        "for" => "fɔːɹ",
        "from" => "fɹʌm",
        "game" => "ɡeɪm",
        "gg" => "ʤiː ʤiː",
        "give" => "ɡɪv",
        "go" => "ɡoʊ",
        "good" => "ɡʊd",
        "great" => "ɡɹeɪt",
        "has" => "hæz",
        "have" => "hæv",
        "hello" => "həloʊ",
        "here" => "hɪɹ",
        "hey" => "heɪ",
        "hi" => "haɪ",
        "how" => "haʊ",
        "i" => "aɪ",
        "in" => "ɪn",
        "is" => "ɪz",
        "it" => "ɪt",
        "let" => "lɛt",
        "lets" => "lɛts",
        "live" => "laɪv",
        "love" => "lʌv",
        "message" => "mɛsɪʤ",
        "messages" => "mɛsɪʤɪz",
        "money" => "mʌni",
        "my" => "maɪ",
        "new" => "njuː",
        "nice" => "naɪs",
        "no" => "noʊ",
        "not" => "nɑːt",
        "now" => "naʊ",
        "of" => "ʌv",
        "ok" | "okay" => "oʊkeɪ",
        "on" => "ɑːn",
        "one" => "wʌn",
        "our" => "aʊɚ",
        "out" => "aʊt",
        "people" => "piːpəl",
        "play" => "pleɪ",
        "please" => "pliːz",
        "raid" => "ɹeɪd",
        "raided" => "ɹeɪdɪd",
        "said" => "sɛd",
        "so" => "soʊ",
        "some" => "sʌm",
        "sorry" => "sɑːɹi",
        "sound" => "saʊnd",
        "stream" => "stɹiːm",
        "sub" => "sʌb",
        "subscribe" => "səbskɹaɪb",
        "subscribed" => "səbskɹaɪbd",
        "super" => "suːpɚ",
        "thank" => "θæŋk",
        "thanks" => "θæŋks",
        "that" => "ðæt",
        "the" => "ðə",
        "their" => "ðɛɹ",
        "them" => "ðɛm",
        "then" => "ðɛn",
        "there" => "ðɛɹ",
        "these" => "ðiːz",
        "they" => "ðeɪ",
        "this" => "ðɪs",
        "those" => "ðoʊz",
        "tip" => "tɪp",
        "tipped" => "tɪpt",
        "to" => "tuː",
        "two" => "tuː",
        "very" => "vɛɹi",
        "viewer" => "vjuːɚ",
        "was" => "wʌz",
        "we" => "wiː",
        "welcome" => "wɛlkəm",
        "were" => "wɜːɹ",
        "what" => "wʌt",
        "when" => "wɛn",
        "where" => "wɛɹ",
        "who" => "huː",
        "why" => "waɪ",
        "will" => "wɪl",
        "with" => "wɪð",
        "world" => "wɜːɹld",
        "yes" => "jɛs",
        "you" => "juː",
        "your" | "youre" => "jʊɹ",
        _ => return None,
    })
}

/// Roman-Hinglish lexicon for everyday Indian streaming chat when speaking with a Hindi voice.
fn hinglish_lexicon(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "aaj" => "aːʤ",
        "aap" => "aːp",
        "abhi" => "əbʰiː",
        "accha" | "acha" => "əʧʰaː",
        "arey" | "arre" => "əɾeː",
        "badiya" | "badhiya" => "bəɽʰɪjaː",
        "bahut" | "bohot" => "bəhʊt̪",
        "bhai" => "bʰaːiː",
        "bhaiyo" => "bʰaːɪjoː",
        "chalo" => "ʧəloː",
        "dekho" => "d̪eːkʰoː",
        "dhanyawad" | "dhanyavaad" => "d̪ʰənjəʋaːd̪",
        "dost" => "d̪oːst̪",
        "ghar" => "ɡʰəɾ",
        "haan" | "ha" => "haː̃",
        "hai" => "hɛː",
        "hain" => "hɛː̃",
        "hum" => "həm",
        "jeeta" => "ʤiːt̪aː",
        "kab" => "kəb",
        "kahan" => "kəhaː̃",
        "kaisa" => "kɛːsaː",
        "kaise" => "kɛːseː",
        "kal" => "kəl",
        "kar" => "kəɾ",
        "karo" => "kəɾoː",
        "khel" => "kʰeːl",
        "kya" => "kjaː",
        "kyun" | "kyu" => "kjuː̃",
        "mast" => "məst̪",
        "mein" | "main" => "mɛː̃",
        "mera" => "meːɾaː",
        "meri" => "meːɾiː",
        "naam" => "naːm",
        "nahi" | "nahin" => "nəhiː̃",
        "namaste" => "nəməst̪eː",
        "op" => "oʊpiː",
        "paisa" => "pɛːsaː",
        "rupaye" | "rupees" => "ɾʊpəjeː",
        "sab" => "səb",
        "shukriya" => "ʃʊkɾɪjaː",
        "suno" => "sʊnoː",
        "tha" => "t̪ʰaː",
        "the" => "t̪ʰeː",
        "thi" => "t̪ʰiː",
        "tum" => "t̪ʊm",
        "woh" | "wo" => "ʋoː",
        "yaar" => "jaːɾ",
        "yeh" | "ye" => "jeː",
        _ => return None,
    })
}

/// Converts Roman-script words when speaking Hindi: checks Roman-Hinglish chat words first,
/// then falls back to English lexicon/rules for code-switched English words.
fn phonemize_hinglish_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase().replace('\'', "");
    if let Some(hi) = hinglish_lexicon(&lower) {
        return hi.to_string();
    }
    if let Some(en) = english_lexicon(&lower) {
        return en.to_string();
    }
    if lower.contains("bh")
        || lower.contains("dh")
        || lower.contains("gh")
        || lower.contains("kh")
        || lower.contains("jh")
    {
        let bytes = lower.as_bytes();
        let mut out = String::new();
        let mut i = 0;
        while i < bytes.len() {
            let rest = &lower[i..];
            let pair = if rest.starts_with("kh") {
                Some("kʰ")
            } else if rest.starts_with("gh") {
                Some("ɡʰ")
            } else if rest.starts_with("bh") {
                Some("bʰ")
            } else if rest.starts_with("dh") {
                Some("d̪ʰ")
            } else if rest.starts_with("th") {
                Some("t̪ʰ")
            } else if rest.starts_with("ph") {
                Some("pʰ")
            } else if rest.starts_with("ch") {
                Some("ʧ")
            } else if rest.starts_with("jh") {
                Some("ʤʰ")
            } else if rest.starts_with("sh") {
                Some("ʃ")
            } else if rest.starts_with("aa") {
                Some("aː")
            } else if rest.starts_with("ee") {
                Some("iː")
            } else if rest.starts_with("oo") {
                Some("uː")
            } else if rest.starts_with("ai") {
                Some("ɛː")
            } else if rest.starts_with("au") {
                Some("ɔː")
            } else {
                None
            };
            if let Some(ph) = pair {
                out.push_str(ph);
                i += 2;
                continue;
            }
            let ch = match bytes[i] {
                b'a' => "ə",
                b'e' => "eː",
                b'i' => "ɪ",
                b'o' => "oː",
                b'u' => "ʊ",
                b'g' => "ɡ",
                b'j' => "ʤ",
                b'r' => "ɾ",
                b'v' | b'w' => "ʋ",
                b'y' => "j",
                other if other.is_ascii_alphabetic() => {
                    out.push(other as char);
                    i += 1;
                    continue;
                }
                _ => "",
            };
            out.push_str(ch);
            i += 1;
        }
        return out;
    }
    phonemize_english_word(word)
}

/// Rule-based English word → IPA fallback when not in [`english_lexicon`].
fn phonemize_english_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase().replace('\'', "");
    if let Some(lex) = english_lexicon(&lower) {
        return lex.to_string();
    }
    let bytes = lower.as_bytes();
    let mut out = String::new();
    let mut i = 0;

    while i < bytes.len() {
        let rest = &lower[i..];
        if rest.starts_with("tion") {
            out.push_str("ʃən");
            i += 4;
            continue;
        }
        if rest.starts_with("sion") {
            out.push_str("ʒən");
            i += 4;
            continue;
        }
        if rest.starts_with("igh") {
            out.push_str("aɪ");
            i += 3;
            continue;
        }
        if rest.starts_with("th") {
            out.push('θ');
            i += 2;
            continue;
        }
        if rest.starts_with("sh") {
            out.push('ʃ');
            i += 2;
            continue;
        }
        if rest.starts_with("ch") {
            out.push('ʧ');
            i += 2;
            continue;
        }
        if rest.starts_with("ph") {
            out.push('f');
            i += 2;
            continue;
        }
        if rest.starts_with("ng") {
            out.push('ŋ');
            i += 2;
            continue;
        }
        if rest.starts_with("ck") {
            out.push('k');
            i += 2;
            continue;
        }
        if rest.starts_with("qu") {
            out.push_str("kw");
            i += 2;
            continue;
        }
        if rest.starts_with("wh") {
            out.push('w');
            i += 2;
            continue;
        }
        if rest.starts_with("ee") || rest.starts_with("ea") {
            out.push_str("iː");
            i += 2;
            continue;
        }
        if rest.starts_with("oo") {
            out.push_str("uː");
            i += 2;
            continue;
        }
        if rest.starts_with("ai") || rest.starts_with("ay") {
            out.push_str("eɪ");
            i += 2;
            continue;
        }
        if rest.starts_with("oa") || rest.starts_with("ow") {
            out.push_str("oʊ");
            i += 2;
            continue;
        }
        if rest.starts_with("ou") {
            out.push_str("aʊ");
            i += 2;
            continue;
        }
        if rest.starts_with("oi") || rest.starts_with("oy") {
            out.push_str("ɔɪ");
            i += 2;
            continue;
        }
        if rest.starts_with("ar") {
            out.push_str("ɑːɹ");
            i += 2;
            continue;
        }
        if rest.starts_with("or") {
            out.push_str("ɔːɹ");
            i += 2;
            continue;
        }
        if rest.starts_with("er") || rest.starts_with("ir") || rest.starts_with("ur") {
            out.push_str("ɜːɹ");
            i += 2;
            continue;
        }

        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        // Silent trailing 'e' in multi-letter words
        if b == b'e' && i + 1 == bytes.len() && bytes.len() >= 3 {
            i += 1;
            continue;
        }
        // Skip immediate duplicate consonants (e.g. "tt" -> "t")
        if next == Some(b) && matches!(b, b'b' | b'd' | b'f' | b'g' | b'l' | b'm' | b'n' | b'p' | b'r' | b's' | b't') {
            i += 1;
            continue;
        }
        // CVCe silent-e lengthening (e.g. "like" -> laɪk, "time" -> taɪm, "make" -> meɪk,
        // "cute" -> kjuːt, "home" -> hoʊm).
        let is_cvce = bytes.len() >= 3
            && i + 2 == bytes.len() - 1
            && bytes[bytes.len() - 1] == b'e'
            && matches!(b, b'a' | b'e' | b'i' | b'o' | b'u')
            && next.is_some_and(|c| c.is_ascii_alphabetic() && !matches!(c, b'a' | b'e' | b'i' | b'o' | b'u' | b'r'));
        let ph = if is_cvce {
            match b {
                b'a' => "eɪ",
                b'e' => "iː",
                b'i' => "aɪ",
                b'o' => "oʊ",
                b'u' => "juː",
                _ => "",
            }
        } else {
            match b {
                b'a' => "æ",
                b'b' => "b",
                b'c' if matches!(next, Some(b'e' | b'i' | b'y')) => "s",
                b'c' => "k",
                b'd' => "d",
                b'e' => "ɛ",
                b'f' => "f",
                b'g' if matches!(next, Some(b'e' | b'i' | b'y')) => "ʤ",
                b'g' => "ɡ",
                b'h' => "h",
                b'i' => "ɪ",
                b'j' => "ʤ",
                b'k' => "k",
                b'l' => "l",
                b'm' => "m",
                b'n' => "n",
                b'o' => "ɑː",
                b'p' => "p",
                b'q' => "k",
                b'r' => "ɹ",
                b's' => "s",
                b't' => "t",
                b'u' => "ʌ",
                b'v' => "v",
                b'w' => "w",
                b'x' => "ks",
                b'y' if i == 0 => "j",
                b'y' => "i",
                b'z' => "z",
                _ => "",
            }
        };
        out.push_str(ph);
        i += 1;
    }

    out
}

/// Scans a digit sequence starting at `start`, consuming commas ONLY when they form valid
/// thousands/Indian grouping (`,ddd` followed by non-digit/end, or `,dd,` for Indian lakhs) so
/// comma-separated lists like `"1,2,3"` and trailing sentence commas like `"₹500, Asha!"` stay intact.
fn scan_grouped_digits(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start;
    let mut digits = String::new();
    while i < chars.len() && chars[i].is_ascii_digit() {
        digits.push(chars[i]);
        i += 1;
    }
    loop {
        if chars.get(i) != Some(&',') {
            break;
        }
        let mut g = i + 1;
        while g < chars.len() && chars[g].is_ascii_digit() {
            g += 1;
        }
        let group_len = g - (i + 1);
        let valid_group = group_len == 3 || (group_len == 2 && chars.get(g) == Some(&','));
        if !valid_group {
            break;
        }
        for &ch in &chars[i + 1..g] {
            digits.push(ch);
        }
        i = g;
    }
    (digits, i)
}

/// Verbalizes cardinal numbers up to 999,999 cleanly (e.g. `500` -> "five hundred" instead of
/// "five zero zero"), falling back to digit-by-digit for longer strings or leading zeros.
fn phonemize_number(digits: &str, prefer_hi: bool) -> String {
    if digits.len() > 1 && digits.starts_with('0') {
        return phonemize_digits(digits, prefer_hi);
    }
    if let Ok(n) = digits.parse::<u64>()
        && n <= 999_999
    {
        return if prefer_hi { cardinal_hi_ipa(n) } else { cardinal_en_ipa(n) };
    }
    phonemize_digits(digits, prefer_hi)
}

fn cardinal_en_ipa(n: u64) -> String {
    const ONES: &[&str] = &[
        "zɪɹoʊ",
        "wʌn",
        "tuː",
        "θɹiː",
        "fɔːɹ",
        "faɪv",
        "sɪks",
        "sɛvən",
        "eɪt",
        "naɪn",
        "tɛn",
        "ɪlɛvən",
        "twɛlv",
        "θɜːɹtiːn",
        "fɔːɹtiːn",
        "fɪftiːn",
        "sɪkstiːn",
        "sɛvəntiːn",
        "eɪtiːn",
        "naɪntiːn",
    ];
    const TENS: &[&str] = &["", "", "twɛnti", "θɜːɹti", "fɔːɹti", "fɪfti", "sɪksti", "sɛvənti", "eɪti", "naɪnti"];
    if n < 20 {
        return ONES[n as usize].to_string();
    }
    let mut parts = Vec::new();
    let thousands = n / 1000;
    let rem = n % 1000;
    if thousands > 0 {
        parts.push(cardinal_en_ipa(thousands));
        parts.push("θaʊzənd".to_string());
    }
    let hundreds = rem / 100;
    let below_100 = rem % 100;
    if hundreds > 0 {
        parts.push(ONES[hundreds as usize].to_string());
        parts.push("hʌndɹəd".to_string());
    }
    if below_100 >= 20 {
        parts.push(TENS[(below_100 / 10) as usize].to_string());
        if !below_100.is_multiple_of(10) {
            parts.push(ONES[(below_100 % 10) as usize].to_string());
        }
    } else if below_100 > 0 {
        parts.push(ONES[below_100 as usize].to_string());
    }
    parts.join(" ")
}

fn cardinal_hi_ipa(n: u64) -> String {
    const SMALL: &[&str] = &["ʃuːnjə", "eːk", "d̪oː", "t̪iːn", "ʧaːɾ", "paː̃ʧ", "ʧʰɛh", "saːt̪", "aːʈʰ", "nɔː", "d̪əs"];
    if n <= 10 {
        return SMALL[n as usize].to_string();
    }
    let mut parts = Vec::new();
    let thousands = n / 1000;
    let rem = n % 1000;
    if thousands > 0 {
        parts.push(if thousands <= 10 { SMALL[thousands as usize].to_string() } else { cardinal_en_ipa(thousands) });
        parts.push("həzaːɾ".to_string());
    }
    let hundreds = rem / 100;
    let below_100 = rem % 100;
    if hundreds > 0 {
        parts.push(SMALL[hundreds as usize].to_string());
        parts.push("sɔː".to_string());
    }
    if below_100 > 0 {
        parts.push(if below_100 <= 10 { SMALL[below_100 as usize].to_string() } else { cardinal_en_ipa(below_100) });
    }
    parts.join(" ")
}

fn phonemize_digits(digits: &str, prefer_hi: bool) -> String {
    let mut out = Vec::new();
    for ch in digits.chars() {
        let word = if prefer_hi {
            match ch {
                '0' => "ʃuːnjə",
                '1' => "eːk",
                '2' => "d̪oː",
                '3' => "t̪iːn",
                '4' => "ʧaːɾ",
                '5' => "paː̃ʧ",
                '6' => "ʧʰɛh",
                '7' => "saːt̪",
                '8' => "aːʈʰ",
                '9' => "nɔː",
                _ => "",
            }
        } else {
            match ch {
                '0' => "zɪɹoʊ",
                '1' => "wʌn",
                '2' => "tuː",
                '3' => "θɹiː",
                '4' => "fɔːɹ",
                '5' => "faɪv",
                '6' => "sɪks",
                '7' => "sɛvən",
                '8' => "eɪt",
                '9' => "naɪn",
                _ => "",
            }
        };
        if !word.is_empty() {
            out.push(word);
        }
    }
    out.join(" ")
}

/// Official Kokoro-82M v1.0 IPA token vocabulary (`hexgrad/Kokoro-82M/config.json`).
fn kokoro_vocab() -> &'static HashMap<char, i64> {
    static VOCAB: std::sync::OnceLock<HashMap<char, i64>> = std::sync::OnceLock::new();
    VOCAB.get_or_init(|| {
        let symbols: &[(char, i64)] = &[
            (';', 1),
            (':', 2),
            (',', 3),
            ('.', 4),
            ('!', 5),
            ('?', 6),
            ('—', 9),
            ('…', 10),
            ('"', 11),
            ('(', 12),
            (')', 13),
            ('“', 14),
            ('”', 15),
            (' ', 16),
            ('̃', 17),
            ('ʣ', 18),
            ('ʥ', 19),
            ('ʦ', 20),
            ('ʨ', 21),
            ('ᵝ', 22),
            ('ꭧ', 23),
            ('A', 24),
            ('I', 25),
            ('O', 31),
            ('Q', 33),
            ('S', 35),
            ('T', 36),
            ('W', 39),
            ('Y', 41),
            ('ᵊ', 42),
            ('a', 43),
            ('b', 44),
            ('c', 45),
            ('d', 46),
            ('e', 47),
            ('f', 48),
            ('h', 50),
            ('i', 51),
            ('j', 52),
            ('k', 53),
            ('l', 54),
            ('m', 55),
            ('n', 56),
            ('o', 57),
            ('p', 58),
            ('q', 59),
            ('r', 60),
            ('s', 61),
            ('t', 62),
            ('u', 63),
            ('v', 64),
            ('w', 65),
            ('x', 66),
            ('y', 67),
            ('z', 68),
            ('ɑ', 69),
            ('ɐ', 70),
            ('ɒ', 71),
            ('æ', 72),
            ('β', 75),
            ('ɔ', 76),
            ('ɕ', 77),
            ('ç', 78),
            ('ɖ', 80),
            ('ð', 81),
            ('ʤ', 82),
            ('ə', 83),
            ('ɚ', 85),
            ('ɛ', 86),
            ('ɜ', 87),
            ('ɟ', 90),
            ('ɡ', 92),
            ('ɥ', 99),
            ('ɨ', 101),
            ('ɪ', 102),
            ('ʝ', 103),
            ('ɯ', 110),
            ('ɰ', 111),
            ('ŋ', 112),
            ('ɳ', 113),
            ('ɲ', 114),
            ('ɴ', 115),
            ('ø', 116),
            ('ɸ', 118),
            ('θ', 119),
            ('œ', 120),
            ('ɹ', 123),
            ('ɾ', 125),
            ('ɻ', 126),
            ('ʁ', 128),
            ('ɽ', 129),
            ('ʂ', 130),
            ('ʃ', 131),
            ('ʈ', 132),
            ('ʧ', 133),
            ('ʊ', 135),
            ('ʋ', 136),
            ('ʌ', 138),
            ('ɣ', 139),
            ('ɤ', 140),
            ('χ', 142),
            ('ʎ', 143),
            ('ʒ', 147),
            ('ʔ', 148),
            ('ˈ', 156),
            ('ˌ', 157),
            ('ː', 158),
            ('ʰ', 162),
            ('ʲ', 164),
            ('↓', 169),
            ('→', 171),
            ('↗', 172),
            ('↘', 173),
            ('ᵻ', 177),
        ];
        symbols.iter().copied().collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tts_model::fake_tts_model_for_test;

    fn valid_wav_bytes(samples: usize) -> Vec<u8> {
        let data_bytes = (samples * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24_000u32.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        out.resize(44 + data_bytes as usize, 0);
        out
    }

    #[test]
    fn devanagari_g2p_handles_vowels_matras_halant_nukta_and_schwa_deletion() {
        // नमस्ते: न(nə) + म(mə) + स्(s) + ते(t̪eː)
        let namaste = phonemize("नमस्ते", "hi-IN");
        assert!(namaste.contains("nəməst̪eː"), "got: {namaste}");

        // कमल: word-final schwa deleted -> kəməl
        let kamal = phonemize("कमल", "hi-IN");
        assert_eq!(kamal, "kəməl");

        // फ़ोन: nukta फ -> f
        let phone = phonemize("फ़ोन", "hi-IN");
        assert_eq!(phone, "foːn");

        // ज़िंदगी: nukta ज -> z, homorganic anusvara before dental द -> n
        let zindagi = phonemize("ज़िंदगी", "hi-IN");
        assert!(zindagi.starts_with("zɪnd̪"), "got: {zindagi}");

        // Homorganic nasals (हिंदी -> hɪnd̪iː, मुंबई -> mʊmbəiː) and conjunct ज्ञ -> ɡj.
        assert_eq!(phonemize("हिंदी", "hi-IN"), "hɪnd̪iː");
        assert_eq!(phonemize("मुंबई", "hi-IN"), "mʊmbəiː");
        assert_eq!(phonemize("ज्ञान", "hi-IN"), "ɡjaːn");

        // Roman-Hinglish words in Hindi mode must not be mangled by English rules.
        assert_eq!(phonemize("bhai kya tha", "hi-IN"), "bʰaːiː kjaː t̪ʰaː");

        // Devanagari dandas (।, ॥) must act as sentence boundaries ('.'), not be swallowed by word runs.
        assert_eq!(phonemize("नमस्ते।नमस्ते", "hi-IN"), "nəməst̪eː.nəməst̪eː");
        assert_eq!(phonemize("कमल॥कमल", "hi-IN"), "kəməl.kəməl");
    }

    #[test]
    fn english_g2p_and_kokoro_token_encoder_produce_exact_v1_ids() {
        let ipa = phonemize("Thanks for the tip, Asha!", "en-US");
        assert!(ipa.contains("θæŋks"), "got: {ipa}");
        assert!(ipa.contains("tɪp"), "got: {ipa}");

        // CVCe silent-e lengthening, currency decimals, grouped numbers, and comma list preservation.
        assert_eq!(phonemize("like time make cute", "en-US"), "laɪk taɪm meɪk kjuːt");
        assert_eq!(phonemize("they there one who", "en-US"), "ðeɪ ðɛɹ wʌn huː");
        assert_eq!(phonemize("₹500, Asha!", "en-US"), "faɪv hʌndɹəd ɹuːpiːz, ɑːʃɑː!");
        assert_eq!(phonemize("$12.50", "en-US"), "twɛlv dɑːlɚz fɪfti");
        assert_eq!(phonemize("1,200", "en-US"), "wʌn θaʊzənd tuː hʌndɹəd");
        assert_eq!(phonemize("1,2,3", "en-US"), "wʌn,tuː,θɹiː");

        // Exact Kokoro v1.0 vocabulary IDs:
        // "thanks" -> θ(119) æ(72) ŋ(112) k(53) s(61)
        assert_eq!(text_to_tokens("thanks", "en-US"), vec![0, 119, 72, 112, 53, 61, 0]);
        // "chat" -> ʧ(133) æ(72) t(62)
        assert_eq!(text_to_tokens("chat", "en-US"), vec![0, 133, 72, 62, 0]);
        // "from" -> f(48) ɹ(123) ʌ(138) m(55)
        assert_eq!(text_to_tokens("from", "en-US"), vec![0, 48, 123, 138, 55, 0]);
        // "ख" (aspiration ʰ=162 + ə=83) -> k(53) ʰ(162) ə(83)
        assert_eq!(text_to_tokens("ख", "hi-IN"), vec![0, 53, 162, 83, 0]);
        // "कमल।कमल" -> k(53) ə(83) m(55) ə(83) l(54) .(4) k(53) ə(83) m(55) ə(83) l(54)
        assert_eq!(text_to_tokens("कमल।कमल", "hi-IN"), vec![0, 53, 83, 55, 83, 54, 4, 53, 83, 55, 83, 54, 0]);

        let long_tokens = text_to_tokens(&"hello ".repeat(400), "en-US");
        assert!(long_tokens.len() <= MAX_KOKORO_TOKENS + 2);
    }

    #[tokio::test]
    async fn runtime_enforces_concurrency_gate_idle_unload_and_wav_validation() {
        #[derive(Debug)]
        struct CountingBackend {
            active: std::sync::atomic::AtomicUsize,
            peak: std::sync::atomic::AtomicUsize,
        }
        impl LocalNeuralBackend for CountingBackend {
            fn synthesize(&self, _voice_id: &str, _text: &str, _model_dir: &Path) -> Result<Vec<u8>, String> {
                let now_active = self.active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                self.peak.fetch_max(now_active, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(25));
                self.active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                Ok(valid_wav_bytes(24_000))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        fake_tts_model_for_test(&e);
        let model_dir = e.tts_local_model_dir().unwrap();
        let backend = Arc::new(CountingBackend {
            active: std::sync::atomic::AtomicUsize::new(0),
            peak: std::sync::atomic::AtomicUsize::new(0),
        });
        e.set_local_neural_backend_for_test(backend.clone());

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let eng = e.clone();
            let md = model_dir.clone();
            tasks.push(tokio::spawn(async move {
                eng.synthesize_local_neural("local:kokoro:af_heart", "hello stream", &md).await
            }));
        }
        for t in tasks {
            let wav = t.await.unwrap().unwrap();
            assert!(wav.starts_with(b"RIFF"));
        }
        assert_eq!(backend.peak.load(std::sync::atomic::Ordering::SeqCst), 1, "single-slot gate");
        assert!(e.local_neural().is_loaded());

        // Idle unload after 15 minutes clears loaded metadata cleanly.
        let future = Instant::now() + IDLE_UNLOAD + Duration::from_secs(1);
        assert!(e.local_neural().maybe_unload_if_idle(future));
        assert!(!e.local_neural().is_loaded());
    }

    #[test]
    fn npy_parser_and_token_chunker_and_wav_encoder_validate_edge_cases() {
        // Valid NPY v1.0 header with 2 rows of 256 little-endian f32s.
        let hdr = "{'descr': '<f4', 'fortran_order': False, 'shape': (2, 1, 256), }";
        let mut npy = Vec::new();
        npy.extend_from_slice(b"\x93NUMPY\x01\x00");
        npy.extend_from_slice(&(hdr.len() as u16).to_le_bytes());
        npy.extend_from_slice(hdr.as_bytes());
        for i in 0..(2 * KOKORO_STYLE_DIM) {
            npy.extend_from_slice(&(i as f32 * 0.01).to_le_bytes());
        }
        let table = parse_npy_f32_style_table(&npy).unwrap();
        assert_eq!(table.len(), 2 * KOKORO_STYLE_DIM);
        assert!((table[10] - 0.1).abs() < 1e-6);

        // Reject bad magic and Fortran-order tensors.
        assert!(parse_npy_f32_style_table(b"not-numpy").is_err());
        let bad_hdr = "{'descr': '<f4', 'fortran_order': True, 'shape': (1, 256), }";
        let mut bad = Vec::new();
        bad.extend_from_slice(b"\x93NUMPY\x01\x00");
        bad.extend_from_slice(&(bad_hdr.len() as u16).to_le_bytes());
        bad.extend_from_slice(bad_hdr.as_bytes());
        bad.resize(bad.len() + KOKORO_STYLE_DIM * 4, 0);
        assert!(parse_npy_f32_style_table(&bad).is_err());

        // Long token stream splits on sentence boundary (token 4 = '.') within MAX_KOKORO_TOKENS.
        let mut tokens = vec![50i64; 300];
        tokens.push(4); // '.'
        tokens.push(16); // ' '
        tokens.extend(std::iter::repeat_n(51i64, 300));
        let chunks = split_token_chunks(&tokens);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 301);
        assert_eq!(chunks[1].len(), 300);

        // WAV encoder produces a valid 24 kHz PCM16 RIFF header, clamps values, and sanitizes <=1% NaN.
        let mut mostly_finite = vec![0.25f32; 200];
        mostly_finite[0] = 0.0;
        mostly_finite[1] = f32::NAN;
        mostly_finite[2] = -2.5;
        mostly_finite[3] = 0.5;
        let wav = encode_pcm16_wav_24k(&mostly_finite).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 200 * 2);
    }

    fn make_npy_bytes(header: &str, floats: &[f32]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x93NUMPY\x01\x00");
        out.extend_from_slice(&(header.len() as u16).to_le_bytes());
        out.extend_from_slice(header.as_bytes());
        for &f in floats {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out
    }

    #[tokio::test]
    async fn idle_timer_never_evicts_or_desyncs_in_flight_synthesis() {
        #[derive(Debug)]
        struct BlockingFlagBackend {
            entered: Arc<AtomicBool>,
            allow_finish: Arc<AtomicBool>,
            unloaded_calls: Arc<AtomicUsize>,
        }
        impl LocalNeuralBackend for BlockingFlagBackend {
            fn synthesize(&self, _voice_id: &str, _text: &str, _model_dir: &Path) -> Result<Vec<u8>, String> {
                Ok(valid_wav_bytes(24_000))
            }

            fn synthesize_with_cancel(
                &self,
                _voice_id: &str,
                _text: &str,
                _model_dir: &Path,
                cancel: &AtomicBool,
                deadline: Instant,
            ) -> Result<Vec<u8>, String> {
                self.entered.store(true, Ordering::Release);
                while !self.allow_finish.load(Ordering::Acquire) {
                    if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
                        return Err("cancelled".into());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(valid_wav_bytes(24_000))
            }

            fn unload_idle(&self) {
                self.unloaded_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        fake_tts_model_for_test(&e);
        let model_dir = e.tts_local_model_dir().unwrap();

        let entered = Arc::new(AtomicBool::new(false));
        let allow_finish = Arc::new(AtomicBool::new(false));
        let unloaded_calls = Arc::new(AtomicUsize::new(0));
        let backend = Arc::new(BlockingFlagBackend {
            entered: entered.clone(),
            allow_finish: allow_finish.clone(),
            unloaded_calls: unloaded_calls.clone(),
        });
        e.set_local_neural_backend_for_test(backend);

        // Pre-seed a stale `last_used` older than IDLE_UNLOAD before starting synthesis.
        e.local_neural().mark_loaded(&model_dir, Instant::now() - IDLE_UNLOAD - Duration::from_secs(5));
        let strong_before = Arc::strong_count(&e.inner);

        let eng = e.clone();
        let md = model_dir.clone();
        let synth_task =
            tokio::spawn(
                async move { eng.synthesize_local_neural("local:kokoro:af_heart", "hello stream", &md).await },
            );

        while !entered.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Synthesis did NOT pre-evict before acquiring the gate, and attempting idle unload
        // while synthesis holds the gate must return false and never call `unload_idle`.
        assert_eq!(unloaded_calls.load(Ordering::SeqCst), 0);
        assert!(!e.local_neural().maybe_unload_if_idle(Instant::now() + IDLE_UNLOAD + Duration::from_secs(60)));
        assert_eq!(unloaded_calls.load(Ordering::SeqCst), 0);
        assert!(e.local_neural().is_loaded());

        allow_finish.store(true, Ordering::Release);
        let wav = synth_task.await.unwrap().unwrap();
        assert!(wav.starts_with(b"RIFF"));
        assert!(e.local_neural().is_loaded());

        // `schedule_idle_unload` must hold a `Weak<Inner>`, never a strong `Engine` clone.
        assert_eq!(Arc::strong_count(&e.inner), strong_before);

        // `Engine::shutdown()` cancels the idle timer and triggers `unload_now()`.
        e.shutdown();
        assert!(!e.local_neural().is_loaded());
        assert_eq!(unloaded_calls.load(Ordering::SeqCst), 1);

        // Waiter cap (`MAX_QUEUED = 16`): saturate gate + 15 queued waiters, 17th fails immediately.
        let entered2 = Arc::new(AtomicBool::new(false));
        let allow2 = Arc::new(AtomicBool::new(false));
        e.set_local_neural_backend_for_test(Arc::new(BlockingFlagBackend {
            entered: entered2.clone(),
            allow_finish: allow2.clone(),
            unloaded_calls: Arc::new(AtomicUsize::new(0)),
        }));
        let mut flood = Vec::new();
        for _ in 0..MAX_QUEUED {
            let eng = e.clone();
            let md = model_dir.clone();
            flood.push(tokio::spawn(async move {
                eng.synthesize_local_neural("local:kokoro:af_heart", "flood", &md).await
            }));
        }
        while !entered2.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Wait briefly so all queued tasks reach `gate.acquire_owned().await`.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let overflow = e.synthesize_local_neural("local:kokoro:af_heart", "overflow", &model_dir).await;
        assert!(overflow.unwrap_err().contains("waiting"));
        allow2.store(true, Ordering::Release);
        for t in flood {
            assert!(t.await.unwrap().is_ok());
        }
    }

    #[test]
    fn npz_loader_rejects_zip_bomb_bad_shape_compact_fortran_order_and_nan_styles() {
        // Compact fortran_order:True (no space after ':') must be rejected.
        let compact_true = "{'descr':'<f4','fortran_order':True,'shape':(1,256)}";
        assert!(parse_npy_f32_style_table(&make_npy_bytes(compact_true, &vec![0.1; KOKORO_STYLE_DIM])).is_err());

        // Compact fortran_order:False with valid shape (1,256) succeeds.
        let compact_false = "{'descr':'<f4','fortran_order':False,'shape':(1,256)}";
        assert!(parse_npy_f32_style_table(&make_npy_bytes(compact_false, &vec![0.1; KOKORO_STYLE_DIM])).is_ok());

        // Bad shapes: wrong inner dim, 3D with middle != 1, zero rows, 1D, or count mismatch.
        for bad_shape in ["(1, 128)", "(2, 2, 256)", "(0, 256)", "(256,)", "(2, 256)"] {
            let hdr = format!("{{'descr': '<f4', 'fortran_order': False, 'shape': {bad_shape}}}");
            assert!(
                parse_npy_f32_style_table(&make_npy_bytes(&hdr, &vec![0.1; KOKORO_STYLE_DIM])).is_err(),
                "expected shape {bad_shape} to be rejected"
            );
        }

        // NaN and Inf style embedding values must be rejected.
        let valid_hdr = "{'descr': '<f4', 'fortran_order': False, 'shape': (1, 256)}";
        let mut with_nan = vec![0.1f32; KOKORO_STYLE_DIM];
        with_nan[42] = f32::NAN;
        assert!(parse_npy_f32_style_table(&make_npy_bytes(valid_hdr, &with_nan)).is_err());
        let mut with_inf = vec![0.1f32; KOKORO_STYLE_DIM];
        with_inf[0] = f32::INFINITY;
        assert!(parse_npy_f32_style_table(&make_npy_bytes(valid_hdr, &with_inf)).is_err());

        // NPZ zip-bomb (> MAX_VOICE_NPY_BYTES) rejected before full decompression.
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("bomb.bin");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("hf_alpha.npy", opts).unwrap();
            let zeros = vec![0u8; 64 * 1024];
            let mut written = 0u64;
            while written <= MAX_VOICE_NPY_BYTES {
                use std::io::Write;
                zw.write_all(&zeros).unwrap();
                written += zeros.len() as u64;
            }
            zw.finish().unwrap();
        }
        let err = load_voices_npz(&zip_path).unwrap_err();
        assert!(err.contains("exceeds maximum size"), "unexpected error: {err}");
    }

    #[test]
    fn wav_encoder_handles_1_to_4_samples_and_rejects_all_nan_audio() {
        for n in 1..=4 {
            let samples = vec![0.25f32; n];
            let wav = encode_pcm16_wav_24k(&samples).unwrap();
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(wav.len(), 44 + n * 2);
        }

        assert!(encode_pcm16_wav_24k(&[f32::NAN]).is_err());
        assert!(encode_pcm16_wav_24k(&[f32::NAN; 32]).is_err());
        assert!(encode_pcm16_wav_24k(&[f32::INFINITY, f32::NEG_INFINITY]).is_err());

        // >1% non-finite (2 out of 100 = 2%) must be rejected so corrupted runs fall back cleanly.
        let mut two_pct_nan = vec![0.1f32; 100];
        two_pct_nan[0] = f32::NAN;
        two_pct_nan[50] = f32::INFINITY;
        assert!(encode_pcm16_wav_24k(&two_pct_nan).is_err());
    }

    #[test]
    fn split_token_chunks_handles_510_511_2000_no_spaces_all_spaces_and_trailing_punct() {
        assert_eq!(split_token_chunks(&vec![50i64; 510]), vec![vec![50i64; 510]]);

        let chunks_511 = split_token_chunks(&vec![50i64; 511]);
        assert_eq!(chunks_511.len(), 2);
        assert_eq!(chunks_511[0].len(), 510);
        assert_eq!(chunks_511[1].len(), 1);

        let chunks_2000 = split_token_chunks(&vec![50i64; 2000]);
        assert_eq!(chunks_2000.iter().map(Vec::len).collect::<Vec<_>>(), vec![510, 510, 510, 470]);
        assert!(chunks_2000.iter().all(|c| c.len() <= MAX_KOKORO_TOKENS));

        // All spaces and punctuation-only inputs yield zero chunks.
        assert!(split_token_chunks(&vec![16i64; 600]).is_empty());
        assert!(split_token_chunks(&[16, 4, 5, 16, 6]).is_empty());

        // Leading/trailing space tokens (16) are trimmed; trailing punct-only chunks merge when room
        // or drop when full.
        assert_eq!(split_token_chunks(&[16, 16, 50, 51, 16, 16]), vec![vec![50, 51]]);

        let mut full_then_punct = vec![50i64; 510];
        full_then_punct.extend([4, 5, 6]);
        let res_full = split_token_chunks(&full_then_punct);
        assert_eq!(res_full.len(), 1);
        assert_eq!(res_full[0].len(), 510);

        let mut mergeable_punct = vec![50i64; 509];
        mergeable_punct.extend([16, 4]);
        let res_merged = split_token_chunks(&mergeable_punct);
        assert_eq!(res_merged.len(), 1);
        assert_eq!(res_merged[0].len(), 510);
        assert_eq!(&res_merged[0][509..], &[4]);

        let mut split_punct_tail = vec![50i64; 508];
        split_punct_tail.extend([16, 4, 5]);
        let res_tail = split_token_chunks(&split_punct_tail);
        assert_eq!(res_tail.len(), 1);
        assert_eq!(res_tail[0].len(), 510);
    }

    /// Real end-to-end Kokoro-82M synthesis smoke test (runs when `FERROCAST_TEST_KOKORO_DIR`
    /// points to a directory holding `kokoro-v1.0.int8.onnx`, `voices-v1.0.bin`, and the platform
    /// `libonnxruntime.*` dylib).
    #[test]
    fn real_in_process_kokoro_synthesis_when_pack_present() {
        let Ok(dir) = std::env::var("FERROCAST_TEST_KOKORO_DIR") else { return };
        let model_dir = PathBuf::from(dir);
        let dylib_path = find_ort_dylib(&model_dir).expect("expected ORT dylib in model dir");
        let backend = DefaultLocalNeuralBackend::default();
        let cancel = AtomicBool::new(false);
        let vocab = kokoro_vocab();

        let cases = [
            ("local:kokoro:af_heart", "Welcome to the stream! Thanks for the ₹500 tip, Asha!"),
            ("local:kokoro:hf_alpha", "नमस्ते दोस्तों, आपका स्वागत है!"),
            ("local:kokoro:hm_omega", "Bhai kya clutch shot tha yaar!"),
        ];
        for (voice_id, text) in cases {
            let voice = local_voice(voice_id).unwrap();
            let raw_tokens: Vec<i64> =
                phonemize(text, voice.language).chars().filter_map(|ch| vocab.get(&ch).copied()).collect();
            let t0 = Instant::now();
            let wav = backend
                .synthesize_in_process(
                    voice.speaker_id,
                    &raw_tokens,
                    &model_dir,
                    &dylib_path,
                    &cancel,
                    Instant::now() + Duration::from_secs(30),
                )
                .unwrap_or_else(|e| panic!("{voice_id}: {e}"));
            let elapsed = t0.elapsed();
            let dur_ms = crate::speech::parse_wav_duration_ms(&wav).expect("valid WAV duration");
            assert!(dur_ms >= 400, "{voice_id} too short: {dur_ms}ms");
            let samples = &wav[44..];
            let sq_sum: f64 = samples
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| {
                    let s = f64::from(i16::from_le_bytes(*b)) / 32768.0;
                    s * s
                })
                .sum();
            let rms = (sq_sum / (samples.len() / 2) as f64).sqrt();
            assert!(rms > 0.01, "{voice_id} audio appears silent: rms={rms:.5}");
            eprintln!("kokoro ok: {voice_id} -> {dur_ms}ms audio ({} bytes, rms={rms:.3}) in {:?}", wav.len(), elapsed);
        }

        // Idle unload drops the loaded session cleanly and subsequent synthesis reloads seamlessly.
        backend.unload_idle();
        let voice = local_voice("local:kokoro:am_michael").unwrap();
        let raw_tokens: Vec<i64> =
            phonemize("Stream audio check.", voice.language).chars().filter_map(|ch| vocab.get(&ch).copied()).collect();
        let wav2 = backend
            .synthesize_in_process(
                voice.speaker_id,
                &raw_tokens,
                &model_dir,
                &dylib_path,
                &cancel,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        assert!(crate::speech::parse_wav_duration_ms(&wav2).unwrap() >= 300);
    }
}
