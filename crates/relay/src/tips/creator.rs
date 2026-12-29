//! Creator Page on the tip page (`docs/plan/CREATOR-PAGE.md`, C1–C7).
//!
//! Stores per-install switches and content in `tip_creator` (Pro-only, cleared 30 days
//! after Pro ends). "Live now" reflects only what the PC's active `/v1/link` socket
//! currently reports and clears the moment that link drops. A tip page with all Creator
//! Page parts off (or without Pro) renders byte-for-byte identically to before.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::{Body, clean_text, esc};
use crate::billing::{gate::require_pro, valid_email};
use crate::{ApiError, AppState, now_ms};

/// Migration 23's table.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS tip_creator (install_id TEXT PRIMARY KEY, config TEXT NOT NULL, updated_at INTEGER NOT NULL, lapsed_at INTEGER);
";

pub const TITLE_MAX: usize = 80;
pub const TEXT_MAX: usize = 600;
pub const MAX_LINKS: usize = 6;
pub const URL_MAX: usize = 300;
pub const PLATFORMS: [&str; 8] = ["twitch", "youtube", "kick", "instagram", "x", "tiktok", "discord", "facebook"];

/// A next stream stays on the page this long after its time, then hides by itself.
const NEXT_GRACE_SECS: i64 = 2 * 3600;

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// Styling injected into the tip page only when at least one Creator Page part renders.
const CSS: &str = "\
.live-bar{display:flex;align-items:center;justify-content:space-between;flex-wrap:wrap;gap:12px;margin:20px 0 0;padding:14px 18px;border-radius:20px;background:var(--surface);border:1px solid var(--line)}\
.live-pill{display:inline-flex;align-items:center;gap:8px;font:700 14px/1.2 ui-rounded,system-ui,-apple-system,\"Segoe UI\",sans-serif;color:var(--fg)}\
.live-dot{width:10px;height:10px;border-radius:50%;background:#ef4444;flex:none;box-shadow:0 0 0 3px rgba(239,68,68,.2)}\
.live-links{display:flex;flex-wrap:wrap;gap:8px;min-width:0}\
.live-link{display:inline-flex;align-items:center;min-height:36px;padding:6px 14px;border-radius:99px;background:var(--accent-fill);color:var(--on-accent);font:700 13px/1.2 system-ui,-apple-system,\"Segoe UI\",sans-serif;text-decoration:none;transition:filter .15s}\
.live-link:hover{filter:brightness(1.06)}\
.creator-card p{margin:0;overflow-wrap:anywhere}\
.creator-card .next-title{font:700 17px/1.35 system-ui,-apple-system,\"Segoe UI\",sans-serif;color:var(--fg);margin:0 0 8px}\
.next-utc{display:block;font:600 15px/1.45 system-ui,-apple-system,\"Segoe UI\",sans-serif;color:var(--fg);font-variant-numeric:tabular-nums}\
.next-local{display:block;margin-top:4px;color:var(--muted);font-size:14px;font-variant-numeric:tabular-nums}\
.work-text{color:var(--fg);font-size:16px;line-height:1.55}\
.work-actions{display:flex;flex-wrap:wrap;align-items:center;gap:10px;margin-top:16px}\
.creator-btn{display:inline-flex;align-items:center;justify-content:center;min-height:44px;padding:10px 18px;border-radius:14px;background:var(--accent-fill);color:var(--on-accent);font:700 15px/1.2 system-ui,-apple-system,\"Segoe UI\",sans-serif;text-decoration:none;max-width:100%;overflow-wrap:anywhere;transition:filter .15s,transform .15s var(--ease)}\
.creator-btn:hover{filter:brightness(1.06)}.creator-btn:active{transform:scale(.985)}\
.work-addr{color:var(--muted);font-size:14px;overflow-wrap:anywhere;min-width:0}\
.creator-links{display:grid;gap:10px}\
.creator-link{display:flex;align-items:center;gap:12px;min-height:44px;padding:12px 14px;border-radius:16px;border:1px solid var(--line);background:var(--surface);color:var(--fg);text-decoration:none;min-width:0;transition:border-color .2s,background .2s,transform .15s var(--ease)}\
.creator-link:hover{border-color:var(--accent);background:var(--glow)}.creator-link:active{transform:scale(.985)}\
.link-plat{font-weight:700;flex:none}\
.link-url{color:var(--muted);font-size:14px;min-width:0;overflow-wrap:anywhere;flex:1 1 auto}\
.link-arr{margin-left:auto;color:var(--muted);font-size:18px;line-height:1;flex:none}\
.creator-link:hover .link-arr{color:var(--accent-fill)}\
@media (max-width:600px){.live-bar{margin-top:14px;padding:12px 14px;border-radius:18px}.creator-btn{width:100%}}";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatorPage {
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub next: NextStream,
    #[serde(default)]
    pub work: WorkWithMe,
    #[serde(default)]
    pub links: CreatorLinks,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextStream {
    #[serde(default)]
    pub on: bool,
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkWithMe {
    #[serde(default)]
    pub on: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub contact: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatorLinks {
    #[serde(default)]
    pub on: bool,
    #[serde(default)]
    pub items: Vec<CreatorLink>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatorLink {
    pub platform: String,
    pub url: String,
}

/// Rendered HTML fragments returned to `tips::page_html`. All strings stay empty when no
/// Creator Page part is active so the baseline tip page remains byte-for-byte identical.
#[derive(Debug, Default)]
pub(crate) struct Rendered {
    pub live_html: String,
    pub next_html: String,
    pub work_html: String,
    pub links_html: String,
}

impl Rendered {
    pub(crate) fn has_cards(&self) -> bool {
        !self.next_html.is_empty() || !self.work_html.is_empty() || !self.links_html.is_empty()
    }

    pub(crate) fn css(&self) -> &'static str {
        if self.live_html.is_empty() && !self.has_cards() { "" } else { CSS }
    }
}

// ── Live link tracking ───────────────────────────────────────────────────────────────

/// A PC that stops answering the relay's pings (every 30 s) this long no longer counts as
/// live, even while its socket still looks open.
const QUIET_AFTER: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy)]
struct LinkEntry {
    live: bool,
    heard: Instant,
}

/// Ephemeral live status reported by connected PC `/v1/link` sockets, by install and socket.
#[derive(Debug, Default)]
pub(crate) struct LiveLinks {
    next_id: AtomicU64,
    entries: Mutex<HashMap<String, HashMap<u64, LinkEntry>>>,
}

impl LiveLinks {
    pub(crate) fn attach(self: &Arc<Self>, install: &str) -> LiveGuard {
        let conn_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        g.entry(install.to_string()).or_default().insert(conn_id, LinkEntry { live: false, heard: Instant::now() });
        LiveGuard { links: Arc::clone(self), install: install.to_string(), conn_id }
    }

    pub(crate) fn is_live(&self, install: &str) -> bool {
        self.is_live_at(install, Instant::now())
    }

    fn is_live_at(&self, install: &str, now: Instant) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(install)
            // The newest socket decides: an older one may be a dead connection of the same PC.
            .and_then(|c| c.iter().max_by_key(|(id, _)| **id))
            .is_some_and(|(_, e)| e.live && now.saturating_duration_since(e.heard) < QUIET_AFTER)
    }

    fn update(&self, install: &str, conn_id: u64, change: impl FnOnce(&mut LinkEntry)) {
        let mut g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = g.get_mut(install).and_then(|c| c.get_mut(&conn_id)) {
            change(e);
        }
    }

    fn detach(&self, install: &str, conn_id: u64) {
        let mut g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = g.get_mut(install) {
            c.remove(&conn_id);
            if c.is_empty() {
                g.remove(install);
            }
        }
    }
}

