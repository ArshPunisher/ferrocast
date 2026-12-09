//! Signed Store catalog verification, disk cache, and core built-in extraction for cloud mode.
//!
//! Cloud mode reads `builtin.*` designs from the same signed `store-catalog.json` as desktop
//! Ferrocast, falling back to a re-verified disk cache (`cache/store-catalog.signed`) and then to
//! the overlay build's bundled `designs/default-alert.json` (`builtin.sparky-peeks`, or
//! `designs/catalog.json` during transition).

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use ferrocast_core::design::{
    DEFAULT_ALERT, Design, DesignKind, MAX_ABILITIES, MAX_CATALOG_BYTES, MAX_CREATORS, MAX_ITEMS, MAX_SCHEMA,
    MAX_SIG_BYTES, STORE_CATALOG_FILE, supported_ability, valid_ability_slug,
};
use rsa::sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::docs;
use crate::now_ms;

const MAX_DISK_CACHE_BYTES: usize = MAX_CATALOG_BYTES + MAX_SIG_BYTES + 1024;
const MAX_STATE_BYTES: usize = 64 * 1024;
const CATALOG_TIMEOUT: Duration = Duration::from_secs(15);
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static RELAY_CACHE_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CatalogState {
    #[serde(default)]
    pub floor_signed_at: i64,
    #[serde(default)]
    pub floor_generated_at: i64,
    #[serde(default)]
    pub revoked_key_hashes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskCacheHeader {
    v: u32,
    source_url: String,
    fetched_at: i64,
    sig: String,
    len: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct VerifiedCoreCatalog {
    pub signed_at: i64,
    pub generated_at: i64,
    pub signer_hash: String,
    pub revoked_key_hashes: Vec<String>,
    pub pulled_ids: HashSet<String>,
    pub core_designs: Vec<Design>,
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn key_hash(key_b64: &str) -> String {
    hex_bytes(&Sha256::digest(key_b64.trim().as_bytes()))
}

pub(crate) fn normalized_keys(keys: &[String]) -> Vec<String> {
    keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).map(str::to_string).collect()
}

pub(crate) fn active_keys(keys: &[String], revoked: &[String]) -> Vec<String> {
    normalized_keys(keys)
        .into_iter()
        .filter(|k| {
            let h = key_hash(k);
            !revoked.iter().any(|r| r.eq_ignore_ascii_case(&h))
        })
        .collect()
}

fn decode_b64_utf8(s: &str) -> Option<String> {
    base64::engine::general_purpose::STANDARD.decode(s.trim()).ok().and_then(|b| String::from_utf8(b).ok())
}

pub(crate) fn verify_store_sig_any(list: &[u8], sig: &str, keys: &[String]) -> Result<(i64, String), String> {
    let sig_text = decode_b64_utf8(sig).ok_or("the catalog's signature isn't readable")?;
    let parsed_sig =
        minisign_verify::Signature::decode(&sig_text).map_err(|e| format!("the catalog's signature: {e}"))?;
    let candidates = normalized_keys(keys);
    if candidates.is_empty() {
        return Err("no Store catalog keys are configured".into());
    }
    let mut matched_key: Option<String> = None;
    let mut saw_valid_key = false;
    let mut last_err = "the catalog's signature doesn't match".to_string();
    for raw in candidates {
        let Some(key_text) = decode_b64_utf8(&raw) else {
            if !saw_valid_key {
                last_err = "the catalog key isn't readable".into();
            }
            continue;
        };
        let pk = match minisign_verify::PublicKey::decode(&key_text) {
            Ok(pk) => pk,
            Err(e) => {
                if !saw_valid_key {
                    last_err = format!("the catalog key: {e}");
                }
                continue;
            }
        };
        saw_valid_key = true;
        if pk.verify(list, &parsed_sig, false).is_ok() {
            matched_key = Some(raw);
            break;
        }
        last_err = "the catalog's signature doesn't match".into();
    }
    let Some(key) = matched_key else {
        return Err(last_err);
    };
    let mut timestamp = None;
    let mut file = None;
    for part in parsed_sig.trusted_comment().split('\t') {
        if let Some(v) = part.strip_prefix("timestamp:") {
            timestamp = v.parse::<i64>().ok();
        } else if let Some(v) = part.strip_prefix("file:") {
            file = Some(v.to_string());
        }
    }
    match (timestamp, file) {
        (Some(ts), Some(f)) if f == STORE_CATALOG_FILE => Ok((ts, key)),
        (Some(_), Some(_)) => Err("the signature is for another catalog".into()),
        _ => Err("the catalog's signature has no readable timestamp and file name".into()),
    }
}

fn parse_version(v: &str) -> Option<(Vec<u64>, bool, String)> {
    let v = v.trim().strip_prefix('v').unwrap_or(v.trim());
    if v.is_empty() {
        return None;
    }
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut nums = Vec::new();
    for part in core.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        nums.push(part.parse::<u64>().ok()?);
    }
    if let Some(p) = pre
        && (p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
    {
        return None;
    }
    Some((nums, pre.is_none(), pre.unwrap_or("").to_string()))
}

fn version_newer(candidate: &str, current: &str) -> bool {
    let (Some((ca, cp, cp_str)), Some((ba, bp, bp_str))) = (parse_version(candidate), parse_version(current)) else {
        return false;
    };
    let len = ca.len().max(ba.len());
    for i in 0..len {
        let x = *ca.get(i).unwrap_or(&0);
        let y = *ba.get(i).unwrap_or(&0);
        if x != y {
            return x > y;
        }
    }
    if cp != bp {
        return cp;
    }
    cp_str > bp_str
}

fn needs_newer_app(min: Option<&str>) -> bool {
    let Some(min) = min else { return false };
    let running = env!("CARGO_PKG_VERSION");
    let running = running.split(['-', '+']).next().unwrap_or(running);
    version_newer(min, running)
}

fn good_store_id(id: &str) -> bool {
    (3..=80).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-' | '_'))
        && !id.contains("..")
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn default_schema_version() -> u32 {
    1
}

fn check_plain_text(s: &str, max: usize, allow_empty: bool) -> bool {
    let trimmed = s.trim();
    if !allow_empty && trimmed.is_empty() {
        return false;
    }
    if s.chars().count() > max {
        return false;
    }
    !s.chars().any(|c| (c.is_control() && c != '\n') || c == '<' || c == '>')
}

fn check_creator_link(raw: &str) -> bool {
    if raw.len() > 240 || raw.chars().any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>') {
        return false;
    }
    let Ok(u) = url::Url::parse(raw) else { return false };
    u.scheme() == "https" && u.username().is_empty() && u.password().is_none() && u.host_str().is_some()
}

pub(crate) struct ParsedCoreCatalog {
    pub generated_at: i64,
    pub revoked_key_hashes: Vec<String>,
    pub pulled_ids: HashSet<String>,
    pub core_designs: Vec<Design>,
}

/// Parses and validates a signed Store catalog buffer and extracts compatible, non-pulled
/// `core: true` built-in designs.
pub(crate) fn parse_core_catalog(bytes: &[u8]) -> Result<ParsedCoreCatalog, String> {
    #[derive(Deserialize)]
    struct RawCatalog {
        version: u32,
        generated_at: i64,
        #[serde(default)]
        revoked_key_hashes: Vec<String>,
        #[serde(default)]
        pulled: Vec<Value>,
        creators: Vec<Value>,
        items: Vec<Value>,
    }
    #[derive(Deserialize)]
    struct PulledEntry {
        id: String,
        #[serde(default)]
        reason: String,
        #[serde(default)]
        #[expect(dead_code)]
        pulled_at: i64,
    }
    #[derive(Deserialize, Default)]
    struct RawLinks {
        #[serde(default)]
        website: Option<String>,
        #[serde(default)]
        twitch: Option<String>,
        #[serde(default)]
        youtube: Option<String>,
        #[serde(default)]
        github: Option<String>,
    }
    #[derive(Deserialize)]
    struct RawCreator {
        id: String,
        name: String,
        handle: String,
        #[serde(default)]
        bio: String,
        #[serde(default)]
        links: RawLinks,
    }
    #[derive(Deserialize)]
    struct ItemCompatHeader {
        id: String,
        #[serde(default)]
        core: bool,
        #[serde(default = "default_schema_version")]
        schema_version: u32,
        #[serde(default)]
        min_app_version: Option<String>,
        #[serde(default)]
        abilities: Vec<String>,
    }
    #[derive(Deserialize)]
    struct CoreItemBody {
        id: String,
        kind: String,
        creator_id: String,
        preview: CorePreview,
    }
    #[derive(Deserialize)]
    struct CorePreview {
        #[serde(default)]
        design: Option<Design>,
    }

    let raw: RawCatalog = serde_json::from_slice(bytes).map_err(|e| format!("catalog unreadable: {e}"))?;
    if raw.version != 1 {
        return Err(format!("unsupported catalog version {}", raw.version));
    }
    if raw.creators.len() > MAX_CREATORS || raw.items.len() > MAX_ITEMS || raw.pulled.len() > MAX_ITEMS {
        return Err("catalog entry count exceeds limit".into());
    }
    let mut revoked_key_hashes = Vec::new();
    for h in raw.revoked_key_hashes.into_iter().take(64) {
        let lower = h.to_ascii_lowercase();
        if is_sha256_hex(&lower) && !revoked_key_hashes.contains(&lower) {
            revoked_key_hashes.push(lower);
        }
    }
    let mut pulled_ids = HashSet::new();
    for val in raw.pulled {
        if let Ok(p) = serde_json::from_value::<PulledEntry>(val)
            && good_store_id(&p.id)
            && p.id != DEFAULT_ALERT
            && check_plain_text(&p.reason, 200, true)
        {
            pulled_ids.insert(p.id);
        }
    }
    let mut valid_creators = HashSet::new();
    for val in raw.creators {
        if let Ok(c) = serde_json::from_value::<RawCreator>(val)
            && good_store_id(&c.id)
            && check_plain_text(&c.name, 60, false)
            && check_plain_text(&c.handle, 44, false)
            && c.handle.starts_with('@')
            && !c.handle[1..].contains(char::is_whitespace)
            && check_plain_text(&c.bio, 280, true)
            && [c.links.website, c.links.twitch, c.links.youtube, c.links.github]
                .into_iter()
                .flatten()
                .all(|u| check_creator_link(&u))
        {
            valid_creators.insert(c.id);
        }
    }
    let mut seen_ids = HashSet::new();
    let mut designs = Vec::new();
    for val in raw.items {
        let Ok(hdr) = serde_json::from_value::<ItemCompatHeader>(val.clone()) else { continue };
        if !good_store_id(&hdr.id) || !seen_ids.insert(hdr.id.clone()) || pulled_ids.contains(&hdr.id) {
            continue;
        }
        if !hdr.core {
            continue;
        }
        if hdr.min_app_version.as_deref().is_some_and(|v| parse_version(v).is_none()) {
            continue;
        }
        if hdr.schema_version == 0
            || hdr.schema_version > MAX_SCHEMA
            || hdr.abilities.len() > MAX_ABILITIES
            || hdr.abilities.iter().any(|a| !valid_ability_slug(a) || !supported_ability(a))
            || needs_newer_app(hdr.min_app_version.as_deref())
        {
            continue;
        }
        let Ok(item) = serde_json::from_value::<CoreItemBody>(val) else { continue };
        if item.creator_id != "ferrocast"
            || !valid_creators.contains(&item.creator_id)
            || !item.id.starts_with("builtin.")
            || item.kind == "plugin"
        {
            continue;
        }
        let Some(d) = item.preview.design else { continue };
        if !d.built_in || d.id != item.id {
            continue;
        }
        let kind_matches = matches!(
            (item.kind.as_str(), d.kind()),
            ("theme", DesignKind::Theme)
                | ("alert", DesignKind::Alert)
                | ("widget", DesignKind::Widget)
                | ("overlay", DesignKind::Scene)
        );
        if !kind_matches {
            continue;
        }
        designs.push(d);
    }
    Ok(ParsedCoreCatalog {
        generated_at: raw.generated_at,
        revoked_key_hashes,
        pulled_ids,
        core_designs: docs::checked_builtins(designs),
    })
}

pub(crate) fn verify_and_extract(
    list: &[u8],
    sig: &str,
    keys: &[String],
    state: &CatalogState,
) -> Result<VerifiedCoreCatalog, String> {
    let active = active_keys(keys, &state.revoked_key_hashes);
    if active.is_empty() {
        return Err("all configured Store catalog keys have been revoked".into());
    }
    let (signed_at, signed_key) = verify_store_sig_any(list, sig, &active)?;
    let signer_hash = key_hash(&signed_key);
    if state.revoked_key_hashes.iter().any(|h| h.eq_ignore_ascii_case(&signer_hash)) {
        return Err("catalog signed by a revoked key".into());
    }
    if signed_at < state.floor_signed_at {
        return Err("catalog signed_at rollback refused".into());
    }
    let parsed = parse_core_catalog(list)?;
    if parsed.generated_at < state.floor_generated_at {
        return Err("catalog generated_at rollback refused".into());
    }
    if !parsed.revoked_key_hashes.is_empty() {
        if parsed.revoked_key_hashes.iter().any(|h| h.eq_ignore_ascii_case(&signer_hash)) {
            return Err("catalog attempted to revoke its own signing key".into());
        }
        let mut combined = state.revoked_key_hashes.clone();
        for h in &parsed.revoked_key_hashes {
            if !combined.contains(h) {
                combined.push(h.clone());
            }
        }
        if active_keys(keys, &combined).is_empty() {
            return Err("catalog attempted to revoke all configured signing keys".into());
        }
    }
    Ok(VerifiedCoreCatalog {
        signed_at,
        generated_at: parsed.generated_at,
        signer_hash,
        revoked_key_hashes: parsed.revoked_key_hashes,
        pulled_ids: parsed.pulled_ids,
        core_designs: parsed.core_designs,
    })
}

pub(crate) fn disk_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("cache").join("store-catalog.signed")
}

pub(crate) fn state_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("cache").join("store-catalog-state.json")
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!("{name}.{}.{}.tmp", std::process::id(), seq));
    let _io = RELAY_CACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

