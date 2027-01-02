//! On-demand Local Neural TTS model manager (`kokoro-v1-q8`): Pro-only, auto-detected on
//! disk under `<data_dir>/models/tts/<id>/`, downloaded with SHA-256 verification via `.part`
//! atomic rename, and removable anytime to reclaim disk space.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::{Engine, EngineError};

/// Local neural voice IDs start with this prefix (`local:kokoro:hf_alpha`).
pub const LOCAL_PREFIX: &str = "local:";

/// Returns true if `voice` names a local neural voice.
pub fn is_local(voice: &str) -> bool {
    voice.starts_with(LOCAL_PREFIX)
}

/// A local neural voice offered once the model pack is installed (Pro-only, unlimited chars).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LocalNeuralVoice {
    pub id: &'static str,
    pub name: &'static str,
    pub language: &'static str,
    pub gender: &'static str,
    pub family: &'static str,
    #[serde(skip)]
    pub speaker_id: &'static str,
}

pub const LOCAL_VOICES: [LocalNeuralVoice; 4] = [
    LocalNeuralVoice {
        id: "local:kokoro:hf_alpha",
        name: "Hindi, female (Local Neural)",
        language: "hi-IN",
        gender: "female",
        family: "Kokoro",
        speaker_id: "hf_alpha",
    },
    LocalNeuralVoice {
        id: "local:kokoro:hm_omega",
        name: "Hindi, male (Local Neural)",
        language: "hi-IN",
        gender: "male",
        family: "Kokoro",
        speaker_id: "hm_omega",
    },
    LocalNeuralVoice {
        id: "local:kokoro:af_heart",
        name: "English, female (Local Neural)",
        language: "en-US",
        gender: "female",
        family: "Kokoro",
        speaker_id: "af_heart",
    },
    LocalNeuralVoice {
        id: "local:kokoro:am_michael",
        name: "English, male (Local Neural)",
        language: "en-US",
        gender: "male",
        family: "Kokoro",
        speaker_id: "am_michael",
    },
];

/// Looks up a local neural voice by its full ID (`local:kokoro:...`).
pub fn local_voice(id: &str) -> Option<&'static LocalNeuralVoice> {
    LOCAL_VOICES.iter().find(|v| v.id == id)
}

/// Matches a cloud voice's language and optional gender to the closest local neural voice.
/// Hindi (`hi` / `hi-*`) maps to `hf_alpha` / `hm_omega`; all other languages map to English
/// (`af_heart` / `am_michael`).
pub fn match_local_voice(language: &str, gender: Option<&str>) -> &'static LocalNeuralVoice {
    let want_hi = language.to_ascii_lowercase().starts_with("hi");
    let want_male = gender.is_some_and(|g| g.eq_ignore_ascii_case("male"));
    match (want_hi, want_male) {
        (true, false) => &LOCAL_VOICES[0],
        (true, true) => &LOCAL_VOICES[1],
        (false, false) => &LOCAL_VOICES[2],
        (false, true) => &LOCAL_VOICES[3],
    }
}

/// One file inside a local TTS model pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsModelFile {
    pub name: &'static str,
    pub from: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// Metadata for an installable local neural TTS model pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub mb: u64,
    pub from: &'static str,
    pub sha256: &'static str,
    pub files: &'static [TtsModelFile],
}

/// SHA-256 of an empty payload; rejected as an invalid/placeholder model digest.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Platform-specific official Microsoft ONNX Runtime v1.23.2 CPU shared library (MIT licensed),
/// downloaded on demand alongside the Kokoro weights so the desktop installer carries zero C++
/// bloat and loads ONNX Runtime in-process via `ort::init_from`.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = Some(TtsModelFile {
    name: "libonnxruntime.dylib",
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/libonnxruntime-osx-arm64.dylib",
    bytes: 35_138_784,
    sha256: "d306d2bc768540766c7ed8a1e0ff05d2870c77a934ebeee4a7bafa1b732ef299",
});
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = Some(TtsModelFile {
    name: "libonnxruntime.dylib",
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/libonnxruntime-osx-x86_64.dylib",
    bytes: 39_742_608,
    sha256: "8c9c78de65ea3786f987c0d980e9c1b13a3a5fbc6b3e2965ba05b450e6e4c054",
});
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = Some(TtsModelFile {
    name: "onnxruntime.dll",
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/onnxruntime-win-x64.dll",
    bytes: 14_186_016,
    sha256: "dec964ab1ee36cc9b0ae247d13b376627992fc57dec0454354017ab8fd84f1ea",
});
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = Some(TtsModelFile {
    name: "libonnxruntime.so",
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/libonnxruntime-linux-x64.so",
    bytes: 22_326_072,
    sha256: "13ab8084954fa4a47c777880180b90810d6020f021441395712b48a75b74c68b",
});
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = Some(TtsModelFile {
    name: "libonnxruntime.so",
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/libonnxruntime-linux-aarch64.so",
    bytes: 18_693_384,
    sha256: "648ffa64fbe027ae27139109410900cf776a030dec2dbbac51053318cc44c286",
});
#[cfg(not(any(
    all(target_os = "macos", target_arch = "aarch64"),
    all(target_os = "macos", target_arch = "x86_64"),
    all(target_os = "windows", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "x86_64"),
    all(target_os = "linux", target_arch = "aarch64"),
)))]
pub const ORT_RUNTIME_FILE: Option<TtsModelFile> = None;