/// Drops the install's "Live now" state the instant its `/v1/link` socket disconnects.
pub(crate) struct LiveGuard {
    links: Arc<LiveLinks>,
    install: String,
    conn_id: u64,
}

impl LiveGuard {
    pub(crate) fn set_live(&self, live: bool) {
        self.links.update(&self.install, self.conn_id, |e| e.live = live);
    }

    /// Something came in on the socket (a pong counts).
    pub(crate) fn heard(&self) {
        self.links.update(&self.install, self.conn_id, |e| e.heard = Instant::now());
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.links.detach(&self.install, self.conn_id);
    }
}

// ── Errors & Validation ──────────────────────────────────────────────────────────────

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid", msg)
}

fn has_unsafe_format_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{200B}'
                | '\u{200C}'
                | '\u{200D}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{00AD}'
                | '\u{061C}'
                | '\u{2028}'
                | '\u{2029}'
        )
}

fn clean_field(raw: &str) -> String {
    let spaced: String = raw.chars().map(|c| if matches!(c, '\n' | '\r' | '\t') { ' ' } else { c }).collect();
    clean_text(&spaced, usize::MAX)
}

fn is_public_domain(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h != "localhost"
        && !h.ends_with(".localhost")
        && !h.ends_with(".local")
        && !h.ends_with(".internal")
        && !h.ends_with(".localdomain")
        && !h.ends_with(".lan")
        && !h.ends_with(".home.arpa")
        && !h.contains("..")
        && h.contains('.')
        && !h.starts_with('.')
        && !h.ends_with('.')
}

