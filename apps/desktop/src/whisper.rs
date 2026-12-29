//! Live captions with Whisper (plan item 7b, 30 Oct): whisper.cpp on this computer (Metal on a
//! Mac), so captions work on Windows too, in Hindi and many more languages, and can come out in
//! English whatever is said. A worker thread reads the sound every two seconds, writes what it
//! heard so far, and finishes a sentence at a pause or after eight seconds. Silence is skipped:
//! it costs nothing and Whisper invents words in it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ferrocast_engine::studio_host::Said;
use ferrocast_studio::TapReader;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

/// Whisper hears at 16 kHz.
const RATE: usize = 16_000;
/// How often it looks again while you talk.
const STEP: Duration = Duration::from_secs(2);
/// A sentence is finished after this long at most.
const MAX_SECONDS: usize = 8;
/// Quieter than this (RMS) is silence.
const SILENCE: f32 = 0.004;
/// A segment Whisper thinks is more likely silence than speech is dropped.
const NO_SPEECH: f32 = 0.6;

pub struct Options {
    pub model: PathBuf,
    /// "auto" or a language code ("en", "hi"…).
    pub language: String,
    pub translate: bool,
}

/// Captions running; dropping it stops the worker.
pub struct WhisperListener {
    stop: Arc<AtomicBool>,
    failed: Arc<Mutex<Option<String>>>,
}

impl WhisperListener {
    /// Why it stopped by itself (the model didn't load), if it did.
    pub fn failed(&self) -> Option<String> {
        self.failed.lock().ok().and_then(|f| f.clone())
    }
}

impl Drop for WhisperListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts listening to what `reader` hears (mono, `rate` Hz). `on_text` gets the words heard
/// so far in this sentence, and true when it's finished; it's called on the worker thread.
pub fn start(
    reader: TapReader,
    rate: u32,
    opts: Options,
    on_text: impl Fn(String, bool) + Send + 'static,
) -> WhisperListener {
    let stop = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(Mutex::new(None));
    let (stop2, failed2) = (stop.clone(), failed.clone());
    let spawned = std::thread::Builder::new().name("whisper captions".into()).spawn(move || {
        if let Err(e) = run(&reader, rate, &opts, &stop2, &on_text) {
            tracing::warn!(error = %e, "Whisper captions stopped");
            if let Ok(mut f) = failed2.lock() {
                *f = Some(e);
            }
        }
    });
    if let Err(e) = spawned
        && let Ok(mut f) = failed.lock()
    {
        *f = Some(format!("Captions couldn't start: {e}"));
    }
    WhisperListener { stop, failed }
}

/// Whether this processor can run the speech model: on a PC, built for AVX2, FMA and F16C (any
/// from 2013 on; release builds turn GGML_NATIVE off), it would crash on one without them
/// (Celeron and Pentium Silver have no AVX at all). A Mac's or an ARM build's always can.
fn cpu_ok() -> Result<(), String> {
    #[cfg(target_arch = "x86_64")]
    if !(std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("fma")
        && std::arch::is_x86_feature_detected!("f16c"))
    {
        return Err("Captions need a newer processor (one with AVX2, from 2013 on).".into());
    }
    Ok(())
}