pub(crate) fn load_catalog_state(path: &Path) -> CatalogState {
    let _io = RELAY_CACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return CatalogState::default(),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "couldn't open relay Store catalog state");
            return CatalogState::default();
        }
    };
    let mut buf = Vec::new();
    if file.take((MAX_STATE_BYTES + 1) as u64).read_to_end(&mut buf).is_err() || buf.len() > MAX_STATE_BYTES {
        tracing::warn!(path = %path.display(), "relay Store catalog state unreadable or too large; ignoring");
        return CatalogState::default();
    }
    let Ok(mut st) = serde_json::from_slice::<CatalogState>(&buf) else {
        tracing::warn!(path = %path.display(), "relay Store catalog state invalid JSON; ignoring");
        return CatalogState::default();
    };
    let mut clean = Vec::new();
    for h in st.revoked_key_hashes.drain(..).take(64) {
        let lower = h.to_ascii_lowercase();
        if is_sha256_hex(&lower) && !clean.contains(&lower) {
            clean.push(lower);
        }
    }
    st.revoked_key_hashes = clean;
    st
}

pub(crate) fn write_catalog_state(path: &Path, state: &CatalogState) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    write_atomic_bytes(path, &bytes)
}

pub(crate) fn write_disk_cache(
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
    let mut bytes = serde_json::to_vec(&header).map_err(std::io::Error::other)?;
    bytes.reserve(1 + list.len());
    bytes.push(b'\n');
    bytes.extend_from_slice(list);
    write_atomic_bytes(path, &bytes)
}

