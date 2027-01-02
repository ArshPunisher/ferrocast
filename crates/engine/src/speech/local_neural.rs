//! Local Neural TTS synthesizer & pure-Rust permissive G2P (`local:kokoro:*`).
//!
//! Zero GPL dependencies (`espeak-ng` is never linked). Provides:
//! - Rule-based Devanagari → IPA phonemizer for Hindi (vowels, matras, consonants, halant,
//!   anusvara, nukta, and basic schwa deletion).
//! - Clean English lexicon + grapheme-to-IPA phonemizer.
//! - Kokoro vocabulary token-ID encoder (`text_to_tokens`).
//! - `LocalNeuralBackend` trait + CPU-friendly runtime adapter (single-slot concurrency gate,
//!   lazy-load + 15-min idle unload tracking, WAV bounds validation, external ONNX runner
//!   support via `FERROCAST_TTS_RUNNER`, and test-injectable backend hook).

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::Engine;
use crate::tts_model::{KOKORO_SPEC, is_model_installed_at, local_voice};

/// Unload in-memory ONNX session metadata after 15 minutes without alerts.
pub const IDLE_UNLOAD: Duration = Duration::from_secs(900);

/// Maximum Kokoro token context length (excluding BOS/EOS pad tokens).
const MAX_KOKORO_TOKENS: usize = 510;

/// Backend abstraction for local neural TTS synthesis returning valid PCM WAV bytes.
pub trait LocalNeuralBackend: Send + Sync + std::fmt::Debug {
    fn synthesize(&self, voice_id: &str, text: &str, model_dir: &Path) -> Result<Vec<u8>, String>;

    /// Whether the underlying synthesis runtime (e.g. ONNX helper or test fake) is ready.
    fn is_runtime_ready(&self, _model_dir: &Path) -> bool {
        true
    }

    /// Cancellable, deadline-bounded synthesis entry point. Backends spawning external processes
    /// override this to kill and reap children when `cancel` becomes `true` or `deadline` passes.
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

/// Per-engine runtime state for local neural synthesis:
/// - `gate`: `Semaphore(1)` so synthesis never spawns concurrent CPU spikes while gaming.
/// - `last_used` / `loaded_model_dir`: lazy-load + 15-min idle unload tracking.
/// - `backend`: replaceable backend (default ONNX runner adapter or test fake).
#[derive(Debug)]
pub(crate) struct LocalNeuralRuntime {
    gate: Arc<tokio::sync::Semaphore>,
    loaded_model_dir: Mutex<Option<PathBuf>>,
    last_used: Mutex<Option<Instant>>,
    backend: Mutex<Arc<dyn LocalNeuralBackend>>,
}

impl Default for LocalNeuralRuntime {
    fn default() -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            loaded_model_dir: Mutex::new(None),
            last_used: Mutex::new(None),
            backend: Mutex::new(Arc::new(DefaultLocalNeuralBackend)),
        }
    }
}

impl LocalNeuralRuntime {
    /// Checks if the idle threshold has elapsed and unloads cached session metadata if so.
    pub(crate) fn maybe_unload_if_idle(&self, now: Instant) -> bool {
        let mut last = self.last_used.lock().unwrap_or_else(|p| p.into_inner());
        let mut loaded = self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(prev) = *last
            && now.saturating_duration_since(prev) >= IDLE_UNLOAD
        {
            *loaded = None;
            *last = None;
            return true;
        }
        false
    }

    pub(crate) fn mark_loaded(&self, dir: &Path, now: Instant) {
        *self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner()) = Some(dir.to_path_buf());
        *self.last_used.lock().unwrap_or_else(|p| p.into_inner()) = Some(now);
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        self.loaded_model_dir.lock().unwrap_or_else(|p| p.into_inner()).is_some()
    }
}

/// Default CPU-friendly runtime adapter. Checks model readiness, encodes text to Kokoro tokens,
/// and delegates inference to an external ONNX helper binary (`FERROCAST_TTS_RUNNER` or bundled
/// `ferrocast-tts-runner`) with 2 CPU threads and lowered concurrency.
#[derive(Debug, Default)]
pub struct DefaultLocalNeuralBackend;

fn find_runner_binary(model_dir: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("FERROCAST_TTS_RUNNER") {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    let bin_name = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
    let in_model = model_dir.join(bin_name);
    if in_model.is_file() {
        return Some(in_model);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let beside = parent.join(bin_name);
        if beside.is_file() {
            return Some(beside);
        }
    }
    None
}

impl LocalNeuralBackend for DefaultLocalNeuralBackend {
    fn is_runtime_ready(&self, model_dir: &Path) -> bool {
        find_runner_binary(model_dir).is_some()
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
        let tokens = text_to_tokens(text, voice.language);
        if tokens.len() <= 2 {
            return Err("Nothing to speak.".into());
        }
        let Some(runner) = find_runner_binary(model_dir) else {
            return Err("Local neural voice runtime isn't available on this computer yet.".into());
        };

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

        let mut child = std::process::Command::new(&runner)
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

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Engine {
    pub(crate) fn local_neural(&self) -> &LocalNeuralRuntime {
        &self.inner.local_neural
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
    /// the single-slot CPU concurrency gate, lazy-load / idle-unload state, and WAV bounds.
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
        rt.maybe_unload_if_idle(Instant::now());

        let permit =
            rt.gate.clone().acquire_owned().await.map_err(|_| "local neural voice queue closed".to_string())?;
        let backend = rt.backend.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let voice_owned = voice_id.to_string();
        let dir_owned = model_dir.to_path_buf();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_guard = CancelOnDrop(cancel.clone());
        let deadline = Instant::now() + super::SYNTH_TIMEOUT;

        // Keep `permit` inside the blocking task so the single-slot concurrency guarantee holds
        // until the synthesis thread and child process actually exit (even on timeout/cancellation).
        let synth_fut = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            backend.synthesize_with_cancel(&voice_owned, &safe, &dir_owned, &cancel, deadline)
        });
        let wav = match tokio::time::timeout(super::SYNTH_TIMEOUT, synth_fut).await {
            Ok(Ok(Ok(bytes))) => bytes,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(e)) => return Err(format!("local TTS task failed: {e}")),
            Err(_) => {
                drop(cancel_guard);
                return Err("local neural TTS timed out".into());
            }
        };
        drop(cancel_guard);

        if wav.len() as u64 > super::MAX_WAV_BYTES {
            return Err("the local neural voice output exceeded the size limit".into());
        }
        let Some(dur_ms) = super::parse_wav_duration_ms(&wav) else {
            return Err("the local neural voice didn't produce a valid WAV file".into());
        };
        if dur_ms > super::MAX_WAV_DURATION_MS {
            return Err("the local neural voice output exceeded the duration limit".into());
        }

        rt.mark_loaded(model_dir, Instant::now());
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
}