/// Signed Kokoro-82M v1.0 INT8 ONNX weights and NPZ speaker style embeddings (`Apache-2.0`),
/// published under `ArshPunisher/ferrocast-store` release `tts-kokoro-v1`.
const KOKORO_FILES: &[TtsModelFile] = &[
    TtsModelFile {
        name: "kokoro-v1.0.int8.onnx",
        from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/kokoro-v1.0.int8.onnx",
        bytes: 92_361_271,
        sha256: "6e742170d309016e5891a994e1ce1559c702a2ccd0075e67ef7157974f6406cb",
    },
    TtsModelFile {
        name: "voices-v1.0.bin",
        from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/voices-v1.0.bin",
        bytes: 28_214_398,
        sha256: "bca610b8308e8d99f32e6fe4197e7ec01679264efed0cac9140fe9c29f1fbf7d",
    },
];

const fn kokoro_pack_mb() -> u64 {
    let mut total = 0u64;
    let mut i = 0;
    while i < KOKORO_FILES.len() {
        total += KOKORO_FILES[i].bytes;
        i += 1;
    }
    if let Some(rt) = ORT_RUNTIME_FILE {
        total += rt.bytes;
    }
    total.div_ceil(1_000_000)
}

/// Default quantized Kokoro-82M pack (weights + platform ONNX Runtime CPU library).
pub const KOKORO_SPEC: TtsModelSpec = TtsModelSpec {
    id: "kokoro-v1-q8",
    label: "Ferrocast Local Voices (Kokoro)",
    mb: kokoro_pack_mb(),
    from: "https://github.com/ArshPunisher/ferrocast-store/releases/download/tts-kokoro-v1/kokoro-v1.0.int8.onnx",
    sha256: "6e742170d309016e5891a994e1ce1559c702a2ccd0075e67ef7157974f6406cb",
    files: KOKORO_FILES,
};

/// Download/install state of the local neural TTS model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TtsLocalModelState {
    Ready,
    Missing,
    Downloading { percent: u8 },
    Failed { reason: String },
}

/// Public status view returned by `GET /api/v1/tts/local-model` and inside `CloudView`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TtsLocalModelStatus {
    pub id: &'static str,
    pub label: &'static str,
    pub mb: u64,
    /// True only when both model files exist on disk and a local neural runtime is ready.
    pub installed: bool,
    /// True when the voice pack can actually be downloaded/used on this build (published SHA-256
    /// checksums + runtime ready, or already installed and ready).
    pub available: bool,
    #[serde(flatten)]
    pub state: TtsLocalModelState,
}

/// Test-only override for model file sources (points at a local mock HTTP server).
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TestDownloadFile {
    pub name: String,
    pub from: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Atomic download claim, abort handle, and generation counter so concurrent install/remove
/// transitions cannot race or resurrect cancelled downloads.
#[derive(Debug, Default)]
struct DownloadSlot {
    fetch_state: Option<TtsLocalModelState>,
    download_task: Option<tokio::task::AbortHandle>,
    /// Monotonic generation bumped on every install/remove so stale `.part` creation or
    /// blocking renames never touch a newer install or re-create files after removal.
    generation: u64,
}

/// Per-engine runtime state for the local TTS model download and status.
#[derive(Debug, Default)]
pub(crate) struct LocalTtsModelRuntime {
    slot: Arc<Mutex<DownloadSlot>>,
    /// Serializes `.part` creation, final rename, and directory removal.
    fs_lock: Arc<Mutex<()>>,
    #[cfg(test)]
    test_sources: Mutex<Option<Vec<TestDownloadFile>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Root directory `<data_dir>/models/tts`.
pub fn tts_models_root(data: &Path) -> PathBuf {
    data.join("models").join("tts")
}

/// Pack directory `<data_dir>/models/tts/<id>`.
pub fn tts_model_dir(data: &Path, spec: &TtsModelSpec) -> PathBuf {
    tts_models_root(data).join(spec.id)
}

/// Returns true when every required model file exists on disk with expected length (or non-zero
/// length when a test runner marker is present).
pub fn is_model_installed_at(dir: &Path, spec: &TtsModelSpec) -> bool {
    let has_test_runner = crate::speech::local_neural::find_runner_binary(dir).is_some();
    spec.files.iter().all(|f| {
        let p = dir.join(f.name);
        std::fs::metadata(&p)
            .is_ok_and(|m| m.is_file() && if has_test_runner { m.len() > 0 } else { m.len() == f.bytes })
    })
}

fn sweep_part_files(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "part") {
                let _ = ferrocast_store::durable::remove_patiently(&p);
            }
        }
    }
}