pub(crate) fn read_and_verify_disk_cache(
    path: &Path,
    source_url: &str,
    keys: &[String],
    state: &CatalogState,
) -> Option<VerifiedCoreCatalog> {
    if normalized_keys(keys).is_empty() {
        return None;
    }
    let _io = RELAY_CACHE_IO.lock().unwrap_or_else(|e| e.into_inner());
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "couldn't open relay Store catalog disk cache");
            return None;
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = file.take((MAX_DISK_CACHE_BYTES + 1) as u64).read_to_end(&mut buf) {
        tracing::warn!(error = %e, path = %path.display(), "couldn't read relay Store catalog disk cache");
        let _ = std::fs::remove_file(path);
        return None;
    }
    if buf.len() > MAX_DISK_CACHE_BYTES {
        tracing::warn!(path = %path.display(), "relay Store catalog disk cache exceeds bound; removing");
        let _ = std::fs::remove_file(path);
        return None;
    }
    let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
        tracing::warn!(path = %path.display(), "relay Store catalog disk cache missing header; removing");
        let _ = std::fs::remove_file(path);
        return None;
    };
    let Ok(hdr) = serde_json::from_slice::<DiskCacheHeader>(&buf[..nl]) else {
        tracing::warn!(path = %path.display(), "relay Store catalog disk cache header invalid; removing");
        let _ = std::fs::remove_file(path);
        return None;
    };
    let body = &buf[nl + 1..];
    if hdr.v != 1
        || hdr.source_url != source_url
        || hdr.sig.trim().is_empty()
        || hdr.sig.len() > MAX_SIG_BYTES
        || hdr.len > MAX_CATALOG_BYTES
        || body.len() != hdr.len
    {
        tracing::warn!(path = %path.display(), "relay Store catalog disk cache metadata mismatch; removing");
        let _ = std::fs::remove_file(path);
        return None;
    }
    match verify_and_extract(body, &hdr.sig, keys, state) {
        Ok(v) => Some(v),
        Err(why) => {
            tracing::warn!(%why, path = %path.display(), "relay Store catalog disk cache rejected; removing");
            let _ = std::fs::remove_file(path);
            None
        }
    }
}