fn platform_host_ok(platform: &str, host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    match platform {
        "twitch" => matches!(h.as_str(), "twitch.tv" | "www.twitch.tv" | "m.twitch.tv"),
        "youtube" => matches!(h.as_str(), "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be"),
        "kick" => matches!(h.as_str(), "kick.com" | "www.kick.com"),
        "instagram" => matches!(h.as_str(), "instagram.com" | "www.instagram.com"),
        "x" => matches!(h.as_str(), "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com"),
        "tiktok" => matches!(h.as_str(), "tiktok.com" | "www.tiktok.com"),
        "discord" => matches!(h.as_str(), "discord.gg" | "discord.com" | "www.discord.com" | "discordapp.com"),
        "facebook" => matches!(
            h.as_str(),
            "facebook.com" | "www.facebook.com" | "m.facebook.com" | "fb.gg" | "fb.watch" | "fb.com"
        ),
        _ => false,
    }
}

fn platform_label(platform: &str) -> &'static str {
    match platform {
        "twitch" => "Twitch",
        "youtube" => "YouTube",
        "kick" => "Kick",
        "instagram" => "Instagram",
        "x" => "X",
        "tiktok" => "TikTok",
        "discord" => "Discord",
        "facebook" => "Facebook",
        _ => "Link",
    }
}

fn parse_https_url(raw: &str, kind: &str) -> Result<Url, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > URL_MAX
        || trimmed.chars().any(|c| c.is_whitespace() || has_unsafe_format_char(c))
    {
        return Err(invalid(format!("{kind} must be a valid https link under {URL_MAX} characters.")));
    }
    if trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        return Err(invalid(format!("{kind} must use https:// instead of http://.")));
    }
    let u = Url::parse(trimmed).map_err(|_| invalid(format!("{kind} must be a valid https link.")))?;
    if u.scheme() != "https" || u.cannot_be_a_base() || !u.has_host() {
        return Err(invalid(format!("{kind} must start with https://.")));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(invalid(format!("{kind} cannot include a username or password.")));
    }
    if u.port().is_some() {
        return Err(invalid(format!("{kind} cannot specify a custom port.")));
    }
    // Letters outside ASCII grow when encoded: what is stored must pass this check again.
    if u.as_str().len() > URL_MAX {
        return Err(invalid(format!("{kind} must be a valid https link under {URL_MAX} characters.")));
    }
    Ok(u)
}

fn validate_contact(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > URL_MAX
        || trimmed.chars().any(|c| c.is_whitespace() || has_unsafe_format_char(c))
    {
        return Err(invalid("Contact must be an email address or an https link."));
    }
    if trimmed.contains('@') && !trimmed.contains(':') {
        // Plain addresses only: `?`, `&` and `%` would add recipients or a subject to the
        // `mailto:` link.
        if let Some((local, domain)) = trimmed.split_once('@')
            && local.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'))
            && domain.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
            && is_public_domain(domain)
            && valid_email(trimmed)
        {
            return Ok(trimmed.to_string());
        }
        return Err(invalid("Contact email address is not valid."));
    }
    let u = parse_https_url(trimmed, "Contact link")?;
    let Some(Host::Domain(host)) = u.host() else {
        return Err(invalid("Contact link must point to a public domain name."));
    };
    if !is_public_domain(host) {
        return Err(invalid("Contact link must point to a public domain name."));
    }
    Ok(u.to_string())
}

fn validate_link(item: &CreatorLink) -> Result<CreatorLink, ApiError> {
    if item.platform.chars().any(has_unsafe_format_char) {
        return Err(invalid("Link platform contains invalid characters."));
    }
    let platform = item.platform.trim().to_ascii_lowercase();
    if !PLATFORMS.contains(&platform.as_str()) {
        return Err(invalid(
            "Link platform must be twitch, youtube, kick, instagram, x, tiktok, discord, or facebook.",
        ));
    }
    let u = parse_https_url(&item.url, "Each link")?;
    let Some(Host::Domain(host)) = u.host() else {
        return Err(invalid(format!("That host is not allowed for {platform}.")));
    };
    if !platform_host_ok(&platform, host) {
        return Err(invalid(format!("That host is not allowed for {platform}.")));
    }
    Ok(CreatorLink { platform, url: u.to_string() })
}

// ── RFC 3339 Time Parsing & Readable Formatting ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSchedule {
    canonical: String,
    utc_secs: i64,
    offset_min: i32,
}

