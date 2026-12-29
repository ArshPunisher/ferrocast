//! Resource packs for the editor: fonts, sounds, stickers, overlays and looks, downloaded when the
//! user asks and used offline after. The list of packs is part of the app (it is signed with it),
//! with each file's size and SHA-256: what comes back from the internet is that very file or it is
//! refused. A pack holds only files the editor reads as data; nothing in it runs.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::Digest;
use tokio::io::AsyncWriteExt;

use super::doc::Ms;
use super::graph::InputFormat;
use super::media::FontSize;
use crate::clips::jobs::{JobCtx, JobKind, JobView, Made, cancelled};
use crate::clips::{io_refuse, is_plain_file, open_plain, plain_name};
use crate::plugin_catalog::{Source, download_client, file_url, hex_bytes};
use crate::{Engine, EngineError};

/// The packs this version of the app knows (made by `ferrocast-store/reels/build.py`).
const CATALOG: &str = include_str!("../../assets/reels/packs.json");
const FROM: &str = "https://github.com/ArshPunisher/ferrocast-store/releases/download/reels-packs-1/";
const MAX_ASSETS: usize = 2_000;
const MAX_PACK: u64 = 200 * 1024 * 1024;
const MAX_INDEX: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CatalogPack {
    pub id: String,
    pub name: String,
    pub version: String,
    pub file: String,
    pub bytes: u64,
    pub sha256: String,
    #[serde(default)]
    pub counts: BTreeMap<String, u32>,
    #[serde(default)]
    pub about: String,
    /// The licences of what is in it, by short name.
    #[serde(default)]
    pub licences: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Catalog {
    packs: Vec<CatalogPack>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackKind {
    Font,
    Sound,
    Sticker,
    Overlay,
    Look,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SheetInfo {
    pub frames: u16,
    pub cols: u16,
    pub fps: f64,
}

/// One file of a pack, as its `pack.json` lists it. The licence of each is in there too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackAsset {
    pub path: String,
    pub kind: PackKind,
    pub title: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, flatten, skip_serializing_if = "Option::is_none")]
    pub size: Option<FontSize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur: Option<Ms>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sprite: Option<SheetInfo>,
    #[serde(default, skip_serializing)]
    pub bytes: u64,
    #[serde(default, skip_serializing)]
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
struct PackIndex {
    id: String,
    version: String,
    assets: Vec<PackAsset>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PackState {
    None,
    Installed,
    Update,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PackView {
    pub id: String,
    pub name: String,
    pub about: String,
    pub licences: Vec<String>,
    pub version: String,
    pub bytes: u64,
    pub counts: BTreeMap<String, u32>,
    pub state: PackState,
    pub assets: Vec<PackAsset>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PacksView {
    pub packs: Vec<PackView>,
    pub used_bytes: u64,
}

static PACKS: LazyLock<Vec<CatalogPack>> = LazyLock::new(|| match serde_json::from_str::<Catalog>(CATALOG) {
    Ok(c) => c.packs,
    Err(e) => {
        tracing::error!(error = %e, "the list of resource packs can't be read");
        Vec::new()
    }
});

fn refuse(status: u16, code: &'static str, message: &str, hint: &str) -> EngineError {
    EngineError::Refused { status, code, message: message.into(), hint: hint.into(), retry_after: None }
}

fn no_pack() -> EngineError {
    refuse(404, "pack_not_found", "There is no such resource pack.", "Update the app, then look again.")
}

fn not_installed() -> EngineError {
    refuse(404, "pack_file_missing", "This needs a resource pack that isn't installed.", "Install it in Resources.")
}

fn damaged(what: &str) -> EngineError {
    tracing::warn!(what, "a resource pack was refused");
    refuse(502, "pack_damaged", "The download didn't match, so nothing was installed.", "Try again in a while.")
}

/// A path inside a pack: up to four plain names. `None` for anything else.
fn inside(path: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = path.split('/').collect();
    (parts.len() <= 4 && parts.iter().all(|p| plain_name(p).is_ok())).then(|| parts.iter().collect())
}

/// A pack only holds files the editor and ffmpeg read as data, of the kind they are listed as.
fn right_type(a: &PackAsset) -> bool {
    let path = Path::new(&a.path);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    use InputFormat::{Aac, Flac, Jpeg, M4a, Mp3, Ogg, Png, Wav, Webp};
    match a.kind {
        PackKind::Font => matches!(ext.as_str(), "ttf" | "otf") && a.size.is_some() && a.family.is_some(),
        PackKind::Look => ext == "cube",
        PackKind::Sound => matches!(InputFormat::from_path(path), Some(Aac | Flac | M4a | Mp3 | Ogg | Wav)),
        PackKind::Sticker | PackKind::Overlay => matches!(InputFormat::from_path(path), Some(Jpeg | Png | Webp)),
    }
}

fn read_index(dir: &Path) -> Option<PackIndex> {
    let mut bytes = Vec::new();
    open_plain(&dir.join("pack.json")).ok()?.take(MAX_INDEX).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Unpacks a checked download into `to` (a new folder): only what its index lists, each at the
/// size and SHA-256 listed.
fn unpack(file: &Path, pack: &CatalogPack, to: &Path) -> Result<(), EngineError> {
    let io = |e: std::io::Error| io_refuse("Couldn't unpack the resources", &e);
    let f = open_plain(file).map_err(io)?;
    let mut zip = zip::ZipArchive::new(f).map_err(|_| damaged("not a zip"))?;
    let mut index = Vec::new();
    zip.by_name("pack.json")
        .map_err(|_| damaged("no index"))?
        .take(MAX_INDEX + 1)
        .read_to_end(&mut index)
        .map_err(|_| damaged("the index can't be read"))?;
    let list: PackIndex = serde_json::from_slice(&index).map_err(|_| damaged("the index can't be read"))?;
    if list.id != pack.id || list.version != pack.version || list.assets.len() > MAX_ASSETS {
        return Err(damaged("the index is another pack's"));
    }
    let mut total = 0_u64;
    let mut seen = HashSet::new();
    std::fs::create_dir_all(to).map_err(io)?;
    for a in &list.assets {
        let path = inside(&a.path).filter(|_| right_type(a)).ok_or_else(|| damaged("a file's name or kind"))?;
        // Names that differ only in case are one file on Windows and macOS.
        if !seen.insert(a.path.to_lowercase()) || path == Path::new("pack.json") {
            return Err(damaged("a file listed twice"));
        }
        total = total.saturating_add(a.bytes);
        if total > MAX_PACK {
            return Err(damaged("too big"));
        }
        let mut bytes = Vec::new();
        zip.by_name(&a.path)
            .map_err(|_| damaged("a file is missing"))?
            .take(a.bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| damaged("a file can't be read"))?;
        if bytes.len() as u64 != a.bytes || !hex_bytes(&sha2::Sha256::digest(&bytes)).eq_ignore_ascii_case(&a.sha256) {
            return Err(damaged("a file's fingerprint"));
        }
        let out = to.join(path);
        if let Some(d) = out.parent() {
            std::fs::create_dir_all(d).map_err(io)?;
        }
        std::fs::write(out, bytes).map_err(io)?;
    }
    // The licences travel with the files.
    let mut text = Vec::new();
    if let Ok(l) = zip.by_name("LICENSES.txt") {
        l.take(MAX_INDEX).read_to_end(&mut text).map_err(|_| damaged("the licences can't be read"))?;
    }
    std::fs::write(to.join("LICENSES.txt"), text).map_err(io)?;
    std::fs::write(to.join("pack.json"), index).map_err(io)
}

/// Held while a pack's folder is swapped, so looking at it can't undo the swap halfway.
static PLACING: Mutex<()> = Mutex::new(());

/// Brings back the pack that was there if the app stopped in the middle of replacing it.
fn recover(place: &Path) {
    let _one = PLACING.lock().unwrap_or_else(PoisonError::into_inner);
    bring_back(place);
}

/// Only while holding [`PLACING`].
fn bring_back(place: &Path) {
    let old = place.with_extension("old");
    if !place.exists()
        && old.is_dir()
        && let Err(e) = std::fs::rename(&old, place)
    {
        tracing::warn!(error = %e, "an earlier resource pack couldn't be brought back");
    }
}

/// Puts an unpacked folder in its place. The one before is set aside and comes back if the new one
/// can't take its place (or, after a crash, with [`recover`]).
fn put(new: &Path, place: &Path) -> std::io::Result<()> {
    let _one = PLACING.lock().unwrap_or_else(PoisonError::into_inner);
    let old = place.with_extension("old");
    // What an earlier, broken off replacing left may be the only good copy.
    bring_back(place);
    let _ = std::fs::remove_dir_all(&old);
    let had = place.exists();
    if had {
        std::fs::rename(place, &old)?;
    }
    if let Err(e) = std::fs::rename(new, place) {
        if had {
            let _ = std::fs::rename(&old, place);
        }
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

fn view(p: &CatalogPack, dir: &Path) -> PackView {
    let have = read_index(&dir.join(&p.id)).filter(|i| i.id == p.id);
    PackView {
        id: p.id.clone(),
        name: p.name.clone(),
        about: p.about.clone(),
        licences: p.licences.clone(),
        version: p.version.clone(),
        bytes: p.bytes,
        counts: p.counts.clone(),
        state: match &have {
            None => PackState::None,
            Some(i) if i.version == p.version => PackState::Installed,
            Some(_) => PackState::Update,
        },
        assets: have.map(|i| i.assets).unwrap_or_default(),
    }
}

/// While the packs aren't online yet, a developer's own build folder (never in a release).
fn local_folder() -> Option<PathBuf> {
    if cfg!(debug_assertions) { std::env::var_os("FERROCAST_REEL_PACKS").map(PathBuf::from) } else { None }
}

fn known(id: &str) -> Result<&'static CatalogPack, EngineError> {
    PACKS.iter().find(|p| p.id == id).ok_or_else(no_pack)
}

impl Engine {
    pub async fn reel_packs(&self) -> Result<PacksView, EngineError> {
        let dir = self.reels_dir("packs");
        tokio::task::spawn_blocking(move || {
            for p in PACKS.iter() {
                recover(&dir.join(&p.id));
            }
            let packs: Vec<PackView> = PACKS.iter().map(|p| view(p, &dir)).collect();
            let used_bytes = packs.iter().flat_map(|p| &p.assets).map(|a| a.bytes).sum();
            PacksView { packs, used_bytes }
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))
    }

    pub(super) fn has_pack(&self, id: &str) -> bool {
        is_plain_file(&self.reels_dir("packs").join(id).join("pack.json"))
    }

    /// An installed pack's file, from the document's `<pack>/<path>`.
    pub fn pack_file(&self, name: &str) -> Result<PathBuf, EngineError> {
        let (pack, path) = name.split_once('/').ok_or_else(not_installed)?;
        let id = known(pack).map_err(|_| not_installed())?.id.as_str();
        let file = self.reels_dir("packs").join(id).join(inside(path).ok_or_else(not_installed)?);
        if is_plain_file(&file) { Ok(file) } else { Err(not_installed()) }
    }

    /// Downloads a pack and puts it in place → the job.
    pub async fn install_reel_pack(&self, id: &str) -> Result<JobView, EngineError> {
        let pack = known(id)?;
        let packs = self.reels_dir("packs");
        Ok(self.start_clip_job(JobKind::Pack, format!("Install {}", pack.name), move |ctx| async move {
            let io = |e: std::io::Error| io_refuse("Couldn't keep the resources", &e);
            tokio::fs::create_dir_all(&packs).await.map_err(io)?;
            let work = packs.join(format!("{}.{:x}.new", pack.id, fastrand::u64(..)));
            let file = work.with_extension("part");
            let done = ctx.install(pack, &file, &work, &packs.join(&pack.id)).await;
            let _ = tokio::fs::remove_file(&file).await;
            let _ = tokio::fs::remove_dir_all(&work).await;
            done.map(|()| Made { output: None })
        }))
    }

    /// Takes a pack off this PC (it can be downloaded again).
    pub async fn remove_reel_pack(&self, id: &str) -> Result<(), EngineError> {
        let dir = self.reels_dir("packs").join(&known(id)?.id);
        // A copy set aside by a stopped install would otherwise come back.
        let _ = tokio::fs::remove_dir_all(dir.with_extension("old")).await;
        match tokio::fs::remove_dir_all(dir).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io_refuse("Couldn't remove the resources", &e)),
            _ => Ok(()),
        }
    }
}

impl JobCtx {
    async fn install(
        &self,
        pack: &'static CatalogPack,
        file: &Path,
        work: &Path,
        place: &Path,
    ) -> Result<(), EngineError> {
        let io = |e: std::io::Error| io_refuse("Couldn't keep the resources", &e);
        let mut out = tokio::fs::File::create_new(file).await.map_err(io)?;
        let digest = if let Some(dir) = local_folder() {
            let bytes = tokio::fs::read(dir.join(&pack.file)).await.map_err(io)?;
            out.write_all(&bytes).await.map_err(io)?;
            hex_bytes(&sha2::Sha256::digest(&bytes))
        } else {
            tokio::select! {
                d = self.fetch(pack, &mut out) => d?,
                () = self.cancel.wait() => return Err(cancelled()),
            }
        };
        out.flush().await.map_err(io)?;
        drop(out);
        if !digest.eq_ignore_ascii_case(&pack.sha256) {
            return Err(damaged("the pack's fingerprint"));
        }
        self.progress(0.9);
        // A cancel that came after the download still stops it.
        if self.cancel.is_set() {
            return Err(cancelled());
        }
        let (file, work, place) = (file.to_path_buf(), work.to_path_buf(), place.to_path_buf());
        tokio::task::spawn_blocking(move || {
            unpack(&file, pack, &work)?;
            put(&work, &place).map_err(|e| io_refuse("Couldn't keep the resources", &e))
        })
        .await
        .map_err(|e| EngineError::Internal(e.to_string()))?
    }

    /// Reads the pack from the internet into `out` → its SHA-256.
    async fn fetch(&self, pack: &CatalogPack, out: &mut tokio::fs::File) -> Result<String, EngineError> {
        let away = |e: String| {
            tracing::warn!(error = %e, pack = pack.id, "a resource pack couldn't be downloaded");
            refuse(
                502,
                "pack_unreachable",
                "The resources couldn't be downloaded.",
                "Check the internet and try again.",
            )
        };
        let src = Source { url: FROM.into(), keys: Vec::new(), local: false };
        let url = file_url(&format!("{FROM}{}", pack.file), &src).ok_or_else(|| away("a bad address".into()))?;
        let mut r = download_client(&src)?.get(url).send().await.map_err(|e| away(e.to_string()))?;
        if !r.status().is_success() {
            return Err(away(format!("it said {}", r.status())));
        }
        let mut hash = sha2::Sha256::new();
        let mut got = 0_u64;
        while let Some(chunk) = r.chunk().await.map_err(|e| away(e.to_string()))? {
            got += chunk.len() as u64;
            if got > pack.bytes {
                return Err(damaged("longer than listed"));
            }
            hash.update(&chunk);
            out.write_all(&chunk).await.map_err(|e| io_refuse("Couldn't keep the resources", &e))?;
            self.progress(0.9 * got as f32 / pack.bytes.max(1) as f32);
        }
        Ok(hex_bytes(&hash.finalize()))
    }
}

#[cfg(test)]
#[path = "packs_tests.rs"]
mod tests;