fn run(
    reader: &TapReader,
    rate: u32,
    opts: &Options,
    stop: &AtomicBool,
    on_text: &dyn Fn(String, bool),
) -> Result<(), String> {
    cpu_ok()?;
    whisper_rs::install_logging_hooks();
    let ctx = WhisperContext::new_with_params(&opts.model, WhisperContextParameters::default())
        .map_err(|e| format!("The speech model didn't load ({e}). Remove it and download it again."))?;
    let mut state = ctx.create_state().map_err(|e| format!("The speech model didn't start ({e})."))?;
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(2).clamp(1, 4)) as i32;
    let mut window: Vec<f32> = Vec::with_capacity(RATE * MAX_SECONDS);
    let mut last_run = Instant::now();
    let mut heard_any = false;
    while !stop.load(Ordering::Relaxed) && !reader.closed() {
        std::thread::sleep(Duration::from_millis(200));
        window.extend(resample(&reader.take(), rate as usize, RATE));
        if window.len() < RATE {
            continue;
        }
        let full = window.len() >= RATE * MAX_SECONDS;
        // A pause after speech finishes the sentence; silence alone is thrown away.
        let pause = rms(&window[window.len().saturating_sub(RATE * 7 / 10)..]) < SILENCE;
        if !full && !pause && last_run.elapsed() < STEP {
            continue;
        }
        if rms(&window) < SILENCE {
            window.clear();
            continue;
        }
        last_run = Instant::now();
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_n_threads(threads);
        p.set_language(Some(opts.language.as_str()));
        p.set_translate(opts.translate);
        p.set_no_context(true);
        p.set_suppress_blank(true);
        p.set_no_speech_thold(NO_SPEECH);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        if let Err(e) = state.full(p, &window) {
            tracing::debug!(error = %e, "Whisper didn't read a stretch");
            window.clear();
            continue;
        }
        let said: Vec<String> = state
            .as_iter()
            .filter(|s| s.no_speech_probability() < NO_SPEECH)
            .filter_map(|s| s.to_str_lossy().ok().map(|t| t.into_owned()))
            .collect();
        let text = clean(&said.join(" "));
        let last = full || (pause && heard_any);
        if !text.is_empty() {
            heard_any = true;
            on_text(text, last);
        } else if last {
            on_text(String::new(), true);
        }
        if last || full {
            window.clear();
            heard_any = false;
        }
    }
    Ok(())
}

/// Whisper's own cancel check, asked at every step: `flag` is the `AtomicBool` given with it.
#[allow(unsafe_code)]
unsafe extern "C" fn is_set(flag: *mut std::ffi::c_void) -> bool {
    // SAFETY: `stop_when` passes a flag that outlives the run.
    unsafe { &*flag.cast::<AtomicBool>() }.load(Ordering::Relaxed)
}

/// Ends the run of `p` once `cancel` is set. Not `set_abort_callback_safe`: in whisper-rs 0.16 it
/// reads the closure from the wrong address, and runs were cancelled at random.
#[allow(unsafe_code)]
fn stop_when<'a>(p: &mut FullParams<'a, '_>, cancel: &'a AtomicBool) {
    // SAFETY: `p` can't outlive the flag it borrows, and the flag is only read.
    unsafe {
        p.set_abort_callback(Some(is_set));
        p.set_abort_callback_user_data(std::ptr::from_ref(cancel).cast_mut().cast());
    }
}

/// What was said in a whole recording's sound (16 kHz mono) and when, for subtitles.
pub fn transcribe(sound: &[f32], how: &ferrocast_engine::studio_host::Transcribe) -> Result<Vec<Said>, String> {
    cpu_ok()?;
    whisper_rs::install_logging_hooks();
    if rms(sound) < SILENCE {
        return Ok(Vec::new());
    }
    let ctx = WhisperContext::new_with_params(&how.model, WhisperContextParameters::default())
        .map_err(|e| format!("The speech model didn't load ({e})."))?;
    let mut state = ctx.create_state().map_err(|e| format!("The speech model didn't start ({e})."))?;
    let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    // Made in the background, maybe while live: two threads leave the stream the rest.
    p.set_n_threads(2);
    p.set_language(Some(how.language.as_str()));
    p.set_translate(how.translate);
    p.set_suppress_blank(true);
    p.set_no_speech_thold(NO_SPEECH);
    p.set_print_progress(false);
    p.set_print_realtime(false);
    p.set_print_special(false);
    p.set_print_timestamps(false);
    if how.words {
        // Whisper's own way to one word a segment: times for each token, cut at every word.
        p.set_token_timestamps(true);
        p.set_max_len(1);
        p.set_split_on_word(true);
    }
    // Whoever asked is gone (a cancelled job): stop at the next step instead of running on.
    stop_when(&mut p, &how.cancel);
    state.full(p, sound).map_err(|e| format!("The clip couldn't be transcribed ({e})."))?;
    // Word by word, only the first piece of a segment carries its chance of being no speech.
    let mut silent = 0.0;
    let heard = state.as_iter().filter(|s| spoken(&mut silent, s.no_speech_probability())).filter_map(|s| {
        // Whisper's timestamps are hundredths of a second.
        Some(Said {
            start_ms: (s.start_timestamp().max(0) as u64) * 10,
            end_ms: (s.end_timestamp().max(0) as u64) * 10,
            text: s.to_str_lossy().ok()?.into_owned(),
        })
    });
    if how.words {
        return Ok(words(heard));
    }
    Ok(heard
        .filter_map(|s| {
            let text = clean(&s.text);
            (!text.is_empty()).then_some(Said { text, ..s })
        })
        .collect())
}