fn is_leap_year(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(y) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

fn parse_exact_digits(s: &str, len: usize) -> Option<i64> {
    if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_schedule_at(raw: &str) -> Result<ParsedSchedule, ApiError> {
    let msg = "Next stream time must be a valid ISO timestamp with a UTC offset.";
    let s = raw.trim();
    if s.len() > 40 || s.chars().any(has_unsafe_format_char) {
        return Err(invalid(msg));
    }
    let (date, rest) = s.split_once(['T', 't']).ok_or_else(|| invalid(msg))?;
    let mut dp = date.split('-');
    let (Some(ys), Some(ms), Some(ds), None) = (dp.next(), dp.next(), dp.next(), dp.next()) else {
        return Err(invalid(msg));
    };
    let (Some(y), Some(m), Some(d)) = (parse_exact_digits(ys, 4), parse_exact_digits(ms, 2), parse_exact_digits(ds, 2))
    else {
        return Err(invalid(msg));
    };
    if !(1970..=2100).contains(&y) || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return Err(invalid(msg));
    }

    let (time_raw, offset_min, suffix) = if let Some(t) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (t, 0i32, "Z".to_string())
    } else {
        let pos = rest.rfind(['+', '-']).ok_or_else(|| invalid(msg))?;
        let (t, off) = rest.split_at(pos);
        let sign = if off.starts_with('-') { -1i32 } else { 1i32 };
        let (ohs, oms) = off[1..].split_once(':').ok_or_else(|| invalid(msg))?;
        let (Some(oh), Some(om)) = (parse_exact_digits(ohs, 2), parse_exact_digits(oms, 2)) else {
            return Err(invalid(msg));
        };
        if om > 59 || oh > 23 {
            return Err(invalid(msg));
        }
        let mins = sign * (oh as i32 * 60 + om as i32);
        if !(-720..=840).contains(&mins) {
            return Err(invalid(msg));
        }
        let suffix = if mins == 0 {
            "+00:00".to_string()
        } else {
            let sgn = if mins < 0 { '-' } else { '+' };
            format!("{sgn}{:02}:{:02}", oh, om)
        };
        (t, mins, suffix)
    };

    let (hms, frac_ok) = match time_raw.split_once('.') {
        Some((h, frac)) => (h, !frac.is_empty() && frac.len() <= 9 && frac.bytes().all(|b| b.is_ascii_digit())),
        None => (time_raw, true),
    };
    if !frac_ok {
        return Err(invalid(msg));
    }
    let mut tp = hms.split(':');
    let (Some(hhs), Some(mms), Some(sss), None) = (tp.next(), tp.next(), tp.next(), tp.next()) else {
        return Err(invalid(msg));
    };
    let (Some(hh), Some(mm), Some(ss)) =
        (parse_exact_digits(hhs, 2), parse_exact_digits(mms, 2), parse_exact_digits(sss, 2))
    else {
        return Err(invalid(msg));
    };
    if hh > 23 || mm > 59 || ss > 59 {
        return Err(invalid(msg));
    }

    let days = days_from_civil(y, m, d);
    let local_secs = days * 86_400 + hh * 3600 + mm * 60 + ss;
    let utc_secs = local_secs - i64::from(offset_min) * 60;
    let canonical = format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{suffix}");
    Ok(ParsedSchedule { canonical, utc_secs, offset_min })
}

fn next_still_shows(at_secs: i64, now_ms: i64) -> bool {
    now_ms / 1000 <= at_secs + NEXT_GRACE_SECS
}

fn format_clock(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let mon = usize::try_from(m - 1).ok().and_then(|i| MONTHS.get(i)).copied().unwrap_or("");
    format!("{d} {mon} {y}, {hh:02}:{mm:02}")
}

fn format_offset(offset_min: i32) -> String {
    if offset_min == 0 {
        return "UTC".to_string();
    }
    let sign = if offset_min < 0 { '-' } else { '+' };
    let abs = offset_min.abs();
    format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
}

impl CreatorPage {
    /// Cleans all fields and validates every rule before saving.
    pub fn validated(self) -> Result<CreatorPage, ApiError> {
        let title = clean_field(&self.next.title);
        if title.chars().count() > TITLE_MAX {
            return Err(invalid(format!("Next stream title can be at most {TITLE_MAX} characters.")));
        }
        let at = match self.next.at {
            Some(raw) => Some(parse_schedule_at(&raw)?.canonical),
            None => None,
        };
        if self.next.on && at.is_none() {
            return Err(invalid("Set a date and time before turning Next stream on."));
        }

        let text = clean_field(&self.work.text);
        if text.chars().count() > TEXT_MAX {
            return Err(invalid(format!("Work with me text can be at most {TEXT_MAX} characters.")));
        }
        let contact = match self.work.contact {
            Some(raw) => Some(validate_contact(&raw)?),
            None => None,
        };
        if self.work.on && text.is_empty() && contact.is_none() {
            return Err(invalid("Add text or a contact before turning Work with me on."));
        }

        if self.links.items.len() > MAX_LINKS {
            return Err(invalid(format!("You can add at most {MAX_LINKS} links.")));
        }
        let mut items = Vec::with_capacity(self.links.items.len());
        for item in &self.links.items {
            items.push(validate_link(item)?);
        }

        Ok(CreatorPage {
            live: self.live,
            next: NextStream { on: self.next.on, at, title },
            work: WorkWithMe { on: self.work.on, text, contact },
            links: CreatorLinks { on: self.links.on, items },
        })
    }
}