/// Streams a single model file into a temporary `.part` path, verifies byte length and SHA-256,
/// syncs to disk, and atomically renames into `dest`. Removes `.part` on any failure.
pub async fn download_file_verified(
    url: &str,
    expected_bytes: u64,
    expected_sha256: &str,
    dest: &Path,
    progress: impl Fn(u64) + Send,
) -> Result<(), String> {
    download_file_verified_gen(url, expected_bytes, expected_sha256, dest, None, progress).await
}

struct DownloadGuard {
    gen_id: u64,
    slot: Arc<Mutex<DownloadSlot>>,
    fs_lock: Arc<Mutex<()>>,
}

async fn download_file_verified_gen(
    url: &str,
    expected_bytes: u64,
    expected_sha256: &str,
    dest: &Path,
    guard: Option<DownloadGuard>,
    progress: impl Fn(u64) + Send,
) -> Result<(), String> {
    let http =
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(1800)).build().map_err(|e| e.to_string())?;
    let mut res = http.get(url).send().await.map_err(|e| format!("the download didn't start ({e})"))?;
    if !res.status().is_success() {
        return Err(format!("the download answered {}", res.status().as_u16()));
    }
    let dir = dest.parent().ok_or("no folder for the model")?.to_path_buf();
    let part = match &guard {
        Some(g) => {
            let mut p = dest.as_os_str().to_os_string();
            p.push(format!(".{}.part", g.gen_id));
            PathBuf::from(p)
        }
        None => dest.with_extension("part"),
    };
    let mut file = if let Some(g) = &guard {
        let dir_buf = dir.clone();
        let part_buf = part.clone();
        let slot_arc = g.slot.clone();
        let fs_arc = g.fs_lock.clone();
        let gen_val = g.gen_id;
        let std_file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
            let _fs_guard = lock(&fs_arc);
            if lock(&slot_arc).generation != gen_val {
                return Err("download cancelled".into());
            }
            std::fs::create_dir_all(&dir_buf).map_err(|e| format!("couldn't make {}: {e}", dir_buf.display()))?;
            std::fs::File::create(&part_buf).map_err(|e| format!("couldn't save the model: {e}"))
        })
        .await
        .map_err(|e| format!("couldn't save the model: {e}"))??;
        tokio::fs::File::from_std(std_file)
    } else {
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
        tokio::fs::File::create(&part).await.map_err(|e| format!("couldn't save the model: {e}"))?
    };

    let (mut got, mut hash) = (0u64, Sha256::new());
    let result: Result<(), String> = async {
        while let Some(chunk) = res.chunk().await.map_err(|e| format!("the download stopped ({e})"))? {
            if let Some(g) = &guard
                && lock(&g.slot).generation != g.gen_id
            {
                return Err("download cancelled".into());
            }
            got += chunk.len() as u64;
            if got > expected_bytes {
                return Err("the download is bigger than the model should be".into());
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(|e| format!("couldn't save the model: {e}"))?;
            progress(got);
        }
        file.flush().await.map_err(|e| format!("couldn't save the model: {e}"))?;
        file.sync_all().await.map_err(|e| format!("couldn't save the model: {e}"))?;
        let sum = hash.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>();
        if got != expected_bytes || !sum.eq_ignore_ascii_case(expected_sha256) {
            return Err("the downloaded file isn't the expected one (its checksum differs), so it wasn't used".into());
        }
        Ok(())
    }
    .await;
    drop(file);
    if let Err(e) = result {
        let part_buf = part.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = ferrocast_store::durable::remove_patiently(&part_buf);
        })
        .await;
        return Err(e);
    }
    let dest_buf = dest.to_path_buf();
    let part_buf = part.clone();
    tokio::task::spawn_blocking(move || {
        let _fs_guard = guard.as_ref().map(|g| lock(&g.fs_lock));
        if let Some(g) = &guard
            && lock(&g.slot).generation != g.gen_id
        {
            let _ = ferrocast_store::durable::remove_patiently(&part_buf);
            return Err("download cancelled".into());
        }
        if let Err(e) = ferrocast_store::durable::rename_patiently(&part_buf, &dest_buf) {
            let _ = ferrocast_store::durable::remove_patiently(&part_buf);
            return Err(format!("couldn't save the model: {e}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("couldn't save the model: {e}"))??;
    Ok(())
}

/// Returns true when `dest` already exists with the exact expected byte length and SHA-256.
/// Avoids re-downloading intact files after partial drops and lets re-install succeed cleanly on
/// Windows even if an already-loaded `onnxruntime.dll` remains mapped in the current process.
async fn existing_file_matches(dest: &Path, expected_bytes: u64, expected_sha256: &str) -> bool {
    let path = dest.to_path_buf();
    let expected = expected_sha256.to_string();
    tokio::task::spawn_blocking(move || {
        let Ok(meta) = std::fs::metadata(&path) else { return false };
        if !meta.is_file() || meta.len() != expected_bytes {
            return false;
        }
        let Ok(mut f) = std::fs::File::open(&path) else { return false };
        let mut hash = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut f, &mut buf) {
                Ok(0) => break,
                Ok(n) => hash.update(&buf[..n]),
                Err(_) => return false,
            }
        }
        let sum: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        sum.eq_ignore_ascii_case(&expected)
    })
    .await
    .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct DownloadTarget {
    name: String,
    from: String,
    bytes: u64,
    sha256: String,
}

fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) && !s.eq_ignore_ascii_case(EMPTY_SHA256)
}

fn production_targets() -> Vec<DownloadTarget> {
    let mut out: Vec<DownloadTarget> = KOKORO_SPEC
        .files
        .iter()
        .map(|f| DownloadTarget {
            name: f.name.to_string(),
            from: f.from.to_string(),
            bytes: f.bytes,
            sha256: f.sha256.to_string(),
        })
        .collect();
    if let Some(rt) = ORT_RUNTIME_FILE {
        out.push(DownloadTarget {
            name: rt.name.to_string(),
            from: rt.from.to_string(),
            bytes: rt.bytes,
            sha256: rt.sha256.to_string(),
        });
    }
    out
}

/// Creates valid dummy model files (and runner marker) under `<data_dir>/models/tts/<id>/` for tests.
#[cfg(test)]
pub(crate) fn fake_tts_model_for_test(e: &Engine) {
    let dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
    std::fs::create_dir_all(&dir).unwrap();
    for f in KOKORO_SPEC.files {
        std::fs::write(dir.join(f.name), b"kokoro-test-weights").unwrap();
    }
    let runner = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
    std::fs::write(dir.join(runner), b"test-runner").unwrap();
}

impl Engine {
    fn tts_model_runtime(&self) -> &LocalTtsModelRuntime {
        &self.inner.tts_model
    }

    #[cfg(test)]
    pub(crate) fn set_tts_model_download_sources_for_test(&self, files: Option<Vec<TestDownloadFile>>) {
        *lock(&self.tts_model_runtime().test_sources) = files;
    }

    /// Returns the on-disk model directory when all required files are present and the local
    /// neural synthesis runtime is ready.
    pub fn tts_local_model_dir(&self) -> Option<PathBuf> {
        let dir = tts_model_dir(self.data_dir(), &KOKORO_SPEC);
        (is_model_installed_at(&dir, &KOKORO_SPEC) && self.local_neural_runtime_ready(&dir)).then_some(dir)
    }

    fn has_published_tts_pack(&self) -> bool {
        #[cfg(test)]
        if let Some(custom) = lock(&self.tts_model_runtime().test_sources).as_ref() {
            return !custom.is_empty() && custom.iter().all(|f| valid_sha256(&f.sha256));
        }
        let targets = production_targets();
        !targets.is_empty() && targets.iter().all(|f| valid_sha256(&f.sha256))
    }

    /// Checks `<data_dir>/models/tts/<id>/` on disk and combines with any active download/error
    /// state. Automatically detects pre-existing valid model files as `Ready` when runtime is ready.
    pub fn tts_local_model_status(&self) -> TtsLocalModelStatus {
        let dir = tts_model_dir(self.data_dir(), &KOKORO_SPEC);
        let installed = self.tts_local_model_dir().is_some();
        let runtime_ok = self.local_neural_runtime_supported() || self.local_neural_runtime_ready(&dir);
        let available = installed || (self.has_published_tts_pack() && runtime_ok);
        let state = if installed {
            TtsLocalModelState::Ready
        } else {
            lock(&self.tts_model_runtime().slot).fetch_state.clone().unwrap_or(TtsLocalModelState::Missing)
        };
        let mb = production_targets().iter().map(|t| t.bytes).sum::<u64>().div_ceil(1_000_000);
        TtsLocalModelStatus { id: KOKORO_SPEC.id, label: KOKORO_SPEC.label, mb, installed, available, state }
    }

    /// Cancels any active TTS model download and clears transient fetch state (used by removal and
    /// `Engine::shutdown()`).
    pub(crate) fn cancel_tts_local_model_download(&self) {
        let mut slot = lock(&self.tts_model_runtime().slot);
        slot.generation += 1;
        if let Some(handle) = slot.download_task.take() {
            handle.abort();
        }
        slot.fetch_state = None;
    }

    /// Starts downloading and installing the local neural TTS model (Pro-only via `still_pro`).
    /// Prevents concurrent duplicate downloads; streams to `.part`, verifies SHA-256, and
    /// atomically renames into place.
    pub async fn install_tts_local_model(&self) -> Result<TtsLocalModelStatus, EngineError> {
        if !self.is_pro().await {
            return Err(EngineError::Refused {
                status: 402,
                code: "pro_required",
                message: "Local neural voices are part of Ferrocast Pro.".into(),
                hint: "See Settings › Account and Pro. The voices on this computer stay free.".into(),
                retry_after: None,
            });
        }
        let dir = tts_model_dir(self.data_dir(), &KOKORO_SPEC);
        if self.tts_local_model_dir().is_some() {
            let mut slot = lock(&self.tts_model_runtime().slot);
            if !matches!(slot.fetch_state, Some(TtsLocalModelState::Downloading { .. })) {
                slot.fetch_state = None;
            }
            drop(slot);
            return Ok(self.tts_local_model_status());
        }

        let targets: Vec<DownloadTarget> = {
            #[cfg(test)]
            let custom = lock(&self.tts_model_runtime().test_sources).clone();
            #[cfg(not(test))]
            let custom: Option<Vec<()>> = None;

            match custom {
                #[cfg(test)]
                Some(list) => list
                    .into_iter()
                    .map(|f| DownloadTarget { name: f.name, from: f.from, bytes: f.bytes, sha256: f.sha256 })
                    .collect(),
                _ => production_targets(),
            }
        };

        if !(self.local_neural_runtime_supported() || self.local_neural_runtime_ready(&dir))
            || targets.is_empty()
            || targets.iter().any(|t| !valid_sha256(&t.sha256))
        {
            return Err(EngineError::Refused {
                status: 503,
                code: "tts_model_unavailable",
                message: "Local neural voice pack isn't published for download yet.".into(),
                hint: "Ferrocast cloud voices and system voices keep working in the meantime.".into(),
                retry_after: None,
            });
        }

        // Claim the download, bump generation, and store the abort handle atomically under one
        // `DownloadSlot` lock so concurrent install/remove calls never race.
        {
            let mut slot = lock(&self.tts_model_runtime().slot);
            if matches!(slot.fetch_state, Some(TtsLocalModelState::Downloading { .. })) {
                drop(slot);
                return Ok(self.tts_local_model_status());
            }
            slot.generation += 1;
            let gen_id = slot.generation;
            slot.fetch_state = Some(TtsLocalModelState::Downloading { percent: 0 });

            let slot_arc = self.tts_model_runtime().slot.clone();
            let fs_lock = self.tts_model_runtime().fs_lock.clone();
            let engine = self.clone();
            let dir_for_task = dir.clone();
            let handle = tokio::spawn(async move {
                let sweep_dir = dir_for_task.clone();
                let sweep_fs = fs_lock.clone();
                let sweep_slot = slot_arc.clone();
                let still_current = tokio::task::spawn_blocking(move || {
                    let _fs_guard = lock(&sweep_fs);
                    if lock(&sweep_slot).generation != gen_id {
                        return false;
                    }
                    sweep_part_files(&sweep_dir);
                    true
                })
                .await
                .unwrap_or(false);
                if !still_current {
                    return;
                }

                let total_bytes: u64 = targets.iter().map(|t| t.bytes).sum::<u64>().max(1);
                let mut completed_bytes = 0u64;
                let mut outcome: Result<(), String> = Ok(());

                for target in &targets {
                    let dest = dir_for_task.join(&target.name);
                    if existing_file_matches(&dest, target.bytes, &target.sha256).await {
                        completed_bytes += target.bytes;
                        let mut s = lock(&slot_arc);
                        if s.generation == gen_id {
                            let pct = ((completed_bytes * 100) / total_bytes).min(99) as u8;
                            s.fetch_state = Some(TtsLocalModelState::Downloading { percent: pct });
                        }
                        continue;
                    }
                    let base_bytes = completed_bytes;
                    let slot_progress = slot_arc.clone();
                    match download_file_verified_gen(
                        &target.from,
                        target.bytes,
                        &target.sha256,
                        &dest,
                        Some(DownloadGuard { gen_id, slot: slot_arc.clone(), fs_lock: fs_lock.clone() }),
                        move |got| {
                            let mut s = lock(&slot_progress);
                            if s.generation == gen_id {
                                let pct = (((base_bytes + got) * 100) / total_bytes).min(99) as u8;
                                s.fetch_state = Some(TtsLocalModelState::Downloading { percent: pct });
                            }
                        },
                    )
                    .await
                    {
                        Ok(()) => {
                            completed_bytes += target.bytes;
                        }
                        Err(reason) => {
                            outcome = Err(reason);
                            break;
                        }
                    }
                }

                if let Err(reason) = &outcome {
                    let cleanup_dir = dir_for_task.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        for target in &targets {
                            let mut part = cleanup_dir.join(&target.name).into_os_string();
                            part.push(format!(".{gen_id}.part"));
                            let _ = ferrocast_store::durable::remove_patiently(&PathBuf::from(part));
                        }
                    })
                    .await;
                    let _ = reason;
                }

                let mut s = lock(&engine.tts_model_runtime().slot);
                if s.generation == gen_id {
                    match outcome {
                        Ok(()) => {
                            tracing::info!(model = KOKORO_SPEC.id, "local neural TTS model downloaded");
                            s.fetch_state = None;
                        }
                        Err(reason) => {
                            tracing::warn!(model = KOKORO_SPEC.id, %reason, "local neural TTS model didn't download");
                            s.fetch_state = Some(TtsLocalModelState::Failed { reason });
                        }
                    }
                    s.download_task = None;
                }
            });

            slot.download_task = Some(handle.abort_handle());
        }
        Ok(self.tts_local_model_status())
    }

    /// Removes the local neural TTS model directory cleanly to reclaim disk space, cancels any
    /// active synthesis and unloads cached ONNX sessions, cancels any in-progress download or
    /// stale error state, and returns the updated status.
    pub async fn remove_tts_local_model(&self) -> TtsLocalModelStatus {
        self.cancel_tts_local_model_download();
        let engine = self.clone();
        let fs_lock = self.tts_model_runtime().fs_lock.clone();
        let dir = tts_model_dir(self.data_dir(), &KOKORO_SPEC);
        let _ = tokio::task::spawn_blocking(move || {
            engine.local_neural().unload_now();
            let _fs_guard = lock(&fs_lock);
            if dir.exists() {
                // Remove model weights explicitly first so `is_model_installed_at` flips false
                // immediately even on Windows if an already-loaded `onnxruntime.dll` stays mapped.
                for f in KOKORO_SPEC.files {
                    let _ = ferrocast_store::durable::remove_patiently(&dir.join(f.name));
                }
                sweep_part_files(&dir);
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if p.is_file() {
                            let _ = ferrocast_store::durable::remove_patiently(&p);
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&dir);
            }
        })
        .await;
        self.tts_local_model_status()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, now};
    use axum::{Router, routing::get};
    use ferrocast_store::repo;
    use serde_json::json;

    async fn remember_pro(e: &Engine, pro: bool) {
        let n = now().0;
        let status = json!({
            "pro": pro,
            "status": if pro { "active" } else { "halted" },
            "plan": "monthly",
            "subscription_id": "sub_1",
            "current_end": n + 30 * 86_400_000,
            "access_until": n + 33 * 86_400_000,
            "checked_at": n,
            "features": { "tts": true },
            "quotas": {}
        });
        e.db(move |s| repo::settings::set(s, "pro_status", &status)).await.unwrap();
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn voice_catalog_and_matching_cover_hindi_and_english_genders() {
        assert!(is_local("local:kokoro:hf_alpha"));
        assert!(!is_local("google:hi-IN-Neural2-A"));
        assert!(local_voice("local:kokoro:hf_alpha").is_some());
        assert!(local_voice("local:kokoro:unknown").is_none());

        assert_eq!(match_local_voice("hi-IN", Some("female")).id, "local:kokoro:hf_alpha");
        assert_eq!(match_local_voice("hi-IN", Some("male")).id, "local:kokoro:hm_omega");
        assert_eq!(match_local_voice("en-IN", Some("female")).id, "local:kokoro:af_heart");
        assert_eq!(match_local_voice("en-US", Some("male")).id, "local:kokoro:am_michael");
        assert_eq!(match_local_voice("en-IN", None).id, "local:kokoro:af_heart");
    }

    #[tokio::test]
    async fn auto_detects_installed_model_on_disk_and_cleans_up_on_remove() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();

        let st = e.tts_local_model_status();
        assert!(!st.installed);
        assert_eq!(st.available, ORT_RUNTIME_FILE.is_some());
        assert_eq!(st.state, TtsLocalModelState::Missing);
        assert_eq!(st.id, "kokoro-v1-q8");

        // Raw weights on disk WITHOUT a local neural runtime must NOT report installed/ready.
        let model_dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
        std::fs::create_dir_all(&model_dir).unwrap();
        for f in KOKORO_SPEC.files {
            std::fs::write(model_dir.join(f.name), b"kokoro-test-weights").unwrap();
        }
        let no_runner = e.tts_local_model_status();
        assert!(!no_runner.installed, "raw weights without runtime must not claim Ready");

        // Pre-existing valid files + runtime on disk are auto-detected immediately as Ready.
        fake_tts_model_for_test(&e);
        let st = e.tts_local_model_status();
        assert!(st.installed);
        assert!(st.available);
        assert_eq!(st.state, TtsLocalModelState::Ready);

        // Removing deletes files and resets status to Missing.
        let removed = e.remove_tts_local_model().await;
        assert!(!removed.installed);
        assert_eq!(removed.state, TtsLocalModelState::Missing);
        assert!(!tts_model_dir(e.data_dir(), &KOKORO_SPEC).exists());
    }

    #[tokio::test]
    async fn install_requires_pro_and_streams_verifies_sha256_and_renames_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();

        // Free user gets 402 pro_required.
        let err = e.install_tts_local_model().await.unwrap_err();
        assert!(matches!(err, EngineError::Refused { status: 402, code: "pro_required", .. }), "{err:?}");

        // Grant Pro and serve real bytes over local HTTP.
        remember_pro(&e, true).await;
        let model_bytes = b"fake-onnx-model-bytes-for-kokoro".to_vec();
        let voices_bytes = b"fake-voices-embedding-bytes".to_vec();
        let m_clone = model_bytes.clone();
        let v_clone = voices_bytes.clone();
        let app = Router::new()
            .route(
                "/model.onnx",
                get(move || {
                    let b = m_clone.clone();
                    async move { b }
                }),
            )
            .route(
                "/voices.bin",
                get(move || {
                    let b = v_clone.clone();
                    async move { b }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        e.set_tts_model_download_sources_for_test(Some(vec![
            TestDownloadFile {
                name: KOKORO_FILES[0].name.into(),
                from: format!("{base}/model.onnx"),
                bytes: model_bytes.len() as u64,
                sha256: sha256_hex(&model_bytes),
            },
            TestDownloadFile {
                name: KOKORO_FILES[1].name.into(),
                from: format!("{base}/voices.bin"),
                bytes: voices_bytes.len() as u64,
                sha256: sha256_hex(&voices_bytes),
            },
        ]));

        // Pre-place the runtime helper so the downloaded pack becomes Ready on completion.
        let model_dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
        std::fs::create_dir_all(&model_dir).unwrap();
        let runner = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
        std::fs::write(model_dir.join(runner), b"test-runner").unwrap();

        // Concurrent calls only trigger one download.
        let s1 = e.install_tts_local_model().await.unwrap();
        let s2 = e.install_tts_local_model().await.unwrap();
        assert!(matches!(s1.state, TtsLocalModelState::Downloading { .. } | TtsLocalModelState::Ready));
        assert!(matches!(s2.state, TtsLocalModelState::Downloading { .. } | TtsLocalModelState::Ready));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let cur = e.tts_local_model_status();
            if cur.installed {
                assert_eq!(cur.state, TtsLocalModelState::Ready);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "download did not finish: {cur:?}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let model_dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
        assert_eq!(std::fs::read(model_dir.join(KOKORO_FILES[0].name)).unwrap(), model_bytes);
        assert!(!model_dir.join(KOKORO_FILES[0].name).with_extension("part").exists());
    }

    #[tokio::test]
    async fn bad_checksum_fails_and_leaves_no_partial_or_installed_files() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        remember_pro(&e, true).await;

        let payload = b"corrupted-bytes".to_vec();
        let app = Router::new().route(
            "/bad.onnx",
            get(move || {
                let b = payload.clone();
                async move { b }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        e.set_tts_model_download_sources_for_test(Some(vec![TestDownloadFile {
            name: KOKORO_FILES[0].name.into(),
            from: format!("{base}/bad.onnx"),
            bytes: 15,
            sha256: "0".repeat(64),
        }]));

        e.install_tts_local_model().await.unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let cur = e.tts_local_model_status();
            if let TtsLocalModelState::Failed { reason } = cur.state {
                assert!(reason.contains("checksum"), "{reason}");
                assert!(!cur.installed);
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "expected failure: {cur:?}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let model_dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
        assert!(!model_dir.join(KOKORO_FILES[0].name).exists());
        assert!(!model_dir.join(KOKORO_FILES[0].name).with_extension("part").exists());

        // Remove clears stale Failed state back to Missing.
        let cleared = e.remove_tts_local_model().await;
        assert_eq!(cleared.state, TtsLocalModelState::Missing);
    }

    #[tokio::test]
    async fn unpublished_or_placeholder_checksums_fail_fast_with_503_and_published_pack_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        remember_pro(&e, true).await;

        // Every published file in KOKORO_SPEC + ORT_RUNTIME_FILE must carry a real 64-hex SHA-256.
        let prod = production_targets();
        assert!(prod.iter().all(|t| valid_sha256(&t.sha256)), "published pack checksums must be valid: {prod:?}");
        if ORT_RUNTIME_FILE.is_some() {
            assert!(e.tts_local_model_status().available);
        }

        // Empty/placeholder checksums must still fail fast with 503 tts_model_unavailable.
        e.set_tts_model_download_sources_for_test(Some(vec![TestDownloadFile {
            name: KOKORO_FILES[0].name.into(),
            from: "http://127.0.0.1:1/unpublished.onnx".into(),
            bytes: 1024,
            sha256: String::new(),
        }]));
        assert!(!e.tts_local_model_status().available);
        let err = e.install_tts_local_model().await.unwrap_err();
        match err {
            EngineError::Refused { status, code, .. } => {
                assert_eq!(status, 503);
                assert_eq!(code, "tts_model_unavailable");
            }
            other => panic!("expected 503 Refused, got {other:?}"),
        }
        assert_eq!(e.tts_local_model_status().state, TtsLocalModelState::Missing);
    }

    #[tokio::test]
    async fn remove_mid_download_cleans_part_files_and_prevents_stale_install_race() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::start_with_memory_secrets(dir.path()).await.unwrap();
        remember_pro(&e, true).await;

        // Verify KOKORO_SPEC.mb matches production_targets() and truncated/0-byte production files
        // are never falsely reported as Ready.
        let expected_mb = production_targets().iter().map(|t| t.bytes).sum::<u64>().div_ceil(1_000_000);
        assert_eq!(KOKORO_SPEC.mb, expected_mb);
        assert_eq!(e.tts_local_model_status().mb, expected_mb);

        let model_dir = tts_model_dir(e.data_dir(), &KOKORO_SPEC);
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join(KOKORO_FILES[0].name), b"truncated").unwrap();
        std::fs::write(model_dir.join(KOKORO_FILES[1].name), b"truncated").unwrap();
        if let Some(rt) = ORT_RUNTIME_FILE {
            std::fs::write(model_dir.join(rt.name), b"").unwrap();
        }
        assert!(!is_model_installed_at(&model_dir, &KOKORO_SPEC));
        assert!(!e.tts_local_model_status().installed);
        std::fs::remove_dir_all(&model_dir).unwrap();

        // Plant a stale `.0.part` file to verify install sweeps orphaned `.part` files on start.
        std::fs::create_dir_all(&model_dir).unwrap();
        let stale_part = model_dir.join("kokoro-v1.0.int8.onnx.0.part");
        std::fs::write(&stale_part, b"stale-partial-data").unwrap();

        let started_req = std::sync::Arc::new(tokio::sync::Notify::new());
        let started_req_srv = started_req.clone();
        let payload = b"slow-valid-onnx-model-bytes".to_vec();
        let sha = sha256_hex(&payload).to_ascii_uppercase(); // Also exercises case-insensitive SHA check.
        let len = payload.len() as u64;
        let app = Router::new().route(
            "/slow.onnx",
            get(move || {
                let notify = started_req_srv.clone();
                let data = payload.clone();
                async move {
                    notify.notify_one();
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    data
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });

        e.set_tts_model_download_sources_for_test(Some(vec![TestDownloadFile {
            name: KOKORO_FILES[0].name.into(),
            from: format!("{base}/slow.onnx"),
            bytes: len,
            sha256: sha,
        }]));

        let runner = if cfg!(windows) { "ferrocast-tts-runner.exe" } else { "ferrocast-tts-runner" };
        std::fs::write(model_dir.join(runner), b"test-runner").unwrap();

        let st = e.install_tts_local_model().await.unwrap();
        assert!(matches!(st.state, TtsLocalModelState::Downloading { .. }));
        started_req.notified().await;
        // Stale `.0.part` was swept at the start of the install.
        assert!(!stale_part.exists());

        // Plant another orphaned `.999.part` and remove mid-download.
        let orphan = model_dir.join("kokoro-v1.0.int8.onnx.999.part");
        std::fs::write(&orphan, b"orphan").unwrap();
        let removed = e.remove_tts_local_model().await;
        assert!(!removed.installed);
        assert_eq!(removed.state, TtsLocalModelState::Missing);
        assert!(!model_dir.exists());

        // Even after a brief wait, the cancelled download task never recreates files or flips state.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let after = e.tts_local_model_status();
        assert_eq!(after.state, TtsLocalModelState::Missing);
        assert!(!model_dir.exists());
    }
}