/// Whether a segment is speech; a piece without a chance of its own (0) has the one before's.
fn spoken(last: &mut f32, chance: f32) -> bool {
    if chance > 0.0 {
        *last = chance;
    }
    *last < NO_SPEECH
}

/// Word segments as words: a note on the sound may be spread over several of them ("[Blank",
/// "Audio]"), a lone mark belongs to the word before it, and no word is without a length or runs
/// into the next one.
fn words(heard: impl Iterator<Item = Said>) -> Vec<Said> {
    let mut out: Vec<Said> = Vec::new();
    let mut depth = 0i32;
    for s in heard {
        let mut text = String::new();
        for c in s.text.chars() {
            match c {
                '[' | '(' => depth += 1,
                ']' | ')' => depth = (depth - 1).max(0),
                '♪' | '♫' => {}
                _ if depth == 0 => text.push(c),
                _ => {}
            }
        }
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(last) if !text.chars().any(char::is_alphanumeric) => last.text.push_str(text),
            _ => out.push(Said { text: text.to_string(), ..s }),
        }
    }
    // A very short word takes its time from the next one, which then starts later.
    let mut from = 0;
    for i in 0..out.len() {
        let next = out.get(i + 1).map_or(u64::MAX, |n| n.start_ms);
        let w = &mut out[i];
        w.start_ms = w.start_ms.max(from);
        w.end_ms = w.end_ms.min(next).max(w.start_ms + 60);
        from = w.end_ms;
    }
    out
}

/// `input` at `from` Hz as `to` Hz (linear; speech needs no better).
pub(crate) fn resample(input: &[f32], from: usize, to: usize) -> Vec<f32> {
    if input.is_empty() || from == 0 || to == 0 {
        return Vec::new();
    }
    if from == to {
        return input.to_vec();
    }
    // 48 kHz to 16 kHz, the usual case: the average of each three.
    if from == to * 3 {
        return input.chunks(3).map(|c| c.iter().sum::<f32>() / c.len() as f32).collect();
    }
    let n = (input.len() as u64 * to as u64 / from as u64) as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * from as f64 / to as f64;
            let j = pos as usize;
            let f = (pos - j as f64) as f32;
            let a = input[j.min(input.len() - 1)];
            let b = input[(j + 1).min(input.len() - 1)];
            a + (b - a) * f
        })
        .collect()
}

pub(crate) fn rms(s: &[f32]) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt()
}