// ── Database Persistence ─────────────────────────────────────────────────────────────

impl crate::Db {
    pub fn creator_page(&self, install: &str) -> Result<CreatorPage, ApiError> {
        let raw: Option<String> = self
            .c()
            .query_row("SELECT config FROM tip_creator WHERE install_id = ?1", [install], |r| r.get(0))
            .optional()
            .map_err(ApiError::db)?;
        match raw {
            None => Ok(CreatorPage::default()),
            Some(s) => serde_json::from_str(&s).map_err(|e| {
                tracing::error!(error = %e, install = %install, "corrupt tip_creator JSON");
                ApiError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage",
                    "Creator page settings couldn't be read right now.",
                )
            }),
        }
    }

    /// Reads Creator Page config best-effort for public page rendering; malformed storage never breaks tipping.
    pub(crate) fn creator_page_public(&self, install: &str) -> Option<CreatorPage> {
        let raw: Option<String> =
            self.c().query_row("SELECT config FROM tip_creator WHERE install_id = ?1", [install], |r| r.get(0)).ok()?;
        let s = raw?;
        match serde_json::from_str(&s) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                tracing::warn!(error = %e, install = %install, "corrupt tip_creator JSON ignored on public page");
                None
            }
        }
    }

    pub fn save_creator_page(&self, install: &str, cfg: &CreatorPage, now: i64) -> Result<(), ApiError> {
        let raw = serde_json::to_string(cfg).map_err(|e| {
            tracing::error!(error = %e, "failed to serialize tip_creator");
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "storage", "Creator page settings couldn't be saved.")
        })?;
        self.c()
            .execute(
                "INSERT INTO tip_creator (install_id, config, updated_at, lapsed_at) VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT(install_id) DO UPDATE SET config = excluded.config, updated_at = excluded.updated_at, lapsed_at = NULL",
                params![install, raw, now],
            )
            .map_err(ApiError::db)?;
        Ok(())
    }

    pub fn delete_creator_page(&self, install: &str) -> Result<(), ApiError> {
        self.c().execute("DELETE FROM tip_creator WHERE install_id = ?1", [install]).map_err(ApiError::db)?;
        Ok(())
    }
}

// ── Route Handlers ───────────────────────────────────────────────────────────────────

pub async fn get_creator(State(st): State<AppState>, headers: HeaderMap) -> Result<Json<CreatorPage>, ApiError> {
    let ctx = require_pro(&st, &headers).await?;
    Ok(Json(st.db.creator_page(&ctx.install)?))
}

pub async fn put_creator(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Body<CreatorPage>, ApiError>,
) -> Result<Json<CreatorPage>, ApiError> {
    let ctx = require_pro(&st, &headers).await?;
    let Body(raw) = body?;
    let clean = raw.validated()?;
    st.db.save_creator_page(&ctx.install, &clean, now_ms())?;
    Ok(Json(clean))
}

