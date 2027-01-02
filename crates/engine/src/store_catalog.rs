//! Community Theme Store catalog & installer (Phase 3 #18, R37).
//!
//! Fetches a minisign-signed catalog JSON (checking signature & byte bounds before parsing),
//! validates creators, items, URLs, paths, hashes, and p2e custom alert HTML/CSS, and installs
//! pure-data `.ferrodesign` archives, sandboxed `.ferroalert` bundles, or sandboxed `.zip`
//! plugins with persistent one-click undo. Zero usage telemetry is ever transmitted.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine as _;
use ferrocast_core::alert::{ALERT_KINDS, Variation, canonicalize_variation, default_rules, validate_variation};
pub use ferrocast_core::design::{
    DEFAULT_ALERT, Design, DesignKind, EventKey, MAX_ABILITIES, MAX_CATALOG_BYTES, MAX_CREATORS, MAX_ITEMS, MAX_SCHEMA,
    MAX_SIG_BYTES, MotionTag, STORE_CATALOG_BACKUP_KEY, STORE_CATALOG_FILE, STORE_CATALOG_KEY, STORE_CATALOG_KEYS,
    STORE_CATALOG_URL, StyleTag, baked_catalog_keys, supported_ability, valid_ability_slug,
};
use ferrocast_core::layer::is_color;
use ferrocast_store::repo::store_catalog::{
    DisplacedDefault, PluginSnapshot, RuleChange, StoreInstallRecord, StoreUndoEntry, StoreUndoSnapshot,
    StoreUndoSummary,
};
use ferrocast_store::{Store, designfile, durable, repo};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::plugin_catalog::{
    Source, VerifiedSignature, client as http_client, fetch_capped, file_url, hex_bytes, key_hash, newer,
    verify_signed_any,
};
use crate::plugins::{ACTIONS as PLUGIN_ACTIONS, MAX_ZIP as MAX_PLUGIN_ZIP, read_zip as read_plugin_zip};
use crate::{Engine, EngineError, now};

/// The catalog's highest accepted signing time and `generated_at` (settings key): an older
/// catalog than this is a replay and is refused.
const FLOOR_KEY: &str = "store_catalog_floor";
/// Revoked catalog public key SHA-256 digests (`settings` key), populated only from signed catalogs.
const REVOKED_KEYS_SETTING: &str = "store_revoked_keys";
const DISK_CACHE_DIR: &str = "cache";
const DISK_CACHE_FILE: &str = "store-catalog.signed";
const MAX_DISK_CACHE_BYTES: usize = MAX_CATALOG_BYTES + MAX_SIG_BYTES + 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct CatalogFloor {
    signed_at: i64,
    generated_at: i64,
}

/// Checks the Store catalog against a set of keys: signature, and that it was signed as the Store
/// catalog.
pub fn verify_store_any(list: &[u8], sig: &str, keys: &[String]) -> Result<VerifiedSignature, String> {
    let s = verify_signed_any(list, sig, keys)?;
    if s.file != STORE_CATALOG_FILE {
        return Err("the signature is for another catalog".into());
    }
    Ok(s)
}

/// Checks the Store catalog: signature, and that it was signed as the Store catalog.
pub fn verify_store(list: &[u8], sig: &str, key: &str) -> Result<crate::plugin_catalog::SignedFor, String> {
    let s = verify_store_any(list, sig, &[key.to_string()])?;
    Ok(crate::plugin_catalog::SignedFor { timestamp: s.timestamp, file: s.file })
}

#[cfg_attr(feature = "test-catalog", allow(dead_code))]
pub(crate) fn baked_keys() -> Vec<String> {
    baked_catalog_keys()
}

/// Hard security bounds on catalog and package reads.
pub const MAX_DESIGN_PACKAGE_BYTES: usize = designfile::MAX_FILE as usize;
pub const MAX_ALERT_PACKAGE_BYTES: usize = 512 * 1024;
pub const MAX_PLUGIN_PACKAGE_BYTES: usize = MAX_PLUGIN_ZIP as usize;
pub const MAX_ASSET_BYTES: usize = 10 * 1024 * 1024;
pub const CACHE_TTL: Duration = Duration::from_secs(600);
pub const STALE_AFTER_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[cfg(any(test, feature = "test-catalog"))]
static STORE_SOURCE: Mutex<Option<Source>> = Mutex::new(None);
static STORE_CACHE: Mutex<Option<CachedCatalog>> = Mutex::new(None);

/// Install, update, uninstall and undo take turns: two at once could both pass the "already
/// installed?" check and import everything twice.
static STORE_WRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Accepting a catalog (floor check, floor update, cache) takes turns too.
static STORE_PUBLISH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes read/remove vs atomic write on `cache/store-catalog.signed`.
static DISK_CACHE_IO: Mutex<()> = Mutex::new(());

struct SignedAt {
    timestamp: i64,
}

/// Tests only: holds the next catalog being accepted inside its turn until released.
#[cfg(test)]
static PUBLISH_PAUSE: Mutex<Option<std::sync::Arc<tokio::sync::Notify>>> = Mutex::new(None);

#[cfg(test)]
async fn test_pause_in_publish() {
    let hold = PUBLISH_PAUSE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(n) = hold {
        n.notified().await;
    }
}

type SourceId = (String, Vec<String>);

fn normalized_keys(keys: &[String]) -> Vec<String> {
    keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).map(str::to_string).collect()
}

fn source_id(src: &Source) -> SourceId {
    (src.url.clone(), normalized_keys(&src.keys))
}

fn active_keys(src: &Source, revoked: &[String]) -> Vec<String> {
    normalized_keys(&src.keys)
        .into_iter()
        .filter(|k| {
            let h = key_hash(k);
            !revoked.iter().any(|r| r.eq_ignore_ascii_case(&h))
        })
        .collect()
}

#[derive(Debug, Clone)]
struct CachedCatalog {
    /// The source (URL and keys) this catalog was fetched and verified from. It is served only to a
    /// caller that asks for that same source.
    from: SourceId,
    /// `Some(t)` for a fresh cloud fetch until `CACHE_TTL`; `None` once expired or hydrated from
    /// disk cache so the next `fresh=false` call still tries the network first.
    at: Option<Instant>,
    fetched_at: i64,
    signed_at: i64,
    signed_key_hash: String,
    catalog: VerifiedCatalog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskCacheHeader {
    v: u32,
    source_url: String,
    fetched_at: i64,
    sig: String,
    len: usize,
}

fn disk_cache_path(store: &Store) -> PathBuf {
    store.dir().join(DISK_CACHE_DIR).join(DISK_CACHE_FILE)
}

fn write_disk_cache_sync(
    path: &Path,
    source_url: &str,
    fetched_at: i64,
    sig: &str,
    list: &[u8],
) -> std::io::Result<()> {
    let header = DiskCacheHeader {
        v: 1,
        source_url: source_url.to_string(),
        fetched_at,
        sig: sig.trim().to_string(),
        len: list.len(),
    };
    let mut header_bytes = serde_json::to_vec(&header).map_err(std::io::Error::other)?;
    header_bytes.reserve(1 + list.len());
    header_bytes.push(b'\n');
    header_bytes.extend_from_slice(list);
    let _io = DISK_CACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
    durable::write_atomic_raw(path, &header_bytes)
}

fn read_and_verify_disk_cache_sync(
    path: &Path,
    src: &Source,
    preview_only: bool,
    floor: CatalogFloor,
    revoked: &[String],
) -> Option<(VerifiedCatalog, i64, String, i64)> {
    if preview_only {
        return None;
    }
    let _io = DISK_CACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
    let file = match durable::retry_on_sharing(|| std::fs::File::open(path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "couldn't open Store catalog disk cache");
            return None;
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = file.take((MAX_DISK_CACHE_BYTES + 1) as u64).read_to_end(&mut buf) {
        tracing::warn!(error = %e, path = %path.display(), "couldn't read Store catalog disk cache");
        let _ = durable::remove_patiently(path);
        return None;
    }
    if buf.len() > MAX_DISK_CACHE_BYTES {
        tracing::warn!(path = %path.display(), "Store catalog disk cache exceeds size bound; removing");
        let _ = durable::remove_patiently(path);
        return None;
    }
    let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
        tracing::warn!(path = %path.display(), "Store catalog disk cache is missing header; removing");
        let _ = durable::remove_patiently(path);
        return None;
    };
    let hdr: DiskCacheHeader = match serde_json::from_slice(&buf[..nl]) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "Store catalog disk cache header invalid; removing");
            let _ = durable::remove_patiently(path);
            return None;
        }
    };
    let body = &buf[nl + 1..];
    if hdr.v != 1
        || hdr.source_url != src.url
        || hdr.sig.trim().is_empty()
        || hdr.sig.len() > MAX_SIG_BYTES
        || hdr.len > MAX_CATALOG_BYTES
        || body.len() != hdr.len
    {
        tracing::warn!(path = %path.display(), "Store catalog disk cache metadata mismatch; removing");
        let _ = durable::remove_patiently(path);
        return None;
    }
    let keys = active_keys(src, revoked);
    if keys.is_empty() {
        tracing::warn!(path = %path.display(), "no active keys to verify Store catalog disk cache; removing");
        let _ = durable::remove_patiently(path);
        return None;
    }
    let signed = match verify_store_any(body, &hdr.sig, &keys) {
        Ok(s) => s,
        Err(why) => {
            tracing::warn!(%why, path = %path.display(), "Store catalog disk cache failed signature check; removing");
            let _ = durable::remove_patiently(path);
            return None;
        }
    };
    let signer_hash = key_hash(&signed.key);
    if signed.timestamp < floor.signed_at {
        tracing::warn!(
            signed = signed.timestamp,
            floor = floor.signed_at,
            "Store catalog disk cache below signed floor; removing"
        );
        let _ = durable::remove_patiently(path);
        return None;
    }
    let verified = match parse_and_validate_catalog(body, src) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "Store catalog disk cache failed validation; removing");
            let _ = durable::remove_patiently(path);
            return None;
        }
    };
    if verified.generated_at < floor.generated_at {
        tracing::warn!(
            generated = verified.generated_at,
            floor = floor.generated_at,
            "Store catalog disk cache below generated floor; removing"
        );
        let _ = durable::remove_patiently(path);
        return None;
    }
    if !verified.revoked_key_hashes.is_empty() {
        if verified.revoked_key_hashes.iter().any(|h| h.eq_ignore_ascii_case(&signer_hash)) {
            tracing::warn!(path = %path.display(), "Store catalog disk cache attempted self-revocation; removing");
            let _ = durable::remove_patiently(path);
            return None;
        }
        let mut combined = revoked.to_vec();
        for h in &verified.revoked_key_hashes {
            let lower = h.to_ascii_lowercase();
            if !combined.contains(&lower) {
                combined.push(lower);
            }
        }
        if active_keys(src, &combined).is_empty() {
            tracing::warn!(path = %path.display(), "Store catalog disk cache revokes all keys; removing");
            let _ = durable::remove_patiently(path);
            return None;
        }
    }
    Some((verified, hdr.fetched_at, signer_hash, signed.timestamp))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PulledItem {
    pub id: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub pulled_at: i64,
}

#[derive(Debug, Clone)]
struct IncompatibleItem {
    title: String,
    min_app_version: Option<String>,
}

#[derive(Debug, Clone)]
struct VerifiedCatalog {
    generated_at: i64,
    revoked_key_hashes: Vec<String>,
    pulled: Vec<PulledItem>,
    creators: Vec<StoreCreator>,
    items: Vec<StoreItemRaw>,
    incompatible: HashMap<String, IncompatibleItem>,
    warnings: Vec<String>,
}