/// Whisper's words without its notes on the sound ("[BLANK_AUDIO]", "(music)", "♪").
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0i32;
    for c in text.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            '♪' | '♫' => {}
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_time() {
        assert_eq!(resample(&[1.0; 4800], 48_000, 16_000).len(), 1600);
        assert_eq!(resample(&[0.5; 4410], 44_100, 16_000).len(), 1600);
        assert_eq!(resample(&[0.25; 160], 16_000, 16_000), vec![0.25; 160]);
        assert!(resample(&[], 48_000, 16_000).is_empty());
        assert!(resample(&[1.0], 0, 16_000).is_empty());
        // A constant stays constant.
        assert!(resample(&[0.5; 4410], 44_100, 16_000).iter().all(|v| (v - 0.5).abs() < 1e-6));
    }

    #[test]
    fn silence_is_quiet_and_speech_isnt() {
        assert_eq!(rms(&[]), 0.0);
        assert!(rms(&[0.001; 100]) < SILENCE);
        assert!(rms(&[0.2, -0.2, 0.2, -0.2]) > SILENCE);
    }

    #[test]
    fn words_keep_their_times_and_lose_the_notes() {
        let s = |start_ms, end_ms, text: &str| Said { start_ms, end_ms, text: text.into() };
        let heard = vec![
            s(0, 200, " क्या"),
            s(200, 500, " शॉट"),
            s(500, 500, "!"),
            s(500, 700, " [Blank"),
            s(700, 900, " Audio]"),
            s(900, 1500, " bhai"),
            s(1400, 1400, " haha"),
        ];
        let want = vec![s(0, 200, "क्या"), s(200, 500, "शॉट!"), s(900, 1400, "bhai"), s(1400, 1460, "haha")];
        assert_eq!(words(heard.into_iter()), want);
        assert_eq!(words(vec![s(0, 90, "!")].into_iter()), vec![s(0, 90, "!")]);
        let quick = vec![s(0, 100, "time"), s(30, 200, "limit"), s(210, 300, "no")];
        assert_eq!(words(quick.into_iter()), vec![s(0, 60, "time"), s(60, 200, "limit"), s(210, 300, "no")]);
    }

    #[test]
    fn every_word_of_a_segment_without_speech_is_left_out() {
        let mut last = 0.0;
        let kept: Vec<bool> = [0.1, 0.0, 0.95, 0.0, 0.0, 0.2, 0.0].map(|c| spoken(&mut last, c)).into();
        assert_eq!(kept, [true, true, false, false, false, true, true]);
    }

    #[test]
    #[allow(unsafe_code)]
    fn the_cancel_check_reads_the_flag_it_was_given() {
        for set in [false, true] {
            let flag = AtomicBool::new(set);
            // SAFETY: the flag is alive for the call.
            assert_eq!(unsafe { is_set(std::ptr::from_ref(&flag).cast_mut().cast()) }, set);
        }
    }

    /// Real speech through a real model: `FERROCAST_TEST_SPEECH_MODEL` (a ggml file) and
    /// `FERROCAST_TEST_SPEECH` (raw f32 mono 16 kHz). Skipped without them.
    #[test]
    fn real_speech_is_heard_word_by_word_and_a_cancel_stops_it() {
        let (Some(model), Some(sound)) =
            (std::env::var_os("FERROCAST_TEST_SPEECH_MODEL"), std::env::var_os("FERROCAST_TEST_SPEECH"))
        else {
            return;
        };
        let sound: Vec<f32> =
            std::fs::read(sound).unwrap().as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let how = |set| ferrocast_engine::studio_host::Transcribe {
            model: model.clone().into(),
            language: "auto".into(),
            translate: false,
            words: true,
            cancel: std::sync::Arc::new(AtomicBool::new(set)),
        };
        let said = transcribe(&sound, &how(false)).unwrap();
        assert!(said.len() > 5, "{said:?}");
        assert!(said.windows(2).all(|w| w[0].end_ms <= w[1].start_ms), "{said:?}");
        assert!(transcribe(&sound, &how(true)).is_err());
    }

    #[test]
    fn notes_on_the_sound_are_taken_out() {
        assert_eq!(clean(" [BLANK_AUDIO] "), "");
        assert_eq!(clean("(music) Hello  there ♪"), "Hello there");
        assert_eq!(clean("नमस्ते दोस्तों [laughs] आज"), "नमस्ते दोस्तों आज");
        assert_eq!(clean("clip that!"), "clip that!");
    }
}