fn url_allowed(u: &url::Url, base: &url::Url, local: bool) -> bool {
    if local && u.scheme() == "http" {
        return u.host_str() == Some("127.0.0.1") && u.port() == base.port();
    }
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else { return false };
    host == base.host_str().unwrap_or_default()
        || matches!(
            host,
            "raw.githubusercontent.com"
                | "github.com"
                | "objects.githubusercontent.com"
                | "release-assets.githubusercontent.com"
        )
}

fn catalog_http_client(base: &url::Url, local: bool) -> Result<reqwest::Client, String> {
    let base = base.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 || !url_allowed(attempt.url(), &base, local) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .timeout(CATALOG_TIMEOUT)
        .redirect(policy)
        .user_agent(concat!("ferrocast-relay/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("http client: {e}"))
}

async fn fetch_capped(http: &reqwest::Client, url: url::Url, cap: usize) -> Result<Vec<u8>, String> {
    let mut res = http.get(url).send().await.map_err(|e| format!("fetch failed: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("catalog server answered HTTP {}", res.status()));
    }
    if let Some(len) = res.content_length()
        && len > cap as u64
    {
        return Err(format!("response exceeds {cap} byte cap"));
    }
    let mut out = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("read failed: {e}"))? {
        if out.len().saturating_add(chunk.len()) > cap {
            return Err(format!("response exceeds {cap} byte cap"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) async fn fetch_signed_catalog(
    catalog_url: &str,
    keys: &[String],
    local: bool,
    state_guard: &std::sync::Mutex<CatalogState>,
) -> Result<(VerifiedCoreCatalog, Vec<u8>, String, i64), String> {
    if normalized_keys(keys).is_empty() {
        return Err("catalog_not_open".into());
    }
    let base = url::Url::parse(catalog_url).map_err(|e| format!("invalid store catalog URL: {e}"))?;
    if !url_allowed(&base, &base, local) {
        return Err("disallowed store catalog URL".into());
    }
    let mut sig_url = base.clone();
    sig_url.set_path(&format!("{}.sig", base.path()));
    let http = catalog_http_client(&base, local)?;
    let list = fetch_capped(&http, base, MAX_CATALOG_BYTES).await?;
    let sig_bytes = fetch_capped(&http, sig_url, MAX_SIG_BYTES).await?;
    let sig = String::from_utf8(sig_bytes).unwrap_or_default();
    let verified = {
        let state = state_guard.lock().unwrap_or_else(|e| e.into_inner());
        verify_and_extract(&list, &sig, keys, &state)?
    };
    let fetched_at = now_ms();
    Ok((verified, list, sig, fetched_at))
}