/// Overrides the Community Store catalog URL/key. Tests only: this function does not exist in a
/// release build (the `test-catalog` feature is for the server's tests).
#[cfg(any(test, feature = "test-catalog"))]
pub fn set_source(s: Source) {
    *STORE_SOURCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
    *STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Clears any test override for the Community Store catalog.
#[cfg(any(test, feature = "test-catalog"))]
pub fn clear_source() {
    *STORE_SOURCE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Debug builds only: `FERROCAST_STORE_URL=http://127.0.0.1:PORT/store-catalog.json` reads the
/// catalog from a local copy of the store repository (`python3 -m http.server PORT` inside it),
/// so a change can be looked at before it is pushed. Only this machine (127.0.0.1, with a port) is
/// accepted, and the catalog must still carry a signature that verifies with the pinned key, so
/// nothing the real store would refuse gets in. The function is not in a release build.
#[cfg(any(test, all(debug_assertions, not(feature = "test-catalog"))))]
fn debug_source(value: Option<&str>) -> Option<Source> {
    let url = reqwest::Url::parse(value?.trim()).ok()?;
    let ok = url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.path().ends_with("/store-catalog.json");
    ok.then(|| Source { url: url.to_string(), keys: baked_keys(), local: true })
}

/// True while the catalog comes from `FERROCAST_STORE_URL`: such a look at an unpushed catalog must
/// not move the rollback floor, or the real (older) catalog would be refused afterwards.
#[cfg(not(any(test, feature = "test-catalog")))]
fn is_debug_override(src: &Source) -> bool {
    cfg!(debug_assertions) && src.local && normalized_keys(&src.keys) == baked_keys()
}
#[cfg(any(test, feature = "test-catalog"))]
fn is_debug_override(_src: &Source) -> bool {
    false
}

/// A release build has only this: the pinned key, https. A debug build may also be pointed at a
/// local copy (`debug_source`).
#[cfg(not(any(test, feature = "test-catalog")))]
fn current_source() -> Source {
    #[cfg(debug_assertions)]
    if let Some(s) = debug_source(std::env::var("FERROCAST_STORE_URL").ok().as_deref()) {
        tracing::warn!(url = %s.url, "FERROCAST_STORE_URL: reading the Community Store catalog from a local copy (debug build)");
        return s;
    }
    Source { url: STORE_CATALOG_URL.into(), keys: baked_keys(), local: false }
}

/// In tests a source chosen with `set_source`, else a closed one (`503 catalog_not_open`): a test
/// that never chose a source must not reach the real catalog, the network and whatever the real
/// catalog holds today.
#[cfg(any(test, feature = "test-catalog"))]
fn current_source() -> Source {
    STORE_SOURCE.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| Source {
        url: STORE_CATALOG_URL.into(),
        keys: Vec::new(),
        local: false,
    })
}

/// This Ferrocast is older than the version an item asks for. A prerelease counts as its release
/// (4.0.0-beta.1 can use what 4.0.0 asks for); a version that can't be read never blocks.
fn needs_newer_app(min: Option<&str>) -> bool {
    let Some(min) = min else { return false };
    let running = crate::updates::CURRENT_VERSION;
    let running = running.split(['-', '+']).next().unwrap_or(running);
    crate::plugin_catalog::newer(min, running)
}

fn incompatible_error(title: &str, min_app_version: Option<&str>) -> EngineError {
    let msg = match min_app_version {
        Some(min) if needs_newer_app(Some(min)) => {
            format!("{title} needs Ferrocast {min} or later. This is Ferrocast {}.", crate::updates::CURRENT_VERSION)
        }
        _ => format!(
            "{title} needs a newer version of Ferrocast. This is Ferrocast {}.",
            crate::updates::CURRENT_VERSION
        ),
    };
    refused(409, "store_needs_newer_app", msg, "Update Ferrocast in Settings › Start and updates, then try again.")
}

fn refuse_if_app_too_old(item: &StoreItemRaw) -> Result<(), EngineError> {
    if !needs_newer_app(item.min_app_version.as_deref())
        && item.schema_version <= MAX_SCHEMA
        && item.abilities.iter().all(|a| supported_ability(a))
    {
        return Ok(());
    }
    Err(incompatible_error(&item.title, item.min_app_version.as_deref()))
}

pub(crate) fn pulled_reason_text(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() { "This item was removed from the Community Store.".to_string() } else { trimmed.to_string() }
}

pub(crate) fn pulled_error(reason: &str) -> EngineError {
    let detail = if reason.trim().is_empty() || reason.trim() == "This item was removed from the Community Store." {
        "This item was removed from the Community Store.".to_string()
    } else {
        format!("This item was removed from the Community Store: {}", reason.trim())
    };
    refused(410, "store_item_pulled", detail, "Pick another item from the Store or Designs.")
}

fn refused(status: u16, code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> EngineError {
    EngineError::Refused { status, code, message: message.into(), hint: hint.into(), retry_after: None }
}

// ------------------------------------------------------------------------------- catalog shapes

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreCategory {
    Theme,
    Alert,
    Widget,
    Overlay,
    Plugin,
}

impl StoreCategory {
    pub fn key(self) -> &'static str {
        match self {
            StoreCategory::Theme => "theme",
            StoreCategory::Alert => "alert",
            StoreCategory::Widget => "widget",
            StoreCategory::Overlay => "overlay",
            StoreCategory::Plugin => "plugin",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorePackageFormat {
    Ferrodesign,
    Ferroalert,
    Ferroplugin,
}

impl StorePackageFormat {
    pub fn key(self) -> &'static str {
        match self {
            StorePackageFormat::Ferrodesign => "ferrodesign",
            StorePackageFormat::Ferroalert => "ferroalert",
            StorePackageFormat::Ferroplugin => "ferroplugin",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreCreatorLinks {
    pub website: Option<String>,
    pub twitch: Option<String>,
    pub youtube: Option<String>,
    pub github: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreCreator {
    pub id: String,
    pub name: String,
    pub handle: String,
    #[serde(default)]
    pub bio: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub links: StoreCreatorLinks,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorePackage {
    pub format: StorePackageFormat,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreAsset {
    pub name: String,
    pub role: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreStats {
    pub installs: u64,
    pub rating_avg: f64,
    pub rating_count: u64,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorePreviewSpec {
    pub palette: [String; 3],
    pub style: StyleTag,
    pub motion: MotionTag,
    #[serde(default)]
    pub headline: Option<String>,
    #[serde(default)]
    pub subline: Option<String>,
    #[serde(default)]
    pub layers_hint: Option<u32>,
    #[serde(default)]
    pub scenes_hint: Option<u32>,
    #[serde(default)]
    pub has_alerts: Option<bool>,
    #[serde(default)]
    pub design: Option<Design>,
    #[serde(default)]
    pub custom_alert: Option<StoreCustomAlertPreview>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreCustomAlertPreview {
    pub html: String,
    pub css: String,
    #[serde(default)]
    pub fields: Vec<ferrocast_core::alert::CustomField>,
    #[serde(default)]
    pub field_values: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct StoreItemRaw {
    pub id: String,
    pub kind: StoreCategory,
    pub title: String,
    pub summary: String,
    pub version: String,
    pub creator_id: String,
    #[serde(default)]
    pub core: bool,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub abilities: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub license: String,
    #[serde(default)]
    pub sandboxed: bool,
    #[serde(default)]
    pub plugin_kind: Option<String>,
    /// The id the plugin's own manifest must carry (a Store plugin item names it).
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub plugin_actions: Vec<String>,
    #[serde(default)]
    pub alert_events: Vec<EventKey>,
    #[serde(default)]
    pub featured: bool,
    /// The oldest Ferrocast that can use the item (a version). Missing: any.
    #[serde(default)]
    pub min_app_version: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
    pub package: StorePackage,
    #[serde(default)]
    pub assets: Vec<StoreAsset>,
    pub stats: StoreStats,
    pub preview: StorePreviewSpec,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoreItem {
    pub id: String,
    pub kind: StoreCategory,
    pub title: String,
    pub summary: String,
    pub version: String,
    pub creator_id: String,
    pub core: bool,
    pub schema_version: u32,
    pub abilities: Vec<String>,
    pub tags: Vec<String>,
    pub license: String,
    pub sandboxed: bool,
    pub plugin_kind: Option<String>,
    pub plugin_actions: Vec<String>,
    pub alert_events: Vec<EventKey>,
    pub featured: bool,
    /// The oldest Ferrocast that can use the item; none means any.
    pub min_app_version: Option<String>,
    /// Kept on the JSON shape for API compatibility; incompatible items are hidden from catalog
    /// listings (and refused with 409 `store_needs_newer_app` on deep link or direct install).
    pub needs_newer_app: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub package: StorePackage,
    pub assets: Vec<StoreAsset>,
    pub stats: StoreStats,
    pub preview: StorePreviewSpec,
    pub installed_version: Option<String>,
    pub update_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreInstalledItem {
    pub item_id: String,
    pub kind: StoreCategory,
    pub format: StorePackageFormat,
    pub title: String,
    pub version: String,
    pub creator_id: String,
    pub creator_name: String,
    pub installed_at: i64,
    pub updated_at: i64,
    pub package_sha256: String,
    pub design_ids: Vec<String>,
    pub rule_ids: Vec<String>,
    pub plugin_id: Option<String>,
    pub can_undo: bool,
    pub undo_token: Option<String>,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub pulled_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreCatalogSource {
    Cloud,
    Cache,
    Bundled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreRefreshError {
    pub code: String,
    pub message: String,
}

impl StoreRefreshError {
    fn from_engine_error(err: &EngineError) -> Self {
        match err {
            EngineError::Refused { code, message, .. } => Self { code: (*code).to_string(), message: message.clone() },
            EngineError::Unavailable(message) => Self { code: "store_unreachable".into(), message: message.clone() },
            other => Self { code: "store_unreachable".into(), message: other.to_string() },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoreCatalogView {
    pub version: u32,
    pub generated_at: i64,
    pub fetched_at: i64,
    pub stale: bool,
    pub source: StoreCatalogSource,
    pub refresh_error: Option<StoreRefreshError>,
    pub creators: Vec<StoreCreator>,
    pub items: Vec<StoreItem>,
    pub installed: Vec<StoreInstalledItem>,
    pub last_undo: Option<StoreUndoSummary>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreInstalledView {
    pub installed: Vec<StoreInstalledItem>,
    pub last_undo: Option<StoreUndoSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoreMutationResult {
    pub action: String,
    pub installed: Option<StoreInstalledItem>,
    pub designs: Vec<Design>,
    pub undo: StoreUndoSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreUndoResult {
    pub reverted_action: String,
    pub item_id: String,
    pub item_title: String,
    pub installed: Vec<StoreInstalledItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoreLinkPreview {
    pub uri: String,
    pub action: String,
    pub item: StoreItem,
    pub creator: StoreCreator,
    pub installed: Option<StoreInstalledItem>,
    pub update_available: bool,
    pub safety_notes: Vec<String>,
    pub requires_confirmation: bool,
}

/// Custom alert bundle (`format = "ferroalert"`) validated strictly via p2e sandbox rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreAlertBundle {
    pub schema: u32,
    pub id: String,
    pub name: String,
    pub events: Vec<EventKey>,
    pub variations: Vec<Variation>,
}

// ------------------------------------------------------------------------------- validation

pub(crate) fn good_store_id(id: &str) -> bool {
    (3..=80).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
        && !id.contains("..")
}

fn check_plain_text(field: &str, s: &str, max: usize, allow_empty: bool) -> Result<(), String> {
    let trimmed = s.trim();
    if !allow_empty && trimmed.is_empty() {
        return Err(format!("{field}: can't be empty"));
    }
    if s.chars().count() > max {
        return Err(format!("{field}: at most {max} characters"));
    }
    if s.chars().any(|c| (c.is_control() && c != '\n') || c == '<' || c == '>') {
        return Err(format!("{field}: HTML or control characters aren't allowed"));
    }
    Ok(())
}

fn check_version(field: &str, v: &str) -> Result<(), String> {
    // The one grammar the update comparison reads: a version admitted here is always comparable.
    let ok = (1..=32).contains(&v.len()) && crate::plugin_catalog::readable_version(v);
    if ok { Ok(()) } else { Err(format!("{field}: bad version \"{v}\"")) }
}

fn check_sha256(field: &str, h: &str) -> Result<(), String> {
    let ok = h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok { Ok(()) } else { Err(format!("{field}: sha256 must be 64 lowercase hex characters")) }
}

fn check_creator_link(field: &str, raw: &str) -> Result<(), String> {
    if raw.len() > 240 || raw.chars().any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>') {
        return Err(format!("{field}: invalid link"));
    }
    let u = reqwest::Url::parse(raw).map_err(|_| format!("{field}: unreadable URL"))?;
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return Err(format!("{field}: links must use https without credentials"));
    }
    let Some(host) = u.host_str() else {
        return Err(format!("{field}: missing host"));
    };
    let private_v4 = |v4: std::net::Ipv4Addr| {
        let o = v4.octets();
        v4.is_loopback()
            || v4.is_private()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_broadcast()
            || (o[0] == 100 && (64..128).contains(&o[1]))
    };
    // An IPv6 literal comes back in brackets: the address is what is inside.
    let bare = host.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_ascii_lowercase();
    let private = match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => private_v4(v4),
        Ok(std::net::IpAddr::V6(v6)) => {
            let seg = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg & 0xfe00) == 0xfc00 // unique local
                || (seg & 0xffc0) == 0xfe80 // link-local
                || v6.to_ipv4_mapped().is_some_and(private_v4)
        }
        Err(_) => bare == "localhost" || bare.ends_with(".localhost") || bare.ends_with(".local"),
    };
    if private {
        return Err(format!("{field}: private or loopback hosts aren't allowed"));
    }
    Ok(())
}

fn check_creator(c: &StoreCreator) -> Result<(), String> {
    if !good_store_id(&c.id) {
        return Err(format!("creator id \"{}\": invalid format", c.id));
    }
    check_plain_text("creator.name", &c.name, 60, false)?;
    check_plain_text("creator.handle", &c.handle, 44, false)?;
    if !c.handle.starts_with('@') || c.handle[1..].contains(char::is_whitespace) {
        return Err(format!("creator.handle: \"{}\" must start with @ without spaces", c.handle));
    }
    check_plain_text("creator.bio", &c.bio, 280, true)?;
    for (k, v) in [
        ("links.website", &c.links.website),
        ("links.twitch", &c.links.twitch),
        ("links.youtube", &c.links.youtube),
        ("links.github", &c.links.github),
    ] {
        if let Some(url) = v {
            check_creator_link(k, url)?;
        }
    }
    Ok(())
}

/// Whether a file's first bytes are what its declared type says (a catalog's word is not enough
/// for a file that is served to the page).
fn asset_matches_mime(mime: &str, b: &[u8]) -> bool {
    match mime {
        "image/png" => b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/jpeg" => b.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a"),
        "image/webp" => b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP",
        "audio/mpeg" => b.starts_with(b"ID3") || (b.len() > 2 && b[0] == 0xFF && (b[1] & 0xE0) == 0xE0),
        "audio/ogg" => b.starts_with(b"OggS"),
        "audio/wav" => b.len() > 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE",
        _ => false,
    }
}

fn check_asset_mime(mime: &str) -> bool {
    matches!(mime, "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "audio/mpeg" | "audio/ogg" | "audio/wav")
}

fn max_package_size(format: StorePackageFormat) -> u64 {
    match format {
        StorePackageFormat::Ferrodesign => MAX_DESIGN_PACKAGE_BYTES as u64,
        StorePackageFormat::Ferroalert => MAX_ALERT_PACKAGE_BYTES as u64,
        StorePackageFormat::Ferroplugin => MAX_PLUGIN_PACKAGE_BYTES as u64,
    }
}

fn validate_item_raw(
    item: &StoreItemRaw,
    creators: &HashMap<String, StoreCreator>,
    src: &Source,
) -> Result<(), String> {
    if !good_store_id(&item.id) {
        return Err(format!("item id \"{}\": invalid format", item.id));
    }
    if !creators.contains_key(&item.creator_id) {
        return Err(format!("creator_id \"{}\": unknown creator", item.creator_id));
    }
    check_plain_text("title", &item.title, 60, false)?;
    check_plain_text("summary", &item.summary, 200, false)?;
    check_version("version", &item.version)?;
    check_plain_text("license", &item.license, 40, false)?;
    if item.tags.len() > 8 {
        return Err("tags: at most 8 tags".into());
    }
    for tag in &item.tags {
        let ok = (1..=24).contains(&tag.len())
            && tag.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !ok {
            return Err(format!("tags: bad tag \"{tag}\""));
        }
    }
    // Format vs kind pairing.
    match (item.kind, item.package.format) {
        (StoreCategory::Theme | StoreCategory::Widget | StoreCategory::Overlay, StorePackageFormat::Ferrodesign)
        | (StoreCategory::Alert, StorePackageFormat::Ferrodesign | StorePackageFormat::Ferroalert)
        | (StoreCategory::Plugin, StorePackageFormat::Ferroplugin) => {}
        _ => return Err(format!("kind {:?} cannot use package format {:?}", item.kind, item.package.format)),
    }
    if let Some(v) = item.min_app_version.as_deref()
        && crate::plugin_catalog::parse_version(v).is_none()
    {
        return Err(format!("min_app_version \"{v}\": not a version"));
    }
    if item.kind == StoreCategory::Plugin {
        let pk = item.plugin_kind.as_deref().unwrap_or("");
        if !matches!(pk, "effect" | "logic" | "panel") {
            return Err(format!("plugin_kind \"{pk}\": must be effect, logic or panel"));
        }
        match item.plugin_id.as_deref() {
            Some(id) if crate::plugins::good_id(id) => {}
            _ => return Err("plugin_id: the plugin's own id (like dev.you.name) is required".into()),
        }
        if pk == "effect" && !item.plugin_actions.is_empty() {
            return Err("plugin_actions: effect shaders cannot request actions".into());
        }
        if let Some(bad) = item.plugin_actions.iter().find(|a| !PLUGIN_ACTIONS.contains(&a.as_str())) {
            return Err(format!("plugin_actions: \"{bad}\" isn't allowed"));
        }
    }
    // Package verification fields.
    if file_url(&item.package.url, src).is_none() {
        return Err(format!("package.url \"{}\": disallowed URL or path", item.package.url));
    }
    check_sha256("package.sha256", &item.package.sha256)?;
    let max_pkg = max_package_size(item.package.format);
    if !(1..=max_pkg).contains(&item.package.size) {
        return Err(format!("package.size {}: must be 1..={max_pkg}", item.package.size));
    }
    if item.assets.len() > 16 {
        return Err("assets: at most 16 companion assets".into());
    }
    let mut asset_names = HashSet::new();
    for a in &item.assets {
        check_plain_text("asset.name", &a.name, 64, false)?;
        if a.name.contains(['/', '\\']) || a.name == "." || a.name == ".." || !asset_names.insert(a.name.clone()) {
            return Err(format!("asset.name \"{}\": invalid or duplicate", a.name));
        }
        if !matches!(a.role.as_str(), "preview" | "media") {
            return Err(format!("asset.role \"{}\": invalid", a.role));
        }
        if file_url(&a.url, src).is_none() {
            return Err(format!("asset.url \"{}\": disallowed URL or path", a.url));
        }
        check_sha256("asset.sha256", &a.sha256)?;
        if !(1..=MAX_ASSET_BYTES as u64).contains(&a.size) {
            return Err(format!("asset.size {}: must be 1..={MAX_ASSET_BYTES}", a.size));
        }
        if !check_asset_mime(&a.mime) {
            return Err(format!("asset.mime \"{}\": unsupported", a.mime));
        }
    }
    // Read-only catalog stats.
    if !item.stats.rating_avg.is_finite() || !(0.0..=5.0).contains(&item.stats.rating_avg) {
        return Err("stats.rating_avg: must be 0.0..=5.0".into());
    }
    // Preview validation.
    for col in &item.preview.palette {
        if !is_color(col) {
            return Err(format!("preview.palette: \"{col}\" isn't a valid colour"));
        }
    }
    if let Some(h) = &item.preview.headline {
        check_plain_text("preview.headline", h, 80, true)?;
    }
    if let Some(s) = &item.preview.subline {
        check_plain_text("preview.subline", s, 120, true)?;
    }
    if item.schema_version == 0 || item.schema_version > MAX_SCHEMA {
        return Err(format!("schema_version {}: not supported", item.schema_version));
    }
    if item.abilities.len() > MAX_ABILITIES {
        return Err(format!("abilities: at most {MAX_ABILITIES} allowed"));
    }
    for ability in &item.abilities {
        if !valid_ability_slug(ability) {
            return Err(format!("abilities: invalid slug \"{ability}\""));
        }
        if !supported_ability(ability) {
            return Err(format!("abilities: \"{ability}\" isn't supported"));
        }
    }
    if item.core {
        if item.creator_id != "ferrocast" {
            return Err(format!("core item must use creator_id \"ferrocast\", got \"{}\"", item.creator_id));
        }
        if !item.id.starts_with("builtin.") {
            return Err(format!("core item id \"{}\" must start with builtin.", item.id));
        }
        if item.kind == StoreCategory::Plugin {
            return Err("core item cannot be a plugin".into());
        }
        if item.preview.design.is_none() {
            return Err("core item must carry preview.design".into());
        }
    } else if item.id.starts_with("builtin.") {
        return Err(format!("item id \"{}\": builtin.* is reserved for core items", item.id));
    }
    if let Some(d) = &item.preview.design {
        if item.core {
            if !d.built_in {
                return Err("preview.design: core item design must set built_in".into());
            }
            if d.id != item.id {
                return Err(format!("preview.design.id \"{}\" must match item id \"{}\"", d.id, item.id));
            }
            let kind_matches = matches!(
                (item.kind, d.kind()),
                (StoreCategory::Theme, DesignKind::Theme)
                    | (StoreCategory::Alert, DesignKind::Alert)
                    | (StoreCategory::Widget, DesignKind::Widget)
                    | (StoreCategory::Overlay, DesignKind::Scene)
            );
            if !kind_matches {
                return Err("preview.design: kind doesn't match item kind".into());
            }
        } else if d.built_in || d.branded {
            return Err("preview.design: cannot set built_in or branded".into());
        }
        d.validate().map_err(|e| format!("preview.design: {e}"))?;
    }
    if let Some(ca) = &item.preview.custom_alert {
        check_custom_alert_preview(&item.id, ca).map_err(|e| format!("preview.custom_alert: {e}"))?;
    }
    Ok(())
}

fn check_custom_alert_preview(id: &str, ca: &StoreCustomAlertPreview) -> Result<(), String> {
    let mut v = Variation::new(id, "{name}");
    v.name = id.into();
    v.custom_enabled = true;
    v.html = ca.html.clone();
    v.css = ca.css.clone();
    v.fields = ca.fields.clone();
    v.field_values = ca.field_values.clone();
    validate_variation(&v).map_err(|e| e.to_string())
}

/// Parses and validates a signed catalog JSON buffer. Root schema corruption returns `Err`, while
/// individual bad entries are dropped cleanly with warnings so valid entries stay usable.
fn parse_and_validate_catalog(bytes: &[u8], src: &Source) -> Result<VerifiedCatalog, EngineError> {
    #[derive(Deserialize)]
    struct RawCatalog {
        version: u32,
        generated_at: i64,
        #[serde(default)]
        revoked_key_hashes: Vec<String>,
        #[serde(default)]
        pulled: Vec<serde_json::Value>,
        creators: Vec<serde_json::Value>,
        items: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct ItemCompatHeader {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default = "default_schema_version")]
        schema_version: u32,
        #[serde(default)]
        min_app_version: Option<String>,
        #[serde(default)]
        abilities: Vec<String>,
    }
    let raw: RawCatalog = serde_json::from_slice(bytes).map_err(|e| {
        refused(
            422,
            "store_catalog_invalid",
            format!("The Community Store catalog isn't readable: {e}"),
            "Installed items still work cleanly.",
        )
    })?;
    if raw.version != 1 {
        return Err(refused(
            422,
            "store_catalog_invalid",
            format!("The Community Store catalog format ({}) isn't supported by this Ferrocast.", raw.version),
            "Update Ferrocast to browse newer catalogs; installed items still work.",
        ));
    }
    if raw.creators.len() > MAX_CREATORS || raw.items.len() > MAX_ITEMS || raw.pulled.len() > MAX_ITEMS {
        return Err(refused(
            413,
            "store_catalog_too_large",
            "The Community Store catalog has more entries than allowed.",
            "Try again later; installed items still work.",
        ));
    }
    let mut warnings = Vec::new();
    let mut revoked_key_hashes = Vec::new();
    for h in raw.revoked_key_hashes.into_iter().take(64) {
        let lower = h.to_ascii_lowercase();
        if check_sha256("revoked_key_hashes", &lower).is_ok() {
            if !revoked_key_hashes.contains(&lower) {
                revoked_key_hashes.push(lower);
            }
        } else {
            warnings.push(format!("Skipped invalid revoked_key_hashes entry '{h}'."));
        }
    }
    let mut pulled = Vec::new();
    let mut pulled_ids = HashSet::new();
    for val in raw.pulled {
        match serde_json::from_value::<PulledItem>(val) {
            Ok(p) => {
                if !good_store_id(&p.id) {
                    warnings.push(format!("Skipped invalid pulled entry '{}'.", p.id));
                    continue;
                }
                if p.id == DEFAULT_ALERT {
                    warnings.push("Ignored attempt to pull default alert design.".into());
                    continue;
                }
                if let Err(why) = check_plain_text("pulled.reason", &p.reason, 200, true) {
                    warnings.push(format!("Skipped invalid pulled entry '{}': {why}", p.id));
                    continue;
                }
                if pulled_ids.insert(p.id.clone()) {
                    pulled.push(p);
                }
            }
            Err(why) => warnings.push(format!("Skipped unreadable pulled entry: {why}")),
        }
    }
    let mut creators_map: HashMap<String, StoreCreator> = HashMap::new();
    let mut creators = Vec::new();
    for val in raw.creators {
        match serde_json::from_value::<StoreCreator>(val) {
            Ok(c) => match check_creator(&c) {
                Ok(()) if !creators_map.contains_key(&c.id) => {
                    creators_map.insert(c.id.clone(), c.clone());
                    creators.push(c);
                }
                Ok(()) => warnings.push(format!("Skipped duplicate creator '{}'.", c.id)),
                Err(why) => warnings.push(format!("Skipped invalid creator '{}': {why}", c.id)),
            },
            Err(why) => warnings.push(format!("Skipped unreadable creator entry: {why}")),
        }
    }
    let mut seen_ids = HashSet::new();
    let mut items = Vec::new();
    let mut incompatible = HashMap::new();
    for val in raw.items {
        let label = val.get("id").and_then(|v| v.as_str()).unwrap_or("unknown").to_string();
        let hdr: ItemCompatHeader = match serde_json::from_value(val.clone()) {
            Ok(h) => h,
            Err(why) => {
                warnings.push(format!("Skipped unreadable item '{label}': {why}"));
                continue;
            }
        };
        if !good_store_id(&hdr.id) {
            warnings.push(format!("Skipped unsafe item '{}': invalid id format", hdr.id));
            continue;
        }
        if !seen_ids.insert(hdr.id.clone()) {
            warnings.push(format!("Skipped duplicate item '{}'.", hdr.id));
            continue;
        }
        if pulled_ids.contains(&hdr.id) {
            warnings.push(format!("Skipped pulled item '{}'.", hdr.id));
            continue;
        }
        if let Some(v) = hdr.min_app_version.as_deref()
            && crate::plugin_catalog::parse_version(v).is_none()
        {
            warnings.push(format!("Skipped unsafe item '{}': min_app_version \"{v}\": not a version", hdr.id));
            continue;
        }
        if hdr.schema_version == 0 {
            warnings.push(format!("Skipped unsafe item '{}': schema_version 0: not supported", hdr.id));
            continue;
        }
        if hdr.abilities.len() > MAX_ABILITIES || hdr.abilities.iter().any(|a| !valid_ability_slug(a)) {
            warnings.push(format!("Skipped unsafe item '{}': invalid abilities", hdr.id));
            continue;
        }
        // Check compatibility BEFORE deserializing `preview.design` so newer-version enum variants
        // or fields in `preview.design` never fail catalog parsing and are hidden cleanly instead.
        let needs_app = needs_newer_app(hdr.min_app_version.as_deref());
        let needs_schema = hdr.schema_version > MAX_SCHEMA;
        let needs_ability = hdr.abilities.iter().any(|a| !supported_ability(a));
        if needs_app || needs_schema || needs_ability {
            let title =
                if check_plain_text("title", &hdr.title, 60, false).is_ok() { hdr.title } else { hdr.id.clone() };
            incompatible.insert(hdr.id, IncompatibleItem { title, min_app_version: hdr.min_app_version });
            continue;
        }
        match serde_json::from_value::<StoreItemRaw>(val) {
            Ok(item) => match validate_item_raw(&item, &creators_map, src) {
                Ok(()) => items.push(item),
                Err(why) => warnings.push(format!("Skipped unsafe item '{}': {why}", item.id)),
            },
            Err(why) => warnings.push(format!("Skipped unreadable item '{label}': {why}")),
        }
    }
    Ok(VerifiedCatalog {
        generated_at: raw.generated_at,
        revoked_key_hashes,
        pulled,
        creators,
        items,
        incompatible,
        warnings,
    })
}

// ------------------------------------------------------------------------------- deep link parsing

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedStoreLink {
    pub uri: String,
    pub action: String,
    pub item_id: String,
    pub version: Option<String>,
}

/// Strictly parses a `ferrocast://` Store link (`install` or `view`). Never triggers an install.
pub fn parse_ferrocast_link(raw: &str) -> Result<ParsedStoreLink, EngineError> {
    if raw.len() > 512 || raw.chars().any(char::is_control) || raw != raw.trim() || raw.contains('\\') {
        return Err(EngineError::Invalid("uri: malformed Ferrocast link.".into()));
    }
    let u = reqwest::Url::parse(raw).map_err(|_| EngineError::Invalid("uri: unreadable Ferrocast link.".into()))?;
    if u.scheme() != "ferrocast" || !u.username().is_empty() || u.password().is_some() {
        return Err(EngineError::Invalid("uri: link must start with ferrocast://.".into()));
    }
    if u.port().is_some() || u.fragment().is_some() {
        return Err(EngineError::Invalid("uri: no port or fragment in a Ferrocast link.".into()));
    }
    let host = u.host_str().unwrap_or("");
    let segs: Vec<&str> = u.path().trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let (action, id) = match (host, segs.as_slice()) {
        ("store", ["install", id]) | ("install", [id]) => ("install", *id),
        ("store", ["item", id]) => ("view", *id),
        _ => {
            return Err(EngineError::Invalid(
                "uri: expected ferrocast://store/install/<id> or ferrocast://store/item/<id>.".into(),
            ));
        }
    };
    if !good_store_id(id) || u.path().contains('%') {
        return Err(EngineError::Invalid("uri: that item id isn't valid.".into()));
    }
    let mut version = None;
    for (k, v) in u.query_pairs() {
        if k == "v" {
            check_version("uri.v", &v).map_err(EngineError::Invalid)?;
            version = Some(v.into_owned());
        } else {
            return Err(EngineError::Invalid(format!("uri: unexpected parameter \"{k}\".")));
        }
    }
    Ok(ParsedStoreLink { uri: raw.to_string(), action: action.to_string(), item_id: id.to_string(), version })
}

// ------------------------------------------------------------------------------- helper conversions

fn parse_category(s: &str) -> StoreCategory {
    match s {
        "theme" => StoreCategory::Theme,
        "alert" => StoreCategory::Alert,
        "widget" => StoreCategory::Widget,
        "overlay" => StoreCategory::Overlay,
        "plugin" => StoreCategory::Plugin,
        _ => StoreCategory::Theme,
    }
}

fn parse_format(s: &str) -> StorePackageFormat {
    match s {
        "ferroalert" => StorePackageFormat::Ferroalert,
        "ferroplugin" => StorePackageFormat::Ferroplugin,
        _ => StorePackageFormat::Ferrodesign,
    }
}

fn event_key_str(k: EventKey) -> &'static str {
    match k {
        EventKey::Follow => "follow",
        EventKey::Sub => "subscription",
        EventKey::Resub => "subscription",
        EventKey::Gift => "gift_batch",
        EventKey::Member => "subscription",
        EventKey::Bits | EventKey::Kicks | EventKey::Jewels => "platform_gift",
        EventKey::Tip => "tip",
        EventKey::Superchat => "paid_message",
        EventKey::Raid => "raid",
        EventKey::Redeem => "reward_redemption",
    }
}

fn check_alert_bundle(bytes: &[u8]) -> Result<StoreAlertBundle, EngineError> {
    let mut bundle: StoreAlertBundle = serde_json::from_slice(bytes).map_err(|e| {
        refused(422, "store_unsafe_package", format!("The alert package isn't readable JSON: {e}"), "Try another item.")
    })?;
    if bundle.schema != 1 {
        return Err(refused(
            422,
            "store_unsafe_package",
            format!("Alert bundle schema {} isn't supported.", bundle.schema),
            "Update Ferrocast first.",
        ));
    }
    if !good_store_id(&bundle.id) || check_plain_text("name", &bundle.name, 60, false).is_err() {
        return Err(refused(
            422,
            "store_unsafe_package",
            "The alert bundle metadata isn't valid.",
            "Report this item to the catalog maintainers.",
        ));
    }
    if bundle.events.is_empty()
        || bundle.variations.is_empty()
        || bundle.variations.len() > ferrocast_core::alert::MAX_VARIATIONS
    {
        return Err(refused(
            422,
            "store_unsafe_package",
            "The alert bundle needs 1 to 20 variations and at least one event.",
            "Report this item to the catalog maintainers.",
        ));
    }
    for ev in &bundle.events {
        let name = event_key_str(*ev);
        if !ALERT_KINDS.contains(&name) {
            return Err(refused(422, "store_unsafe_package", "Unsupported alert event.", "Try another item."));
        }
    }
    for v in &mut bundle.variations {
        canonicalize_variation(v).map_err(|e| {
            refused(
                422,
                "store_unsafe_package",
                format!("Unsafe custom alert blocked by sandbox: {e}"),
                "Store alerts may only use safe HTML, CSS and known tokens.",
            )
        })?;
    }
    Ok(bundle)
}

fn verified_error_map(e: EngineError, default_code: &'static str) -> EngineError {
    match e {
        EngineError::Refused { status: 413, message, hint, .. } => refused(413, default_code, message, hint),
        EngineError::Refused { status: 502, code: "catalog_unreachable", message, hint, .. } => {
            refused(502, "store_unreachable", message, hint)
        }
        other => other,
    }
}

fn snapshot_plugin_zip(dir: &Path, id: &str) -> Result<Option<String>, EngineError> {
    let plugin_dir = dir.join(id);
    if !plugin_dir.is_dir() {
        return Ok(None);
    }
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut buf);
        let entries = std::fs::read_dir(&plugin_dir).map_err(|e| EngineError::Internal(e.to_string()))?;
        for entry in entries {
            let entry = entry.map_err(|e| EngineError::Internal(e.to_string()))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
            let mut file_bytes = Vec::new();
            std::fs::File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut file_bytes))
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            zw.start_file(name, zip::write::SimpleFileOptions::default())
                .map_err(|e| EngineError::Internal(e.to_string()))?;
            zw.write_all(&file_bytes).map_err(|e| EngineError::Internal(e.to_string()))?;
        }
        zw.finish().map_err(|e| EngineError::Internal(e.to_string()))?;
    }
    Ok(Some(base64::engine::general_purpose::STANDARD.encode(buf.into_inner())))
}

fn item_view(r: &StoreItemRaw, installed_version: Option<&str>) -> StoreItem {
    let installed_version = installed_version.map(str::to_string);
    let update_available = installed_version.as_deref().is_some_and(|v| newer(&r.version, v));
    StoreItem {
        id: r.id.clone(),
        kind: r.kind,
        title: r.title.clone(),
        summary: r.summary.clone(),
        version: r.version.clone(),
        creator_id: r.creator_id.clone(),
        core: r.core,
        schema_version: r.schema_version,
        abilities: r.abilities.clone(),
        tags: r.tags.clone(),
        license: r.license.clone(),
        sandboxed: r.sandboxed,
        plugin_kind: r.plugin_kind.clone(),
        plugin_actions: r.plugin_actions.clone(),
        alert_events: r.alert_events.clone(),
        featured: r.featured,
        min_app_version: r.min_app_version.clone(),
        needs_newer_app: needs_newer_app(r.min_app_version.as_deref()),
        created_at: r.created_at,
        updated_at: r.updated_at,
        package: r.package.clone(),
        assets: r.assets.clone(),
        stats: r.stats.clone(),
        preview: r.preview.clone(),
        installed_version,
        update_available,
    }
}

fn visible_last_undo(last_undo: Option<StoreUndoSummary>, pulled: &[PulledItem]) -> Option<StoreUndoSummary> {
    last_undo.filter(|u| u.action == "install" || !pulled.iter().any(|p| p.id == u.item_id))
}

fn installed_view(
    rec: &StoreInstallRecord,
    raw_items: Option<&[StoreItemRaw]>,
    pulled: &[PulledItem],
    undo: Option<&StoreUndoSummary>,
) -> StoreInstalledItem {
    let pulled_reason = pulled.iter().find(|p| p.id == rec.item_id).map(|p| pulled_reason_text(&p.reason));
    let catalog_item = if pulled_reason.is_some() {
        None
    } else {
        raw_items.and_then(|items| items.iter().find(|i| i.id == rec.item_id))
    };
    let latest_version = catalog_item.map(|i| i.version.clone());
    let update_available = latest_version.as_deref().is_some_and(|v| newer(v, &rec.version));
    let undo_token = undo.filter(|u| u.item_id == rec.item_id).map(|u| u.token.clone());
    StoreInstalledItem {
        item_id: rec.item_id.clone(),
        kind: parse_category(&rec.kind),
        format: parse_format(&rec.format),
        title: rec.title.clone(),
        version: rec.version.clone(),
        creator_id: rec.creator_id.clone(),
        creator_name: rec.creator_name.clone(),
        installed_at: rec.installed_at,
        updated_at: rec.updated_at,
        package_sha256: rec.package_sha256.clone(),
        design_ids: rec.design_ids.clone(),
        rule_ids: rec.rule_ids.clone(),
        plugin_id: rec.plugin_id.clone(),
        can_undo: undo_token.is_some(),
        undo_token,
        latest_version,
        update_available,
        pulled_reason,
    }
}

/// What putting a pack's variations into a rule does.
struct Merged {
    variations: Vec<Variation>,
    /// Taken out: the pack's own earlier variations (an update) and the user's default if the
    /// pack brings one.
    removed: Vec<Variation>,
    /// The user's own default look that was taken out (not one of the pack's).
    displaced: Option<Variation>,
    /// The ids the pack's variations have in the rule.
    added: Vec<String>,
    /// A look put back because the update left the rule without a default.
    restored: Option<Variation>,
}

fn merge_pack(
    existing: &[Variation],
    item_id: &str,
    incoming: &[Variation],
    kind: &str,
    kept: Option<&Variation>,
) -> Merged {
    let prefix = format!("store:{item_id}:");
    let mut removed: Vec<Variation> = existing.iter().filter(|v| v.id.starts_with(&prefix)).cloned().collect();
    let mut out: Vec<Variation> = existing.iter().filter(|v| !v.id.starts_with(&prefix)).cloned().collect();
    // If the incoming pack supplies a default variation (condition: None), it takes the rule's
    // default place: the one there goes (and is kept, so removing the pack gives it back).
    let mut displaced = None;
    if incoming.iter().any(|v| v.condition.is_none()) {
        displaced = out.iter().find(|v| v.condition.is_none()).cloned();
        out.retain(|v| v.condition.is_some());
        removed.extend(displaced.clone());
    }
    let mut added = Vec::new();
    for v in incoming {
        let mut tagged = v.clone();
        tagged.id = format!("{prefix}{}", v.id);
        added.push(tagged.id.clone());
        out.push(tagged);
    }
    // An update whose new version has no default, after the old one had: the rule would be left
    // without one, so the look the pack displaced (else the built-in one) goes back.
    let had_default = removed.iter().any(|v| v.id.starts_with(&prefix) && v.condition.is_none());
    let mut restored = None;
    if had_default && !out.iter().any(|v| v.condition.is_none()) {
        let back = default_to_restore(kind, kept);
        if !out.iter().any(|v| v.id == back.id) {
            added.push(back.id.clone());
            out.insert(0, back.clone());
            restored = Some(back);
        }
    }
    Merged { variations: out, removed, displaced, added, restored }
}

/// The look a rule goes back to when a pack leaves it without a default: the one the pack took
/// the place of, else the built-in one.
fn default_to_restore(kind: &str, kept: Option<&Variation>) -> Variation {
    kept.cloned()
        .or_else(|| {
            default_rules()
                .into_iter()
                .find(|d| d.kinds.iter().any(|k| k == kind))
                .and_then(|d| d.variations.into_iter().next())
        })
        .unwrap_or_else(|| Variation::new("default", "{name}"))
}

/// A pack that no longer takes a rule it was in (an update dropped that event): its variations
/// leave, and a rule left without a default gets the look the pack displaced back.
fn leave_rule(
    variations: &[Variation],
    item_id: &str,
    rule_id: &str,
    kind: &str,
    kept: Option<&Variation>,
) -> Option<(Vec<Variation>, RuleChange)> {
    let prefix = format!("store:{item_id}:");
    let taken: Vec<Variation> = variations.iter().filter(|v| v.id.starts_with(&prefix)).cloned().collect();
    if taken.is_empty() {
        return None;
    }
    let mut out: Vec<Variation> = variations.iter().filter(|v| !v.id.starts_with(&prefix)).cloned().collect();
    let mut change = RuleChange {
        rule_id: rule_id.to_string(),
        removed: taken,
        added: Vec::new(),
        created: false,
        restored: Vec::new(),
    };
    if !out.iter().any(|v| v.condition.is_none()) {
        let back = default_to_restore(kind, kept);
        if !out.iter().any(|v| v.id == back.id) {
            change.added.push(back.id.clone());
            change.restored.push(back.clone());
            out.insert(0, back);
        }
    }
    Some((out, change))
}

/// The Store item whose default look holds the rule's default place, when it is not `item_id`'s own.
fn other_pack_default(existing: &[Variation], item_id: &str) -> Option<String> {
    let own = format!("store:{item_id}:");
    existing
        .iter()
        .find(|v| v.condition.is_none() && v.id.starts_with("store:") && !v.id.starts_with(&own))
        .and_then(|v| v.id.strip_prefix("store:")?.split(':').next().map(str::to_string))
}

/// What an install changes, as it changes it.
struct Applied {
    snap: StoreUndoSnapshot,
    displaced: Vec<DisplacedDefault>,
    designs: Vec<Design>,
    rule_ids: Vec<String>,
    plugin_id: Option<String>,
}

/// Why a downloaded plugin package isn't the one the catalog lists: its own id differs.
/// What a link's confirmation says about safety. Only what is true before anything is
/// downloaded is said as done (the catalog's signature); what happens to the package is said as
/// what will be checked when the person installs it.
fn preview_notes(format: StorePackageFormat, size: u64) -> Vec<String> {
    let mut notes = vec![
        "The catalog's signature was checked (minisign).".to_string(),
        format!("Package size {} KB. Its SHA-256 is checked when you install.", (size / 1024).max(1)),
    ];
    notes.push(match format {
        StorePackageFormat::Ferrodesign => {
            "A .ferrodesign is pure data. It is opened and checked when you install; nothing runs from it.".into()
        }
        StorePackageFormat::Ferroalert => {
            "When you install, the alert's HTML and CSS are checked against the sandbox rules (an isolated frame, no scripts). Nothing is applied if a check fails.".into()
        }
        StorePackageFormat::Ferroplugin => {
            "When you install, the plugin is opened and its kind, id and permissions are compared with the catalog's. It runs sandboxed (a WGSL shader, resource-capped WASM, or a panel with no network).".into()
        }
    });
    notes
}

fn plugin_identity_problem(expected: &str, manifest_id: &str) -> Option<String> {
    (!crate::plugins::good_id(manifest_id) || manifest_id != expected)
        .then(|| format!("The plugin's own id ({manifest_id}) isn't the one the catalog lists ({expected})."))
}

// ------------------------------------------------------------------------------- Engine API

fn valid_mem_cache(
    src: &Source,
    revoked: &[String],
    floor: CatalogFloor,
    allow_expired: bool,
) -> Option<CachedCatalog> {
    let c = STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    if c.from != source_id(src) {
        return None;
    }
    if !allow_expired && !c.at.is_some_and(|at| at.elapsed() < CACHE_TTL) {
        return None;
    }
    if !is_debug_override(src)
        && (revoked.iter().any(|h| h.eq_ignore_ascii_case(&c.signed_key_hash))
            || c.signed_at < floor.signed_at
            || c.catalog.generated_at < floor.generated_at)
    {
        return None;
    }
    Some(c)
}

#[cfg(test)]
pub(crate) fn clear_cache() {
    *STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn catalog_is_stale(source: StoreCatalogSource, fetched_at: i64, now_ms: i64) -> bool {
    source == StoreCatalogSource::Cache && fetched_at > 0 && now_ms.saturating_sub(fetched_at) > STALE_AFTER_MS
}

impl Engine {
    async fn floor_and_revoked(&self, src: &Source) -> Result<(CatalogFloor, Vec<String>), EngineError> {
        if is_debug_override(src) {
            return Ok((CatalogFloor::default(), Vec::new()));
        }
        self.db(|s| {
            Ok((
                repo::settings::get_or_default(s, FLOOR_KEY)?,
                repo::settings::get_or_default(s, REVOKED_KEYS_SETTING)?,
            ))
        })
        .await
    }

    async fn apply_catalog_builtins(&self, verified: &VerifiedCatalog) {
        let mut core_designs: Vec<Design> =
            verified.items.iter().filter(|i| i.core).filter_map(|i| i.preview.design.clone()).collect();
        if core_designs.is_empty() {
            let mut shipped = (*self.shipped_builtin_designs()).clone();
            shipped.retain(|d| d.id == DEFAULT_ALERT || !verified.pulled.iter().any(|p| p.id == d.id));
            self.apply_catalog_snapshot(shipped, verified.pulled.clone()).await;
            return;
        }
        if !core_designs.iter().any(|d| d.id == DEFAULT_ALERT)
            && let Some(default_alert) = self.shipped_builtin_designs().iter().find(|d| d.id == DEFAULT_ALERT)
        {
            core_designs.push(default_alert.clone());
        }
        self.apply_catalog_snapshot(core_designs, verified.pulled.clone()).await;
    }

    async fn load_verified_disk_cache_locked(
        &self,
        src: &Source,
        floor: CatalogFloor,
        revoked: &[String],
    ) -> Option<(VerifiedCatalog, i64, String, i64)> {
        if is_debug_override(src) || normalized_keys(&src.keys).is_empty() {
            return None;
        }
        let path = disk_cache_path(&self.store());
        let src = src.clone();
        let revoked = revoked.to_vec();
        tokio::task::spawn_blocking(move || read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked))
            .await
            .ok()
            .flatten()
    }

    async fn persist_catalog_floor_and_revocations(
        &self,
        src: &Source,
        floor: CatalogFloor,
        revoked: &[String],
        signed_at: i64,
        generated_at: i64,
        revoked_key_hashes: &[String],
    ) -> Result<(), EngineError> {
        if is_debug_override(src) {
            return Ok(());
        }
        let mut next_revoked = revoked.to_vec();
        for h in revoked_key_hashes {
            let lower = h.to_ascii_lowercase();
            if !next_revoked.iter().any(|x| x.eq_ignore_ascii_case(&lower)) {
                next_revoked.push(lower);
            }
        }
        let next_floor = CatalogFloor {
            signed_at: signed_at.max(floor.signed_at),
            generated_at: generated_at.max(floor.generated_at),
        };
        let revoked_changed = next_revoked != revoked;
        let floor_changed = next_floor != floor;
        if revoked_changed || floor_changed {
            self.db(move |s| {
                if revoked_changed {
                    repo::settings::set(s, REVOKED_KEYS_SETTING, &next_revoked)?;
                }
                if floor_changed {
                    repo::settings::set(s, FLOOR_KEY, &next_floor)?;
                }
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    /// Loads any re-verified disk-cached Store catalog's `core` built-in designs into memory at
    /// startup without blocking on the network. Invalid/missing cache falls back silently to the
    /// shipped seed (`builtin.sparky-peeks`).
    pub async fn load_cached_catalog_builtins(&self) {
        let src = current_source();
        if is_debug_override(&src) || normalized_keys(&src.keys).is_empty() {
            return;
        }
        let _in_turn = STORE_PUBLISH.lock().await;
        let Ok((floor, revoked)) = self.floor_and_revoked(&src).await else {
            return;
        };
        if let Some((verified, _, _, signed_at)) = self.load_verified_disk_cache_locked(&src, floor, &revoked).await {
            if let Err(e) = self
                .persist_catalog_floor_and_revocations(
                    &src,
                    floor,
                    &revoked,
                    signed_at,
                    verified.generated_at,
                    &verified.revoked_key_hashes,
                )
                .await
            {
                tracing::warn!(error = %e, "couldn't persist Store catalog floor/revocations from disk cache");
            }
            self.apply_catalog_builtins(&verified).await;
        }
    }

    /// Spawns a non-blocking background refresh from the signed cloud catalog when keys are
    /// configured. Failures leave the cached or shipped built-ins untouched.
    pub fn spawn_catalog_refresh(&self) {
        let src = current_source();
        if normalized_keys(&src.keys).is_empty() {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            if let Err(e) = engine.fetch_cloud_catalog(&src).await {
                tracing::debug!(error = %e, "startup Store catalog refresh failed; keeping cached or bundled designs");
            }
        });
    }

    async fn fetch_cloud_catalog(&self, src: &Source) -> Result<(VerifiedCatalog, i64), EngineError> {
        if normalized_keys(&src.keys).is_empty() {
            return Err(refused(
                503,
                "catalog_not_open",
                "The Community Store catalog isn't open yet.",
                "Installed designs and plugins keep working.",
            ));
        }
        let revoked: Vec<String> = if is_debug_override(src) {
            Vec::new()
        } else {
            self.db(|s| repo::settings::get_or_default(s, REVOKED_KEYS_SETTING)).await?
        };
        let keys = active_keys(src, &revoked);
        if keys.is_empty() {
            return Err(refused(
                502,
                "store_bad_signature",
                "All configured Community Store signing keys have been revoked.",
                "Update Ferrocast to receive the current Store catalog key.",
            ));
        }
        let url = reqwest::Url::parse(&src.url).map_err(|e| EngineError::Internal(e.to_string()))?;
        let mut sig_url = url.clone();
        sig_url.set_path(&format!("{}.sig", url.path()));
        let http = http_client(src)?;
        let list = fetch_capped(&http, url, MAX_CATALOG_BYTES)
            .await
            .map_err(|e| verified_error_map(e, "store_catalog_too_large"))?;
        let sig_bytes = fetch_capped(&http, sig_url, MAX_SIG_BYTES)
            .await
            .map_err(|e| verified_error_map(e, "store_catalog_too_large"))?;
        let sig = String::from_utf8(sig_bytes).unwrap_or_default();
        let signed = match verify_store_any(&list, &sig, &keys) {
            Ok(s) => s,
            Err(why) => {
                tracing::warn!(%why, "community store catalog failed minisign check");
                return Err(refused(
                    502,
                    "store_bad_signature",
                    "The Community Store catalog signature isn't valid, so it wasn't opened.",
                    "Installed items stay safe and working. Try refreshing later.",
                ));
            }
        };
        let verified = parse_and_validate_catalog(&list, src)?;
        self.publish_catalog_signed(src, signed.timestamp, &signed.key, verified, Some((&list, &sig))).await
    }

    async fn fetch_verified_catalog_with_fallback(
        &self,
        fresh: bool,
    ) -> Result<(VerifiedCatalog, i64, StoreCatalogSource, Option<StoreRefreshError>, Source), EngineError> {
        let src = current_source();
        if normalized_keys(&src.keys).is_empty() {
            return Err(refused(
                503,
                "catalog_not_open",
                "The Community Store catalog isn't open yet.",
                "Installed designs and plugins keep working.",
            ));
        }
        if !fresh {
            let _in_turn = STORE_PUBLISH.lock().await;
            let (floor, revoked) = self.floor_and_revoked(&src).await?;
            if let Some(c) = valid_mem_cache(&src, &revoked, floor, false) {
                self.apply_catalog_builtins(&c.catalog).await;
                return Ok((c.catalog, c.fetched_at, StoreCatalogSource::Cloud, None, src));
            }
        }
        match self.fetch_cloud_catalog(&src).await {
            Ok((verified, fetched_at)) => Ok((verified, fetched_at, StoreCatalogSource::Cloud, None, src)),
            Err(cloud_err) => {
                if fresh {
                    return Err(cloud_err);
                }
                let _in_turn = STORE_PUBLISH.lock().await;
                let (floor, revoked) = self.floor_and_revoked(&src).await?;
                if let Some(c) = valid_mem_cache(&src, &revoked, floor, false) {
                    self.apply_catalog_builtins(&c.catalog).await;
                    return Ok((c.catalog, c.fetched_at, StoreCatalogSource::Cloud, None, src));
                }
                let refresh_err = StoreRefreshError::from_engine_error(&cloud_err);
                if let Some(c) = valid_mem_cache(&src, &revoked, floor, true) {
                    self.apply_catalog_builtins(&c.catalog).await;
                    return Ok((c.catalog, c.fetched_at, StoreCatalogSource::Cache, Some(refresh_err), src));
                }
                if let Some((verified, fetched_at, signer_hash, signed_at)) =
                    self.load_verified_disk_cache_locked(&src, floor, &revoked).await
                {
                    self.persist_catalog_floor_and_revocations(
                        &src,
                        floor,
                        &revoked,
                        signed_at,
                        verified.generated_at,
                        &verified.revoked_key_hashes,
                    )
                    .await?;
                    if source_id(&current_source()) == source_id(&src) {
                        *STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedCatalog {
                            from: source_id(&src),
                            at: None,
                            fetched_at,
                            signed_at,
                            signed_key_hash: signer_hash,
                            catalog: verified.clone(),
                        });
                    }
                    self.apply_catalog_builtins(&verified).await;
                    return Ok((verified, fetched_at, StoreCatalogSource::Cache, Some(refresh_err), src));
                }
                Err(cloud_err)
            }
        }
    }

    async fn fetch_verified_catalog(&self, fresh: bool) -> Result<(VerifiedCatalog, i64, Source), EngineError> {
        let (verified, fetched_at, _, _, src) = self.fetch_verified_catalog_with_fallback(fresh).await?;
        Ok((verified, fetched_at, src))
    }

    /// Accepts a verified catalog: checks it against the floor (nothing older than what was
    /// accepted before) and key revocations, raises the floor and puts it in the cache. One at
    /// a time, so that two refreshes finishing in the other order than they started can't leave
    /// the older one's catalog in the cache, or let it pass a floor the newer one is about to
    /// raise.
    #[cfg(test)]
    async fn publish_catalog(
        &self,
        src: &Source,
        signed_at: i64,
        signed_key: &str,
        verified: VerifiedCatalog,
    ) -> Result<(VerifiedCatalog, i64), EngineError> {
        self.publish_catalog_signed(src, signed_at, signed_key, verified, None).await
    }

    async fn publish_catalog_signed(
        &self,
        src: &Source,
        signed_at: i64,
        signed_key: &str,
        verified: VerifiedCatalog,
        raw_signed: Option<(&[u8], &str)>,
    ) -> Result<(VerifiedCatalog, i64), EngineError> {
        let _in_turn = STORE_PUBLISH.lock().await;
        // Nothing older than what was accepted before: a replayed old (signed) catalog would bring
        // back an item that was taken down.
        let preview_only = is_debug_override(src);
        let (floor, revoked) = self.floor_and_revoked(src).await?;
        #[cfg(test)]
        test_pause_in_publish().await;
        let signer_hash = key_hash(signed_key);
        if !preview_only && revoked.iter().any(|h| h.eq_ignore_ascii_case(&signer_hash)) {
            return Err(refused(
                502,
                "store_bad_signature",
                "This catalog was signed with a revoked key.",
                "Update Ferrocast to get the new Store catalog signing key.",
            ));
        }
        let signed = SignedAt { timestamp: signed_at };
        if !preview_only && (signed.timestamp < floor.signed_at || verified.generated_at < floor.generated_at) {
            tracing::warn!(
                signed = signed.timestamp,
                floor = floor.signed_at,
                "community store catalog is older than the last accepted one"
            );
            return Err(refused(
                502,
                "store_catalog_rollback",
                "The Community Store catalog is older than the one Ferrocast already accepted, so it wasn't opened.",
                "This can be an old copy served by mistake or on purpose. Try again later.",
            ));
        }
        if !preview_only && !verified.revoked_key_hashes.is_empty() {
            if verified.revoked_key_hashes.iter().any(|h| h.eq_ignore_ascii_case(&signer_hash)) {
                return Err(refused(
                    422,
                    "store_catalog_invalid",
                    "The Community Store catalog attempted to revoke its own signing key.",
                    "Wait for the catalog maintainers to repair it.",
                ));
            }
            let mut next_revoked = revoked.clone();
            for h in &verified.revoked_key_hashes {
                let lower = h.to_ascii_lowercase();
                if !next_revoked.contains(&lower) {
                    next_revoked.push(lower);
                }
            }
            if active_keys(src, &next_revoked).is_empty() {
                return Err(refused(
                    422,
                    "store_catalog_invalid",
                    "The Community Store catalog attempted to revoke all configured signing keys.",
                    "Wait for the catalog maintainers to repair it.",
                ));
            }
        }
        self.persist_catalog_floor_and_revocations(
            src,
            floor,
            &revoked,
            signed.timestamp,
            verified.generated_at,
            &verified.revoked_key_hashes,
        )
        .await?;
        let fetched_at = now().0;
        // Only while the source it came from is still the current one: a fetch that began under
        // another source and finished after a switch answers its own caller but is not kept.
        if source_id(&current_source()) == source_id(src) {
            if !preview_only && let Some((raw_list, raw_sig)) = raw_signed {
                let cache_path = disk_cache_path(&self.store());
                let url = src.url.clone();
                let sig = raw_sig.to_string();
                let list = raw_list.to_vec();
                if let Err(e) = tokio::task::spawn_blocking(move || {
                    write_disk_cache_sync(&cache_path, &url, fetched_at, &sig, &list)
                })
                .await
                .map_err(std::io::Error::other)
                .and_then(|r| r)
                {
                    tracing::warn!(error = %e, "couldn't write Store catalog disk cache");
                }
            }
            *STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(CachedCatalog {
                from: source_id(src),
                at: Some(Instant::now()),
                fetched_at,
                signed_at: signed.timestamp,
                signed_key_hash: signer_hash,
                catalog: verified.clone(),
            });
            self.apply_catalog_builtins(&verified).await;
        }
        Ok((verified, fetched_at))
    }

    async fn fetch_verified_file(
        &self,
        src: &Source,
        raw_url: &str,
        expected_size: u64,
        expected_sha256: &str,
        max_bytes: usize,
        label: &str,
    ) -> Result<Vec<u8>, EngineError> {
        let u = file_url(raw_url, src).ok_or_else(|| {
            refused(422, "store_catalog_invalid", format!("Disallowed address for {label}."), "Report this item.")
        })?;
        let http = http_client(src)?;
        let cap = (expected_size as usize).min(max_bytes);
        let bytes = fetch_capped(&http, u, cap).await.map_err(|e| verified_error_map(e, "store_catalog_too_large"))?;
        let digest = hex_bytes(&sha2::Sha256::digest(&bytes));
        if bytes.len() as u64 != expected_size || !digest.eq_ignore_ascii_case(expected_sha256) {
            return Err(refused(
                502,
                "store_asset_tampered",
                format!("{label} failed the SHA-256 fingerprint check, so nothing was installed."),
                "The catalog file or asset changed after signing. Try again later.",
            ));
        }
        Ok(bytes)
    }

    /// `GET /api/v1/store/catalog?fresh=...`
    pub async fn store_catalog(&self, fresh: bool) -> Result<StoreCatalogView, EngineError> {
        match self.fetch_verified_catalog_with_fallback(fresh).await {
            Ok((verified, fetched_at, source, refresh_error, _)) => {
                self.build_catalog_view(verified, fetched_at, source, refresh_error).await
            }
            Err(err) if !fresh && !matches!(err, EngineError::Refused { code: "catalog_not_open", .. }) => {
                let recs = self.db(repo::store_catalog::list_installs).await?;
                let pulled = self.pulled_items();
                let last_undo = visible_last_undo(self.db(repo::store_catalog::latest_undo).await?, &pulled);
                let installed = recs.iter().map(|r| installed_view(r, None, &pulled, last_undo.as_ref())).collect();
                Ok(StoreCatalogView {
                    version: 1,
                    generated_at: 0,
                    fetched_at: 0,
                    stale: false,
                    source: StoreCatalogSource::Bundled,
                    refresh_error: Some(StoreRefreshError::from_engine_error(&err)),
                    creators: Vec::new(),
                    items: Vec::new(),
                    installed,
                    last_undo,
                    warnings: Vec::new(),
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn build_catalog_view(
        &self,
        verified: VerifiedCatalog,
        fetched_at: i64,
        source: StoreCatalogSource,
        refresh_error: Option<StoreRefreshError>,
    ) -> Result<StoreCatalogView, EngineError> {
        let recs = self.db(repo::store_catalog::list_installs).await?;
        let last_undo = visible_last_undo(self.db(repo::store_catalog::latest_undo).await?, &verified.pulled);
        let mut by_id: HashMap<String, StoreInstallRecord> = HashMap::new();
        for r in &recs {
            by_id.insert(r.item_id.clone(), r.clone());
        }
        let items: Vec<StoreItem> =
            verified.items.iter().map(|r| item_view(r, by_id.get(&r.id).map(|i| i.version.as_str()))).collect();
        let installed = recs
            .iter()
            .map(|r| installed_view(r, Some(&verified.items), &verified.pulled, last_undo.as_ref()))
            .collect();
        // Only an offline/cached snapshot that hasn't been synced in >7 days is stale; an
        // unchanged live catalog freshly fetched from the Store is current.
        let stale = catalog_is_stale(source, fetched_at, now().0);
        Ok(StoreCatalogView {
            version: 1,
            generated_at: verified.generated_at,
            fetched_at,
            stale,
            source,
            refresh_error,
            creators: verified.creators,
            items,
            installed,
            last_undo,
            warnings: verified.warnings,
        })
    }

    /// `GET /api/v1/store/installed` — works cleanly even when catalog fetch fails or is offline.
    pub async fn store_installed(&self) -> Result<StoreInstalledView, EngineError> {
        let recs = self.db(repo::store_catalog::list_installs).await?;
        let raw_undo = self.db(repo::store_catalog::latest_undo).await?;
        let here = source_id(&current_source());
        let cached = STORE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|c| c.from == here).cloned();
        let cached_items = cached.as_ref().map(|c| c.catalog.items.as_slice());
        let engine_pulled = self.pulled_items();
        let pulled: &[PulledItem] = cached.as_ref().map_or(engine_pulled.as_slice(), |c| c.catalog.pulled.as_slice());
        let last_undo = visible_last_undo(raw_undo, pulled);
        let installed = recs.iter().map(|r| installed_view(r, cached_items, pulled, last_undo.as_ref())).collect();
        Ok(StoreInstalledView { installed, last_undo })
    }

    /// `GET /api/v1/store/assets/{item_id}/{name}` — fetches & SHA-256 verifies a companion asset.
    pub async fn store_asset(&self, item_id: &str, name: &str) -> Result<(String, Vec<u8>), EngineError> {
        let (verified, _, src) = self.fetch_verified_catalog(false).await?;
        let item = verified.items.iter().find(|i| i.id == item_id).ok_or(EngineError::NotFound("store item"))?;
        let asset = item.assets.iter().find(|a| a.name == name).ok_or(EngineError::NotFound("store asset"))?;
        let bytes = self
            .fetch_verified_file(
                &src,
                &asset.url,
                asset.size,
                &asset.sha256,
                MAX_ASSET_BYTES,
                &format!("Asset '{}'", asset.name),
            )
            .await?;
        if !asset_matches_mime(&asset.mime, &bytes) {
            return Err(refused(
                502,
                "store_asset_tampered",
                format!("Asset '{}' isn't the kind of file the catalog says it is.", asset.name),
                "Nothing was shown. Report this item.",
            ));
        }
        Ok((asset.mime.clone(), bytes))
    }

    /// `POST /api/v1/store/resolve-link` `{ uri }` — validates link and returns item preview without installing.
    pub async fn resolve_store_link(&self, uri: &str) -> Result<StoreLinkPreview, EngineError> {
        let parsed = parse_ferrocast_link(uri)?;
        let (verified, fetched_at, source, refresh_error, _) = self.fetch_verified_catalog_with_fallback(false).await?;
        if let Some(p) = verified.pulled.iter().find(|p| p.id == parsed.item_id) {
            return Err(pulled_error(&p.reason));
        }
        if let Some(inc) = verified.incompatible.get(&parsed.item_id) {
            return Err(incompatible_error(&inc.title, inc.min_app_version.as_deref()));
        }
        let cat = self.build_catalog_view(verified, fetched_at, source, refresh_error).await?;
        let item = cat.items.iter().find(|i| i.id == parsed.item_id).cloned().ok_or_else(|| {
            refused(
                404,
                "store_item_not_found",
                format!("Catalog doesn't have an item called \"{}\".", parsed.item_id),
                "Check that the link is current.",
            )
        })?;
        // A link for one version doesn't quietly offer another.
        if let Some(v) = &parsed.version
            && *v != item.version
        {
            return Err(refused(
                409,
                "store_version_mismatch",
                format!("The link is for version {v}, and the Store has {} of \"{}\".", item.version, item.title),
                "Ask for a current link, or open the item in the Store.",
            ));
        }
        let creator = cat
            .creators
            .iter()
            .find(|c| c.id == item.creator_id)
            .cloned()
            .ok_or_else(|| EngineError::Internal("verified item missing creator".into()))?;
        let installed = cat.installed.iter().find(|r| r.item_id == item.id).cloned();
        let update_available = item.update_available;
        let safety_notes = preview_notes(item.package.format, item.package.size);
        Ok(StoreLinkPreview {
            uri: parsed.uri,
            action: parsed.action,
            item,
            creator,
            installed,
            update_available,
            safety_notes,
            requires_confirmation: true,
        })
    }

    /// What a package changes, as it goes: every change is written down in `snap` the moment it
    /// is made, so a failure part way (or a failed commit) can be taken back exactly.
    async fn apply_item(
        &self,
        item: &StoreItemRaw,
        pkg_bytes: &[u8],
        existing: Option<&StoreInstallRecord>,
        action: &str,
        applied: &mut Applied,
    ) -> Result<(), EngineError> {
        match item.package.format {
            StorePackageFormat::Ferrodesign => {
                let tmp = self.store().dir().join("tmp");
                let _ = std::fs::create_dir_all(&tmp);
                let path = tmp.join(format!("store-{}.ferrodesign", ferrocast_store::new_id()));
                std::fs::write(&path, pkg_bytes).map_err(|e| EngineError::Internal(e.to_string()))?;
                // An update replaces the installed designs in place (their ids stay).
                let mut installed = Vec::new();
                if action == "update"
                    && let Some(old) = existing
                {
                    for did in &old.design_ids {
                        if let Ok(d) = self.design(did).await {
                            installed.push(d);
                        }
                    }
                }
                let res = self.import_design_file_over(&path, installed).await;
                let _ = std::fs::remove_file(&path);
                let report = res?;
                applied.snap.updated_design_ids = report.updated.clone();
                applied.snap.created_design_ids =
                    report.designs.iter().filter(|d| !report.updated.contains(&d.id)).map(|d| d.id.clone()).collect();
                // Recorded first: a refresh that fails below is taken back from this record.
                self.refresh_after_replace(&report.designs, &report.updated).await?;
                applied.designs = report.designs;
            }
            StorePackageFormat::Ferroalert => {
                let bundle = check_alert_bundle(pkg_bytes)?;
                // Plan every rule before changing one: the packs's variations go into each rule that
                // takes its events, and nothing is touched if there is no such rule.
                let (mut current_rules, from_defaults) = match self.rules() {
                    r if r.is_empty() => (default_rules(), true),
                    r => (r, false),
                };
                let mut plan: Vec<(ferrocast_core::alert::AlertRule, RuleChange)> = Vec::new();
                let mut left: Vec<String> = Vec::new();
                for kind_name in bundle.events.iter().map(|e| event_key_str(*e)) {
                    let Some(rule) = current_rules.iter_mut().find(|r| r.kinds.iter().any(|k| k == kind_name)) else {
                        continue;
                    };
                    if plan.iter().any(|(r, _)| r.id == rule.id) {
                        continue;
                    }
                    let carried = existing.and_then(|o| o.displaced.iter().find(|d| d.rule_id == rule.id));
                    // Another pack's default look is not the user's own to keep: a second pack
                    // can't take its place (removing the second would bring the first one back).
                    if bundle.variations.iter().any(|v| v.condition.is_none())
                        && let Some(other) = other_pack_default(&rule.variations, &item.id)
                    {
                        return Err(refused(
                            409,
                            "store_alert_default_taken",
                            format!("The Store item {other} already supplies this alert's default look."),
                            "Remove that item first, then install this one. Nothing was changed.",
                        ));
                    }
                    let merged = merge_pack(
                        &rule.variations,
                        &item.id,
                        &bundle.variations,
                        rule.kinds.first().map_or("follow", String::as_str),
                        carried.map(|d| &d.variation),
                    );
                    let mut next = rule.clone();
                    next.variations = merged.variations;
                    next.canonicalize().map_err(|e| EngineError::Invalid(e.to_string()))?;
                    // The user's own default, taken out by this pack's: kept with the install (the
                    // one displaced first stays across updates, which find the pack's own there).
                    if let Some(v) = merged.displaced
                        && carried.is_none()
                    {
                        applied.displaced.push(DisplacedDefault { rule_id: rule.id.clone(), variation: v });
                    }
                    if merged.restored.is_some() {
                        // The pack no longer displaces anything here: the look is the user's again.
                        applied.displaced.retain(|d| d.rule_id != rule.id);
                    }
                    plan.push((
                        next,
                        RuleChange {
                            rule_id: rule.id.clone(),
                            removed: merged.removed,
                            added: merged.added,
                            created: from_defaults,
                            restored: merged.restored.into_iter().collect(),
                        },
                    ));
                }
                // An update that no longer takes a rule the earlier version was in leaves it, and a
                // rule left without a default gets the look the pack displaced back.
                if let Some(old) = existing {
                    for rule_id in &old.rule_ids {
                        if plan.iter().any(|(r, _)| &r.id == rule_id) {
                            continue;
                        }
                        let Some(rule) = current_rules.iter().find(|r| &r.id == rule_id) else { continue };
                        let kept = old.displaced.iter().find(|d| &d.rule_id == rule_id).map(|d| &d.variation);
                        let kind = rule.kinds.first().map_or("follow", String::as_str);
                        if let Some((out, change)) = leave_rule(&rule.variations, &item.id, rule_id, kind, kept) {
                            let mut next = rule.clone();
                            next.variations = out;
                            next.canonicalize().map_err(|e| EngineError::Invalid(e.to_string()))?;
                            if !change.restored.is_empty() {
                                applied.displaced.retain(|d| &d.rule_id != rule_id);
                            }
                            plan.push((next, change));
                            left.push(rule_id.clone());
                        }
                    }
                }
                if plan.is_empty() {
                    let wanted: Vec<&str> = bundle.events.iter().map(|e| event_key_str(*e)).collect();
                    return Err(refused(
                        422,
                        "store_alert_no_target",
                        format!("You have no alert for {} for this pack to go into.", wanted.join(", ")),
                        "Add that alert in Alerts first, then install the pack. Nothing was changed.",
                    ));
                }
                for (rule, change) in plan {
                    self.save_rule(rule.clone()).await?;
                    // A rule the update left is no longer one of the install's.
                    if !left.contains(&rule.id) {
                        applied.rule_ids.push(rule.id);
                    }
                    applied.snap.rule_changes.push(change);
                }
            }
            StorePackageFormat::Ferroplugin => {
                let tmp = self.store().dir().join("tmp");
                let _ = std::fs::create_dir_all(&tmp);
                let path = tmp.join(format!("store-{}.zip", ferrocast_store::new_id()));
                std::fs::write(&path, pkg_bytes).map_err(|e| EngineError::Internal(e.to_string()))?;
                let res = async {
                    let (manifest, _) = read_plugin_zip(&path)?;
                    if item.plugin_kind.as_deref() != Some(manifest.kind.as_str()) {
                        return Err(refused(
                            502,
                            "store_asset_tampered",
                            "The downloaded plugin's kind didn't match the catalog.",
                            "Nothing was installed.",
                        ));
                    }
                    if manifest.actions.iter().any(|a| !item.plugin_actions.contains(a)) {
                        return Err(refused(
                            502,
                            "store_asset_tampered",
                            "The downloaded plugin asked for permissions that weren't listed in the catalog.",
                            "Nothing was installed.",
                        ));
                    }
                    let expected = item.plugin_id.as_deref().unwrap_or_default();
                    if let Some(why) = plugin_identity_problem(expected, &manifest.id) {
                        return Err(refused(502, "store_asset_tampered", why, "Nothing was installed."));
                    }
                    // The Store never overwrites a plugin it didn't install: the user's own copy
                    // stays as it is (and an Undo can't delete it).
                    let owned = existing.and_then(|o| o.plugin_id.as_deref()) == Some(manifest.id.as_str());
                    if !owned && self.plugins().await.iter().any(|p| p.id == manifest.id) {
                        return Err(refused(
                            409,
                            "store_plugin_exists",
                            format!("A plugin with the id {} is already installed.", manifest.id),
                            "Remove it first in Plugins if you want the Store's copy. Nothing was changed.",
                        ));
                    }
                    let info = self.install_plugin(&path).await?;
                    Ok::<String, EngineError>(info.id)
                }
                .await;
                let _ = std::fs::remove_file(&path);
                let id = res?;
                applied.snap.created_plugin_id = Some(id.clone());
                applied.plugin_id = Some(id);
            }
        }

        // On update of a design package, the old version's designs go once the new ones are in.
        if action == "update"
            && let Some(old) = existing
        {
            let item_pulled = self.pulled_reason(&item.id).is_some();
            for did in old.design_ids.iter().filter(|d| !applied.snap.updated_design_ids.contains(d)) {
                if self.delete_store_design(did, item_pulled).await? {
                    applied.snap.cleared_active_alert = Some(did.clone());
                }
            }
        }
        Ok(())
    }

    /// Puts back what a Store action changed, using only what the action itself recorded:
    /// the designs and plugin it made go, the ones it removed come back, the alert variations it
    /// added or took out are reversed in the rule as it is now (a later edit stays), the active
    /// alert is restored only if nothing was picked since, and the install row is as it was.
    /// Every step is tried and may be repeated; the first failure is reported after the rest ran.
    async fn restore_snapshot(&self, item_id: &str, snap: &StoreUndoSnapshot) -> Result<(), EngineError> {
        let mut first_error: Option<EngineError> = None;
        let mut note = |r: Result<(), EngineError>| {
            if let Err(e) = r {
                tracing::warn!(error = %e, item = item_id, "a Store restore step failed");
                first_error.get_or_insert(e);
            }
        };
        let item_pulled = self.pulled_reason(item_id).is_some();
        for did in &snap.created_design_ids {
            note(self.delete_store_design(did, item_pulled).await.map(|_| ()));
        }
        for d in &snap.prev_designs {
            if snap.updated_design_ids.contains(&d.id) {
                // Replaced in place: the earlier content goes back under the same id, so what
                // points at it never noticed (written again if an earlier try got this far).
                let (id, mut d) = (d.id.clone(), d.clone());
                let r = async {
                    let back = d.clone();
                    match self.db(move |s| repo::designs::update(s, &back)).await {
                        Err(EngineError::Store(ferrocast_store::StoreError::NotFound(_))) => {
                            d.updated_at = now().0.max(d.updated_at.saturating_add(1));
                            self.db(move |s| repo::designs::insert(s, &d)).await.map(|_| ())
                        }
                        other => other.map(|_| ()),
                    }
                }
                .await;
                note(r);
                if let Ok(now) = self.design(&id).await {
                    note(self.refresh_after_replace(std::slice::from_ref(&now), std::slice::from_ref(&id)).await);
                }
                continue;
            }
            // Already back (an earlier try got this far): nothing to do.
            if self.design(&d.id).await.is_ok() {
                continue;
            }
            let mut d = d.clone();
            d.updated_at = now().0.max(d.updated_at.saturating_add(1));
            note(self.db(move |s| repo::designs::insert(s, &d)).await.map(|_| ()));
        }
        if let Some(id) = &snap.cleared_active_alert {
            let r = async {
                if self.active_alert_design().await?.is_none() && self.design(id).await.is_ok() {
                    self.set_active_alert_design(Some(id)).await?;
                }
                Ok(())
            }
            .await;
            note(r);
        }
        note(self.reverse_rule_changes(&snap.rule_changes).await);
        // The plugin the action installed goes unless it replaced one that comes back.
        if let Some(pid) = &snap.created_plugin_id
            && snap.prev_plugin.as_ref().is_none_or(|p| &p.id != pid)
        {
            let r = match self.remove_plugin(pid).await {
                Err(EngineError::NotFound(_)) => Ok(()),
                other => other,
            };
            note(r);
        }
        if let Some(p) = &snap.prev_plugin {
            let r = async {
                let zip_bytes = base64::engine::general_purpose::STANDARD
                    .decode(&p.zip_b64)
                    .map_err(|e| EngineError::Internal(e.to_string()))?;
                let tmp = self.store().dir().join("tmp");
                let _ = std::fs::create_dir_all(&tmp);
                let path = tmp.join(format!("store-undo-{}.zip", ferrocast_store::new_id()));
                std::fs::write(&path, &zip_bytes).map_err(|e| EngineError::Internal(e.to_string()))?;
                let res = self.install_plugin(&path).await;
                let _ = std::fs::remove_file(&path);
                res?;
                if !p.on {
                    self.set_plugin_on(&p.id, false).await?;
                }
                Ok(())
            }
            .await;
            note(r);
        }
        let row = match &snap.prev_install {
            Some(prev) => {
                let prev = prev.clone();
                self.db(move |s| repo::store_catalog::upsert_install(s, &prev)).await.map(|_| ())
            }
            None => {
                let id = item_id.to_string();
                match self.db(move |s| repo::store_catalog::delete_install(s, &id)).await {
                    Err(EngineError::Store(ferrocast_store::StoreError::NotFound(_))) => Ok(()),
                    other => other,
                }
            }
        };
        note(row);
        first_error.map_or(Ok(()), Err)
    }

    /// The inverse of what a Store action did to alert rules, applied to each rule as it is now.
    async fn reverse_rule_changes(&self, changes: &[RuleChange]) -> Result<(), EngineError> {
        let mut first_error: Option<EngineError> = None;
        for c in changes {
            let Some(mut rule) = self.rules().into_iter().find(|r| r.id == c.rule_id) else {
                // The person deleted the rule since: there is nothing of ours left in it.
                continue;
            };
            let before = rule.variations.clone();
            rule.variations.retain(|v| !c.added.contains(&v.id));
            for v in &c.removed {
                if rule.variations.iter().any(|x| x.id == v.id) {
                    continue;
                }
                // A rule keeps one default: a taken-out default comes back only if none took its place.
                if v.condition.is_none() {
                    if rule.variations.iter().any(|x| x.condition.is_none()) {
                        continue;
                    }
                    rule.variations.insert(0, v.clone());
                } else {
                    rule.variations.push(v.clone());
                }
            }
            // A rule the Store made (there were none) that is back to the single look it made goes too.
            let r = if c.created
                && rule.variations.len() == 1
                && rule.variations.iter().all(|v| v.id.ends_with("-default"))
            {
                self.delete_rule(&rule.id).await
            } else if rule.variations != before {
                self.save_rule(rule).await.map(|_| ())
            } else {
                Ok(())
            };
            if let Err(e) = r {
                first_error.get_or_insert(e);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn install_verified_item(
        &self,
        item: &StoreItemRaw,
        creator: &StoreCreator,
        src: &Source,
        existing: Option<&StoreInstallRecord>,
        action: &str,
    ) -> Result<StoreMutationResult, EngineError> {
        // 0. An item for a newer Ferrocast is refused before anything is downloaded.
        refuse_if_app_too_old(item)?;
        // 1. Download & SHA-256 verify the package BEFORE mutating any state.
        let max_pkg = max_package_size(item.package.format) as usize;
        let pkg_bytes = self
            .fetch_verified_file(src, &item.package.url, item.package.size, &item.package.sha256, max_pkg, &item.title)
            .await?;
        // Preview assets aren't installed: each is fetched and fingerprint-checked when shown
        // (`store_asset`), so an install doesn't download them.

        // 2. What an update will replace, kept for one-click undo.
        let mut applied = Applied {
            snap: StoreUndoSnapshot {
                prev_install: existing.cloned(),
                created_design_ids: Vec::new(),
                updated_design_ids: Vec::new(),
                prev_designs: Vec::new(),
                cleared_active_alert: None,
                rule_changes: Vec::new(),
                created_plugin_id: None,
                prev_plugin: None,
            },
            displaced: existing.map(|o| o.displaced.clone()).unwrap_or_default(),
            designs: Vec::new(),
            rule_ids: Vec::new(),
            plugin_id: None,
        };
        if let Some(old) = existing {
            for did in &old.design_ids {
                if let Ok(d) = self.design(did).await {
                    applied.snap.prev_designs.push(d);
                }
            }
            if let Some(pid) = &old.plugin_id {
                let pinfo = self.plugins().await.into_iter().find(|p| &p.id == pid);
                let zip_b64 = snapshot_plugin_zip(&self.plugins_dir(), pid)?.unwrap_or_default();
                if let Some(p) = pinfo
                    && !zip_b64.is_empty()
                {
                    applied.snap.prev_plugin = Some(PluginSnapshot { id: p.id, zip_b64, on: p.on });
                }
            }
        }

        // 3. Apply it. A failure anywhere from here (a step, or writing the record) takes back
        // exactly what was done, so a retry starts from the state it found.
        let outcome = async {
            self.apply_item(item, &pkg_bytes, existing, action, &mut applied).await?;
            let rec = StoreInstallRecord {
                item_id: item.id.clone(),
                kind: item.kind.key().into(),
                format: item.package.format.key().into(),
                title: item.title.clone(),
                version: item.version.clone(),
                creator_id: item.creator_id.clone(),
                creator_name: creator.name.clone(),
                package_sha256: item.package.sha256.clone(),
                design_ids: applied.designs.iter().map(|d| d.id.clone()).collect(),
                rule_ids: applied.rule_ids.clone(),
                plugin_id: applied.plugin_id.clone(),
                installed_at: existing.map_or_else(|| now().0, |e| e.installed_at),
                updated_at: now().0,
                displaced: applied.displaced.clone(),
            };
            let undo_entry = StoreUndoEntry {
                token: ferrocast_store::new_id(),
                action: action.into(),
                item_id: item.id.clone(),
                item_title: item.title.clone(),
                snapshot: applied.snap.clone(),
                created_at: now().0,
            };
            // The record and the undo are one commit: no installed item without its undo.
            self.db(move |s| repo::store_catalog::commit_install(s, &rec, &undo_entry)).await
        }
        .await;
        let (saved, undo) = match outcome {
            Ok(x) => x,
            Err(e) => {
                if let Err(again) = self.restore_snapshot(&item.id, &applied.snap).await {
                    tracing::error!(error = %again, item = %item.id, "a failed Store install couldn't be fully taken back");
                    return Err(refused(
                        500,
                        "store_install_partial",
                        format!("{} couldn't be installed ({e}), and some of it couldn't be taken back.", item.title),
                        "Open Store, Installed to see what is there, then try Uninstall or Install again.",
                    ));
                }
                return Err(e);
            }
        };
        let installed = Some(installed_view(&saved, Some(std::slice::from_ref(item)), &[], Some(&undo)));
        Ok(StoreMutationResult { action: action.into(), installed, designs: applied.designs, undo })
    }

    /// `POST /api/v1/store/install` `{ id }`
    pub async fn install_store_item(&self, id: &str) -> Result<StoreMutationResult, EngineError> {
        let _one_at_a_time = STORE_WRITE.lock().await;
        if !good_store_id(id) {
            return Err(EngineError::Invalid("id: invalid store item id.".into()));
        }
        let existing = self
            .db({
                let id = id.to_string();
                move |s| repo::store_catalog::get_install(s, &id)
            })
            .await?;
        let (verified, _, src) = match self.fetch_verified_catalog(false).await {
            Ok(found) => found,
            Err(err) => {
                if let Some(reason) = self.pulled_reason(id) {
                    return Err(pulled_error(&reason));
                }
                if existing.is_some() {
                    return Err(EngineError::Conflict(
                        "This store item is already installed. Use Update if a newer version is available.".into(),
                    ));
                }
                return Err(err);
            }
        };
        if let Some(p) = verified.pulled.iter().find(|p| p.id == id) {
            return Err(pulled_error(&p.reason));
        }
        if existing.is_some() {
            return Err(EngineError::Conflict(
                "This store item is already installed. Use Update if a newer version is available.".into(),
            ));
        }
        let item = match verified.items.iter().find(|i| i.id == id) {
            Some(i) => i,
            None => {
                if let Some(inc) = verified.incompatible.get(id) {
                    return Err(incompatible_error(&inc.title, inc.min_app_version.as_deref()));
                }
                return Err(refused(
                    404,
                    "store_item_not_found",
                    format!("The catalog has no item called \"{id}\"."),
                    "Refresh the Store and try again.",
                ));
            }
        };
        if item.core {
            return Err(refused(
                409,
                "store_core_builtin",
                format!("{} is a built-in Ferrocast design and is already in Designs.", item.title),
                "Use or duplicate it from Designs; no Store install is needed.",
            ));
        }
        let creator = verified
            .creators
            .iter()
            .find(|c| c.id == item.creator_id)
            .ok_or_else(|| EngineError::Internal("verified item missing creator".into()))?;
        self.install_verified_item(item, creator, &src, None, "install").await
    }

    /// `POST /api/v1/store/update` `{ id }`
    pub async fn update_store_item(&self, id: &str) -> Result<StoreMutationResult, EngineError> {
        let _one_at_a_time = STORE_WRITE.lock().await;
        if !good_store_id(id) {
            return Err(EngineError::Invalid("id: invalid store item id.".into()));
        }
        let existing = self
            .db({
                let id = id.to_string();
                move |s| repo::store_catalog::get_install(s, &id)
            })
            .await?
            .ok_or_else(|| {
                refused(404, "store_item_not_found", "That store item isn't installed.", "Install it first.")
            })?;
        let (verified, _, src) = self.fetch_verified_catalog(false).await?;
        if let Some(p) = verified.pulled.iter().find(|p| p.id == id) {
            return Err(pulled_error(&p.reason));
        }
        let item = match verified.items.iter().find(|i| i.id == id) {
            Some(i) => i,
            None => {
                if let Some(inc) = verified.incompatible.get(id) {
                    return Err(incompatible_error(&inc.title, inc.min_app_version.as_deref()));
                }
                return Err(refused(
                    404,
                    "store_item_not_found",
                    format!("The catalog no longer lists \"{id}\"."),
                    "Check the catalog again.",
                ));
            }
        };
        if item.core {
            return Err(refused(
                409,
                "store_core_builtin",
                format!("{} is a built-in Ferrocast design and is already in Designs.", item.title),
                "Use or duplicate it from Designs; no Store update is needed.",
            ));
        }
        if !newer(&item.version, &existing.version) {
            return Err(refused(
                409,
                "store_up_to_date",
                format!("{} is already at the latest version ({}).", item.title, existing.version),
                "Nothing to update.",
            ));
        }
        let creator = verified
            .creators
            .iter()
            .find(|c| c.id == item.creator_id)
            .ok_or_else(|| EngineError::Internal("verified item missing creator".into()))?;
        self.install_verified_item(item, creator, &src, Some(&existing), "update").await
    }

    /// `POST /api/v1/store/uninstall` `{ id }` — works cleanly even without catalog access.
    /// It either removes everything and says so, or leaves things as they were and says why: each
    /// step that fails takes back the steps before it, and the install record is removed last,
    /// together with the undo entry, so a retry always finds the item still installed.
    pub async fn uninstall_store_item(&self, id: &str) -> Result<StoreMutationResult, EngineError> {
        let _one_at_a_time = STORE_WRITE.lock().await;
        let existing = self
            .db({
                let id = id.to_string();
                move |s| repo::store_catalog::get_install(s, &id)
            })
            .await?
            .ok_or_else(|| {
                refused(404, "store_item_not_found", "That store item isn't installed.", "Reload Installed items.")
            })?;
        let mut snap = StoreUndoSnapshot {
            prev_install: Some(existing.clone()),
            created_design_ids: Vec::new(),
            updated_design_ids: Vec::new(),
            prev_designs: Vec::new(),
            cleared_active_alert: None,
            rule_changes: Vec::new(),
            created_plugin_id: None,
            prev_plugin: None,
        };
        let done = self.remove_item_parts(&existing, &mut snap).await;
        let undo = match done {
            Ok(()) => {
                let entry = StoreUndoEntry {
                    token: ferrocast_store::new_id(),
                    action: "uninstall".into(),
                    item_id: existing.item_id.clone(),
                    item_title: existing.title.clone(),
                    snapshot: snap.clone(),
                    created_at: now().0,
                };
                let item_id = existing.item_id.clone();
                self.db(move |s| repo::store_catalog::commit_removal(s, &item_id, &entry)).await
            }
            Err(e) => Err(e),
        };
        match undo {
            Ok(undo) => {
                Ok(StoreMutationResult { action: "uninstall".into(), installed: None, designs: Vec::new(), undo })
            }
            Err(e) => {
                // Back to how it was, so "Uninstall" can simply be pressed again.
                if let Err(again) = self.restore_snapshot(&existing.item_id, &snap).await {
                    tracing::error!(error = %again, item = %existing.item_id, "a failed Store uninstall couldn't be fully taken back");
                    return Err(refused(
                        500,
                        "store_uninstall_partial",
                        format!("{} couldn't be removed ({e}), and some of it couldn't be put back.", existing.title),
                        "It is still listed under Installed. Try Uninstall again.",
                    ));
                }
                Err(refused(
                    500,
                    "store_uninstall_failed",
                    format!("{} couldn't be removed: {e}", existing.title),
                    "Nothing was changed. Try Uninstall again.",
                ))
            }
        }
    }

    /// Takes an installed item's parts away, writing each into `snap` as it goes.
    async fn remove_item_parts(
        &self,
        existing: &StoreInstallRecord,
        snap: &mut StoreUndoSnapshot,
    ) -> Result<(), EngineError> {
        let item_pulled = self.pulled_reason(&existing.item_id).is_some();
        for did in &existing.design_ids {
            if let Ok(d) = self.design(did).await {
                snap.prev_designs.push(d);
            }
        }
        for did in &existing.design_ids {
            if self.delete_store_design(did, item_pulled).await? {
                snap.cleared_active_alert = Some(did.clone());
            }
        }
        let prefix = format!("store:{}:", existing.item_id);
        for rule_id in &existing.rule_ids {
            let Some(mut r) = self.rules().into_iter().find(|r| &r.id == rule_id) else { continue };
            let taken: Vec<Variation> = r.variations.iter().filter(|v| v.id.starts_with(&prefix)).cloned().collect();
            if taken.is_empty() {
                continue;
            }
            r.variations.retain(|v| !v.id.starts_with(&prefix));
            let mut change = RuleChange {
                rule_id: r.id.clone(),
                removed: taken,
                added: Vec::new(),
                created: false,
                restored: Vec::new(),
            };
            if !r.variations.iter().any(|v| v.condition.is_none()) {
                // The look the pack took the place of goes back; with none kept, the built-in default.
                let back = default_to_restore(
                    r.kinds.first().map_or("follow", String::as_str),
                    existing.displaced.iter().find(|d| d.rule_id == r.id).map(|d| &d.variation),
                );
                if !r.variations.iter().any(|v| v.id == back.id) {
                    change.added.push(back.id.clone());
                    change.restored.push(back.clone());
                    r.variations.insert(0, back);
                }
            }
            self.save_rule(r).await?;
            snap.rule_changes.push(change);
        }
        if let Some(pid) = &existing.plugin_id {
            let pinfo = self.plugins().await.into_iter().find(|p| &p.id == pid);
            if let Some(zip_b64) = snapshot_plugin_zip(&self.plugins_dir(), pid)?
                && let Some(p) = pinfo
            {
                snap.prev_plugin = Some(PluginSnapshot { id: p.id, zip_b64, on: p.on });
            }
            match self.remove_plugin(pid).await {
                Ok(()) | Err(EngineError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// `POST /api/v1/store/undo` `{ token? }` — one-click undo of the latest install, update or
    /// uninstall. No token is "the latest"; a token that is empty, unknown or not the latest is
    /// refused (undoing an older one under a newer one would put back a state that no longer exists).
    pub async fn undo_store_action(&self, token: Option<&str>) -> Result<StoreUndoResult, EngineError> {
        let _one_at_a_time = STORE_WRITE.lock().await;
        if token.is_some_and(|t| t.trim().is_empty()) {
            return Err(refused(
                400,
                "store_undo_bad_token",
                "The undo token is empty.",
                "Leave the token out to undo the latest action, or send the one it gave.",
            ));
        }
        let latest = self.db(repo::store_catalog::latest_undo).await?.ok_or_else(|| {
            refused(
                404,
                "store_nothing_to_undo",
                "There is nothing to undo.",
                "Undo is kept for the last few Store actions.",
            )
        })?;
        if let Some(t) = token
            && t != latest.token
        {
            let tok = t.to_string();
            let known = self.db(move |s| repo::store_catalog::peek_undo(s, Some(&tok))).await.is_ok();
            return Err(if known {
                refused(
                    409,
                    "store_undo_out_of_order",
                    "That isn't the latest Store action, so it can't be undone first.",
                    "Undo the latest one, then this one.",
                )
            } else {
                refused(
                    404,
                    "store_undo_unknown",
                    "That undo isn't there any more.",
                    "Undo is kept for the last few Store actions.",
                )
            });
        }
        // The entry stays until everything is put back: a failed undo can be tried again.
        let tok = latest.token.clone();
        let entry = self.db(move |s| repo::store_catalog::peek_undo(s, Some(&tok))).await?;
        if entry.action != "install"
            && let Some(reason) = self.pulled_reason(&entry.item_id)
        {
            return Err(pulled_error(&reason));
        }
        // A default look the action put back is the person's: if they edited it since, undoing
        // would overwrite their edit. Refuse before anything is touched; the entry stays.
        for c in &entry.snapshot.rule_changes {
            let Some(rule) = self.rules().into_iter().find(|r| r.id == c.rule_id) else { continue };
            for back in &c.restored {
                if let Some(now) = rule.variations.iter().find(|v| v.id == back.id)
                    && now != back
                {
                    return Err(refused(
                        409,
                        "store_undo_conflict",
                        format!(
                            "You changed the alert look \"{}\" after the Store put it back, so undo would overwrite your change.",
                            now.name
                        ),
                        "Change it back, or leave it as it is. Undo stays available.",
                    ));
                }
            }
        }
        self.restore_snapshot(&entry.item_id, &entry.snapshot).await.map_err(|e| {
            refused(
                500,
                "store_undo_incomplete",
                format!("Undo couldn't put everything back: {e}"),
                "Nothing is lost: the undo is still there. Try it again.",
            )
        })?;
        let used = entry.token.clone();
        self.db(move |s| repo::store_catalog::drop_undo(s, &used)).await?;
        let after = self.store_installed().await?;
        Ok(StoreUndoResult {
            reverted_action: entry.action,
            item_id: entry.item_id,
            item_title: entry.item_title,
            installed: after.installed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use axum::response::Response;
    use axum::routing::get;
    use std::sync::{Arc, Mutex as StdMutex};

    // ------------------------------------------------------------------ debug-only local source

    #[test]
    fn a_debug_build_reads_only_a_local_copy_with_the_pinned_key() {
        let ok = debug_source(Some("http://127.0.0.1:8765/store-catalog.json")).unwrap();
        assert_eq!(ok.url, "http://127.0.0.1:8765/store-catalog.json");
        assert_eq!(ok.keys, baked_keys(), "the signature must still verify with the real key");
        assert!(ok.local);
        for bad in [
            None,
            Some(""),
            Some("not a url"),
            Some("https://127.0.0.1:8765/store-catalog.json"),
            Some("http://127.0.0.1/store-catalog.json"),
            Some("http://localhost:8765/store-catalog.json"),
            Some("http://192.168.1.5:8765/store-catalog.json"),
            Some("http://evil.example:8765/store-catalog.json"),
            Some("http://user:pw@127.0.0.1:8765/store-catalog.json"),
            Some("http://127.0.0.1:8765/other.json"),
            Some("http://127.0.0.1:8765/store-catalog.json?x=1"),
            Some("file:///tmp/store-catalog.json"),
        ] {
            assert!(debug_source(bad).is_none(), "{bad:?} must be refused");
        }
    }

    const TEST_KEY: &str = include_str!("../testdata/store_catalog/test-key.pub");
    const CATALOG_V1: &[u8] = include_bytes!("../testdata/store_catalog/catalog.json");
    const CATALOG_V1_SIG: &str = include_str!("../testdata/store_catalog/catalog.json.sig");
    const CATALOG_V2: &[u8] = include_bytes!("../testdata/store_catalog/catalog-v2.json");
    const CATALOG_V2_SIG: &str = include_str!("../testdata/store_catalog/catalog-v2.json.sig");
    const MALICIOUS_CATALOG: &[u8] = include_bytes!("../testdata/store_catalog/malicious-catalog.json");
    const MALICIOUS_SIG: &str = include_str!("../testdata/store_catalog/malicious-catalog.json.sig");
    const PKG_THEME_V1: &[u8] = include_bytes!("../testdata/store_catalog/packages/aurora-pulse-1.0.0.ferrodesign");
    const PKG_THEME_V2: &[u8] = include_bytes!("../testdata/store_catalog/packages/aurora-pulse-1.1.0.ferrodesign");
    const PKG_ALERT: &[u8] = include_bytes!("../testdata/store_catalog/packages/arcade-ticker-1.0.0.ferroalert");
    const PKG_WIDGET: &[u8] = include_bytes!("../testdata/store_catalog/packages/foundry-goal-1.0.0.ferrodesign");
    const PKG_OVERLAY: &[u8] =
        include_bytes!("../testdata/store_catalog/packages/intermission-slate-1.0.0.ferrodesign");
    const PKG_PLUGIN: &[u8] = include_bytes!("../testdata/store_catalog/packages/soft-dimmer-1.0.0.zip");
    const ASSET_AURORA_PNG: &[u8] = include_bytes!("../testdata/store_catalog/assets/aurora-preview.png");
    const ASSET_ARCADE_PNG: &[u8] = include_bytes!("../testdata/store_catalog/assets/arcade-preview.png");

    static TEST_GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Clone)]
    struct MockFixtureState {
        catalog: Vec<u8>,
        sig: String,
        files: HashMap<String, Vec<u8>>,
        fail_catalog: Option<StatusCode>,
    }

    impl Default for MockFixtureState {
        fn default() -> Self {
            let mut files = HashMap::new();
            files.insert("packages/aurora-pulse-1.0.0.ferrodesign".into(), PKG_THEME_V1.to_vec());
            files.insert("packages/aurora-pulse-1.1.0.ferrodesign".into(), PKG_THEME_V2.to_vec());
            files.insert("packages/arcade-ticker-1.0.0.ferroalert".into(), PKG_ALERT.to_vec());
            files.insert("packages/foundry-goal-1.0.0.ferrodesign".into(), PKG_WIDGET.to_vec());
            files.insert("packages/intermission-slate-1.0.0.ferrodesign".into(), PKG_OVERLAY.to_vec());
            files.insert("packages/soft-dimmer-1.0.0.zip".into(), PKG_PLUGIN.to_vec());
            files.insert("assets/aurora-preview.png".into(), ASSET_AURORA_PNG.to_vec());
            files.insert("assets/arcade-preview.png".into(), ASSET_ARCADE_PNG.to_vec());
            Self { catalog: CATALOG_V1.to_vec(), sig: CATALOG_V1_SIG.into(), files, fail_catalog: None }
        }
    }

    async fn spawn_fixture_server(state: Arc<StdMutex<MockFixtureState>>) -> u16 {
        let s1 = state.clone();
        let s2 = state.clone();
        let s3 = state.clone();
        let app = Router::new()
            .route(
                "/catalog.json",
                get(move || async move {
                    let st = s1.lock().unwrap().clone();
                    if let Some(code) = st.fail_catalog {
                        Response::builder().status(code).body(Body::empty()).unwrap()
                    } else {
                        Response::new(Body::from(st.catalog))
                    }
                }),
            )
            .route(
                "/catalog.json.sig",
                get(move || async move {
                    let st = s2.lock().unwrap().clone();
                    if let Some(code) = st.fail_catalog {
                        Response::builder().status(code).body(Body::empty()).unwrap()
                    } else {
                        Response::new(Body::from(st.sig))
                    }
                }),
            )
            .route(
                "/{*path}",
                get(move |axum::extract::Path(path): axum::extract::Path<String>| async move {
                    let st = s3.lock().unwrap().clone();
                    match st.files.get(&path) {
                        Some(b) => Response::new(Body::from(b.clone())),
                        None => Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await });
        port
    }

    #[tokio::test]
    async fn signature_failure_and_oversized_and_bad_schema_are_refused() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;

        assert_ne!(STORE_CATALOG_KEY.trim(), TEST_KEY.trim());
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });

        // 1. Valid signature succeeds.
        let cat = engine.store_catalog(true).await.unwrap();
        assert_eq!(cat.items.len(), 5);
        assert_eq!(cat.creators.len(), 2);

        // 2. Tampered catalog byte -> signature failure (502 store_bad_signature).
        state.lock().unwrap().catalog[25] ^= 1;
        let bad_sig = engine.store_catalog(true).await;
        assert!(matches!(bad_sig, Err(EngineError::Refused { code: "store_bad_signature", .. })), "{bad_sig:?}");

        // 3. Wrong .sig text -> signature failure.
        state.lock().unwrap().catalog = CATALOG_V1.to_vec();
        state.lock().unwrap().sig = "not a signature".into();
        let bad_sig2 = engine.store_catalog(true).await;
        assert!(matches!(bad_sig2, Err(EngineError::Refused { code: "store_bad_signature", .. })), "{bad_sig2:?}");

        // 4. Oversized catalog -> refused before parsing/signature (413 store_catalog_too_large).
        state.lock().unwrap().catalog = vec![b' '; MAX_CATALOG_BYTES + 1024];
        state.lock().unwrap().sig = CATALOG_V1_SIG.into();
        let too_big = engine.store_catalog(true).await;
        assert!(
            matches!(too_big, Err(EngineError::Refused { status: 413, code: "store_catalog_too_large", .. })),
            "{too_big:?}"
        );
    }

    /// A signature made for the plugin catalog (same key, any key) can't open the Store, and the
    /// reverse: the signed file name is the domain.
    #[test]
    fn store_and_plugin_signatures_do_not_pass_as_each_other() {
        const PLUGIN_LIST: &[u8] = include_bytes!("../testdata/catalog/catalog.json");
        const PLUGIN_SIG: &str = include_str!("../testdata/catalog/catalog.json.sig");
        const PLUGIN_KEY: &str = include_str!("../testdata/catalog/test-key.pub");
        assert_eq!(verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().file, STORE_CATALOG_FILE);
        // A real plugin-catalog signature isn't a Store signature...
        assert!(verify_store(PLUGIN_LIST, PLUGIN_SIG, PLUGIN_KEY).is_err(), "plugin signature opened the Store");
        // ...and a Store signature isn't a plugin-catalog one, even checked with the Store's key.
        assert!(crate::plugin_catalog::verify(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).is_err());
    }

    /// The real catalog of the `ferrocast-store` repository opens with the key baked into the app
    /// (the path an install takes). Not run by default, since the store repository is a separate
    /// clone: `FERROCAST_STORE_DIR=/path/to/ferrocast-store cargo test -p ferrocast-engine
    /// real_store_catalog -- --ignored`. Run it after every re-sign.
    #[test]
    #[ignore = "needs the ferrocast-store clone: set FERROCAST_STORE_DIR"]
    fn real_store_catalog_opens_with_the_baked_key() {
        let dir = std::env::var("FERROCAST_STORE_DIR").expect("set FERROCAST_STORE_DIR to the ferrocast-store clone");
        let dir = std::path::Path::new(&dir);
        let list = std::fs::read(dir.join("store-catalog.json")).expect("store-catalog.json");
        let sig = std::fs::read_to_string(dir.join("store-catalog.json.sig")).expect("store-catalog.json.sig");
        let signed = verify_store(&list, &sig, STORE_CATALOG_KEY).expect("the signature must open with the baked key");
        assert_eq!(signed.file, STORE_CATALOG_FILE);
        assert!(signed.timestamp > 0, "the signature carries a time");
        // A changed byte must not verify.
        let mut tampered = list.clone();
        let mid = tampered.len() / 2;
        tampered[mid] ^= 1;
        assert!(verify_store(&tampered, &sig, STORE_CATALOG_KEY).is_err());
    }

    /// An older catalog than the last accepted one is a replay and is refused.
    #[test]
    fn an_item_needs_a_newer_app_only_when_this_one_is_older() {
        assert!(!needs_newer_app(None));
        assert!(!needs_newer_app(Some("0.0.1")));
        assert!(!needs_newer_app(Some(crate::updates::CURRENT_VERSION)));
        assert!(needs_newer_app(Some("99.0.0")));
        // A version that can't be read never blocks.
        assert!(!needs_newer_app(Some("not a version")));
    }

    #[tokio::test]
    async fn an_item_for_a_newer_app_is_hidden_and_its_install_and_link_are_refused() {
        const CATALOG: &[u8] = include_bytes!("../testdata/store_catalog/catalog-min-app.json");
        const CATALOG_SIG: &str = include_str!("../testdata/store_catalog/catalog-min-app.json.sig");
        const KEY: &str = include_str!("../testdata/store_catalog/test-key-min-app.pub");
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        state.lock().unwrap().catalog = CATALOG.to_vec();
        state.lock().unwrap().sig = CATALOG_SIG.into();
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![KEY.into()],
            local: true,
        });

        let view = engine.store_catalog(true).await.unwrap();
        let item = |id: &str| view.items.iter().find(|i| i.id == id).unwrap();
        // Incompatible items are hidden from catalog listings rather than greyed-out cards.
        assert!(view.items.iter().all(|i| i.id != "aurora-pulse"));
        assert_eq!(item("arcade-ticker-alert").min_app_version.as_deref(), Some("0.0.1"));
        assert!(!item("arcade-ticker-alert").needs_newer_app);
        assert!(!item("intermission-slate").needs_newer_app);
        assert_eq!(item("intermission-slate").min_app_version, None);

        // Deep link and direct install are still refused with 409 `store_needs_newer_app`.
        for res in [
            engine.resolve_store_link("ferrocast://store/install/aurora-pulse").await.err(),
            engine.install_store_item("aurora-pulse").await.err(),
        ] {
            match res {
                Some(EngineError::Refused { status: 409, code: "store_needs_newer_app", message, hint, .. }) => {
                    assert!(message.contains("Aurora Pulse needs Ferrocast 99.0.0 or later"), "{message}");
                    assert!(hint.contains("Update Ferrocast"), "{hint}");
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(engine.store_installed().await.unwrap().installed.is_empty());
        // The ones this app can use still install.
        engine.install_store_item("arcade-ticker-alert").await.unwrap();
        engine.install_store_item("intermission-slate").await.unwrap();
    }

    #[tokio::test]
    async fn a_catalog_item_with_an_unreadable_min_app_version_is_refused() {
        let item: StoreItemRaw = {
            let cat: serde_json::Value = serde_json::from_slice(CATALOG_V1).unwrap();
            let mut it = cat["items"][0].clone();
            it["min_app_version"] = serde_json::json!("soon");
            serde_json::from_value(it).unwrap()
        };
        let creators: HashMap<String, StoreCreator> = {
            let cat: serde_json::Value = serde_json::from_slice(CATALOG_V1).unwrap();
            serde_json::from_value::<Vec<StoreCreator>>(cat["creators"].clone())
                .unwrap()
                .into_iter()
                .map(|c| (c.id.clone(), c))
                .collect()
        };
        let src = Source { url: "http://127.0.0.1:1/catalog.json".into(), keys: vec![TEST_KEY.into()], local: true };
        let err = validate_item_raw(&item, &creators, &src).unwrap_err();
        assert!(err.contains("min_app_version"), "{err}");
    }

    #[tokio::test]
    async fn an_older_signed_catalog_is_refused_after_a_newer_one() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V1.to_vec();
            st.sig = CATALOG_V1_SIG.into();
        }
        let old = engine.store_catalog(true).await;
        assert!(
            matches!(old, Err(EngineError::Refused { status: 502, code: "store_catalog_rollback", .. })),
            "{old:?}"
        );
        // The newer one still opens.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
    }

    /// Two refreshes that finish in the other order than they started: the older catalog must not
    /// end up in the cache (or the newer one's floor be passed by it).
    #[tokio::test]
    async fn overlapping_refreshes_publish_in_the_order_they_were_accepted() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        let src = Source { url: "http://127.0.0.1:1/catalog.json".into(), keys: vec![TEST_KEY.into()], local: true };
        set_source(src.clone());
        let older = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        let newer = parse_and_validate_catalog(CATALOG_V2, &src).unwrap();
        let (older_ts, newer_ts) = (
            verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp,
            verify_store(CATALOG_V2, CATALOG_V2_SIG, TEST_KEY).unwrap().timestamp,
        );
        assert!(newer.generated_at > older.generated_at && newer_ts >= older_ts);
        // The older one is accepted first but is held up inside; the newer one is accepted meanwhile.
        let hold = Arc::new(tokio::sync::Notify::new());
        *PUBLISH_PAUSE.lock().unwrap() = Some(hold.clone());
        let (e1, e2) = (engine.clone(), engine.clone());
        let (src1, src2) = (src.clone(), src.clone());
        let a = tokio::spawn(async move {
            e1.publish_catalog(&src1, older_ts, TEST_KEY, older).await.map(|(c, _)| c.generated_at)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let b = tokio::spawn(async move {
            e2.publish_catalog(&src2, newer_ts, TEST_KEY, newer).await.map(|(c, _)| c.generated_at)
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        hold.notify_one();
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert!(a.is_ok() && b.is_ok(), "{a:?} {b:?}");
        let cached = STORE_CACHE.lock().unwrap().clone().expect("a catalog is cached");
        assert_eq!(cached.catalog.generated_at, b.unwrap(), "the newer catalog is the one that stays");
        // And the older one can't come back afterwards.
        let again = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        let late = engine.publish_catalog(&src, older_ts, TEST_KEY, again).await;
        assert!(matches!(late, Err(EngineError::Refused { code: "store_catalog_rollback", .. })), "{late:?}");
    }

    /// A catalog fetched under one source must never be kept or served under another: a late fetch
    /// from the old source finishing after a switch used to overwrite the new source's cache.
    #[tokio::test]
    async fn a_catalog_from_another_source_is_neither_kept_nor_served() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        let a = Source { url: "http://127.0.0.1:1/a/catalog.json".into(), keys: vec![TEST_KEY.into()], local: true };
        let b = Source { url: "http://127.0.0.1:1/b/catalog.json".into(), keys: Vec::new(), local: true };
        let ts = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;
        let verified = parse_and_validate_catalog(CATALOG_V1, &a).unwrap();

        // A fetch that began under A finishes after the switch to B: it is not published.
        set_source(b.clone());
        engine.publish_catalog(&a, ts, TEST_KEY, verified.clone()).await.unwrap();
        assert!(STORE_CACHE.lock().unwrap().is_none(), "a catalog from A was cached under B");

        // A cache entry that is somehow A's is not served to a caller on B (B is closed here, so
        // the only way to answer would be A's cache).
        *STORE_CACHE.lock().unwrap() = Some(CachedCatalog {
            from: source_id(&a),
            at: Some(Instant::now()),
            fetched_at: 0,
            signed_at: ts,
            signed_key_hash: key_hash(TEST_KEY),
            catalog: verified.clone(),
        });
        let r = engine.store_catalog(false).await;
        assert!(matches!(r, Err(EngineError::Refused { code: "catalog_not_open", .. })), "{r:?}");
        assert!(engine.store_installed().await.unwrap().installed.is_empty());

        // Under its own source the same catalog is kept and served.
        set_source(a.clone());
        engine.publish_catalog(&a, ts, TEST_KEY, verified).await.unwrap();
        assert_eq!(engine.store_catalog(false).await.unwrap().items.len(), 5);
        clear_source();
    }

    /// A test that never chose a source gets a closed catalog, not the real one on the network.
    #[tokio::test]
    async fn with_no_source_chosen_a_test_gets_a_closed_catalog() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        clear_source();
        let r = engine.store_catalog(true).await;
        assert!(matches!(r, Err(EngineError::Refused { status: 503, code: "catalog_not_open", .. })), "{r:?}");
    }

    /// A Store plugin whose id is already installed by the user is refused and left exactly as it
    /// was: the Store never overwrites it, and an Undo never removes it.
    #[tokio::test]
    async fn a_store_plugin_never_overwrites_a_plugin_the_user_already_has() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        // The user's own install of the same plugin id (the package is the catalog's, but it came
        // from outside the Store).
        let zip = dir.path().join("mine.zip");
        std::fs::write(&zip, PKG_PLUGIN).unwrap();
        engine.install_plugin(&zip).await.unwrap();
        let before = snapshot_plugin_zip(&engine.plugins_dir(), "dev.kira.softvignette").unwrap();
        assert!(before.is_some());
        let r = engine.install_store_item("soft-dimmer-shader").await;
        assert!(matches!(r, Err(EngineError::Refused { status: 409, code: "store_plugin_exists", .. })), "{r:?}");
        let after = snapshot_plugin_zip(&engine.plugins_dir(), "dev.kira.softvignette").unwrap();
        assert_eq!(before, after, "the user's plugin changed");
        assert!(engine.store_installed().await.unwrap().installed.is_empty());
    }

    /// The package's own id must be the one the catalog lists for the item.
    #[test]
    fn a_plugin_package_must_carry_the_id_the_catalog_lists() {
        assert!(plugin_identity_problem("dev.kira.softvignette", "dev.kira.softvignette").is_none());
        assert!(plugin_identity_problem("dev.kira.softvignette", "dev.evil.other").is_some());
        assert!(plugin_identity_problem("dev.kira.softvignette", "../escape").is_some());
    }

    /// Creator links never point at this machine or the local network, in any address spelling.
    #[test]
    fn creator_links_refuse_every_private_or_loopback_spelling() {
        for bad in [
            "https://[::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::ffff:10.0.0.5]/",
            "https://[fc00::1]/",
            "https://[fd12:3456::1]/",
            "https://[fe80::1]/",
            "https://[::]/",
            "https://0.0.0.0/",
            "https://127.0.0.2/",
            "https://169.254.169.254/",
            "https://10.1.2.3/",
            "https://192.168.1.1/",
            "https://172.16.0.1/",
            "https://100.64.0.1/",
            "https://localhost/",
            "https://printer.local/",
            "https://LOCALHOST./",
        ] {
            assert!(check_creator_link("link", bad).is_err(), "{bad} was accepted");
        }
        for good in ["https://example.com/me", "https://github.com/user", "https://[2606:4700::1111]/"] {
            assert!(check_creator_link("link", good).is_ok(), "{good} was refused");
        }
    }

    #[test]
    fn an_asset_must_start_like_the_type_it_declares() {
        assert!(asset_matches_mime("image/png", ASSET_AURORA_PNG));
        assert!(asset_matches_mime("image/png", ASSET_ARCADE_PNG));
        assert!(!asset_matches_mime("image/jpeg", ASSET_AURORA_PNG), "png bytes declared as jpeg");
        assert!(!asset_matches_mime("image/png", b"<svg onload=alert(1)></svg>"), "markup declared as png");
        assert!(!asset_matches_mime("image/png", b"<!doctype html><script>1</script>"));
        assert!(!asset_matches_mime("text/html", b"<html>"), "a type nobody serves");
        assert!(asset_matches_mime("image/gif", b"GIF89a\x01\x00"));
        assert!(asset_matches_mime("audio/ogg", b"OggS\x00"));
    }

    /// What the catalog may call a version is exactly what the update comparison can read: a
    /// version that passed admission but can't be compared would hide every later update.
    #[test]
    fn a_store_version_is_one_the_update_comparison_can_read() {
        assert!(check_version("version", "2.1.0").is_ok() && check_version("version", "1.0.0-beta.2").is_ok());
        for bad in ["2oops", "1.0.0-", "1..2", "9a", "1.0.0-a b"] {
            assert!(check_version("version", bad).is_err(), "{bad}");
            assert!(check_version("uri.v", bad).is_err(), "{bad}");
        }
        assert!(check_version("version", &"1".repeat(33)).is_err(), "still at most 32 characters");
    }

    /// A link's confirmation doesn't claim checks that haven't run: nothing is downloaded yet.
    #[test]
    fn a_preview_says_what_will_be_checked_not_that_it_was() {
        for f in [StorePackageFormat::Ferrodesign, StorePackageFormat::Ferroalert, StorePackageFormat::Ferroplugin] {
            let notes = preview_notes(f, 4096).join(" | ");
            assert!(notes.contains("signature was checked"), "{notes}");
            assert!(notes.contains("when you install"), "{f:?}: {notes}");
            for claimed in ["verified by", "Sandboxed plugin verified", "verified (", "p2e"] {
                assert!(!notes.contains(claimed), "{f:?} claims a check that hasn't run ({claimed}): {notes}");
            }
        }
        assert!(preview_notes(StorePackageFormat::Ferrodesign, 10)[1].contains("1 KB"));
    }

    #[test]
    fn a_ferrocast_link_has_no_port_or_fragment_and_only_a_version_parameter() {
        assert!(parse_ferrocast_link("ferrocast://store/install/aurora-pulse").is_ok());
        assert!(parse_ferrocast_link("ferrocast://store/install/aurora-pulse?v=1.0.0").is_ok());
        for bad in [
            "ferrocast://store:8080/install/aurora-pulse",
            "ferrocast://store/install/aurora-pulse#frag",
            "ferrocast://store/install/aurora-pulse?v=1.0.0&x=1",
            "ferrocast://store/install/aurora-pulse?x=1",
            "ferrocast://evil/install/aurora-pulse",
            "ferrocast://store/install/../aurora-pulse",
            "ferrocast://store/install/aurora-pulse/extra",
            "ferrocast://user@store/install/aurora-pulse",
        ] {
            assert!(parse_ferrocast_link(bad).is_err(), "{bad} was accepted");
        }
    }

    /// Two installs of one item at once: exactly one goes through (the second finds it installed),
    /// and nothing is imported twice.
    #[tokio::test]
    async fn two_installs_at_once_install_once() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        let (a, b) = tokio::join!(engine.install_store_item("aurora-pulse"), engine.install_store_item("aurora-pulse"));
        assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|x| **x).count(), 1, "{a:?} {b:?}");
        let designs = engine.designs(None).await.unwrap();
        assert_eq!(designs.len(), engine.store_installed().await.unwrap().installed[0].design_ids.len());
    }

    #[tokio::test]
    async fn malicious_item_fields_and_unsafe_html_are_blocked() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });

        // Validly signed catalog containing traversal, SSRF localhost URL, HTML XSS title, and malicious creator.
        {
            let mut st = state.lock().unwrap();
            st.catalog = MALICIOUS_CATALOG.to_vec();
            st.sig = MALICIOUS_SIG.into();
        }
        let cat = engine.store_catalog(true).await.unwrap();
        assert!(cat.items.is_empty(), "all malicious items must be blocked: {:?}", cat.items);
        assert_eq!(cat.creators.len(), 1, "bad-creator must be filtered");
        assert!(cat.warnings.len() >= 4, "all malicious reasons surfaced: {:?}", cat.warnings);

        // Even directly validating a custom alert bundle containing <script> fails p2e sandbox check.
        let evil_alert = serde_json::json!({
            "schema": 1,
            "id": "evil.alert",
            "name": "Evil Alert",
            "events": ["follow"],
            "variations": [{
                "id": "v1",
                "name": "v1",
                "condition": null,
                "priority": 0,
                "weight": 1,
                "title": "{name}",
                "body": "{message}",
                "image": null,
                "sound": null,
                "volume": 70,
                "duration_ms": 5000,
                "tts": false,
                "layout": "stack",
                "css": "",
                "anim": { "in": "fade", "out": "fade", "text": "none", "in_ms": 300, "out_ms": 300, "text_delay_ms": 100 },
                "custom_enabled": true,
                "html": "<div onclick=\"fetch('https://evil.test')\"><script>alert(1)</script></div>",
                "fields": [],
                "field_values": {}
            }]
        })
        .to_string();
        let blocked = check_alert_bundle(evil_alert.as_bytes());
        assert!(matches!(blocked, Err(EngineError::Refused { code: "store_unsafe_package", .. })), "{blocked:?}");

        for bad_css in [
            "body{x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}",
            "body{content:\"\\61\n/*\";background:url(https://evil.test/ping.png);content:\"*/\"}",
            "a{background:u\\72l(https://x)}",
            "url(data:image/png;/*);background:url(https://x);b:url(*/)",
        ] {
            let bad_css_alert = serde_json::json!({
                "schema": 1,
                "id": "evil.css",
                "name": "Evil CSS Alert",
                "events": ["follow"],
                "variations": [{
                    "id": "v1",
                    "name": "v1",
                    "condition": null,
                    "priority": 0,
                    "weight": 1,
                    "title": "{name}",
                    "body": "{message}",
                    "image": null,
                    "sound": null,
                    "volume": 70,
                    "duration_ms": 5000,
                    "tts": false,
                    "layout": "stack",
                    "css": bad_css,
                    "anim": { "in": "fade", "out": "fade", "text": "none", "in_ms": 300, "out_ms": 300, "text_delay_ms": 100 },
                    "custom_enabled": true,
                    "html": "<div class=\"card\">{name}</div>",
                    "fields": [],
                    "field_values": {}
                }]
            })
            .to_string();
            let blocked_css = check_alert_bundle(bad_css_alert.as_bytes());
            assert!(
                matches!(blocked_css, Err(EngineError::Refused { code: "store_unsafe_package", .. })),
                "expected refusal for {bad_css}: {blocked_css:?}"
            );
        }

        // Canonicalizable 4.1 comment/escape CSS and style/entity rewrites pass and store canonical output.
        let canon_alert = serde_json::json!({
            "schema": 1,
            "id": "good.css",
            "name": "Good CSS Alert",
            "events": ["follow"],
            "variations": [{
                "id": "v1",
                "name": "v1",
                "condition": null,
                "priority": 0,
                "weight": 1,
                "title": "{name}",
                "body": "{message}",
                "image": null,
                "sound": null,
                "volume": 70,
                "duration_ms": 5000,
                "tts": false,
                "layout": "stack",
                "css": "/* comment */ .card { content: \"PLAY \\25B6\\00a0\\00a0SP 00:00:12\"; }",
                "anim": { "in": "fade", "out": "fade", "text": "none", "in_ms": 300, "out_ms": 300, "text_delay_ms": 100 },
                "custom_enabled": true,
                "html": "<style>.k{/* x */content:\"L\\A I\\A V\\A E\"}</style><div class=\"card\" style=\"/* c */color:red\">{name}</div>",
                "fields": [],
                "field_values": {}
            }]
        })
        .to_string();
        let checked = check_alert_bundle(canon_alert.as_bytes()).unwrap();
        assert_eq!(checked.variations[0].css, " .card { content: \"PLAY ▶\u{00a0}\u{00a0}SP 00:00:12\"; }");
        assert_eq!(
            checked.variations[0].html,
            "<style>.k{content:\"L\\A I\\A V\\A E\"}</style><div class=\"card\" style=\"color:red\">{name}</div>"
        );
    }

    #[tokio::test]
    async fn tampered_asset_hash_blocks_install_and_asset_fetch() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });

        // Swap one byte of preview asset -> store_asset & install both reject!
        {
            let mut st = state.lock().unwrap();
            let png = st.files.get_mut("assets/aurora-preview.png").unwrap();
            png[8] ^= 0xff;
        }
        let asset_err = engine.store_asset("aurora-pulse", "preview.png").await;
        assert!(matches!(asset_err, Err(EngineError::Refused { code: "store_asset_tampered", .. })), "{asset_err:?}");
        // A preview asset isn't installed (and so isn't downloaded at install): a changed one blocks
        // showing it, not installing the package.
        let installed = engine.install_store_item("aurora-pulse").await;
        assert!(installed.is_ok(), "{installed:?}");
        let installed = installed.unwrap();
        engine.undo_store_action(Some(&installed.undo.token)).await.unwrap();
        assert!(engine.designs(None).await.unwrap().is_empty());

        // Restore asset, tamper package zip byte -> rejected cleanly.
        {
            let mut st = state.lock().unwrap();
            st.files.insert("assets/aurora-preview.png".into(), ASSET_AURORA_PNG.to_vec());
            st.files.get_mut("packages/aurora-pulse-1.0.0.ferrodesign").unwrap()[10] ^= 1;
        }
        let pkg_err2 = engine.install_store_item("aurora-pulse").await;
        assert!(matches!(pkg_err2, Err(EngineError::Refused { code: "store_asset_tampered", .. })), "{pkg_err2:?}");
        assert!(engine.store_installed().await.unwrap().installed.is_empty());
    }

    #[tokio::test]
    async fn install_update_uninstall_undo_and_stale_catalog_resilience() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });

        // Install .ferrodesign theme -> creates designs & records install.
        let installed = engine.install_store_item("aurora-pulse").await.unwrap();
        assert_eq!(installed.action, "install");
        assert_eq!(installed.designs.len(), 2);
        assert_eq!(engine.designs(None).await.unwrap().len(), 2);

        // One-click Undo install -> removes created designs and install row.
        let undone = engine.undo_store_action(Some(&installed.undo.token)).await.unwrap();
        assert_eq!(undone.reverted_action, "install");
        assert!(engine.designs(None).await.unwrap().is_empty());
        assert!(engine.store_installed().await.unwrap().installed.is_empty());

        // Install again, plus custom HTML sandboxed alert & shader plugin.
        engine.install_store_item("aurora-pulse").await.unwrap();
        let custom = engine.install_store_item("arcade-ticker-alert").await.unwrap();
        assert_eq!(custom.installed.as_ref().unwrap().rule_ids.len(), 1);
        let follow_rule = engine.rules().into_iter().find(|r| r.kinds.contains(&"follow".to_string())).unwrap();
        assert!(
            follow_rule.variations.iter().any(|v| v.id.starts_with("store:arcade-ticker-alert:") && v.custom_enabled)
        );

        let plug = engine.install_store_item("soft-dimmer-shader").await.unwrap();
        assert_eq!(plug.installed.as_ref().unwrap().plugin_id.as_deref(), Some("dev.kira.softvignette"));
        assert_eq!(engine.plugins().await.len(), 1);

        // Switch catalog to v2 and update Aurora Pulse 1.0.0 -> 1.1.0, then Undo update -> back to 1.0.0.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        let cat_v2 = engine.store_catalog(true).await.unwrap();
        assert!(cat_v2.items.iter().find(|i| i.id == "aurora-pulse").unwrap().update_available);
        let upd = engine.update_store_item("aurora-pulse").await.unwrap();
        assert_eq!(upd.installed.as_ref().unwrap().version, "1.1.0");
        engine.undo_store_action(Some(&upd.undo.token)).await.unwrap();
        let after_undo = engine.store_installed().await.unwrap();
        assert_eq!(after_undo.installed.iter().find(|i| i.item_id == "aurora-pulse").unwrap().version, "1.0.0");

        // Break upstream catalog completely (HTTP 500 -> store_unreachable): installed items, designs,
        // plugin, uninstall AND undo all still work cleanly!
        state.lock().unwrap().fail_catalog = Some(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(
            engine.store_catalog(true).await,
            Err(EngineError::Refused { code: "store_unreachable", .. })
        ));
        let offline_list = engine.store_installed().await.unwrap();
        assert_eq!(offline_list.installed.len(), 3);
        let un = engine.uninstall_store_item("soft-dimmer-shader").await.unwrap();
        assert!(engine.plugins().await.is_empty());
        engine.undo_store_action(Some(&un.undo.token)).await.unwrap();
        assert_eq!(engine.plugins().await.len(), 1);

        // ferrocast:// links validate strictly and NEVER install automatically.
        state.lock().unwrap().fail_catalog = None;
        let bad = parse_ferrocast_link("ferrocast://store/install/../evil");
        assert!(bad.is_err());
        let bad_scheme = parse_ferrocast_link("https://evil.com/store/install/aurora-pulse");
        assert!(bad_scheme.is_err());
        let preview = engine.resolve_store_link("ferrocast://store/install/foundry-goal-widget").await.unwrap();
        assert!(preview.requires_confirmation);
        assert!(preview.installed.is_none());
    }

    /// An update replaces the installed designs in place: the ids stay, so the alert design in
    /// use and the overlays made from the theme keep pointing at them; Undo puts the earlier
    /// content back under the same ids.
    #[tokio::test]
    async fn an_update_keeps_the_design_ids_and_what_points_at_them_and_undo_restores() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        let installed = engine.install_store_item("aurora-pulse").await.unwrap();
        let mut ids: Vec<String> = installed.designs.iter().map(|d| d.id.clone()).collect();
        ids.sort();
        let alert = installed.designs.iter().find(|d| d.kind() == ferrocast_core::design::DesignKind::Alert).unwrap();
        let theme = installed.designs.iter().find(|d| d.kind() == ferrocast_core::design::DesignKind::Theme).unwrap();
        // Things that point at the designs: the alert design in use, and an overlay made from the theme.
        engine.set_active_alert_design(Some(&alert.id)).await.unwrap();
        let used = engine
            .use_design(&theme.id, crate::designs::UseRequest { alert_style: Some(false), ..Default::default() })
            .await
            .unwrap();
        let overlay_id = used.overlays[0].id.clone();
        let before: Vec<ferrocast_core::design::Design> = {
            let mut v = engine.designs(None).await.unwrap();
            v.sort_by(|a, b| a.id.cmp(&b.id));
            v
        };

        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        let upd = engine.update_store_item("aurora-pulse").await.unwrap();
        let mut after_ids: Vec<String> = upd.designs.iter().map(|d| d.id.clone()).collect();
        after_ids.sort();
        assert_eq!(after_ids, ids, "the update kept the design ids");
        assert_eq!(upd.installed.as_ref().unwrap().version, "1.1.0");
        let mut now_ids: Vec<String> = engine.designs(None).await.unwrap().into_iter().map(|d| d.id).collect();
        now_ids.sort();
        assert_eq!(now_ids, ids, "no design was added or left behind");
        // The references survived.
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some(alert.id.as_str()));
        let overlay = engine.overlay(&overlay_id).await.unwrap();
        assert_eq!(overlay.design.as_ref().map(|d| d.id.as_str()), Some(theme.id.as_str()));
        // The content really is the new version's.
        let after: Vec<_> = engine.designs(None).await.unwrap();
        assert!(
            after.iter().any(|d| d.description.contains("Updated 1.1.0")),
            "the update replaced the content: {:?}",
            after.iter().map(|d| &d.description).collect::<Vec<_>>()
        );

        // Undo: the earlier content, under the same ids, with the references still there.
        engine.undo_store_action(Some(&upd.undo.token)).await.unwrap();
        let mut restored = engine.designs(None).await.unwrap();
        restored.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            restored.iter().map(|d| &d.id).collect::<Vec<_>>(),
            before.iter().map(|d| &d.id).collect::<Vec<_>>()
        );
        for (a, b) in restored.iter().zip(&before) {
            assert_eq!(a.content, b.content, "{} is as it was", a.id);
            assert_eq!(a.name, b.name);
            assert_eq!(a.description, b.description, "{} is as it was", a.id);
        }
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some(alert.id.as_str()));
        assert_eq!(engine.overlay(&overlay_id).await.unwrap().design.map(|d| d.id), Some(theme.id.clone()));
    }

    /// CodeRabbit: if putting an updated design back can't refresh the overlays that follow it,
    /// Undo reports it and stays available (it is tried again and then completes).
    #[tokio::test]
    async fn undo_stays_available_when_an_overlay_cannot_be_refreshed() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        let installed = engine.install_store_item("aurora-pulse").await.unwrap();
        let theme = installed.designs.iter().find(|d| d.kind() == ferrocast_core::design::DesignKind::Theme).unwrap();
        engine
            .use_design(&theme.id, crate::designs::UseRequest { alert_style: Some(false), ..Default::default() })
            .await
            .unwrap();
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        let upd = engine.update_store_item("aurora-pulse").await.unwrap();
        // The overlays can't be read: undo says so and keeps its token.
        table(&engine, "overlays", true).await;
        let failed = engine.undo_store_action(Some(&upd.undo.token)).await;
        table(&engine, "overlays", false).await;
        assert!(matches!(failed, Err(EngineError::Refused { code: "store_undo_incomplete", .. })), "{failed:?}");
        let done = engine.undo_store_action(Some(&upd.undo.token)).await.unwrap();
        assert_eq!(done.reverted_action, "update");
        let v = engine.store_installed().await.unwrap();
        assert_eq!(v.installed.iter().find(|i| i.item_id == "aurora-pulse").unwrap().version, "1.0.0");
    }

    // ---- Store actions restore exactly the prior state and touch only what they changed ----

    async fn fixture() -> (Engine, Arc<StdMutex<MockFixtureState>>, tempfile::TempDir) {
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into()],
            local: true,
        });
        (engine, state, dir)
    }

    fn follow_rule(engine: &Engine) -> ferrocast_core::alert::AlertRule {
        engine.rules().into_iter().find(|r| r.kinds.contains(&"follow".to_string())).expect("a follow rule")
    }

    /// The person's own follow look, saved before the pack comes.
    async fn my_own_follow_look(engine: &Engine) -> Variation {
        let mut rule = default_rules().into_iter().find(|r| r.kinds.contains(&"follow".to_string())).unwrap();
        rule.variations[0].title = "{name} joined MY crew!".into();
        rule.variations[0].volume = 33;
        let mine = rule.variations[0].clone();
        engine.save_rule(rule).await.unwrap();
        mine
    }

    /// Breaks or mends a table so a step of a Store action fails, whatever the step is.
    async fn table(engine: &Engine, name: &'static str, broken: bool) {
        let sql = if broken {
            format!("ALTER TABLE {name} RENAME TO {name}_away")
        } else {
            format!("ALTER TABLE {name}_away RENAME TO {name}")
        };
        engine.db(move |s| s.write(|tx| Ok(tx.execute_batch(&sql)?))).await.unwrap();
    }

    #[tokio::test]
    async fn removing_an_alert_pack_gives_back_the_look_it_displaced() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        let mine = my_own_follow_look(&engine).await;
        let installed = engine.install_store_item("arcade-ticker-alert").await.unwrap();
        let rule = follow_rule(&engine);
        assert!(rule.variations.iter().any(|v| v.id.starts_with("store:arcade-ticker-alert:")));
        assert!(!rule.variations.iter().any(|v| v.id == mine.id), "the pack took the default place");
        // The look is kept with the install, not only in the undo (which the next action replaces).
        assert_eq!(installed.installed.as_ref().unwrap().rule_ids.len(), 1);
        engine.install_store_item("foundry-goal-widget").await.unwrap();
        engine.uninstall_store_item("arcade-ticker-alert").await.unwrap();
        let back = follow_rule(&engine);
        assert!(!back.variations.iter().any(|v| v.id.starts_with("store:")), "nothing of the pack is left");
        let default: Vec<_> = back.variations.iter().filter(|v| v.condition.is_none()).collect();
        assert_eq!(default.len(), 1, "one default");
        assert_eq!(default[0], &mine, "the person's own title, sound and volume, not a built-in one");
    }

    fn look(id: &str, title: &str, default: bool) -> Variation {
        let mut v = Variation::new(id, title);
        if !default {
            v.condition = Some(ferrocast_core::alert::Condition::TierAtLeast { tier: 2 });
        }
        v
    }

    #[test]
    fn an_update_without_a_default_gives_the_rule_its_displaced_look_back() {
        let mine = look("follow-default", "mine", true);
        // v1 of the pack had a default; the user's own was displaced and is kept.
        let existing = vec![look("store:p:def", "pack default", true), look("c1", "tier two", false)];
        let incoming = vec![look("big", "pack big", false)];
        let m = merge_pack(&existing, "p", &incoming, "follow", Some(&mine));
        let defaults: Vec<_> = m.variations.iter().filter(|v| v.condition.is_none()).collect();
        assert_eq!(defaults.len(), 1, "one default");
        assert_eq!(defaults[0], &mine, "the person's own look");
        assert_eq!(m.restored.as_ref(), Some(&mine));
        assert!(m.added.contains(&mine.id), "undo can take it out again");
        assert!(m.removed.iter().any(|v| v.id == "store:p:def"));
        // An update that still brings a default leaves the user's look where it is kept, not restored.
        let again = merge_pack(&existing, "p", &[look("def", "pack default v2", true)], "follow", Some(&mine));
        assert!(again.restored.is_none());
        assert_eq!(again.variations.iter().filter(|v| v.condition.is_none()).count(), 1);
    }

    #[test]
    fn a_pack_that_drops_a_rule_leaves_it_and_gives_back_the_default() {
        let mine = look("follow-default", "mine", true);
        let rule = vec![look("store:p:def", "pack default", true), look("c1", "tier two", false)];
        let (out, change) = leave_rule(&rule, "p", "follow", "follow", Some(&mine)).expect("the pack was in it");
        assert!(!out.iter().any(|v| v.id.starts_with("store:")));
        assert_eq!(out.iter().filter(|v| v.condition.is_none()).count(), 1);
        assert_eq!(out[0], mine);
        assert_eq!(change.removed.len(), 1);
        assert_eq!(change.restored, vec![mine.clone()]);
        assert_eq!(change.added, vec![mine.id.clone()]);
        // A rule the pack was never in is left alone.
        assert!(leave_rule(&[look("c1", "x", false)], "p", "follow", "follow", Some(&mine)).is_none());
    }

    #[test]
    fn another_packs_default_is_named_and_the_packs_own_is_not() {
        let rule = vec![look("store:a:def", "a's default", true), look("c1", "x", false)];
        assert_eq!(other_pack_default(&rule, "b").as_deref(), Some("a"));
        assert_eq!(other_pack_default(&rule, "a"), None, "its own default is an update, not a conflict");
        assert_eq!(other_pack_default(&[look("follow-default", "mine", true)], "b"), None, "the user's own");
    }

    #[tokio::test]
    async fn undoing_a_removal_is_refused_over_a_default_look_edited_since() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        let mine = my_own_follow_look(&engine).await;
        engine.install_store_item("arcade-ticker-alert").await.unwrap();
        let removed = engine.uninstall_store_item("arcade-ticker-alert").await.unwrap();
        // The person's own look is back; they edit it.
        let mut rule = follow_rule(&engine);
        let d = rule.variations.iter_mut().find(|v| v.condition.is_none()).unwrap();
        assert_eq!(d.id, mine.id);
        d.title = "edited after the removal".into();
        engine.save_rule(rule).await.unwrap();
        let err = engine.undo_store_action(Some(&removed.undo.token)).await.unwrap_err();
        match err {
            EngineError::Refused { status, code, .. } => {
                assert_eq!((status, code), (409, "store_undo_conflict"));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        // Nothing changed, the edit stands, and the entry is still there.
        let now = follow_rule(&engine);
        assert_eq!(now.variations.iter().find(|v| v.condition.is_none()).unwrap().title, "edited after the removal");
        assert!(engine.store_installed().await.unwrap().installed.is_empty());
        // With the edit put back the same token goes through.
        let mut rule = follow_rule(&engine);
        rule.variations.iter_mut().find(|v| v.condition.is_none()).unwrap().title = mine.title.clone();
        engine.save_rule(rule).await.unwrap();
        engine.undo_store_action(Some(&removed.undo.token)).await.unwrap();
        assert_eq!(engine.store_installed().await.unwrap().installed.len(), 1);
    }

    #[tokio::test]
    async fn undo_reverses_only_what_the_store_changed_so_later_edits_stay() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        let mine = my_own_follow_look(&engine).await;
        let installed = engine.install_store_item("arcade-ticker-alert").await.unwrap();
        // After the install the person adds a look of their own and edits another setting.
        let mut rule = follow_rule(&engine);
        let mut extra = Variation::new("my-big-follow", "BIG {name}");
        extra.condition = Some(ferrocast_core::alert::Condition::TierAtLeast { tier: 2 });
        rule.variations.push(extra.clone());
        rule.name = "My follows".into();
        engine.save_rule(rule).await.unwrap();
        engine.undo_store_action(Some(&installed.undo.token)).await.unwrap();
        let after = follow_rule(&engine);
        assert_eq!(after.name, "My follows", "an edit made after the install is not overwritten");
        assert!(after.variations.iter().any(|v| v.id == "my-big-follow"), "the look added since stays");
        assert!(!after.variations.iter().any(|v| v.id.starts_with("store:")), "the pack's variations are gone");
        assert_eq!(after.variations.iter().find(|v| v.condition.is_none()), Some(&mine), "the default is back");
    }

    #[tokio::test]
    async fn a_failed_uninstall_is_not_a_success_and_can_be_pressed_again() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        let mine = my_own_follow_look(&engine).await;
        engine.install_store_item("arcade-ticker-alert").await.unwrap();
        // The rules can't be saved: the cleanup of the pack's variations fails.
        table(&engine, "alert_rules", true).await;
        let failed = engine.uninstall_store_item("arcade-ticker-alert").await;
        table(&engine, "alert_rules", false).await;
        assert!(failed.is_err(), "{failed:?}");
        // Still installed, with its undo untouched, and the rule as it was.
        let still = engine.store_installed().await.unwrap();
        assert!(
            still.installed.iter().any(|i| i.item_id == "arcade-ticker-alert"),
            "the record stays: nothing is lost"
        );
        assert!(follow_rule(&engine).variations.iter().any(|v| v.id.starts_with("store:arcade-ticker-alert:")));
        // Mended, the same press finishes the job.
        engine.uninstall_store_item("arcade-ticker-alert").await.unwrap();
        assert!(engine.store_installed().await.unwrap().installed.is_empty());
        assert_eq!(follow_rule(&engine).variations.iter().find(|v| v.condition.is_none()), Some(&mine));
    }

    #[tokio::test]
    async fn an_undo_that_cannot_finish_stays_available_and_finishes_on_retry() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        engine.install_store_item("aurora-pulse").await.unwrap();
        let un = engine.uninstall_store_item("aurora-pulse").await.unwrap();
        assert!(engine.designs(None).await.unwrap().is_empty());
        // The designs can't be written back.
        table(&engine, "designs", true).await;
        let failed = engine.undo_store_action(Some(&un.undo.token)).await;
        table(&engine, "designs", false).await;
        assert!(matches!(failed, Err(EngineError::Refused { code: "store_undo_incomplete", .. })), "{failed:?}");
        // Not reported as done, and the same token is still good.
        assert!(engine.designs(None).await.unwrap().is_empty());
        let done = engine.undo_store_action(Some(&un.undo.token)).await.unwrap();
        assert_eq!(done.reverted_action, "uninstall");
        assert_eq!(engine.designs(None).await.unwrap().len(), 2, "both designs are back");
        // The next press is the one before it (the install), as a stack.
        let before = engine.undo_store_action(None).await.unwrap();
        assert_eq!(before.reverted_action, "install");
        assert!(engine.designs(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_install_that_fails_after_the_package_was_applied_is_taken_back() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        // The record and its undo are written together: with no place for undos, that fails.
        table(&engine, "store_undo", true).await;
        let failed = engine.install_store_item("aurora-pulse").await;
        table(&engine, "store_undo", false).await;
        assert!(failed.is_err(), "{failed:?}");
        assert!(engine.designs(None).await.unwrap().is_empty(), "the designs it made were taken back");
        assert!(engine.store_installed().await.unwrap().installed.is_empty(), "no record of a half install");
        // So a retry is a plain install, not "already installed", and has its undo.
        let again = engine.install_store_item("aurora-pulse").await.unwrap();
        assert_eq!(engine.designs(None).await.unwrap().len(), 2);
        assert!(again.installed.unwrap().can_undo);
        // The same for an alert pack: its variations don't stay in the rule.
        let mine = my_own_follow_look(&engine).await;
        table(&engine, "store_undo", true).await;
        let failed = engine.install_store_item("arcade-ticker-alert").await;
        table(&engine, "store_undo", false).await;
        assert!(failed.is_err());
        let rule = follow_rule(&engine);
        assert!(!rule.variations.iter().any(|v| v.id.starts_with("store:")));
        assert_eq!(rule.variations.iter().find(|v| v.condition.is_none()), Some(&mine));
    }

    #[tokio::test]
    async fn undo_tokens_are_the_latest_or_refused_never_the_latest_by_default() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        assert!(
            matches!(engine.undo_store_action(None).await, Err(EngineError::Refused { status: 404, .. })),
            "nothing yet"
        );
        let first = engine.install_store_item("aurora-pulse").await.unwrap();
        let second = engine.install_store_item("foundry-goal-widget").await.unwrap();
        // Empty or blank: refused, not "undo the latest".
        for bad in ["", "   "] {
            let r = engine.undo_store_action(Some(bad)).await;
            assert!(
                matches!(r, Err(EngineError::Refused { status: 400, code: "store_undo_bad_token", .. })),
                "{bad:?}: {r:?}"
            );
        }
        // Unknown: refused.
        let r = engine.undo_store_action(Some("nope")).await;
        assert!(matches!(r, Err(EngineError::Refused { status: 404, code: "store_undo_unknown", .. })), "{r:?}");
        // Older than the latest: refused, and nothing changed.
        let r = engine.undo_store_action(Some(&first.undo.token)).await;
        assert!(matches!(r, Err(EngineError::Refused { status: 409, code: "store_undo_out_of_order", .. })), "{r:?}");
        assert_eq!(engine.store_installed().await.unwrap().installed.len(), 2);
        // The latest by its token, then the one before.
        engine.undo_store_action(Some(&second.undo.token)).await.unwrap();
        assert_eq!(engine.store_installed().await.unwrap().installed.len(), 1);
        // Leaving the token out is the way to ask for the latest.
        let r = engine.undo_store_action(None).await.unwrap();
        assert_eq!(r.item_id, "aurora-pulse");
        assert!(engine.designs(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_alert_pack_with_no_rule_to_go_into_is_refused_not_recorded() {
        let _lock = TEST_GUARD.lock().await;
        let (engine, _state, _dir) = fixture().await;
        // Only a tip rule: the pack is for follows.
        for r in engine.rules() {
            engine.delete_rule(&r.id).await.unwrap();
        }
        let tip = default_rules().into_iter().find(|r| r.kinds.contains(&"tip".to_string())).unwrap();
        engine.save_rule(tip).await.unwrap();
        let r = engine.install_store_item("arcade-ticker-alert").await;
        assert!(matches!(r, Err(EngineError::Refused { status: 422, code: "store_alert_no_target", .. })), "{r:?}");
        assert!(engine.store_installed().await.unwrap().installed.is_empty(), "nothing is shown as installed");
        assert!(engine.rules().iter().all(|r| !r.variations.iter().any(|v| v.id.starts_with("store:"))));
        assert!(engine.db(repo::store_catalog::latest_undo).await.unwrap().is_none(), "and no undo for nothing");
    }

    #[test]
    fn an_update_finds_the_packs_own_default_in_the_slot_not_the_users() {
        let mine = Variation::new("default", "mine");
        let theirs = {
            let mut v = Variation::new("pack-default", "pack");
            v.condition = None;
            v
        };
        let first = merge_pack(std::slice::from_ref(&mine), "p", std::slice::from_ref(&theirs), "follow", None);
        assert_eq!(first.displaced.as_ref(), Some(&mine));
        assert_eq!(first.added, vec!["store:p:pack-default".to_string()]);
        // Again (an update): the default there is the pack's own, so nothing of the user's is "displaced".
        let again = merge_pack(&first.variations, "p", std::slice::from_ref(&theirs), "follow", None);
        assert!(again.displaced.is_none(), "the user's look stays recorded from the first install");
        assert_eq!(again.removed.len(), 1, "the pack's own earlier variation is what comes out");
        assert_eq!(again.variations.iter().filter(|v| v.condition.is_none()).count(), 1);
    }

    const TEST_KEY_BACKUP: &str = include_str!("../testdata/store_catalog/test-key-backup.pub");
    const CATALOG_COMPAT: &[u8] = include_bytes!("../testdata/store_catalog/catalog-compat.json");
    const CATALOG_COMPAT_SIG: &str = include_str!("../testdata/store_catalog/catalog-compat.json.sig");
    const CATALOG_REVOKED: &[u8] = include_bytes!("../testdata/store_catalog/catalog-revoked.json");
    const CATALOG_REVOKED_SIG: &str = include_str!("../testdata/store_catalog/catalog-revoked.json.sig");
    const CATALOG_SELF_REVOKE: &[u8] = include_bytes!("../testdata/store_catalog/catalog-self-revoke.json");
    const CATALOG_SELF_REVOKE_SIG: &str = include_str!("../testdata/store_catalog/catalog-self-revoke.json.sig");

    fn release_backup_key_guard_active() -> bool {
        cfg!(not(debug_assertions))
            || std::env::var("FERROCAST_RELEASE").ok().is_some_and(|v| {
                let t = v.trim();
                !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
            })
    }

    #[test]
    fn baked_keys_decode_and_backup_slot_is_empty_safe() {
        let baked = baked_keys();
        assert!(!baked.is_empty(), "primary STORE_CATALOG_KEY must be baked");
        assert!(baked.iter().all(|k| k != TEST_KEY.trim() && k != TEST_KEY_BACKUP.trim()));
        for raw in &baked {
            let decoded = base64::engine::general_purpose::STANDARD.decode(raw.trim()).expect("base64 key");
            let text = String::from_utf8(decoded).expect("utf-8 minisign key");
            minisign_verify::PublicKey::decode(&text).expect("valid minisign public key");
        }
        if release_backup_key_guard_active() {
            assert!(
                !STORE_CATALOG_BACKUP_KEY.trim().is_empty(),
                "STORE_CATALOG_BACKUP_KEY must be baked before release"
            );
            assert!(baked.len() >= 2, "release builds must bake both primary and backup Store catalog keys");
            assert_ne!(STORE_CATALOG_KEY.trim(), STORE_CATALOG_BACKUP_KEY.trim());
        } else if !STORE_CATALOG_BACKUP_KEY.trim().is_empty() {
            assert_ne!(STORE_CATALOG_KEY.trim(), STORE_CATALOG_BACKUP_KEY.trim());
        }
        // Two-key verification succeeds when backup slot contains a second key alongside empty slots.
        let keys = vec![String::new(), TEST_KEY.into(), TEST_KEY_BACKUP.into()];
        assert_eq!(verify_store_any(CATALOG_V1, CATALOG_V1_SIG, &keys).unwrap().key, TEST_KEY);
        assert_eq!(verify_store_any(CATALOG_COMPAT, CATALOG_COMPAT_SIG, &keys).unwrap().key, TEST_KEY_BACKUP);
    }

    #[tokio::test]
    async fn two_keys_verify_and_backup_revocation_rejects_primary() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
            local: true,
        });

        // 1. Primary test key opens CATALOG_V1.
        let v1 = engine.store_catalog(true).await.unwrap();
        assert_eq!(v1.items.len(), 5);

        // 2. Self-revocation attempt by backup key is refused cleanly without locking out backup key.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_SELF_REVOKE.to_vec();
            st.sig = CATALOG_SELF_REVOKE_SIG.into();
        }
        let self_rev = engine.store_catalog(true).await;
        assert!(
            matches!(self_rev, Err(EngineError::Refused { status: 422, code: "store_catalog_invalid", .. })),
            "{self_rev:?}"
        );

        // 3. Backup-signed catalog revoking primary test key succeeds and persists revocation.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_REVOKED.to_vec();
            st.sig = CATALOG_REVOKED_SIG.into();
        }
        let revoked_view = engine.store_catalog(true).await.unwrap();
        assert_eq!(revoked_view.items.len(), 1);
        let stored_revoked: Vec<String> =
            engine.db(|s| repo::settings::get_or_default(s, REVOKED_KEYS_SETTING)).await.unwrap();
        assert_eq!(stored_revoked, vec![key_hash(TEST_KEY)]);

        // 4. Replayed/new catalog signed by the revoked primary key is rejected (502 store_bad_signature).
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        let rejected = engine.store_catalog(true).await;
        assert!(
            matches!(rejected, Err(EngineError::Refused { status: 502, code: "store_bad_signature", .. })),
            "{rejected:?}"
        );

        // 5. Backup key continues to verify and open.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_REVOKED.to_vec();
            st.sig = CATALOG_REVOKED_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        clear_source();
    }

    #[tokio::test]
    async fn compat_catalog_hides_incompatible_and_pulled_while_allowing_core_items() {
        let _lock = TEST_GUARD.lock().await;
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        state.lock().unwrap().catalog = CATALOG_COMPAT.to_vec();
        state.lock().unwrap().sig = CATALOG_COMPAT_SIG.into();
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
            local: true,
        });

        let view = engine.store_catalog(true).await.unwrap();
        let ids: Vec<&str> = view.items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["builtin.aurora-core", "aurora-pulse"]);

        let core_item = &view.items[0];
        assert!(core_item.core);
        assert_eq!(core_item.schema_version, 5);
        assert_eq!(core_item.abilities, vec!["design.v5", "character.builtin.v1"]);
        assert!(core_item.preview.design.as_ref().unwrap().built_in);

        let comm_item = &view.items[1];
        assert!(!comm_item.core);
        assert_eq!(comm_item.preview.scenes_hint, Some(2));
        assert_eq!(comm_item.preview.has_alerts, Some(true));
        assert!(comm_item.preview.design.is_none());

        // Community spoofs attempting `builtin.*` or `built_in: true` are still skipped with warnings.
        assert!(view.warnings.iter().any(|w| w.contains("builtin.spoof-pack")), "{:?}", view.warnings);
        assert!(view.warnings.iter().any(|w| w.contains("community-claiming-builtin")), "{:?}", view.warnings);

        // Future schema / ability / min_app_version items are hidden from browse grids but still return
        // 409 `store_needs_newer_app` on deep link and direct install without failing on unparseable design JSON.
        for bad_id in ["future-schema-theme", "future-ability-alert", "future-app-pack"] {
            let link_err = engine.resolve_store_link(&format!("ferrocast://store/install/{bad_id}")).await;
            assert!(
                matches!(link_err, Err(EngineError::Refused { status: 409, code: "store_needs_newer_app", .. })),
                "{bad_id}: {link_err:?}"
            );
            let inst_err = engine.install_store_item(bad_id).await;
            assert!(
                matches!(inst_err, Err(EngineError::Refused { status: 409, code: "store_needs_newer_app", .. })),
                "{bad_id}: {inst_err:?}"
            );
        }

        // Pulled item is hidden and returns 410 `store_item_pulled` on deep link and install.
        for res in [
            engine.resolve_store_link("ferrocast://store/install/arcade-ticker-alert").await.err(),
            engine.install_store_item("arcade-ticker-alert").await.err(),
        ] {
            match res {
                Some(EngineError::Refused { status: 410, code: "store_item_pulled", message, .. }) => {
                    assert!(message.contains("Removed due to a display bug"), "{message}");
                }
                other => panic!("{other:?}"),
            }
        }
        clear_source();
    }

    fn sparky_peeks_alert() -> ferrocast_core::design::Design {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../core/fixtures/designs/alert-design.json")).unwrap();
        v["id"] = serde_json::json!(ferrocast_core::design::DEFAULT_ALERT);
        v["name"] = serde_json::json!("Sparky peeks");
        v["built_in"] = serde_json::json!(true);
        v["branded"] = serde_json::json!(true);
        v["origin"] = serde_json::json!({ "type": "built_in" });
        serde_json::from_value(v).unwrap()
    }

    #[tokio::test]
    async fn offline_cold_start_and_disk_cache_fallback_order() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState {
            catalog: CATALOG_COMPAT.to_vec(),
            sig: CATALOG_COMPAT_SIG.into(),
            fail_catalog: Some(StatusCode::SERVICE_UNAVAILABLE),
            ..MockFixtureState::default()
        }));
        let port = spawn_fixture_server(state.clone()).await;
        let url = format!("http://127.0.0.1:{port}/catalog.json");
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = Source { url: url.clone(), keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()], local: true };
        set_source(src.clone());

        // 1. Offline cold start: no mem or disk cache -> Bundled fallback + Sparky peeks seed stays live.
        let cold_designs = engine.designs(None).await.unwrap();
        assert_eq!(cold_designs.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(), vec!["builtin.sparky-peeks"]);
        let cold_cat = engine.store_catalog(false).await.unwrap();
        assert_eq!(cold_cat.source, StoreCatalogSource::Bundled);
        assert!(!cold_cat.stale, "bundled fallback has no snapshot to mark stale");
        assert!(cold_cat.refresh_error.is_some());
        assert!(cold_cat.items.is_empty());
        assert!(engine.store_catalog(true).await.is_err());

        // 2. Cloud comes up -> fetch writes tear-proof disk cache and materializes core built-ins.
        state.lock().unwrap().fail_catalog = None;
        clear_cache();
        let cloud_cat = engine.store_catalog(false).await.unwrap();
        assert_eq!(cloud_cat.source, StoreCatalogSource::Cloud);
        assert!(!cloud_cat.stale, "freshly fetched live catalog must not show stale banner");
        assert!(cloud_cat.refresh_error.is_none());
        let cache_file = disk_cache_path(&engine.store());
        assert!(cache_file.exists(), "signed catalog must be cached at {}", cache_file.display());
        let live_ids: Vec<String> = engine.designs(None).await.unwrap().into_iter().map(|d| d.id).collect();
        assert!(live_ids.contains(&"builtin.aurora-core".to_string()), "{live_ids:?}");
        assert!(live_ids.contains(&"builtin.sparky-peeks".to_string()), "{live_ids:?}");

        // 3. Offline restart: fresh Engine loads re-verified disk cache into builtins with no network.
        engine.shutdown();
        drop(engine);
        state.lock().unwrap().fail_catalog = Some(StatusCode::SERVICE_UNAVAILABLE);
        clear_cache();
        let engine2 = Engine::start_with_secrets(dir.path(), Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
        engine2.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        engine2.load_cached_catalog_builtins().await;
        let restarted_ids: Vec<String> = engine2.designs(None).await.unwrap().into_iter().map(|d| d.id).collect();
        assert!(restarted_ids.contains(&"builtin.aurora-core".to_string()), "{restarted_ids:?}");
        assert!(restarted_ids.contains(&"builtin.sparky-peeks".to_string()), "{restarted_ids:?}");

        // With empty memory cache & offline server, store_catalog(false) falls back to disk cache.
        let disk_cat = engine2.store_catalog(false).await.unwrap();
        assert_eq!(disk_cat.source, StoreCatalogSource::Cache);
        assert!(disk_cat.refresh_error.is_some());
        assert!(disk_cat.items.iter().any(|i| i.id == "aurora-pulse"));

        // Explicit refresh (fresh=true) fails cleanly without clobbering disk cache or builtins.
        assert!(engine2.store_catalog(true).await.is_err());
        assert!(disk_cache_path(&engine2.store()).exists());
        assert!(engine2.design("builtin.aurora-core").await.is_ok());

        // 4. Expired memory cache beats disk cache / bundled even if disk cache file is gone.
        state.lock().unwrap().fail_catalog = None;
        let cloud_again = engine2.store_catalog(false).await.unwrap();
        assert_eq!(cloud_again.source, StoreCatalogSource::Cloud);
        state.lock().unwrap().fail_catalog = Some(StatusCode::SERVICE_UNAVAILABLE);
        {
            let mut guard = STORE_CACHE.lock().unwrap();
            let entry = guard.as_mut().expect("mem cache populated");
            entry.at = None;
        }
        std::fs::remove_file(disk_cache_path(&engine2.store())).unwrap();
        let mem_fallback = engine2.store_catalog(false).await.unwrap();
        assert_eq!(mem_fallback.source, StoreCatalogSource::Cache);
        assert!(mem_fallback.refresh_error.is_some());
        assert!(mem_fallback.items.iter().any(|i| i.id == "builtin.aurora-core"));

        engine2.shutdown();
        clear_source();
    }

    #[tokio::test]
    async fn corrupt_and_below_floor_disk_cache_is_removed_and_falls_back_cleanly() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState {
            catalog: CATALOG_COMPAT.to_vec(),
            sig: CATALOG_COMPAT_SIG.into(),
            ..MockFixtureState::default()
        }));
        let port = spawn_fixture_server(state.clone()).await;
        let url = format!("http://127.0.0.1:{port}/catalog.json");
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = Source { url: url.clone(), keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()], local: true };
        set_source(src.clone());

        // Populate disk cache cleanly via signed cloud fetch.
        engine.store_catalog(true).await.unwrap();
        let path = disk_cache_path(&engine.store());
        let valid_bytes = std::fs::read(&path).unwrap();
        let (floor, revoked) = engine.floor_and_revoked(&src).await.unwrap();

        // preview_only=true skips disk cache without deleting it.
        assert!(read_and_verify_disk_cache_sync(&path, &src, true, floor, &revoked).is_none());
        assert!(path.exists());

        // Tampered body -> deleted on verify, engine startup falls back to Sparky peeks.
        let mut tampered = valid_bytes.clone();
        let last = tampered.len() - 5;
        tampered[last] ^= 1;
        std::fs::write(&path, &tampered).unwrap();
        assert!(read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked).is_none());
        assert!(!path.exists());

        // Missing newline / truncated header -> deleted.
        std::fs::write(&path, b"not a valid cache header").unwrap();
        assert!(read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked).is_none());
        assert!(!path.exists());

        // Wrong source URL -> deleted.
        write_disk_cache_sync(&path, "http://127.0.0.1:9/other.json", 1, CATALOG_COMPAT_SIG, CATALOG_COMPAT).unwrap();
        assert!(read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked).is_none());
        assert!(!path.exists());

        // Oversized (> MAX_DISK_CACHE_BYTES) -> deleted.
        std::fs::write(&path, vec![b'x'; MAX_DISK_CACHE_BYTES + 8]).unwrap();
        assert!(read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked).is_none());
        assert!(!path.exists());

        // Below rollback floor (CATALOG_V1 is older than CATALOG_COMPAT) -> deleted + falls back to bundled.
        write_disk_cache_sync(&path, &url, 1, CATALOG_V1_SIG, CATALOG_V1).unwrap();
        assert!(read_and_verify_disk_cache_sync(&path, &src, false, floor, &revoked).is_none());
        assert!(!path.exists());

        state.lock().unwrap().fail_catalog = Some(StatusCode::BAD_GATEWAY);
        clear_cache();
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        engine.load_cached_catalog_builtins().await;
        assert_eq!(
            engine.designs(None).await.unwrap().iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            vec!["builtin.sparky-peeks"]
        );
        let fallback_view = engine.store_catalog(false).await.unwrap();
        assert_eq!(fallback_view.source, StoreCatalogSource::Bundled);
        assert!(fallback_view.refresh_error.is_some());

        // Bad cloud download when a good disk cache + memory cache already exist leaves them intact.
        state.lock().unwrap().fail_catalog = None;
        let ok = engine.store_catalog(true).await.unwrap();
        assert_eq!(ok.source, StoreCatalogSource::Cloud);
        let floor_before = engine.floor_and_revoked(&src).await.unwrap().0;
        let cached_before = std::fs::read(&path).unwrap();

        state.lock().unwrap().catalog[25] ^= 1; // corrupt signature
        let bad = engine.store_catalog(true).await;
        assert!(matches!(bad, Err(EngineError::Refused { status: 502, code: "store_bad_signature", .. })), "{bad:?}");
        assert_eq!(std::fs::read(&path).unwrap(), cached_before);
        assert_eq!(engine.floor_and_revoked(&src).await.unwrap().0, floor_before);
        assert!(engine.design("builtin.aurora-core").await.is_ok());

        clear_source();
    }

    #[tokio::test]
    async fn install_refuses_core_items_without_downloading_and_refuses_pulled_410() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState {
            catalog: CATALOG_COMPAT.to_vec(),
            sig: CATALOG_COMPAT_SIG.into(),
            ..MockFixtureState::default()
        }));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        set_source(Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
            local: true,
        });

        // Remove package files from mock server so any package fetch would fail/differ; core check
        // refuses cleanly before downloading anything.
        state.lock().unwrap().files.clear();
        let core_err = engine.install_store_item("builtin.aurora-core").await;
        assert!(
            matches!(core_err, Err(EngineError::Refused { status: 409, code: "store_core_builtin", .. })),
            "{core_err:?}"
        );
        assert!(engine.store_installed().await.unwrap().installed.is_empty());

        let pulled_err = engine.install_store_item("arcade-ticker-alert").await;
        assert!(
            matches!(pulled_err, Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })),
            "{pulled_err:?}"
        );
        clear_source();
    }

    #[tokio::test]
    async fn pulled_swaps_active_alerts_skips_ferroalert_variations_and_refuses_use_and_follow() {
        use ferrocast_core::design::{DesignContent, MediaKind, MediaSlot};
        use ferrocast_core::event::Origin;

        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;

        let make_char = |id: &str, graphic: &str| {
            let mut v: serde_json::Value =
                serde_json::from_str(include_str!("../../core/fixtures/designs/alert-design.json")).unwrap();
            v["id"] = serde_json::json!(id);
            v["name"] = serde_json::json!(graphic);
            v["built_in"] = serde_json::json!(true);
            v["branded"] = serde_json::json!(true);
            v["origin"] = serde_json::json!({ "type": "built_in" });
            let mut d: Design = serde_json::from_value(v).unwrap();
            if let DesignContent::Alert(a) = &mut d.content {
                for looks in a.events.values_mut() {
                    for var in &mut looks.variations {
                        var.look.media = MediaSlot {
                            kind: MediaKind::Graphic,
                            media_ref: None,
                            alt_ref: None,
                            graphic: Some(graphic.into()),
                        };
                    }
                }
            }
            d
        };
        let peeks = make_char("builtin.sparky-peeks", "sparky-peeks");
        let burst = make_char("builtin.spark-burst", "spark-burst");
        let glow = make_char("builtin.spark-glow", "spark-glow");
        engine.set_builtin_designs(vec![peeks.clone(), burst.clone(), glow.clone()]).await;

        let src = Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
            local: true,
        };
        set_source(src.clone());

        // Install a Store theme+alert (.ferrodesign) and a Store alert pack (.ferroalert).
        let inst_theme = engine.install_store_item("aurora-pulse").await.unwrap();
        let theme_id = inst_theme.designs.iter().find(|d| d.kind() == DesignKind::Theme).unwrap().id.clone();
        let alert_id = inst_theme.designs.iter().find(|d| d.kind() == DesignKind::Alert).unwrap().id.clone();
        let used = engine
            .use_design(&theme_id, crate::designs::UseRequest { alert_style: Some(false), ..Default::default() })
            .await
            .unwrap();
        let overlay_id = used.overlays[0].id.clone();
        assert!(!engine.overlay(&overlay_id).await.unwrap().widgets.is_empty());

        engine.install_store_item("arcade-ticker-alert").await.unwrap();
        let rule_before = follow_rule(&engine);
        assert!(rule_before.variations.iter().any(|v| v.id.starts_with("store:arcade-ticker-alert:")));

        // 1. Pin builtin.spark-burst as active alert, then pull builtin.spark-burst -> swaps to Sparky peeks.
        engine.set_active_alert_design(Some("builtin.spark-burst")).await.unwrap();
        assert!(
            engine
                .db(|s| repo::settings::get::<serde_json::Value>(s, crate::designs::PINNED_BUILTIN_ALERT_KEY))
                .await
                .unwrap()
                .is_some()
        );

        let mut base = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;
        base.generated_at += 1;
        base.pulled = vec![PulledItem {
            id: "builtin.spark-burst".into(),
            reason: "Critical rendering bug".into(),
            pulled_at: 1_794_100_000_000,
        }];
        engine.publish_catalog(&src, ts1 + 1, TEST_KEY, base.clone()).await.unwrap();

        assert!(
            engine
                .db(|s| repo::settings::get::<serde_json::Value>(s, crate::designs::PINNED_BUILTIN_ALERT_KEY))
                .await
                .unwrap()
                .is_none(),
            "pinned_builtin_alert must be deleted when pulled"
        );
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        assert!(matches!(
            engine.use_design("builtin.spark-burst", Default::default()).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert!(matches!(
            engine.set_active_alert_design(Some("builtin.spark-burst")).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));

        // 2. Duplicate builtin.spark-glow (sets origin.source), make it active, then pull builtin.spark-glow.
        let glow_copy = engine.duplicate_design("builtin.spark-glow", None).await.unwrap();
        assert_eq!(glow_copy.origin.source.as_deref(), Some("builtin.spark-glow"));
        engine.set_active_alert_design(Some(&glow_copy.id)).await.unwrap();
        base.generated_at += 1;
        base.pulled.push(PulledItem {
            id: "builtin.spark-glow".into(),
            reason: "Replaced".into(),
            pulled_at: 1_794_100_001_000,
        });
        engine.publish_catalog(&src, ts1 + 2, TEST_KEY, base.clone()).await.unwrap();
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        assert!(matches!(
            engine.use_design(&glow_copy.id, Default::default()).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        engine.delete_design(&glow_copy.id).await.unwrap();
        assert_eq!(
            engine.db(repo::designs::active_alert).await.unwrap().as_deref(),
            Some("builtin.sparky-peeks"),
            "deleting pulled duplicate must rewrite DB active_alert to default"
        );
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        engine.refresh_active_design().await;
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));

        // 3. Make Store-installed alert active, then pull both Store items -> active alert swaps,
        //    live overlays stay intact, follow_design & use_design refuse 410, installed exposes
        //    pulled_reason, and .ferroalert variations are skipped in pipeline + preview.
        engine.set_active_alert_design(Some(&alert_id)).await.unwrap();
        base.generated_at += 1;
        base.items.retain(|i| i.id != "aurora-pulse" && i.id != "arcade-ticker-alert");
        base.pulled.push(PulledItem {
            id: "aurora-pulse".into(),
            reason: "Broken theme assets".into(),
            pulled_at: 1_794_100_002_000,
        });
        base.pulled.push(PulledItem {
            id: "arcade-ticker-alert".into(),
            reason: "Unsafe alert markup".into(),
            pulled_at: 1_794_100_002_000,
        });
        engine.publish_catalog(&src, ts1 + 3, TEST_KEY, base).await.unwrap();

        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        assert!(!engine.overlay(&overlay_id).await.unwrap().widgets.is_empty(), "live overlay stays intact");
        assert!(matches!(
            engine.follow_design(&overlay_id).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert!(matches!(
            engine.use_design(&theme_id, Default::default()).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));

        let inst_view = engine.store_installed().await.unwrap();
        let aurora_inst = inst_view.installed.iter().find(|i| i.item_id == "aurora-pulse").unwrap();
        assert_eq!(aurora_inst.pulled_reason.as_deref(), Some("Broken theme assets"));
        assert!(!aurora_inst.update_available);
        assert!(aurora_inst.latest_version.is_none());

        // Pipeline and preview skip store:arcade-ticker-alert:* variations and fall back cleanly.
        let mut ev = ferrocast_core::sample::any_sample("follow", now()).unwrap();
        ev.origin = Origin::Test;
        let (picked_rule, picked_var) =
            crate::pipeline::select_unpulled(&engine.rules(), &ev, &engine.pulled_items()).unwrap();
        assert_eq!(picked_rule.id, rule_before.id);
        assert!(!picked_var.id.starts_with("store:arcade-ticker-alert:"));

        let mut rx = engine.subscribe_overlays();
        engine.test("follow", None).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let alert_frame = loop {
            let f = tokio::time::timeout_at(deadline, rx.recv()).await.unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_str(&f.text).unwrap();
            if v["type"] == "alert" {
                break v["data"].clone();
            }
        };
        assert!(!alert_frame["variation_id"].as_str().unwrap_or("").starts_with("store:arcade-ticker-alert:"));
        assert_eq!(alert_frame["design"]["design_id"], "builtin.sparky-peeks");
        engine.ack(alert_frame["alert_id"].as_str().unwrap(), ferrocast_core::queue::AckPhase::Finished).await;

        // Uninstall still succeeds cleanly for pulled items and rewrites dangling active_alert to default.
        engine.uninstall_store_item("aurora-pulse").await.unwrap();
        assert_eq!(
            engine.db(repo::designs::active_alert).await.unwrap().as_deref(),
            Some("builtin.sparky-peeks"),
            "uninstalling pulled active alert must rewrite DB active_alert to default"
        );
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        engine.refresh_active_design().await;
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        engine.uninstall_store_item("arcade-ticker-alert").await.unwrap();
        clear_source();
    }

    #[tokio::test]
    async fn relisted_item_installs_after_refresh_and_installed_offline_returns_409() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        let src =
            Source { url: format!("http://127.0.0.1:{port}/catalog.json"), keys: vec![TEST_KEY.into()], local: true };
        set_source(src.clone());

        // Start with aurora-pulse pulled in engine memory from an earlier catalog.
        let mut pulled_cat = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;
        pulled_cat.items.retain(|i| i.id != "aurora-pulse");
        pulled_cat.pulled = vec![PulledItem {
            id: "aurora-pulse".into(),
            reason: "Temporarily pulled".into(),
            pulled_at: 1_794_050_000_000,
        }];
        engine.publish_catalog(&src, ts1 - 10, TEST_KEY, pulled_cat).await.unwrap();
        assert!(engine.pulled_reason("aurora-pulse").is_some());

        // Relist aurora-pulse in CATALOG_V2 on the server and expire memory cache: install refreshes
        // the catalog first, clears the in-memory pulled marker, and installs cleanly.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        clear_cache();
        let res = engine.install_store_item("aurora-pulse").await.unwrap();
        assert_eq!(res.action, "install");
        assert!(engine.pulled_reason("aurora-pulse").is_none());

        // Go offline and wipe memory/disk caches: installing an already-installed item still fails 409.
        state.lock().unwrap().fail_catalog = Some(StatusCode::SERVICE_UNAVAILABLE);
        clear_cache();
        let _ = std::fs::remove_file(disk_cache_path(&engine.store()));
        let offline_dup = engine.install_store_item("aurora-pulse").await;
        assert!(matches!(offline_dup, Err(EngineError::Conflict(_))), "{offline_dup:?}");
        clear_source();
    }

    #[tokio::test]
    async fn pulled_item_undo_is_refused_for_uninstall_and_update_but_allowed_for_install() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let (engine, state, _dir) = fixture().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = current_source();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;

        // 1. Uninstall of a pulled plugin cannot be undone (nor exposed in last_undo).
        engine.install_store_item("soft-dimmer-shader").await.unwrap();
        assert_eq!(engine.plugins().await.len(), 1);

        let mut pulled_plugin_cat = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        pulled_plugin_cat.generated_at += 1;
        pulled_plugin_cat.items.retain(|i| i.id != "soft-dimmer-shader");
        pulled_plugin_cat.pulled.push(PulledItem {
            id: "soft-dimmer-shader".into(),
            reason: "Crash in shader".into(),
            pulled_at: 1_794_100_000_000,
        });
        engine.publish_catalog(&src, ts1 + 1, TEST_KEY, pulled_plugin_cat.clone()).await.unwrap();

        let un = engine.uninstall_store_item("soft-dimmer-shader").await.unwrap();
        assert!(engine.plugins().await.is_empty());
        assert!(engine.store_installed().await.unwrap().last_undo.is_none());
        assert!(engine.store_catalog(false).await.unwrap().last_undo.is_none());

        for res in
            [engine.undo_store_action(Some(&un.undo.token)).await.err(), engine.undo_store_action(None).await.err()]
        {
            assert!(
                matches!(res, Some(EngineError::Refused { status: 410, code: "store_item_pulled", .. })),
                "{res:?}"
            );
        }
        assert!(engine.plugins().await.is_empty(), "pulled plugin must stay uninstalled");

        // 2. Pre-pull update cannot be undone after the item is pulled.
        engine.install_store_item("aurora-pulse").await.unwrap();
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        let upd = engine.update_store_item("aurora-pulse").await.unwrap();
        assert_eq!(upd.installed.as_ref().unwrap().version, "1.1.0");

        let mut pulled_theme_cat = parse_and_validate_catalog(CATALOG_V2, &src).unwrap();
        pulled_theme_cat.generated_at += 1000;
        pulled_theme_cat.items.retain(|i| i.id != "aurora-pulse");
        pulled_theme_cat.pulled.push(PulledItem {
            id: "aurora-pulse".into(),
            reason: "Bad update".into(),
            pulled_at: 1_794_100_005_000,
        });
        let ts2 = verify_store(CATALOG_V2, CATALOG_V2_SIG, TEST_KEY).unwrap().timestamp;
        engine.publish_catalog(&src, ts2 + 1, TEST_KEY, pulled_theme_cat.clone()).await.unwrap();

        let inst_view = engine.store_installed().await.unwrap();
        assert!(inst_view.last_undo.is_none());
        let aurora = inst_view.installed.iter().find(|i| i.item_id == "aurora-pulse").unwrap();
        assert!(!aurora.can_undo && aurora.undo_token.is_none());
        assert!(matches!(
            engine.undo_store_action(Some(&upd.undo.token)).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert_eq!(
            engine
                .store_installed()
                .await
                .unwrap()
                .installed
                .iter()
                .find(|i| i.item_id == "aurora-pulse")
                .unwrap()
                .version,
            "1.1.0"
        );

        // 3. Undoing an "install" of a now-pulled item IS allowed because it removes the pulled item.
        let installed_widget = engine.install_store_item("foundry-goal-widget").await.unwrap();
        let mut pulled_widget_cat = pulled_theme_cat;
        pulled_widget_cat.generated_at += 1000;
        pulled_widget_cat.items.retain(|i| i.id != "foundry-goal-widget");
        pulled_widget_cat.pulled.push(PulledItem {
            id: "foundry-goal-widget".into(),
            reason: "Bad widget".into(),
            pulled_at: 1_794_100_006_000,
        });
        engine.publish_catalog(&src, ts2 + 2, TEST_KEY, pulled_widget_cat).await.unwrap();
        assert!(engine.store_installed().await.unwrap().last_undo.is_some());
        let reverted = engine.undo_store_action(Some(&installed_widget.undo.token)).await.unwrap();
        assert_eq!(reverted.reverted_action, "install");
        assert!(reverted.installed.iter().all(|i| i.item_id != "foundry-goal-widget"));

        clear_source();
    }

    #[tokio::test]
    async fn duplicating_store_design_records_item_id_and_enforces_pulled() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let (engine, _state, _dir) = fixture().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = current_source();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;

        // Install aurora-pulse (its archive design id "src-aurora-alert" differs from item_id "aurora-pulse").
        let inst = engine.install_store_item("aurora-pulse").await.unwrap();
        let installed_alert = inst.designs.iter().find(|d| d.kind() == DesignKind::Alert).unwrap().clone();
        assert_eq!(installed_alert.origin.source.as_deref(), Some("src-aurora-alert"));

        // Duplicating before pull records item_id ("aurora-pulse") on the duplicate while keeping original untouched.
        let pre_dup = engine.duplicate_design(&installed_alert.id, Some("My Aurora Copy")).await.unwrap();
        assert_eq!(pre_dup.origin.source.as_deref(), Some("aurora-pulse"));
        assert_eq!(
            engine.design(&installed_alert.id).await.unwrap().origin.source.as_deref(),
            Some("src-aurora-alert")
        );
        let pre_dup2 = engine.duplicate_design(&pre_dup.id, None).await.unwrap();
        assert_eq!(pre_dup2.origin.source.as_deref(), Some("aurora-pulse"));

        engine.set_active_alert_design(Some(&pre_dup.id)).await.unwrap();

        // Pull aurora-pulse -> active duplicate immediately swaps to Sparky peeks, and duplicating either
        // the installed design or its duplicate returns 410 store_item_pulled.
        let mut pulled_cat = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        pulled_cat.generated_at += 1;
        pulled_cat.items.retain(|i| i.id != "aurora-pulse");
        pulled_cat.pulled.push(PulledItem {
            id: "aurora-pulse".into(),
            reason: "Removed store pack".into(),
            pulled_at: 1_794_100_000_000,
        });
        engine.publish_catalog(&src, ts1 + 1, TEST_KEY, pulled_cat).await.unwrap();

        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        assert!(matches!(
            engine.duplicate_design(&installed_alert.id, None).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert!(matches!(
            engine.duplicate_design(&pre_dup.id, None).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert!(matches!(
            engine.use_design(&pre_dup.id, Default::default()).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));
        assert!(matches!(
            engine.set_active_alert_design(Some(&pre_dup.id)).await,
            Err(EngineError::Refused { status: 410, code: "store_item_pulled", .. })
        ));

        // Deleting the pulled duplicate rewrites DB active_alert to default instead of leaving a dangling UUID.
        engine.delete_design(&pre_dup.id).await.unwrap();
        assert_eq!(engine.db(repo::designs::active_alert).await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));

        clear_source();
    }

    #[tokio::test]
    async fn uninstalling_pulled_active_alert_rewrites_db_setting_to_default_without_undo_restore() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let (engine, _state, _dir) = fixture().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = current_source();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;

        let inst = engine.install_store_item("aurora-pulse").await.unwrap();
        let alert_id = inst.designs.iter().find(|d| d.kind() == DesignKind::Alert).unwrap().id.clone();
        engine.set_active_alert_design(Some(&alert_id)).await.unwrap();

        let mut pulled_cat = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        pulled_cat.generated_at += 1;
        pulled_cat.items.retain(|i| i.id != "aurora-pulse");
        pulled_cat.pulled.push(PulledItem {
            id: "aurora-pulse".into(),
            reason: "Broken theme assets".into(),
            pulled_at: 1_794_100_000_000,
        });
        engine.publish_catalog(&src, ts1 + 1, TEST_KEY, pulled_cat).await.unwrap();

        let un = engine.uninstall_store_item("aurora-pulse").await.unwrap();
        assert_eq!(engine.db(repo::designs::active_alert).await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        engine.refresh_active_design().await;
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));
        let entry = engine
            .db({
                let tok = un.undo.token.clone();
                move |s| repo::store_catalog::peek_undo(s, Some(&tok))
            })
            .await
            .unwrap();
        assert!(entry.snapshot.cleared_active_alert.is_none());

        clear_source();
    }

    #[tokio::test]
    async fn undoing_install_of_pulled_active_alert_rewrites_db_setting_to_default() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let (engine, _state, _dir) = fixture().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = current_source();
        let ts1 = verify_store(CATALOG_V1, CATALOG_V1_SIG, TEST_KEY).unwrap().timestamp;

        let inst = engine.install_store_item("aurora-pulse").await.unwrap();
        let alert_id = inst.designs.iter().find(|d| d.kind() == DesignKind::Alert).unwrap().id.clone();
        engine.set_active_alert_design(Some(&alert_id)).await.unwrap();

        let mut pulled_cat = parse_and_validate_catalog(CATALOG_V1, &src).unwrap();
        pulled_cat.generated_at += 1;
        pulled_cat.items.retain(|i| i.id != "aurora-pulse");
        pulled_cat.pulled.push(PulledItem {
            id: "aurora-pulse".into(),
            reason: "Broken theme assets".into(),
            pulled_at: 1_794_100_000_000,
        });
        engine.publish_catalog(&src, ts1 + 1, TEST_KEY, pulled_cat).await.unwrap();

        let reverted = engine.undo_store_action(Some(&inst.undo.token)).await.unwrap();
        assert_eq!(reverted.reverted_action, "install");
        assert_eq!(engine.db(repo::designs::active_alert).await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        assert_eq!(engine.active_alert_design().await.unwrap().as_deref(), Some("builtin.sparky-peeks"));
        engine.refresh_active_design().await;
        assert_eq!(engine.state().active_design.as_ref().map(|d| d.id.as_str()), Some("builtin.sparky-peeks"));

        clear_source();
    }

    #[tokio::test]
    async fn disk_cache_reload_re_persists_floor_and_revoked_keys_after_db_restore() {
        let _lock = TEST_GUARD.lock().await;
        clear_source();
        let state = Arc::new(StdMutex::new(MockFixtureState::default()));
        let port = spawn_fixture_server(state.clone()).await;
        let (engine, _dir, _studio, _chat) = crate::automation::tests::engine().await;
        engine.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        let src = Source {
            url: format!("http://127.0.0.1:{port}/catalog.json"),
            keys: vec![TEST_KEY.into(), TEST_KEY_BACKUP.into()],
            local: true,
        };
        set_source(src.clone());

        // Day 1: accept CATALOG_V1 and record Day 1 DB floor.
        engine.store_catalog(true).await.unwrap();
        let day1_floor = engine.floor_and_revoked(&src).await.unwrap().0;

        // Day 2: accept backup-signed CATALOG_REVOKED (revokes TEST_KEY, raises floor); written to disk cache.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_REVOKED.to_vec();
            st.sig = CATALOG_REVOKED_SIG.into();
        }
        engine.store_catalog(true).await.unwrap();
        let day2_floor = engine.floor_and_revoked(&src).await.unwrap().0;
        assert!(day2_floor.generated_at > day1_floor.generated_at);

        // Day 3 (Part A): simulate DB backup restore to Day 1 while disk cache keeps Day 2.
        engine
            .db(move |s| {
                repo::settings::set(s, FLOOR_KEY, &day1_floor)?;
                repo::settings::set(s, REVOKED_KEYS_SETTING, &Vec::<String>::new())
            })
            .await
            .unwrap();
        clear_cache();

        engine.load_cached_catalog_builtins().await;
        let (restored_floor, restored_revoked) = engine.floor_and_revoked(&src).await.unwrap();
        assert_eq!(restored_floor, day2_floor, "startup disk-cache reload must re-persist floor");
        assert!(
            restored_revoked.contains(&key_hash(TEST_KEY)),
            "startup disk-cache reload must re-persist revocations"
        );

        // Subsequent cloud fetch signed by revoked TEST_KEY must be rejected.
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        let revoked_err = engine.store_catalog(true).await;
        assert!(
            matches!(revoked_err, Err(EngineError::Refused { status: 502, code: "store_bad_signature", .. })),
            "{revoked_err:?}"
        );

        // Part B: fetch_verified_catalog_with_fallback (store_catalog(false)) also re-persists floor on disk reload.
        let (engine2, _dir2, _s2, _c2) = crate::automation::tests::engine().await;
        engine2.set_builtin_designs(vec![sparky_peeks_alert()]).await;
        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_V1.to_vec();
            st.sig = CATALOG_V1_SIG.into();
        }
        engine2.store_catalog(true).await.unwrap();
        let compat_day1_floor = engine2.floor_and_revoked(&src).await.unwrap().0;

        {
            let mut st = state.lock().unwrap();
            st.catalog = CATALOG_COMPAT.to_vec();
            st.sig = CATALOG_COMPAT_SIG.into();
        }
        engine2.store_catalog(true).await.unwrap();
        let compat_day2_floor = engine2.floor_and_revoked(&src).await.unwrap().0;
        assert!(compat_day2_floor.generated_at > compat_day1_floor.generated_at);

        engine2.db(move |s| repo::settings::set(s, FLOOR_KEY, &compat_day1_floor)).await.unwrap();
        clear_cache();
        state.lock().unwrap().fail_catalog = Some(StatusCode::SERVICE_UNAVAILABLE);

        let fallback = engine2.store_catalog(false).await.unwrap();
        assert_eq!(fallback.source, StoreCatalogSource::Cache);
        assert_eq!(
            engine2.floor_and_revoked(&src).await.unwrap().0,
            compat_day2_floor,
            "fallback disk-cache reload must re-persist floor"
        );

        // Cloud comes back serving older CATALOG_V2 (older than CATALOG_COMPAT): must be rejected as rollback.
        {
            let mut st = state.lock().unwrap();
            st.fail_catalog = None;
            st.catalog = CATALOG_V2.to_vec();
            st.sig = CATALOG_V2_SIG.into();
        }
        let rollback_err = engine2.store_catalog(true).await;
        assert!(
            matches!(rollback_err, Err(EngineError::Refused { status: 502, code: "store_catalog_rollback", .. })),
            "{rollback_err:?}"
        );

        clear_source();
    }

    #[test]
    fn catalog_is_stale_only_for_old_cached_snapshots() {
        let now_ms = 1_800_000_000_000i64;
        let old = now_ms - STALE_AFTER_MS - 1;
        let recent = now_ms - 60_000;
        assert!(!catalog_is_stale(StoreCatalogSource::Cloud, old, now_ms), "live cloud catalog is never stale");
        assert!(!catalog_is_stale(StoreCatalogSource::Bundled, old, now_ms), "bundled fallback is never stale");
        assert!(!catalog_is_stale(StoreCatalogSource::Cache, recent, now_ms), "recently synced cache is not stale");
        assert!(!catalog_is_stale(StoreCatalogSource::Cache, 0, now_ms), "missing fetched_at does not false-positive");
        assert!(catalog_is_stale(StoreCatalogSource::Cache, old, now_ms), "cache older than 7 days is stale");
    }
}