pub async fn delete_creator(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let ctx = require_pro(&st, &headers).await?;
    st.db.delete_creator_page(&ctx.install)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ── Public Page Rendering ────────────────────────────────────────────────────────────

fn short_url_display(raw: &str) -> &str {
    let s = raw.strip_prefix("https://").unwrap_or(raw);
    let s = s.strip_prefix("www.").unwrap_or(s);
    s.trim_end_matches('/')
}

pub(crate) fn render(st: &AppState, install: &str) -> Rendered {
    let Some(cfg) = st.db.creator_page_public(install) else {
        return Rendered::default();
    };
    let live_now = cfg.live && st.creator_live.is_live(install);

    let live_html = if live_now {
        let mut links = String::new();
        if cfg.links.on && !cfg.links.items.is_empty() {
            links.push_str("<div class=live-links>");
            for item in &cfg.links.items {
                let href = esc(&item.url);
                let label = platform_label(&item.platform);
                links.push_str(&format!(
                    "<a class=live-link href=\"{href}\" target=\"_blank\" rel=\"noopener noreferrer\">{label}</a>"
                ));
            }
            links.push_str("</div>");
        }
        format!(
            "<section class=\"live-bar rise d2\" aria-label=\"Live now\">\
             <span class=live-pill><span class=live-dot aria-hidden=true></span>Live now</span>{links}</section>"
        )
    } else {
        String::new()
    };

    let next_html = if cfg.next.on
        && let Some(at) = &cfg.next.at
        && let Ok(parsed) = parse_schedule_at(at)
        && next_still_shows(parsed.utc_secs, now_ms())
    {
        let title = if cfg.next.title.is_empty() {
            String::new()
        } else {
            format!("<p class=next-title>{}</p>", esc(&cfg.next.title))
        };
        let utc_text = format!("{} UTC", format_clock(parsed.utc_secs));
        let local_line = if parsed.offset_min == 0 {
            "<span class=next-local>Streamer's zone: UTC</span>".to_string()
        } else {
            let local_secs = parsed.utc_secs + i64::from(parsed.offset_min) * 60;
            format!(
                "<span class=next-local>Streamer's zone: {} {}</span>",
                format_clock(local_secs),
                format_offset(parsed.offset_min)
            )
        };
        format!(
            "<div class=\"card creator-card next-card rise d3\"><h2>Next stream</h2>{title}\
             <time class=next-utc datetime=\"{}\">{utc_text}</time>{local_line}</div>",
            esc(&parsed.canonical)
        )
    } else {
        String::new()
    };

    let work_html = if cfg.work.on && (!cfg.work.text.is_empty() || cfg.work.contact.is_some()) {
        let text = if cfg.work.text.is_empty() {
            String::new()
        } else {
            format!("<p class=work-text>{}</p>", esc(&cfg.work.text))
        };
        let action = match &cfg.work.contact {
            Some(c) if c.starts_with("https://") => {
                let href = esc(c);
                let host = short_url_display(c);
                format!(
                    "<div class=work-actions><a class=creator-btn href=\"{href}\" target=\"_blank\" rel=\"noopener noreferrer\">Contact</a>\
                     <span class=work-addr>{}</span></div>",
                    esc(host)
                )
            }
            Some(email) => {
                let href = esc(email);
                format!(
                    "<div class=work-actions><a class=creator-btn href=\"mailto:{href}\">Contact</a>\
                     <span class=work-addr>{href}</span></div>"
                )
            }
            None => String::new(),
        };
        format!("<div class=\"card creator-card work-card rise d3\"><h2>Work with me</h2>{text}{action}</div>")
    } else {
        String::new()
    };

    let links_html = if cfg.links.on && !cfg.links.items.is_empty() {
        let mut items = String::new();
        for item in &cfg.links.items {
            let href = esc(&item.url);
            let label = platform_label(&item.platform);
            let display = esc(short_url_display(&item.url));
            items.push_str(&format!(
                "<a class=creator-link href=\"{href}\" target=\"_blank\" rel=\"noopener noreferrer\">\
                 <span class=link-plat>{label}</span><span class=link-url>{display}</span>\
                 <span class=link-arr aria-hidden=true>↗</span></a>"
            ));
        }
        format!(
            "<div class=\"card creator-card links-card rise d3\"><h2>Links</h2><div class=creator-links>{items}</div></div>"
        )
    } else {
        String::new()
    };

    Rendered { live_html, next_html, work_html, links_html }
}

// ── Unit Tests ───────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_with_letters_outside_ascii_is_refused_not_a_crash() {
        for raw in ["http:/é/x", "https:é", "éééé", "日本語日本語"] {
            assert!(parse_https_url(raw, "Each link").is_err() || raw.starts_with("https:"), "{raw}");
            assert!(validate_link(&CreatorLink { platform: "x".into(), url: raw.into() }).is_err(), "{raw}");
        }
    }

    #[test]
    fn an_email_cannot_carry_extra_mail_fields() {
        for bad in [
            "deals?cc=x%40evil.example&x=@creator.example",
            "deals%0d%0aBcc@creator.example",
            "a#b@creator.example",
            "a/b@creator.example",
            "dèals@creator.example",
            "deals@creator..example",
            "deals@box.lan",
        ] {
            assert!(validate_contact(bad).is_err(), "{bad}");
        }
        assert_eq!(validate_contact("deals.team+yt@creator.example").unwrap(), "deals.team+yt@creator.example");
    }

    #[test]
    fn a_link_that_grows_past_the_limit_is_refused_when_first_saved() {
        let grows = format!("https://youtube.com/@{}", "語".repeat(40));
        assert!(grows.len() < URL_MAX);
        assert!(validate_link(&CreatorLink { platform: "youtube".into(), url: grows }).is_err());
        let ok = format!("https://youtube.com/@{}", "語".repeat(10));
        let saved = validate_link(&CreatorLink { platform: "youtube".into(), url: ok }).unwrap();
        assert_eq!(validate_link(&saved).unwrap(), saved, "a saved link saves again unchanged");
    }

    #[test]
    fn live_ends_when_the_pc_goes_quiet_and_outlives_a_second_socket() {
        let links = Arc::new(LiveLinks::default());
        let one = links.attach("i1");
        one.set_live(true);
        let start = Instant::now();
        assert!(links.is_live("i1"));
        assert!(!links.is_live_at("i1", start + QUIET_AFTER + Duration::from_secs(1)), "no pong for 90 s");
        one.heard();
        let two = links.attach("i1");
        assert!(!links.is_live("i1"), "the newest socket decides");
        drop(two);
        assert!(links.is_live("i1"), "the first one still counts after the second left");
        one.set_live(false);
        assert!(!links.is_live("i1"));
        one.set_live(true);
        assert!(links.is_live("i1"));
        drop(one);
        assert!(!links.is_live("i1"));
    }

    #[test]
    fn a_next_stream_hides_two_hours_after_its_time() {
        let at = 1_798_000_000;
        assert!(next_still_shows(at, (at - 60) * 1000));
        assert!(next_still_shows(at, (at + 7200) * 1000));
        assert!(!next_still_shows(at, (at + 7201) * 1000));
    }

    fn sample() -> CreatorPage {
        CreatorPage {
            live: true,
            next: NextStream {
                on: true,
                at: Some("2026-12-30T20:00:00+05:30".into()),
                title: "Year-end rank push".into(),
            },
            work: WorkWithMe {
                on: true,
                text: "Open for sponsorships and game keys.".into(),
                contact: Some("deals@creator.example".into()),
            },
            links: CreatorLinks {
                on: true,
                items: vec![
                    CreatorLink { platform: "Twitch".into(), url: "https://twitch.tv/nova".into() },
                    CreatorLink { platform: "youtube".into(), url: "https://youtu.be/abc123".into() },
                ],
            },
        }
    }

    #[test]
    fn validates_happy_paths_and_normalizes() {
        let out = sample().validated().unwrap();
        assert_eq!(out.next.at.as_deref(), Some("2026-12-30T20:00:00+05:30"));
        assert_eq!(out.links.items[0].platform, "twitch");
        assert_eq!(out.work.contact.as_deref(), Some("deals@creator.example"));

        // Strip control & bidi characters without dropping ZWJ emoji sequences.
        let dirty = CreatorPage {
            work: WorkWithMe {
                on: true,
                text: "Line1\nLine2\u{202E}hidden 👨‍👩‍👧".into(),
                contact: Some("https://sponsor.example/brief".into()),
            },
            ..CreatorPage::default()
        }
        .validated()
        .unwrap();
        assert_eq!(dirty.work.text, "Line1 Line2hidden 👨‍👩‍👧");
        assert_eq!(dirty.work.contact.as_deref(), Some("https://sponsor.example/brief"));
    }

    #[test]
    fn rejects_over_limit_title_and_text_with_plain_sentence() {
        let mut p = sample();
        p.next.title = "a".repeat(80);
        assert!(p.clone().validated().is_ok());
        p.next.title = "a".repeat(81);
        let e = p.validated().unwrap_err();
        assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"));
        assert!(e.message.contains("80"));

        let mut p = sample();
        p.work.text = "b".repeat(600);
        assert!(p.clone().validated().is_ok());
        p.work.text = "b".repeat(601);
        let e = p.validated().unwrap_err();
        assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"));
        assert!(e.message.contains("600"));
    }

    #[test]
    fn validates_next_schedule_on_and_rfc3339_dates() {
        let p = CreatorPage { next: NextStream { on: true, at: None, title: "Soon".into() }, ..CreatorPage::default() };
        let e = p.validated().unwrap_err();
        assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"));

        for bad in [
            "tomorrow",
            "2026-02-29T12:00:00Z", // 2026 is not a leap year
            "2026-13-01T12:00:00Z",
            "2026-12-30T24:00:00Z",
            "2026-12-30T12:00:00+15:00",
            "2026-12-30T12:00:00",
        ] {
            let p = CreatorPage {
                next: NextStream { on: true, at: Some(bad.into()), title: "Test".into() },
                ..CreatorPage::default()
            };
            let e = p.validated().unwrap_err();
            assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"), "{bad}");
        }

        // Leap year + negative offset + lowercase T/z normalize cleanly.
        let ok = CreatorPage {
            next: NextStream { on: true, at: Some("2028-02-29t18:15:00z".into()), title: "Leap".into() },
            ..CreatorPage::default()
        }
        .validated()
        .unwrap();
        assert_eq!(ok.next.at.as_deref(), Some("2028-02-29T18:15:00Z"));
    }

    #[test]
    fn rejects_unsafe_contacts_and_non_platform_or_non_https_links() {
        let mut p =
            CreatorPage { work: WorkWithMe { on: true, text: String::new(), contact: None }, ..CreatorPage::default() };
        assert_eq!(p.clone().validated().unwrap_err().code, "invalid");

        for bad_contact in [
            "",
            "http://sponsor.example",
            "javascript:alert(1)",
            "mailto:deals@example.com",
            "https://user:pass@sponsor.example",
            "https://127.0.0.1/deals",
            "https://localhost/deals",
            "bad\"quote@example.com",
            "not-an-email",
        ] {
            p.work = WorkWithMe { on: true, text: "Hi".into(), contact: Some(bad_contact.into()) };
            let e = p.clone().validated().unwrap_err();
            assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"), "{bad_contact}");
        }

        // Links: max 6, all 8 platforms, host check, https only.
        let seven: Vec<_> =
            (0..7).map(|i| CreatorLink { platform: "twitch".into(), url: format!("https://twitch.tv/c{i}") }).collect();
        let e = CreatorPage { links: CreatorLinks { on: true, items: seven }, ..CreatorPage::default() }
            .validated()
            .unwrap_err();
        assert!(e.message.contains("6"));

        for (plat, url) in [
            ("twitch", "http://twitch.tv/nova"),
            ("twitch", "https://evil.com/twitch.tv"),
            ("youtube", "https://twitch.tv/nova"),
            ("discord", "https://discord.gg@evil.com/invite"),
            ("x", "javascript:alert(1)"),
            ("tiktok", "https://tiktok.com:8443/@nova"),
            ("myspace", "https://myspace.com/nova"),
        ] {
            let e = CreatorPage {
                links: CreatorLinks { on: true, items: vec![CreatorLink { platform: plat.into(), url: url.into() }] },
                ..CreatorPage::default()
            }
            .validated()
            .unwrap_err();
            assert_eq!((e.status, e.code), (StatusCode::BAD_REQUEST, "invalid"), "{plat} {url}");
        }

        let all_eight = vec![
            CreatorLink { platform: "twitch".into(), url: "https://www.twitch.tv/nova".into() },
            CreatorLink { platform: "youtube".into(), url: "https://youtube.com/@nova".into() },
            CreatorLink { platform: "kick".into(), url: "https://kick.com/nova".into() },
            CreatorLink { platform: "instagram".into(), url: "https://instagram.com/nova".into() },
            CreatorLink { platform: "x".into(), url: "https://x.com/nova".into() },
            CreatorLink { platform: "tiktok".into(), url: "https://tiktok.com/@nova".into() },
        ];
        assert!(
            CreatorPage { links: CreatorLinks { on: true, items: all_eight }, ..CreatorPage::default() }
                .validated()
                .is_ok()
        );

        let rest = vec![
            CreatorLink { platform: "discord".into(), url: "https://discord.gg/nova".into() },
            CreatorLink { platform: "facebook".into(), url: "https://fb.gg/nova".into() },
        ];
        assert!(
            CreatorPage { links: CreatorLinks { on: true, items: rest }, ..CreatorPage::default() }.validated().is_ok()
        );
    }

    #[test]
    fn formats_schedule_in_both_utc_and_streamers_zone() {
        let p = parse_schedule_at("2026-12-30T20:00:00+05:30").unwrap();
        assert_eq!(format_clock(p.utc_secs), "30 Dec 2026, 14:30");
        assert_eq!(format_offset(p.offset_min), "UTC+05:30");
        let local = p.utc_secs + i64::from(p.offset_min) * 60;
        assert_eq!(format_clock(local), "30 Dec 2026, 20:00");

        let cross = parse_schedule_at("2026-12-31T01:00:00+05:30").unwrap();
        assert_eq!(format_clock(cross.utc_secs), "30 Dec 2026, 19:30");
        let local = cross.utc_secs + i64::from(cross.offset_min) * 60;
        assert_eq!(format_clock(local), "31 Dec 2026, 01:00");
    }

    #[test]
    fn live_links_drop_clears_immediately_and_stale_socket_never_clears_newer() {
        let live = Arc::new(LiveLinks::default());
        assert!(!live.is_live("i1"));

        let g1 = live.attach("i1");
        assert!(!live.is_live("i1"));
        g1.set_live(true);
        assert!(live.is_live("i1"));

        // Dropping the active guard clears Live now immediately.
        drop(g1);
        assert!(!live.is_live("i1"));

        // A stale socket closing after a reconnect must not clobber the newer link's live state.
        let old = live.attach("i1");
        old.set_live(true);
        assert!(live.is_live("i1"));

        let newer = live.attach("i1");
        assert!(!live.is_live("i1"), "new link starts offline until it says live");
        newer.set_live(true);
        assert!(live.is_live("i1"));

        drop(old);
        assert!(live.is_live("i1"), "stale socket drop must leave newer live link intact");

        drop(newer);
        assert!(!live.is_live("i1"));
    }
}
